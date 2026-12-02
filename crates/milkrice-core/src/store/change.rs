//! Change notifications from [`Store`] writes, so the app follows edits (today: the Obsidian
//! export) without every caller having to remember to.
use super::Store;
use anyhow::Result;

/// A write that can change what a meeting's export contains, with the meeting's id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Content(String),
    Started(String),
    Stopped(String),
}

pub(super) type Hook = Box<dyn Fn(Change) + Send + Sync>;

impl Store {
    /// Set the function called after each write that raises a [`Change`]. It runs on the writing
    /// thread with the store unlocked, so it may read the store, but it must not block.
    pub fn set_change_hook(&self, hook: impl Fn(Change) + Send + Sync + 'static) -> Result<()> {
        self.hook.set(Box::new(hook)).map_err(|_| anyhow::anyhow!("the store's change hook is already set"))
    }

    /// For a meeting written outside this `Store`: a sync import writes the transcript and the
    /// duration through its own connection, so no write method raised a change for them.
    pub fn notify_changed(&self, meeting_id: &str) {
        self.changed(Change::Content, meeting_id);
    }

    /// Call only once the connection guard is dropped: the hook may read the store, and the
    /// lock is not reentrant. Takes the variant so that no id is copied when no hook is set.
    pub(super) fn changed(&self, kind: fn(String) -> Change, meeting_id: &str) {
        if let Some(h) = self.hook.get() {
            h(kind(meeting_id.to_string()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Meeting;
    use crate::types::{AudioSource, Segment};
    use chrono::Utc;
    use parking_lot::Mutex;
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    fn temp_store() -> Store {
        let dir = std::env::temp_dir().join(format!("milkrice-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Store::open(&dir.join("t.sqlite")).unwrap()
    }

    fn meeting(id: &str, status: &str) -> Meeting {
        Meeting { id: id.into(), title: "Quarterly planning".into(), created_at: Utc::now(), template: "auto".into(), status: status.into(), ..Default::default() }
    }

    fn segment(speaker: &str) -> Segment {
        Segment { id: 0, start_ms: 0, end_ms: 1200, source: AudioSource::System, speaker: speaker.into(), text: "Let's start".into() }
    }

    fn recording(s: &Store) -> Arc<Mutex<Vec<Change>>> {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        s.set_change_hook(move |c| sink.lock().push(c)).unwrap();
        seen
    }

    /// The one list of which writes can change an export, and which deliberately can't.
    #[test]
    fn each_write_raises_its_change_or_none() {
        let s = temp_store();
        let seen = recording(&s);
        let content = || vec![Change::Content("m-plan".into())];
        type Write = Box<dyn Fn(&Store) -> Result<()>>;
        let cases: Vec<(&str, Write, Vec<Change>)> = vec![
            ("create_meeting", Box::new(|s| s.create_meeting(&meeting("m-plan", "draft"))), content()),
            ("set_field title", Box::new(|s| s.set_field("m-plan", "title", "Roadmap")), content()),
            ("set_field notes", Box::new(|s| s.set_field("m-plan", "notes", "Hire two")), content()),
            ("set_field export_path", Box::new(|s| s.set_field("m-plan", "export_path", "/vault/a.md")), vec![]),
            ("add_segment", Box::new(|s| s.add_segment("m-plan", &segment("s1")).map(drop)), vec![]),
            ("update_segment_text", Box::new(|s| s.update_segment_text(1, "Let's begin").map(drop)), content()),
            ("reassign_speaker", Box::new(|s| s.reassign_speaker("m-plan", "s1", "s2")), content()),
            ("mark_started", Box::new(|s| s.mark_started("m-plan")), vec![Change::Started("m-plan".into())]),
            ("mark_stopped", Box::new(|s| s.mark_stopped("m-plan", 1200)), vec![Change::Stopped("m-plan".into())]),
            ("notify_changed", Box::new(|s| { s.notify_changed("m-plan"); Ok(()) }), content()),
            ("add_chat", Box::new(|s| s.add_chat("m-plan", "user", "Who owns hiring?")), vec![]),
            ("set_setting", Box::new(|s| s.set_setting("theme", "dark")), vec![]),
            ("set_event_flag", Box::new(|s| s.set_event_flag("ev-1", "notified")), vec![]),
            ("clear_event_flag", Box::new(|s| s.clear_event_flag("ev-1")), vec![]),
            ("create_folder", Box::new(|s| s.create_folder("Planning").map(drop)), vec![]),
            ("set_meeting_folder", Box::new(|s| s.set_meeting_folder("m-plan", &s.list_folders()?[0].id, true)), vec![]),
            ("set_folder_color", Box::new(|s| s.set_folder_color(&s.list_folders()?[0].id, "teal")), vec![]),
            ("rename_folder", Box::new(|s| s.rename_folder(&s.list_folders()?[0].id, "Plans")), vec![]),
            ("set_series_folder", Box::new(|s| s.set_series_folder("quarterly planning", &s.list_folders()?[0].id, true)), vec![]),
            ("set_folder_hint", Box::new(|s| s.set_folder_hint("m-plan", "dismissed")), vec![]),
            ("delete_folder", Box::new(|s| s.delete_folder(&s.list_folders()?[0].id)), vec![]),
            ("purge_empty_drafts", Box::new(|s| s.purge_empty_drafts(None).map(drop)), vec![]),
            ("delete_meeting", Box::new(|s| s.delete_meeting("m-plan")), vec![]),
        ];
        for (name, write, want) in cases {
            write(&s).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(std::mem::take(&mut *seen.lock()), want, "{name}");
        }

        // An empty draft, so the purge above had nothing to do; this one it removes.
        s.create_meeting(&Meeting { title: String::new(), ..meeting("m-draft", "draft") }).unwrap();
        seen.lock().clear();
        assert_eq!(s.purge_empty_drafts(None).unwrap(), 1);
        assert!(s.set_field("m-draft", "status_of_doom", "x").is_err());
        assert!(s.update_segment_text(999, "nobody").is_err());
        assert!(seen.lock().is_empty(), "a purge or a failed write raises nothing");
    }

    #[test]
    fn a_second_hook_is_refused() {
        let s = temp_store();
        s.set_change_hook(|_| {}).unwrap();
        assert!(s.set_change_hook(|_| {}).is_err());
    }

    /// The hook reads the store it was raised from, while another thread publishes. Holding the
    /// connection guard across the hook would deadlock, so the threads run under a watchdog.
    #[test]
    fn the_hook_can_read_the_store() {
        let s = Arc::new(temp_store());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (weak, sink) = (Arc::downgrade(&s), seen.clone());
        s.set_change_hook(move |c| {
            let (Change::Content(id) | Change::Started(id) | Change::Stopped(id)) = c;
            if let Some(s) = weak.upgrade() {
                let m = s.get_meeting(&id).unwrap().unwrap();
                sink.lock().push((m.title, m.status));
            }
        })
        .unwrap();
        s.create_meeting(&meeting("m-lock", "draft")).unwrap();
        s.set_field("m-lock", "title", "Hiring sync").unwrap();
        assert_eq!(seen.lock().last(), Some(&("Hiring sync".into(), "draft".into())), "the hook sees the write it was raised for");
        let (tx, rx) = mpsc::channel();
        let (writer, tx1) = (s.clone(), tx.clone());
        std::thread::spawn(move || {
            writer.add_segment("m-lock", &segment("s1")).unwrap();
            writer.update_segment_text(1, "Let's begin").unwrap();
            writer.reassign_speaker("m-lock", "s1", "s2").unwrap();
            writer.mark_started("m-lock").unwrap();
            writer.mark_stopped("m-lock", 1200).unwrap();
            tx1.send(()).unwrap();
        });
        let publisher = s.clone();
        std::thread::spawn(move || {
            for _ in 0..20 {
                publisher.notify_changed("m-lock");
            }
            tx.send(()).unwrap();
        });
        for _ in 0..2 {
            rx.recv_timeout(Duration::from_secs(1)).expect("a store write or publish deadlocked in the hook");
        }
        assert_eq!(seen.lock().len(), 2 + 4 + 20);
    }
}
