//! Plugins that ship with Milkrice. Each runs as `milkrice-cli plugin run <id>`, a process of its
//! own like any other plugin, so a write that hangs on a slow vault can be killed.
pub mod obsidian;

use super::protocol::With;
use super::{PluginId, PluginSpec, Request};
use crate::store::Store;
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::path::Path;

/// A built-in plugin's fixed description.
pub struct Manifest {
    pub id: &'static str,
    /// The plugin's main loop: the host on stdin, replies on stdout, log lines on stderr.
    pub run: fn() -> Result<()>,
}

pub const BUILTINS: &[Manifest] = &[obsidian::MANIFEST];

/// How the app starts a built-in, from the `milkrice-cli` it ships with.
pub fn spec(m: &Manifest, cli: &Path) -> Result<PluginSpec> {
    Ok(PluginSpec { id: PluginId::new(m.id)?, program: cli.to_path_buf(), args: vec!["plugin".into(), "run".into(), m.id.into()], builtin: true })
}

/// `milkrice-cli plugin run <id>`.
pub fn run(id: &str) -> Result<()> {
    let m = BUILTINS.iter().find(|m| m.id == id).ok_or_else(|| anyhow!("no built-in plugin {id:?}"))?;
    limit_self();
    (m.run)()
}

/// Answers a built-in's requests from the app's store. A built-in sees the whole meeting,
/// including the path it last wrote.
pub fn serve(store: &Store, req: Request) -> Result<Value> {
    match req {
        Request::MeetingGet { meeting_id, with } => {
            let Some(m) = store.get_meeting(&meeting_id)? else { return Ok(json!({ "meeting": null })) };
            let segments = if with.contains(&With::Transcript) { store.segments(&meeting_id)? } else { Vec::new() };
            Ok(json!({ "meeting": m, "segments": segments }))
        }
        Request::FileWritten { meeting_id, path } => {
            let path = path.to_string_lossy();
            let known = store.get_meeting(&meeting_id)?.map(|m| m.export_path);
            // Recording the path raises no change, so the plugin isn't asked to export again.
            if known.is_some_and(|k| k != path) {
                store.set_field(&meeting_id, "export_path", &path)?;
            }
            Ok(Value::Null)
        }
    }
}

/// Limits the plugin sets on itself, since the host spawns without `pre_exec`. A failure only
/// costs the limit, so it is logged and the plugin runs.
fn limit_self() {
    let limits = [(libc::RLIMIT_CORE, 0), (libc::RLIMIT_FSIZE, 1 << 30), (libc::RLIMIT_NOFILE, 256)];
    for (resource, want) in limits {
        let mut l = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        // SAFETY: `l` is a valid, writable rlimit.
        let mut r = unsafe { libc::getrlimit(resource, &mut l) };
        if r == 0 {
            let v = want.min(l.rlim_max);
            l = libc::rlimit { rlim_cur: v, rlim_max: v };
            // SAFETY: `l` is a valid rlimit.
            r = unsafe { libc::setrlimit(resource, &l) };
        }
        if r != 0 {
            eprintln!("could not set resource limit {resource}: {}", std::io::Error::last_os_error());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Change, Meeting};
    use std::sync::{Arc, Mutex};

    #[test]
    fn serve_hands_over_the_meeting_and_records_the_path_without_a_change() {
        let dir = std::env::temp_dir().join(format!("milkrice-builtin-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("m.sqlite")).unwrap();
        let m = Meeting { id: "m-1".into(), title: "Made-up sync".into(), created_at: chrono::Utc::now(), ..Default::default() };
        store.create_meeting(&m).unwrap();
        let seg = crate::Segment { id: 0, start_ms: 0, end_ms: 1, source: crate::AudioSource::Mic, speaker: "me".into(), text: "hi".into() };
        store.add_segment("m-1", &seg).unwrap();
        let changes = Arc::new(Mutex::new(Vec::new()));
        let seen = changes.clone();
        store.set_change_hook(move |c: Change| seen.lock().unwrap().push(c)).unwrap();

        let get = |with| serve(&store, Request::MeetingGet { meeting_id: "m-1".into(), with }).unwrap();
        let all = get(vec![With::Transcript, With::Notes]);
        assert_eq!(all["meeting"]["title"], "Made-up sync");
        assert_eq!(all["segments"][0]["text"], "hi");
        assert_eq!(get(vec![With::Notes])["segments"], json!([]));
        let gone = serve(&store, Request::MeetingGet { meeting_id: "m-gone".into(), with: vec![] }).unwrap();
        assert_eq!(gone, json!({ "meeting": null }));

        let written = |p: &str| serve(&store, Request::FileWritten { meeting_id: "m-1".into(), path: p.into() }).unwrap();
        written("/vault/Meetings/a.md");
        assert_eq!(store.get_meeting("m-1").unwrap().unwrap().export_path, "/vault/Meetings/a.md");
        written("/vault/Meetings/a.md");
        serve(&store, Request::FileWritten { meeting_id: "m-gone".into(), path: "/x.md".into() }).unwrap();
        assert!(changes.lock().unwrap().is_empty(), "recording the path raises no change");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
