//! The fault suite: one misbehaving `sh` plugin per test. Each test checks the host stays
//! responsive (every publish and status call returns at once), then that after shutdown no
//! process the plugin started is left and the host's threads and descriptors are back to where
//! they were.
mod plugin_util;

use milkrice_core::plugin::protocol::StatusKind;
use milkrice_core::plugin::{HostConfig, Limits, PluginId, Reason, Report, State, Status};
use plugin_util::*;
use std::io::BufRead;
use std::time::{Duration, Instant};

#[global_allocator]
static COUNTING: Counting = Counting;

/// Runs one fault with a fresh host, then the checks every fault ends with.
fn fault(fixture: &str, builtin: bool, limits: Limits, f: impl FnOnce(&Rig, &PluginId)) {
    let _turn = serial();
    let base = Baseline::take();
    let rig = Rig::new(limits);
    let id = rig.enable(fixture, builtin);
    f(&rig, &id);
    rig.shutdown();
    nothing_left(&rig.pids(&id));
    drop(rig);
    base.settled();
}

fn wrote(meeting: &str) -> impl Fn(&Status) -> bool + '_ {
    move |s| s.last == Some(Report::Plugin { kind: StatusKind::Wrote, meeting_id: Some(meeting.into()), error: None })
}

fn event_failed(meeting: &str) -> impl Fn(&Status) -> bool + '_ {
    move |s| s.last == Some(Report::EventFailed { meeting_id: meeting.into() })
}

const LONG: Duration = Duration::from_secs(15);

#[test]
fn crash_on_start_is_spawned_twice_then_switched_off() {
    fault("crash-on-start", false, fast(), |rig, id| {
        rig.edit("m-1");
        rig.wait_for(id, "off", LONG, |s| s.state == State::Off { reason: Reason::Handshake });
        rig.edit("m-2");
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(rig.pids(id).len(), 2);
    });
}

#[test]
fn crash_mid_stream_backs_off_then_says_hello_again() {
    let limits = Limits { backoff: [Duration::from_secs(1); 4], ..fast() };
    fault("crash-mid-stream", false, limits, |rig, id| {
        rig.edit("m-1");
        rig.wait_for(id, "the first event", LONG, wrote("m-1"));
        rig.wait_for(id, "the crash", LONG, |s| s.state == State::Failed { reason: Reason::Crashed });
        let crashed = Instant::now();
        rig.edit("m-2");
        rig.wait_for(id, "the second event", LONG, wrote("m-2"));
        assert!(crashed.elapsed() >= Duration::from_millis(800), "restarted after {:?}", crashed.elapsed());
        assert_eq!(rig.read(id, "stdin").matches("\"type\":\"hello\"").count(), 2);
    });
}

#[test]
fn hang_handshake_is_killed_at_three_seconds() {
    fault("hang-handshake", false, fast(), |rig, id| {
        let t = Instant::now();
        rig.edit("m-1");
        rig.wait_for(id, "the handshake kill", LONG, |s| s.state == State::Failed { reason: Reason::Handshake });
        let took = t.elapsed();
        assert!(took >= Duration::from_secs(3) && took < Duration::from_secs(4), "killed after {took:?}");
        nothing_left(&rig.pids(id)[..1]);
    });
}

#[test]
fn never_reads_never_blocks_the_app_and_is_restarted_when_stuck() {
    let limits = Limits { event: Duration::from_secs(60), ..fast() };
    fault("never-reads", true, limits, |rig, id| {
        rig.edit("m-1");
        rig.wait_for(id, "ready", LONG, |s| s.state == State::Ready);
        // More than a pipe holds, so the writer blocks.
        let big = serde_json::json!({ "notes": "x".repeat(300 * 1024) });
        for n in 0..1000 {
            let t = Instant::now();
            rig.host.set_settings(id, big.clone()).unwrap();
            assert!(t.elapsed() < Duration::from_millis(50), "settings took {:?}", t.elapsed());
            rig.edit(&format!("m-{n}"));
        }
        rig.wait_for(id, "the event to fail", LONG, event_failed("m-1"));
        assert!(rig.pids(id).len() >= 3, "restarted when stuck: {:?}", rig.pids(id));
    });
}

