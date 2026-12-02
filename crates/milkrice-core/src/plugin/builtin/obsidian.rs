//! The Obsidian export as a plugin: for each changed meeting it asks the host for the meeting,
//! writes the note with [`crate::obsidian::export`], and says what it wrote.
use super::Manifest;
use crate::obsidian::{self, ExportOptions};
use crate::plugin::protocol::{FromPlugin, StatusKind, ToPlugin, With, PROTOCOL};
use crate::plugin::{Reason, Report, State, Status};
use crate::store::Meeting;
use crate::types::Segment;
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::Value;
use std::io::{BufRead, Write};
use std::path::Path;

pub const MANIFEST: Manifest = Manifest { id: "obsidian", run };

/// The app's message when the plugin can't be started at all.
pub const MISSING_CLI: &str = "Notes can't be written: Milkrice's command-line tool (milkrice-cli) is missing.";

/// What to tell the user about a status the plugin just moved to, if anything. A failure is
/// told once, when it happens; the app puts "Obsidian: " in front.
pub fn problem(prev: &Status, next: &Status) -> Option<String> {
    if next.reports != prev.reports {
        match &next.last {
            Some(Report::Plugin { kind: StatusKind::Failed, error, .. }) => {
                return Some(format!("Couldn't update the note: {}", error.as_deref().unwrap_or("unknown error")));
            }
            Some(Report::EventFailed { .. }) => return Some("Couldn't update the note: it took too long.".into()),
            _ => {}
        }
    }
    let reason = match next.state {
        State::Failed { reason } | State::Off { reason } if next.state != prev.state => reason,
        _ => return None,
    };
    Some(match reason {
        Reason::SpawnFailed | Reason::Handshake => "Couldn't update notes: the exporter didn't start.".into(),
        Reason::Crashed | Reason::BadMessages => "Couldn't update notes: the exporter stopped working.".into(),
    })
}

fn run() -> Result<()> {
    main_loop(std::io::stdin().lock(), std::io::stdout().lock())
}

/// What `meeting.get` answers for a built-in.
#[derive(Deserialize)]
struct MeetingData {
    meeting: Option<Meeting>,
    #[serde(default)]
    segments: Vec<Segment>,
}

struct Plugin<R, W> {
    input: R,
    out: W,
    line: String,
    opts: Option<ExportOptions>,
    requests: u64,
}

fn main_loop(input: impl BufRead, out: impl Write) -> Result<()> {
    let mut p = Plugin { input, out, line: String::new(), opts: None, requests: 0 };
    // Ends on `shutdown` or when the host closes stdin.
    while let Some(m) = p.next()? {
        match m {
            ToPlugin::Hello { protocol, settings, .. } => {
                if protocol != PROTOCOL {
                    bail!("this plugin speaks protocol {PROTOCOL}, not {protocol}");
                }
                p.settings(settings);
                p.send(&FromPlugin::Ready)?;
            }
            ToPlugin::Settings { settings } => p.settings(settings),
            ToPlugin::MeetingChanged { id, meeting_id } => {
                if !p.export(&meeting_id)? {
                    return Ok(());
                }
                p.send(&FromPlugin::Done { id })?;
            }
            ToPlugin::Shutdown => return Ok(()),
            // Nothing this plugin asks for or offers.
            ToPlugin::Action { .. } | ToPlugin::Reply { .. } => {}
        }
    }
    Ok(())
}

impl<R: BufRead, W: Write> Plugin<R, W> {
    /// The next message, skipping any this plugin doesn't know; None at end of input.
    fn next(&mut self) -> Result<Option<ToPlugin>> {
        loop {
            self.line.clear();
            if self.input.read_line(&mut self.line).context("reading from Milkrice")? == 0 {
                return Ok(None);
            }
            match serde_json::from_str(&self.line) {
                Ok(m) => return Ok(Some(m)),
                Err(e) => eprintln!("ignored a message: {e}"),
            }
        }
    }

