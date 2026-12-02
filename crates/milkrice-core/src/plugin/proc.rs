//! Plugin processes and their pipes. Each plugin runs in its own process group so that one
//! `killpg` takes its children too; every pipe is non-blocking and polled with a short tick, so
//! no host thread waits on a plugin longer than that tick.
use super::protocol::{parse, Bad, FromPlugin, Line, LineReader, ToPlugin, PROTOCOL};
use super::{Limits, PluginSpec, Request, Serve};
use crossbeam_channel::{Receiver, SendTimeoutError, Sender};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The only variables a plugin inherits. `MILKRICE_HOME` and `MILKRICE_TEST_*` are left out on
/// purpose, and so is everything else: API keys and tokens live in the app's environment.
const PASSED_ENV: [&str; 6] = ["HOME", "USER", "LANG", "LC_ALL", "LC_CTYPE", "TZ"];

const RUN_PID: &str = "run.pid";
const READ_CHUNK: usize = 64 * 1024;

/// Something a plugin's threads tell the supervisor.
pub(crate) enum Note {
    Spawned(io::Result<Running>),
    Msg(FromPlugin),
    /// The plugin wrote this file, and the app has been told.
    Written { meeting_id: String, path: PathBuf },
    /// Already logged by the reader.
    Bad,
    StdoutClosed,
    Stuck,
}

/// A note with the plugin's slot and the spawn it belongs to, so a late note from a process that
/// has already been replaced is ignored.
pub(crate) struct Tagged {
    pub slot: usize,
    pub gen: u64,
    pub note: Note,
}

#[derive(Clone)]
pub(crate) struct Ctx {
    pub tx: Sender<Tagged>,
    pub slot: usize,
    pub gen: u64,
    pub exit: Arc<AtomicBool>,
    pub tick: Duration,
}

impl Ctx {
    /// Blocks while the supervisor's queue is full, which in turn stops this thread reading the
    /// plugin. Gives up once the process is gone.
    fn tell(&self, note: Note) -> bool {
        let mut t = Tagged { slot: self.slot, gen: self.gen, note };
        loop {
            match self.tx.send_timeout(t, self.tick) {
                Ok(()) => return true,
                Err(SendTimeoutError::Timeout(back)) if !self.exit.load(Ordering::Relaxed) => t = back,
                Err(_) => return false,
            }
        }
    }
}

/// Settings the running process hasn't been sent yet.
pub(crate) type Unsent = Arc<Mutex<Option<Arc<Value>>>>;

/// What the writer thread sends to the plugin.
pub(crate) enum Out {
    Line(Vec<u8>),
    /// Close stdin once everything before it is written.
    End,
}

pub(crate) struct Job {
    pub spec: Arc<PluginSpec>,
    pub data: PathBuf,
    pub log: PathBuf,
    /// The settings for `hello`.
    pub settings: Arc<Value>,
    pub unsent: Unsent,
    pub serve: Arc<Serve>,
    pub limits: Limits,
    pub ctx: Ctx,
}

/// A started plugin. Dropping it neither kills nor reaps: the supervisor does both, in order.
pub(crate) struct Running {
    pub child: Child,
    pub pgid: i32,
    pub out: Sender<Out>,
    pub exit: Arc<AtomicBool>,
    pub threads: Vec<JoinHandle<()>>,
    pub log: Arc<Mutex<LogFile>>,
    pub killed_at: Option<Instant>,
    pub stdout_closed_at: Option<Instant>,
}

impl Running {
    /// For a process nobody will supervise: kill it, reap it within `reap`, stop its threads.
    pub(crate) fn abandon(mut self, reap: Duration) {
        warn_err("kill an unwanted plugin", killpg(self.pgid, libc::SIGKILL));
        self.exit.store(true, Ordering::Relaxed);
        let until = Instant::now() + reap;
        while Instant::now() < until {
            match self.child.try_wait() {
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                _ => return,
            }
        }
        log::warn!("plugin process {} did not exit after SIGKILL", self.pgid);
    }
}

