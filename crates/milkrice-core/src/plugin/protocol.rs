//! The plugin wire format: one UTF-8 JSON object per line, host to plugin on stdin and plugin to
//! host on stdout. Only the messages the Obsidian plugin needs exist so far.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;

/// The protocol version in `hello`. There is no compatibility promise until there is a second.
pub const PROTOCOL: u32 = 1;

/// Host to plugin. Plugins written in Rust parse it with the same type.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ToPlugin {
    #[serde(rename = "hello")]
    Hello { protocol: u32, milkrice: String, settings: Value },
    /// A meeting changed; the plugin answers with `done` carrying the same `id`.
    #[serde(rename = "meeting.changed")]
    MeetingChanged { id: u64, meeting_id: String },
    #[serde(rename = "settings")]
    Settings { settings: Value },
    #[serde(rename = "action")]
    Action {
        id: u64,
        action: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        meeting_id: Option<String>,
    },
    #[serde(rename = "reply")]
    Reply {
        to: u64,
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        data: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    #[serde(rename = "shutdown")]
    Shutdown,
}

impl ToPlugin {
    /// The message as one line, newline included.
    pub fn line(&self) -> Vec<u8> {
        line(self)
    }
}

impl FromPlugin {
    /// The message as one line, newline included.
    pub fn line(&self) -> Vec<u8> {
        line(self)
    }
}

fn line(m: &impl Serialize) -> Vec<u8> {
    // Serializing these types can't fail: every map key is a string and no impl errors.
    let mut v = serde_json::to_vec(m).unwrap_or_default();
    v.push(b'\n');
    v
}

/// Plugin to host. Unknown fields are ignored; an unknown `type` is a bad message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum FromPlugin {
    #[serde(rename = "ready")]
    Ready,
    #[serde(rename = "done")]
    Done { id: u64 },
    #[serde(rename = "meeting.get")]
    MeetingGet {
        id: u64,
        meeting_id: String,
        #[serde(default)]
        with: Vec<With>,
    },
    #[serde(rename = "file.written")]
    FileWritten { meeting_id: String, path: PathBuf },
    /// `error` says what went wrong, for `failed`.
    #[serde(rename = "status")]
    Status {
        kind: StatusKind,
        meeting_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    #[serde(rename = "log")]
    Log { level: Level, msg: String },
}

/// What `meeting.get` adds to the meeting itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum With {
    Transcript,
    Notes,
}

/// A plugin's report on its last piece of work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusKind {
    Ok,
    Wrote,
    Failed,
    NothingToWrite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Error,
    Warn,
    Info,
    Debug,
}

/// A message the host counts against the plugin and otherwise ignores.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Bad {
    TooLong,
    Invalid(String),
    BeforeReady,
    /// `ready` when the host wasn't waiting for it, or `done` for no event in flight.
    Unexpected,
}

impl std::fmt::Display for Bad {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Bad::TooLong => write!(f, "line over the size limit, discarded"),
            Bad::Invalid(e) => write!(f, "not a protocol message: {e}"),
            Bad::BeforeReady => write!(f, "sent before ready"),
            Bad::Unexpected => write!(f, "not expected now"),
        }
    }
}

pub(crate) fn parse(line: &[u8]) -> Result<FromPlugin, Bad> {
    serde_json::from_slice(line).map_err(|e| Bad::Invalid(e.to_string()))
}

/// One line as the reader delivers it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Line<'a> {
    Text(&'a [u8]),
    TooLong,
}

/// Splits a byte stream into lines without ever holding more than `max` bytes of one: the rest
/// of a longer line is dropped up to its newline, so a plugin can't grow the host's memory.
pub(crate) struct LineReader {
    buf: Vec<u8>,
    max: usize,
    skipping: bool,
}

impl LineReader {
    pub(crate) fn new(max: usize) -> Self {
        Self { buf: Vec::new(), max, skipping: false }
    }

