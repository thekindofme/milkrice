//! The plugin host: runs each plugin as its own process, tells it which meetings changed, and
//! answers its requests. See `docs/plugins/DESIGN.md`.
//!
//! No Milkrice thread ever waits on a plugin. [`Host::changed`] only updates a map under a
//! short lock; one supervisor thread owns every timer, kill and restart; each running plugin has
//! its own reader, writer and stderr threads that poll with a short tick. With no plugin
//! enabled the host has no threads and opens no files.
pub mod builtin;
mod changed;
mod proc;
pub mod protocol;
mod supervise;

use crate::store::Change;
use anyhow::{bail, Result};
use crossbeam_channel::{select, Receiver, Sender};
use parking_lot::Mutex;
use proc::{Ctx, Job, Note, Out, Running, Tagged};
use protocol::{StatusKind, ToPlugin, With};
use serde_json::Value;
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use supervise::{Act, Machine};

/// A plugin's id: `[a-z0-9-]{1,40}`. It names the plugin's data and log files.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PluginId(String);

impl PluginId {
    pub fn new(id: &str) -> Result<Self> {
        let ok = (1..=40).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !ok {
            bail!("plugin id {id:?} must be 1 to 40 of a-z, 0-9 and -");
        }
        Ok(Self(id.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// How to start a plugin.
#[derive(Debug, Clone)]
pub struct PluginSpec {
    pub id: PluginId,
    /// An absolute path: the host never searches `PATH`.
    pub program: PathBuf,
    pub args: Vec<OsString>,
    /// Ours. The breaker never switches a built-in off for good.
    pub builtin: bool,
}

/// A plugin request the app answers.
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    MeetingGet { meeting_id: String, with: Vec<With> },
    FileWritten { meeting_id: String, path: PathBuf },
}

/// Answers plugin requests. It runs on the asking plugin's own reader thread, so it may block
/// (on the database's busy timeout, say) without holding up anything else.
pub type Serve = dyn Fn(&PluginId, Request) -> Result<Value> + Send + Sync;

/// Told whenever a plugin's status changes, which includes each report on its work. It runs on
/// the host's supervisor thread, so it must return at once: post a message, never wait.
pub type Nudge = dyn Fn(&PluginId, &Status) + Send + Sync;

/// Every limit the host enforces. The app uses [`Limits::DEFAULT`]; tests shrink copies.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// From spawn to `ready`.
    pub handshake: Duration,
    /// From `meeting.changed` to `done`.
    pub event: Duration,
    /// Attempts at one event before it is reported as failed.
    pub event_tries: u32,
    /// Pending input the plugin hasn't read for this long means it is stuck.
    pub stuck: Duration,
    /// From `shutdown` to SIGKILL.
    pub grace: Duration,
    /// Waiting for a killed process to be reapable.
    pub reap: Duration,
    /// An on-event plugin with nothing to do is stopped after this.
    pub idle: Duration,
    /// Quiet time after an edit before a plugin hears of it.
    pub debounce: Duration,
    pub backoff: [Duration; 4],
    pub crash_window: Duration,
    pub crash_max: usize,
    pub handshake_max: usize,
    pub bad_window: Duration,
    pub bad_max: usize,
    pub line_max: usize,
    /// Per log file; one rotated file is kept beside it.
    pub log_max: u64,
    /// How often a waiting thread looks up to see whether it should stop.
    pub tick: Duration,
}

impl Limits {
    pub const DEFAULT: Limits = Limits {
        handshake: Duration::from_secs(3),
        event: Duration::from_secs(60),
        event_tries: 3,
        stuck: Duration::from_secs(5),
        grace: Duration::from_secs(2),
        reap: Duration::from_secs(1),
        idle: Duration::from_secs(30),
        debounce: Duration::from_millis(1500),
        backoff: [Duration::from_secs(1), Duration::from_secs(5), Duration::from_secs(30), Duration::from_secs(60)],
        crash_window: Duration::from_secs(600),
        crash_max: 5,
        handshake_max: 2,
        bad_window: Duration::from_secs(60),
        bad_max: 10,
        // JSON escaping can double a 64 KB note section.
        line_max: 256 * 1024,
        log_max: 1024 * 1024,
        tick: Duration::from_millis(250),
    };

    /// The longest one meeting can take, retries and a restart included, before the host says
    /// how it ended.
    pub fn longest_event(&self) -> Duration {
        (self.event + self.handshake + self.backoff[self.backoff.len() - 1]) * self.event_tries
    }
}

/// Why a plugin stopped working.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    SpawnFailed,
    Handshake,
    Crashed,
    BadMessages,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Enabled, with no process: it starts on its next event.
    Idle,
    Starting,
    Ready,
    Stopping,
    /// Waiting to restart.
    Failed { reason: Reason },
    /// Switched off until it is enabled again.
    Off { reason: Reason },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Report {
    /// The plugin's own `status` message.
    Plugin { kind: StatusKind, meeting_id: Option<String>, error: Option<String> },
    /// The plugin never finished this meeting, after every attempt.
    EventFailed { meeting_id: String },
}

/// How a meeting asked for with [`Host::run_now`] ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Written(PathBuf),
    NotWritten,
    /// The plugin's error, or why the host gave up on the meeting.
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub state: State,
    pub last: Option<Report>,
    /// How many reports there have been, so a repeat of the same report is still news.
    pub reports: u64,
    /// Bad messages in the current window.
    pub bad_messages: usize,
}

pub struct HostConfig {
    /// The data folder: plugins get `plugin-data/<id>/`, and the host writes `plugin-logs/<id>.log`.
    pub root: PathBuf,
    pub limits: Limits,
    pub serve: Box<Serve>,
    pub nudge: Box<Nudge>,
}

/// What the app and the supervisor share. Every lock here is held only to read or update
/// memory, never across I/O, so [`Host::changed`] can't wait behind a plugin.
struct Shared {
    limits: Limits,
    root: PathBuf,
    serve: Arc<Serve>,
    nudge: Box<Nudge>,
    /// Lock order: boards, then waiters.
    waiters: Mutex<Vec<Waiter>>,
    active: AtomicBool,
    /// Take it with [`Shared::boards`], which first applies queued changes.
    boards: Mutex<Vec<Board>>,
    /// Changes not yet applied to the boards. A publish only queues here, so it doesn't wait
    /// for a supervisor that was preempted while holding the boards lock.
    changes: (Sender<Queued>, Receiver<Queued>),
    wake: (Sender<()>, Receiver<()>),
    /// When the sleeping supervisor will wake anyway, in nanoseconds after `epoch`; `AWAKE`
    /// while it runs. A change due later needs no wake-up: waking a thread on every keystroke
    /// lets it preempt the thread that published.
    asleep_until: AtomicU64,
    epoch: Instant,
    cmds: (Sender<Cmd>, Receiver<Cmd>),
    notes: (Sender<Tagged>, Receiver<Tagged>),
}

const AWAKE: u64 = u64::MAX;
const CHANGE_QUEUE: usize = 4096;

/// A published change and when it was published.
type Queued = (Change, Instant);

impl Shared {
    fn boards(&self) -> parking_lot::MutexGuard<'_, Vec<Board>> {
        let mut boards = self.boards.lock();
        for (c, at) in self.changes.1.try_iter() {
            push_all(&mut boards, &c, at, self.limits.debounce);
        }
        boards
    }