/// Start the plugin and its three pipe threads.
pub(crate) fn start(job: Job) -> io::Result<Running> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(job.data.join("tmp"))?;
    let log = Arc::new(Mutex::new(LogFile::open(&job.log, job.limits.log_max)));
    let mut cmd = Command::new(&job.spec.program);
    cmd.args(&job.spec.args).env_clear().process_group(0).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for k in PASSED_ENV {
        if let Some(v) = std::env::var_os(k) {
            cmd.env(k, v);
        }
    }
    cmd.env("TMPDIR", job.data.join("tmp")).env("MILKRICE_PLUGIN_ID", job.spec.id.as_str()).env("MILKRICE_PLUGIN_DATA", &job.data);
    let child = cmd.spawn()?;
    let pgid = i32::try_from(child.id()).map_err(|_| io::Error::other("pid out of range"))?;
    let exit = job.ctx.exit.clone();
    let (out_tx, out_rx) = crossbeam_channel::bounded(32);
    let mut run = Running { child, pgid, out: out_tx.clone(), exit: exit.clone(), threads: Vec::new(), log: log.clone(), killed_at: None, stdout_closed_at: None };
    match wire(&job, &mut run, out_rx) {
        Ok(()) => Ok(run),
        Err(e) => {
            run.abandon(job.limits.reap);
            Err(e)
        }
    }
}

fn wire(job: &Job, run: &mut Running, out_rx: Receiver<Out>) -> io::Result<()> {
    let (stdin, stdout, stderr) = match (run.child.stdin.take(), run.child.stdout.take(), run.child.stderr.take()) {
        (Some(i), Some(o), Some(e)) => (i, o, e),
        _ => return Err(io::Error::other("plugin pipes missing")),
    };
    for fd in [stdin.as_raw_fd(), stdout.as_raw_fd(), stderr.as_raw_fd()] {
        set_nonblocking(fd)?;
    }
    write_run_pid(&job.data, run.pgid)?;
    lower_priority(run.pgid);
    let ctx = job.ctx.clone();
    let id = job.spec.id.as_str();
    let hello = ToPlugin::Hello { protocol: PROTOCOL, milkrice: env!("CARGO_PKG_VERSION").into(), settings: (*job.settings).clone() }.line();
    let (settings, stuck) = (job.unsent.clone(), job.limits.stuck);
    let wctx = ctx.clone();
    run.threads.push(thread(id, "in", move || writer(stdin, hello, out_rx, settings, stuck, &wctx))?);
    let (serve, out, log, max, spec) = (job.serve.clone(), run.out.clone(), run.log.clone(), job.limits.line_max, job.spec.clone());
    let rctx = ctx.clone();
    run.threads.push(thread(id, "out", move || reader(stdout, &spec, &*serve, &out, &log, max, &rctx))?);
    let log = run.log.clone();
    run.threads.push(thread(id, "err", move || pump_stderr(stderr, &log, &ctx))?);
    Ok(())
}

fn thread(id: &str, what: &str, f: impl FnOnce() + Send + 'static) -> io::Result<JoinHandle<()>> {
    std::thread::Builder::new().name(format!("plugin {id} {what}")).spawn(f)
}

