mod cli;
mod commands;
mod export;
mod ics;
mod open;
mod recorder;
mod scheduler;
mod state;
mod sync;
mod tray;
mod updater;

use anyhow::Context;
use state::AppState;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{Emitter, Manager, RunEvent, WindowEvent};

pub fn run() {
    init_logging();
    match milkrice_core::paths::migration_outcome() {
        milkrice_core::paths::Migration::Migrated => log::info!("migrated data folder from Margin to Milkrice"),
        milkrice_core::paths::Migration::Failed(e) => log::error!("could not migrate the old Margin data folder (left untouched): {e}"),
        milkrice_core::paths::Migration::NotNeeded => {}
    }
    // Use CoreML/Metal acceleration where the engine supports it.
    transcribe_rs_accel();

    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _, _| tray::show_main(app)))
        // After the single-instance check, which ends a second copy of the app: opening the data
        // closes any meeting still marked as recording. Before the window, which asks for it.
        .plugin(tauri::plugin::Builder::<_, ()>::new("milkrice-data").setup(|app, _| Ok(open_data(app)?)).build())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_autostart::Builder::new().build())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            let handle = app.handle().clone();
            log::info!("{}", commands::build_summary(&handle.config().identifier));
            tray::init(&handle)?;
            quit_when_asked(handle.clone());
            #[cfg(target_os = "linux")]
            reload_crashed_page(&handle)?;
            migrate_login_item(&handle);
            if let Ok(dir) = std::env::var("MILKRICE_SELFTEST") {
                recorder::selftest(handle.clone(), dir.into());
                return Ok(());
            }
            if let Some(secs) = std::env::var("MILKRICE_TEST_EVENT").ok().and_then(|v| v.parse().ok()) {
                recorder::calendar_selftest(handle.clone(), secs);
            }
            let days = handle.state::<AppState>().settings().audio_retention_days;
            let unfinished = unfinished_recordings(&handle);
            let app = handle.clone();
            std::thread::spawn(move || {
                for u in unfinished {
                    let id = u.meeting_id.clone();
                    match u.finish() {
                        Ok(p) => log::info!("finished a recording that was cut off: {}", p.display()),
                        Err(e) => log::error!("couldn't finish a recording that was cut off: {e:#}"),
                    }
                    let _ = app.emit("meeting-updated", serde_json::json!({"id": id}));
                }
                // Opt-in recordings: enforce the retention window.
                let n = milkrice_core::audio_rec::enforce_retention(days);
                if n > 0 {
                    log::info!("deleted {n} recordings older than {days} days");
                }
                // Older recordings had you on the left channel only and the call on the right:
                // convert them so both voices play from both speakers (originals kept).
                let n = milkrice_core::audio_rec::remix_all_split_recordings();
                if n > 0 {
                    log::info!("converted {n} recordings to the both-speakers layout");
                }
            });
            milkrice_core::audio::ask_call_audio_permission_if_unknown();
            scheduler::spawn(handle.clone());
            sync::spawn(handle.clone());
            // If the app was moved, ~/.local/bin/milkrice may point at the old location: fix it.
            std::thread::spawn(|| {
                let home = dirs::home_dir().unwrap_or_default();
                if milkrice_core::agents_install::repair_cli_link(&home, cli::shipped().as_deref()) {
                    log::info!("repointed ~/.local/bin/milkrice at this app");
                }
            });
            // Look for a newer release a few seconds after launch (silent unless one exists).
            {
                let h = handle.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(8));
                    updater::check(&h, false);
                });
            }
            // Warm the speech model so the first recording starts instantly.
            std::thread::spawn(move || {
                let st = handle.state::<AppState>();
                if st.settings().model_id.is_some() {
                    if let Err(e) = recorder::ensure_engine(&st) {
                        log::warn!("model warm-up failed: {e}");
                    }
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_settings,
            commands::save_settings,
            commands::permissions,
            commands::grant_permission,
            commands::open_permission_settings,
            commands::revoke_calendar_access,
            commands::restart_app,
            commands::input_devices,
            commands::audio_devices,
            commands::set_mic,
            commands::mic_test,
            commands::probe_mics,
            commands::list_models,
            commands::download_model,
            commands::cancel_download,
            commands::delete_model,
            commands::providers,
            commands::upcoming_events,
            commands::hidden_events,
            commands::hide_event,
            commands::unhide_event,
            commands::current_prompt,
            commands::add_calendar_feed,
            commands::remove_calendar_feed,
            commands::calendar_sources,
            commands::dismiss_prompt,
            commands::start_event,
            commands::list_meetings,
            commands::get_meeting,
            commands::list_folders,
            commands::discard_if_empty,
            commands::create_folder,
            commands::rename_folder,
            commands::delete_folder,
            commands::set_folder_color,
            commands::set_meeting_folder,
            commands::set_folder_series,
            commands::dismiss_folder_suggestion,
            commands::create_meeting,
            commands::update_meeting,
            commands::update_segment,
            commands::delete_meeting,
            commands::meeting_audio,
            commands::meeting_audio_peaks,
            commands::get_build_info,
            commands::delete_meeting_audio,
            commands::audio_storage,
            commands::rename_speaker,
            commands::start_recording,
            commands::stop_recording,
            commands::pause_recording,
            commands::turn_off_auto_record,
            commands::autostart_get,
            commands::autostart_set,
            commands::rec_state,
            commands::enhance,
            commands::identify_speakers,
            commands::ask,
            commands::ask_all,
            commands::export_markdown,
            commands::obsidian_vaults,
            commands::obsidian_export_all,
            commands::open_in_obsidian,
            commands::agents_status,
            commands::agent_connect,
            commands::sync_status,
            commands::sync_setup,
            commands::sync_pair_start,
            commands::sync_pair_poll,
            commands::sync_pair_accept,
            commands::sync_pair_cancel,
            commands::sync_now,
            commands::sync_leave,
        ]);
    #[cfg(target_os = "macos")]
    let builder = builder.on_web_content_process_terminate(|page| {
        if page_can_reload() {
            if let Err(e) = page.reload() {
                log::error!("couldn't reload the window: {e}");
            }
        }
    });
    builder
        .build(tauri::generate_context!())
        .expect("error while building Milkrice")
        .run(|app, event| match event {
            // Closing the window keeps Milkrice in the menu bar or tray so it can catch meetings.
            RunEvent::WindowEvent { label, event: WindowEvent::CloseRequested { api, .. }, .. } if label == "main" => {
                api.prevent_close();
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.hide();
                }
            }
            #[cfg(target_os = "macos")]
            RunEvent::Reopen { .. } => tray::show_main(app),
            RunEvent::ExitRequested { .. } => {
                recorder::stop_and_wait(app, Duration::from_secs(20));
            }
            _ => {}
        });
}

