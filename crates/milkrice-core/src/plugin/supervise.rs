//! One plugin's lifecycle as a pure state machine. Time comes in as an argument, so tests drive
//! it with a synthetic clock; the host's supervisor thread turns its actions into processes.
use super::protocol::{Bad, StatusKind};
use super::{Limits, Reason, Report, State, Status};
use std::collections::VecDeque;
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Retry {
    At(Instant),
    /// A built-in that tripped the breaker waits for the next change instead of being switched off.
    NextChange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    Idle,
    /// Waiting for the spawn thread to report, until the handshake deadline.
    Spawning { until: Instant },
    Starting { until: Instant },
    Ready,
    /// Waiting for the process to go; `then` is where the plugin goes once it has.
    Stopping { kill_at: Instant, killed: bool, then: Then },
    Failed { reason: Reason, retry: Retry },
    Off { reason: Reason },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Then {
    Idle,
    Failed { reason: Reason, retry: Retry },
    Off { reason: Reason },
}

/// What the supervisor must do to the process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Act {
    /// Send `shutdown` and close stdin.
    Shutdown,
    /// SIGKILL the process group.
    Kill,
    /// Stop waiting for the spawn thread: a process it reports later is killed.
    Forget,
}

/// How an event ended, for whoever asked for the meeting with `Host::run_now`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Ended {
    Done(String),
    /// Every attempt was cut short.
    Failed(String),
}

struct Event {
    seq: u64,
    meeting_id: String,
    tries: u32,
    deadline: Instant,
}

pub(crate) struct Machine {
    limits: Limits,
    builtin: bool,
    phase: Phase,
    crashes: VecDeque<Instant>,
    handshakes_failed: usize,
    bad: VecDeque<Instant>,
    backoff: usize,
    event: Option<Event>,
    /// A meeting whose event was cut short, with the attempts it has had.
    retry: Option<(String, u32)>,
    seq: u64,
    idle_since: Instant,
    last: Option<Report>,
    reports: u64,
    ended: Option<Ended>,
}