#[test]
fn giant_line_costs_no_memory_and_the_next_line_arrives() {
    let limits = Limits { event: Duration::from_secs(30), ..fast() };
    fault("giant-line", true, limits, |rig, id| {
        let before = reset_peak();
        rig.edit("m-1");
        let s = rig.wait_for(id, "the line after the giant one", Duration::from_secs(30), wrote("m-1"));
        assert_eq!(s.bad_messages, 1);
        let grew = peak().saturating_sub(before);
        println!("heap growth from a 100 MiB line: {} KiB", grew / 1024);
        assert!(grew < 4 * 1024 * 1024, "the host's heap grew {grew} bytes");
    });
}

#[test]
fn invalid_json_is_counted_with_the_pipe_open_and_ten_switch_it_off() {
    fault("invalid-json", false, fast(), |rig, id| {
        for n in 0..9 {
            let m = format!("m-{n}");
            rig.edit(&m);
            let s = rig.wait_for(id, &m, LONG, wrote(&m));
            assert_eq!((s.state, s.bad_messages), (State::Ready, n + 1));
        }
        rig.edit("m-9");
        rig.wait_for(id, "off", LONG, |s| s.state == State::Off { reason: Reason::BadMessages });
        assert_eq!(rig.pids(id).len(), 1, "one process the whole time");
    });
}

#[test]
fn talking_before_ready_is_a_bad_message() {
    fault("talks-before-ready", false, fast(), |rig, id| {
        rig.edit("m-1");
        let s = rig.wait_for(id, "the event", LONG, wrote("m-1"));
        assert_eq!((s.state, s.bad_messages), (State::Ready, 1));
        let log = std::fs::read_to_string(rig.root.join("plugin-logs/talks-before-ready.log")).unwrap();
        assert!(log.contains("sent before ready"), "{log}");
    });
}

#[test]
fn ignore_shutdown_is_killed_after_the_grace() {
    let mut took = Duration::ZERO;
    fault("ignore-shutdown", true, fast(), |rig, id| {
        rig.edit("m-1");
        rig.wait_for(id, "the event", LONG, wrote("m-1"));
        took = rig.shutdown();
    });
    assert!(took >= fast().grace, "shut down after {took:?}, before the grace ran out");
}

#[test]
fn fork_children_leave_no_process_behind() {
    fault("fork-children", true, fast(), |rig, id| {
        rig.edit("m-1");
        rig.wait_for(id, "the event", LONG, wrote("m-1"));
        assert_eq!(rig.pids(id).len(), 4, "the plugin and its three children");
    });
}

#[test]
fn closes_stdout_is_a_crash() {
    fault("closes-stdout", false, fast(), |rig, id| {
        rig.edit("m-1");
        rig.wait_for(id, "the crash", LONG, |s| matches!(s.state, State::Failed { reason: Reason::Crashed } | State::Off { reason: Reason::Crashed }));
    });
}

#[test]
fn no_done_is_retried_twice_then_fails_the_event_not_the_plugin() {
    fault("no-done", false, fast(), |rig, id| {
        rig.edit("m-1");
        let s = rig.wait_for(id, "the event to fail", LONG, event_failed("m-1"));
        assert!(!matches!(s.state, State::Off { .. }));
        assert_eq!(rig.pids(id).len(), 3);
    });
}

#[test]
fn slow_done_fails_each_event_and_never_switches_off() {
    let limits = Limits { event: Duration::from_millis(300), ..fast() };
    fault("slow-done", false, limits, |rig, id| {
        for n in 0..5 {
            rig.edit(&format!("m-{n}"));
        }
        let mut seen = Vec::new();
        wait_until("every event to fail", Duration::from_secs(30), || {
            let s = rig.status(id);
            assert!(!matches!(s.state, State::Off { .. }), "switched off");
            if let Some(Report::EventFailed { meeting_id }) = s.last {
                if seen.last() != Some(&meeting_id) {
                    seen.push(meeting_id);
                }
            }
            (seen.len() == 5).then_some(())
        });
        assert_eq!(seen, ["m-0", "m-1", "m-2", "m-3", "m-4"]);
    });
}

