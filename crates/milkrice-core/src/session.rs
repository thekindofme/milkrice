//! A live recording session: capture → VAD → transcription → speaker labels → sink.
//!
//! Threads: capture callbacks push 16 kHz frames; a segmenter thread runs one VAD per source;
//! a worker thread transcribes utterances in order, labels speakers and removes echo
//! (your speakers leaking into your mic when you're not on headphones).
//!
//! `capture_watch` restarts a live source that stops delivering.
use crate::audio::{self, CaptureHandle};
use crate::capture_watch::{Captures, Watcher};
use crate::diarize::{SpeakerClusterer, SpeakerEmbedder};
use crate::stt::Transcriber;
use crate::types::{AudioFrame, AudioSource, Segment, SAMPLE_RATE};
use crate::vad::{Utterance, Vad, VadConfig};
use anyhow::Result;
use crossbeam_channel::{bounded, unbounded, Receiver, RecvTimeoutError};
use parking_lot::Mutex;
use serde::Serialize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub trait SessionSink: Send + Sync {
    fn segment(&self, seg: Segment);
    /// RMS levels (0..1) roughly every 100 ms.
    fn levels(&self, mic: f32, system: f32);
    fn warning(&self, msg: &str);
    fn capture(&self, event: CaptureEvent);
}

/// What the user should know about the audio coming in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CaptureEvent {
    /// The call side couldn't be started; the recording goes on with the microphone alone.
    NoCallAudio,
    Lost { source: AudioSource },
    Restored { source: AudioSource },
    /// The microphone has sent nothing but digital silence.
    MicSilent,
    /// The microphone has never been louder than a whisper.
    MicQuiet,
}

#[derive(Clone)]
pub struct SessionConfig {
    pub capture_system: bool,
    pub mic_device: Option<String>,
    /// Added to every timestamp (for resuming a meeting).
    pub offset_ms: u64,
    pub clusterer: Option<SpeakerClusterer>,
    pub vad: VadConfig,
    /// Opt-in: keep a local recording at this path (without extension).
    pub record_to: Option<std::path::PathBuf>,
    /// New remote speakers are numbered after this (s{base+1}, …) when resuming a meeting.
    pub speaker_base: usize,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            capture_system: true,
            mic_device: None,
            offset_ms: 0,
            clusterer: None,
            vad: VadConfig::default(),
            record_to: None,
            speaker_base: 0,
        }
    }
}

pub struct SessionResult {
    pub duration_ms: u64,
    pub clusterer: SpeakerClusterer,
    /// Speaker renames from the end-of-meeting tidy-up (`(from, to)`), to apply to the
    /// stored segments.
    pub relabel: Vec<(String, String)>,
}

pub struct Session {
    captures: Arc<Captures>,
    paused: Arc<AtomicBool>,
    elapsed: Arc<AtomicU64>,
    segmenter: Option<JoinHandle<()>>,
    #[allow(clippy::type_complexity, reason = "a one-off join handle type; an alias would only move it")]
    worker: Option<JoinHandle<(SpeakerClusterer, Vec<(String, String)>)>>,
}

struct SourcedUtterance {
    source: AudioSource,
    utt: Utterance,
}

/// One side of the meeting on its way through the VAD, placed on the meeting's timeline.
struct Side {
    vad: Vad,
    /// Samples since the start, gaps included.
    pos: u64,
    heard: Option<Instant>,
}

impl Side {
    fn new(vad: Vad) -> Self {
        Self { vad, pos: 0, heard: None }
    }

    /// `other` is how far the other side has got. After a gap (a capture that restarted, or call
    /// audio that only just began) this side carries on level with it, so that what was said at
    /// the same time stays together.
    fn push(&mut self, samples: &[f32], other: u64, now: Instant) -> Vec<Utterance> {
        let returning = self.heard.is_none_or(|t| now.duration_since(t) > GAP);
        self.heard = Some(now);
        let level = other.saturating_sub(samples.len() as u64);
        let mut done = Vec::new();
        if returning && level > self.pos {
            self.pos = level;
            done.extend(self.vad.skip_to(level));
        }
        self.pos += samples.len() as u64;
        done.extend(self.vad.push(samples));
        done
    }

