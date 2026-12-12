//! Export meetings into an Obsidian vault (or any folder) as plain Markdown + YAML front matter.
//!
//! One file per meeting. Milkrice only rewrites the block between its markers, so anything the
//! user adds above or below in Obsidian survives every re-export.
use crate::llm::speaker_name;
use crate::store::Meeting;
use crate::paths::{read_optional, write_atomic};
use crate::types::Segment;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fmt::Write;
use std::path::{Path, PathBuf};

const START: &str = "<!-- milkrice:start — Milkrice updates this block; write your own notes outside it -->";
const END: &str = "<!-- milkrice:end -->";
// Markers written by notes exported before the rename from Margin; still recognised so
// existing notes are updated in place instead of getting a second block.
const LEGACY_START: &str = "<!-- margin:start — Margin updates this block; write your own notes outside it -->";
const LEGACY_END: &str = "<!-- margin:end -->";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ExportOptions {
    /// Vault (or any) root folder.
    pub root: String,
    /// Subfolder inside the root for meeting notes.
    pub folder: String,
    /// Attendees and named speakers as [[wikilinks]].
    pub link_people: bool,
    /// Link the meeting date to a daily note: [[2026-11-16]].
    pub link_daily_note: bool,
    pub include_transcript: bool,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self { root: String::new(), folder: "Meetings".into(), link_people: true, link_daily_note: true, include_transcript: true }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Vault {
    pub name: String,
    pub path: String,
}

/// Vaults Obsidian knows about (from its own config), most recently used first.
pub fn detect_vaults() -> Vec<Vault> {
    let cfg = dirs::home_dir().unwrap_or_default().join("Library/Application Support/obsidian/obsidian.json");
    let Ok(text) = std::fs::read_to_string(cfg) else { return vec![] };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { return vec![] };
    let mut out: Vec<(i64, Vault)> = v["vaults"]
        .as_object()
        .map(|m| {
            m.values()
                .filter_map(|x| {
                    let path = x["path"].as_str()?.to_string();
                    if !Path::new(&path).is_dir() {
                        return None;
                    }
                    let name = Path::new(&path).file_name()?.to_string_lossy().to_string();
                    Some((x["ts"].as_i64().unwrap_or(0), Vault { name, path }))
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort_by_key(|x| std::cmp::Reverse(x.0));
    out.into_iter().map(|x| x.1).collect()
}

fn sanitize(s: &str) -> String {
    let t: String = s
        .chars()
        .map(|c| if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '#' | '^' | '[' | ']') { ' ' } else { c })
        .collect();
    let t = t.split_whitespace().collect::<Vec<_>>().join(" ");
    let t: String = t.chars().take(90).collect();
    if t.is_empty() { "Untitled meeting".into() } else { t }
}

fn yaml_str(s: &str) -> String {
    // JSON strings are valid YAML scalars, including escaped line breaks and controls.
    serde_json::Value::String(s.to_owned()).to_string()
}

/// Where a meeting's note lives: <root>/<folder>/<YYYY-MM-DD> <title>.md
fn note_path(opts: &ExportOptions, m: &Meeting) -> PathBuf {
    let local = m.created_at.with_timezone(&chrono::Local);
    Path::new(&opts.root).join(&opts.folder).join(format!("{} {}.md", local.format("%Y-%m-%d"), sanitize(&m.title)))
}

fn link(name: &str, on: bool) -> String {
    if on { format!("[[{}]]", sanitize(name)) } else { name.to_string() }
}

/// The Milkrice-owned block (front matter is handled separately).
fn render_block(m: &Meeting, segs: &[Segment], opts: &ExportOptions) -> String {
    let mut o = format!("{START}\n");
    let local = m.created_at.with_timezone(&chrono::Local);
    let people: Vec<String> = m.attendees.iter().filter(|a| !a.is_self).map(|a| link(&a.name, opts.link_people)).collect();

    let _ = writeln!(o, "# {}\n", if m.title.trim().is_empty() { "Untitled meeting" } else { m.title.trim() });
    let date = if opts.link_daily_note { format!("[[{}]]", local.format("%Y-%m-%d")) } else { local.format("%Y-%m-%d").to_string() };
    let mut meta = format!("{date} · {}", local.format("%H:%M"));
    if m.duration_ms > 0 {
        let _ = write!(meta, " · {} min", crate::rounded_minutes(m.duration_ms));
    }
    if !people.is_empty() {
        let _ = write!(meta, " · with {}", people.join(", "));
    }
    let _ = writeln!(o, "{meta}\n");
    if !m.enhanced.trim().is_empty() {
        let by = if m.enhanced_by.is_empty() { "an AI model".to_string() } else { m.enhanced_by.clone() };
        let label = if m.enhanced_edited { "AI summary (edited by you)" } else { "AI summary" };
        let _ = writeln!(o, "## Summary\n> [!info] {label}\n> Written by {by} from the transcript and your notes. It may contain mistakes.\n");
        let _ = writeln!(o, "{}\n", m.enhanced.trim());
    }
    let _ = writeln!(o, "## My notes\n");
    let _ = writeln!(o, "{}\n", if m.notes.trim().is_empty() { "_No notes taken._" } else { m.notes.trim() });
    if opts.include_transcript && !segs.is_empty() {
        let model = if m.stt_model.is_empty() { "a local speech model".to_string() } else { m.stt_model.clone() };
        let _ = writeln!(o, "## Transcript\n> [!quote]- Transcript ({} lines · speech-to-text by {model} on this Mac)", segs.len());
        let mut last: Option<&str> = None;
        for s in segs.iter().filter(|s| !s.text.trim().is_empty()) {
            let name = speaker_name(&s.speaker, &m.speakers);
            let sec = s.start_ms / 1000;
            // An edited line can hold line breaks: keep every line inside the callout.
            let text = s.text.trim().replace("\r\n", "\n").replace('\n', "\n> ");
            if last == Some(s.speaker.as_str()) {
                let _ = writeln!(o, "> {text}");
            } else {
                let who = if s.speaker == "me" || name.starts_with("Speaker ") { name.clone() } else { link(&name, opts.link_people) };
                let _ = writeln!(o, ">\n> **{:02}:{:02} {who}:** {text}", sec / 60, sec % 60);
                last = Some(&s.speaker);
            }
        }
        o.push('\n');
    }
    // A pasted note or transcript must not terminate the managed block.
    if o.contains(END) {
        o = o.replace(END, "&lt;!-- milkrice:end -->");
    }
    let _ = writeln!(o, "{END}");
    o
}

fn render_front_matter(m: &Meeting, opts: &ExportOptions) -> String {
    let local = m.created_at.with_timezone(&chrono::Local);
    let mut f = String::from("---\n");
    let _ = writeln!(f, "title: {}", yaml_str(if m.title.trim().is_empty() { "Untitled meeting" } else { m.title.trim() }));
    let _ = writeln!(f, "date: {}", local.format("%Y-%m-%d"));
    let _ = writeln!(f, "time: \"{}\"", local.format("%H:%M"));
    if m.duration_ms > 0 {
        let _ = writeln!(f, "duration_min: {}", crate::rounded_minutes(m.duration_ms));
    }
    let people: Vec<String> = m.attendees.iter().filter(|a| !a.is_self).map(|a| yaml_str(&link(&a.name, opts.link_people))).collect();
    if !people.is_empty() {
        let _ = writeln!(f, "attendees: [{}]", people.join(", "));
    }
    let _ = writeln!(f, "tags: [meeting, milkrice]");
    if !m.enhanced_by.is_empty() {
        let _ = writeln!(f, "summary_by: {}", yaml_str(&m.enhanced_by));
    }
    if !m.stt_model.is_empty() {
        let _ = writeln!(f, "transcript_model: {}", yaml_str(&m.stt_model));
    }
    if let Some(u) = &m.meeting_url {
        let _ = writeln!(f, "call_link: {}", yaml_str(u));
    }
    let _ = writeln!(f, "milkrice_id: {}", yaml_str(&m.id));
    f.push_str("---\n");
    f
}

/// Replace Milkrice's block (and front matter) in an existing note, keeping the user's additions.
fn merge(existing: &str, front: &str, block: &str) -> String {
    // Milkrice owns the whole front matter (keys the user added there are not kept); the user's
    // own text lives outside the block and is kept byte for byte. A note that came back from
    // another device or tool with CRLF endings gets Milkrice's parts in CRLF too.
    let crlf = existing.contains("\r\n");
    let (front, block, nl) = if crlf {
        (front.replace('\n', "\r\n"), block.replace('\n', "\r\n"), "\r\n")
    } else {
        (front.to_string(), block.to_string(), "\n")
    };
    let body = after_front_matter(existing).unwrap_or(existing);
    let found = [(START, END), (LEGACY_START, LEGACY_END)]
        .into_iter()
        .find_map(|(s, e)| match (body.find(s), body.find(e)) {
            (Some(a), Some(b)) if b > a => Some((a, b + e.len())),
            _ => None,
        });
    match found {
        Some((a, end)) => {
            let after = &body[end..];
            format!("{front}{}{}{}", &body[..a], block.trim_end(), after)
        }
        None => {
            let extra = body.trim();
            if extra.is_empty() { format!("{front}{block}") } else { format!("{front}{block}{nl}{extra}{nl}") }
        }
    }
}

/// The note after its `---` front matter, with LF or CRLF line endings.
fn after_front_matter(note: &str) -> Option<&str> {
    let rest = note.strip_prefix("---\n").or_else(|| note.strip_prefix("---\r\n"))?;
    rest.match_indices("\n---").find_map(|(i, m)| {
        let tail = &rest[i + m.len()..];
        tail.strip_prefix('\n').or_else(|| tail.strip_prefix("\r\n"))
    })
}

fn previous_note(root: &Path, path: &Path, id: &str) -> Result<Option<String>> {
    if !path.starts_with(root) || path.extension().is_none_or(|ext| ext != "md") || !path.try_exists()? {
        return Ok(None);
    }
    if !path.canonicalize()?.starts_with(root.canonicalize()?) {
        return Ok(None);
    }
    let Some(note) = read_optional(path)? else { return Ok(None) };
    let Some(body) = after_front_matter(&note) else { return Ok(None) };
    let front = &note[..note.len() - body.len()];
    let owned = front.lines().any(|line| {
        let value = line.strip_prefix("milkrice_id: ").or_else(|| line.strip_prefix("margin_id: "));
        value.is_some_and(|v| v == id || v == yaml_str(id))
    });
    Ok(owned.then_some(note))
}

/// Write (or update) a meeting's note. `previous` is the path written last time, so a renamed
/// meeting moves its file instead of leaving a duplicate. Returns the path written.
pub fn export(m: &Meeting, segs: &[Segment], opts: &ExportOptions, previous: Option<&Path>) -> Result<PathBuf> {
    anyhow::ensure!(!opts.root.trim().is_empty(), "no Obsidian vault or folder chosen");
    let root = Path::new(&opts.root);
    anyhow::ensure!(root.is_dir(), "folder not found: {}", opts.root);
    let mut dir = root.to_path_buf();
    for part in Path::new(&opts.folder).components() {
        use std::path::Component;
        match part {
            Component::Normal(name) => dir.push(name),
            Component::CurDir => continue,
            _ => anyhow::bail!("meetings folder must be inside the vault"),
        }
        anyhow::ensure!(!dir.is_symlink(), "meetings folder cannot contain symbolic links");
    }

    let path = note_path(opts, m);
    let mut existing = read_optional(&path)?;
    // Changing vaults must never move or delete a note in the old vault.
    if let Some(prev) = previous.filter(|p| *p != path && existing.is_none()) {
        if let Some(note) = previous_note(root, prev, &m.id)? {
            std::fs::create_dir_all(&dir).context("creating meetings folder")?;
            std::fs::rename(prev, &path).context("moving previous note")?;
            existing = Some(note);
        }
    }
    let content = merge(existing.as_deref().unwrap_or(""), &render_front_matter(m, opts), &render_block(m, segs, opts));
    write_atomic(&path, &content)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AudioSource, Attendee};

    fn meeting() -> Meeting {
        Meeting {
            id: "abc".into(),
            title: "Beta launch: sync".into(),
            created_at: chrono::Utc::now(),
            duration_ms: 31 * 60_000,
            attendees: vec![Attendee { name: "Priya Shah".into(), email: None, is_self: false }],
            notes: "beta date?".into(),
            enhanced: "### Decisions\n- Ship Friday".into(),
            enhanced_by: "claude:haiku".into(),
            stt_model: "parakeet-v2".into(),
            ..Default::default()
        }
    }

    #[test]
    fn exports_stay_in_the_vault_and_preserve_unreadable_files() {
        let base = tempfile::tempdir().unwrap();
        let vault = base.path().join("vault");
        std::fs::create_dir(&vault).unwrap();
        std::os::unix::fs::symlink(base.path(), vault.join("link")).unwrap();
        let m = meeting();
        let mut opts = ExportOptions { root: vault.to_string_lossy().into(), ..Default::default() };
        for folder in ["../escape", "link/escape", base.path().to_str().unwrap()] {
            opts.folder = folder.into();
            assert!(export(&m, &[], &opts, None).is_err());
        }
        assert!(!base.path().join("escape").exists());
        opts.folder = "Notes/Meetings".into();
        let outside = base.path().join("private.md");
        std::fs::write(&outside, "private").unwrap();
        let path = export(&m, &[], &opts, Some(&outside)).unwrap();
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "private");
        assert!(!std::fs::read_to_string(&path).unwrap().contains("private"));
        let other = vault.join("unrelated.md");
        std::fs::write(&other, "private").unwrap();
        let renamed = Meeting { title: "Renamed".into(), ..meeting() };
        export(&renamed, &[], &opts, Some(&other)).unwrap();
        assert!(other.exists());
        std::fs::write(&path, [0xff]).unwrap();
        assert!(export(&m, &[], &opts, None).is_err());
        assert_eq!(std::fs::read(path).unwrap(), [0xff]);
    }

    #[test]
    fn embedded_delimiters_do_not_split_metadata_or_duplicate_notes() {
        let mut m = meeting();
        m.title = "Review\n---\nother: value".into();
        m.notes = format!("before {END} after");
        let opts = ExportOptions::default();
        let front = render_front_matter(&m, &opts);
        assert_eq!(front.lines().filter(|line| *line == "---").count(), 2);
        let block = render_block(&m, &[], &opts);
        let note = merge("", &front, &block);
        assert_eq!(merge(&note, &front, &block), note);
    }

    #[test]
    fn legacy_margin_block_is_replaced_in_place() {
        let old = format!("---\nmargin_id: abc\n---\nmine above\n{LEGACY_START}\nold stuff\n{LEGACY_END}\nmine below\n");
        let out = merge(&old, "---\nmilkrice_id: abc\n---\n", &format!("{START}\nnew\n{END}\n"));
        assert!(out.contains("mine above") && out.contains("mine below") && out.contains("new"));
        assert!(!out.contains("old stuff") && !out.contains("margin:"));
    }

    #[test]
    fn writes_and_preserves_user_text() {
        let dir = tempfile::tempdir().unwrap();
        let opts = ExportOptions { root: dir.path().to_string_lossy().into(), ..Default::default() };
        let mut m = meeting();
        let segs = vec![Segment { id: 1, start_ms: 0, end_ms: 1000, source: AudioSource::System, speaker: "s1".into(), text: "Hello".into() }];
        m.speakers.insert("s1".into(), "Priya Shah".into());
        let p = export(&m, &segs, &opts, None).unwrap();
        assert!(p.ends_with("Meetings/".to_string() + &format!("{} Beta launch sync.md", m.created_at.with_timezone(&chrono::Local).format("%Y-%m-%d"))));
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.starts_with("---\ntitle: \"Beta launch: sync\""));
        assert!(text.contains("[[Priya Shah]]"));
        assert!(text.contains("> [!quote]- Transcript"));
        // User adds their own notes outside the block; re-export keeps them.
        std::fs::write(&p, format!("{text}\n## Follow-ups\n- call Priya\n")).unwrap();
        m.enhanced = "### Decisions\n- Ship Monday".into();
        let p2 = export(&m, &segs, &opts, Some(&p)).unwrap();
        let t2 = std::fs::read_to_string(&p2).unwrap();
        assert!(t2.contains("Ship Monday") && !t2.contains("Ship Friday"));
        assert!(t2.contains("## Follow-ups\n- call Priya"));
        // Renaming the meeting moves the file and keeps the user's text.
        m.title = "Beta launch retro".into();
        let p3 = export(&m, &segs, &opts, Some(&p2)).unwrap();
        assert!(!p2.exists() && p3.exists());
        assert!(std::fs::read_to_string(&p3).unwrap().contains("call Priya"));
    }
}

#[cfg(test)]
mod edge_tests {
    use super::*;
    use crate::types::{AudioSource, Attendee};

    fn seg(speaker: &str, start_ms: u64, text: &str) -> Segment {
        Segment { id: 0, start_ms, end_ms: start_ms + 1000, source: AudioSource::System, speaker: speaker.into(), text: text.into() }
    }

    #[test]
    fn unicode_and_unsafe_titles_make_valid_file_names() {
        let opts = ExportOptions { root: "/vault".into(), ..Default::default() };
        let name = |title: &str| {
            let m = Meeting { title: title.into(), created_at: chrono::Utc::now(), ..Default::default() };
            note_path(&opts, &m).file_name().unwrap().to_string_lossy().split_once(' ').unwrap().1.to_string()
        };
        assert_eq!(name("週次定例 🚀"), "週次定例 🚀.md");
        assert_eq!(name("Q4: plan/budget [draft] #2?"), "Q4 plan budget draft 2.md");
        assert_eq!(name("   "), "Untitled meeting.md");
        assert_eq!(name("///"), "Untitled meeting.md");
        assert_eq!(name("../../etc/passwd"), ".. .. etc passwd.md", "no path traversal");
        // Long titles are cut by characters, never inside a multi-byte character.
        let long = name(&"会議".repeat(100));
        assert_eq!(long.trim_end_matches(".md").chars().count(), 90);
    }

    #[test]
    fn front_matter_escapes_quotes_and_backslashes() {
        let m = Meeting {
            id: "x".into(),
            title: "Say \"hi\" to C:\\Users".into(),
            created_at: chrono::Utc::now(),
            attendees: vec![Attendee { name: "Zoë \"Z\" O'Neil".into(), email: None, is_self: false }],
            ..Default::default()
        };
        let f = render_front_matter(&m, &ExportOptions::default());
        assert!(f.contains(r#"title: "Say \"hi\" to C:\\Users""#), "{f}");
        assert!(f.contains(r#"attendees: ["[[Zoë Z O'Neil]]"]"#), "{f}");
    }

    #[test]
    fn empty_meeting_renders_placeholders() {
        let m = Meeting { id: "e".into(), created_at: chrono::Utc::now(), ..Default::default() };
        let b = render_block(&m, &[], &ExportOptions::default());
        assert!(b.contains("# Untitled meeting"));
        assert!(b.contains("_No notes taken._"));
        assert!(!b.contains("## Transcript"), "no transcript section without segments");
        assert!(!b.contains("## Summary"));
        // Segments with only whitespace don't produce lines either.
        let b = render_block(&m, &[seg("s1", 0, "  ")], &ExportOptions::default());
        assert!(!b.contains("**00:00"));
    }

    #[test]
    fn long_meeting_timestamps_and_multiline_segments_stay_in_the_callout() {
        let m = Meeting { id: "l".into(), created_at: chrono::Utc::now(), ..Default::default() };
        let segs = vec![seg("s1", 2 * 3_600_000 + 5_000, "first line\nsecond line"), seg("me", 2 * 3_600_000 + 9_000, "ok")];
        let b = render_block(&m, &segs, &ExportOptions::default());
        assert!(b.contains("**120:05 Speaker 1:**"), "{b}");
        // Every transcript line must stay inside the collapsed "> " callout.
        let transcript: Vec<&str> = b.lines().skip_while(|l| !l.starts_with("## Transcript")).skip(1).take_while(|l| !l.is_empty()).collect();
        assert!(transcript.iter().all(|l| l.starts_with('>')), "{transcript:#?}");
        assert!(b.contains("second line"));
    }

    #[test]
    fn merge_handles_crlf_notes_without_duplicating_front_matter() {
        // A note edited on another device or by a sync tool may come back with CRLF endings.
        let existing = format!("---\r\nmilkrice_id: abc\r\ntitle: \"Old\"\r\n---\r\n{START}\r\nold\r\n{END}\r\nmine\r\n");
        let out = merge(&existing, "---\nmilkrice_id: abc\n---\n", &format!("{START}\nnew\n{END}\n"));
        assert_eq!(out.matches("milkrice_id").count(), 1, "{out}");
        assert!(out.contains("new") && !out.contains("\nold") && out.contains("mine"), "{out}");
        // The user's text keeps its CRLF endings, and Milkrice's parts match them.
        assert!(out.ends_with("\r\nmine\r\n"), "{out:?}");
        assert!(!out.replace("\r\n", "").contains('\n'), "bare LF in {out:?}");
        // Merging again is stable.
        assert_eq!(merge(&out, "---\nmilkrice_id: abc\n---\n", &format!("{START}\nnew\n{END}\n")), out);
    }

    #[test]
    fn merge_keeps_a_crlf_note_without_a_block_in_crlf() {
        let out = merge("my own text\r\nsecond line\r\n", "---\nmilkrice_id: a\n---\n", &format!("{START}\nB\n{END}\n"));
        assert!(out.contains("my own text\r\nsecond line\r\n"), "{out:?}");
        assert!(!out.replace("\r\n", "").contains('\n'), "bare LF in {out:?}");
    }

    #[test]
    fn merge_into_note_without_block_keeps_user_text_once() {
        let out = merge("my own text\n", "---\nmilkrice_id: a\n---\n", &format!("{START}\nB\n{END}\n"));
        assert_eq!(out.matches("my own text").count(), 1);
        assert!(out.starts_with("---\nmilkrice_id: a\n---\n"));
        // Merging the result again is stable.
        let again = merge(&out, "---\nmilkrice_id: a\n---\n", &format!("{START}\nB\n{END}\n"));
        assert_eq!(again.matches("my own text").count(), 1);
        assert_eq!(again.matches(START).count(), 1);
    }
}