    fn nanos(&self, t: Instant) -> u64 {
        u64::try_from(t.saturating_duration_since(self.epoch).as_nanos()).unwrap_or(AWAKE - 1)
    }
}

fn push_all(boards: &mut [Board], c: &Change, at: Instant, debounce: Duration) {
    for b in boards {
        b.map.push(c, at, debounce);
        b.new_change = true;
    }
}

struct Board {
    map: changed::ChangedMap,
    /// Shared, so that nothing large is copied or serialized under the boards lock.
    settings: Arc<Value>,
    /// Settings not yet sent to the running process. Newest wins, so typing never queues.
    unsent: proc::Unsent,
    status: Status,
    id: PluginId,
    new_change: bool,
}

/// Someone waiting for meetings asked for with [`Host::run_now`].
struct Waiter {
    slot: usize,
    /// Only an event that started at or after this answers: one already under way may have
    /// read the meeting before the change the caller is waiting for.
    since: Instant,
    meetings: HashSet<String>,
    tx: Sender<(String, Outcome)>,
}

enum Cmd {
    Enable(Arc<PluginSpec>),
    Shutdown(Instant),
}

enum Sup {
    NotStarted,
    Running(JoinHandle<()>),
    Closed,
}

pub struct Host {
    shared: Arc<Shared>,
    sup: Mutex<Sup>,
}

