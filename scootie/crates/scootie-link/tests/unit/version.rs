use super::*;
use std::path::Path;

fn temp_root(tag: &str) -> PathBuf {
    let root =
        std::env::temp_dir().join(format!("scootie-link-version-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn paths(root: &Path) -> Paths {
    Paths::new(None, root.to_path_buf())
}

fn write(root: &Path, rel: &str, body: &str) {
    let p = root.join(rel.trim_start_matches('/'));
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(p, body).unwrap();
}

fn os_release(root: &Path) {
    write(
        root,
        "/etc/os-release",
        "ID=scootie\nVERSION_ID=\"2026.10\"\n",
    );
}

fn field(fields: &[(String, Val)], key: &str) -> Option<String> {
    fields.iter().find(|(k, _)| k == key).map(|(_, v)| match v {
        Val::Text(s) => s.clone(),
        other => panic!("{key} is not text: {other:?}"),
    })
}

#[test]
fn os_release_keys_are_lowercased_and_quotes_stripped() {
    let text = "\
# a comment
ID=scootie
VERSION_ID=\"2026.10\"
PRETTY_NAME=\"scootie 1\"

NOT_A_FIELD
";
    assert_eq!(
        parse_os_release(text),
        vec![
            ("id".to_string(), "scootie".to_string()),
            ("version_id".to_string(), "2026.10".to_string()),
            ("pretty_name".to_string(), "scootie 1".to_string()),
        ]
    );
}

#[test]
fn the_board_picks_its_own_registry_key() {
    let v = Version {
        role: Role::Dbc,
        socket: PathBuf::from("/run/scootie/bus.sock"),
        paths: paths(Path::new("/")),
    };
    assert_eq!(v.key(), StateKey::VersionDbc);
    assert_eq!(scootie_bus::state_key_wire(v.key()), "version:dbc");
    let v = Version {
        role: Role::Mdb,
        ..v
    };
    assert_eq!(scootie_bus::state_key_wire(v.key()), "version:mdb");
}

#[test]
fn kernel_check_ok_when_the_module_tree_matches() {
    let root = temp_root("kernel-ok");
    write(&root, "/proc/sys/kernel/osrelease", "6.6.1-scootie\n");
    std::fs::create_dir_all(root.join("lib/modules/6.6.1-scootie")).unwrap();
    let fields = check_kernel(&paths(&root), &kernel_release(&paths(&root)));
    let get = |k: &str| fields.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    assert_eq!(get("kernel_release").as_deref(), Some("6.6.1-scootie"));
    assert_eq!(get("kernel_modules").as_deref(), Some("ok"));
    assert_eq!(get("kernel_check").as_deref(), Some("ok"));
    assert_eq!(get("kernel_check_detail").as_deref(), Some(""));
}

#[test]
fn missing_modules_is_skew_with_a_module_only_detail() {
    let root = temp_root("kernel-skew");
    write(&root, "/proc/sys/kernel/osrelease", "6.6.1-scootie\n");
    let fields = check_kernel(&paths(&root), &kernel_release(&paths(&root)));
    let get = |k: &str| fields.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    assert_eq!(get("kernel_modules").as_deref(), Some("missing"));
    assert_eq!(get("kernel_check").as_deref(), Some("skew"));
    assert_eq!(
        get("kernel_check_detail").as_deref(),
        Some("no /lib/modules/6.6.1-scootie: drivers that are not built in cannot load")
    );
}

#[test]
fn no_release_is_unknown_and_has_no_detail() {
    let root = temp_root("kernel-unknown");
    let fields = check_kernel(&paths(&root), &kernel_release(&paths(&root)));
    let get = |k: &str| fields.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    assert_eq!(get("kernel_release").as_deref(), Some(""));
    assert_eq!(get("kernel_modules").as_deref(), Some("unknown"));
    assert_eq!(get("kernel_check").as_deref(), Some("unknown"));
    assert_eq!(get("kernel_check_detail").as_deref(), Some(""));
}

#[test]
fn the_published_map_has_kernel_fields_but_no_boot_image() {
    let root = temp_root("map-no-boot-image");
    os_release(&root);
    write(&root, "/proc/sys/kernel/osrelease", "6.6.1-scootie\n");
    std::fs::create_dir_all(root.join("lib/modules/6.6.1-scootie")).unwrap();
    let fields = field_map(&paths(&root)).unwrap();
    assert_eq!(field(&fields, "id").as_deref(), Some("scootie"));
    assert_eq!(
        field(&fields, "kernel_release").as_deref(),
        Some("6.6.1-scootie")
    );
    assert_eq!(field(&fields, "kernel_check").as_deref(), Some("ok"));
    assert!(field(&fields, "kernel_boot_image").is_none());
}

#[test]
fn nvmem_words_are_reversed_and_form_the_serial() {
    let root = temp_root("nvmem");
    let mut fuse = vec![0u8; 12];
    fuse[4..8].copy_from_slice(&[0x11, 0x22, 0x33, 0x44]);
    fuse[8..12].copy_from_slice(&[0xaa, 0xbb, 0xcc, 0xdd]);
    let p = root.join(NVMEM.trim_start_matches('/'));
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, fuse).unwrap();

    let fields = serial_fields(&paths(&root));
    let get = |k: &str| fields.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    assert_eq!(
        get("serial_number_real").as_deref(),
        Some("ddccbbaa44332211")
    );
    let sum = 0x4433_2211u64 + 0xddcc_bbaau64;
    assert_eq!(
        get("serial_number").as_deref(),
        Some(sum.to_string().as_str())
    );
}

#[test]
fn otp_sysfs_is_the_fallback_when_nvmem_is_absent() {
    let root = temp_root("otp-fallback");
    write(&root, OTP_CFG0, "0xDEADBEEF\n");
    write(&root, OTP_CFG1, "0x00001234\n");
    let fields = serial_fields(&paths(&root));
    let get = |k: &str| fields.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    assert_eq!(
        get("serial_number_real").as_deref(),
        Some("00001234deadbeef")
    );
    let sum = 0xdead_beefu64 + 0x1234u64;
    assert_eq!(
        get("serial_number").as_deref(),
        Some(sum.to_string().as_str())
    );
}

#[test]
fn absent_otp_omits_both_serial_fields_but_not_the_rest() {
    let root = temp_root("otp-absent");
    os_release(&root);
    write(&root, "/proc/sys/kernel/osrelease", "6.6.1-scootie\n");
    let fields = field_map(&paths(&root)).unwrap();
    assert!(field(&fields, "serial_number").is_none());
    assert!(field(&fields, "serial_number_real").is_none());
    assert_eq!(field(&fields, "id").as_deref(), Some("scootie"));
    assert_eq!(field(&fields, "kernel_check").as_deref(), Some("skew"));
}

#[test]
fn a_missing_os_release_is_the_single_fatal_case() {
    let root = temp_root("no-os-release");
    write(&root, "/proc/sys/kernel/osrelease", "6.6.1-scootie\n");
    assert!(field_map(&paths(&root)).is_err());
}

// ---------------------------------------------------------------- retry policy

fn bump(counter: &std::sync::atomic::AtomicUsize) -> usize {
    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
}

#[test]
fn a_transient_failure_is_retried_until_the_attempt_succeeds() {
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = std::sync::Arc::clone(&attempts);
    let policy = AttemptPolicy {
        attempts: 3,
        delays: &[Duration::ZERO, Duration::ZERO, Duration::ZERO],
        deadline: Duration::from_secs(2),
    };
    let out = retry(&policy, move || {
        let n = bump(&counter);
        if n < 3 {
            Err(AttemptError::Transient(format!("connect {n} refused")))
        } else {
            Ok(n)
        }
    });
    assert_eq!(out, Ok(3));
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);
}

