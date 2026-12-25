//! Opt-in local recording of a meeting, 48 kHz stereo, compressed (see `recording_file`,
//! ~58 MB/hour) next to the transcript so moments can be replayed.
//! Transcription keeps using its own 16 kHz stream; this one is for listening.
//!
//! Both sides are written as they arrive, kept in step (a gap on one side becomes silence), and
//! the mic side goes through WebRTC's AEC3 echo canceller with the call audio as reference, so
//! the caller isn't heard a second time through your speakers.
//!
//! The file is for listening: both voices are in both channels (you slightly left, the call
//! slightly right), so it sounds natural on speakers and headphones. Each side's loudness is
//! kept separately in `<offset>.peaks.json` for the playback timeline. Recordings made before
//! this have you only on the left channel and the call only on the right.
use crate::audio::RECORD_RATE;
use crate::session::GAP;
use crate::recording_file::{self, decode_to_wav, sample_rate, BITRATE};
use crate::types::{AudioSource, SAMPLE_RATE};
use aec3::nodes::audio::AudioFormat;
use aec3::pipelines::linear::{self, LinearPipeline};
use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::Instant;

type WavFile = hound::WavWriter<std::io::BufWriter<std::fs::File>>;

pub struct AudioRecorder {
    base: PathBuf,
    out: WavFile,
    /// Not yet written, per source (index = `AudioSource as usize`), at `RECORD_RATE`.
    queue: [VecDeque<f32>; 2],
    /// Last sample per source, for upsampling streams that come without a 48 kHz copy.
    last: [f32; 2],
    /// When each source last delivered audio.
    seen: [Option<Instant>; 2],
    /// Removes the call audio that leaks into the mic through the speakers.
    aec: Option<LinearPipeline>,
    mic_frame: Vec<f32>,
    sys_frame: Vec<f32>,
    cleaned: Vec<f32>,
    /// Per-side loudness outline, built while writing (the file itself mixes the sides).
    peaks: Peaks,
    peak_acc: (f64, f64, usize),
    /// A write failed, which ends the file there.
    stopped: bool,
    /// Why it stopped, until it is reported.
    error: Option<anyhow::Error>,
    /// Sample frames in the file so far.
    written: u32,
}

/// WAV sizes are 32-bit, which 48 kHz stereo reaches after a little over 6 hours.
const MAX_WRITTEN: u32 = 6 * 3600 * RECORD_RATE;

/// Stereo placement of each side: (left gain, right gain). Both voices in both speakers, you a
/// little to the left and the call a little to the right, so overlapping talk stays easy to
/// follow.
const MIC_PAN: (f32, f32) = (0.7, 0.4);
const CALL_PAN: (f32, f32) = (0.4, 0.7);

fn spec() -> hound::WavSpec {
    hound::WavSpec { channels: 2, sample_rate: RECORD_RATE, bits_per_sample: 16, sample_format: hound::SampleFormat::Int }
}

/// Echo canceller frame: 10 ms.
const FRAME: usize = (RECORD_RATE / 100) as usize;

/// A side that never shows up (no call audio at all) is filled in once the other is this far
/// ahead, so the recording keeps being written.
const MAX_SKEW: usize = RECORD_RATE as usize * 2;

/// 16 kHz -> 48 kHz by linear interpolation, for sources that only have the transcription
/// stream (test playback). Live captures provide real 48 kHz audio.
fn upsample(samples: &[f32], last: &mut f32) -> Vec<f32> {
    let k = (RECORD_RATE / SAMPLE_RATE) as usize;
    let mut out = Vec::with_capacity(samples.len() * k);
    for &s in samples {
        for i in 1..=k {
            out.push(*last + (s - *last) * i as f32 / k as f32);
        }
        *last = s;
    }
    out
}

fn to_i16(v: f32) -> i16 {
    (v.clamp(-1.0, 1.0) * 32767.0) as i16
}

fn echo_canceller() -> Option<LinearPipeline> {
    let format = AudioFormat::ten_ms(RECORD_RATE, 1);
    // Echo removal only: the mic otherwise stays as it was captured (no gain control or
    // noise suppression).
    match linear::builder(format, format).enable_gain_controller2(false).enable_noise_suppression(false).build() {
        Ok(p) => Some(p),
        Err(e) => {
            log::warn!("echo canceller unavailable, keeping the raw mic: {e}");
            None
        }
    }
}

