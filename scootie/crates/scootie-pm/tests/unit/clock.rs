use super::*;

#[test]
fn build_seed_survives_a_missing_or_invalid_saved_clock() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("etc")).expect("etc");
    std::fs::create_dir_all(root.join("data/scootie")).expect("data");
    std::fs::write(root.join("etc/build-timestamp"), "1700000000\n").expect("build");
    assert_eq!(load_floor(root), Some(1_700_000_000_000));
    for invalid in ["", "not a time", "0", "-5", "9223372036854775807"] {
        std::fs::write(root.join("data/scootie/hwclock"), invalid).expect("saved");
        assert_eq!(load_floor(root), Some(1_700_000_000_000), "{invalid:?}");
    }
    std::fs::remove_file(root.join("etc/build-timestamp")).expect("remove");
    assert_eq!(load_floor(root), None);
}

#[test]
fn saved_synthetic_clock_is_a_floor_but_not_sync_evidence() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("etc")).expect("etc");
    std::fs::create_dir_all(root.join("data/scootie")).expect("data");
    let build = root.join("etc/build-timestamp");
    let saved = root.join("data/scootie/hwclock");
    std::fs::write(&build, "1700000000\n").expect("build");
    std::fs::write(&saved, "1800000000\n").expect("saved");

    let floor = load_floor(root);
    let now = 1_800_000_000_000;
    assert_eq!(floor, Some(now));
    assert!(clock_plausible(now, floor));
    assert!(!time_sync_evidence(now, floor, false, false));
    assert!(!ClockGuard::new().valid(now, 10_000));
    assert!(!time_sync_evidence(now - 1, floor, true, true));
    assert!(time_sync_evidence(now, floor, true, false));
    assert!(time_sync_evidence(now, floor, false, true));

    // An image update must not regress to an older saved clock.
    std::fs::write(&build, "1900000000\n").expect("new build");
    assert_eq!(load_floor(root), Some(1_900_000_000_000));
    std::fs::remove_file(&build).expect("remove build");
    assert_eq!(load_floor(root), Some(now));

    // Corruption must not manufacture a trusted timestamp or overflow.
    for invalid in ["", "invalid", "0", "-1", "9223372036854775807"] {
        std::fs::write(&saved, invalid).expect("invalid saved clock");
        assert_eq!(load_floor(root), None, "{invalid:?}");
    }
}

#[test]
fn ntp_evidence_rejects_local_pseudo_reference() {
    let normal = |refid: &str| format!("Reference ID    : {refid}\nLeap status     : Normal\n");
    // chronyd's own local stratum / manual mode.
    assert!(!ntp_synced(&normal("7F7F0101")));
    assert!(!ntp_synced(&normal("127.127.1.1")));
    assert!(!ntp_synced(&normal("127.0.0.1")));
    assert!(!ntp_synced(&normal("0.0.0.0")));
    assert!(!ntp_synced(&normal("00000000")));
    assert!(!ntp_synced(&normal("")));
    // A real reference, but the leap status says the clock is not trusted.
    assert!(!ntp_synced(
        "Reference ID    : C0A80001 (ntp.example)\nLeap status     : Not synchronised\n"
    ));
    assert!(ntp_synced(&normal("C0A80001")));
    assert!(ntp_synced(&normal("192.168.0.1")));
    // A bare hostname is not an IP address and counts as real.
    assert!(ntp_synced(&normal("ntp.example")));

    let (refid, leap) = parse_chrony_tracking(&normal("10.0.0.1 (ntp.example)"));
    assert_eq!((refid.as_str(), leap.as_str()), ("10.0.0.1", "Normal"));
}

#[test]
fn guard_rejects_wall_that_lags_boottime() {
    let mut guard = ClockGuard::new();
    assert!(
        !guard.valid(1_000_000, 10_000),
        "an unmarked guard is invalid"
    );
    guard.mark(1_000_000, 10_000);
    assert!(guard.valid(1_000_000, 10_000));
    // A 60 s frozen wall is inside the 120 s slack.
    assert!(guard.valid(1_000_000, 70_000));
    // A 10 min frozen wall is not.
    assert!(!guard.valid(1_000_000, 610_000));
    assert!(guard.valid(1_600_000, 610_000));
    // Exactly the slack short is accepted; one millisecond more is not.
    assert!(guard.valid(1_480_000, 610_000));
    assert!(!guard.valid(1_479_999, 610_000));
}

#[test]
fn evidence_requires_plausibility_and_a_real_source() {
    assert!(!time_sync_evidence(5_000, None, false, false));
    assert!(time_sync_evidence(5_000, None, true, false));
    assert!(time_sync_evidence(5_000, None, false, true));
    assert!(!time_sync_evidence(999, Some(1_000), true, true));
    assert!(time_sync_evidence(1_000, Some(1_000), false, true));
    assert!(clock_plausible(0, None));
}

#[test]
fn system_wall_is_real_unix_time_not_uptime() {
    let ms = system_wall_ms().expect("the host clock is past the Unix epoch");
    // 2020-01-01T00:00:00Z. An uptime-derived reading is orders of
    // magnitude smaller, so this pins the source to CLOCK_REALTIME.
    assert!(ms >= 1_600_000_000_000, "wall {ms} is not a plausible date");
}

#[test]
fn injected_sources_drive_boot_and_ntp() {
    let src = ClockSources::injected(
        PathBuf::from("/nonexistent"),
        || Some(4_200),
        || Some("Leap status     : Normal\nReference ID    : C0A80001\n".to_string()),
    );
    assert_eq!(src.boot_elapsed_ms(), Some(4_200));
    assert!(ntp_synced(&src.chrony_tracking().expect("tracking")));
    assert_eq!(src.root(), Path::new("/nonexistent"));
}