impl Host {
    /// Kills plugin processes a crashed earlier run left behind, then waits for [`Host::enable`].
    pub fn new(cfg: HostConfig) -> Self {
        proc::sweep(&cfg.root.join("plugin-data"));
        let shared = Shared {
            limits: cfg.limits,
            root: cfg.root,
            serve: Arc::from(cfg.serve),
            nudge: cfg.nudge,
            waiters: Mutex::new(Vec::new()),
            active: AtomicBool::new(false),
            boards: Mutex::new(Vec::new()),
            changes: crossbeam_channel::bounded(CHANGE_QUEUE),
            wake: crossbeam_channel::bounded(1),
            asleep_until: AtomicU64::new(AWAKE),
            epoch: Instant::now(),
            cmds: crossbeam_channel::unbounded(),
            // Bounded, so a chatty plugin's reader blocks (and the plugin with it) instead of
            // growing the host's memory.
            notes: crossbeam_channel::bounded(64),
        };
        Self { shared: Arc::new(shared), sup: Mutex::new(Sup::NotStarted) }
    }

    /// Add a plugin. It starts on its first event.
    pub fn enable(&self, spec: PluginSpec, settings: Value) -> Result<()> {
        let mut sup = self.sup.lock();
        match *sup {
            Sup::Closed => bail!("the plugin host has shut down"),
            // Started before anything is added, so a failed start leaves no half-enabled plugin.
            Sup::NotStarted => {
                let shared = self.shared.clone();
                *sup = Sup::Running(std::thread::Builder::new().name("plugin supervisor".into()).spawn(move || supervise(&shared))?);
            }
            Sup::Running(_) => {}
        }
        let mut boards = self.shared.boards();
        if boards.iter().any(|b| b.id == spec.id) {
            bail!("plugin {} is already enabled", spec.id.as_str());
        }
        let status = Status { state: State::Idle, last: None, reports: 0, bad_messages: 0 };
        let id = spec.id.clone();
        boards.push(Board { map: Default::default(), settings: Arc::new(settings), unsent: Default::default(), status, id, new_change: false });
        // Sent under the boards lock, so the supervisor's slots stay in the boards' order.
        self.shared.cmds.0.send(Cmd::Enable(Arc::new(spec)))?;
        drop(boards);
        self.shared.active.store(true, Ordering::Release);
        Ok(())
    }