impl AudioRecorder {
    /// `base` is the output path without extension, e.g. .../audio/<meeting>/<offset_ms>.
    pub fn create(base: &Path) -> Result<Self> {
        if let Some(dir) = base.parent() {
            anyhow::ensure!(!dir.is_symlink(), "recording directory is a symbolic link");
            std::fs::create_dir_all(dir)?;
            check_space(dir)?;
        }
        // In progress under a name `recordings` skips until it is finished.
        let partial = base.with_extension("rec.wav");
        anyhow::ensure!(!partial.is_symlink(), "recording file is a symbolic link");
        let raw = std::fs::File::create(partial)?;
        let out = hound::WavWriter::new(std::io::BufWriter::new(raw), spec())?;
        Ok(Self {
            base: base.to_path_buf(),
            out,
            queue: Default::default(),
            last: [0.0; 2],
            seen: [None; 2],
            aec: echo_canceller(),
            mic_frame: vec![0.0; FRAME],
            sys_frame: vec![0.0; FRAME],
            cleaned: vec![0.0; FRAME],
            peaks: Peaks { step_ms: PEAK_STEP_MS, mic: Vec::new(), call: Vec::new(), layout: LAYOUT_MIX.into(), sides: true },
            peak_acc: (0.0, 0.0, 0),
            stopped: false,
            error: None,
            written: 0,
        })
    }

    /// `samples` is the 16 kHz transcription stream, `hires` the 48 kHz copy (preferred). An error
    /// is reported once and ends the recording there; what was written before it is kept.
    pub fn write(&mut self, source: AudioSource, samples: &[f32], hires: &[f32]) -> Result<()> {
        self.write_at(source, samples, hires, Instant::now());
        self.error.take().map_or(Ok(()), Err)
    }

    fn write_at(&mut self, source: AudioSource, samples: &[f32], hires: &[f32], now: Instant) {
        if self.stopped {
            return;
        }
        let i = source as usize;
        let other = 1 - i;
        // Back after a gap: filled with silence up to the other side, so both stay in step.
        let returning = self.seen[i].is_none_or(|t| now.duration_since(t) > GAP);
        self.seen[i] = Some(now);
        if returning && self.queue[other].len() > self.queue[i].len() {
            let n = self.queue[other].len() - self.queue[i].len();
            self.queue[i].extend(std::iter::repeat_n(0.0, n));
        }
        if hires.is_empty() {
            let up = upsample(samples, &mut self.last[i]);
            self.queue[i].extend(up);
        } else {
            self.last[i] = *hires.last().unwrap_or(&0.0);
            self.queue[i].extend(hires);
        }
        let (a, b) = (self.queue[0].len(), self.queue[1].len());
        if a > b + MAX_SKEW {
            self.queue[1].extend(std::iter::repeat_n(0.0, a - b));
        } else if b > a + MAX_SKEW {
            self.queue[0].extend(std::iter::repeat_n(0.0, b - a));
        }
        self.drain();
    }

    /// Write every complete 10 ms frame both sides have.
    fn drain(&mut self) {
        let (mic, sys) = (AudioSource::Mic as usize, AudioSource::System as usize);
        while !self.stopped && self.queue[mic].len() >= FRAME && self.queue[sys].len() >= FRAME {
            for (d, s) in self.mic_frame.iter_mut().zip(self.queue[mic].drain(..FRAME)) {
                *d = s;
            }
            for (d, s) in self.sys_frame.iter_mut().zip(self.queue[sys].drain(..FRAME)) {
                *d = s;
            }
            let mut left = &self.mic_frame;
            if let Some(aec) = self.aec.as_mut() {
                let done = aec.handle_render_frame(&self.sys_frame).is_ok()
                    && aec.process_capture_frame(&self.mic_frame, &mut self.cleaned).unwrap_or(false);
                if done {
                    left = &self.cleaned;
                }
            }
            let (a, b, n) = &mut self.peak_acc;
            if let Err(e) = write_frame(&mut self.out, &self.base, &mut self.written, left, &self.sys_frame) {
                self.error = Some(e);
                self.stopped = true;
                return;
            }
            for (m, c) in left.iter().zip(&self.sys_frame) {
                *a += (*m as f64).powi(2);
                *b += (*c as f64).powi(2);
            }
            *n += FRAME;
            if *n >= (RECORD_RATE * PEAK_STEP_MS / 1000) as usize {
                self.peaks.mic.push(level(*a, *n));
                self.peaks.call.push(level(*b, *n));
                self.peak_acc = (0.0, 0.0, 0);
            }
        }
    }

