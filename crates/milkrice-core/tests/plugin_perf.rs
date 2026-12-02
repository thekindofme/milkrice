//! What the plugin host costs the app. Structural gates (allocations, threads, descriptors)
//! always fail the build; timing gates fail only beyond 3x their target and always print the
//! measured figure. The latency test is ignored by default and run by CI in release mode:
//! `cargo test -p milkrice-core --release --test plugin_perf -- --ignored`.
mod plugin_util;

use milkrice_core::plugin::Limits;
use milkrice_core::store::Change;
use plugin_util::*;
use std::hint::black_box;
use std::time::{Duration, Instant};

#[global_allocator]
static COUNTING: Counting = Counting;

#[test]
fn with_no_plugin_enabled_the_host_has_no_threads_files_or_allocations() {
    let _turn = serial();
    let fds_before = fds();
    let rig = Rig::new(Limits::DEFAULT);
    let c = edit("m-cost");
    const N: u32 = 100_000;
    let before = allocs_here();
    let t = Instant::now();
    for _ in 0..N {
        rig.host.changed(black_box(&c));
    }
    let per_call = t.elapsed() / N;
    assert_eq!(allocs_here() - before, 0, "publishing with no plugin allocated");
    assert_eq!(threads(), 0, "host threads with no plugin enabled");
    assert_eq!(fds(), fds_before, "descriptors opened with no plugin enabled");
    println!("publishing with no plugin enabled: {per_call:?} per call");
    // The target is 100 ns, so 3x.
    assert!(per_call < Duration::from_nanos(300), "{per_call:?} per call, target 100 ns");
}

#[test]
#[ignore = "timing: run in release mode by CI"]
fn publishing_stays_fast_while_plugins_misbehave() {
    let _turn = serial();
    // The real debounce, with a recording stopping now and then so the supervisor is also woken.
    let limits = Limits { event: Duration::from_millis(300), stuck: Duration::from_millis(300), ..Limits::DEFAULT };
    let rig = Rig::new(limits);
    let ids: Vec<_> = ["never-reads", "no-done", "slow-done", "hang-handshake", "crash-mid-stream"].iter().map(|f| rig.enable(f, true)).collect();
    let big = serde_json::json!({ "notes": "x".repeat(300 * 1024) });
    // The same amount of work with no plugin involved, timed in the same loop: on a busy runner
    // both are preempted alike, so only time above this floor is the host's.
    let control = parking_lot::Mutex::new(std::collections::HashMap::<String, Instant>::new());
    let (mut took, mut floor) = (Vec::with_capacity(20_000), Vec::with_capacity(20_000));
    for n in 0..20_000 {
        if n % 1000 == 0 {
            rig.host.set_settings(&ids[0], big.clone()).unwrap();
        }
        let id = format!("m-{}", n % 500);
        let c = if n % 100 == 0 { Change::Stopped(id) } else { Change::Content(id) };
        let t = Instant::now();
        rig.host.changed(&c);
        took.push(t.elapsed());
        let t = Instant::now();
        control.lock().insert(black_box(format!("m-{}", n % 500)), t);
        floor.push(t.elapsed());
        std::thread::sleep(Duration::from_micros(200));
    }
    let pct = |v: &mut Vec<Duration>| {
        v.sort();
        (v[v.len() * 999 / 1000], v[v.len() - 1])
    };
    let ((p999, max), (floor_p999, floor_max)) = (pct(&mut took), pct(&mut floor));
    println!("publishing with five misbehaving plugins: p99.9 {p999:?}, max {max:?} (no-plugin floor: p99.9 {floor_p999:?}, max {floor_max:?})");
    // Targets above the floor: p99.9 under 200 us, max under 50 ms.
    assert!(p999 < floor_p999 + Duration::from_micros(600), "p99.9 {p999:?}, floor {floor_p999:?}, target 200 us above it");
    assert!(max < floor_max + Duration::from_millis(150), "max {max:?}, floor {floor_max:?}, target 50 ms above it");
    rig.shutdown();
}