    /// From the Store's change hook. Never blocks on a plugin, and with no plugin enabled does
    /// nothing at all.
    pub fn changed(&self, c: &Change) {
        if !self.shared.active.load(Ordering::Acquire) {
            return;
        }
        let now = Instant::now();
        let debounce = self.shared.limits.debounce;
        if let Err(e) = self.shared.changes.0.try_send((c.clone(), now)) {
            // Full: the supervisor is far behind, so wait for the lock rather than lose this.
            let (c, at) = e.into_inner();
            push_all(&mut self.shared.boards(), &c, at, debounce);
        }
        let due = match c {
            Change::Content(_) => now + debounce,
            Change::Stopped(_) => now,
            // Only holds the meeting back, and the queue is applied before anything due is taken.
            Change::Started(_) => return,
        };
        // After the push, so a supervisor that went to sleep before it is woken.
        if self.shared.nanos(due) < self.shared.asleep_until.load(Ordering::SeqCst) {
            // Full means a wake-up is already pending.
            let _ = self.shared.wake.0.try_send(());
        }
    }

    /// Deliver these meetings to the plugin now, with no debounce, one at a time as usual. Each
    /// one's outcome arrives on the returned channel; a meeting being recorded is answered
    /// `NotWritten` at once. The channel closes if the host shuts down first.
    pub fn run_now(&self, id: &PluginId, meetings: &[String]) -> Result<Receiver<(String, Outcome)>> {
        if !self.shared.active.load(Ordering::Acquire) {
            bail!("the plugin host has shut down");
        }
        let (tx, rx) = crossbeam_channel::unbounded();
        let now = Instant::now();
        let mut boards = self.shared.boards();
        let Some(slot) = boards.iter().position(|b| &b.id == id) else { bail!("plugin {} is not enabled", id.as_str()) };
        let b = &mut boards[slot];
        let mut wanted = HashSet::new();
        for m in meetings {
            if b.map.push_now(m, now) {
                wanted.insert(m.clone());
            } else if tx.send((m.clone(), Outcome::NotWritten)).is_err() {
                log::warn!("run_now: receiver gone");
            }
        }
        b.new_change = true;
        if !wanted.is_empty() {
            self.shared.waiters.lock().push(Waiter { slot, since: now, meetings: wanted, tx });
        }
        drop(boards);
        // Full means a wake-up is already pending.
        let _ = self.shared.wake.0.try_send(());
        Ok(rx)
    }

    /// Newest wins: a burst of changes reaches the plugin as its last value, without a restart.
    pub fn set_settings(&self, id: &PluginId, settings: Value) -> Result<()> {
        let new = Arc::new(settings);
        let mut boards = self.shared.boards();
        let Some(b) = boards.iter_mut().find(|b| &b.id == id) else { bail!("plugin {} is not enabled", id.as_str()) };
        let replaced = (b.unsent.lock().replace(new.clone()), std::mem::replace(&mut b.settings, new));
        drop(boards);
        drop(replaced);
        Ok(())
    }

    pub fn status(&self, id: &PluginId) -> Option<Status> {
        self.shared.boards().iter().find(|b| &b.id == id).map(|b| b.status.clone())
    }

