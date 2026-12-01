//! The staging contract: `.part`/final naming, the JSON sidecar, resume
//! identity, free-space margin, durable writes and stale cleanup. Temp-dir
//! only; no `/data` access.

use std::ffi::CString;
use std::fs::{File, FileTimes};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use scootie_bluetooth::staging::{
    staged_name, ResumeIdentity, Sidecar, Staging, FREE_SPACE_MARGIN, STALE_AGE,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let base = std::env::temp_dir().join(format!(
            "scootie-bt-staging-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        TempDir(base)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn sidecar(bundle_id: &str) -> Sidecar {
    Sidecar {
        bundle_id: bundle_id.to_owned(),
        component: "mdb".to_owned(),
        total_size: 16,
        sha256: "ab".repeat(32),
        chunk_size: 4,
        created_at: "2026-10-20T12:00:00Z".to_owned(),
    }
}

fn identity(sc: &Sidecar) -> ResumeIdentity<'_> {
    ResumeIdentity {
        sha256: &sc.sha256,
        total_size: sc.total_size,
        chunk_size: sc.chunk_size,
    }
}

fn set_age(path: &Path, age: Duration) {
    let modified = SystemTime::now() - age;
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(FileTimes::new().set_modified(modified))
        .unwrap();
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn statfs_free_block(dir: &Path) -> (u64, u64) {
    let path = CString::new(dir.as_os_str().as_bytes()).unwrap();
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::statfs(path.as_ptr(), &mut stat) }, 0);
    (
        (stat.f_bavail as u64) * (stat.f_bsize as u64),
        stat.f_bsize as u64,
    )
}

fn statfs_free(dir: &Path) -> u64 {
    statfs_free_block(dir).0
}

#[test]
fn sidecar_round_trips_with_the_golden_field_names() {
    let dir = TempDir::new("roundtrip");
    let st = Staging::new(dir.path());
    let sc = sidecar("bundle-1");

    st.write_sidecar("mdb", &sc).unwrap();
    assert_eq!(st.load_sidecar("mdb", "bundle-1"), Some(sc));

    let raw = std::fs::read_to_string(st.sidecar_path("mdb", "bundle-1")).unwrap();
    let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let object = value.as_object().unwrap();
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "bundle_id",
            "chunk_size",
            "component",
            "created_at",
            "sha256",
            "total_size"
        ]
    );
    assert_eq!(object["bundle_id"], "bundle-1");
    assert_eq!(object["component"], "mdb");
    assert_eq!(object["total_size"], 16);
    assert_eq!(object["chunk_size"], 4);
    assert_eq!(object["sha256"], "ab".repeat(32));
    assert_eq!(object["created_at"], "2026-10-20T12:00:00Z");

    // The tmp file is gone once the rename landed.
    assert!(
        !entries(&dir.path().join("mdb"))
            .iter()
            .any(|name| name.ends_with(".tmp")),
        "atomic write left a tmp file: {:?}",
        entries(&dir.path().join("mdb"))
    );
}

