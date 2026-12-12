use super::*;
use std::sync::atomic::{AtomicU64, Ordering};
static SEQ: AtomicU64 = AtomicU64::new(0);
struct Tmp(std::path::PathBuf);
impl Tmp {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "scootie-cache-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn add(&self, name: &str) {
        fs::write(self.0.join(name), b"artifact").unwrap();
    }
    fn names(&self) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(&self.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn every_staged_artifact_from_a_previous_boot_is_reclaimed() {
    let tmp = Tmp::new();
    for name in [
        "scootie-mdb-v1.0.0.swu",
        "scootie-mdb-v1.0.1.full.swu",
        "scootie-mdb-v1.0.1.swu.part",
        "scootie-mdb-v1.0.1.swu.tmp",
        "scootie-mdb-v1.0.1.img.zck",
        "scootie-mdb-v1.0.1.img.zck.part",
        "other.zck",
        // The active slot's source index is not an install artifact.
        "source.zhr",
        // State the cache does not own.
        "ranges.log",
        "attempts",
        "notes.txt",
    ] {
        tmp.add(name);
    }
    fs::create_dir(tmp.0.join("ranges")).unwrap();

    cleanup_at(&tmp.0).unwrap();

    assert_eq!(
        tmp.names(),
        [
            "attempts",
            "notes.txt",
            "ranges",
            "ranges.log",
            "source.zhr"
        ]
    );
}

#[test]
fn a_directory_named_like_an_artifact_is_never_removed() {
    let tmp = Tmp::new();
    fs::create_dir(tmp.0.join("nested.swu")).unwrap();
    cleanup_at(&tmp.0).unwrap();
    assert_eq!(tmp.names(), ["nested.swu"]);
}

#[test]
fn a_missing_dir_is_not_an_error() {
    let dir = std::env::temp_dir().join(format!("scootie-cache-absent-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    cleanup_at(&dir).unwrap();
}