fn open_data(app: &tauri::AppHandle) -> anyhow::Result<()> {
    let store = milkrice_core::store::Store::open_default()
        .context("opening the database")
        .inspect_err(|e| log::error!("{e:#}"))?;
    // Notes opened from an upcoming event but never used don't pile up in the list.
    match store.purge_empty_drafts(None) {
        Ok(0) => {}
        Ok(n) => log::info!("removed {n} empty draft notes"),
        Err(e) => log::warn!("couldn't remove empty draft notes: {e}"),
    }
    app.manage(AppState::new(Arc::new(store)));
    Ok(())
}

/// Kept recordings that a crash or power cut left open. Their meetings are made as long as the
/// recording first, or resuming one could record into the same file.
fn unfinished_recordings(app: &tauri::AppHandle) -> Vec<milkrice_core::audio_rec::Unfinished> {
    let mut found = milkrice_core::audio_rec::unfinished();
    found.retain(|u| {
        app.state::<AppState>()
            .store
            .extend_duration(&u.meeting_id, u.end_ms)
            .inspect_err(|e| log::error!("couldn't update the length of meeting {}: {e}", u.meeting_id))
            .is_ok()
    });
    found
}

/// The page runs in a process of its own. If that dies (out of memory, a graphics driver fault) the
/// window would stay a frozen picture while recording goes on behind it, so it is loaded again,
/// unless that is what crashed it.
fn page_can_reload() -> bool {
    static LAST_CRASH: parking_lot::Mutex<Option<Instant>> = parking_lot::Mutex::new(None);
    let again = LAST_CRASH.lock().replace(Instant::now()).is_some_and(|t| t.elapsed() < Duration::from_secs(10));
    log::error!("the window's page crashed{}", if again { " again; leaving it" } else { "; loading it again" });
    !again
}

