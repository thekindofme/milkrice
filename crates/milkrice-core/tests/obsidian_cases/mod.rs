//! The Obsidian golden corpus, shared by the test that calls the exporter directly and the one
//! that runs it as a plugin through the real `milkrice-cli`. Both must produce these bytes.
//! `MILKRICE_WRITE_GOLDEN=1` rewrites the golden files from the exporter as it is.
#![allow(dead_code, reason = "each test binary uses a different part")]
use chrono::{Offset, TimeZone, Utc};
use milkrice_core::obsidian::ExportOptions;
use milkrice_core::store::Meeting;
use milkrice_core::{AudioSource, Attendee, Segment};
use std::path::{Path, PathBuf};

pub struct Case {
    pub name: &'static str,
    pub meeting: Meeting,
    pub segments: Vec<Segment>,
    /// Every option but the root.
    pub opts: ExportOptions,
    /// A note already in the vault, as the user left it: its path under the root, and its text.
    pub existing: Option<(&'static str, &'static str)>,
    /// The title the meeting had when it was last exported; the case renames it.
    pub renamed_from: Option<&'static str>,
}

/// What the user adds to the note exported under the old title, before the rename.
pub const ADDED_BEFORE_RENAME: &str = "\n## Mine\n- kept across the rename\n";

pub fn add_before_rename(note: &Path) {
    let mut text = std::fs::read(note).unwrap();
    text.extend_from_slice(ADDED_BEFORE_RENAME.as_bytes());
    std::fs::write(note, text).unwrap();
}

impl Case {
    pub fn opts(&self, root: &Path) -> ExportOptions {
        ExportOptions { root: root.to_string_lossy().into(), ..self.opts.clone() }
    }

    /// The vault as it is before the export runs.
    pub fn seed(&self, root: &Path) {
        if let Some((rel, text)) = self.existing {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
    }
}

/// File names and dates come from the local time zone. Auckland is far from UTC and has
/// daylight saving, so a meeting late in the UTC day lands on the next local date.
pub fn auckland() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    // Edition 2021: setting the environment is safe, and this runs before any test reads it.
    ONCE.call_once(|| std::env::set_var("TZ", "Pacific/Auckland"));
    let at = Utc.with_ymd_and_hms(2026, 3, 4, 21, 30, 0).unwrap();
    let offset = at.with_timezone(&chrono::Local).offset().fix().local_minus_utc();
    assert_eq!(offset, 13 * 3600, "TZ=Pacific/Auckland didn't take effect: is tzdata installed?");
}

pub fn temp(what: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("milkrice-golden-{what}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Every file under `root`, sorted, each as a `=== <path>` line followed by its exact bytes.
pub fn snapshot(root: &Path) -> Vec<u8> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(&p, out);
            } else {
                out.push(p);
            }
        }
    }
    let mut files = Vec::new();
    walk(root, &mut files);
    files.sort();
    let mut out = Vec::new();
    for f in files {
        out.extend_from_slice(format!("=== {}\n", f.strip_prefix(root).unwrap().display()).as_bytes());
        out.extend(std::fs::read(&f).unwrap());
    }
    out
}

pub fn check(case: &str, got: &[u8]) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/obsidian").join(format!("{case}.golden"));
    if std::env::var("MILKRICE_WRITE_GOLDEN").as_deref() == Ok("1") {
        std::fs::write(&path, got).unwrap();
        return;
    }
    let want = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e} (MILKRICE_WRITE_GOLDEN=1 writes it)", path.display()));
    assert!(
        got == want.as_slice(),
        "{case} differs from {}\n--- want\n{}\n--- got\n{}",
        path.display(),
        String::from_utf8_lossy(&want).escape_debug(),
        String::from_utf8_lossy(got).escape_debug()
    );
}

fn seg(speaker: &str, start_ms: u64, text: &str) -> Segment {
    let source = if speaker == "me" { AudioSource::Mic } else { AudioSource::System };
    Segment { id: 0, start_ms, end_ms: start_ms + 2_000, source, speaker: speaker.into(), text: text.into() }
}

fn person(name: &str, is_self: bool) -> Attendee {
    Attendee { name: name.into(), email: Some(format!("{}@example.com", name.to_lowercase().replace(' ', "."))), is_self }
}

/// 21:30 UTC on 4 March 2026 is 10:30 on 5 March in Auckland.
fn base(id: &str, title: &str) -> Meeting {
    Meeting {
        id: id.into(),
        title: title.into(),
        created_at: Utc.with_ymd_and_hms(2026, 3, 4, 21, 30, 0).unwrap(),
        duration_ms: 31 * 60_000 + 20_000,
        status: "done".into(),
        template: "team".into(),
        ..Default::default()
    }
}