    fn pos_ms(&self) -> u64 {
        self.pos * 1000 / SAMPLE_RATE as u64
    }
}

/// A side silent for longer than this had a gap; captures deliver every ~100 ms.
pub(crate) const GAP: Duration = Duration::from_millis(400);

/// System-audio progress, shared with the worker so held mic lines wait for the system side.
#[derive(Default)]
struct SysProgress {
    /// Any system audio arrived.
    seen: AtomicBool,
    /// The system VAD is inside an utterance.
    active: AtomicBool,
    /// Meeting time (ms, offset included) up to which system audio went through the VAD.
    pos_ms: AtomicU64,
    /// System utterances sent to the worker and not yet transcribed.
    inflight: AtomicU64,
}

impl SysProgress {
    /// True once no system speech that could echo a mic line ending at `mic_end_ms` is still
    /// on its way.
    fn caught_up(&self, mic_end_ms: u64) -> bool {
        !self.seen.load(Ordering::SeqCst)
            || (self.inflight.load(Ordering::SeqCst) == 0
                && !self.active.load(Ordering::SeqCst)
                && self.pos_ms.load(Ordering::SeqCst) >= mic_end_ms + ECHO_WINDOW_MS)
    }
}

impl Session {
    pub fn start(
        cfg: SessionConfig,
        engine: Arc<Mutex<Transcriber>>,
        embedder: Option<Arc<Mutex<SpeakerEmbedder>>>,
        sink: Arc<dyn SessionSink>,
    ) -> Result<Self> {
        // Kept recordings get their own 48 kHz stream; transcription-only sessions skip it.
        let hires = cfg.record_to.is_some();
        let (frame_tx, frame_rx) = bounded::<AudioFrame>(512);
        let (err_tx, err_rx) = bounded::<(AudioSource, String)>(16);
        let mic_device = cfg.mic_device.clone();
        let start = move |source| match source {
            AudioSource::Mic => {
                let mic = |device| audio::start_mic_watched(device, frame_tx.clone(), err_tx.clone(), hires);
                mic(mic_device.clone()).or_else(|e| {
                    anyhow::ensure!(mic_device.is_some(), e);
                    log::warn!("the chosen mic can't be opened ({e:#}); trying the system default");
                    mic(None)
                })
            }
            AudioSource::System => audio::start_system_watched(frame_tx.clone(), err_tx.clone(), hires),
        };
        let captures = Arc::new(Captures::default());
        captures.install(AudioSource::Mic, start(AudioSource::Mic)?);
        let call = cfg.capture_system.then(|| start(AudioSource::System));
        let mut watcher = Watcher::new(captures.clone(), err_rx, start, sink.clone());
        match call {
            Some(Ok(h)) => captures.install(AudioSource::System, h),
            Some(Err(e)) => {
                log::warn!("can't capture call audio: {e:#}");
                sink.capture(CaptureEvent::NoCallAudio);
                // Without permission another attempt can't succeed before a restart of the app.
                if audio::system_audio_permitted() {
                    watcher.missing(AudioSource::System);
                }
            }
            None => {}
        }
        // Built first, so that an error on the way stops the captures.
        let session = Self::run_pipeline(cfg, frame_rx, captures, engine, embedder, sink)?;
        std::thread::Builder::new().name("milkrice-capture-watch".into()).spawn(move || watcher.run())?;
        Ok(session)
    }

    /// Run the pipeline on frames from any source (files, tests). It ends when all senders of
    /// `frame_rx` are dropped; `feed`, if given, is stopped first.
    pub fn from_frames(
        cfg: SessionConfig,
        frame_rx: Receiver<AudioFrame>,
        feed: Option<CaptureHandle>,
        engine: Arc<Mutex<Transcriber>>,
        embedder: Option<Arc<Mutex<SpeakerEmbedder>>>,
        sink: Arc<dyn SessionSink>,
    ) -> Result<Self> {
        let captures = Arc::new(Captures::default());
        if let Some(feed) = feed {
            captures.install(AudioSource::System, feed);
        }
        Self::run_pipeline(cfg, frame_rx, captures, engine, embedder, sink)
    }

