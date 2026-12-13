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

#[test]
fn ssh_passes_keepalive_flags_and_kills_hung_transfer_on_timeout() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile();
    let src = dir.join("payload.bin");
    std::fs::write(&src, b"hello").unwrap();

    // 1. Verify Dropbear keepalive/idle flags are passed on the command line.
    let argv_log = dir.join("argv.log");
    let ssh_ok = dir.join("ssh");
    std::fs::write(
        &ssh_ok,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
            argv_log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&ssh_ok, std::fs::Permissions::from_mode(0o755)).unwrap();
    let tools = Tools::new(Some(dir.clone()));
    let put = Put {
        host: "root@192.168.7.2".into(),
        src: src.clone(),
        dst: "/data/x".into(),
        tries: 1,
    };
    assert_eq!(
        put.run_with_timeout(&tools, true, Duration::from_secs(2)),
        0
    );
    let logged = std::fs::read_to_string(&argv_log).unwrap();
    assert!(
        logged.contains("-y -y -K 10 -I 30"),
        "expected keepalive/idle flags in ssh argv, got: {logged:?}"
    );

    // 2. Verify a wedged ssh subprocess is killed promptly at the timeout.
    let hang_dir = tempfile();
    let ssh_hang = hang_dir.join("ssh");
    std::fs::write(&ssh_hang, "#!/bin/sh\nsleep 30\n").unwrap();
    std::fs::set_permissions(&ssh_hang, std::fs::Permissions::from_mode(0o755)).unwrap();
    let hang_tools = Tools::new(Some(hang_dir.clone()));
    let started = Instant::now();
    assert_eq!(
        put.run_with_timeout(&hang_tools, true, Duration::from_millis(120)),
        1
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "hung ssh must be killed promptly at timeout (took {elapsed:?})"
    );

    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&hang_dir).ok();
}

#[test]
fn streaming_transfer_survives_longer_than_idle_timeout_while_making_progress() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile();
    let src = dir.join("big.bin");
    // 512 KiB (~16 x 32 KiB chunks) so total transfer (~640 ms) exceeds the 250 ms idle timeout.
    std::fs::write(&src, vec![b'A'; 512 * 1024]).unwrap();

    // Stub ssh slowly consumes 32 KiB chunks every 40 ms on the streaming step,
    // while succeeding immediately on the verify+mv step.
    let ssh_slow = dir.join("ssh");
    std::fs::write(
        &ssh_slow,
        "#!/bin/sh\n\
         case \"$*\" in\n\
           *\"cat >\"*)\n\
             while true; do\n\
               n=$(dd bs=32768 count=1 2>/dev/null | wc -c)\n\
               [ \"$n\" -eq 0 ] && break\n\
               sleep 0.04\n\
             done\n\
             exit 0\n\
             ;;\n\
           *) exit 0 ;;\n\
         esac\n",
    )
    .unwrap();
    std::fs::set_permissions(&ssh_slow, std::fs::Permissions::from_mode(0o755)).unwrap();

    let tools = Tools::new(Some(dir.clone()));
    let put = Put {
        host: "root@192.168.7.2".into(),
        src,
        dst: "/data/big.bin".into(),
        tries: 1,
    };
    let started = Instant::now();
    assert_eq!(
        put.run_with_timeout(&tools, true, Duration::from_millis(250)),
        0
    );
    assert!(
        started.elapsed() > Duration::from_millis(250),
        "transfer should outlive the per-stall idle timeout while making progress"
    );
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