fn talk() -> Vec<Segment> {
    vec![seg("me", 0, "Morning, shall we start?"), seg("s1", 4_000, "Yes, the beta date first."), seg("s1", 7_000, "Friday works."), seg("s2", 12_500, "I'll draft the release notes.")]
}

fn speakers() -> std::collections::BTreeMap<String, String> {
    [("s1".to_string(), "Priya Shah".to_string())].into_iter().collect()
}

pub fn cases() -> Vec<Case> {
    let plain = |name, meeting, segments| Case { name, meeting, segments, opts: ExportOptions::default(), existing: None, renamed_from: None };
    let mut out = Vec::new();

    out.push(plain("empty", base("m-empty", "Nothing said"), vec![]));

    let mut m = base("m-unicode", "週次定例 🚀: plan/budget [draft] #2?");
    m.notes = "Zoë's notes\n- ship it".into();
    m.speakers = speakers();
    out.push(plain("unicode-unsafe-title", m, talk()));

    let mut m = base("m-crlf", "Notes from Windows");
    m.notes = "first line\r\nsecond line\r\n\r\n- a point\r\n".into();
    out.push(plain("crlf-notes", m, vec![]));

    let mut m = base("m-long", "Quarterly planning");
    m.duration_ms = 2 * 3_600_000 + 5 * 60_000;
    m.notes = "long one".into();
    out.push(plain("two-hour", m, vec![seg("s1", 5_000, "Let's begin."), seg("me", 3_599_000, "Halfway."), seg("s1", 2 * 3_600_000 + 4_000, "That's time.")]));

    let mut m = base("m-multi", "Retro");
    m.speakers = speakers();
    out.push(plain(
        "multiline-segments",
        m,
        vec![seg("s1", 1_000, "first line\nsecond line"), seg("s1", 3_000, "  "), seg("s1", 5_000, "windows\r\nline"), seg("me", 9_000, "ok")],
    ));

    let mut m = base("m-present", "Beta launch sync");
    m.attendees = vec![person("Priya Shah", false), person("Alex Doe", true), person("Daniel Brooks", false)];
    m.speakers = speakers();
    m.notes = "beta date?".into();
    m.enhanced = "### Decisions\n- Ship Friday".into();
    m.enhanced_by = "claude:haiku".into();
    m.enhanced_edited = true;
    m.stt_model = "parakeet-v2".into();
    m.meeting_url = Some("https://meet.example.com/abc-defg-hij?pwd=\"x\"".into());
    out.push(plain("optional-present", m, talk()));

    let mut m = base("m-absent", "Beta launch sync");
    m.duration_ms = 0;
    m.attendees = vec![person("Alex Doe", true)];
    m.enhanced = "### Decisions\n- Ship Monday".into();
    out.push(plain("optional-absent", m, talk()));

    let mut m = base("m-off", "Options off");
    m.attendees = vec![person("Priya Shah", false)];
    m.speakers = speakers();
    m.notes = "short".into();
    let opts = ExportOptions { folder: "Work/Calls".into(), link_people: false, link_daily_note: false, include_transcript: false, ..Default::default() };
    out.push(Case { opts, ..plain("options-off", m, talk()) });

    let mut m = base("m-around", "Design review");
    m.notes = "new notes".into();
    m.speakers = speakers();
    out.push(Case {
        existing: Some((
            "Meetings/2026-03-05 Design review.md",
            "---\ntitle: \"Design review\"\nmy_key: kept?\nmilkrice_id: m-around\n---\n# Before\nmy text above\n\n<!-- milkrice:start — Milkrice updates this block; write your own notes outside it -->\nold block\n<!-- milkrice:end -->\n\n## Follow-ups\n- call Priya\n",
        )),
        ..plain("user-text-around", m, talk())
    });

    let mut m = base("m-crlf-note", "Synced note");
    m.notes = "from the Mac".into();
    out.push(Case {
        existing: Some((
            "Meetings/2026-03-05 Synced note.md",
            "---\r\nmilkrice_id: m-crlf-note\r\n---\r\n<!-- milkrice:start — Milkrice updates this block; write your own notes outside it -->\r\nold\r\n<!-- milkrice:end -->\r\nmine\r\n",
        )),
        ..plain("crlf-existing-note", m, vec![])
    });

    let mut m = base("m-legacy", "Old Margin note");
    m.notes = "carried over".into();
    out.push(Case {
        existing: Some(("Meetings/2026-03-05 Old Margin note.md", "mine above\n<!-- margin:start — Margin updates this block; write your own notes outside it -->\nold\n<!-- margin:end -->\nmine below\n")),
        ..plain("legacy-block", m, vec![])
    });

    let mut m = base("m-rename", "Beta launch retro");
    m.notes = "renamed".into();
    m.speakers = speakers();
    out.push(Case { renamed_from: Some("Beta launch: sync"), ..plain("rename", m, talk()) });

    out
}