#[test]
fn absent_or_malformed_sidecar_loads_none() {
    let dir = TempDir::new("malformed");
    let st = Staging::new(dir.path());
    std::fs::create_dir_all(dir.path().join("mdb")).unwrap();

    assert_eq!(st.load_sidecar("mdb", "missing"), None);

    let path = st.sidecar_path("mdb", "bad");
    std::fs::write(&path, br#"{"bundle_id":"bad","component":"mdb""#).unwrap();
    assert_eq!(st.load_sidecar("mdb", "bad"), None);

    std::fs::write(
        &path,
        br#"{"bundle_id":"bad","component":"mdb","total_size":"16","sha256":"x","chunk_size":4,"created_at":"t"}"#,
    )
    .unwrap();
    assert_eq!(st.load_sidecar("mdb", "bad"), None, "wrong field type");

    std::fs::write(
        &path,
        br#"{"bundle_id":"bad","component":"mdb","total_size":16,"sha256":"x","created_at":"t"}"#,
    )
    .unwrap();
    assert_eq!(st.load_sidecar("mdb", "bad"), None, "missing chunk_size");
}

#[test]
fn staged_names_are_swu_bundles() {
    assert_eq!(staged_name("stem"), "stem.swu");
    assert_eq!(staged_name("already.swu"), "already.swu");
    assert_eq!(
        staged_name("scootie-mdb-v1.2.3"),
        "scootie-mdb-v1.2.3.swu"
    );

    let dir = TempDir::new("names");
    let st = Staging::new(dir.path());
    assert_eq!(
        st.part_path("mdb", "stem"),
        dir.path().join("mdb/stem.swu.part")
    );
    assert_eq!(
        st.final_path("mdb", "stem"),
        dir.path().join("mdb/stem.swu")
    );
    assert_eq!(
        st.part_path("dbc", "scootie-dbc-nightly"),
        dir.path().join("dbc/scootie-dbc-nightly.swu.part")
    );
    assert_eq!(
        st.final_path("dbc", "scootie-dbc-nightly"),
        dir.path().join("dbc/scootie-dbc-nightly.swu")
    );
    // The sidecar is keyed by the bundle ID, not the staged name.
    assert_eq!(
        st.sidecar_path("mdb", "stem"),
        dir.path().join("mdb/stem.json")
    );
}

#[test]
fn part_is_hidden_until_complete_and_resume_uses_the_sidecar() {
    let dir = TempDir::new("visibility");
    let st = Staging::new(dir.path());
    let sc = sidecar("bundle-1");
    st.write_sidecar("mdb", &sc).unwrap();

    assert_eq!(st.append("mdb", "bundle-1", 0, b"0123456789").unwrap(), 10);
    assert_eq!(st.part_size("mdb", "bundle-1"), 10);
    assert!(st.part_path("mdb", "bundle-1").exists());
    assert!(!st.final_path("mdb", "bundle-1").exists());
    // No text offset sidecar: the part's size is the resume point.
    assert!(entries(&dir.path().join("mdb"))
        .iter()
        .all(|name| !name.ends_with(".offset")));

    // Resume rounds down to a whole chunk.
    assert_eq!(st.resume_offset("mdb", "bundle-1", &identity(&sc)), 8);

    let resumed = Staging::new(dir.path());
    let offset = resumed.resume_offset("mdb", "bundle-1", &identity(&sc));
    assert_eq!(offset, 8);
    resumed
        .append("mdb", "bundle-1", offset, b"89abcdef")
        .unwrap();
    assert_eq!(resumed.part_size("mdb", "bundle-1"), 16);

    let final_path = resumed.complete("mdb", "bundle-1").unwrap();
    assert_eq!(final_path, dir.path().join("mdb/bundle-1.swu"));
    assert_eq!(
        std::fs::read(&final_path).unwrap(),
        b"0123456789abcdef"
    );
    assert!(!resumed.part_path("mdb", "bundle-1").exists());
    // The sidecar outlives the rename: the install has not reached a terminal
    // state yet.
    assert_eq!(resumed.load_sidecar("mdb", "bundle-1"), Some(sc.clone()));
}

#[test]
fn completed_bundle_survives_a_retried_start_and_complete_is_idempotent() {
    let dir = TempDir::new("retry");
    let st = Staging::new(dir.path());
    let sc = sidecar("bundle-1");
    st.write_sidecar("mdb", &sc).unwrap();
    st.append("mdb", "bundle-1", 0, b"0123456789abcdef").unwrap();
    let final_path = st.complete("mdb", "bundle-1").unwrap();
    assert!(final_path.exists());
    assert_eq!(st.load_sidecar("mdb", "bundle-1"), Some(sc.clone()));

    // A retried START after a crash or a failed install queue: the matching
    // sidecar is still there, the part is gone, and the verified final stays.
    assert_eq!(st.resume_offset("mdb", "bundle-1", &identity(&sc)), 0);
    assert!(final_path.exists(), "retried START removed the final");
    assert_eq!(st.load_sidecar("mdb", "bundle-1"), Some(sc.clone()));

    // A fresh START with no sidecar likewise must not delete the final.
    std::fs::remove_file(st.sidecar_path("mdb", "bundle-1")).unwrap();
    assert_eq!(st.resume_offset("mdb", "bundle-1", &identity(&sc)), 0);
    assert!(final_path.exists(), "fresh START removed the final");

    // Completing an already-final bundle reports that bundle, not an error.
    assert_eq!(st.complete("mdb", "bundle-1").unwrap(), final_path);
    assert_eq!(std::fs::read(&final_path).unwrap(), b"0123456789abcdef");
}

#[test]
fn complete_fsync_failure_surfaces_and_publishes_no_final() {
    let dir = TempDir::new("fsync");
    let st = Staging::new(dir.path());
    let part = st.part_path("mdb", "bundle-1");
    std::fs::create_dir_all(part.parent().unwrap()).unwrap();

    // A FIFO accepts the open but rejects fsync (EINVAL), injecting the
    // failure that a dying filesystem would produce.
    let name = CString::new(part.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o644) }, 0);

    let err = st.complete("mdb", "bundle-1").unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::EINVAL), "{err}");
    assert!(!st.final_path("mdb", "bundle-1").exists(), "final published");
    assert!(part.exists());
}

