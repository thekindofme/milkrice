fn main() {
    // ScreenCaptureKit bindings link the Swift concurrency runtime, which lives in /usr/lib/swift.
    #[cfg(target_os = "macos")]
    println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
    build_info();
    tauri_build::build()
}

/// Stamp the build with where it came from (commit, branch, uncommitted changes, time), so the
/// app can say which code it is running: in the log at launch and in Settings.
fn build_info() {
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default()
    };
    let sha = git(&["rev-parse", "--short=9", "HEAD"]);
    let branch = git(&["rev-parse", "--abbrev-ref", "HEAD"]);
    let dirty = !git(&["status", "--porcelain", "--untracked-files=no"]).is_empty();
    let time = std::process::Command::new("date")
        .args(["-u", "+%Y-%m-%dT%H:%MZ"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    println!("cargo:rustc-env=MILKRICE_GIT_SHA={}", if sha.is_empty() { "unknown" } else { &sha });
    println!("cargo:rustc-env=MILKRICE_GIT_BRANCH={branch}");
    println!("cargo:rustc-env=MILKRICE_GIT_DIRTY={dirty}");
    println!("cargo:rustc-env=MILKRICE_BUILD_TIME={time}");
    // Re-stamp when the checked-out commit or branch changes.
    for p in ["../.git/HEAD", "../.git/index"] {
        println!("cargo:rerun-if-changed={p}");
    }
}