#[test]
fn a_permanent_failure_is_not_retried() {
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = std::sync::Arc::clone(&attempts);
    let policy = AttemptPolicy {
        attempts: 3,
        delays: &[Duration::ZERO, Duration::ZERO, Duration::ZERO],
        deadline: Duration::from_secs(2),
    };
    let out: Result<(), _> = retry(&policy, move || {
        bump(&counter);
        Err(AttemptError::Permanent("os-release unreadable".into()))
    });
    assert!(matches!(out, Err(AttemptError::Permanent(_))));
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[test]
fn an_exhausted_policy_runs_exactly_its_attempt_count() {
    for (role, expected) in [(Role::Dbc, 3), (Role::Mdb, 1)] {
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&attempts);
        let mut policy = policy_for(role);
        policy.delays = &[]; // the cadence is covered by the policy test
        let out: Result<(), _> = retry(&policy, move || {
            bump(&counter);
            Err(AttemptError::Transient("broker absent".into()))
        });
        assert!(matches!(out, Err(AttemptError::Transient(_))));
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            expected,
            "{role:?}"
        );
    }
}

/// One policy's worst case: every attempt spends its full deadline and
/// every listed delay is slept. This directly checks the boot-hold budget
/// (≤ 10 s DBC, ≤ 2 s MDB) without relying on wall-clock timing.
fn worst_case(policy: &AttemptPolicy<'_>) -> Duration {
    policy.delays.iter().sum::<Duration>() + policy.deadline * policy.attempts as u32
}