fn writer(mut stdin: std::process::ChildStdin, hello: Vec<u8>, rx: Receiver<Out>, settings: Unsent, stuck: Duration, ctx: &Ctx) {
    let fd = stdin.as_raw_fd();
    let (mut pending, mut off, mut end) = (hello, 0, false);
    let mut blocked_since: Option<Instant> = None;
    let mut held: Option<Out> = None;
    while !ctx.exit.load(Ordering::Relaxed) {
        if off == pending.len() {
            if end {
                return;
            }
            off = 0;
            // Taken in its own statement: a guard in the match head would be held through the
            // wait below, and `Host::set_settings` would wait with it.
            let newest = settings.lock().take();
            pending = match newest {
                Some(s) => ToPlugin::Settings { settings: (*s).clone() }.line(),
                None => match held.take().map_or_else(|| rx.recv_timeout(ctx.tick), Ok) {
                    // Settings that changed while this line was queued go first: the app set
                    // them before whatever the line is about.
                    Ok(o) if settings.lock().is_some() => {
                        held = Some(o);
                        Vec::new()
                    }
                    Ok(Out::Line(l)) => l,
                    Ok(Out::End) => {
                        end = true;
                        Vec::new()
                    }
                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => Vec::new(),
                    Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return,
                },
            };
            continue;
        }
        match stdin.write(&pending[off..]) {
            Ok(n) => {
                off += n;
                blocked_since = None;
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if blocked_since.get_or_insert_with(Instant::now).elapsed() >= stuck {
                    ctx.tell(Note::Stuck);
                    return;
                }
                if wait_fd(fd, libc::POLLOUT, ctx.tick).is_err() {
                    return;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            // The plugin closed stdin. Its exit, if any, is seen by the supervisor's waitpid.
            Err(_) => return,
        }
    }
}

fn reader(mut stdout: std::process::ChildStdout, spec: &PluginSpec, serve: &Serve, out: &Sender<Out>, log: &Mutex<LogFile>, max: usize, ctx: &Ctx) {
    let fd = stdout.as_raw_fd();
    let mut lines = LineReader::new(max);
    let mut buf = vec![0u8; READ_CHUNK];
    let mut got = Vec::new();
    let mut ready = false;
    while !ctx.exit.load(Ordering::Relaxed) {
        match wait_fd(fd, libc::POLLIN, ctx.tick) {
            Ok(false) => continue,
            Ok(true) => {}
            Err(_) => return,
        }
        let eof = match stdout.read(&mut buf) {
            Ok(0) => {
                lines.finish(|l| got.push(message(l)));
                true
            }
            Ok(n) => {
                lines.feed(&buf[..n], |l| got.push(message(l)));
                false
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => continue,
            Err(_) => true,
        };
        for m in got.drain(..) {
            if !handle(m, &mut ready, spec, serve, out, log, ctx) {
                return;
            }
        }
        if eof {
            ctx.tell(Note::StdoutClosed);
            return;
        }
    }
}

fn message(l: Line<'_>) -> Result<FromPlugin, Bad> {
    match l {
        Line::Text(t) => parse(t),
        Line::TooLong => Err(Bad::TooLong),
    }
}

/// One message from the plugin. Requests are answered here, on this plugin's own thread, so a
/// slow read never holds up the supervisor or another plugin. False once the plugin is gone.
fn handle(m: Result<FromPlugin, Bad>, ready: &mut bool, spec: &PluginSpec, serve: &Serve, out: &Sender<Out>, log: &Mutex<LogFile>, ctx: &Ctx) -> bool {
    let m = match m {
        Ok(m) if !*ready && m != FromPlugin::Ready => Err(Bad::BeforeReady),
        m => m,
    };
    match m {
        Err(bad) => {
            log.lock().note(&format!("bad message: {bad}"));
            ctx.tell(Note::Bad)
        }
        Ok(FromPlugin::MeetingGet { id, meeting_id, with }) => {
            let reply = match serve(&spec.id, Request::MeetingGet { meeting_id, with }) {
                Ok(data) => ToPlugin::Reply { to: id, ok: true, data: Some(data), error: None },
                Err(e) => ToPlugin::Reply { to: id, ok: false, data: None, error: Some(format!("{e:#}")) },
            };
            send_out(out, Out::Line(reply.line()), ctx)
        }
        Ok(FromPlugin::FileWritten { meeting_id, path }) => {
            let req = Request::FileWritten { meeting_id: meeting_id.clone(), path: path.clone() };
            // The file is written whether or not the app could note where.
            if let Err(e) = serve(&spec.id, req) {
                log.lock().note(&format!("could not record the written file: {e:#}"));
            }
            ctx.tell(Note::Written { meeting_id, path })
        }
        Ok(FromPlugin::Log { level, msg }) => {
            log.lock().write(format!("{level:?}: {msg}\n").as_bytes());
            true
        }
        Ok(m) => {
            *ready |= m == FromPlugin::Ready;
            ctx.tell(Note::Msg(m))
        }
    }
}

fn send_out(out: &Sender<Out>, mut o: Out, ctx: &Ctx) -> bool {
    loop {
        match out.send_timeout(o, ctx.tick) {
            Ok(()) => return true,
            Err(SendTimeoutError::Timeout(back)) if !ctx.exit.load(Ordering::Relaxed) => o = back,
            Err(_) => return false,
        }
    }
}

fn pump_stderr(mut stderr: std::process::ChildStderr, log: &Mutex<LogFile>, ctx: &Ctx) {
    let fd = stderr.as_raw_fd();
    let mut buf = vec![0u8; READ_CHUNK];
    while !ctx.exit.load(Ordering::Relaxed) {
        match wait_fd(fd, libc::POLLIN, ctx.tick) {
            Ok(false) => continue,
            Ok(true) => {}
            Err(_) => return,
        }
        match stderr.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => log.lock().write(&buf[..n]),
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
            Err(_) => return,
        }
    }
}

/// `plugin-logs/<id>.log`, written only by the host, rotated once: at most twice `max` on disk.
pub(crate) struct LogFile {
    path: PathBuf,
    file: Option<File>,
    len: u64,
    max: u64,
}

impl LogFile {
    fn open(path: &Path, max: u64) -> Self {
        let mut l = Self { path: path.to_path_buf(), file: None, len: 0, max };
        l.reopen(false);
        l
    }

    fn reopen(&mut self, truncate: bool) {
        let made = path_parent(&self.path).and_then(|d| fs::DirBuilder::new().recursive(true).mode(0o700).create(d));
        let opened = made.and_then(|()| {
            fs::OpenOptions::new().create(true).append(!truncate).write(true).truncate(truncate).mode(0o600).open(&self.path)
        });
        match opened.and_then(|f| Ok((f.metadata()?.len(), f))) {
            Ok((len, f)) => {
                self.file = Some(f);
                self.len = len;
            }
            Err(e) => {
                // The plugin keeps running without its log; the app log says why.
                log::warn!("plugin log {}: {e}", self.path.display());
                self.file = None;
            }
        }
    }

    pub(crate) fn write(&mut self, bytes: &[u8]) {
        let bytes = &bytes[..bytes.len().min(self.max as usize)];
        if self.len + bytes.len() as u64 > self.max {
            let mut old = self.path.clone().into_os_string();
            old.push(".1");
            if let Err(e) = fs::rename(&self.path, &old) {
                log::warn!("rotate plugin log {}: {e}", self.path.display());
            }
            self.reopen(true);
        }
        let Some(f) = &mut self.file else { return };
        match f.write_all(bytes) {
            Ok(()) => self.len += bytes.len() as u64,
            Err(e) => {
                log::warn!("plugin log {}: {e}", self.path.display());
                self.file = None;
            }
        }
    }

    pub(crate) fn note(&mut self, msg: &str) {
        self.write(format!("[milkrice] {msg}\n").as_bytes());
    }
}

fn path_parent(p: &Path) -> io::Result<&Path> {
    p.parent().ok_or_else(|| io::Error::other("log path has no folder"))
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: fcntl on a descriptor this process owns; no memory is passed.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    // SAFETY: as above.
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Whether `fd` is ready for `events` (or hung up) within `timeout`.
fn wait_fd(fd: RawFd, events: libc::c_short, timeout: Duration) -> io::Result<bool> {
    let mut p = libc::pollfd { fd, events, revents: 0 };
    let ms = libc::c_int::try_from(timeout.as_millis()).unwrap_or(libc::c_int::MAX);
    // SAFETY: one valid pollfd, and its count is 1.
    let r = unsafe { libc::poll(&mut p, 1, ms) };
    if r < 0 {
        let e = io::Error::last_os_error();
        return if e.kind() == io::ErrorKind::Interrupted { Ok(false) } else { Err(e) };
    }
    Ok(r > 0)
}

/// Signal a whole plugin process group. A group that no longer exists is not an error.
pub(crate) fn killpg(pgid: i32, sig: libc::c_int) -> io::Result<()> {
    // 0 and 1 would mean our own group and init's.
    if pgid <= 1 {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    // SAFETY: plain syscall with integer arguments.
    if unsafe { libc::killpg(pgid, sig) } < 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::ESRCH) {
            return Err(e);
        }
    }
    Ok(())
}

/// Whether the child has exited, without reaping it: the group is killed before the leader is
/// reaped, so its pgid can't be reused by an unrelated process in between.
pub(crate) fn exited(pid: i32) -> io::Result<bool> {
    // SAFETY: an all-zero siginfo_t is valid, and waitid only writes into it.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let id = libc::id_t::try_from(pid).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: `info` is a valid, writable siginfo_t.
    let r = unsafe { libc::waitid(libc::P_PID, id, &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT) };
    if r < 0 {
        let e = io::Error::last_os_error();
        // Already reaped, so certainly gone.
        return if e.raw_os_error() == Some(libc::ECHILD) { Ok(true) } else { Err(e) };
    }
    // With WNOHANG and no exited child, waitid leaves `info` as it was: zeroed.
    Ok(info.si_signo == libc::SIGCHLD)
}

fn lower_priority(pid: i32) {
    let Ok(who) = libc::id_t::try_from(pid) else { return };
    // SAFETY: plain syscall with integer arguments.
    if unsafe { libc::setpriority(libc::PRIO_PROCESS, who, 10) } < 0 {
        // A plugin at normal priority still works; it just competes with transcription.
        log::warn!("could not lower plugin priority: {}", io::Error::last_os_error());
    }
    background(who);
}

/// Background priority also throttles the plugin's disk I/O, so an export can't slow recording.
#[cfg(target_os = "macos")]
fn background(who: libc::id_t) {
    // SAFETY: plain syscall with integer arguments.
    if unsafe { libc::setpriority(libc::PRIO_DARWIN_PROCESS, who, libc::PRIO_DARWIN_BG) } < 0 {
        log::warn!("could not set plugin background priority: {}", io::Error::last_os_error());
    }
}

#[cfg(not(target_os = "macos"))]
fn background(_: libc::id_t) {}

/// A process's start time, which tells a live process from a later one that reused its pid.
pub(crate) fn start_time(pid: i32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // Field 22, counted after the parenthesised command name, which may contain spaces.
        stat.rsplit_once(')')?.1.split_whitespace().nth(19)?.parse().ok()
    }
    #[cfg(target_os = "macos")]
    {
        // SAFETY: an all-zero proc_bsdinfo is valid; proc_pidinfo writes at most its size.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).ok()?;
        // SAFETY: `info` is writable for `size` bytes.
        let n = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&mut info as *mut libc::proc_bsdinfo).cast(), size) };
        (n == size).then(|| info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
    }
}