#[test]
fn mismatched_identity_restarts_from_zero() {
    fn assert_mismatch(tag: &str, sha256: &str, total_size: u32, chunk_size: u16) {
        let dir = TempDir::new(tag);
        let st = Staging::new(dir.path());
        let sc = sidecar("bundle-1");
        st.write_sidecar("mdb", &sc).unwrap();
        st.append("mdb", "bundle-1", 0, b"0123456789").unwrap();

        let other = ResumeIdentity {
            sha256,
            total_size,
            chunk_size,
        };
        assert_eq!(st.resume_offset("mdb", "bundle-1", &other), 0, "{tag}");
        assert!(!st.part_path("mdb", "bundle-1").exists(), "{tag}");
        assert_eq!(st.load_sidecar("mdb", "bundle-1"), None, "{tag}");
    }

    assert_mismatch("mismatch-sha", "cd", 16, 4);
    assert_mismatch("mismatch-total", &"ab".repeat(32), 32, 4);
    assert_mismatch("mismatch-chunk", &"ab".repeat(32), 16, 8);
}

#[test]
fn malformed_or_partial_state_restarts_from_zero() {
    let dir = TempDir::new("restart");
    let st = Staging::new(dir.path());

    // Sidecar present but its JSON is corrupt.
    let sc = sidecar("bundle-1");
    std::fs::create_dir_all(dir.path().join("mdb")).unwrap();
    st.append("mdb", "bundle-1", 0, b"0123").unwrap();
    std::fs::write(st.sidecar_path("mdb", "bundle-1"), b"not json").unwrap();
    assert_eq!(st.resume_offset("mdb", "bundle-1", &identity(&sc)), 0);
    assert!(!st.part_path("mdb", "bundle-1").exists());

    // A matching sidecar whose part is larger than the declared bundle.
    st.write_sidecar("mdb", &sc).unwrap();
    st.append("mdb", "bundle-1", 0, b"0123456789abcdefXYZW").unwrap();
    assert_eq!(st.resume_offset("mdb", "bundle-1", &identity(&sc)), 0);
}

#[test]
fn io_errors_surface_instead_of_being_swallowed() {
    let dir = TempDir::new("errors");
    let st = Staging::new(dir.path());

    // A directory where the part file must go makes the write path fail.
    std::fs::create_dir_all(st.part_path("mdb", "blocked")).unwrap();
    assert!(st.append("mdb", "blocked", 0, b"x").is_err());

    // A directory where the sidecar must go makes the atomic rename fail, and
    // the tmp file is cleaned up.
    std::fs::create_dir_all(st.sidecar_path("mdb", "blocked")).unwrap();
    assert!(st.write_sidecar("mdb", &sidecar("blocked")).is_err());
    assert!(!entries(&dir.path().join("mdb"))
        .iter()
        .any(|name| name.ends_with(".tmp")));

    // A file where the component directory must go fails directory creation.
    let file_root = TempDir::new("errors-root");
    std::fs::write(file_root.path().join("mdb"), b"x").unwrap();
    let blocked = Staging::new(file_root.path());
    assert!(blocked.append("mdb", "b", 0, b"x").is_err());
}

