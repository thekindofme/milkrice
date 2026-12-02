//! Which meetings a plugin still has to hear about. Edits coalesce per meeting, newest wins, and
//! a meeting being recorded is held until it stops, so a plugin doesn't wake on every keystroke
//! or write a half-recorded note.
use crate::store::Change;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct ChangedMap {
    due: HashMap<String, Instant>,
    recording: HashSet<String>,
}

impl ChangedMap {
    pub(crate) fn push(&mut self, c: &Change, now: Instant, debounce: Duration) {
        match c {
            Change::Content(id) => self.set_due(id, now + debounce),
            Change::Started(id) => {
                if !self.recording.contains(id) {
                    self.recording.insert(id.clone());
                }
            }
            Change::Stopped(id) => {
                self.recording.remove(id);
                self.set_due(id, now);
            }
        }
    }

    /// Looks the key up first so that a repeated edit allocates nothing.
    fn set_due(&mut self, id: &str, at: Instant) {
        match self.due.get_mut(id) {
            Some(d) => *d = at,
            None => {
                self.due.insert(id.to_string(), at);
            }
        }
    }

    /// Due at once, for a meeting the user asked for. False for one being recorded, which is
    /// not queued: its note waits for the recording to stop.
    pub(crate) fn push_now(&mut self, id: &str, now: Instant) -> bool {
        if self.recording.contains(id) {
            return false;
        }
        self.set_due(id, now);
        true
    }

    /// The meeting waiting longest that is due and not recording.
    pub(crate) fn pop_due(&mut self, now: Instant) -> Option<String> {
        let id = self.ready().filter(|(_, &at)| at <= now).min_by_key(|(_, &at)| at).map(|(id, _)| id.clone())?;
        self.due.remove(&id);
        Some(id)
    }

    /// When the next meeting falls due, ignoring meetings being recorded.
    pub(crate) fn next_due(&self) -> Option<Instant> {
        self.ready().map(|(_, &at)| at).min()
    }

    /// Runs under the host's lock on every supervisor pass, so it skips hashing each id when
    /// nothing is recording, which is nearly always.
    fn ready(&self) -> impl Iterator<Item = (&String, &Instant)> {
        let held = !self.recording.is_empty();
        self.due.iter().filter(move |(id, _)| !held || !self.recording.contains(*id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const D: Duration = Duration::from_millis(1500);

    fn content(id: &str) -> Change {
        Change::Content(id.into())
    }

    #[test]
    fn edits_coalesce_and_the_last_one_sets_the_time() {
        let t0 = Instant::now();
        let mut m = ChangedMap::default();
        for i in 0..50 {
            m.push(&content("m-plan"), t0 + Duration::from_millis(i * 10), D);
        }
        let last = t0 + Duration::from_millis(490);
        assert_eq!(m.next_due(), Some(last + D));
        assert_eq!(m.pop_due(last + D - Duration::from_millis(1)), None);
        assert_eq!(m.pop_due(last + D).as_deref(), Some("m-plan"));
        assert_eq!(m.pop_due(last + D * 10), None, "delivered once");
    }

    #[test]
    fn a_recording_meeting_is_held_until_it_stops_then_delivered_once() {
        let t0 = Instant::now();
        let mut m = ChangedMap::default();
        m.push(&Change::Started("m-live".into()), t0, D);
        m.push(&content("m-live"), t0, D);
        m.push(&content("m-other"), t0, D);
        let later = t0 + D * 10;
        assert_eq!(m.pop_due(later).as_deref(), Some("m-other"));
        assert_eq!(m.pop_due(later), None, "held while recording");
        assert_eq!(m.next_due(), None);
        m.push(&Change::Stopped("m-live".into()), later, D);
        assert_eq!(m.pop_due(later).as_deref(), Some("m-live"), "no debounce after a stop");
        assert_eq!(m.pop_due(later + D * 10), None);
    }

    #[test]
    fn a_stop_start_stop_input_swap_delivers_once_after_the_last_stop() {
        let t0 = Instant::now();
        let mut m = ChangedMap::default();
        m.push(&Change::Started("m-live".into()), t0, D);
        m.push(&Change::Stopped("m-live".into()), t0, D);
        m.push(&Change::Started("m-live".into()), t0, D);
        assert_eq!(m.pop_due(t0 + D * 10), None, "recording again");
        let t1 = t0 + D * 20;
        m.push(&Change::Stopped("m-live".into()), t1, D);
        assert_eq!(m.pop_due(t1).as_deref(), Some("m-live"));
        assert_eq!(m.pop_due(t1 + D * 10), None);
    }

    #[test]
    fn back_to_back_meetings_release_the_first_and_hold_the_second() {
        let t0 = Instant::now();
        let mut m = ChangedMap::default();
        m.push(&Change::Started("m-first".into()), t0, D);
        m.push(&content("m-first"), t0, D);
        m.push(&Change::Stopped("m-first".into()), t0, D);
        m.push(&Change::Started("m-second".into()), t0, D);
        m.push(&content("m-second"), t0, D);
        let later = t0 + D * 10;
        assert_eq!(m.pop_due(later).as_deref(), Some("m-first"));
        assert_eq!(m.pop_due(later), None);
    }

    #[test]
    fn the_oldest_due_meeting_goes_first() {
        let t0 = Instant::now();
        let mut m = ChangedMap::default();
        m.push(&content("m-b"), t0 + Duration::from_millis(5), D);
        m.push(&content("m-a"), t0, D);
        let later = t0 + D * 2;
        assert_eq!(m.pop_due(later).as_deref(), Some("m-a"));
        assert_eq!(m.pop_due(later).as_deref(), Some("m-b"));
    }

    #[test]
    fn an_asked_for_meeting_is_due_at_once_unless_it_is_recording() {
        let t0 = Instant::now();
        let mut m = ChangedMap::default();
        m.push(&content("m-edit"), t0, D);
        assert!(m.push_now("m-edit", t0));
        m.push(&Change::Started("m-live".into()), t0, D);
        assert!(!m.push_now("m-live", t0));
        assert_eq!(m.pop_due(t0).as_deref(), Some("m-edit"), "no debounce");
        assert_eq!(m.pop_due(t0 + D * 10), None);
    }
}