#[cfg(target_os = "linux")]
fn reload_crashed_page(app: &tauri::AppHandle) -> tauri::Result<()> {
    use webkit2gtk::WebViewExt;
    let Some(window) = app.get_webview_window("main") else { return Ok(()) };
    window.with_webview(|page| {
        page.inner().connect_web_process_terminated(|page, _| {
            if page_can_reload() {
                page.reload();
            }
        });
    })
}

/// Logging out, shutting down and `kill` end the app with a signal: quit properly, so that a
/// recording in progress is saved.
fn quit_when_asked(app: tauri::AppHandle) {
    use tokio::signal::unix::{signal, SignalKind};
    for kind in [SignalKind::terminate(), SignalKind::interrupt(), SignalKind::hangup()] {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            match signal(kind) {
                Ok(mut asked) => {
                    asked.recv().await;
                    log::info!("asked to quit (signal {})", kind.as_raw_value());
                    app.exit(0);
                }
                Err(e) => log::warn!("can't listen for signal {}: {e}", kind.as_raw_value()),
            }
        });
    }
}

fn transcribe_rs_accel() {
    // Plain CPU int8 is the fast path on Apple Silicon; ONNX engines don't benefit from CoreML
    // (and some, like Canary, fail on it). Whisper still uses Metal via whisper.cpp.
    milkrice_core::transcribe_rs::set_ort_accelerator(milkrice_core::transcribe_rs::OrtAccelerator::CpuOnly);
}

/// Before the rename, "Open at login" wrote ~/Library/LaunchAgents/Margin.plist pointing at
/// Margin.app. If that is present, drop it and register the Milkrice login item instead.
fn migrate_login_item(app: &tauri::AppHandle) {
    use tauri_plugin_autostart::ManagerExt;
    let Some(dir) = dirs::home_dir().map(|h| h.join("Library/LaunchAgents")) else { return };
    let old = dir.join("Margin.plist");
    let Ok(text) = std::fs::read_to_string(&old) else { return };
    if !text.contains("Margin.app") {
        return; // not ours; leave it alone
    }
    match std::fs::remove_file(&old) {
        Ok(()) => {
            if let Err(e) = app.autolaunch().enable() {
                log::warn!("could not enable Milkrice login item after migration: {e}");
            } else {
                log::info!("migrated login item from Margin to Milkrice");
            }
        }
        Err(e) => log::warn!("could not remove old Margin login item: {e}"),
    }
}

/// Log to milkrice.log in the data folder (rotated at 5 MB) and stderr.
fn init_logging() {
    use std::io::Write;
    let path = milkrice_core::paths::data_dir().join("milkrice.log");
    if std::fs::metadata(&path).map(|m| m.len() > 5 << 20).unwrap_or(false) {
        let _ = std::fs::rename(&path, path.with_extension("log.1"));
    }
    let file = std::fs::OpenOptions::new().create(true).append(true).open(&path).ok();
    let file = std::sync::Mutex::new(file);
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info,ort=warn,whisper_rs=warn"))
        .format(move |buf, rec| {
            let line = format!("{} {:<5} {}: {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), rec.level(), rec.target(), rec.args());
            if let Ok(mut f) = file.lock() {
                if let Some(f) = f.as_mut() {
                    let _ = writeln!(f, "{line}");
                }
            }
            writeln!(buf, "{line}")
        })
        .init();
}