    /// Close and compress. Returns the file's path.
    pub fn finish(mut self) -> Result<PathBuf> {
        // Pad the shorter side (to a whole frame) so the tail is written too.
        let longest = self.queue.iter().map(|q| q.len()).max().unwrap_or(0).div_ceil(FRAME) * FRAME;
        for q in self.queue.iter_mut() {
            let n = longest - q.len();
            q.extend(std::iter::repeat_n(0.0, n));
        }
        self.drain();
        let (a, b, n) = self.peak_acc;
        if n > 0 {
            self.peaks.mic.push(level(a, n));
            self.peaks.call.push(level(b, n));
        }
        self.out.finalize()?;
        if let Err(e) = save_peaks(&self.base, &self.peaks) {
            log::warn!("could not cache recording peaks: {e}");
        }
        let saved = compress(&self.base)?;
        self.error.map_or(Ok(saved), Err)
    }
}

/// Mix one 10 ms frame into the file. The sizes in its header are brought up to date every second,
/// so what a crash or power cut leaves behind can be read.
fn write_frame(out: &mut WavFile, base: &Path, written: &mut u32, mic: &[f32], call: &[f32]) -> Result<()> {
    anyhow::ensure!(*written < MAX_WRITTEN, "a recording can be 6 hours long");
    for (m, c) in mic.iter().zip(call) {
        out.write_sample(to_i16(m * MIC_PAN.0 + c * CALL_PAN.0))?;
        out.write_sample(to_i16(m * MIC_PAN.1 + c * CALL_PAN.1))?;
    }
    *written += FRAME as u32;
    if written.is_multiple_of(RECORD_RATE) {
        out.flush()?;
        check_space(&base.with_extension("rec.wav"))?;
    }
    Ok(())
}

/// Kept audio leaves this much of the disk free: the transcript needs room to go on.
const KEEP_FREE: u64 = 200 << 20;

fn check_space(path: &Path) -> Result<()> {
    let disk = rustix::fs::statvfs(path).context("checking the free disk space")?;
    anyhow::ensure!(disk.f_bavail.saturating_mul(disk.f_frsize) >= KEEP_FREE, "the disk is almost full");
    Ok(())
}

/// Turn the closed `<base>.rec.wav` into the kept file: compressed, or as it is if that fails.
fn compress(base: &Path) -> Result<PathBuf> {
    let raw = base.with_extension("rec.wav");
    let packed = base.with_extension(recording_file::EXTENSION);
    let encoded = if packed.is_symlink() {
        Err(anyhow::anyhow!("recording file is a symbolic link"))
    } else {
        recording_file::encode(&raw, &packed, BITRATE)
    };
    if let Err(e) = encoded {
        log::warn!("couldn't compress the recording, keeping it as WAV: {e:#}");
        let wav = base.with_extension("wav");
        std::fs::rename(&raw, &wav)?;
        if !packed.is_symlink() {
            // A half-written file would be listed next to the WAV. Usually there is none.
            let _ = std::fs::remove_file(&packed);
        }
        return Ok(wav);
    }
    // Left behind it would only be compressed again at the next launch.
    let _ = std::fs::remove_file(&raw);
    Ok(packed)
}

/// A recording whose app was killed before it could finish.
pub struct Unfinished {
    pub meeting_id: String,
    /// Where it ends in the meeting.
    pub end_ms: u64,
    base: PathBuf,
}

impl Unfinished {
    /// Compress what was saved, as the end of the recording would have.
    pub fn finish(self) -> Result<PathBuf> {
        // The mix can't be taken apart again, so its outline has no sides.
        save_peaks(&self.base, &decode_peaks(&self.base.with_extension("rec.wav"), false)?)?;
        compress(&self.base)
    }
}

/// Recordings an earlier run left unfinished. Only the process that records may ask, before it
/// starts to.
pub fn unfinished() -> Vec<Unfinished> {
    unfinished_in(&crate::paths::audio_dir())
}