    fn run_pipeline(
        cfg: SessionConfig,
        frame_rx: Receiver<AudioFrame>,
        captures: Arc<Captures>,
        engine: Arc<Mutex<Transcriber>>,
        embedder: Option<Arc<Mutex<SpeakerEmbedder>>>,
        sink: Arc<dyn SessionSink>,
    ) -> Result<Self> {
        let paused = Arc::new(AtomicBool::new(false));
        let elapsed = Arc::new(AtomicU64::new(0));
        let (utt_tx, utt_rx) = unbounded::<SourcedUtterance>();
        let sys_progress = Arc::new(SysProgress::default());
        let seg_progress = sys_progress.clone();
        let seg_captures = captures.clone();

        let seg_sink = sink.clone();
        let seg_paused = paused.clone();
        let seg_elapsed = elapsed.clone();
        let vad_cfg = cfg.vad.clone();
        let offset = cfg.offset_ms;
        let record_to = cfg.record_to.clone();
        let segmenter = std::thread::Builder::new().name("milkrice-vad".into()).spawn(move || {
            // Created on this thread: the echo canceller inside isn't Send.
            let mut recorder = record_to.as_deref().and_then(|p| match crate::audio_rec::AudioRecorder::create(p) {
                Ok(r) => Some(r),
                Err(e) => {
                    seg_sink.warning(&format!("This recording's audio can't be kept: {e:#}"));
                    None
                }
            });
            let mut mic = Side::new(Vad::new(vad_cfg.clone()));
            // Remote audio is cleaner (no room noise): a slightly lower threshold catches quiet talkers.
            let mut sys = Side::new(Vad::new(VadConfig { threshold_db: 7.0, min_rms: 0.002, ..vad_cfg }));
            let mut mic_samples = 0u64;
            // macOS delivers exact digital silence when the app lacks microphone permission.
            let mut mic_zero_run = 0u64;
            let mut warned_silent = false;
            // Some mics / voice processing emit exact zeros during quiet moments, so only a mic
            // that has never produced any sound counts as blocked.
            let mut mic_ever_live = false;
            // A mic that never gets above a whisper is probably the wrong device.
            let mut mic_max_peak = 0f32;
            let mut warned_quiet = false;
            let mut last_level = Instant::now();
            let (mut mic_peak, mut sys_peak) = (0f32, 0f32);
            let send = |source, mut u: Utterance| {
                u.start_ms += offset;
                let _ = utt_tx.send(SourcedUtterance { source, utt: u });
            };
            loop {
                let frame = match frame_rx.recv_timeout(Duration::from_millis(500)) {
                    Ok(f) => f,
                    // A restart in progress holds a sender, but nothing is coming any more.
                    Err(RecvTimeoutError::Timeout) if seg_captures.stopping() => break,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => break,
                };
                seg_captures.heard(frame.source);
                if seg_paused.load(Ordering::Relaxed) {
                    continue;
                }
                if let Some(r) = recorder.as_mut() {
                    if let Err(e) = r.write(frame.source, &frame.samples, &frame.hires) {
                        seg_sink.warning(&format!("The kept audio ends here, the transcript goes on: {e:#}"));
                    }
                }
                let lvl = frame.samples.iter().fold(0f32, |m, v| m.max(v.abs()));
                match frame.source {
                    AudioSource::Mic => {
                        mic_samples += frame.samples.len() as u64;
                        if frame.samples.iter().all(|v| *v == 0.0) {
                            mic_zero_run += frame.samples.len() as u64;
                            if !warned_silent && !mic_ever_live && mic_zero_run > 4 * SAMPLE_RATE as u64 {
                                warned_silent = true;
                                seg_sink.capture(CaptureEvent::MicSilent);
                            }
                        } else {
                            mic_zero_run = 0;
                            mic_ever_live = true;
                        }
                        mic_max_peak = mic_max_peak.max(lvl);
                        if !warned_quiet && !warned_silent && mic_ever_live && mic_max_peak < 0.02
                            && mic_samples > 20 * SAMPLE_RATE as u64
                        {
                            warned_quiet = true;
                            seg_sink.capture(CaptureEvent::MicQuiet);
                        }
                        mic_peak = mic_peak.max(lvl);
                        for u in mic.push(&frame.samples, sys.pos, Instant::now()) {
                            send(AudioSource::Mic, u);
                        }
                    }
                    AudioSource::System => {
                        sys_peak = sys_peak.max(lvl);
                        for u in sys.push(&frame.samples, mic.pos, Instant::now()) {
                            seg_progress.inflight.fetch_add(1, Ordering::SeqCst);
                            send(AudioSource::System, u);
                        }
                        seg_progress.active.store(sys.vad.in_speech(), Ordering::SeqCst);
                        seg_progress.pos_ms.store(offset + sys.pos_ms(), Ordering::SeqCst);
                        seg_progress.seen.store(true, Ordering::SeqCst);
                    }
                }
                seg_elapsed.store(mic.pos_ms().max(sys.pos_ms()), Ordering::Relaxed);
                if last_level.elapsed() >= Duration::from_millis(100) {
                    seg_sink.levels(mic_peak.min(1.0), sys_peak.min(1.0));
                    mic_peak = 0.0;
                    sys_peak = 0.0;
                    last_level = Instant::now();
                }
            }
            if let Some(u) = mic.vad.flush() {
                send(AudioSource::Mic, u);
            }
            if let Some(u) = sys.vad.flush() {
                seg_progress.inflight.fetch_add(1, Ordering::SeqCst);
                send(AudioSource::System, u);
            }
            seg_progress.active.store(false, Ordering::SeqCst);
            if let Some(r) = recorder.take() {
                match r.finish() {
                    Ok(p) => log::info!("kept meeting audio: {}", p.display()),
                    Err(e) => seg_sink.warning(&format!("Couldn't keep all of this recording's audio: {e:#}")),
                }
            }
        })?;

        let clusterer = cfg
            .clusterer
            .clone()
            .unwrap_or_else(|| SpeakerClusterer::new(crate::diarize::DEFAULT_THRESHOLD));
        let worker_sink = sink;
        let speaker_base = cfg.speaker_base;
        let worker = std::thread::Builder::new()
            .name("milkrice-stt".into())
            .spawn(move || worker_loop(utt_rx, engine, embedder, clusterer, speaker_base, sys_progress, worker_sink))?;

        Ok(Self {
            captures,
            paused,
            elapsed,
            segmenter: Some(segmenter),
            worker: Some(worker),
        })
    }