    /// Ask every plugin to stop, SIGKILL every group at `deadline` or after the grace period,
    /// whichever is first, and wait for the reaping. Plugins add at most the grace plus the reap
    /// time to quitting.
    pub fn shutdown(&self, deadline: Instant) {
        self.shared.active.store(false, Ordering::Release);
        let h = match std::mem::replace(&mut *self.sup.lock(), Sup::Closed) {
            Sup::Running(h) => h,
            _ => return,
        };
        if self.shared.cmds.0.send(Cmd::Shutdown(deadline)).is_err() {
            log::warn!("plugin supervisor already gone");
        }
        let l = self.shared.limits;
        let until = deadline.min(Instant::now() + l.grace) + l.reap + l.tick * 2;
        if !join_by(vec![h], until).is_empty() {
            log::warn!("plugin supervisor did not stop in time");
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.shutdown(Instant::now() + self.shared.limits.grace);
    }
}

/// Join the threads that finish by `until`; returns the ones that didn't, now detached.
fn join_by(mut threads: Vec<JoinHandle<()>>, until: Instant) -> Vec<JoinHandle<()>> {
    loop {
        let (done, rest): (Vec<_>, Vec<_>) = threads.into_iter().partition(|h| h.is_finished());
        for h in done {
            if h.join().is_err() {
                log::error!("a plugin host thread panicked");
            }
        }
        threads = rest;
        if threads.is_empty() || Instant::now() >= until {
            return threads;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The supervisor's view of one plugin, in the same order as the boards.
struct Slot {
    spec: Arc<PluginSpec>,
    machine: Machine,
    run: Option<Running>,
    spawning: bool,
    gen: u64,
    flight: Option<Flight>,
}

/// The event in flight and what the plugin has said about it so far.
struct Flight {
    meeting_id: String,
    started: Instant,
    outcome: Outcome,
}

struct Supervisor<'a> {
    shared: &'a Shared,
    slots: Vec<Slot>,
    /// Threads of stopped processes, joined once they notice.
    retired: Vec<JoinHandle<()>>,
    closing: Option<Instant>,
}

fn supervise(shared: &Shared) {
    let mut s = Supervisor { shared, slots: Vec::new(), retired: Vec::new(), closing: None };
    loop {
        let now = Instant::now();
        for i in 0..s.slots.len() {
            s.drive(i, now);
        }
        s.retired = join_by(std::mem::take(&mut s.retired), now);
        if let Some(until) = s.closing {
            let idle = s.slots.iter().all(|p| p.run.is_none() && !p.spawning);
            if (idle && s.retired.is_empty()) || now >= until {
                break;
            }
        }
        let next = s.next_wake(now);
        shared.asleep_until.store(shared.nanos(next), Ordering::SeqCst);
        let wait = next.saturating_duration_since(now);
        let (notes, cmds, wake) = (&shared.notes.1, &shared.cmds.1, &shared.wake.1);
        select! {
            recv(notes) -> n => if let Ok(n) = n { s.note(n) },
            recv(cmds) -> c => match c {
                Ok(Cmd::Enable(spec)) => s.enable(spec),
                Ok(Cmd::Shutdown(deadline)) => s.shutdown(deadline),
                Err(_) => s.shutdown(Instant::now()),
            },
            recv(wake) -> _ => {},
            default(wait) => {},
        }
        shared.asleep_until.store(AWAKE, Ordering::SeqCst);
    }
    s.abandon();
    // Closes every waiter's channel, so nobody waits for meetings that will never run.
    shared.waiters.lock().clear();
}

impl Supervisor<'_> {
    fn enable(&mut self, spec: Arc<PluginSpec>) {
        let machine = Machine::new(self.shared.limits, spec.builtin, Instant::now());
        self.slots.push(Slot { spec, machine, run: None, spawning: false, gen: 0, flight: None });
    }

    fn shutdown(&mut self, deadline: Instant) {
        let l = self.shared.limits;
        let now = Instant::now();
        let kill_at = deadline.min(now + l.grace);
        self.closing = Some(kill_at + l.reap);
        for i in 0..self.slots.len() {
            if let Some(a) = self.slots[i].machine.shutdown(kill_at) {
                self.act(i, a, now);
            }
        }
    }

    /// Past the closing deadline: SIGKILL whatever is left and stop waiting for it.
    fn abandon(&mut self) {
        for p in &mut self.slots {
            if let Some(r) = p.run.take() {
                log::warn!("plugin {} not reaped in time", p.spec.id.as_str());
                proc::warn_err("kill a plugin", crate::pgroup::killpg(r.pgid, libc::SIGKILL));
                r.exit.store(true, Ordering::Relaxed);
                self.retired.extend(r.threads);
            }
        }
        let until = Instant::now() + self.shared.limits.tick * 2;
        if !join_by(std::mem::take(&mut self.retired), until).is_empty() {
            log::warn!("plugin threads still running after shutdown");
        }
    }

    fn next_wake(&self, now: Instant) -> Instant {
        let tick = now + self.shared.limits.tick;
        let mut next = now + Duration::from_secs(3600);
        if self.closing.is_some() || !self.retired.is_empty() {
            next = tick;
        }
        for p in &self.slots {
            if p.run.is_some() || p.spawning {
                next = next.min(tick);
            }
            // A timer already past has been handled by `drive`; waking for it would spin.
            if let Some(t) = p.machine.next_timer().filter(|&t| t > now) {
                next = next.min(t);
            }
        }
        // One board per lock, so a publish waits for at most one map's scan.
        for i in 0..self.slots.len() {
            if let Some(t) = self.shared.boards()[i].map.next_due().filter(|&t| t > now) {
                next = next.min(t);
            }
        }
        next
    }

    fn drive(&mut self, i: usize, now: Instant) {
        let l = self.shared.limits;
        if let Some(r) = &self.slots[i].run {
            let gone = crate::pgroup::exited(r.pgid).unwrap_or_else(|e| {
                log::warn!("waitid on plugin {}: {e}", r.pgid);
                true
            });
            if gone || r.killed_at.is_some_and(|t| now >= t + l.reap) {
                self.finish(i, now);
            } else if r.stdout_closed_at.is_some_and(|t| now >= t + l.tick) {
                // Still running a tick after its stdout closed, so not on its way out: it can
                // never answer again.
                if let Some(a) = self.slots[i].machine.lost_stdout(now) {
                    self.act(i, a, now);
                }
            }
        }
        let closing = self.closing.is_some();
        let p = &mut self.slots[i];
        let (act, hello, event, unsent) = {
            let mut boards = self.shared.boards();
            let b = &mut boards[i];
            if std::mem::take(&mut b.new_change) {
                p.machine.changed(now);
            }
            let work = p.machine.has_retry() || b.map.next_due().is_some_and(|t| t <= now);
            let act = p.machine.tick(now, work);
            let spawn = !closing && p.run.is_none() && !p.spawning && p.machine.wants_spawn(now, work);
            let hello = spawn.then(|| {
                *b.unsent.lock() = None;
                b.settings.clone()
            });
            let event = if closing { None } else { p.machine.next_event(now, || b.map.pop_due(now)) };
            (act, hello, event, b.unsent.clone())
        };
        if let Some(a) = act {
            self.act(i, a, now);
        }
        if let Some(hello) = hello {
            self.spawn(i, hello, unsent, now);
        }
        // Before the next event replaces the flight the ended one is answered from.
        if let Some(ended) = self.slots[i].machine.take_ended() {
            self.answer(i, ended);
        }
        if let Some((id, meeting_id)) = event {
            let flight = Flight { meeting_id: meeting_id.clone(), started: now, outcome: Outcome::NotWritten };
            self.slots[i].flight = Some(flight);
            self.send(i, &ToPlugin::MeetingChanged { id, meeting_id }, now);
        }
        let p = &self.slots[i];
        let status = p.machine.status();
        let changed = {
            let mut boards = self.shared.boards();
            let b = &mut boards[i];
            let changed = b.status != status;
            if changed {
                b.status = status.clone();
            }
            changed
        };
        if changed {
            (self.shared.nudge)(&p.spec.id, &status);
            if let State::Failed { reason: Reason::SpawnFailed | Reason::Handshake } | State::Off { .. } = status.state {
                self.give_up_waiting(i, status.state);
            }
        }
    }

    /// A plugin that can't start would keep callers of `run_now` waiting for every retry. Their
    /// meetings stay queued and still run once it starts.
    fn give_up_waiting(&self, i: usize, state: State) {
        let why = match state {
            State::Off { .. } => "the plugin is switched off",
            _ => "the plugin didn't start",
        };
        self.shared.waiters.lock().retain(|w| {
            if w.slot == i {
                for m in &w.meetings {
                    // A closed channel means nobody is waiting any more.
                    let _ = w.tx.send((m.clone(), Outcome::Failed(why.into())));
                }
            }
            w.slot != i
        });
    }

    /// Tell whoever asked for the meeting how its event ended.
    fn answer(&mut self, i: usize, ended: supervise::Ended) {
        let (meeting_id, failed) = match ended {
            supervise::Ended::Done(m) => (m, None),
            supervise::Ended::Failed(m) => (m, Some("it didn't finish in time".to_string())),
        };
        let Some(flight) = self.slots[i].flight.take().filter(|f| f.meeting_id == meeting_id) else { return };
        let outcome = failed.map_or(flight.outcome, Outcome::Failed);
        self.shared.waiters.lock().retain_mut(|w| {
            let mine = w.slot == i && w.since <= flight.started && w.meetings.remove(&meeting_id);
            // A closed channel means nobody is waiting any more.
            let open = !mine || w.tx.send((meeting_id.clone(), outcome.clone())).is_ok();
            open && !w.meetings.is_empty()
        });
    }

    fn spawn(&mut self, i: usize, settings: Arc<Value>, unsent: proc::Unsent, now: Instant) {
        let sh = self.shared;
        let p = &mut self.slots[i];
        p.gen += 1;
        let data = sh.root.join("plugin-data").join(p.spec.id.as_str());
        let log = sh.root.join("plugin-logs").join(format!("{}.log", p.spec.id.as_str()));
        let ctx = Ctx { tx: sh.notes.0.clone(), slot: i, gen: p.gen, exit: Arc::new(AtomicBool::new(false)), tick: sh.limits.tick };
        let job = Job { spec: p.spec.clone(), data, log, settings, unsent, serve: sh.serve.clone(), limits: sh.limits, ctx };
        let (wait, reap) = (sh.limits.handshake, sh.limits.reap);
        // Off the supervisor: exec and the first disk access can be slow.
        let started = std::thread::Builder::new().name(format!("plugin {} spawn", p.spec.id.as_str())).spawn(move || {
            let ctx = job.ctx.clone();
            let note = Tagged { slot: ctx.slot, gen: ctx.gen, note: Note::Spawned(proc::start(job)) };
            if let Err(e) = ctx.tx.send_timeout(note, wait) {
                if let Note::Spawned(Ok(run)) = e.into_inner().note {
                    run.abandon(reap);
                }
            }
        });
        match started {
            Ok(h) => {
                self.retired.push(h);
                p.spawning = true;
                p.machine.spawning(now);
            }
            Err(e) => {
                log::warn!("plugin {}: could not start a thread: {e}", p.spec.id.as_str());
                p.machine.spawning(now);
                p.machine.spawn_failed(now);
            }
        }
    }

    /// The process is gone: kill what is left of its group, then reap it.
    fn finish(&mut self, i: usize, now: Instant) {
        let p = &mut self.slots[i];
        let Some(mut r) = p.run.take() else { return };
        proc::warn_err("kill a plugin's group", crate::pgroup::killpg(r.pgid, libc::SIGKILL));
        let how = match r.child.try_wait() {
            Ok(Some(s)) => s.to_string(),
            Ok(None) => "not reaped after SIGKILL; abandoned".to_string(),
            Err(e) => format!("not reaped: {e}"),
        };
        r.log.lock().note(&format!("process ended: {how}"));
        r.exit.store(true, Ordering::Relaxed);
        self.retired.extend(r.threads);
        proc::clear_run_pid(&self.shared.root.join("plugin-data").join(p.spec.id.as_str()));
        p.machine.exited(now);
    }

    fn act(&mut self, i: usize, a: Act, now: Instant) {
        let p = &mut self.slots[i];
        if a == Act::Forget {
            // A new generation, so `note` kills whatever the old spawn thread reports.
            p.spawning = false;
            p.gen += 1;
            return;
        }
        let Some(r) = &mut p.run else { return };
        match a {
            Act::Kill => {
                proc::warn_err("kill a plugin", crate::pgroup::killpg(r.pgid, libc::SIGKILL));
                r.killed_at.get_or_insert(now);
            }
            Act::Shutdown => {
                let sent = r.out.try_send(Out::Line(ToPlugin::Shutdown.line())).and_then(|()| r.out.try_send(Out::End));
                if sent.is_err() {
                    proc::warn_err("kill a plugin", crate::pgroup::killpg(r.pgid, libc::SIGKILL));
                    r.killed_at.get_or_insert(now);
                }
            }
            Act::Forget => {}
        }
    }

    fn send(&mut self, i: usize, m: &ToPlugin, now: Instant) {
        let Some(r) = &self.slots[i].run else { return };
        // A full queue means the plugin hasn't been reading.
        if r.out.try_send(Out::Line(m.line())).is_err() {
            if let Some(a) = self.slots[i].machine.stuck(now) {
                self.act(i, a, now);
            }
        }
    }

    fn note(&mut self, t: Tagged) {
        let now = Instant::now();
        let current = self.slots.get(t.slot).is_some_and(|p| p.gen == t.gen);
        if !current {
            if let Note::Spawned(Ok(run)) = t.note {
                run.abandon(self.shared.limits.reap);
            }
            return;
        }
        let i = t.slot;
        let p = &mut self.slots[i];
        let act = match t.note {
            Note::Spawned(Ok(run)) => {
                p.spawning = false;
                p.run = Some(run);
                if p.machine.spawned(now) {
                    None
                } else {
                    Some(Act::Kill)
                }
            }
            Note::Spawned(Err(e)) => {
                p.spawning = false;
                log::warn!("plugin {} could not start: {e}", p.spec.id.as_str());
                p.machine.spawn_failed(now);
                None
            }
            Note::Msg(m) => {
                let r = match m {
                    protocol::FromPlugin::Ready => p.machine.ready(now),
                    protocol::FromPlugin::Done { id } => p.machine.done(id, now),
                    protocol::FromPlugin::Status { kind, meeting_id, error } => {
                        if let Some(f) = p.flight.as_mut().filter(|f| meeting_id.as_ref() == Some(&f.meeting_id)) {
                            match kind {
                                StatusKind::Failed => f.outcome = Outcome::Failed(error.clone().unwrap_or_else(|| "the plugin failed".into())),
                                StatusKind::NothingToWrite => f.outcome = Outcome::NotWritten,
                                StatusKind::Ok | StatusKind::Wrote => {}
                            }
                        }
                        p.machine.report(kind, meeting_id, error);
                        Ok(())
                    }
                    // Requests and logs are handled on the reader thread.
                    _ => Ok(()),
                };
                match r {
                    Ok(()) => None,
                    Err(bad) => {
                        if let Some(run) = &p.run {
                            run.log.lock().note(&format!("bad message: {bad}"));
                        }
                        p.machine.bad(now)
                    }
                }
            }
            Note::Written { meeting_id, path } => {
                if let Some(f) = p.flight.as_mut().filter(|f| f.meeting_id == meeting_id) {
                    f.outcome = Outcome::Written(path);
                }
                None
            }
            Note::Bad => p.machine.bad(now),
            // A process that is exiting closes stdout first; `drive` tells the two apart.
            Note::StdoutClosed => {
                if let Some(r) = &mut p.run {
                    r.stdout_closed_at.get_or_insert(now);
                }
                None
            }
            Note::Stuck => p.machine.stuck(now),
        };
        if let Some(a) = act {
            self.act(i, a, now);
        }
        self.drive(i, now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_ids_are_short_lowercase_names() {
        for ok in ["obsidian", "talk-coach", "a", &"x".repeat(40)] {
            assert!(PluginId::new(ok).is_ok(), "{ok}");
        }
        for bad in ["", "Obsidian", "../x", "a b", "a.b", &"x".repeat(41)] {
            assert!(PluginId::new(bad).is_err(), "{bad}");
        }
    }
}
