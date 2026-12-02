//! The Obsidian plugin as the app runs it: the real `milkrice-cli plugin run obsidian`, behind
//! the plugin host, reading meetings from a store. It must write the golden notes byte for byte.
mod obsidian_cases;

use milkrice_core::plugin::builtin::{self, obsidian};
use milkrice_core::plugin::{Host, HostConfig, Limits, Outcome, PluginId};
use milkrice_core::store::{Change, Meeting, Store};
use milkrice_core::Segment;
use obsidian_cases::*;
use parking_lot::Mutex;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

struct App {
    root: PathBuf,
    store: Arc<Store>,
    host: Host,
    id: PluginId,
    changes: Arc<Mutex<Vec<Change>>>,
}

impl App {
    fn new(what: &str) -> Self {
        let root = temp(what);
        let store = Arc::new(Store::open(&root.join("milkrice.sqlite")).unwrap());
        let changes = Arc::new(Mutex::new(Vec::new()));
        let seen = changes.clone();
        store.set_change_hook(move |c| seen.lock().push(c)).unwrap();
        let s = store.clone();
        let serve = Box::new(move |_: &PluginId, req| builtin::serve(&s, req));
        let host = Host::new(HostConfig { root: root.clone(), limits: Limits::DEFAULT, serve, nudge: Box::new(|_, _| {}) });
        let spec = builtin::spec(&obsidian::MANIFEST, Path::new(env!("CARGO_BIN_EXE_milkrice-cli"))).unwrap();
        let id = spec.id.clone();
        host.enable(spec, serde_json::Value::Null).unwrap();
        Self { root, store, host, id, changes }
    }

    fn insert(&self, m: &Meeting, segs: &[Segment]) {
        self.store.create_meeting(m).unwrap();
        for (field, v) in [("enhanced_by", &m.enhanced_by), ("stt_model", &m.stt_model)] {
            if !v.is_empty() {
                self.store.set_field(&m.id, field, v).unwrap();
            }
        }
        if m.enhanced_edited {
            self.store.set_field(&m.id, "enhanced_edited", "1").unwrap();
        }
        for s in segs {
            self.store.add_segment(&m.id, s).unwrap();
        }
    }

    /// Runs the meetings through the plugin; raises no change of its own.
    fn run(&self, meetings: &[String]) -> Vec<(String, Outcome)> {
        let before = self.changes.lock().len();
        let rx = self.host.run_now(&self.id, meetings).unwrap();
        let mut got: Vec<_> = meetings.iter().map(|_| rx.recv_timeout(Duration::from_secs(20)).expect("an outcome")).collect();
        assert_eq!(self.changes.lock().len(), before, "recording the written path raised a change");
        got.sort_by(|a, b| a.0.cmp(&b.0));
        got
    }

    fn run_one(&self, meeting: &str) -> Outcome {
        self.run(&[meeting.to_string()]).remove(0).1
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.host.shutdown(std::time::Instant::now() + Duration::from_secs(2));
        let _ = std::fs::remove_dir_all(&self.root); // best effort: a temp folder
    }
}

#[test]
fn the_plugin_writes_the_golden_notes() {
    auckland();
    let app = App::new("plugin");
    for case in cases() {
        let vault = app.root.join("vaults").join(case.name);
        std::fs::create_dir_all(&vault).unwrap();
        case.seed(&vault);
        app.host.set_settings(&app.id, serde_json::to_value(case.opts(&vault)).unwrap()).unwrap();
        let m = &case.meeting;
        if let Some(old) = case.renamed_from {
            app.insert(&Meeting { title: old.into(), ..m.clone() }, &case.segments);
            let Outcome::Written(first) = app.run_one(&m.id) else { panic!("{}: the first export wrote nothing", case.name) };
            add_before_rename(&first);
            app.store.set_field(&m.id, "title", &m.title).unwrap();
        } else {
            app.insert(m, &case.segments);
        }
        match app.run_one(&m.id) {
            Outcome::Written(path) => assert_eq!(app.store.get_meeting(&m.id).unwrap().unwrap().export_path, path.to_string_lossy()),
            Outcome::NotWritten => assert_eq!(case.name, "empty"),
            Outcome::Failed(e) => panic!("{}: {e}", case.name),
        }
        check(case.name, &snapshot(&vault));
    }
}