#[test]
fn stderr_flood_is_capped_at_two_log_files() {
    // The flood is 10 MiB through `tr`, which a loaded machine can't finish in `fast()`'s event
    // deadline. The deadline isn't what this test is about.
    let limits = Limits { event: LONG, ..fast() };
    fault("stderr-flood", true, limits, |rig, id| {
        rig.edit("m-1");
        rig.wait_for(id, "the event", LONG, wrote("m-1"));
        let size = |name: &str| std::fs::metadata(rig.root.join("plugin-logs").join(name)).map(|m| m.len()).unwrap_or(0);
        let (now, old) = (size("stderr-flood.log"), size("stderr-flood.log.1"));
        assert!(old > 0, "rotated");
        assert!(now + old <= 2 * Limits::DEFAULT.log_max, "{now} + {old} bytes of log");
    });
}

#[test]
fn setsid_holding_the_pipes_does_not_keep_host_threads() {
    let escaped = std::cell::RefCell::new(Vec::new());
    fault("setsid-holds-pipes", true, fast(), |rig, id| {
        rig.edit("m-1");
        rig.wait_for(id, "the event to fail", LONG, event_failed("m-1"));
        let pids: Vec<i32> = rig.read(id, "escaped").lines().filter_map(|l| l.parse().ok()).collect();
        assert!(pids.iter().all(|&p| alive(p)), "the escaped processes still hold the pipes");
        *escaped.borrow_mut() = pids;
    });
    // The fault checks passed with those processes alive. Their escape is documented as out of
    // scope; clean up after the test.
    for p in escaped.into_inner() {
        // SAFETY: plain syscall; the pid is a process this test's fixture started.
        unsafe { libc::kill(p, libc::SIGKILL) };
    }
}

/// The second half of `a_crashed_host_s_plugins_are_swept_at_the_next_start`, run in a child
/// process that the test then SIGKILLs.
#[test]
#[ignore = "run by a_crashed_host_s_plugins_are_swept_at_the_next_start"]
fn crashed_host_child() {
    let root = std::env::var_os("MILKRICE_TEST_CRASHED_HOST").expect("only run by the sweep test");
    let rig = Rig::at(root.into(), fast());
    let id = rig.enable("ignores-eof", true);
    rig.edit("m-1");
    rig.wait_for(&id, "the event", LONG, wrote("m-1"));
    println!("plugin ready");
    std::thread::sleep(Duration::from_secs(60));
}

#[test]
fn a_crashed_host_s_plugins_are_swept_at_the_next_start() {
    let _turn = serial();
    let root = std::env::temp_dir().join(format!("milkrice-plugin-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "crashed_host_child", "--nocapture"])
        .env("MILKRICE_TEST_CRASHED_HOST", &root)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let out = child.stdout.take().unwrap();
    let (tx, rx) = crossbeam_channel::bounded(1);
    let lines = std::thread::spawn(move || {
        for l in std::io::BufReader::new(out).lines().map_while(Result::ok) {
            if l.contains("plugin ready") {
                let _ = tx.send(()); // the test may have given up already
            }
        }
    });
    let ready = rx.recv_timeout(LONG);
    child.kill().unwrap();
    child.wait().unwrap();
    lines.join().unwrap();
    ready.expect("the child host never started its plugin");

    let data = root.join("plugin-data/ignores-eof");
    let pids: Vec<i32> = std::fs::read_to_string(data.join("pids")).unwrap().lines().filter_map(|l| l.parse().ok()).collect();
    assert!(alive(pids[0]), "the plugin outlived its host");
    assert!(data.join("run.pid").exists());
    let serve = Box::new(|_: &PluginId, _| Ok(serde_json::Value::Null));
    let next = milkrice_core::plugin::Host::new(HostConfig { root: root.clone(), limits: fast(), serve, nudge: Box::new(|_, _| {}) });
    nothing_left(&pids);
    assert!(!data.join("run.pid").exists());
    drop(next);
    let _ = std::fs::remove_dir_all(root); // best effort: a temp folder
}
