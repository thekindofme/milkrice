//! Finding the `milkrice` command line tool this app ships with.
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The milkrice-cli that came with this app, to link `~/.local/bin/milkrice` to. None when a Linux
/// package installed the command itself.
pub fn shipped() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    if std::env::var_os("APPIMAGE").is_some() {
        return appimage_cli(&exe);
    }
    let p = exe.parent()?.join("milkrice-cli");
    p.is_file().then_some(p)
}

/// An AppImage's files vanish when the app quits, but agents run the command any time: keep a
/// copy in the data folder, as new as this app.
fn appimage_cli(exe: &Path) -> Option<PathBuf> {
    static COPY: OnceLock<Option<PathBuf>> = OnceLock::new();
    COPY.get_or_init(|| {
        let copy = || -> anyhow::Result<PathBuf> {
            let shipped = exe.with_file_name("milkrice");
            let dir = milkrice_core::paths::data_dir().join("bin");
            let kept = dir.join("milkrice-cli");
            if std::fs::read(&kept).ok() != Some(std::fs::read(&shipped)?) {
                std::fs::create_dir_all(&dir)?;
                let partial = dir.join("milkrice-cli.partial");
                std::fs::copy(&shipped, &partial)?;
                std::fs::rename(&partial, &kept)?;
            }
            Ok(kept)
        };
        copy().inspect_err(|e| log::error!("couldn't copy the milkrice command out of the AppImage: {e}")).ok()
    })
    .clone()
}
