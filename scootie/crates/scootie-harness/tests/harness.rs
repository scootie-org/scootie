//! Harness self-verification plus the integration corpus run.
//!
//! These tests spawn the **real** `scootie-broker` binary, so build the workspace
//! first (`cargo build --workspace`) or run `cargo test --workspace`, which
//! builds every member's binaries. Nothing here mocks the unit under test.

use std::path::PathBuf;

use scootie_harness::broker_proc::broker_binary;
use scootie_harness::clock::Clock;
use scootie_harness::devices::Devices;
use scootie_harness::run::{
    record_json, record_text, run_scenario, write_records, Outcome, RunOpts, RunRecord,
};
use scootie_harness::scenario::{find, scenarios, Fail, Hw, Layer};
use scootie_harness::trace::{Trace, TraceEvent};

fn base_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("scootie-harness-test-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn opts(tag: &str) -> RunOpts {
    RunOpts {
        base_dir: base_dir(tag),
        broker_bin: None,
    }
}

fn require_broker() {
    broker_binary(None).expect(
        "scootie-broker binary must be built: run `cargo build --workspace` \
         (or `cargo test --workspace`)",
    );
}

// ---------------------------------------------------------------- H1: clock/device

#[test]
fn virtual_clock_is_exact_and_never_sleeps() {
    let clock = Clock::virtual_clock();
    assert_eq!(clock.now_ms(), 0);
    let t0 = std::time::Instant::now();
    clock.advance(90 * 60 * 1000); // 90 virtual minutes
    assert_eq!(clock.now_ms(), 5_400_000);
    assert!(
        t0.elapsed().as_millis() < 100,
        "advancing the virtual clock must not sleep on wall time"
    );
}

#[test]
fn devices_record_in_virtual_time_and_verify_expectations() {
    let clock = Clock::virtual_clock();
    let d = Devices::scripted(clock.clone());
    d.inject("gpio:kickstand", "up");
    assert_eq!(d.input("gpio:kickstand").as_deref(), Some("up"));
    assert_eq!(d.input("gpio:nonexistent"), None);

    d.expect("gpio:seatbox_lock", "pulse");
    d.expect("gpio:engine_power", "on");
    assert_eq!(
        d.verify().unwrap_err().len(),
        2,
        "nothing has been recorded yet"
    );

    // Declaration order is the contract: an action performed out of order leaves
    // the expectation unmet.
    d.record("gpio:engine_power", "on");
    assert_eq!(d.verify().unwrap_err().len(), 1);

    // Performed in order, stamped from virtual time.
    let d2 = Devices::scripted(clock.clone());
    d2.expect("gpio:seatbox_lock", "pulse");
    d2.expect("gpio:engine_power", "on");
    clock.advance(200);
    let at = d2.record("gpio:seatbox_lock", "pulse");
    assert_eq!(at, 200, "hardware action must be stamped from virtual time");
    d2.record("gpio:engine_power", "on");
    assert!(d2.verify().is_ok());
    assert_eq!(
        d2.last("gpio:seatbox_lock").map(|a| a.value),
        Some("pulse".to_string())
    );
}

// ---------------------------------------------------------------------- H1: trace

#[test]
fn trace_lines_round_trip() {
    let mut t = Trace::new();
    t.state_set("settings", "alarm.enabled", "true");
    t.publish("settings", "alarm.enabled");
    t.push(TraceEvent::QueuePush {
        queue: "scooter:state".into(),
        payload: "unlock".into(),
    });
    let text = t.to_text();
    assert_eq!(Trace::parse_lines(&text).unwrap(), t);
}

// ------------------------------------------------------------ H2: real process runs

#[test]
fn corpus_scenarios_all_pass() {
    require_broker();
    let opts = opts("corpus");
    let corpus: Vec<_> = scenarios().iter().filter(|s| s.corpus).collect();
    assert!(
        !corpus.is_empty(),
        "the executable corpus must not be empty"
    );
    for sc in corpus {
        let rec = run_scenario(sc, &opts);
        assert!(
            rec.result.is_passed(),
            "{} did not pass: {} — {}",
            sc.id,
            rec.result.as_str(),
            record_json(&rec)
        );
    }
}