fn unfinished_in(root: &Path) -> Vec<Unfinished> {
    let mut found = Vec::new();
    for meeting in meeting_dirs(root) {
        let Some(meeting_id) = meeting.file_name().to_str().filter(|id| valid_id(id)).map(str::to_string) else { continue };
        for file in std::fs::read_dir(meeting.path()).into_iter().flatten().filter_map(Result::ok) {
            let path = file.path();
            let offset = path.file_name().and_then(|n| n.to_str()?.strip_suffix(".rec.wav")?.parse::<u64>().ok());
            let Some(offset) = offset.filter(|_| file.file_type().is_ok_and(|t| t.is_file())) else { continue };
            match hound::WavReader::open(&path) {
                Ok(r) if r.duration() > 0 => found.push(Unfinished {
                    meeting_id: meeting_id.clone(),
                    end_ms: offset + r.duration() as u64 * 1000 / RECORD_RATE as u64,
                    base: meeting.path().join(offset.to_string()),
                }),
                // Usually cut off within its first second. Kept: it is the user's audio, and
                // retention clears it.
                Ok(_) => log::warn!("nothing readable in {}", path.display()),
                Err(e) => log::warn!("can't read {}: {e}", path.display()),
            }
        }
    }
    found
}

/// Meeting ids are UUIDs; anything else must never be joined onto a path.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

/// Kept recordings for a meeting, sorted by the transcript offset they start at.
pub fn recordings(meeting_id: &str) -> Vec<(u64, PathBuf)> {
    let root = crate::paths::audio_dir();
    if !valid_id(meeting_id) {
        return vec![];
    }
    recordings_in(&root.join(meeting_id))
}

fn recordings_in(dir: &Path) -> Vec<(u64, PathBuf)> {
    if dir.is_symlink() {
        return Vec::new();
    }
    let mut v: Vec<(u64, PathBuf)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.path())
        .filter(|p| matches!(p.extension().and_then(|e| e.to_str()), Some("m4a" | "opus" | "wav")))
        .filter_map(|p| {
            let offset = p.file_stem()?.to_str()?.parse::<u64>().ok()?;
            Some((offset, p))
        })
        .collect();
    v.sort_by_key(|x| x.0);
    v
}

/// Loudness outline of a kept recording for the playback timeline: one level (0-255, a
/// -60..0 dB scale) per `PEAK_STEP_MS` for each side (mic, call).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct Peaks {
    pub step_ms: u32,
    pub mic: Vec<u8>,
    pub call: Vec<u8>,
    /// How the audio file next to it is laid out: `mix` (both voices in both channels, current)
    /// or `split` (mic left, call right: recordings made before December 2026).
    #[serde(default = "split_layout")]
    pub layout: String,
    /// False when the sides couldn't be told apart (outline taken from a mixed file): `mic`
    /// and `call` then both hold the overall loudness.
    #[serde(default = "yes")]
    pub sides: bool,
}

fn split_layout() -> String {
    "split".into()
}

fn yes() -> bool {
    true
}

pub const LAYOUT_MIX: &str = "mix";

pub const PEAK_STEP_MS: u32 = 100;
/// Decode rate for the outline: plenty for loudness, and fast to decode.
const PEAK_RATE: u32 = 8_000;

fn level(sum_sq: f64, n: usize) -> u8 {
    if n == 0 {
        return 0;
    }
    let db = 10.0 * (sum_sq / n as f64 + 1e-12).log10();
    (((db + 60.0) / 60.0).clamp(0.0, 1.0) * 255.0).round() as u8
}

fn save_peaks(path: &Path, peaks: &Peaks) -> Result<()> {
    crate::paths::write_atomic(&path.with_extension("peaks.json"), &serde_json::to_string(peaks)?)
}

fn read_peaks_cache(path: &Path) -> Option<Peaks> {
    // A missing or corrupt cache can be reconstructed from the recording.
    let text = crate::paths::read_optional(&path.with_extension("peaks.json")).ok()??;
    serde_json::from_str::<Peaks>(&text).ok().filter(|p| p.step_ms == PEAK_STEP_MS)
}

/// Outline of the recording at `path`, cached next to it (`<offset>.peaks.json`). Recordings
/// write their own (with both sides); without one the file is decoded once, and since a
/// current file mixes both voices, only the overall loudness can be recovered.
pub fn peaks(path: &Path) -> Result<Peaks> {
    if let Some(p) = read_peaks_cache(path) {
        return Ok(p);
    }
    let p = decode_peaks(path, false)?;
    if let Err(e) = save_peaks(path, &p) {
        log::warn!("could not cache recording peaks: {e}");
    }
    Ok(p)
}