#[test]
fn the_per_role_policies_stay_within_the_boot_hold_budget() {
    let dbc = policy_for(Role::Dbc);
    assert_eq!(dbc.attempts, 3);
    assert_eq!(
        dbc.delays,
        &[
            Duration::ZERO,
            Duration::from_secs(1),
            Duration::from_secs(2)
        ]
    );
    assert_eq!(dbc.deadline, Duration::from_secs(2));
    assert_eq!(worst_case(&dbc), Duration::from_secs(9));
    assert!(worst_case(&dbc) <= Duration::from_secs(10));

    let mdb = policy_for(Role::Mdb);
    assert_eq!(mdb.attempts, 1);
    assert_eq!(mdb.delays, &[Duration::ZERO]);
    assert_eq!(mdb.deadline, Duration::from_secs(2));
    assert_eq!(worst_case(&mdb), Duration::from_secs(2));
    assert!(worst_case(&mdb) <= Duration::from_secs(2));
}

/// A broker that accepts and reads but never writes would hold
/// `Client::state_push` forever; the per-attempt deadline abandons the
/// worker instead. The accept count proves one attempt per policy slot and
/// the wall clock proves the caller was not left waiting on the worker.
///
/// The deadline is compressed (50 ms) so the suite stays fast; the wall
/// bound is the boot-hold budget (≤ 10 s DBC, ≤ 2 s MDB), which the
/// policy test verifies for the real cadence.
#[test]
fn a_stalled_broker_is_abandoned_within_the_boot_hold_budget() {
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    for (role, attempts, budget) in [
        (Role::Dbc, 3usize, Duration::from_secs(10)),
        (Role::Mdb, 1usize, Duration::from_secs(2)),
    ] {
        let root = temp_root(&format!("stalled-{}", role.as_str()));
        os_release(&root);
        let sock = root.join("stalled.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&accepted);
        std::thread::spawn(move || {
            // Hold every accepted stream: the connection stays open and
            // silent, exactly like a wedged broker.
            let mut held = Vec::new();
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                counter.fetch_add(1, Ordering::SeqCst);
                held.push(stream);
            }
        });

        let v = Version {
            role,
            socket: sock.clone(),
            paths: paths(&root),
        };
        let zero = [Duration::ZERO; 3];
        let policy = AttemptPolicy {
            attempts,
            delays: &zero[..attempts],
            deadline: Duration::from_millis(50),
        };
        let start = std::time::Instant::now();
        // A wedged/absent bus is a deferred publish, not a failed boot step:
        // the oneshot exits 0 and `manage` repairs the key at the start of its
        // next bus session.
        assert_eq!(v.run_with_policy(&policy), 0, "{role:?}");
        let elapsed = start.elapsed();
        assert!(
            elapsed <= budget,
            "{role:?} exceeded its boot-hold budget {budget:?}: {elapsed:?}"
        );
        assert!(
            elapsed >= Duration::from_millis(50) * attempts as u32,
            "{role:?} returned before its deadline elapsed: {elapsed:?}"
        );
        assert_eq!(accepted.load(Ordering::SeqCst), attempts, "{role:?}");
    }
}