    pub fn pause(&self) {
        self.paused.store(true, Ordering::Relaxed);
    }
    pub fn resume(&self) {
        self.paused.store(false, Ordering::Relaxed);
    }
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }
    /// Whether the other side of the call is being captured.
    pub fn system_active(&self) -> bool {
        self.captures.is_running(AudioSource::System)
    }
    /// Recorded (unpaused) audio length in ms.
    pub fn elapsed_ms(&self) -> u64 {
        self.elapsed.load(Ordering::Relaxed)
    }

    /// Stop capture and wait for the transcription backlog to drain.
    pub fn stop(mut self) -> SessionResult {
        self.captures.stop();
        if self.segmenter.take().is_some_and(|h| h.join().is_err()) {
            log::error!("the audio segmenter thread panicked; the end of this recording may be missing");
        }
        let (clusterer, relabel) = self
            .worker
            .take()
            .and_then(|h| h.join().inspect_err(|_| log::error!("the transcription thread panicked; speaker voice prints for this recording are lost")).ok())
            .unwrap_or_else(|| (SpeakerClusterer::new(crate::diarize::DEFAULT_THRESHOLD), vec![]));
        SessionResult { duration_ms: self.elapsed_ms(), clusterer, relabel }
    }
}

impl Drop for Session {
    /// A session dropped without `stop` must not go on listening.
    fn drop(&mut self) {
        self.captures.stop();
    }
}

fn words(t: &str) -> Vec<String> {
    t.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 1)
        .map(|w| w.to_lowercase())
        .collect()
}

/// Mic and system speech this close in time can be the same audio.
const ECHO_WINDOW_MS: u64 = 1500;
/// Shorter mic lines are never treated as echo: short replies ("yeah, that's right") share
/// their words with almost anything the other side says.
const ECHO_MIN_WORDS: usize = 5;
/// Share of the mic words that must be covered by word trigrams also said on the system side.
const ECHO_MIN_COVERAGE: f32 = 0.6;
/// A mic line waits at most this long for the system side to catch up before it is shown.
const ECHO_MAX_HOLD: Duration = Duration::from_secs(6);

