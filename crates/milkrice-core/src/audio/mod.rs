//! Audio capture.
//! macOS: the mic via cpal, and system audio (everyone else on the call) via a Core Audio
//! process tap, which also hears iPhone/FaceTime calls; ScreenCaptureKit is the fallback.
//! Linux: both from the sound server, PipeWire or PulseAudio.
//! Every frame sent downstream is 16 kHz mono f32 (see `crate::SAMPLE_RATE`).
use crate::types::{AudioFrame, AudioSource};
use anyhow::Result;

#[cfg(target_os = "macos")]
mod mic;
#[cfg(not(target_os = "macos"))]
mod pulse;
#[cfg(not(target_os = "macos"))]
use pulse as mic;
mod resample;
#[cfg(target_os = "macos")]
mod system;
#[cfg(target_os = "macos")]
mod tap;
use crossbeam_channel::Sender;

pub use resample::RECORD_RATE;

/// Stops capture when dropped or when `stop()` is called.
pub struct CaptureHandle {
    stop: Option<Box<dyn FnOnce() + Send>>,
}

impl CaptureHandle {
    pub fn new(stop: impl FnOnce() + Send + 'static) -> Self {
        Self { stop: Some(Box::new(stop)) }
    }
    pub fn stop(mut self) {
        if let Some(f) = self.stop.take() {
            f()
        }
    }
}

impl Drop for CaptureHandle {
    fn drop(&mut self) {
        if let Some(f) = self.stop.take() {
            f()
        }
    }
}

/// Names of available input devices (default first, deduped).
pub fn list_input_devices() -> Vec<String> {
    mic::list_input_devices()
}

/// Names of the current system default input and output devices.
pub fn default_devices() -> (Option<String>, Option<String>) {
    mic::default_devices()
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct MicProbe {
    pub name: String,
    /// Peak absolute sample over the probe window (0..1).
    pub peak: f32,
    /// Exact zeros only: the device is muted, disconnected or blocked.
    pub digital_silence: bool,
    pub error: Option<String>,
}

/// Listen on every input device at once for `ms` milliseconds and report what each one hears.
/// Used to find the mic that actually picks up the user when the chosen one is silent.
pub fn probe_inputs(ms: u64) -> Vec<MicProbe> {
    let names = list_input_devices();
    let mut probes = Vec::new();
    for name in names {
        let (tx, rx) = crossbeam_channel::bounded::<AudioFrame>(256);
        match start_mic(Some(name.clone()), tx) {
            Ok(h) => probes.push((name, Some((h, rx)), None)),
            Err(e) => probes.push((name, None, Some(e.to_string()))),
        }
    }
    std::thread::sleep(std::time::Duration::from_millis(ms));
    probes
        .into_iter()
        .map(|(name, cap, error)| match cap {
            Some((h, rx)) => {
                h.stop();
                let mut peak = 0f32;
                let mut any = false;
                let mut nonzero = false;
                while let Ok(f) = rx.try_recv() {
                    any = true;
                    for v in &f.samples {
                        peak = peak.max(v.abs());
                        nonzero |= *v != 0.0;
                    }
                }
                MicProbe { name, peak, digital_silence: any && !nonzero, error: if any { None } else { Some("no audio".into()) } }
            }
            None => MicProbe { name, peak: 0.0, digital_silence: false, error },
        })
        .collect()
}

/// Where a running capture reports that it failed (device unplugged, stream stopped by the OS).
pub type CaptureErrors = Sender<(AudioSource, String)>;

/// Start capturing the microphone. `device` = None uses the system default input.
pub fn start_mic(device: Option<String>, tx: Sender<AudioFrame>) -> Result<CaptureHandle> {
    mic::start_mic(device, tx, None, false)
}

/// Like `start_mic`, reporting stream errors (e.g. the device went away) to `errors`. With
/// `hires`, frames also carry 48 kHz audio for a kept recording (`AudioFrame::hires`).
pub fn start_mic_watched(
    device: Option<String>,
    tx: Sender<AudioFrame>,
    errors: CaptureErrors,
    hires: bool,
) -> Result<CaptureHandle> {
    mic::start_mic(device, tx, Some(errors), hires)
}

/// Start capturing system output audio (other meeting participants).
pub fn start_system(tx: Sender<AudioFrame>) -> Result<CaptureHandle> {
    start_system_inner(tx, None, false)
}

/// Like `start_system`, reporting an unexpected stream stop to `errors`; `hires` as for
/// `start_mic_watched`.
pub fn start_system_watched(tx: Sender<AudioFrame>, errors: CaptureErrors, hires: bool) -> Result<CaptureHandle> {
    start_system_inner(tx, Some(errors), hires)
}

fn start_system_inner(tx: Sender<AudioFrame>, errors: Option<CaptureErrors>, hires: bool) -> Result<CaptureHandle> {
    #[cfg(target_os = "macos")]
    {
        // MILKRICE_SYSTEM_CAPTURE=sck forces the old ScreenCaptureKit path (diagnostics).
        if std::env::var("MILKRICE_SYSTEM_CAPTURE").as_deref() != Ok("sck") {
            match tap::start(tx.clone(), errors.clone(), hires) {
                Ok(h) => return Ok(h),
                Err(e) => log::warn!("process tap unavailable ({e:#}); using ScreenCaptureKit"),
            }
        }
        system::start(tx, errors, hires)
    }
    #[cfg(not(target_os = "macos"))]
    {
        mic::start_system(tx, errors, hires)
    }
}

/// Whether the app may capture system audio: System Audio Recording (process tap) or Screen
/// Recording (ScreenCaptureKit fallback) on macOS. Linux has no such permission, only a sound
/// server that is there or not.
pub fn system_audio_permitted() -> bool {
    #[cfg(target_os = "macos")]
    {
        tap::permission() == tap::TapPermission::Granted || system::permitted()
    }
    #[cfg(not(target_os = "macos"))]
    {
        mic::available()
    }
}

/// If System Audio Recording (needed to hear iPhone and FaceTime calls) has never been asked
/// for, ask now on a background thread. Called at launch so the prompt never lands in the
/// middle of a recording, when the tap would only get silence.
pub fn ask_call_audio_permission_if_unknown() {
    #[cfg(target_os = "macos")]
    if tap::permission() == tap::TapPermission::Unknown {
        std::thread::spawn(|| {
            let p = tap::request_permission();
            log::info!("System Audio Recording permission: {p:?}");
        });
    }
}

/// Ask for system audio permission (macOS opens the prompt / Settings once). Blocks until the
/// System Audio Recording prompt is answered.
pub fn request_system_audio_permission() -> bool {
    #[cfg(target_os = "macos")]
    {
        // The tap's own permission covers calls too; Screen Recording keeps the fallback working.
        let tap = tap::request_permission() == tap::TapPermission::Granted;
        tap || system::request_permission()
    }
    #[cfg(not(target_os = "macos"))]
    {
        mic::available()
    }
}
