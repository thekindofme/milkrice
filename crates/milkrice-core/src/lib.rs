//! Milkrice core: local-first meeting capture, transcription, speakers, calendar and AI notes.
pub mod agent;
pub mod agents_install;
pub mod audio;
pub mod audio_rec;
pub mod calendar;
mod capture_watch;
pub mod catalog;
pub mod detect;
pub mod folders;
pub mod diarize;
pub mod ics;
pub mod llm;
pub mod mcp;
pub mod models;
pub mod names;
pub mod obsidian;
pub mod paths;
pub mod permissions;
#[cfg(not(target_os = "macos"))]
mod pulse;
pub mod recording_file;
pub mod session;
pub mod store;
pub mod stt;
pub mod types;
pub mod vad;

pub use types::*;
pub use transcribe_rs;
pub use crossbeam_channel::{bounded, Receiver};

/// What to call the computer Milkrice runs on.
pub const THIS_COMPUTER: &str = if cfg!(target_os = "macos") { "this Mac" } else { "this computer" };

/// A duration in whole minutes, rounded to the nearest.
pub(crate) fn rounded_minutes(ms: u64) -> u64 {
    (ms + 30_000) / 60_000
}