/// Share of `mic` words that sit inside a 3-word run also found (in order) in `sys`.
fn trigram_coverage(mic: &[String], sys: &[String]) -> f32 {
    if mic.len() < 3 || sys.len() < 3 {
        return 0.0;
    }
    let grams: std::collections::HashSet<&[String]> = sys.windows(3).collect();
    let mut covered = vec![false; mic.len()];
    for (i, g) in mic.windows(3).enumerate() {
        if grams.contains(g) {
            covered[i..i + 3].iter_mut().for_each(|c| *c = true);
        }
    }
    covered.iter().filter(|c| **c).count() as f32 / mic.len() as f32
}

/// Whether a mic line is the system audio leaking back through the speakers: long enough,
/// close in time, and repeating the system speech word-for-word in order.
fn is_echo<'a>(mic: &Segment, recent_sys: impl IntoIterator<Item = &'a Segment>) -> bool {
    let m = words(&mic.text);
    if m.len() < ECHO_MIN_WORDS {
        return false;
    }
    let mut near: Vec<&Segment> = recent_sys
        .into_iter()
        .filter(|s| mic.start_ms < s.end_ms + ECHO_WINDOW_MS && s.start_ms < mic.end_ms + ECHO_WINDOW_MS)
        .collect();
    if near.is_empty() {
        return false;
    }
    // An echo can straddle two system lines: compare against them joined in time order.
    near.sort_by_key(|s| s.start_ms);
    let sys: Vec<String> = near.iter().flat_map(|s| words(&s.text)).collect();
    trigram_coverage(&m, &sys) >= ECHO_MIN_COVERAGE
}

/// Pause-finding frame: 20 ms at 16 kHz.
const TURN_FRAME: usize = 320;
/// A dip this long (in frames) between words can be a change of speaker.
const TURN_MIN_PAUSE_FRAMES: usize = 8; // 160 ms
/// Voice-print window on each side of a candidate cut.
const TURN_WINDOW: usize = 2 * SAMPLE_RATE as usize;
/// Each side needs at least this much audio for a usable voice print.
const TURN_MIN_SIDE: usize = SAMPLE_RATE as usize;
/// Below this cosine similarity, the two sides of a pause are different people.
const TURN_CHANGE_SIM: f32 = 0.35;

/// Midpoints (sample index) of pauses inside `samples` that are long enough to separate turns.
/// A pause is a run of frames well below the utterance's speech level.
fn pause_points(samples: &[f32]) -> Vec<usize> {
    let rms: Vec<f32> = samples
        .chunks(TURN_FRAME)
        .map(|c| (c.iter().map(|x| x * x).sum::<f32>() / c.len() as f32).sqrt())
        .collect();
    if rms.len() < TURN_MIN_PAUSE_FRAMES * 3 {
        return vec![];
    }
    let mut sorted = rms.clone();
    sorted.sort_by(f32::total_cmp);
    let loud = sorted[sorted.len() * 9 / 10];
    let quiet = (loud * 0.1).max(1e-4);
    let mut out = Vec::new();
    let mut run = 0usize;
    for (i, &r) in rms.iter().enumerate() {
        if r < quiet {
            run += 1;
            continue;
        }
        if run >= TURN_MIN_PAUSE_FRAMES && i > run {
            out.push((i - run / 2) * TURN_FRAME);
        }
        run = 0;
    }
    out
}

