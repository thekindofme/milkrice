//! Microphone and call audio on Linux, from PipeWire or PulseAudio. Call audio is the monitor of
//! the default output: whatever any app plays there. No permission prompt stands in front of
//! either, so Milkrice shows when it is recording.
//!
//! The server mixes to mono and resamples to 48 kHz. One thread per capture reads it, and the
//! server buffers for as long as that thread is busy.
use super::resample::Mono16k;
use super::{CaptureErrors, CaptureHandle, RECORD_RATE};
use crate::pulse::{Devices, Server};
use crate::types::{AudioFrame, AudioSource};
use anyhow::{anyhow, bail, Context as _, Result};
use crossbeam_channel::{bounded, Sender};
use libpulse_binding as pa;
use pa::def::BufferAttr;
use pa::proplist::Proplist;
use pa::sample::{Format, Spec};
use pa::stream::{FlagSet, PeekResult, State, Stream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(8);
/// How often to look for a new default device (headphones plugged in).
const FOLLOW_EVERY: Duration = Duration::from_secs(1);
/// While devices change over there can be none for a moment.
const CHANGEOVER: Duration = Duration::from_secs(1);
const SAMPLE: usize = std::mem::size_of::<f32>();

pub fn list_input_devices() -> Vec<String> {
    match Server::connect(false).and_then(|mut s| s.devices()) {
        Ok(d) => {
            let default = d.default_input().map(|i| i.label.clone());
            let rest = d.inputs.iter().map(|i| i.label.clone()).filter(|l| Some(l) != default.as_ref());
            default.iter().cloned().chain(rest).collect()
        }
        Err(e) => {
            log::warn!("cannot list microphones: {e:#}");
            Vec::new()
        }
    }
}

pub fn default_devices() -> (Option<String>, Option<String>) {
    match Server::connect(false).and_then(|mut s| s.devices()) {
        Ok(d) => (d.default_input().map(|i| i.label.clone()), d.default_output().and_then(|o| o.label.clone())),
        Err(e) => {
            log::warn!("cannot read the default audio devices: {e:#}");
            (None, None)
        }
    }
}

/// Whether there is a sound server to record from.
pub fn available() -> bool {
    Server::connect(false).is_ok()
}

/// What a capture listens to.
enum Listen {
    Mic(Option<String>),
    Calls,
}

impl Listen {
    fn source(&self) -> AudioSource {
        match self {
            Listen::Mic(_) => AudioSource::Mic,
            Listen::Calls => AudioSource::System,
        }
    }

    /// The server's name for the source to record.
    fn pick(&self, d: &Devices) -> Result<String> {
        match self {
            Listen::Calls => d.default_output().map(|o| o.monitor.clone()).context("no default audio output"),
            Listen::Mic(wanted) => {
                let chosen = wanted.as_ref().and_then(|w| d.inputs.iter().find(|i| i.label == *w));
                chosen.or_else(|| d.default_input()).map(|i| i.name.clone()).context("no microphone found")
            }
        }
    }
}

pub fn start_mic(device: Option<String>, tx: Sender<AudioFrame>, errors: Option<CaptureErrors>, hires: bool) -> Result<CaptureHandle> {
    start(Listen::Mic(device), tx, errors, hires)
}

pub fn start_system(tx: Sender<AudioFrame>, errors: Option<CaptureErrors>, hires: bool) -> Result<CaptureHandle> {
    start(Listen::Calls, tx, errors, hires)
}

fn start(listen: Listen, tx: Sender<AudioFrame>, errors: Option<CaptureErrors>, hires: bool) -> Result<CaptureHandle> {
    let stop = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = bounded::<Result<()>>(1);
    let stopped = stop.clone();
    let source = listen.source();
    let thread = std::thread::Builder::new()
        .name(format!("milkrice-pulse-{source:?}").to_lowercase())
        .spawn(move || {
            let mut capture = match Capture::open(listen, hires) {
                Ok(c) => {
                    // The starter may have timed out; it then set `stopped` too.
                    let _ = ready_tx.send(Ok(()));
                    c
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            if let Err(e) = capture.run(&tx, &stopped) {
                log::error!("{source:?} capture stopped: {e:#}");
                if let Some(errs) = errors {
                    // A full queue already holds an error for the session to act on.
                    let _ = errs.try_send((source, format!("{e:#}")));
                }
            }
        })
        .context("spawning the capture thread")?;
    match ready_rx.recv_timeout(STARTUP_TIMEOUT) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(e),
        Err(_) => {
            stop.store(true, Ordering::Relaxed);
            return Err(anyhow!("timed out opening the audio device"));
        }
    }
    Ok(CaptureHandle::new(move || {
        stop.store(true, Ordering::Relaxed);
        if thread.join().is_err() {
            log::error!("the {source:?} capture thread panicked");
        }
    }))
}

struct Capture {
    // Declared before the server so it is released first.
    stream: Stream,
    server: Server,
    listen: Listen,
    /// The source being recorded, by the server's name.
    device: String,
    resampler: Mono16k,
}

impl Capture {
    fn open(listen: Listen, hires: bool) -> Result<Self> {
        let mut server = Server::connect(true)?;
        let devices = server.devices()?;
        let device = listen.pick(&devices)?;
        if let Listen::Mic(Some(wanted)) = &listen {
            if !devices.inputs.iter().any(|i| i.label == *wanted) {
                log::warn!("microphone '{wanted}' not found; using the system default");
            }
        }
        let stream = record(&mut server, &device, listen.source())?;
        log::info!("{:?} capture from '{device}'", listen.source());
        Ok(Self { stream, server, listen, device, resampler: Mono16k::with_hires(RECORD_RATE, hires)? })
    }

    fn run(&mut self, tx: &Sender<AudioFrame>, stop: &AtomicBool) -> Result<()> {
        let mut checked = Instant::now();
        let mut without_device = None;
        while !stop.load(Ordering::Relaxed) {
            self.server.step(Duration::from_millis(50))?;
            if !self.forward(tx)? {
                return Ok(());
            }
            // The stream ends with its device; often another one has already taken over.
            if checked.elapsed() > FOLLOW_EVERY || self.stream.get_state() != State::Ready {
                match self.follow_default() {
                    Ok(()) => {
                        checked = Instant::now();
                        without_device = None;
                    }
                    Err(e) if without_device.get_or_insert_with(Instant::now).elapsed() > CHANGEOVER => return Err(e),
                    Err(_) => {}
                }
            }
        }
        Ok(())
    }

    /// Hand on what has arrived; false once the session has gone.
    fn forward(&mut self, tx: &Sender<AudioFrame>) -> Result<bool> {
        if self.stream.get_state() != State::Ready {
            return Ok(true);
        }
        let source = self.listen.source();
        let mut mono = Vec::new();
        loop {
            match self.stream.peek().context("reading audio")? {
                PeekResult::Empty => break,
                // Audio the server lost: silence keeps both sides in step.
                PeekResult::Hole(bytes) => mono.resize(mono.len() + bytes / SAMPLE, 0.0),
                PeekResult::Data(bytes) => mono.extend(bytes.as_chunks::<SAMPLE>().0.iter().map(|b| f32::from_ne_bytes(*b))),
            }
            self.stream.discard().context("reading audio")?;
        }
        let mut open = true;
        self.resampler.push(&mono, |samples, hires| {
            open = open && tx.send(AudioFrame { source, samples, hires }).is_ok();
        });
        Ok(open)
    }

    /// Move to the new default device when it changed, or when the current one is gone. A chosen
    /// microphone stays chosen.
    fn follow_default(&mut self) -> Result<()> {
        let device = self.listen.pick(&self.server.devices()?)?;
        if device != self.device || self.stream.get_state() != State::Ready {
            log::info!("{:?} capture moves from '{}' to '{device}'", self.listen.source(), self.device);
            self.stream = record(&mut self.server, &device, self.listen.source())?;
            self.device = device;
        }
        Ok(())
    }
}

fn record(server: &mut Server, device: &str, source: AudioSource) -> Result<Stream> {
    let (title, key) = match source {
        AudioSource::Mic => ("Your microphone", "milkrice-mic"),
        AudioSource::System => ("Call audio", "milkrice-calls"),
    };
    let mut props = Proplist::new().context("creating a property list")?;
    // The server remembers volume and mute per app. Without a key each, muting one of the two
    // streams in a volume panel would also mute the other the next time.
    let _ = props.set_str("module-stream-restore.id", key);
    let spec = Spec { format: Format::FLOAT32NE, channels: 1, rate: RECORD_RATE };
    let mut stream = Stream::new_with_proplist(&mut server.context, title, &spec, None, &mut props).context("creating the audio stream")?;
    let attr = BufferAttr { maxlength: u32::MAX, tlength: u32::MAX, prebuf: u32::MAX, minreq: u32::MAX, fragsize: RECORD_RATE / 20 * SAMPLE as u32 };
    // When a microphone is unplugged the server would move its stream to whatever is left, which
    // can be the call audio: the others' words would be written down as yours.
    let flags = FlagSet::ADJUST_LATENCY | FlagSet::DONT_MOVE;
    stream.connect_record(Some(device), Some(&attr), flags).context("opening the audio device")?;
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match stream.get_state() {
            State::Ready => return Ok(stream),
            State::Failed | State::Terminated => bail!("the sound server refused to record from '{device}'"),
            _ if Instant::now() > deadline => bail!("the sound server didn't open '{device}'"),
            _ => server.step(Duration::from_millis(50))?,
        }
    }
}
