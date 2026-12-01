use super::*;
use serde_json::Value;
use std::error::Error as _;
use std::sync::atomic::{AtomicU64, Ordering};

struct TestDir(PathBuf);

impl TestDir {
    fn new(tag: &str) -> TestDir {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "scootie-dbcstate-{}-{}-{}",
            tag,
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        TestDir(dir)
    }

    fn path(&self) -> PathBuf {
        self.0.join("dbc-activation-attempt")
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn attempt() -> ActivationAttempt {
    ActivationAttempt::new("dbc-1.2.3.swu", "boot-aaa")
}

#[test]
fn activation_attempt_round_trip() {
    let dir = TestDir::new("round-trip");
    let path = dir.path();
    assert_eq!(
        default_path("dbc"),
        PathBuf::from("/data/ota/dbc-activation-attempt")
    );

    // The parent directory is created by `save`.
    save(&path, &attempt()).unwrap();
    assert_eq!(load(&path).unwrap(), Some(attempt()));

    // Check the on-disk JSON schema.
    let raw: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(raw["artifact"], Value::String("dbc-1.2.3.swu".into()));
    assert_eq!(raw["boot_id"], Value::String("boot-aaa".into()));

    // Incomplete attempts are refused before touching the disk.
    let bad = ActivationAttempt::new("dbc-1.2.3.swu", "");
    let err = save(&path, &bad).unwrap_err();
    assert!(matches!(err, Error::RefusedIncomplete));
    assert_eq!(
        err.to_string(),
        "refusing to save an incomplete activation attempt"
    );
    assert_eq!(load(&path).unwrap(), Some(attempt()));
}

#[test]
fn activation_attempt_missing_is_none() {
    let dir = TestDir::new("missing");
    assert_eq!(load(&dir.path()).unwrap(), None);
}

#[test]
fn activation_attempt_corrupt_is_error() {
    let dir = TestDir::new("corrupt");
    fs::create_dir_all(&dir.0).unwrap();
    let path = dir.path();

    fs::write(&path, b"not json").unwrap();
    let err = load(&path).unwrap_err();
    assert!(matches!(err, Error::Decode(_)));
    assert!(err
        .to_string()
        .starts_with("decode DBC activation attempt:"));
    assert!(err.source().is_some());

    // Valid JSON, wrong shape or missing/empty fields: never an empty record.
    for body in [
        &b"[]"[..],
        &b"{}"[..],
        &br#"{"artifact":"a"}"#[..],
        &br#"{"artifact":"a","boot_id":""}"#[..],
        &br#"{"artifact":7,"boot_id":"b"}"#[..],
    ] {
        fs::write(&path, body).unwrap();
        let err = load(&path).unwrap_err();
        assert!(matches!(err, Error::Incomplete), "{body:?}");
        assert_eq!(err.to_string(), "incomplete DBC activation attempt");
        assert!(err.source().is_none());
    }

    // A real I/O failure is reported, not folded into "no record".
    clear(&path).unwrap();
    fs::create_dir(&path).unwrap();
    let err = load(&path).unwrap_err();
    assert!(matches!(err, Error::Io(_)));
    assert!(err.to_string().starts_with("DBC activation attempt I/O:"));
    assert!(err.source().is_some());
}

#[test]
fn activation_attempt_clear_missing_ok() {
    let dir = TestDir::new("clear");
    let path = dir.path();
    clear(&path).unwrap();

    save(&path, &attempt()).unwrap();
    clear(&path).unwrap();
    assert_eq!(load(&path).unwrap(), None);

    // A path that is not a removable file is an honest error.
    fs::create_dir(&path).unwrap();
    fs::write(path.join("child"), b"x").unwrap();
    assert!(matches!(clear(&path), Err(Error::Io(_))));
}

#[test]
fn activation_attempt_atomic_replace() {
    let dir = TestDir::new("atomic");
    let path = dir.path();
    save(&path, &attempt()).unwrap();

    let next = ActivationAttempt::new("dbc-1.2.4.swu", "boot-bbb");
    save(&path, &next).unwrap();
    assert_eq!(load(&path).unwrap(), Some(next));

    // Exactly one file: the target, with the new contents; no temp leftovers.
    let names: Vec<String> = fs::read_dir(&dir.0)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["dbc-activation-attempt".to_string()]);
    let raw = fs::read_to_string(&path).unwrap();
    assert!(!raw.contains("dbc-1.2.3.swu"), "{raw}");

    // A failed rename (target is a directory) must not leave a temp file.
    let blocker = dir.0.join("blocked");
    fs::create_dir(&blocker).unwrap();
    assert!(matches!(save(&blocker, &attempt()), Err(Error::Io(_))));
    let leftovers: Vec<String> = fs::read_dir(&dir.0)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".dbc-activation-"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}
