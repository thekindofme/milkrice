//! Keeps a session's live captures running. A source that ends or stops delivering (mic
//! unplugged, sound server restarted, output device gone) is reported and restarted until it
//! is back. Restarting can take seconds, so it happens on a thread of its own, away from the
//! audio.
use crate::audio::CaptureHandle;
use crate::session::{CaptureEvent, SessionSink};
use crate::types::AudioSource;
use anyhow::Result;
use crossbeam_channel::{Receiver, RecvTimeoutError};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const SOURCES: [AudioSource; 2] = [AudioSource::Mic, AudioSource::System];
/// How often captures are checked.
const TICK: Duration = Duration::from_millis(500);
/// A source with no frames for this long counts as lost.
const STALL: Duration = Duration::from_secs(3);
/// Wait between attempts to restart a lost source: short at first, as a sound server is back
/// within a second or two, then doubling up to the maximum.
const FIRST_RETRY: Duration = Duration::from_secs(1);
const MAX_RETRY: Duration = Duration::from_secs(10);

/// The running captures of a session, shared by the session, its audio thread and the watcher.
#[derive(Default)]
pub(crate) struct Captures {
    running: Mutex<[Option<CaptureHandle>; 2]>,
    /// When each source last delivered audio.
    heard: Mutex<[Option<Instant>; 2]>,
    stopping: AtomicBool,
}

impl Captures {
    /// Put a started capture in charge of its source. After `stop` it is stopped instead.
    pub fn install(&self, source: AudioSource, new: CaptureHandle) {
        let unwanted = {
            let mut running = self.running.lock();
            if self.stopping.load(Ordering::SeqCst) {
                Some(new)
            } else {
                running[source as usize].replace(new)
            }
        };
        if let Some(old) = unwanted {
            // Tearing down a dead stream can block inside CoreAudio or ScreenCaptureKit.
            std::thread::spawn(move || old.stop());
        }
    }

    pub fn heard(&self, source: AudioSource) {
        self.heard.lock()[source as usize] = Some(Instant::now());
    }

    pub fn is_running(&self, source: AudioSource) -> bool {
        self.running.lock()[source as usize].is_some()
    }

    pub fn stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    /// Stop every capture and keep the watcher from starting another.
    pub fn stop(&self) {
        let handles = {
            let mut running = self.running.lock();
            self.stopping.store(true, Ordering::SeqCst);
            std::mem::take(&mut *running)
        };
        for h in handles.into_iter().flatten() {
            h.stop();
        }
    }
}

struct Loss {
    /// Audio from after this moment means the source is back.
    since: Instant,
    /// The capture ended, so whatever still arrives was sent before.
    ended: bool,
    retry_at: Instant,
    wait: Duration,
}

pub(crate) struct Watcher<S> {
    captures: Arc<Captures>,
    /// Where captures report that they ended.
    errors: Receiver<(AudioSource, String)>,
    start: S,
    sink: Arc<dyn SessionSink>,
    lost: [Option<Loss>; 2],
}

impl<S: Fn(AudioSource) -> Result<CaptureHandle>> Watcher<S> {
    pub fn new(captures: Arc<Captures>, errors: Receiver<(AudioSource, String)>, start: S, sink: Arc<dyn SessionSink>) -> Self {
        Self { captures, errors, start, sink, lost: [None, None] }
    }

    /// A source that couldn't be started; keep trying.
    pub fn missing(&mut self, source: AudioSource) {
        self.lost[source as usize] = Some(Loss::new(true));
    }

