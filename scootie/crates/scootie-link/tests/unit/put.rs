use super::*;
use std::path::Path;
use std::process::Command as Cmd;

fn stub_tools(dir: &Path) -> Tools {
    std::fs::write(dir.join("ssh"), "#!/bin/sh\nexit 0\n").unwrap();
    let mut perms = std::fs::metadata(dir.join("ssh")).unwrap().permissions();
    use std::os::unix::fs::PermissionsExt;
    perms.set_mode(0o755);
    std::fs::set_permissions(dir.join("ssh"), perms).unwrap();
    Tools::new(Some(dir.to_path_buf()))
}

#[test]
fn the_far_side_check_counts_where_the_bytes_landed() {
    assert_eq!(
            verify_and_move("/data/tiles.tar", 4096),
            "[ \"$(wc -c < '/data/tiles.tar.part')\" -eq 4096 ] && mv '/data/tiles.tar.part' '/data/tiles.tar'"
        );
}

#[test]
fn a_remote_path_is_a_trust_boundary() {
    assert!(check_remote_path("/data/x").is_ok());
    assert!(check_remote_path("").is_err());
    assert!(check_remote_path("/data/a'; rm -rf /; echo '").is_err());
    assert!(check_remote_path("/data/a\nb").is_err());
}

#[test]
fn a_missing_source_is_not_a_copy_failure_but_a_usage_error() {
    let dir = tempfile();
    let tools = stub_tools(&dir);
    let put = Put {
        host: "root@192.168.7.2".into(),
        src: dir.join("does-not-exist"),
        dst: "/data/x".into(),
        tries: 1,
    };
    assert_eq!(put.run(&tools, true), 2);
    assert_eq!(Cmd::new("/bin/true").status().unwrap().code(), Some(0));
    std::fs::remove_dir_all(&dir).ok();
}

/// A per-call temp dir: several tests call this in one binary, so the pid
/// alone collides and one test's cleanup deletes another's fixture.
fn tempfile() -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("scootie-link-test-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