/// Split a call-audio utterance where the speaker changes. Returns sample ranges covering
/// the whole utterance. Candidate cuts are pauses; a cut is kept when the voice prints just
/// before and just after it don't match.
fn split_turns(samples: &[f32], emb: &mut SpeakerEmbedder) -> Vec<(usize, usize)> {
    let whole = vec![(0, samples.len())];
    if samples.len() < 2 * TURN_MIN_SIDE + SAMPLE_RATE as usize {
        return whole;
    }
    let mut cuts = Vec::new();
    let mut prev = 0usize;
    for c in pause_points(samples) {
        let left = (c.saturating_sub(TURN_WINDOW)).max(prev);
        let right = (c + TURN_WINDOW).min(samples.len());
        if c - left < TURN_MIN_SIDE || right - c < TURN_MIN_SIDE {
            continue;
        }
        let (Ok(l), Ok(r)) = (emb.embed(&samples[left..c]), emb.embed(&samples[c..right])) else { continue };
        let sim = crate::diarize::cosine(&l, &r);
        log::debug!("turn candidate at {} ms: similarity {sim:.2}", c * 1000 / SAMPLE_RATE as usize);
        if sim < TURN_CHANGE_SIM {
            cuts.push(c);
            prev = c;
        }
    }
    if cuts.is_empty() {
        return whole;
    }
    let mut out = Vec::with_capacity(cuts.len() + 1);
    let mut a = 0;
    for c in cuts {
        out.push((a, c));
        a = c;
    }
    out.push((a, samples.len()));
    out
}

/// Utterances shorter than this can't create a new speaker (see worker_loop).
const MIN_NEW_SPEAKER_SECS: f32 = 2.5;
/// ...nor can ones with fewer words than this (a long clip of "mm", noise or a cough).
const MIN_NEW_SPEAKER_WORDS: usize = 4;
/// A short clip joins its nearest speaker only when at least this similar; otherwise it is
/// given to whoever spoke last.
const SHORT_CLIP_MIN_SIM: f32 = 0.3;

