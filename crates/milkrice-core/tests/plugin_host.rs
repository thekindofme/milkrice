//! The plugin host with well-behaved `sh` plugins: what they receive, in what order, and what
//! the app is asked. Misbehaving plugins are in `plugin_faults.rs`.
mod plugin_util;

use milkrice_core::plugin::protocol::{StatusKind, With};
use milkrice_core::plugin::{Limits, Outcome, PluginId, PluginSpec, Report, Request, State};
use milkrice_core::store::Change;
use plugin_util::*;
use std::time::{Duration, Instant};

fn finished(meeting: &str) -> impl Fn(&milkrice_core::plugin::Status) -> bool + '_ {
    move |s| s.last == Some(Report::Plugin { kind: StatusKind::Wrote, meeting_id: Some(meeting.into()), error: None })
}

/// For plugins that behave: `fast()`, but with deadlines that `sh` on a loaded machine can't
/// miss, so a slow event isn't killed and retried behind the test's back.
fn calm() -> Limits {
    Limits { event: Duration::from_secs(10), stuck: Duration::from_secs(10), ..fast() }
}

fn stdin_lines(rig: &Rig, id: &PluginId) -> Vec<serde_json::Value> {
    rig.read(id, "stdin").lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

/// The fixture finishes an event without waiting for its reply, so the reply can land later.
fn types_once(rig: &Rig, id: &PluginId, n: usize) -> Vec<String> {
    wait_until(&format!("{n} lines to the plugin"), Duration::from_secs(5), || {
        let got = stdin_lines(rig, id);
        (got.len() >= n).then(|| got.iter().map(|m| m["type"].as_str().unwrap().to_string()).collect())
    })
}

#[test]
fn a_plugin_hears_of_changes_in_order_with_its_settings_and_none_of_the_apps_secrets() {
    let _turn = serial();
    let base = Baseline::take();
    // Edition 2021: setting the environment is safe, and this binary's tests take turns.
    std::env::set_var("SECRET_TOKEN", "made-up-secret");
    std::env::set_var("MILKRICE_TEST_OBSIDIAN", "1");
    let rig = Rig::new(calm());
    let id = rig.enable_with("record-stdin", true, serde_json::json!({ "vault": "/made-up/vault" }));

    rig.publish(Change::Started("m-live".into()));
    rig.edit("m-live");
    rig.edit("m-plan");
    rig.wait_for(&id, "m-plan exported", Duration::from_secs(5), finished("m-plan"));
    std::thread::sleep(Duration::from_millis(300));
    assert!(!rig.read(&id, "stdin").contains("m-live"), "a meeting being recorded is held");
    rig.publish(Change::Stopped("m-live".into()));
    rig.wait_for(&id, "m-live exported", Duration::from_secs(5), finished("m-live"));

    let kinds = types_once(&rig, &id, 5);
    assert_eq!(kinds, ["hello", "meeting.changed", "reply", "meeting.changed", "reply"]);
    let got = stdin_lines(&rig, &id);
    assert_eq!(got[0]["protocol"], 1);
    assert_eq!(got[0]["settings"], serde_json::json!({ "vault": "/made-up/vault" }));
    assert_eq!(got[1]["meeting_id"], "m-plan");
    assert_eq!(got[2]["to"], got[1]["id"]);
    assert_eq!(got[2]["data"]["title"], "Made-up standup");
    assert_eq!(got[3]["meeting_id"], "m-live");

    let asked = rig.requests.lock().clone();
    assert_eq!(asked[0], Request::MeetingGet { meeting_id: "m-plan".into(), with: vec![With::Transcript, With::Notes] });
    assert_eq!(asked[1], Request::FileWritten { meeting_id: "m-plan".into(), path: "/vault/m-plan.md".into() });

    let env = rig.read(&id, "env");
    assert!(!env.contains("SECRET_TOKEN") && !env.contains("made-up-secret"), "{env}");
    assert!(!env.contains("MILKRICE_TEST_OBSIDIAN"), "{env}");
    assert!(env.contains("MILKRICE_PLUGIN_ID=record-stdin"), "{env}");
    let data = rig.data(&id);
    assert!(env.contains(&format!("MILKRICE_PLUGIN_DATA={}", data.display())), "{env}");
    assert!(env.contains(&format!("TMPDIR={}", data.join("tmp").display())), "{env}");
    let log = std::fs::read_to_string(rig.root.join("plugin-logs/record-stdin.log")).unwrap();
    assert!(log.contains("Info: wrote m-plan"), "{log}");

    rig.shutdown();
    nothing_left(&rig.pids(&id));
    assert!(!data.join("run.pid").exists(), "cleared once reaped");
    drop(rig);
    base.settled();
}

#[test]
fn a_burst_of_settings_arrives_as_the_last_value_without_a_restart() {
    let _turn = serial();
    let base = Baseline::take();
    let rig = Rig::new(calm());
    let id = rig.enable("record-stdin", true);
    rig.edit("m-1");
    rig.wait_for(&id, "the first event", Duration::from_secs(5), finished("m-1"));
    let t = Instant::now();
    for n in 0..100 {
        rig.host.set_settings(&id, serde_json::json!({ "n": n })).unwrap();
    }
    assert!(t.elapsed() < Duration::from_millis(100), "100 settings took {:?}", t.elapsed());
    wait_until("the last settings", Duration::from_secs(3), || {
        let got = stdin_lines(&rig, &id);
        got.iter().rev().find(|m| m["type"] == "settings").filter(|m| m["settings"]["n"] == 99).map(|_| ())
    });
    assert_eq!(rig.pids(&id).len(), 1, "settings never restart a plugin");
    rig.shutdown();
    nothing_left(&rig.pids(&id));
    drop(rig);
    base.settled();
}

#[test]
fn an_idle_plugin_is_stopped_and_starts_again_with_a_fresh_hello() {
    let _turn = serial();
    let base = Baseline::take();
    let rig = Rig::new(Limits { idle: Duration::from_millis(300), ..calm() });
    let id = rig.enable("record-stdin", true);
    rig.edit("m-1");
    rig.wait_for(&id, "the first event", Duration::from_secs(5), finished("m-1"));
    let first = rig.pids(&id);
    rig.wait_for(&id, "the idle stop", Duration::from_secs(5), |s| s.state == State::Idle);
    nothing_left(&first);
    rig.edit("m-2");
    rig.wait_for(&id, "the second event", Duration::from_secs(5), finished("m-2"));
    let kinds = types_once(&rig, &id, 7);
    assert_eq!(kinds, ["hello", "meeting.changed", "reply", "shutdown", "hello", "meeting.changed", "reply"]);
    rig.shutdown();
    nothing_left(&rig.pids(&id));
    drop(rig);
    base.settled();
}

#[test]
fn a_plugin_can_be_enabled_once_and_not_after_shutdown() {
    let _turn = serial();
    let rig = Rig::new(fast());
    let spec = |id: &str| PluginSpec { id: PluginId::new(id).unwrap(), program: "/bin/sh".into(), args: vec![script(id).into()], builtin: true };
    rig.host.enable(spec("record-stdin"), serde_json::json!({})).unwrap();
    assert!(rig.host.enable(spec("record-stdin"), serde_json::json!({})).is_err());
    assert!(rig.host.set_settings(&PluginId::new("no-done").unwrap(), serde_json::json!({})).is_err());
    rig.shutdown();
    assert!(rig.host.enable(spec("no-done"), serde_json::json!({})).is_err());
    rig.edit("m-after");
}

fn outcomes(rx: &crossbeam_channel::Receiver<(String, Outcome)>, n: usize, timeout: Duration) -> Vec<(String, Outcome)> {
    let mut got: Vec<_> = (0..n).map(|i| rx.recv_timeout(timeout).unwrap_or_else(|e| panic!("outcome {i}: {e}"))).collect();
    got.sort_by(|a, b| a.0.cmp(&b.0));
    got
}

#[test]
fn meetings_asked_for_now_skip_the_debounce_and_each_reports_how_it_ended() {
    let _turn = serial();
    let base = Baseline::take();
    let rig = Rig::new(Limits { debounce: Duration::from_secs(60), ..calm() });
    let id = rig.enable("record-stdin", true);
    rig.publish(Change::Started("m-live".into()));
    let names = ["m-a", "m-b", "m-live"].map(String::from);
    let rx = rig.host.run_now(&id, &names).unwrap();
    let got = outcomes(&rx, 3, Duration::from_secs(5));
    assert_eq!(
        got,
        [
            ("m-a".into(), Outcome::Written("/vault/m-a.md".into())),
            ("m-b".into(), Outcome::Written("/vault/m-b.md".into())),
            ("m-live".into(), Outcome::NotWritten),
        ]
    );
    assert!(!rig.read(&id, "stdin").contains("m-live"), "a meeting being recorded is not run");
    let nudges = rig.nudges.lock().clone();
    assert!(nudges.iter().all(|(n, _)| n == &id));
    for m in ["m-a", "m-b"] {
        assert!(nudges.iter().any(|(_, s)| finished(m)(s)), "a report for {m} was passed on: {nudges:?}");
    }
    assert!(nudges.iter().any(|(_, s)| s.state == State::Ready), "state changes are passed on");
    rig.shutdown();
    nothing_left(&rig.pids(&id));
    drop(rig);
    base.settled();
}

#[test]
fn a_meeting_that_never_finishes_is_answered_failed_and_shutdown_closes_the_rest() {
    let _turn = serial();
    let base = Baseline::take();
    let rig = Rig::new(fast());
    let id = rig.enable("no-done", true);
    let rx = rig.host.run_now(&id, &["m-stuck".to_string()]).unwrap();
    let (m, outcome) = rx.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(m, "m-stuck");
    assert!(matches!(outcome, Outcome::Failed(_)), "{outcome:?}");
    let pending = rig.host.run_now(&id, &["m-next".to_string()]).unwrap();
    rig.shutdown();
    assert_eq!(pending.recv_timeout(Duration::from_secs(1)), Err(crossbeam_channel::RecvTimeoutError::Disconnected));
    assert!(rig.host.run_now(&id, &["m-late".to_string()]).is_err());
    nothing_left(&rig.pids(&id));
    drop(rig);
    base.settled();
}

#[test]
fn settings_changed_just_before_a_meeting_reach_the_plugin_first() {
    let _turn = serial();
    let base = Baseline::take();
    let rig = Rig::new(calm());
    let id = rig.enable("record-stdin", true);
    for n in 0..10 {
        rig.host.set_settings(&id, serde_json::json!({ "n": n })).unwrap();
        let rx = rig.host.run_now(&id, &[format!("m-{n}")]).unwrap();
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // Long enough for the writer to be waiting for its next line when the settings change.
        std::thread::sleep(Duration::from_millis(30));
    }
    let mut n = None;
    for m in stdin_lines(&rig, &id) {
        match m["type"].as_str().unwrap() {
            "hello" | "settings" => n = m["settings"]["n"].as_i64(),
            "meeting.changed" => assert_eq!(Some(format!("m-{}", n.unwrap_or(-1))).as_deref(), m["meeting_id"].as_str(), "settings arrived after the meeting"),
            _ => {}
        }
    }
    rig.shutdown();
    nothing_left(&rig.pids(&id));
    drop(rig);
    base.settled();
}

#[test]
fn callers_waiting_on_a_plugin_that_cannot_start_hear_so_before_its_retries_run_out() {
    let _turn = serial();
    let base = Baseline::take();
    let rig = Rig::new(fast());
    let id = rig.enable("crash-on-start", true);
    let asked = Instant::now();
    let rx = rig.host.run_now(&id, &["m-1".to_string(), "m-2".to_string()]).unwrap();
    let got = outcomes(&rx, 2, Duration::from_secs(10));
    assert!(got.iter().all(|(_, o)| matches!(o, Outcome::Failed(_))), "{got:?}");
    assert!(asked.elapsed() < Limits::DEFAULT.longest_event() / 10, "answered after {:?}", asked.elapsed());
    rig.shutdown();
    nothing_left(&rig.pids(&id));
    drop(rig);
    base.settled();
}