    /// Watch until the captures are stopped.
    pub fn run(mut self) {
        while !self.captures.stopping() {
            match self.errors.recv_timeout(TICK) {
                Ok((source, why)) => self.lose(source, &why, true),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            for source in SOURCES {
                self.check(source);
            }
        }
    }

    fn lose(&mut self, source: AudioSource, why: &str, ended: bool) {
        if self.captures.stopping() {
            return;
        }
        log::warn!("{source:?} capture lost: {why}");
        match &mut self.lost[source as usize] {
            // The restarted capture ended as well: the next attempt is already planned.
            Some(loss) => loss.ended = ended,
            lost => {
                *lost = Some(Loss::new(ended));
                self.sink.capture(CaptureEvent::Lost { source });
            }
        }
    }

    fn check(&mut self, source: AudioSource) {
        let heard = self.captures.heard.lock()[source as usize];
        let Some(loss) = self.lost[source as usize].as_mut() else {
            // ScreenCaptureKit may send nothing while nothing plays: a gap in the call audio only
            // counts while the output device is in use.
            let stalled = heard.is_some_and(|t| t.elapsed() > STALL);
            if stalled && (source == AudioSource::Mic || crate::detect::output_in_use()) {
                self.lose(source, "no audio arrives", false);
            }
            return;
        };
        if !loss.ended && heard.is_some_and(|t| t > loss.since) {
            log::info!("{source:?} capture restored");
            self.lost[source as usize] = None;
            self.sink.capture(CaptureEvent::Restored { source });
            return;
        }
        if Instant::now() < loss.retry_at {
            return;
        }
        let started = (self.start)(source);
        loss.retry_at = Instant::now() + loss.wait;
        loss.wait = (loss.wait * 2).min(MAX_RETRY);
        match started {
            Ok(new) => {
                loss.since = Instant::now();
                loss.ended = false;
                // Time to deliver its first frames before it is given up on too.
                loss.retry_at = loss.since + loss.wait.max(STALL);
                self.captures.install(source, new);
            }
            Err(e) => log::warn!("restarting {source:?} capture failed: {e:#}"),
        }
    }
}

impl Loss {
    fn new(ended: bool) -> Self {
        let now = Instant::now();
        Self { since: now, ended, retry_at: now, wait: FIRST_RETRY }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Segment;
    use crossbeam_channel::{bounded, unbounded, Sender};

    struct Events(Sender<CaptureEvent>);

    impl SessionSink for Events {
        fn segment(&self, _: Segment) {}
        fn levels(&self, _: f32, _: f32) {}
        fn warning(&self, _: &str) {}
        fn capture(&self, event: CaptureEvent) {
            self.0.send(event).unwrap();
        }
    }

    fn handle() -> CaptureHandle {
        CaptureHandle::new(|| {})
    }

    const SOON: Duration = Duration::from_secs(5);

    #[test]
    fn a_capture_that_ends_is_started_again_until_audio_is_back() {
        let captures = Arc::new(Captures::default());
        captures.install(AudioSource::Mic, handle());
        let (error, errors) = unbounded();
        let (events, seen) = unbounded();
        let (attempt, attempts) = unbounded();
        // The sound server is still restarting at the first attempt.
        let start = move |source| {
            attempt.send(source).unwrap();
            anyhow::ensure!(attempt.len() > 1, "connection refused");
            Ok(handle())
        };
        let watcher = Watcher::new(captures.clone(), errors, start, Arc::new(Events(events)));
        let thread = std::thread::spawn(move || watcher.run());

        error.send((AudioSource::Mic, "the audio device went away".into())).unwrap();
        assert_eq!(seen.recv_timeout(SOON).unwrap(), CaptureEvent::Lost { source: AudioSource::Mic });
        // Audio from before the loss, still on its way, doesn't count as being back.
        captures.heard(AudioSource::Mic);
        let deadline = Instant::now() + SOON;
        while attempts.len() < 2 {
            assert!(Instant::now() < deadline, "gave up after the first attempt");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(seen.is_empty(), "reported as back before any new audio");
        std::thread::sleep(Duration::from_millis(50));
        captures.heard(AudioSource::Mic);
        assert_eq!(seen.recv_timeout(SOON).unwrap(), CaptureEvent::Restored { source: AudioSource::Mic });
        captures.stop();
        thread.join().unwrap();
    }

    #[test]
    fn stopping_does_not_wait_for_a_restart_and_leaves_nothing_running() {
        let captures = Arc::new(Captures::default());
        let (_error, errors) = unbounded();
        let (events, _seen) = unbounded();
        let (starting, started) = bounded(0);
        let (go, hung) = bounded::<()>(0);
        let (stopped_tx, stopped) = bounded(1);
        let start = move |_| {
            starting.send(()).unwrap();
            hung.recv().unwrap();
            let stopped_tx = stopped_tx.clone();
            Ok(CaptureHandle::new(move || stopped_tx.send(()).unwrap()))
        };
        let mut watcher = Watcher::new(captures.clone(), errors, start, Arc::new(Events(events)));
        watcher.missing(AudioSource::System);
        let thread = std::thread::spawn(move || watcher.run());
        started.recv_timeout(SOON).unwrap();
        captures.stop();
        go.send(()).unwrap();
        stopped.recv_timeout(SOON).expect("the capture that came too late still runs");
        thread.join().unwrap();
        assert!(!captures.is_running(AudioSource::System));
    }
}