#[test]
fn export_all_writes_every_meeting() {
    auckland();
    let app = App::new("all");
    let vault = app.root.join("vault");
    std::fs::create_dir_all(&vault).unwrap();
    app.host.set_settings(&app.id, serde_json::json!({ "root": vault })).unwrap();
    let ids: Vec<String> = (0..500).map(|n| format!("m-{n:03}")).collect();
    for (n, id) in ids.iter().enumerate() {
        let m = Meeting { id: id.clone(), title: format!("Made-up meeting {n}"), notes: format!("note {n}"), status: "done".into(), ..Default::default() };
        app.insert(&Meeting { created_at: chrono::Utc::now(), ..m }, &[]);
    }
    let written = app.run(&ids).iter().filter(|(_, o)| matches!(o, Outcome::Written(_))).count();
    assert_eq!(written, 500);
    assert_eq!(std::fs::read_dir(vault.join("Meetings")).unwrap().count(), 500);
}

#[test]
fn with_export_off_nothing_is_written() {
    let app = App::new("off");
    app.insert(&Meeting { id: "m-off".into(), title: "Off".into(), notes: "n".into(), created_at: chrono::Utc::now(), ..Default::default() }, &[]);
    assert_eq!(app.run_one("m-off"), Outcome::NotWritten);
    assert!(app.store.get_meeting("m-off").unwrap().unwrap().export_path.is_empty());
}

#[test]
fn an_unreadable_note_is_a_failure_with_the_reason() {
    let app = App::new("unreadable");
    let vault = app.root.join("vault");
    std::fs::create_dir_all(&vault).unwrap();
    app.host.set_settings(&app.id, serde_json::json!({ "root": vault })).unwrap();
    let m = Meeting { id: "m-bad".into(), title: "Bad".into(), notes: "n".into(), created_at: chrono::Utc::now(), ..Default::default() };
    app.insert(&m, &[]);
    let Outcome::Written(path) = app.run_one("m-bad") else { panic!("not written") };
    std::fs::write(&path, b"Z\xf6e\n").unwrap();
    app.store.set_field("m-bad", "notes", "changed").unwrap();
    match app.run_one("m-bad") {
        Outcome::Failed(e) => assert!(e.contains("reading"), "{e}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(std::fs::read(&path).unwrap(), b"Z\xf6e\n");
}

/// The plugin limits itself, since the host can't without forking through `pre_exec`.
#[cfg(target_os = "linux")]
#[test]
fn the_plugin_runs_with_its_resource_limits() {
    let app = App::new("limits");
    app.insert(&Meeting { id: "m-1".into(), created_at: chrono::Utc::now(), ..Default::default() }, &[]);
    assert_eq!(app.run_one("m-1"), Outcome::NotWritten);
    let run: serde_json::Value = serde_json::from_slice(&std::fs::read(app.root.join("plugin-data/obsidian/run.pid")).unwrap()).unwrap();
    let limits = std::fs::read_to_string(format!("/proc/{}/limits", run["pgid"])).unwrap();
    let row = |name: &str| limits.lines().find(|l| l.starts_with(name)).unwrap().split_whitespace().rev().skip(1).take(2).collect::<Vec<_>>();
    assert_eq!(row("Max core file size"), ["0", "0"], "{limits}");
    assert_eq!(row("Max file size"), ["1073741824", "1073741824"], "{limits}");
    assert_eq!(row("Max open files"), ["256", "256"], "{limits}");
}
