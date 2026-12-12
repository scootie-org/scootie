use super::*;

/// A scratch directory that cleans itself up.
struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!(
            "scootie-installstate-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch dir");
        Scratch(dir)
    }

    fn store(&self, name: &str) -> Store {
        Store::at(self.0.join(name))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_missing_record_is_the_empty_state() {
    let dir = Scratch::new("missing");
    assert_eq!(dir.store("state.json").load().unwrap(), None);
    // An observation of nothing is NoUpdate, never a fabricated artifact.
    let observation = observation(None);
    assert_eq!(observation.phase, UpdatePhase::NoUpdate);
    assert!(observation.pending_artifact.is_empty());
}

#[test]
fn an_armed_install_is_inconsistent_until_it_completes() {
    let dir = Scratch::new("armed");
    let store = dir.store("state.json");
    store
        .arm("scootie-mdb-v1.2.3.swu", "v1.2.3", "v1.0.0")
        .unwrap();
    let record = store.load().unwrap().expect("record");
    assert!(record.armed);
    assert_eq!(record.pending_artifact, "scootie-mdb-v1.2.3.swu");
    assert_eq!(observation(Some(&record)).phase, UpdatePhase::Inconsistent);

    store.complete().unwrap();
    let record = store.load().unwrap().expect("record");
    assert!(!record.armed);
    let observation = observation(Some(&record));
    assert_eq!(observation.phase, UpdatePhase::NeedsCommit);
    assert_eq!(observation.pending_version, "v1.2.3");
}

#[test]
fn committing_moves_the_pending_identity_to_committed() {
    let dir = Scratch::new("commit");
    let store = dir.store("state.json");
    store.arm("a.swu", "v1", "v0").unwrap();
    store.complete().unwrap();
    store.commit().unwrap();
    let record = store.load().unwrap().expect("record");
    assert_eq!(record.committed_artifact, "a.swu");
    assert_eq!(record.committed_version, "v1");
    assert!(record.pending_artifact.is_empty());
    assert!(!record.armed);
    assert_eq!(observation(Some(&record)).phase, UpdatePhase::NoUpdate);
    // Nothing to commit twice.
    assert!(store.commit().is_err());
}

#[test]
fn aborting_forgets_only_the_pending_install() {
    let dir = Scratch::new("abort");
    let store = dir.store("state.json");
    store.arm("a.swu", "v1", "v0").unwrap();
    store.complete().unwrap();
    store.commit().unwrap();
    store.arm("b.swu", "v2", "v1").unwrap();
    store.abort().unwrap();
    let record = store.load().unwrap().expect("record");
    assert_eq!(record.committed_artifact, "a.swu");
    assert_eq!(record.committed_version, "v1");
    assert!(record.pending_artifact.is_empty());
    assert!(!record.armed);
    // Aborting the empty state is not an error.
    store.abort().unwrap();
    assert_eq!(
        observation(store.load().unwrap().as_ref()).phase,
        UpdatePhase::NoUpdate
    );
}

#[test]
fn a_corrupt_record_is_an_error_never_the_empty_state() {
    let dir = Scratch::new("corrupt");
    let store = dir.store("state.json");
    fs::write(dir.0.join("state.json"), b"{not json").expect("write");
    assert!(store.load().is_err());
    // An unreadable file must not be treated as "nothing pending".
    assert!(store.arm("a.swu", "v1", "v0").is_err());
}

#[test]
fn first_ota_arm_captures_running_version_as_committed_version() {
    let dir = Scratch::new("first-ota");
    let store = dir.store("state.json");
    store
        .arm("scootie-mdb-v2.0.0.swu", "v2.0.0", "v1.0.0")
        .unwrap();
    store.complete().unwrap();
    let record = store.load().unwrap().expect("record");
    assert_eq!(record.committed_version, "v1.0.0");
    assert_eq!(record.pending_version, "v2.0.0");
    let obs = observation(Some(&record));
    let state = crate::device::UpdateState::from_observation(&obs, "v1.0.0");
    assert!(
        state.needs_reboot(),
        "first OTA after flash must recognize committed running slot as needs_reboot"
    );
    // Subsequent OTAs from the matching committed slot preserve committed_artifact.
    store.commit().unwrap();
    store
        .arm("scootie-mdb-v3.0.0.swu", "v3.0.0", "v2.0.0")
        .unwrap();
    let record2 = store.load().unwrap().expect("record2");
    assert_eq!(record2.committed_version, "v2.0.0");
    assert_eq!(record2.committed_artifact, "scootie-mdb-v2.0.0.swu");

    // If the device was reflashed or switched slots out-of-band while settled,
    // arm() refreshes committed_version to the true running baseline and clears
    // the stale committed_artifact so rollback recognizes the running slot.
    store.abort().unwrap();
    store
        .arm("scootie-mdb-v3.0.0.swu", "v3.0.0", "v1.5.0")
        .unwrap();
    let record3 = store.load().unwrap().expect("record3");
    assert_eq!(record3.committed_version, "v1.5.0");
    assert!(record3.committed_artifact.is_empty());
}
