use super::*;

fn temp_store(tag: &str) -> Store {
    let dir = std::env::temp_dir().join(format!("scootie-commitgate-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    Store::at(
        dir.join("commit-gate-mdb.json"),
        dir.join("commit-gate-quarantine-mdb.json"),
    )
}

fn marker(artifact: &str) -> Marker {
    Marker {
        artifact: artifact.to_string(),
        pending_version: "1.2.4".into(),
        boot_id: "boot-a".into(),
        first_seen_ms: 5,
        verdict: VERDICT_WAITING.into(),
        ..Default::default()
    }
}

#[test]
fn store_round_trips_the_marker_and_is_atomic() {
    let store = temp_store("roundtrip");
    assert_eq!(store.load().unwrap(), None);
    let mut m = marker("release-1.2.4");
    m.waiting_ms = 15_000;
    m.probes.insert("uptime".into(), true);
    store.save(&m).unwrap();
    assert_eq!(store.load().unwrap(), Some(m.clone()));
    // The temporary document is renamed away, never left behind.
    let dir = store.marker_path().parent().unwrap();
    let leftovers = fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .count();
    assert_eq!(leftovers, 0);
    store.clear().unwrap();
    assert_eq!(store.load().unwrap(), None);
    store.clear().unwrap();
}

#[test]
fn store_rejects_incomplete_and_corrupt_documents() {
    let store = temp_store("corrupt");
    assert!(matches!(
        store.save(&Marker::default()),
        Err(Error::RefusedIncomplete)
    ));
    fs::create_dir_all(store.marker_path().parent().unwrap()).unwrap();
    fs::write(store.marker_path(), b"{not json").unwrap();
    assert!(matches!(store.load(), Err(Error::Decode(_))));
    fs::write(store.marker_path(), br#"{"artifact":"x"}"#).unwrap();
    assert!(matches!(store.load(), Err(Error::Incomplete)));
    fs::write(store.marker_path(), br#"["x","1","boot"]"#).unwrap();
    assert!(matches!(store.load(), Err(Error::Incomplete)));
    fs::write(
        store.marker_path(),
        br#"{"artifact":"x","boot_id":"boot","rollback_attempted":"yes"}"#,
    )
    .unwrap();
    assert!(matches!(store.load(), Err(Error::Decode(_))));
}

/// Every document failure has an honest, distinct message and expected paths.
#[test]
fn store_errors_and_paths_are_honest() {
    let store = Store::new("mdb");
    assert!(store.marker_path().ends_with("commit-gate-mdb.json"));
    assert!(store
        .quarantine_path()
        .ends_with("commit-gate-quarantine-mdb.json"));

    let io = Error::Io(io::Error::new(io::ErrorKind::PermissionDenied, "denied"));
    assert!(io.to_string().contains("denied"));
    assert!(std::error::Error::source(&io).is_some());
    assert!(Error::RefusedIncomplete
        .to_string()
        .contains("refusing to save"));
    assert!(Error::Incomplete.to_string().contains("incomplete"));
    assert!(std::error::Error::source(&Error::Incomplete).is_none());
    let decode = Error::Decode(serde_json::from_slice::<Value>(b"{").expect_err("invalid json"));
    assert!(decode.to_string().contains("decode"));
    assert!(std::error::Error::source(&decode).is_some());

    // A directory where a document belongs is an I/O error, not "missing".
    let dir = std::env::temp_dir().join(format!("scootie-commitgate-dir-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let at_dir = Store::at(&dir, &dir);
    assert!(matches!(at_dir.load(), Err(Error::Io(_))));
    assert!(matches!(at_dir.list(), Err(Error::Io(_))));
    assert!(matches!(at_dir.clear(), Err(Error::Io(_))));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn quarantine_is_a_set_and_prunes_by_predicate() {
    let store = temp_store("quarantine");
    assert_eq!(store.list().unwrap(), Vec::<String>::new());
    store.add_quarantine("release-1.2.4").unwrap();
    store.add_quarantine("release-1.2.4").unwrap();
    store.add_quarantine("release-1.2.5").unwrap();
    assert_eq!(
        store.list().unwrap(),
        vec!["release-1.2.4", "release-1.2.5"]
    );
    assert!(store.quarantined("release-1.2.5").unwrap());
    assert!(!store.quarantined("release-1.2.6").unwrap());
    // Drop only the entry at or below the running version.
    store
        .prune_quarantine(|artifact| artifact != "release-1.2.4")
        .unwrap();
    assert_eq!(store.list().unwrap(), vec!["release-1.2.5"]);
    store.prune_quarantine(|_| false).unwrap();
    assert_eq!(store.list().unwrap(), Vec::<String>::new());
    assert!(matches!(
        store.add_quarantine(""),
        Err(Error::RefusedIncomplete)
    ));
}