/// Decode `path` at 8 kHz into an outline: per side when `split` (left = mic, right = call),
/// otherwise overall loudness in both.
fn decode_peaks(path: &Path, split: bool) -> Result<Peaks> {
    let tmp = path.with_extension("peaks.tmp.wav");
    decode_to_wav(path, &tmp, Some(PEAK_RATE))?;
    let result = (|| {
        let mut r = hound::WavReader::open(&tmp)?;
        let ch = r.spec().channels.max(1) as usize;
        let step = (r.spec().sample_rate as u64 * PEAK_STEP_MS as u64 / 1000) as usize * ch;
        let layout = if split { "split".to_string() } else { LAYOUT_MIX.to_string() };
        let mut p = Peaks { step_ms: PEAK_STEP_MS, mic: Vec::new(), call: Vec::new(), layout, sides: split };
        let (mut a, mut b, mut n) = (0f64, 0f64, 0usize);
        let push = |p: &mut Peaks, a: f64, b: f64, n: usize| {
            if split && ch > 1 {
                p.mic.push(level(a, n));
                p.call.push(level(b, n));
            } else {
                let both = level((a + b) / ch.min(2) as f64, n);
                p.mic.push(both);
                p.call.push(both);
            }
        };
        for (i, s) in r.samples::<i16>().enumerate() {
            let v = s? as f64 / 32768.0;
            if i % ch == 0 {
                a += v * v;
                n += 1;
            } else if i % ch == 1 {
                b += v * v;
            }
            if (i + 1) % step == 0 {
                push(&mut p, a, b, n);
                (a, b, n) = (0.0, 0.0, 0);
            }
        }
        if n > 0 {
            push(&mut p, a, b, n);
        }
        Ok::<_, anyhow::Error>(p)
    })();
    let _ = std::fs::remove_file(&tmp);
    result
}

/// Convert a recording made with you on the left channel and the call on the right into the
/// current layout (both voices in both channels), keeping the original next to it as
/// `<offset>.split.<ext>`. Writes the per-side outline first, while the sides are still apart.
/// Returns false when the file already has the current layout.
pub fn remix_split_recording(path: &Path) -> Result<bool> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or(recording_file::EXTENSION).to_string();
    // Left over from a conversion that was interrupted (app quit): start again.
    for t in ["remix.src.wav", "remix.tmp.wav", &format!("remix.{ext}")] {
        let _ = std::fs::remove_file(path.with_extension(t));
    }
    match read_peaks_cache(path) {
        Some(p) if p.layout == LAYOUT_MIX => return Ok(false),
        // Outlines written before the layout marker existed: files from the both-speakers
        // recorder are 48 kHz and newer than it; mark them instead of mixing them twice.
        Some(mut p) if is_unmarked_mix(path) => {
            p.layout = LAYOUT_MIX.into();
            save_peaks(path, &p)?;
            return Ok(false);
        }
        _ => {}
    }
    let backup = path.with_extension(format!("split.{ext}"));
    anyhow::ensure!(!backup.exists(), "{} already exists", backup.display());
    let mut outline = decode_peaks(path, true)?;
    let wav = path.with_extension("remix.src.wav");
    let mixed = path.with_extension("remix.tmp.wav");
    let result = (|| {
        decode_to_wav(path, &wav, None)?;
        let mut r = hound::WavReader::open(&wav)?;
        let spec = r.spec();
        anyhow::ensure!(spec.channels == 2, "not a two-channel recording");
        let mut w = hound::WavWriter::create(&mixed, spec)?;
        let mut it = r.samples::<i16>();
        while let (Some(l), Some(rr)) = (it.next(), it.next()) {
            let (m, c) = (l? as f32 / 32768.0, rr? as f32 / 32768.0);
            w.write_sample(to_i16(m * MIC_PAN.0 + c * CALL_PAN.0))?;
            w.write_sample(to_i16(m * MIC_PAN.1 + c * CALL_PAN.1))?;
        }
        w.finalize()?;
        // Keep the original's quality class: old 16 kHz files were 64 kbps.
        let bitrate = if spec.sample_rate >= 44_100 { BITRATE } else { BITRATE / 2 };
        let out = path.with_extension(format!("remix.{ext}"));
        if ext == "wav" {
            std::fs::copy(&mixed, &out)?;
        } else {
            recording_file::encode(&mixed, &out, bitrate).context("encoding the remix failed")?;
        }
        // Keep the file's date so retention still counts from when it was recorded.
        if let Ok(t) = std::fs::metadata(path).and_then(|m| m.modified()) {
            if let Ok(f) = std::fs::File::options().write(true).open(&out) {
                let _ = f.set_modified(t);
            }
        }
        std::fs::rename(path, &backup)?;
        std::fs::rename(&out, path)?;
        Ok(())
    })();
    let _ = std::fs::remove_file(&wav);
    let _ = std::fs::remove_file(&mixed);
    result?;
    outline.layout = LAYOUT_MIX.into();
    save_peaks(path, &outline)?;
    Ok(true)
}