#[derive(Serialize, Deserialize)]
struct RunPid {
    pgid: i32,
    start: u64,
}

fn write_run_pid(data: &Path, pgid: i32) -> io::Result<()> {
    // Gone already: there is nothing left to sweep.
    let Some(start) = start_time(pgid) else { return Ok(()) };
    let tmp = data.join("run.pid.tmp");
    fs::write(&tmp, serde_json::to_vec(&RunPid { pgid, start })?)?;
    fs::rename(tmp, data.join(RUN_PID))
}

pub(crate) fn clear_run_pid(data: &Path) {
    match fs::remove_file(data.join(RUN_PID)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => log::warn!("remove {}: {e}", data.join(RUN_PID).display()),
        _ => {}
    }
}

/// Kill the plugin groups a previous run of the app left behind (after a crash or SIGKILL),
/// each only if its leader is still the process that was started.
pub(crate) fn sweep(plugin_data: &Path) {
    let dirs = match fs::read_dir(plugin_data) {
        Ok(d) => d,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return,
        Err(e) => return log::warn!("plugin sweep: {}: {e}", plugin_data.display()),
    };
    for dir in dirs.flatten() {
        let path = dir.path().join(RUN_PID);
        let text = match fs::read(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                log::warn!("plugin sweep: {}: {e}", path.display());
                continue;
            }
        };
        match serde_json::from_slice::<RunPid>(&text) {
            Ok(r) if start_time(r.pgid) == Some(r.start) => {
                log::warn!("killing plugin process group {} left by an earlier run", r.pgid);
                warn_err("kill a leftover plugin", killpg(r.pgid, libc::SIGKILL));
            }
            Ok(_) => {}
            Err(e) => log::warn!("plugin sweep: {}: {e}", path.display()),
        }
        clear_run_pid(&dir.path());
    }
}