#[test]
fn production_probes_never_panic_and_boottime_ignores_the_root() {
    let dir = tempfile::tempdir().expect("tempdir");
    let src = ClockSources::production(dir.path().to_path_buf());
    // Boot time is a system clock reading, not a file under the fake root.
    assert!(
        src.boot_elapsed_ms().is_some(),
        "CLOCK_BOOTTIME unavailable"
    );
    // A missing binary is evidence `false`, not a panic.
    let _ = src.chrony_tracking();
    assert_eq!(load_floor(dir.path()), None);
}

#[test]
fn parsers_reject_bad_shapes_and_accept_unknown_refids() {
    // A dotted token that is not four octets is not an IP: treated as real.
    assert!(!is_pseudo_ref_id("1.2.3.4.5"));
    assert!(!is_pseudo_ref_id("127.0.0.999"));
    // A hex token too long for a 32-bit refid is a hostname, not an IP.
    assert!(!is_pseudo_ref_id("DEADBEEF00"));
    // Colonless and unknown key lines are skipped, known keys survive.
    let (refid, leap) = parse_chrony_tracking(
            "no colon here\nStratum         : 3\nReference ID    : 10.1.2.3\nLeap status     : Normal\n",
        );
    assert_eq!((refid.as_str(), leap.as_str()), ("10.1.2.3", "Normal"));
}

/// `/proc/uptime`'s first field and `CLOCK_BOOTTIME` are the same clock, so the
/// libc reading must agree with `/proc/uptime`.
#[test]
fn boot_elapsed_agrees_with_proc_uptime() {
    let text = std::fs::read_to_string("/proc/uptime").expect("/proc/uptime");
    let proc_ms: f64 = text
        .split_whitespace()
        .next()
        .expect("first field")
        .parse()
        .expect("seconds");
    let ms = boot_elapsed_ms().expect("CLOCK_BOOTTIME is available");
    // Read microseconds apart, and /proc/uptime has centisecond resolution:
    // 1 s absorbs ordering and rounding, nothing more.
    assert!(
        (ms as f64 - proc_ms * 1000.0).abs() < 1_000.0,
        "{ms} ms vs {proc_ms} s"
    );
    // And it keeps advancing.
    assert!(boot_elapsed_ms().expect("CLOCK_BOOTTIME") >= ms);
}

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write script");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    path
}

#[test]
fn tracking_probe_handles_success_failure_and_timeout() {
    let _guard = crate::TEST_SCRIPT_EXEC_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().expect("tempdir");
    let ok = script(
        dir.path(),
        "ok.sh",
        "printf 'Reference ID    : C0A80001\\nLeap status     : Normal\\n'",
    );
    let out = run_tracking_cmd(ok.to_str().expect("path")).expect("success");
    assert!(ntp_synced(&out));

    let bad = script(dir.path(), "bad.sh", "exit 3");
    assert_eq!(run_tracking_cmd(bad.to_str().expect("path")), None);

    let slow = script(dir.path(), "slow.sh", "sleep 5");
    let started = std::time::Instant::now();
    assert_eq!(run_tracking_cmd(slow.to_str().expect("path")), None);
    // The child was killed at the 2 s deadline rather than waited out.
    assert!(started.elapsed() < CHRONYC_TIMEOUT + std::time::Duration::from_secs(3));

    let err = run_tracking_with("/nonexistent/scootie-chronyc", Duration::from_millis(100))
        .expect_err("missing binary must error");
    assert!(err.contains("spawning"), "unexpected error: {err}");
}

#[test]
fn chrony_is_pseudo_ref_id_rejects_lowercase_and_short_hex_pseudo_refs() {
    for pseudo in [
        "",
        "   ",
        "127.0.0.1",
        "127.127.1.1",
        "0.0.0.0",
        "7F7F0101",
        "7f7f0101",
        "7f000001",
        "7F000001",
        "00000000",
        "0",
    ] {
        assert!(
            is_pseudo_ref_id(pseudo),
            "expected {pseudo:?} to be rejected as pseudo ref id"
        );
    }
    for real in [
        "C0A80001",
        "c0a80001",
        "192.168.0.1",
        "10.0.0.1",
        "ntp.example",
    ] {
        assert!(
            !is_pseudo_ref_id(real),
            "expected {real:?} to be accepted as real ref id"
        );
    }
}

#[test]
fn async_chrony_probe_runs_off_thread_and_invokes_wake() {
    let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let woken_cb = Arc::clone(&woken);
    let sources = ClockSources::injected_async(
        PathBuf::from("/"),
        || Some(1_000),
        || {
            std::thread::sleep(Duration::from_millis(20));
            Some("Reference ID    : C0A80001\nLeap status     : Normal\n".to_string())
        },
        Arc::new(move || woken_cb.store(true, std::sync::atomic::Ordering::SeqCst)),
    );
    assert!(sources.is_async_chrony());
    let t0 = Instant::now();
    sources.trigger_chrony();
    assert!(
        t0.elapsed() < Duration::from_millis(15),
        "trigger_chrony must not block caller"
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    while !woken.load(std::sync::atomic::Ordering::SeqCst) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(woken.load(std::sync::atomic::Ordering::SeqCst));
    let out = sources
        .take_chrony_result()
        .expect("result populated")
        .expect("chrony string");
    assert!(ntp_synced(&out));
}
