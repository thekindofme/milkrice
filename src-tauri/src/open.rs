//! Hand a file or link to whatever app the system opens it with.
use std::ffi::OsStr;
use std::process::Command;
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
const OPENER: &str = "/usr/bin/open";
#[cfg(not(target_os = "macos"))]
const OPENER: &str = "xdg-open";

/// False when no app is registered for it.
pub fn open(target: impl AsRef<OsStr>) -> bool {
    let Ok(mut child) = Command::new(OPENER).arg(target).spawn() else { return false };
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => return false,
        }
    }
    // On some desktops xdg-open turns into the app itself and lives as long as it does.
    std::thread::spawn(move || child.wait());
    true
}