    fn send(&mut self, m: &FromPlugin) -> Result<()> {
        self.out.write_all(&m.line()).and_then(|()| self.out.flush()).context("writing to Milkrice")
    }

    /// Null settings mean export is off: changes still arrive, and nothing is written.
    fn settings(&mut self, v: Value) {
        self.opts = serde_json::from_value(v).unwrap_or_else(|e| {
            eprintln!("unreadable settings, export is off: {e}");
            None
        });
    }

    fn status(&mut self, kind: StatusKind, meeting_id: &str, error: Option<String>) -> Result<()> {
        self.send(&FromPlugin::Status { kind, meeting_id: Some(meeting_id.into()), error })
    }

    /// Write one meeting's note. False if the host went away meanwhile.
    fn export(&mut self, meeting_id: &str) -> Result<bool> {
        if self.opts.is_none() {
            self.status(StatusKind::NothingToWrite, meeting_id, None)?;
            return Ok(true);
        }
        self.requests += 1;
        let to = self.requests;
        self.send(&FromPlugin::MeetingGet { id: to, meeting_id: meeting_id.into(), with: vec![With::Transcript, With::Notes] })?;
        let reply = loop {
            match self.next()? {
                Some(ToPlugin::Reply { to: r, ok, data, error }) if r == to => break if ok { Ok(data) } else { Err(error) },
                Some(ToPlugin::Settings { settings }) => self.settings(settings),
                Some(ToPlugin::Shutdown) | None => return Ok(false),
                Some(_) => {}
            }
        };
        let data = match reply.map(|d| serde_json::from_value::<MeetingData>(d.unwrap_or_default())) {
            Ok(Ok(d)) => d,
            Ok(Err(e)) => return self.status(StatusKind::Failed, meeting_id, Some(format!("unreadable meeting: {e}"))).map(|()| true),
            Err(e) => return self.status(StatusKind::Failed, meeting_id, Some(e.unwrap_or_else(|| "Milkrice couldn't read the meeting".into()))).map(|()| true),
        };
        // Settings may have changed while the meeting was on its way.
        let Some(opts) = self.opts.clone() else {
            self.status(StatusKind::NothingToWrite, meeting_id, None)?;
            return Ok(true);
        };
        // A deleted meeting keeps its note: the vault is the user's.
        let m = match data.meeting {
            Some(m) if m.status != "recording" && obsidian::worth_a_note(&m, &data.segments) => m,
            _ => {
                self.status(StatusKind::NothingToWrite, meeting_id, None)?;
                return Ok(true);
            }
        };
        let previous = (!m.export_path.is_empty()).then(|| Path::new(&m.export_path));
        match obsidian::export(&m, &data.segments, &opts, previous) {
            Ok(path) => {
                self.send(&FromPlugin::FileWritten { meeting_id: meeting_id.into(), path })?;
                self.status(StatusKind::Wrote, meeting_id, None)?;
            }
            Err(e) => self.status(StatusKind::Failed, meeting_id, Some(format!("{e:#}")))?,
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(state: State, last: Option<Report>, reports: u64) -> Status {
        Status { state, last, reports, bad_messages: 0 }
    }

    fn failed(e: &str) -> Option<Report> {
        Some(Report::Plugin { kind: StatusKind::Failed, meeting_id: Some("m-1".into()), error: Some(e.into()) })
    }

    #[test]
    fn each_failure_is_told_once_and_nothing_else_is() {
        let idle = status(State::Idle, None, 0);
        let one = status(State::Ready, failed("disk full"), 1);
        assert_eq!(problem(&idle, &one).as_deref(), Some("Couldn't update the note: disk full"));
        let idle_after = status(State::Idle, failed("disk full"), 1);
        assert_eq!(problem(&one, &idle_after), None, "a later state change doesn't repeat it");
        let again = status(State::Ready, failed("disk full"), 2);
        assert!(problem(&idle_after, &again).is_some(), "the same failure again is told again");
        let wrote = status(State::Ready, Some(Report::Plugin { kind: StatusKind::Wrote, meeting_id: None, error: None }), 3);
        assert_eq!(problem(&again, &wrote), None);
        let slow = status(State::Ready, Some(Report::EventFailed { meeting_id: "m-1".into() }), 4);
        assert!(problem(&wrote, &slow).is_some());
        let broken = status(State::Failed { reason: Reason::Handshake }, None, 0);
        assert!(problem(&idle, &broken).is_some());
        assert_eq!(problem(&broken, &broken), None);
    }

    #[test]
    fn off_settings_and_a_missing_meeting_write_nothing() {
        let input = concat!(
            r#"{"type":"hello","protocol":1,"milkrice":"0","settings":null}"#,
            "\n",
            r#"{"type":"meeting.changed","id":1,"meeting_id":"m-1"}"#,
            "\n",
            r#"{"type":"something.new"}"#,
            "\n",
            r#"{"type":"settings","settings":{"root":"/made-up/vault"}}"#,
            "\n",
            r#"{"type":"meeting.changed","id":2,"meeting_id":"m-gone"}"#,
            "\n",
            r#"{"type":"reply","to":1,"ok":true,"data":{"meeting":null}}"#,
            "\n",
        );
        let mut out = Vec::new();
        main_loop(input.as_bytes(), &mut out).unwrap();
        let got: Vec<Value> = out.split(|&b| b == b'\n').filter(|l| !l.is_empty()).map(|l| serde_json::from_slice(l).unwrap()).collect();
        let types: Vec<&str> = got.iter().map(|m| m["type"].as_str().unwrap()).collect();
        assert_eq!(types, ["ready", "status", "done", "meeting.get", "status", "done"]);
        assert_eq!(got[1]["kind"], "nothing_to_write");
        assert_eq!(got[3]["meeting_id"], "m-gone");
        assert_eq!(got[4]["kind"], "nothing_to_write");
    }

    #[test]
    fn a_failed_read_or_export_is_reported_with_its_error() {
        let input = concat!(
            r#"{"type":"hello","protocol":1,"milkrice":"0","settings":{"root":"/made-up/vault-that-isnt-there"}}"#,
            "\n",
            r#"{"type":"meeting.changed","id":1,"meeting_id":"m-1"}"#,
            "\n",
            r#"{"type":"reply","to":1,"ok":false,"error":"database is locked"}"#,
            "\n",
            r#"{"type":"meeting.changed","id":2,"meeting_id":"m-1"}"#,
            "\n",
            r#"{"type":"reply","to":2,"ok":true,"data":{"meeting":{"id":"m-1","title":"T","created_at":"2026-03-04T21:30:00Z","started_at":null,"ended_at":null,"duration_ms":0,"event_id":null,"attendees":[],"notes":"n","enhanced":"","template":"","status":"done","speakers":{},"meeting_url":null}}}"#,
            "\n",
            r#"{"type":"shutdown"}"#,
            "\n",
        );
        let mut out = Vec::new();
        main_loop(input.as_bytes(), &mut out).unwrap();
        let got: Vec<Value> = out.split(|&b| b == b'\n').filter(|l| !l.is_empty()).map(|l| serde_json::from_slice(l).unwrap()).collect();
        let failures: Vec<&str> = got.iter().filter(|m| m["kind"] == "failed").map(|m| m["error"].as_str().unwrap()).collect();
        assert_eq!(failures.len(), 2, "{got:?}");
        assert_eq!(failures[0], "database is locked");
        assert!(failures[1].contains("folder not found"), "{}", failures[1]);
    }

    #[test]
    fn another_protocol_version_is_refused() {
        let input = "{\"type\":\"hello\",\"protocol\":2,\"milkrice\":\"9\",\"settings\":null}\n";
        assert!(main_loop(input.as_bytes(), Vec::new()).is_err());
    }
}
