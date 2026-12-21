//! Opt-in local recording of a meeting, 48 kHz stereo, saved as AAC (.m4a, ~58 MB/hour) next to the transcript so moments can be replayed.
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
use crate::types::{AudioSource, SAMPLE_RATE};
use aec3::nodes::audio::AudioFormat;
use aec3::pipelines::linear::{self, LinearPipeline};
use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub struct AudioRecorder {
    base: PathBuf,
    out: hound::WavWriter<std::io::BufWriter<std::fs::File>>,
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
    /// First write error (e.g. disk full): writing stops and `finish` reports it.
    failed: Option<String>,
}

/// Stereo placement of each side: (left gain, right gain). Both voices in both speakers, you a
/// little to the left and the call a little to the right, so overlapping talk stays easy to
/// follow.
const MIC_PAN: (f32, f32) = (0.7, 0.4);
const CALL_PAN: (f32, f32) = (0.4, 0.7);

fn spec() -> hound::WavSpec {
    hound::WavSpec { channels: 2, sample_rate: RECORD_RATE, bits_per_sample: 16, sample_format: hound::SampleFormat::Int }
}

/// AAC bitrate for the stereo file (64 kbps per side).
const AAC_BITRATE: &str = "128000";

/// Echo canceller frame: 10 ms.
const FRAME: usize = (RECORD_RATE / 100) as usize;

/// Captures deliver every ~100 ms. A source silent for longer than this had a gap (a capture
/// restarted, or call audio only just started): on its return it is padded with silence up to
/// the other side so both stay in time.
const GAP: Duration = Duration::from_millis(400);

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
        }
        // In progress under a name `recordings` skips until it is finished. A file left by a
        // crash is replaced: nothing reads it, and resuming the meeting reuses its offset.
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
            failed: None,
        })
    }

    /// `samples` is the 16 kHz transcription stream, `hires` the 48 kHz copy (preferred).
    pub fn write(&mut self, source: AudioSource, samples: &[f32], hires: &[f32]) {
        self.write_at(source, samples, hires, Instant::now())
    }

    fn write_at(&mut self, source: AudioSource, samples: &[f32], hires: &[f32], now: Instant) {
        let i = source as usize;
        let other = 1 - i;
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
        while self.queue[mic].len() >= FRAME && self.queue[sys].len() >= FRAME {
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
            for (m, c) in left.iter().zip(&self.sys_frame) {
                if self.failed.is_none() {
                    let w = self
                        .out
                        .write_sample(to_i16(m * MIC_PAN.0 + c * CALL_PAN.0))
                        .and_then(|_| self.out.write_sample(to_i16(m * MIC_PAN.1 + c * CALL_PAN.1)));
                    if let Err(e) = w {
                        log::warn!("audio recording stopped growing: {e}");
                        self.failed = Some(e.to_string());
                    }
                }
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

    /// Close and compress. Returns the .m4a path (or the .wav if AAC encoding isn't available).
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
        let raw = self.base.with_extension("rec.wav");
        let m4a = self.base.with_extension("m4a");
        let ok = !m4a.is_symlink() && std::process::Command::new("/usr/bin/afconvert")
            .args(["-f", "m4af", "-d", "aac", "-b", AAC_BITRATE])
            .arg(&raw)
            .arg(&m4a)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        let saved = if ok && m4a.is_file() {
            let _ = std::fs::remove_file(&raw);
            m4a
        } else {
            log::warn!("AAC encoding unavailable; keeping WAV recording");
            let wav = self.base.with_extension("wav");
            std::fs::rename(&raw, &wav)?;
            wav
        };
        // What was written is kept, but the caller hears that the end is missing.
        if let Some(e) = self.failed {
            anyhow::bail!("recording is incomplete ({e}); kept what was saved at {}", saved.display());
        }
        Ok(saved)
    }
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
        .filter(|p| matches!(p.extension().and_then(|e| e.to_str()), Some("m4a") | Some("wav")))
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

/// Decode any recording to 16-bit WAV (optionally resampled) with the system's converter.
fn decode_to_wav(src: &Path, dst: &Path, rate: Option<u32>) -> Result<()> {
    let fmt = match rate {
        Some(r) => format!("LEI16@{r}"),
        None => "LEI16".into(),
    };
    let ok = std::process::Command::new("/usr/bin/afconvert")
        .args(["-f", "WAVE", "-d", &fmt])
        .arg(src)
        .arg(dst)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    anyhow::ensure!(ok, "could not decode {}", src.display());
    Ok(())
}

/// Convert a recording made with you on the left channel and the call on the right into the
/// current layout (both voices in both channels), keeping the original next to it as
/// `<offset>.split.<ext>`. Writes the per-side outline first, while the sides are still apart.
/// Returns false when the file already has the current layout.
pub fn remix_split_recording(path: &Path) -> Result<bool> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("m4a").to_string();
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
        let bitrate = if spec.sample_rate >= 44_100 { AAC_BITRATE } else { "64000" };
        let out = path.with_extension(format!("remix.{ext}"));
        let ok = if ext == "m4a" {
            std::process::Command::new("/usr/bin/afconvert")
                .args(["-f", "m4af", "-d", "aac", "-b", bitrate])
                .arg(&mixed)
                .arg(&out)
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        } else {
            std::fs::copy(&mixed, &out).is_ok()
        };
        anyhow::ensure!(ok && out.is_file(), "encoding the remix failed");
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

fn sample_rate(path: &Path) -> Option<u32> {
    let out = std::process::Command::new("/usr/bin/afinfo").arg(path).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().find(|l| l.trim_start().starts_with("Data format:"))?;
    line.split(',').find_map(|part| part.trim().strip_suffix(" Hz")?.trim().parse().ok())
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
fn recording_starts_over_a_file_left_by_a_crash() {
    let root = tempfile::tempdir().unwrap();
    let base = root.path().join("abc").join("0");
    std::fs::create_dir(root.path().join("abc")).unwrap();
    std::fs::write(base.with_extension("rec.wav"), b"left by a crash").unwrap();
    assert!(AudioRecorder::create(&base).is_ok());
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

// The recorder encodes and decodes with macOS's afconvert.
#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt()
    }

    fn read_stereo(p: &Path) -> (Vec<f32>, Vec<f32>) {
        let raw = p.with_extension("check.wav");
        assert!(std::process::Command::new("/usr/bin/afconvert")
            .args(["-f", "WAVE", "-d", "LEI16"])
            .arg(p)
            .arg(&raw)
            .status()
            .unwrap()
            .success());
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
        let loud = vec![0.5f32; block];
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
        let rec = dir.join("5").with_extension("m4a");
        let mut r = AudioRecorder::create(&dir.join("5")).unwrap();
        r.write_at(AudioSource::Mic, &[], &[0.2; 48_000], t);
        r.write_at(AudioSource::System, &[], &[0.2; 48_000], t);
        assert_eq!(r.finish().unwrap(), rec);
        let cache = rec.with_extension("peaks.json");
        let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(&cache).unwrap()).unwrap();
        v.as_object_mut().unwrap().remove("layout");
        std::fs::write(&cache, serde_json::to_vec(&v).unwrap()).unwrap();
        assert!(!remix_split_recording(&rec).unwrap(), "a mixed recording was mixed again");
        assert!(!rec.with_extension("split.m4a").exists());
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
}