pub(crate) fn warn_err(what: &str, r: io::Result<()>) {
    if let Err(e) = r {
        log::warn!("{what}: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("milkrice-proc-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn group_alive(pgid: i32) -> bool {
        // SAFETY: signal 0 only checks for existence.
        unsafe { libc::killpg(pgid, 0) == 0 }
    }

    fn sh(script: &str) -> Child {
        Command::new("/bin/sh").args(["-c", script]).process_group(0).stdin(Stdio::null()).spawn().unwrap()
    }

    #[test]
    fn the_sweep_kills_a_recorded_group_and_spares_a_reused_pid() {
        let root = temp();
        let mut child = sh("trap '' HUP TERM; while :; do sleep 1; done");
        let pgid = child.id() as i32;
        let data = root.join("left-behind");
        fs::create_dir_all(&data).unwrap();
        write_run_pid(&data, pgid).unwrap();
        let mut other = sh("sleep 30");
        let other_pgid = other.id() as i32;
        let wrong = root.join("reused");
        fs::create_dir_all(&wrong).unwrap();
        let start = start_time(other_pgid).unwrap();
        fs::write(wrong.join(RUN_PID), serde_json::to_vec(&RunPid { pgid: other_pgid, start: start + 1 }).unwrap()).unwrap();

        sweep(&root);
        child.wait().unwrap();
        assert!(!group_alive(pgid));
        assert!(group_alive(other_pgid), "a different process with the recorded pid is left alone");
        assert!(!data.join(RUN_PID).exists() && !wrong.join(RUN_PID).exists());
        killpg(other_pgid, libc::SIGKILL).unwrap();
        other.wait().unwrap();
        let _ = fs::remove_dir_all(root); // best effort: a temp folder
    }

    #[test]
    fn exit_is_seen_without_reaping_so_the_group_can_still_be_killed() {
        let mut child = sh("sleep 30 & exit 3");
        let pgid = child.id() as i32;
        let until = Instant::now() + Duration::from_secs(5);
        while !exited(pgid).unwrap() {
            assert!(Instant::now() < until, "exit not seen");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(exited(pgid).unwrap(), "still waitable: not reaped");
        assert!(group_alive(pgid), "the background sleep keeps the group");
        killpg(pgid, libc::SIGKILL).unwrap();
        assert_eq!(child.try_wait().unwrap().and_then(|s| s.code()), Some(3));
        let until = Instant::now() + Duration::from_secs(5);
        while group_alive(pgid) {
            assert!(Instant::now() < until, "group still alive");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn killpg_refuses_our_own_group_and_init() {
        assert!(killpg(0, 0).is_err());
        assert!(killpg(1, 0).is_err());
    }

    #[test]
    fn the_log_rotates_once_and_stays_under_twice_its_cap() {
        let root = temp();
        let path = root.join("plugin-logs").join("flood.log");
        let mut l = LogFile::open(&path, 1000);
        for _ in 0..100 {
            l.write(&[b'e'; 300]);
        }
        l.write(&[b'e'; 5000]);
        let size = |p: &Path| fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        let rotated = root.join("plugin-logs").join("flood.log.1");
        assert!(size(&path) <= 1000 && size(&rotated) <= 1000, "{} + {}", size(&path), size(&rotated));
        assert!(size(&rotated) > 0);
        let _ = fs::remove_dir_all(root); // best effort: a temp folder
    }
}