/// When recordings started mixing both voices into both channels (before that, every file was
/// mic left / call right).
const MIX_SINCE_UNIX: u64 = 1795396702; // 2026-11-23T01:18:22Z

/// A recording made by the both-speakers recorder before peaks.json carried a layout: 48 kHz
/// (older layouts were 16 kHz, or 48 kHz from builds before the mix) and newer than the mix.
fn is_unmarked_mix(path: &Path) -> bool {
    let newer = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .is_some_and(|d| d.as_secs() >= MIX_SINCE_UNIX);
    newer && sample_rate(path).is_some_and(|r| r >= 44_100)
}

fn meeting_dirs(root: &Path) -> impl Iterator<Item = std::fs::DirEntry> {
    // Retention must never descend through a meeting folder that is a link and delete
    // unrelated files. The audio folder itself may be a link the user made to move recordings.
    std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|ty| ty.is_dir()))
}

/// Bring every kept recording to the current layout (see `remix_split_recording`). Returns how
/// many were converted.
pub fn remix_all_split_recordings() -> usize {
    let mut n = 0;
    for meeting in meeting_dirs(&crate::paths::audio_dir()) {
        for (_, p) in recordings_in(&meeting.path()) {
            match remix_split_recording(&p) {
                Ok(true) => n += 1,
                Ok(false) => {}
                Err(e) => log::warn!("converting {}: {e:#}", p.display()),
            }
        }
    }
    n
}

pub fn delete_recordings(meeting_id: &str) -> Result<()> {
    anyhow::ensure!(valid_id(meeting_id), "invalid meeting id");
    let dir = crate::paths::audio_dir().join(meeting_id);
    if dir.try_exists()? {
        std::fs::remove_dir_all(&dir).context("deleting recordings")?;
    }
    Ok(())
}

/// Delete recordings older than `days` (by file modification time). Returns files removed.
pub fn enforce_retention(days: u32) -> usize {
    if days == 0 {
        return 0;
    }
    let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(days as u64 * 86_400);
    let mut removed = 0;
    for meeting in meeting_dirs(&crate::paths::audio_dir()) {
        for f in std::fs::read_dir(meeting.path()).into_iter().flatten().filter_map(|e| e.ok()) {
            let old = f.metadata().and_then(|m| m.modified()).map(|t| t < cutoff).unwrap_or(false);
            if old && std::fs::remove_file(f.path()).is_ok() {
                removed += 1;
            }
        }
        let _ = std::fs::remove_dir(meeting.path()); // only succeeds when empty
    }
    removed
}