#[test]
fn an_offline_bus_defers_the_publish_but_a_bad_os_release_still_fails() {
    let zero = [Duration::ZERO; 1];
    let policy = AttemptPolicy {
        attempts: 1,
        delays: &zero,
        deadline: Duration::from_millis(50),
    };

    // Nothing is listening at all (the DBC-before-the-peer case): the
    // connect error is Transient, so the boot step must exit 0 and let the
    // `default` bundle continue. `manage` republishes on its next session.
    let root = temp_root("offline-bus");
    os_release(&root);
    let v = Version {
        role: Role::Dbc,
        socket: root.join("absent.sock"),
        paths: paths(&root),
    };
    assert_eq!(
        v.run_with_policy(&policy),
        0,
        "offline bus must not fail the boot"
    );

    // A missing os-release never touched the bus: Permanent, exit 1.
    let root = temp_root("no-os-release");
    let v = Version {
        role: Role::Dbc,
        socket: root.join("absent.sock"),
        paths: paths(&root),
    };
    assert_eq!(
        v.run_with_policy(&policy),
        1,
        "unreadable os-release stays fatal"
    );
}

// ---------------------------------------------------- publish_if_changed

fn complete_fields() -> Vec<(String, Val)> {
    [
        ("id", "scootie"),
        ("version_id", "2026.10"),
        ("kernel_release", "6.6.1-scootie"),
        ("kernel_modules", "ok"),
        ("kernel_check", "ok"),
        // Intentionally empty when the check is `ok`.
        ("kernel_check_detail", ""),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), Val::Text(v.to_string())))
    .collect()
}

fn hash_of(fields: &[(String, Val)]) -> scootie_bus::broker::Hash {
    fields.iter().cloned().collect()
}

fn text_hash(pairs: &[(&str, &str)]) -> scootie_bus::broker::Hash {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), Val::Text(v.to_string())))
        .collect()
}

#[test]
fn an_absent_or_incomplete_key_needs_publishing() {
    let fresh = complete_fields();

    assert!(needs_publish(&hash_of(&[]), &fresh), "absent key");
    assert!(
        needs_publish(&text_hash(&[("id", "scootie")]), &fresh),
        "no version_id at all"
    );
    assert!(
        needs_publish(&text_hash(&[("version_id", "")]), &fresh),
        "empty version_id"
    );
    assert!(
        needs_publish(
            &text_hash(&[
                ("version_id", "2026.10"),
                ("kernel_check", "ok"),
                ("kernel_check_detail", ""),
            ]),
            &fresh
        ),
        "a version_id without kernel_release is incomplete"
    );
    assert!(
        needs_publish(
            &text_hash(&[
                ("version_id", "2026.10"),
                ("kernel_release", ""),
                ("kernel_check", "ok"),
            ]),
            &fresh
        ),
        "an empty kernel_release is incomplete"
    );
    assert!(
        needs_publish(
            &text_hash(&[
                ("version_id", "2026.10"),
                ("kernel_release", "6.6.1-scootie"),
            ]),
            &fresh
        ),
        "a version_id + kernel_release without kernel_check is incomplete"
    );
    assert!(
        needs_publish(
            &text_hash(&[
                ("version_id", "2026.10"),
                ("kernel_release", "6.6.1-scootie"),
                ("kernel_check", ""),
            ]),
            &fresh
        ),
        "an empty kernel_check is incomplete"
    );
}

#[test]
fn a_complete_key_with_a_different_version_id_needs_publishing() {
    let fresh = complete_fields();
    assert!(
        !needs_publish(&hash_of(&fresh), &fresh),
        "identical complete key"
    );

    let mut old = complete_fields();
    for (name, value) in &mut old {
        if name == "version_id" {
            *value = Val::Text("2026.09".into());
        }
    }
    assert!(
        needs_publish(&hash_of(&old), &fresh),
        "complete key from an older release"
    );

    let mut missing_field = complete_fields();
    missing_field.retain(|(name, _)| name != "kernel_check_detail");
    assert!(
        needs_publish(&hash_of(&missing_field), &fresh),
        "fresh field missing from the key"
    );
}