#[test]
fn cli_unlock_reaches_the_unlocked_state() {
    require_broker();
    let sc = find("cli-owner-unlock").expect("cli-owner-unlock registered");
    let rec = run_scenario(sc, &opts("cli-unlock"));
    assert!(
        rec.result.is_passed(),
        "cli-owner-unlock did not pass: {} — {}",
        rec.result.as_str(),
        record_json(&rec)
    );
}

#[test]
fn deliberately_failing_scenario_is_reported_not_passed() {
    require_broker();
    let sc = find("selftest-deliberate-fail").expect("selftest-deliberate-fail registered");
    let rec = run_scenario(sc, &opts("fail"));
    match &rec.result {
        Outcome::Failed(msg) => assert!(
            msg.contains("DELIBERATE FAILURE"),
            "the violation must name itself: {msg}"
        ),
        other => panic!("a violated expectation must fail, got {other:?}"),
    }
    assert_eq!(rec.result.as_str(), "failed");
    assert!(record_json(&rec).contains("\"result\":\"failed\""));
}

#[test]
fn scenario_advancing_virtual_time_does_not_sleep_on_wall_time() {
    require_broker();
    let sc = find("selftest-devices-clock").expect("selftest-devices-clock registered");
    let rec = run_scenario(sc, &opts("clock"));
    assert!(
        rec.result.is_passed(),
        "selftest-devices-clock failed: {}",
        rec.result.as_str()
    );
    // The scenario advanced 1700 ms of virtual time; the wall-clock run must be
    // far below that, proving no sleep happened.
    assert!(
        rec.duration_ms < 1000,
        "scenario took {}ms wall time — a wall-clock sleep leaked in",
        rec.duration_ms
    );
}

// ------------------------------------------------------------------- records

#[test]
fn run_record_formats_text_and_json() {
    require_broker();
    let sc = find("settings-factory-reset").expect("settings-factory-reset registered");
    let rec = run_scenario(sc, &opts("record"));
    let json = record_json(&rec);
    assert!(
        json.contains("\"scenario\":\"settings-factory-reset\""),
        "{json}"
    );
    assert!(json.contains("\"result\":\"passed\""), "{json}");
    assert!(record_text(&rec).contains("scenario settings-factory-reset"));
}

// ------------------------------------------------------------------- registry shape

#[test]
fn registry_ids_are_unique_and_layered() {
    let ids: Vec<&str> = scenarios().iter().map(|s| s.id).collect();
    let mut sorted = ids.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(
        sorted.len(),
        ids.len(),
        "duplicate scenario id in the registry"
    );
    for s in scenarios() {
        assert!(matches!(s.layer, Layer::H1 | Layer::H2 | Layer::H3));
        assert!(matches!(s.hw, Hw::N | Hw::P | Hw::Y));
        assert!(!s.title.is_empty());
    }
    // The harness self-test is not a scooter scenario id.
    assert!(find("selftest-devices-clock").is_some());
    assert!(!find("selftest-devices-clock").unwrap().corpus);
    assert!(find("nonexistent-scenario").is_none());
}

/// The `Fail` type carries a message and is not a panic, so the runner can
/// report a violated expectation as a record instead of an abort.
#[test]
fn fail_plumbing_carries_the_message() {
    let f = Fail::new("boom");
    assert_eq!(f.to_string(), "boom");
}

// ---------------------------------------------------------- record-file writing

/// `--record <path>` into a directory that does not exist yet must work: the
/// parent directory is created, not reported as a write failure.
#[test]
fn write_records_creates_a_missing_parent_directory() {
    let target = base_dir("record-missing-parent")
        .join("absent")
        .join("deeper")
        .join("records.jsonl");
    assert!(
        !target.parent().unwrap().exists(),
        "precondition: the parent directory must be absent"
    );

    let rec = RunRecord {
        scenario: "settings-seed-barrier".into(),
        title: "a record".into(),
        layer: Layer::H2,
        hw: Hw::N,
        result: Outcome::Passed,
        steps: Vec::new(),
        trace: Trace::new(),
        duration_ms: 0,
    };
    write_records(&target, &[rec]).expect("recording into a missing directory must succeed");

    let text = std::fs::read_to_string(&target).expect("record file must exist");
    assert!(
        text.contains("\"scenario\":\"settings-seed-barrier\""),
        "{text}"
    );
    assert!(text.ends_with('\n'), "each record is one line: {text:?}");
}