/// Bytes used by kept recordings.
pub fn usage_bytes() -> u64 {
    meeting_dirs(&crate::paths::audio_dir())
        .flat_map(|m| std::fs::read_dir(m.path()).into_iter().flatten().filter_map(|e| e.ok()))
        .filter_map(|f| f.metadata().ok())
        .map(|m| m.len())
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt()
    }

    fn read_stereo(p: &Path) -> (Vec<f32>, Vec<f32>) {
        let raw = p.with_extension("check.wav");
        decode_to_wav(p, &raw, None).unwrap();
        let mut r = hound::WavReader::open(&raw).unwrap();
        let v: Vec<f32> = r.samples::<i16>().map(|s| s.unwrap() as f32 / 32768.0).collect();
        (v.iter().step_by(2).copied().collect(), v.iter().skip(1).step_by(2).copied().collect())
    }

    fn noise(n: usize, seed: &mut u32) -> Vec<f32> {
        (0..n)
            .map(|_| {
                *seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                (*seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5
            })
            .collect()
    }

    #[test]
    fn records_mixes_and_encodes() {
        let dir = std::env::temp_dir().join(format!("milkrice-rec-{}", uuid::Uuid::new_v4()));
        let base = dir.join("0");
        let mut r = AudioRecorder::create(&base).unwrap();
        assert!(recordings_in(&dir).is_empty(), "an unfinished recording must not be listed");
        let tone: Vec<f32> = (0..16_000).map(|i| (i as f32 * 0.05).sin() * 0.3).collect();
        let hi: Vec<f32> = (0..48_000).map(|i| (i as f32 * 0.02).sin() * 0.3).collect();
        // Fixed timestamps: a slow machine must not look like a capture gap.
        let t0 = Instant::now();
        r.write_at(AudioSource::Mic, &tone, &hi, t0);
        r.write_at(AudioSource::System, &tone[..8000], &[], t0); // starts late -> padded; upsampled
        r.write_at(AudioSource::Mic, &tone, &hi, t0);
        let out = r.finish().unwrap();
        assert!(out.is_file());
        assert!(!base.with_extension("rec.wav").exists());
        let p = peaks(&out).unwrap();
        // ~2 s of audio at 100 ms steps; the call side only joins after the first second.
        assert!((19..=22).contains(&p.mic.len()), "{} steps", p.mic.len());
        assert!(p.mic[5] > 150 && p.call[5] < 50 && p.call[12] > 150, "{p:?}");
        assert_eq!(peaks(&out).unwrap(), p, "cached outline differs");
        assert!(recordings_in(&dir).len() == 1, "the cache must not be listed as a recording");
        assert!(std::fs::metadata(&out).unwrap().len() > 1000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A gap on one side (a capture that restarted) must not shift the rest of the recording.
    #[test]
    fn gap_on_one_side_keeps_sides_in_step() {
        let dir = std::env::temp_dir().join(format!("milkrice-rec-{}", uuid::Uuid::new_v4()));
        let base = dir.join("0");
        let mut r = AudioRecorder::create(&base).unwrap();
        r.aec = None;
        let sec = RECORD_RATE as usize;
        let block = sec / 10;
        let quiet = vec![0.0f32; block];
        // A tone: compression drops a constant level, which nobody can hear.
        let loud: Vec<f32> = (0..block).map(|i| (i as f32 * 0.03).sin() * 0.7).collect();
        // 3 s of call audio; the mic delivers its first second, then nothing for 1 s, then a
        // loud final second.
        let t0 = Instant::now();
        for t in 0..30 {
            let now = t0 + Duration::from_millis(100 * t);
            r.write_at(AudioSource::System, &[], &quiet, now);
            if t < 10 {
                r.write_at(AudioSource::Mic, &[], &quiet, now);
            } else if t >= 20 {
                r.write_at(AudioSource::Mic, &[], &loud, now);
            }
        }
        let out = r.finish().unwrap();
        let (mic, right) = read_stereo(&out);
        // Both voices play from both speakers (the mic a little to the left).
        assert!(rms(&right[2 * sec + sec / 4..3 * sec - sec / 4]) > 0.15, "mic missing on the right");
        // The loud part lands in the last second, not right after the first.
        assert!(rms(&mic[sec + sec / 4..2 * sec - sec / 4]) < 0.05, "gap was not kept");
        assert!(rms(&mic[2 * sec + sec / 4..3 * sec - sec / 4]) > 0.3, "loud part misplaced");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A recording from before the both-speakers layout is converted, and its original kept.
    #[test]
    fn converts_split_recordings_and_keeps_the_original() {
        let dir = std::env::temp_dir().join(format!("milkrice-rec-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("0.wav");
        let mut w = hound::WavWriter::create(&path, hound::WavSpec { channels: 2, sample_rate: 16_000, bits_per_sample: 16, sample_format: hound::SampleFormat::Int }).unwrap();
        for i in 0..32_000 {
            // Mic on the left for the first second, call on the right for the second.
            let v = ((i as f32 * 0.07).sin() * 0.5 * 32767.0) as i16;
            w.write_sample(if i < 16_000 { v } else { 0 }).unwrap();
            w.write_sample(if i >= 16_000 { v } else { 0 }).unwrap();
        }
        w.finalize().unwrap();
        assert!(remix_split_recording(&path).unwrap());
        assert!(dir.join("0.split.wav").is_file(), "original not kept");
        assert_eq!(recordings_in(&dir).len(), 1, "the backup must not be listed as a recording");
        let p = peaks(&path).unwrap();
        assert_eq!(p.layout, LAYOUT_MIX);
        assert!(p.sides && p.mic[5] > 150 && p.call[5] < 50 && p.call[15] > 150 && p.mic[15] < 50, "{p:?}");
        let (l, r) = read_stereo(&path);
        assert!(rms(&r[2000..14000]) > 0.1 && rms(&l[18000..30000]) > 0.1, "voices not in both channels");
        assert!(!remix_split_recording(&path).unwrap(), "converted twice");

        // A both-speakers recording from before peaks.json had a layout is left alone.
        let t = Instant::now();
        let rec = dir.join("5").with_extension(recording_file::EXTENSION);
        let mut r = AudioRecorder::create(&dir.join("5")).unwrap();
        r.write_at(AudioSource::Mic, &[], &[0.2; 48_000], t);
        r.write_at(AudioSource::System, &[], &[0.2; 48_000], t);
        assert_eq!(r.finish().unwrap(), rec);
        let cache = rec.with_extension("peaks.json");
        let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(&cache).unwrap()).unwrap();
        v.as_object_mut().unwrap().remove("layout");
        std::fs::write(&cache, serde_json::to_vec(&v).unwrap()).unwrap();
        assert!(!remix_split_recording(&rec).unwrap(), "a mixed recording was mixed again");
        assert!(!rec.with_extension(format!("split.{}", recording_file::EXTENSION)).exists());
        assert_eq!(read_peaks_cache(&rec).unwrap().layout, LAYOUT_MIX);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Call audio leaking into the mic (delayed and quieter, as through speakers) is removed.
    #[test]
    fn removes_call_audio_leaking_into_the_mic() {
        let dir = std::env::temp_dir().join(format!("milkrice-rec-{}", uuid::Uuid::new_v4()));
        let base = dir.join("0");
        let mut r = AudioRecorder::create(&base).unwrap();
        let sec = RECORD_RATE as usize;
        let mut seed = 7;
        let far = noise(6 * sec, &mut seed);
        let delay = sec / 10; // 100 ms speaker-to-mic
        let mic: Vec<f32> = (0..far.len()).map(|i| if i >= delay { far[i - delay] * 0.3 } else { 0.0 }).collect();
        let t0 = Instant::now();
        for (f, m) in far.chunks(sec / 10).zip(mic.chunks(sec / 10)) {
            r.write_at(AudioSource::System, &[], f, t0);
            r.write_at(AudioSource::Mic, &[], m, t0);
        }
        let out = r.finish().unwrap();
        let p = peaks(&out).unwrap();
        let avg = |v: &[u8]| v.iter().map(|x| *x as f32).sum::<f32>() / v.len() as f32;
        // Leaked call audio sits at about -21 dB (level ~166); cancelled it must drop well below.
        let after = avg(&p.mic[40..60]);
        assert!(after < 115.0, "echo still at level {after} ({:?})", &p.mic[40..60]);
        assert!(avg(&p.call[40..60]) > 150.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Killed mid-meeting: what was recorded is still there at the next launch.
    #[test]
    fn a_recording_cut_off_by_a_crash_is_finished_later() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("abc");
        let mut r = AudioRecorder::create(&dir.join("5000")).unwrap();
        let t = Instant::now();
        for _ in 0..35 {
            r.write_at(AudioSource::Mic, &[], &[0.2; 4800], t);
            r.write_at(AudioSource::System, &[], &[0.1; 4800], t);
        }
        std::mem::forget(r);
        std::fs::write(dir.join("9000.rec.wav"), b"").unwrap();

        let mut left = unfinished_in(root.path());
        assert_eq!(left.len(), 1, "a file with nothing in it isn't a recording");
        let cut = left.remove(0);
        assert_eq!((cut.meeting_id.as_str(), cut.end_ms), ("abc", 8000));
        let kept = cut.finish().unwrap();
        assert_eq!(recordings_in(&dir), vec![(5000, kept.clone())]);
        assert!(!remix_split_recording(&kept).unwrap(), "taken for a recording in the old layout");
        assert!(unfinished_in(root.path()).is_empty());
    }

    #[test]
    fn recordings_skip_links_and_unfinished_files() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("abc");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("10.wav"), b"audio").unwrap();
        std::fs::write(dir.join("20.rec.wav"), b"pending").unwrap();
        symlink(dir.join("10.wav"), dir.join("30.wav")).unwrap();
        let link = root.path().join("def");
        symlink(&dir, &link).unwrap();
        assert_eq!(meeting_dirs(root.path()).count(), 1);
        assert!(recordings_in(&link).is_empty());
        assert_eq!(recordings_in(&dir), vec![(10, dir.join("10.wav"))]);
        assert!(AudioRecorder::create(&link.join("10")).is_err());
    }

    #[test]
    fn recordings_can_live_behind_a_linked_audio_folder() {
        use std::os::unix::fs::symlink;
        let real = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("audio");
        symlink(real.path(), &root).unwrap();
        let dir = root.join("abc");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("10.wav"), b"audio").unwrap();
        assert_eq!(meeting_dirs(&root).count(), 1);
        assert!(AudioRecorder::create(&dir.join("20")).is_ok());
    }
}