#[test]
fn has_space_keeps_the_margin_boundary() {
    let dir = TempDir::new("space");
    let st = Staging::new(dir.path());

    // A request above the filesystem's free space never fits, however full or
    // empty the disk happens to be (retry: free space can move between the
    // statfs here and the one inside `has_space`).
    let mut over_free_rejected = false;
    for _ in 0..5 {
        let free = statfs_free(dir.path());
        if !st.has_space(free.saturating_add(1)) {
            over_free_rejected = true;
            break;
        }
    }
    assert!(over_free_rejected, "need > free must never fit");

    // The inclusive boundary. `has_space` re-runs statfs, so a concurrent
    // writer can move free space between our sample and its own. Allow one
    // filesystem block of tolerance and ask the over-boundary question first:
    // if free space only grows afterwards, the rejection stays true and the
    // fit check only gets easier. The boundary is still asserted (need one
    // block below `free - margin` fits, one block above it does not); it is
    // not skipped unless the filesystem has less than margin + one block free.
    let mut observable = false;
    let mut verified = false;
    for _ in 0..8 {
        let (free, block) = statfs_free_block(dir.path());
        if free < FREE_SPACE_MARGIN + block {
            continue;
        }
        observable = true;
        let headroom = free - FREE_SPACE_MARGIN;
        let rejects_over_boundary = !st.has_space(headroom + block + 1);
        let fits_at_boundary = st.has_space(headroom.saturating_sub(block));
        if fits_at_boundary && rejects_over_boundary {
            verified = true;
            break;
        }
    }
    if observable {
        assert!(
            verified,
            "the margin boundary (FREE_SPACE_MARGIN={FREE_SPACE_MARGIN}) was not observable: \
             free space moved under every attempt"
        );
    }

    assert!(!st.has_space(u64::MAX), "an absurd request must not fit");
}

#[test]
fn cleanup_removes_only_stale_partials_and_their_sidecars() {
    // These constants are part of the staging contract, not tunables.
    assert_eq!(FREE_SPACE_MARGIN, 32 << 20);
    assert_eq!(STALE_AGE, Duration::from_secs(7 * 24 * 60 * 60));

    let dir = TempDir::new("stale");
    let st = Staging::new(dir.path());
    let mdb = dir.path().join("mdb");
    std::fs::create_dir_all(&mdb).unwrap();

    let old = STALE_AGE + Duration::from_secs(24 * 60 * 60);
    let young = STALE_AGE - Duration::from_secs(24 * 60 * 60);
    let write = |name: &str| {
        let path = mdb.join(name);
        std::fs::write(&path, b"x").unwrap();
        path
    };

    let stale_part = write("stale.swu.part");
    let stale_sidecar = write("stale.json");
    let stale_second = write("old-id.swu.part");
    let stale_second_sidecar = write("old-id.json");
    for path in [
        &stale_part,
        &stale_sidecar,
        &stale_second,
        &stale_second_sidecar,
    ] {
        set_age(path, old);
    }

    let fresh_part = write("fresh.swu.part");
    let young_part = write("young.swu.part");
    set_age(&young_part, young);
    // A completed bundle is owned elsewhere and must never be swept, even old.
    let completed = write("base.swu");
    set_age(&completed, old);
    let unrelated = write("notes.txt");
    set_age(&unrelated, old);
    // Only transfer partials are ours to sweep; any other old file stays.
    let unrelated_part = write("notes.part");
    set_age(&unrelated_part, old);

    assert_eq!(st.cleanup_stale(), 2);

    for gone in [
        &stale_part,
        &stale_sidecar,
        &stale_second,
        &stale_second_sidecar,
    ] {
        assert!(!gone.exists(), "{} survived cleanup", gone.display());
    }
    for kept in [
        &fresh_part,
        &young_part,
        &completed,
        &unrelated,
        &unrelated_part,
    ] {
        assert!(kept.exists(), "{} was removed by cleanup", kept.display());
    }
}

#[test]
fn forget_keeps_the_completed_bundle_but_discard_removes_everything() {
    let dir = TempDir::new("forget");
    let st = Staging::new(dir.path());

    for bundle in ["keep", "gone"] {
        st.write_sidecar("mdb", &sidecar(bundle)).unwrap();
        st.append("mdb", bundle, 0, b"1234").unwrap();
        st.complete("mdb", bundle).unwrap();
        // The sidecar outlives COMPLETE, so terminal install bookkeeping still
        // has to release it.
        assert_eq!(st.load_sidecar("mdb", bundle), Some(sidecar(bundle)));
        // Recreate the bookkeeping a failed retry would leave behind.
        st.append("mdb", bundle, 0, b"partial").unwrap();
    }

    st.forget("mdb", "keep");
    assert!(st.final_path("mdb", "keep").exists());
    assert!(!st.part_path("mdb", "keep").exists());
    assert_eq!(st.load_sidecar("mdb", "keep"), None);

    st.discard("mdb", "gone");
    assert!(!st.final_path("mdb", "gone").exists());
    assert!(!st.part_path("mdb", "gone").exists());
    assert_eq!(st.load_sidecar("mdb", "gone"), None);
}