    pub(crate) fn feed(&mut self, mut chunk: &[u8], mut emit: impl FnMut(Line<'_>)) {
        while let Some(i) = chunk.iter().position(|&b| b == b'\n') {
            let (piece, rest) = (&chunk[..i], &chunk[i + 1..]);
            chunk = rest;
            if std::mem::take(&mut self.skipping) {
                continue;
            }
            if self.buf.len() + piece.len() > self.max {
                self.buf.clear();
                emit(Line::TooLong);
            } else if self.buf.is_empty() {
                emit_text(piece, &mut emit);
            } else {
                self.buf.extend_from_slice(piece);
                emit_text(&self.buf, &mut emit);
                self.buf.clear();
            }
        }
        if self.skipping || chunk.is_empty() {
            return;
        }
        if self.buf.len() + chunk.len() > self.max {
            self.buf = Vec::new();
            self.skipping = true;
            emit(Line::TooLong);
        } else {
            self.buf.extend_from_slice(chunk);
        }
    }

    /// At end of stream: a last line without its newline still counts.
    pub(crate) fn finish(&mut self, mut emit: impl FnMut(Line<'_>)) {
        if !self.skipping && !self.buf.is_empty() {
            emit_text(&self.buf, &mut emit);
        }
        self.buf = Vec::new();
        self.skipping = false;
    }
}

fn emit_text(line: &[u8], emit: &mut impl FnMut(Line<'_>)) {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    if !line.is_empty() {
        emit(Line::Text(line));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(max: usize, chunks: &[&[u8]], eof: bool) -> Vec<Result<String, ()>> {
        let mut r = LineReader::new(max);
        let mut out = Vec::new();
        let mut take = |l: Line<'_>| {
            out.push(match l {
                Line::Text(t) => Ok(String::from_utf8_lossy(t).into_owned()),
                Line::TooLong => Err(()),
            })
        };
        for c in chunks {
            r.feed(c, &mut take);
        }
        if eof {
            r.finish(&mut take);
        }
        out
    }

    #[test]
    fn lines_split_across_reads_join_and_crlf_is_trimmed() {
        assert_eq!(lines(64, &[b"{\"a\"", b":1}\r\n{\"b\":2}\n\n"], false), vec![Ok("{\"a\":1}".into()), Ok("{\"b\":2}".into())]);
    }

    #[test]
    fn a_missing_final_newline_is_delivered_at_end_of_stream() {
        assert_eq!(lines(64, &[b"one\ntwo"], false), vec![Ok("one".into())]);
        assert_eq!(lines(64, &[b"one\ntwo"], true), vec![Ok("one".into()), Ok("two".into())]);
    }

    #[test]
    fn a_long_line_is_dropped_once_and_the_next_one_arrives() {
        let max = 256 * 1024;
        let big = vec![b'x'; 64 * 1024];
        let mut r = LineReader::new(max);
        let (mut long, mut text) = (0, Vec::new());
        // 10 MiB in 64 KiB reads, then a normal line in the same read as the end of the long one.
        for _ in 0..160 {
            r.feed(&big, |l| if l == Line::TooLong { long += 1 });
            assert!(r.buf.capacity() <= max + big.len(), "held {} bytes", r.buf.capacity());
        }
        r.feed(b"tail\n{\"type\":\"ready\"}\n", |l| match l {
            Line::TooLong => long += 1,
            Line::Text(t) => text.push(t.to_vec()),
        });
        assert_eq!(long, 1);
        assert_eq!(text, vec![b"{\"type\":\"ready\"}".to_vec()]);
    }

    #[test]
    fn a_line_exactly_at_the_limit_is_kept_and_one_over_is_not() {
        assert_eq!(lines(4, &[b"ab", b"cd\n"], false), vec![Ok("abcd".into())]);
        assert_eq!(lines(4, &[b"ab", b"cde\nok\n"], false), vec![Err(()), Ok("ok".into())]);
        assert_eq!(lines(4, &[b"abcde\nok\n"], false), vec![Err(()), Ok("ok".into())]);
    }

    #[test]
    fn invalid_utf8_and_unknown_types_are_bad_and_unknown_fields_are_not() {
        assert!(matches!(parse(b"{\"type\":\"ready\",\"msg\":\"\xff\"}"), Err(Bad::Invalid(_))));
        assert!(matches!(parse(b"{\"type\":\"meetings.delete\"}"), Err(Bad::Invalid(_))));
        assert!(matches!(parse(b"not json"), Err(Bad::Invalid(_))));
        assert_eq!(parse(b"{\"type\":\"done\",\"id\":3,\"extra\":true}"), Ok(FromPlugin::Done { id: 3 }));
        assert_eq!(
            parse(br#"{"type":"status","kind":"nothing_to_write","meeting_id":"m-1"}"#),
            Ok(FromPlugin::Status { kind: StatusKind::NothingToWrite, meeting_id: Some("m-1".into()), error: None })
        );
        assert_eq!(
            parse(br#"{"type":"meeting.get","id":4,"meeting_id":"m-1","with":["transcript","notes"]}"#),
            Ok(FromPlugin::MeetingGet { id: 4, meeting_id: "m-1".into(), with: vec![With::Transcript, With::Notes] })
        );
    }

    #[test]
    fn host_messages_have_their_wire_shape() {
        let s = |m: ToPlugin| String::from_utf8(m.line()).unwrap();
        assert_eq!(s(ToPlugin::Shutdown), "{\"type\":\"shutdown\"}\n");
        assert_eq!(
            s(ToPlugin::MeetingChanged { id: 7, meeting_id: "m-1".into() }),
            "{\"type\":\"meeting.changed\",\"id\":7,\"meeting_id\":\"m-1\"}\n"
        );
        assert_eq!(
            s(ToPlugin::Reply { to: 4, ok: false, data: None, error: Some("no such meeting".into()) }),
            "{\"type\":\"reply\",\"to\":4,\"ok\":false,\"error\":\"no such meeting\"}\n"
        );
        assert_eq!(
            s(ToPlugin::Hello { protocol: PROTOCOL, milkrice: "0.1.0".into(), settings: serde_json::json!({"vault": "/v"}) }),
            "{\"type\":\"hello\",\"protocol\":1,\"milkrice\":\"0.1.0\",\"settings\":{\"vault\":\"/v\"}}\n"
        );
    }

    #[test]
    fn every_message_reads_back_as_itself() {
        let to = [
            ToPlugin::Hello { protocol: PROTOCOL, milkrice: "0.1.0".into(), settings: serde_json::json!(null) },
            ToPlugin::MeetingChanged { id: 1, meeting_id: "m-1".into() },
            ToPlugin::Settings { settings: serde_json::json!({"root": "/v"}) },
            ToPlugin::Reply { to: 2, ok: true, data: Some(serde_json::json!({"meeting": null})), error: None },
            ToPlugin::Shutdown,
        ];
        for m in to {
            assert_eq!(serde_json::from_slice::<ToPlugin>(&m.line()).unwrap(), m);
        }
        let from = [
            FromPlugin::Ready,
            FromPlugin::Done { id: 3 },
            FromPlugin::MeetingGet { id: 4, meeting_id: "m-1".into(), with: vec![With::Transcript] },
            FromPlugin::FileWritten { meeting_id: "m-1".into(), path: "/v/m.md".into() },
            FromPlugin::Status { kind: StatusKind::Failed, meeting_id: Some("m-1".into()), error: Some("disk full".into()) },
            FromPlugin::Log { level: Level::Warn, msg: "slow".into() },
        ];
        for m in from {
            assert_eq!(parse(m.line().trim_ascii_end()), Ok(m));
        }
    }
}
