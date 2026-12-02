//! Shared by the plugin host test binaries: the `sh` fixtures, a host wired to a fake app, and
//! the checks every test ends with (no process left, threads and descriptors back to baseline).
#![allow(dead_code, reason = "each test binary uses a different part")]
use milkrice_core::plugin::{Host, HostConfig, Limits, PluginId, PluginSpec, Request, Status};
use milkrice_core::store::Change;
use parking_lot::Mutex;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Counts allocations on the calling thread, and live heap bytes across the process.
pub struct Counting;

thread_local! {
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
}
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.with(|n| n.set(n.get() + 1));
        let live = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
        PEAK.fetch_max(live, Ordering::Relaxed);
        // SAFETY: forwards the caller's layout unchanged to the system allocator.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: `ptr` came from `alloc` above, which is the system allocator.
        unsafe { System.dealloc(ptr, layout) }
    }
}

pub fn allocs_here() -> usize {
    ALLOCS.with(|n| n.get())
}

/// Resets the peak to the current live size and returns it.
pub fn reset_peak() -> usize {
    let live = LIVE.load(Ordering::Relaxed);
    PEAK.store(live, Ordering::Relaxed);
    live
}

pub fn peak() -> usize {
    PEAK.load(Ordering::Relaxed)
}

/// Thread and descriptor counts are per process, so the tests in one binary take turns.
pub fn serial() -> parking_lot::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock()
}

/// Small enough that a fault test takes seconds; `handshake` stays real.
pub fn fast() -> Limits {
    Limits {
        event: Duration::from_millis(500),
        stuck: Duration::from_millis(500),
        grace: Duration::from_millis(500),
        idle: Duration::from_secs(30),
        debounce: Duration::ZERO,
        backoff: [Duration::from_millis(100); 4],
        tick: Duration::from_millis(50),
        ..Limits::DEFAULT
    }
}

pub struct Rig {
    pub host: Host,
    pub root: PathBuf,
    pub limits: Limits,
    /// What the fake app was asked, in order.
    pub requests: Arc<Mutex<Vec<Request>>>,
    /// Every status the host passed on, in order.
    pub nudges: Arc<Mutex<Vec<(PluginId, Status)>>>,
}