fn worker_loop(
    rx: Receiver<SourcedUtterance>,
    engine: Arc<Mutex<Transcriber>>,
    embedder: Option<Arc<Mutex<SpeakerEmbedder>>>,
    mut clusterer: SpeakerClusterer,
    speaker_base: usize,
    sys_progress: Arc<SysProgress>,
    sink: Arc<dyn SessionSink>,
) -> (SpeakerClusterer, Vec<(String, String)>) {
    // Every remote segment's label and voice print, for the end-of-meeting tidy-up.
    let mut labelled: Vec<crate::diarize::Labelled> = Vec::new();
    // Mic segments wait until the system side has caught up past them (or ECHO_MAX_HOLD), so
    // overlapping system speech can mark them as echo.
    let mut pending_mic: Vec<(Segment, Instant)> = Vec::new();
    let mut recent_sys: std::collections::VecDeque<Segment> = Default::default();
    let mut last_sys_speaker = "s1".to_string();

    let flush = |pending: &mut Vec<(Segment, Instant)>, recent: &std::collections::VecDeque<Segment>, all: bool| {
        let mut keep = Vec::new();
        for (seg, t) in pending.drain(..) {
            if is_echo(&seg, recent) {
                // Not shown as a line of yours. Logged without the text: meeting content stays out of logs.
                log::info!(
                    "mic line at {} ms treated as speaker echo, not shown ({} chars, {} words)",
                    seg.start_ms,
                    seg.text.len(),
                    words(&seg.text).len()
                );
                continue;
            }
            if all || t.elapsed() >= ECHO_MAX_HOLD || sys_progress.caught_up(seg.end_ms) {
                sink.segment(seg);
            } else {
                keep.push((seg, t));
            }
        }
        *pending = keep;
    };

    loop {
        let item = match rx.recv_timeout(Duration::from_millis(400)) {
            Ok(i) => Some(i),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if let Some(SourcedUtterance { source, utt }) = item {
            // Call audio often holds several people with only a short pause between turns, so a
            // long utterance is cut wherever the voice changes; each piece gets its own speaker.
            let pieces = match (&embedder, source) {
                (Some(emb), AudioSource::System) => split_turns(&utt.samples, &mut emb.lock()),
                _ => vec![(0, utt.samples.len())],
            };
            for (a, b) in pieces {
                let samples = &utt.samples[a..b];
                let start_ms = utt.start_ms + a as u64 * 1000 / SAMPLE_RATE as u64;
                let end_ms = utt.start_ms + b as u64 * 1000 / SAMPLE_RATE as u64;
                let text = match engine.lock().transcribe(samples) {
                    Ok(t) => t,
                    Err(e) => {
                        sink.warning(&format!("Transcription error: {e}"));
                        String::new()
                    }
                };
                if text.is_empty() {
                    continue;
                }
                let dur = samples.len() as f32 / SAMPLE_RATE as f32;
                let mut voice: Option<Vec<f32>> = None;
                let speaker = match source {
                    AudioSource::Mic => "me".to_string(),
                    AudioSource::System => match &embedder {
                        // Short or near-empty clips give noisy voice prints: they may only join a
                        // speaker already heard, never create one. Before anyone is known, they
                        // take the first speaker's label without seeding it, so a noisy first
                        // "hello?" can't become a phantom speaker.
                        Some(emb) if dur >= 0.8 => match emb.lock().embed(samples) {
                            Ok(v) => {
                                let can_seed = dur >= MIN_NEW_SPEAKER_SECS && words(&text).len() >= MIN_NEW_SPEAKER_WORDS;
                                let label = if can_seed {
                                    format!("s{}", clusterer.assign(&v) + 1 + speaker_base)
                                } else if clusterer.centroids.is_empty() {
                                    format!("s{}", 1 + speaker_base)
                                } else {
                                    match clusterer.nearest_above(&v, SHORT_CLIP_MIN_SIM) {
                                        Some(i) => format!("s{}", i + 1 + speaker_base),
                                        None => last_sys_speaker.clone(),
                                    }
                                };
                                voice = Some(v);
                                label
                            }
                            Err(_) => last_sys_speaker.clone(),
                        },
                        Some(_) => last_sys_speaker.clone(),
                        None => "them".into(),
                    },
                };
                if source == AudioSource::System && embedder.is_some() {
                    labelled.push(crate::diarize::Labelled { label: speaker.clone(), emb: voice, secs: dur });
                }
                let seg = Segment { id: 0, start_ms, end_ms, source, speaker: speaker.clone(), text };
                match source {
                    AudioSource::Mic => pending_mic.push((seg, Instant::now())),
                    AudioSource::System => {
                        last_sys_speaker = speaker;
                        recent_sys.push_back(seg.clone());
                        while recent_sys.len() > 20 {
                            recent_sys.pop_front();
                        }
                        sink.segment(seg);
                    }
                }
            }
            if source == AudioSource::System {
                sys_progress.inflight.fetch_sub(1, Ordering::SeqCst);
            }
        }
        flush(&mut pending_mic, &recent_sys, false);
    }
    flush(&mut pending_mic, &recent_sys, true);
    let relabel = crate::diarize::consolidate(&labelled, clusterer.threshold);
    (clusterer, relabel)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(secs: f32) -> Vec<f32> {
        (0..(secs * SAMPLE_RATE as f32) as usize).map(|i| 0.3 * (i as f32 * 0.07).sin()).collect()
    }

    #[test]
    fn finds_short_pauses_between_turns() {
        let gap = vec![0.0f32; SAMPLE_RATE as usize * 3 / 10]; // 300 ms
        let tiny = vec![0.0f32; SAMPLE_RATE as usize / 20]; // 50 ms: a gap inside a word
        let mut a = tone(2.0);
        a.extend(&gap);
        a.extend(tone(1.5));
        a.extend(&tiny);
        a.extend(tone(1.5));
        let p = pause_points(&a);
        assert_eq!(p.len(), 1, "{p:?}");
        let at = p[0] as f32 / SAMPLE_RATE as f32;
        assert!((2.0..2.3).contains(&at), "cut at {at}s");
        assert!(pause_points(&tone(5.0)).is_empty());
    }

    /// The call audio drops out for ten seconds: what is said next still lines up with the mic.
    #[test]
    fn a_gap_on_one_side_does_not_move_its_later_lines() {
        let t0 = Instant::now();
        let rate = SAMPLE_RATE as usize;
        let mut mic = Side::new(Vad::new(VadConfig::default()));
        let mut call = Side::new(Vad::new(VadConfig::default()));
        let mut lines = Vec::new();
        for tenth in 0..300u64 {
            let now = t0 + Duration::from_millis(tenth * 100);
            let quiet = vec![0.0; rate / 10];
            mic.push(&quiet, call.pos, now);
            if !(50..150).contains(&tenth) {
                let speaking = (200..220).contains(&tenth) || tenth == 49;
                let audio = if speaking { tone(0.1) } else { quiet };
                lines.extend(call.push(&audio, mic.pos, now));
            }
        }
        assert_eq!((mic.pos, call.pos), (30 * SAMPLE_RATE as u64, 30 * SAMPLE_RATE as u64));
        assert_eq!(lines.len(), 1);
        assert!((19_700..=20_000).contains(&lines[0].start_ms), "said at 20 s, placed at {} ms", lines[0].start_ms);
    }

    #[test]
    fn a_broken_sample_does_not_panic_the_pause_search() {
        let mut a = tone(5.0);
        a[1234] = f32::NAN;
        pause_points(&a);
    }

    fn seg(src: AudioSource, a: u64, b: u64, t: &str) -> Segment {
        Segment { id: 0, start_ms: a, end_ms: b, source: src, speaker: String::new(), text: t.into() }
    }

    #[test]
    fn echo_detection() {
        const LONG_REMOTE: &str = "Yeah so I think that's right in principle, but honestly we should ship the beta \
            on Friday after QA signs off and then see what the numbers look like next week";
        // (name, system lines, mic line, expected echo)
        #[allow(clippy::type_complexity, reason = "a literal table of test cases")]
        let cases: &[(&str, &[(u64, u64, &str)], (u64, u64, &str), bool)] = &[
            (
                "true echo of a long remote line",
                &[(1000, 5000, "We should ship the beta on Friday after QA signs off")],
                (1200, 5100, "we should ship the beta on friday after qa signs"),
                true,
            ),
            (
                "echo with one misheard word",
                &[(1000, 9000, LONG_REMOTE)],
                (1300, 9100, "we should ship the beta on friday after qa signs of and then see what the numbers"),
                true,
            ),
            (
                "echo straddling two system lines",
                &[(1000, 3000, "We should ship the beta"), (3100, 5000, "on Friday after QA signs off")],
                (1200, 5100, "we should ship the beta on friday after qa"),
                true,
            ),
            (
                "short reply next to a long remote line with the same words",
                &[(1000, 9000, LONG_REMOTE)],
                (4000, 5500, "yeah that's right"),
                false,
            ),
            (
                "short reply, review example",
                &[(1000, 9000, LONG_REMOTE)],
                (4000, 5500, "Yeah I think that's right"),
                false,
            ),
            (
                "longer reply reusing remote words out of order",
                &[(1000, 9000, LONG_REMOTE)],
                (4000, 6500, "Right, the numbers next week should look like the beta, yeah"),
                false,
            ),
            (
                "unrelated speech during remote speech",
                &[(1000, 5000, "We should ship the beta on Friday after QA signs off")],
                (2000, 4000, "Sorry, can everyone see my screen right now"),
                false,
            ),
            (
                "same words but far apart in time",
                &[(1000, 5000, "We should ship the beta on Friday after QA signs off")],
                (20_000, 24_000, "we should ship the beta on friday after qa signs"),
                false,
            ),
        ];
        for (name, sys, mic, want) in cases {
            let sys: Vec<Segment> = sys.iter().map(|(a, b, t)| seg(AudioSource::System, *a, *b, t)).collect();
            let mic = seg(AudioSource::Mic, mic.0, mic.1, mic.2);
            assert_eq!(is_echo(&mic, &sys), *want, "{name}");
        }
    }

    #[test]
    fn mic_lines_wait_for_system_side() {
        let p = SysProgress::default();
        // No system audio at all: nothing to wait for.
        assert!(p.caught_up(5000));
        p.seen.store(true, Ordering::SeqCst);
        p.pos_ms.store(5500, Ordering::SeqCst);
        assert!(!p.caught_up(5000), "system audio not yet past the echo window");
        p.pos_ms.store(7000, Ordering::SeqCst);
        assert!(p.caught_up(5000));
        p.active.store(true, Ordering::SeqCst);
        assert!(!p.caught_up(5000), "remote still talking");
        p.active.store(false, Ordering::SeqCst);
        p.inflight.store(1, Ordering::SeqCst);
        assert!(!p.caught_up(5000), "a system line is still being transcribed");
    }
}