impl Machine {
    pub(crate) fn new(limits: Limits, builtin: bool, now: Instant) -> Self {
        Self {
            limits,
            builtin,
            phase: Phase::Idle,
            crashes: VecDeque::new(),
            handshakes_failed: 0,
            bad: VecDeque::new(),
            backoff: 0,
            event: None,
            retry: None,
            seq: 0,
            idle_since: now,
            last: None,
            reports: 0,
            ended: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn phase(&self) -> Phase {
        self.phase
    }

    pub(crate) fn status(&self) -> Status {
        let state = match self.phase {
            Phase::Idle => State::Idle,
            Phase::Spawning { .. } | Phase::Starting { .. } => State::Starting,
            Phase::Ready => State::Ready,
            Phase::Stopping { .. } => State::Stopping,
            Phase::Failed { reason, .. } => State::Failed { reason },
            Phase::Off { reason } => State::Off { reason },
        };
        Status { state, last: self.last.clone(), reports: self.reports, bad_messages: self.bad.len() }
    }

    pub(crate) fn has_retry(&self) -> bool {
        self.retry.is_some()
    }

    /// Whether to start a process now, given whether a meeting is waiting.
    pub(crate) fn wants_spawn(&self, now: Instant, work: bool) -> bool {
        work && match self.phase {
            Phase::Idle => true,
            Phase::Failed { retry: Retry::At(t), .. } => now >= t,
            _ => false,
        }
    }

    pub(crate) fn spawning(&mut self, now: Instant) {
        self.phase = Phase::Spawning { until: now + self.limits.handshake };
    }

    /// False when the process is no longer wanted (it was stopped while starting).
    pub(crate) fn spawned(&mut self, now: Instant) -> bool {
        let wanted = matches!(self.phase, Phase::Spawning { .. });
        if wanted {
            self.phase = Phase::Starting { until: now + self.limits.handshake };
        }
        wanted
    }

    pub(crate) fn spawn_failed(&mut self, now: Instant) {
        self.phase = self.crash(now, Reason::SpawnFailed).into();
    }

    pub(crate) fn ready(&mut self, now: Instant) -> Result<(), Bad> {
        match self.phase {
            Phase::Starting { .. } => {
                self.phase = Phase::Ready;
                self.handshakes_failed = 0;
                self.idle_since = now;
                Ok(())
            }
            _ => Err(Bad::Unexpected),
        }
    }

    /// Start the next event if the plugin is free: a cut-short one first, else `pop`'s.
    pub(crate) fn next_event(&mut self, now: Instant, pop: impl FnOnce() -> Option<String>) -> Option<(u64, String)> {
        if self.phase != Phase::Ready || self.event.is_some() {
            return None;
        }
        let (meeting_id, tries) = self.retry.take().or_else(|| pop().map(|id| (id, 0)))?;
        self.seq += 1;
        self.event = Some(Event { seq: self.seq, meeting_id: meeting_id.clone(), tries, deadline: now + self.limits.event });
        Some((self.seq, meeting_id))
    }

    pub(crate) fn done(&mut self, seq: u64, now: Instant) -> Result<(), Bad> {
        match &self.event {
            Some(e) if e.seq == seq => {
                self.ended = self.event.take().map(|e| Ended::Done(e.meeting_id));
                self.backoff = 0;
                self.idle_since = now;
                Ok(())
            }
            _ => Err(Bad::Unexpected),
        }
    }

    pub(crate) fn report(&mut self, kind: StatusKind, meeting_id: Option<String>, error: Option<String>) {
        self.last = Some(Report::Plugin { kind, meeting_id, error });
        self.reports += 1;
    }

    /// The event that ended since the last call, if any.
    pub(crate) fn take_ended(&mut self) -> Option<Ended> {
        self.ended.take()
    }

    pub(crate) fn bad(&mut self, now: Instant) -> Option<Act> {
        self.bad.push_back(now);
        prune(&mut self.bad, now, self.limits.bad_window);
        if self.bad.len() < self.limits.bad_max || !self.alive() {
            return None;
        }
        let then = self.trip(Reason::BadMessages);
        self.kill_now(now, then)
    }

    /// The writer couldn't deliver for too long: restart, and give the event another try.
    pub(crate) fn stuck(&mut self, now: Instant) -> Option<Act> {
        if !self.alive() {
            return None;
        }
        self.cut_event();
        self.kill_now(now, Then::Idle)
    }

    /// The plugin closed stdout but kept running: a crash, whatever it was doing.
    pub(crate) fn lost_stdout(&mut self, now: Instant) -> Option<Act> {
        if !self.alive() {
            return None;
        }
        self.cut_event();
        let then = self.crash(now, Reason::Crashed);
        self.kill_now(now, then)
    }

    /// The process is gone, whether it exited or was killed.
    pub(crate) fn exited(&mut self, now: Instant) {
        self.phase = match self.phase {
            Phase::Stopping { then, .. } => then.into(),
            Phase::Spawning { .. } | Phase::Starting { .. } => self.crash(now, Reason::Handshake).into(),
            Phase::Ready if self.event.is_some() => {
                self.cut_event();
                Phase::Idle
            }
            Phase::Ready => self.crash(now, Reason::Crashed).into(),
            other => other,
        };
    }

    pub(crate) fn tick(&mut self, now: Instant, work: bool) -> Option<Act> {
        match self.phase {
            Phase::Spawning { until } if now >= until => {
                self.phase = self.crash(now, Reason::SpawnFailed).into();
                Some(Act::Forget)
            }
            Phase::Starting { until } if now >= until => {
                let then = self.crash(now, Reason::Handshake);
                self.kill_now(now, then)
            }
            Phase::Ready => match &self.event {
                Some(e) if now >= e.deadline => {
                    // A deadline kill is not a crash: a slow vault must not switch the plugin off.
                    self.cut_event();
                    self.kill_now(now, Then::Idle)
                }
                None if !work && now >= self.idle_since + self.limits.idle => {
                    self.phase = Phase::Stopping { kill_at: now + self.limits.grace, killed: false, then: Then::Idle };
                    Some(Act::Shutdown)
                }
                _ => None,
            },
            Phase::Stopping { kill_at, killed: false, then } if now >= kill_at => {
                self.phase = Phase::Stopping { kill_at, killed: true, then };
                Some(Act::Kill)
            }
            _ => None,
        }
    }

    pub(crate) fn changed(&mut self, now: Instant) {
        if let Phase::Failed { reason, retry: Retry::NextChange } = self.phase {
            self.phase = Phase::Failed { reason, retry: Retry::At(now) };
        }
    }

    /// Stop for good: `shutdown` now, SIGKILL at `kill_at`.
    pub(crate) fn shutdown(&mut self, kill_at: Instant) -> Option<Act> {
        match self.phase {
            Phase::Spawning { .. } | Phase::Starting { .. } | Phase::Ready => {
                self.phase = Phase::Stopping { kill_at, killed: false, then: Then::Idle };
                Some(Act::Shutdown)
            }
            Phase::Stopping { kill_at: k, killed, then } => {
                self.phase = Phase::Stopping { kill_at: k.min(kill_at), killed, then };
                None
            }
            _ => None,
        }
    }

    /// The next time `tick` has something to do, for the supervisor's sleep.
    pub(crate) fn next_timer(&self) -> Option<Instant> {
        match self.phase {
            Phase::Spawning { until } | Phase::Starting { until } => Some(until),
            Phase::Ready => Some(self.event.as_ref().map_or(self.idle_since + self.limits.idle, |e| e.deadline)),
            Phase::Stopping { kill_at, killed: false, .. } => Some(kill_at),
            Phase::Failed { retry: Retry::At(t), .. } => Some(t),
            _ => None,
        }
    }

    /// Whether a process is wanted: starting or running, and not being stopped.
    fn alive(&self) -> bool {
        matches!(self.phase, Phase::Spawning { .. } | Phase::Starting { .. } | Phase::Ready)
    }

    fn kill_now(&mut self, now: Instant, then: Then) -> Option<Act> {
        self.phase = Phase::Stopping { kill_at: now, killed: true, then };
        Some(Act::Kill)
    }

    fn cut_event(&mut self) {
        let Some(e) = self.event.take() else { return };
        let tries = e.tries + 1;
        if tries >= self.limits.event_tries {
            self.last = Some(Report::EventFailed { meeting_id: e.meeting_id.clone() });
            self.reports += 1;
            self.ended = Some(Ended::Failed(e.meeting_id));
        } else {
            self.retry = Some((e.meeting_id, tries));
        }
    }

    /// Count a crash; returns where the plugin goes once the process is gone.
    fn crash(&mut self, now: Instant, reason: Reason) -> Then {
        self.crashes.push_back(now);
        prune(&mut self.crashes, now, self.limits.crash_window);
        if reason == Reason::Handshake {
            self.handshakes_failed += 1;
        }
        if self.crashes.len() >= self.limits.crash_max || self.handshakes_failed >= self.limits.handshake_max {
            return self.trip(reason);
        }
        let wait = self.limits.backoff[self.backoff.min(self.limits.backoff.len() - 1)];
        self.backoff += 1;
        Then::Failed { reason, retry: Retry::At(now + wait) }
    }

    /// The breaker: a third-party plugin goes Off; a built-in waits for the next change.
    fn trip(&mut self, reason: Reason) -> Then {
        self.crashes.clear();
        self.bad.clear();
        self.handshakes_failed = 0;
        self.backoff = 0;
        if self.builtin {
            Then::Failed { reason, retry: Retry::NextChange }
        } else {
            Then::Off { reason }
        }
    }
}

impl From<Then> for Phase {
    fn from(t: Then) -> Self {
        match t {
            Then::Idle => Phase::Idle,
            Then::Failed { reason, retry } => Phase::Failed { reason, retry },
            Then::Off { reason } => Phase::Off { reason },
        }
    }
}

fn prune(times: &mut VecDeque<Instant>, now: Instant, window: std::time::Duration) {
    while times.front().is_some_and(|&t| now.duration_since(t) > window) {
        times.pop_front();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const S: Duration = Duration::from_secs(1);

    fn started(m: &mut Machine, now: Instant) {
        assert!(m.wants_spawn(now, true), "{:?}", m.phase());
        m.spawning(now);
        assert!(m.spawned(now));
        m.ready(now).unwrap();
    }

    fn retry_at(m: &Machine) -> Instant {
        match m.phase() {
            Phase::Failed { retry: Retry::At(t), .. } => t,
            p => panic!("not waiting to retry: {p:?}"),
        }
    }

    #[test]
    fn crashes_back_off_1_5_30_60_then_stay_at_60() {
        let t0 = Instant::now();
        let mut m = Machine::new(Limits { crash_max: 100, ..Limits::DEFAULT }, false, t0);
        let mut now = t0;
        for want in [1, 5, 30, 60, 60] {
            started(&mut m, now);
            m.exited(now);
            let at = retry_at(&m);
            assert_eq!(at - now, S * want);
            assert!(!m.wants_spawn(at - Duration::from_millis(1), true));
            assert!(!m.wants_spawn(at, false), "nothing to do, so no restart");
            now = at;
        }
    }

    #[test]
    fn a_done_event_resets_the_backoff() {
        let t0 = Instant::now();
        let mut m = Machine::new(Limits::DEFAULT, false, t0);
        started(&mut m, t0);
        m.exited(t0);
        let t1 = retry_at(&m);
        started(&mut m, t1);
        let (seq, _) = m.next_event(t1, || Some("m-1".into())).unwrap();
        m.done(seq, t1).unwrap();
        m.exited(t1);
        assert_eq!(retry_at(&m) - t1, S);
    }

    fn crash_every(gap: Duration, builtin: bool) -> Machine {
        let t0 = Instant::now();
        let mut m = Machine::new(Limits { backoff: [Duration::ZERO; 4], ..Limits::DEFAULT }, builtin, t0);
        for i in 0..5 {
            let now = t0 + gap * i;
            started(&mut m, now);
            m.exited(now);
        }
        m
    }

    #[test]
    fn five_crashes_in_ten_minutes_switch_a_plugin_off_and_eleven_minutes_do_not() {
        let m = crash_every(Duration::from_secs(149), false);
        assert_eq!(m.phase(), Phase::Off { reason: Reason::Crashed });
        let m = crash_every(Duration::from_secs(11 * 60 / 4), false);
        assert!(matches!(m.phase(), Phase::Failed { reason: Reason::Crashed, retry: Retry::At(_) }));
    }

    #[test]
    fn a_built_in_is_never_off_and_retries_on_the_next_change() {
        let mut m = crash_every(Duration::from_secs(1), true);
        assert_eq!(m.phase(), Phase::Failed { reason: Reason::Crashed, retry: Retry::NextChange });
        let later = Instant::now() + Duration::from_secs(3600);
        assert!(!m.wants_spawn(later, true));
        m.changed(later);
        assert!(m.wants_spawn(later, true));
    }

    #[test]
    fn a_spawn_that_never_reports_is_given_up_at_the_handshake_deadline() {
        let t0 = Instant::now();
        let l = Limits::DEFAULT;
        let mut m = Machine::new(l, false, t0);
        m.spawning(t0);
        assert_eq!(m.next_timer(), Some(t0 + l.handshake));
        assert_eq!(m.tick(t0 + l.handshake - Duration::from_millis(1), true), None);
        let late = t0 + l.handshake;
        assert_eq!(m.tick(late, true), Some(Act::Forget));
        assert_eq!(m.phase(), Phase::Failed { reason: Reason::SpawnFailed, retry: Retry::At(late + S) });
        assert!(!m.spawned(late), "a late report is not wanted");
    }

    #[test]
    fn two_handshake_failures_in_a_row_switch_it_off() {
        let t0 = Instant::now();
        let mut m = Machine::new(Limits::DEFAULT, false, t0);
        m.spawning(t0);
        assert!(m.spawned(t0));
        assert_eq!(m.tick(t0 + Limits::DEFAULT.handshake, true), Some(Act::Kill));
        m.exited(t0 + Limits::DEFAULT.handshake);
        let t1 = retry_at(&m);
        m.spawning(t1);
        assert!(m.spawned(t1));
        m.exited(t1);
        assert_eq!(m.phase(), Phase::Off { reason: Reason::Handshake });
    }

    #[test]
    fn a_ready_between_handshake_failures_resets_the_count() {
        let t0 = Instant::now();
        let mut m = Machine::new(Limits::DEFAULT, false, t0);
        let mut now = t0;
        for _ in 0..2 {
            m.spawning(now);
            assert!(m.spawned(now));
            m.exited(now);
            now = retry_at(&m);
            started(&mut m, now);
            let (seq, _) = m.next_event(now, || Some("m-1".into())).unwrap();
            m.done(seq, now).unwrap();
            assert_eq!(m.take_ended(), Some(Ended::Done("m-1".into())));
            assert_eq!(m.take_ended(), None);
            m.shutdown(now);
            m.exited(now);
        }
        assert_eq!(m.phase(), Phase::Idle);
    }

    #[test]
    fn deadline_kills_never_count_and_end_in_event_failed_after_three_tries() {
        let t0 = Instant::now();
        let l = Limits::DEFAULT;
        let mut m = Machine::new(l, false, t0);
        let mut now = t0;
        for meeting in 0..5 {
            let id = format!("m-{meeting}");
            for attempt in 0..3 {
                started(&mut m, now);
                let (_, got) = m.next_event(now, || Some(id.clone())).unwrap();
                assert_eq!(got, id, "attempt {attempt} retries the same meeting");
                now += l.event;
                assert_eq!(m.tick(now, true), Some(Act::Kill));
                m.exited(now);
                assert_eq!(m.phase(), Phase::Idle, "not counted as a crash");
                if attempt < 2 {
                    assert_eq!(m.take_ended(), None, "retried, not ended");
                }
            }
            assert_eq!(m.status().last, Some(Report::EventFailed { meeting_id: id.clone() }));
            assert_eq!(m.take_ended(), Some(Ended::Failed(id)));
            assert!(!m.has_retry());
        }
    }

    #[test]
    fn an_exit_during_an_event_retries_it_without_counting_a_crash() {
        let t0 = Instant::now();
        let mut m = Machine::new(Limits { crash_max: 1, ..Limits::DEFAULT }, false, t0);
        started(&mut m, t0);
        m.next_event(t0, || Some("m-1".into())).unwrap();
        m.exited(t0);
        assert_eq!(m.phase(), Phase::Idle);
        assert!(m.has_retry());
    }

    #[test]
    fn closing_stdout_counts_as_a_crash_even_during_an_event() {
        let t0 = Instant::now();
        let mut m = Machine::new(Limits::DEFAULT, false, t0);
        started(&mut m, t0);
        m.next_event(t0, || Some("m-1".into())).unwrap();
        assert_eq!(m.lost_stdout(t0), Some(Act::Kill));
        m.exited(t0);
        assert_eq!(retry_at(&m) - t0, S);
        assert!(m.has_retry(), "the event is tried again");
    }

    #[test]
    fn ten_bad_messages_in_59_seconds_switch_it_off_and_61_seconds_do_not() {
        let run = |span: Duration| {
            let t0 = Instant::now();
            let mut m = Machine::new(Limits::DEFAULT, false, t0);
            started(&mut m, t0);
            let mut act = None;
            for i in 0..10 {
                act = m.bad(t0 + span * i / 9);
            }
            (act, m)
        };
        let (act, mut m) = run(Duration::from_secs(59));
        assert_eq!(act, Some(Act::Kill));
        m.exited(Instant::now());
        assert_eq!(m.phase(), Phase::Off { reason: Reason::BadMessages });
        let (act, m) = run(Duration::from_secs(61));
        assert_eq!(act, None);
        assert_eq!(m.phase(), Phase::Ready);
        assert_eq!(m.status().bad_messages, 9);
    }

    #[test]
    fn an_idle_plugin_is_asked_to_stop_then_killed_after_the_grace() {
        let t0 = Instant::now();
        let l = Limits::DEFAULT;
        let mut m = Machine::new(l, false, t0);
        started(&mut m, t0);
        assert_eq!(m.tick(t0 + l.idle, true), None, "work is waiting");
        assert_eq!(m.tick(t0 + l.idle, false), Some(Act::Shutdown));
        assert_eq!(m.tick(t0 + l.idle + l.grace - Duration::from_millis(1), false), None);
        assert_eq!(m.tick(t0 + l.idle + l.grace, false), Some(Act::Kill));
        assert_eq!(m.tick(t0 + l.idle + l.grace * 2, false), None, "killed once");
        m.exited(t0 + l.idle + l.grace);
        assert_eq!(m.phase(), Phase::Idle);
    }

    #[test]
    fn done_for_the_wrong_event_and_a_second_ready_are_bad() {
        let t0 = Instant::now();
        let mut m = Machine::new(Limits::DEFAULT, false, t0);
        started(&mut m, t0);
        assert_eq!(m.ready(t0), Err(Bad::Unexpected));
        let (seq, _) = m.next_event(t0, || Some("m-1".into())).unwrap();
        assert_eq!(m.next_event(t0, || Some("m-2".into())), None, "one event at a time");
        assert_eq!(m.done(seq + 1, t0), Err(Bad::Unexpected));
        assert_eq!(m.done(seq, t0), Ok(()));
    }

    #[test]
    fn a_repeated_report_still_changes_the_status() {
        let mut m = Machine::new(Limits::DEFAULT, true, Instant::now());
        m.report(StatusKind::Failed, Some("m-1".into()), Some("disk full".into()));
        let first = m.status();
        m.report(StatusKind::Failed, Some("m-1".into()), Some("disk full".into()));
        assert_ne!(m.status(), first, "the app hears of every failure");
    }
}
