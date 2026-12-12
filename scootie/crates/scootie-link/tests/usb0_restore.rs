//! `usb0-mdb`: the MDB's two `usb0` addresses come back after the netdev
//! reappears, without touching the link's up/down policy. Only
//! `ip link set usb0 up` is restored elsewhere; the addresses are this side's
//! job, and the MDB udev rule calls this entry point.
//!
//! The stub `ip` is the hardware: it records its argv, so "exactly two
//! `addr replace` calls and nothing else" is observable end to end through the
//! real binary.

use std::path::{Path, PathBuf};
use std::process::Command;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("scootie-link-usb0-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn stub(dir: &Path, name: &str, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A sysroot whose `/etc/scootie/netcfg` bakes the role, exactly as the recipe
/// does, plus an `ip` stub that logs one line per argv.
fn sysroot(dir: &Path, role: &str) -> (PathBuf, PathBuf, PathBuf) {
    let root = dir.join("sysroot");
    std::fs::create_dir_all(root.join("etc/scootie")).unwrap();
    std::fs::write(
        root.join("etc/scootie/netcfg"),
        format!("SCOOTIE_ROLE={role}\n"),
    )
    .unwrap();
    let tools = dir.join("tools");
    let log = dir.join("ip.log");
    stub(
        &tools,
        "ip",
        &format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n", log.display()),
    );
    (root, tools, log)
}

fn run(root: &Path, tools: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_scootie-link"))
        .args([
            "usb0-mdb",
            "--sysroot",
            root.to_str().unwrap(),
            "--tools",
            tools.to_str().unwrap(),
        ])
        .output()
        .expect("run scootie-link usb0-mdb")
}

fn log_lines(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

const MDB_CALLS: [&str; 2] = [
    "addr replace 192.168.7.1/24 dev usb0",
    "addr replace 192.168.9.1/24 dev usb0",
];

#[test]
fn an_mdb_reissues_exactly_the_two_addresses_and_is_idempotent() {
    let dir = temp_dir("mdb");
    let (root, tools, log) = sysroot(&dir, "mdb");

    let first = run(&root, &tools);
    assert!(first.status.success(), "usb0-mdb failed: {first:?}");
    assert_eq!(log_lines(&log), MDB_CALLS);

    // A second appearance of the interface re-runs the same step; `addr
    // replace` makes it a no-op at the kernel, and the call log must stay the
    // same two commands.
    let second = run(&root, &tools);
    assert!(
        second.status.success(),
        "second usb0-mdb failed: {second:?}"
    );
    let lines = log_lines(&log);
    assert_eq!(lines.len(), 4, "unexpected calls: {lines:?}");
    assert_eq!(&lines[..2], &MDB_CALLS);
    assert_eq!(&lines[2..], &MDB_CALLS);
}

#[test]
fn a_dbc_is_a_silent_no_op() {
    let dir = temp_dir("dbc");
    let (root, tools, log) = sysroot(&dir, "dbc");

    let out = run(&root, &tools);
    assert!(out.status.success(), "usb0-mdb failed: {out:?}");
    assert!(
        log_lines(&log).is_empty(),
        "the DBC issued ip calls: {:?}",
        log_lines(&log)
    );
    assert!(
        out.stdout.is_empty(),
        "no output expected: {:?}",
        out.stdout
    );
    assert!(
        out.stderr.is_empty(),
        "no output expected: {:?}",
        out.stderr
    );
}

#[test]
fn explicit_role_wins_over_the_baked_config() {
    let dir = temp_dir("explicit-role");
    let (root, tools, log) = sysroot(&dir, "dbc");

    let out = Command::new(env!("CARGO_BIN_EXE_scootie-link"))
        .args([
            "usb0-mdb",
            "--role",
            "mdb",
            "--sysroot",
            root.to_str().unwrap(),
            "--tools",
            tools.to_str().unwrap(),
        ])
        .output()
        .expect("run scootie-link usb0-mdb");
    assert!(out.status.success(), "usb0-mdb failed: {out:?}");
    assert_eq!(log_lines(&log), MDB_CALLS);
}
