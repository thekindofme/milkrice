//! Milkrice's built-in plugins, run by the core plugin host. Obsidian export is the only one: it
//! runs as `milkrice-cli plugin run obsidian`, from the `milkrice-cli` bundled beside the app.
use crate::recorder;
use crate::state::AppState;
use anyhow::{anyhow, bail, Result};
use milkrice_core::plugin::builtin::{self, obsidian};
use milkrice_core::plugin::{Host, HostConfig, Limits, Outcome, PluginId, Request, State, Status};
use milkrice_core::store::Change;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};

/// How long Open in Obsidian waits for the note to be written.
const OPEN_WAIT: Duration = Duration::from_secs(10);
/// How long plugins get to exit when the app quits or restarts before their groups are
/// SIGKILLed. Reaping them can add the host's reap time to that.
const QUIT_GRACE: Duration = Duration::from_secs(2);

pub struct Plugins {
    host: Host,
    obsidian: PluginId,
    /// None when no milkrice-cli sits beside the app, as under `cargo tauri dev` before it is built.
    cli: Option<PathBuf>,
    /// The Obsidian settings the plugin was last given; None until it is enabled.
    sent: Mutex<Option<Value>>,
    /// The status the user was last told about, and the last problem they were told.
    told: Mutex<(Status, Option<String>)>,
    missing_told: AtomicBool,
}

/// Start the host and route the store's changes to it. Nothing runs until Obsidian export is on.
pub fn start(app: &AppHandle) -> Result<()> {
    let store = app.state::<AppState>().store.clone();
    let h = app.clone();
    let host = Host::new(HostConfig {
        root: milkrice_core::paths::data_dir(),
        limits: Limits::DEFAULT,
        serve: Box::new(move |_: &PluginId, req: Request| builtin::serve(&store, req)),
        nudge: Box::new(move |id: &PluginId, s: &Status| nudged(&h, id, s)),
    });
    let idle = Status { state: State::Idle, last: None, reports: 0, bad_messages: 0 };
    app.manage(Plugins {
        host,
        obsidian: PluginId::new(obsidian::MANIFEST.id)?,
        cli: crate::commands::cli_path(),
        sent: Mutex::new(None),
        told: Mutex::new((idle, None)),
        missing_told: AtomicBool::new(false),
    });
    let h = app.clone();
    app.state::<AppState>().store.set_change_hook(move |c| changed(&h, &c))?;
    Ok(())
}

fn changed(app: &AppHandle, c: &Change) {
    let Some(p) = app.try_state::<Plugins>() else { return };
    if p.sync_or_tell(app) {
        p.host.changed(c);
    }
}

/// After the settings are saved: meetings already queued are then written with the new
/// settings, or not at all once export is off.
pub fn settings_saved(app: &AppHandle) {
    if let Some(p) = app.try_state::<Plugins>() {
        p.sync_or_tell(app);
    }
}

/// On the host's supervisor thread: emit and return, never wait.
fn nudged(app: &AppHandle, id: &PluginId, s: &Status) {
    let Some(p) = app.try_state::<Plugins>() else { return };
    let problem = {
        let mut told = p.told.lock();
        let problem = obsidian::problem(&told.0, s);
        told.0 = s.clone();
        if problem.is_some() {
            told.1.clone_from(&problem);
        }
        problem
    };
    if let Some(text) = problem {
        log::warn!("Obsidian export: {text}");
        emit(app, id);
    }
}

/// The UI pulls the status after this, so a nudge carries no text that could be stale.
fn emit(app: &AppHandle, id: &PluginId) {
    if let Err(e) = app.emit("plugin-status", json!({ "id": id.as_str() })) {
        log::warn!("plugin-status event: {e}");
    }
}

impl Plugins {
    /// Give the plugin the current Obsidian settings, enabling it the first time export is on.
    /// False while export is off.
    fn sync(&self, app: &AppHandle) -> Result<bool> {
        let want = serde_json::to_value(app.state::<AppState>().settings().obsidian)?;
        let on = !want.is_null();
        let mut sent = self.sent.lock();
        match sent.as_ref() {
            Some(v) if *v == want => {}
            // Null switches the plugin's export off; changes still queued then write nothing.
            Some(_) => self.host.set_settings(&self.obsidian, want.clone())?,
            None if !on => return Ok(false),
            None => {
                let cli = self.cli.as_deref().ok_or_else(|| anyhow!(obsidian::MISSING_CLI))?;
                self.host.enable(builtin::spec(&obsidian::MANIFEST, cli)?, want.clone())?;
            }
        }
        *sent = Some(want);
        Ok(on)
    }

