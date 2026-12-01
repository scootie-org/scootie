use super::*;
use std::path::Path;

fn temp_root() -> PathBuf {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let path = std::env::temp_dir().join(format!(
        "scootie-netdev-runner-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&path).unwrap();
    path
}

#[test]
fn system_runner_returns_status_and_stdout() {
    let out = SystemRunner.run(&["true"]).unwrap();
    assert!(out.success(), "{out:?}");
    assert_eq!(out.stdout, "");
}

#[test]
fn system_runner_captures_stderr_and_nonzero_status() {
    let out = SystemRunner
        .run(&["ls", "/definitely-not-a-real-path-mdom-netdev"])
        .unwrap();
    assert!(!out.success());
    assert!(!out.stderr.is_empty(), "{out:?}");
    assert!(!out.stderr.ends_with('\n'), "stderr is trimmed: {out:?}");
}

#[test]
fn system_runner_unknown_binary_is_an_io_error() {
    let err = SystemRunner
        .run(&["definitely-not-a-real-binary-modem-netdev"])
        .unwrap_err();
    assert!(matches!(err, ModemError::Io(_)), "{err:?}");
}

#[test]
fn system_runner_rejects_empty_argv() {
    let err = SystemRunner.run(&[]).unwrap_err();
    assert!(matches!(err, ModemError::Io(_)), "{err:?}");
}

#[test]
fn real_fs_writes_creates_parents_and_renames() {
    let root = temp_root();
    let mut fs = RealFs::new(&root);
    fs.write("/run/resolv.conf.tmp", "one\n").unwrap();
    assert_eq!(
        std::fs::read_to_string(root.join("run/resolv.conf.tmp")).unwrap(),
        "one\n"
    );
    fs.rename("/run/resolv.conf.tmp", "/run/resolv.conf")
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(root.join("run/resolv.conf")).unwrap(),
        "one\n"
    );
    assert!(!root.join("run/resolv.conf.tmp").exists());
    fs.remove_file("/run/resolv.conf").unwrap();
    assert!(!root.join("run/resolv.conf").exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn real_fs_symlink_roundtrip_and_missing_link() {
    let root = temp_root();
    let mut fs = RealFs::new(&root);
    assert_eq!(fs.link_target("/etc/resolv.conf").unwrap(), None);
    fs.write("/etc/placeholder", "").unwrap();
    let link = root.join("etc/resolv.conf");
    std::os::unix::fs::symlink("/run/resolv.conf", &link).unwrap();
    assert_eq!(
        fs.link_target("/etc/resolv.conf").unwrap(),
        Some(PathBuf::from("/run/resolv.conf"))
    );
    assert!(!fs.is_regular_file("/etc/resolv.conf"));
    assert!(fs.is_regular_file("/etc/placeholder"));
    assert!(!fs.is_regular_file("/etc/absent"));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn real_fs_symlink_creates_parent_directories() {
    let root = temp_root();
    let mut fs = RealFs::new(&root);
    fs.symlink("/run/resolv.conf", "/etc/resolv.conf").unwrap();
    assert_eq!(
        std::fs::read_link(root.join("etc/resolv.conf")).unwrap(),
        Path::new("/run/resolv.conf")
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn real_fs_link_target_reports_non_symlink() {
    let root = temp_root();
    let mut fs = RealFs::new(&root);
    fs.write("/etc/resolv.conf", "nameserver 1.1.1.1\n")
        .unwrap();
    assert!(fs.link_target("/etc/resolv.conf").is_err());
    std::fs::remove_dir_all(root).unwrap();
}