impl Rig {
    pub fn new(limits: Limits) -> Self {
        let root = std::env::temp_dir().join(format!("milkrice-plugin-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        Self::at(root, limits)
    }

    pub fn at(root: PathBuf, limits: Limits) -> Self {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        let serve = Box::new(move |_: &PluginId, r: Request| {
            let answer = match &r {
                Request::MeetingGet { meeting_id, .. } => serde_json::json!({ "id": meeting_id, "title": "Made-up standup" }),
                Request::FileWritten { .. } => serde_json::Value::Null,
            };
            seen.lock().push(r);
            Ok(answer)
        });
        let nudges = Arc::new(Mutex::new(Vec::new()));
        let told = nudges.clone();
        let nudge = Box::new(move |id: &PluginId, s: &Status| told.lock().push((id.clone(), s.clone())));
        let host = Host::new(HostConfig { root: root.clone(), limits, serve, nudge });
        Self { host, root, limits, requests, nudges }
    }

    pub fn enable(&self, fixture: &str, builtin: bool) -> PluginId {
        self.enable_with(fixture, builtin, serde_json::json!({}))
    }

    pub fn enable_with(&self, fixture: &str, builtin: bool, settings: serde_json::Value) -> PluginId {
        let id = PluginId::new(fixture).unwrap();
        let spec = PluginSpec { id: id.clone(), program: "/bin/sh".into(), args: vec![script(fixture).into()], builtin };
        self.host.enable(spec, settings).unwrap();
        id
    }

    pub fn data(&self, id: &PluginId) -> PathBuf {
        self.root.join("plugin-data").join(id.as_str())
    }

    pub fn read(&self, id: &PluginId, file: &str) -> String {
        std::fs::read_to_string(self.data(id).join(file)).unwrap_or_default()
    }

    /// Every process the fixture recorded starting.
    pub fn pids(&self, id: &PluginId) -> Vec<i32> {
        self.read(id, "pids").lines().filter_map(|l| l.trim().parse().ok()).collect()
    }

    /// Publishes a change; it must return at once, whatever the plugin is doing.
    pub fn publish(&self, c: Change) {
        let t = Instant::now();
        self.host.changed(&c);
        assert!(t.elapsed() < Duration::from_millis(50), "publishing took {:?}", t.elapsed());
    }

    pub fn edit(&self, meeting: &str) {
        self.publish(Change::Content(meeting.into()));
    }

    pub fn status(&self, id: &PluginId) -> Status {
        let t = Instant::now();
        let s = self.host.status(id).unwrap();
        assert!(t.elapsed() < Duration::from_millis(50), "status took {:?}", t.elapsed());
        s
    }

    pub fn wait_for(&self, id: &PluginId, what: &str, timeout: Duration, f: impl Fn(&Status) -> bool) -> Status {
        wait_until(what, timeout, || {
            let s = self.status(id);
            f(&s).then_some(s)
        })
    }

    /// Shuts the host down within its bound and returns how long it took.
    pub fn shutdown(&self) -> Duration {
        let l = self.limits;
        let t = Instant::now();
        self.host.shutdown(t + Duration::from_secs(5));
        let took = t.elapsed();
        assert!(took < l.grace + l.reap + l.tick * 4, "shutdown took {took:?}");
        took
    }
}

pub fn script(fixture: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/plugins").join(fixture).join("run.sh")
}

pub fn wait_until<T>(what: &str, timeout: Duration, mut f: impl FnMut() -> Option<T>) -> T {
    let until = Instant::now() + timeout;
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < until, "timed out after {timeout:?} waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The host's own threads, by name: the test harness starts and ends threads of its own.
pub fn threads() -> usize {
    thread_names().iter().filter(|n| n.starts_with("plugin ")).count()
}

#[cfg(target_os = "linux")]
fn thread_names() -> Vec<String> {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .flatten()
        .filter_map(|t| std::fs::read_to_string(t.path().join("comm")).ok())
        .collect()
}

#[cfg(target_os = "macos")]
fn thread_names() -> Vec<String> {
    const PROC_PIDLISTTHREADS: libc::c_int = 6;
    let pid = std::process::id() as libc::c_int;
    let mut ids = vec![0u64; 4096];
    let bytes = (ids.len() * 8) as libc::c_int;
    // SAFETY: `ids` is writable for `bytes` bytes.
    let n = unsafe { libc::proc_pidinfo(pid, PROC_PIDLISTTHREADS, 0, ids.as_mut_ptr().cast(), bytes) };
    assert!(n > 0, "listing threads failed");
    ids[..n as usize / 8]
        .iter()
        .filter_map(|&id| {
            // SAFETY: an all-zero proc_threadinfo is valid; proc_pidinfo writes at most its size.
            let mut info: libc::proc_threadinfo = unsafe { std::mem::zeroed() };
            let size = std::mem::size_of::<libc::proc_threadinfo>() as libc::c_int;
            // SAFETY: `info` is writable for `size` bytes.
            let got = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTHREADINFO, id, (&mut info as *mut libc::proc_threadinfo).cast(), size) };
            // SAFETY: the kernel NUL-terminates the name within the array.
            (got == size).then(|| unsafe { std::ffi::CStr::from_ptr(info.pth_name.as_ptr()) }.to_string_lossy().into_owned())
        })
        .collect()
}

pub fn fds() -> usize {
    std::fs::read_dir("/dev/fd").unwrap().count()
}

/// Thread and descriptor counts before a test's host existed.
pub struct Baseline {
    threads: usize,
    fds: usize,
}

impl Baseline {
    pub fn take() -> Self {
        Self { threads: threads(), fds: fds() }
    }

    pub fn settled(&self) {
        let what = format!("threads and descriptors back to {} and {}", self.threads, self.fds);
        wait_until(&what, Duration::from_secs(3), || {
            (threads() <= self.threads && fds() <= self.fds).then_some(())
        });
    }
}

/// A live process, not counting a zombie that someone else's init has yet to reap.
pub fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks for existence.
    let exists = unsafe { libc::kill(pid, 0) } == 0;
    #[cfg(target_os = "linux")]
    if exists {
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            return !stat.rsplit_once(')').is_some_and(|(_, rest)| rest.trim_start().starts_with('Z'));
        }
    }
    exists
}

/// Live processes still in the group.
pub fn group_members(pgid: i32) -> Vec<i32> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
            .filter(|&pid| {
                let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { return false };
                let Some((_, rest)) = stat.rsplit_once(')') else { return false };
                let f: Vec<&str> = rest.split_whitespace().collect();
                f.first() != Some(&"Z") && f.get(2).and_then(|g| g.parse().ok()) == Some(pgid)
            })
            .collect()
    }
    #[cfg(target_os = "macos")]
    {
        // SAFETY: signal 0 only checks for existence.
        if unsafe { libc::killpg(pgid, 0) } == 0 {
            vec![pgid]
        } else {
            vec![]
        }
    }
}

/// No process the fixture started is left, in its group or out of it.
pub fn nothing_left(pids: &[i32]) {
    assert!(!pids.is_empty(), "the fixture never started");
    for &pid in pids {
        wait_until(&format!("process {pid} and its group to go"), Duration::from_secs(2), || {
            (!alive(pid) && group_members(pid).is_empty()).then_some(())
        });
    }
}

pub fn edit(c: &str) -> Change {
    Change::Content(c.into())
}