    /// [`Plugins::sync`], with a failure logged or told rather than returned.
    fn sync_or_tell(&self, app: &AppHandle) -> bool {
        match self.sync(app) {
            Ok(on) => on,
            Err(e) if self.cli.is_none() => {
                self.missing(app, &e);
                false
            }
            Err(e) => {
                log::warn!("Obsidian export: {e:#}");
                false
            }
        }
    }

    /// Told once per run: every edit would repeat it.
    fn missing(&self, app: &AppHandle, e: &anyhow::Error) {
        if self.missing_told.swap(true, Ordering::Relaxed) {
            return;
        }
        log::warn!("Obsidian export: {e:#}");
        self.told.lock().1 = Some(obsidian::MISSING_CLI.into());
        emit(app, &self.obsidian);
    }
}

fn plugins(app: &AppHandle) -> Result<tauri::State<'_, Plugins>> {
    app.try_state::<Plugins>().ok_or_else(|| anyhow!("plugins haven't started"))
}

/// For `plugin_status`: the last problem the user was told about, without "Obsidian: ".
pub fn status(app: &AppHandle, id: &str) -> Result<Value> {
    let p = plugins(app)?;
    if id != p.obsidian.as_str() {
        bail!("no plugin {id}");
    }
    let last_error = p.told.lock().1.clone();
    Ok(json!({ "id": id, "last_error": last_error }))
}

/// Write every meeting's note. Returns how many notes were written.
pub fn export_all(app: &AppHandle) -> Result<usize> {
    let p = plugins(app)?;
    if !p.sync(app).map_err(|e| anyhow!("Obsidian: {e:#}"))? {
        bail!("Choose an Obsidian vault or folder first.");
    }
    let ids: Vec<String> = app.state::<AppState>().store.list_meetings(None, 100_000)?.into_iter().map(|m| m.id).collect();
    let rx = p.host.run_now(&p.obsidian, &ids)?;
    // Each meeting is bounded on its own, however many there are.
    let stall = Limits::DEFAULT.longest_event();
    let (mut written, mut failed) = (0, None);
    for _ in &ids {
        match rx.recv_timeout(stall) {
            Ok((_, Outcome::Written(_))) => written += 1,
            Ok((_, Outcome::NotWritten)) => {}
            Ok((_, Outcome::Failed(e))) => {
                failed.get_or_insert(e);
            }
            Err(_) => bail!("Obsidian: Export stopped after {written} notes: the exporter isn't responding."),
        }
    }
    log::info!("exported {written} meetings to Obsidian");
    if let Some(e) = failed {
        bail!("Obsidian: Couldn't update every note ({written} written): {e}");
    }
    Ok(written)
}

/// Write one meeting's note now and return its path.
pub fn write_note(app: &AppHandle, id: &str) -> Result<PathBuf> {
    let p = plugins(app)?;
    if !p.sync(app).map_err(|e| anyhow!("Obsidian: {e:#}"))? {
        bail!("Turn on Obsidian export in Settings first.");
    }
    let rx = p.host.run_now(&p.obsidian, &[id.to_string()])?;
    match rx.recv_timeout(OPEN_WAIT) {
        Ok((_, Outcome::Written(path))) => Ok(path),
        Ok((_, Outcome::NotWritten)) => bail!("Obsidian: There's no note for this meeting yet."),
        Ok((_, Outcome::Failed(e))) => bail!("Obsidian: Couldn't update the note: {e}"),
        Err(_) => bail!("Obsidian: Couldn't update the note"),
    }
}

/// Finish any recording and stop every plugin before the app exits or restarts. The two waits
/// overlap, so plugins add at most `QUIT_GRACE` plus the reap time to quitting, and nothing while
/// a recording is finishing.
pub fn stop_all_and_wait(app: &AppHandle, recording: Duration) {
    let h = app.clone();
    let deadline = Instant::now() + QUIT_GRACE;
    // Host::shutdown returns by its own deadline, so joining it is bounded too.
    let plugins = std::thread::Builder::new().name("plugins quit".into()).spawn(move || {
        if let Some(p) = h.try_state::<Plugins>() {
            p.host.shutdown(deadline);
        }
    });
    recorder::stop_and_wait(app, recording);
    match plugins {
        Ok(t) => {
            if t.join().is_err() {
                log::error!("stopping plugins panicked");
            }
        }
        Err(e) => log::warn!("could not stop plugins: {e}"),
    }
}
