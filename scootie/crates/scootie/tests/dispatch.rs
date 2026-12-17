//! Dispatch tests for the multicall binary. The whole file is inert unless a
//! board preset is selected, so `cargo test --workspace` (default `[]`) compiles
//! it to nothing. `mdb` runs locally; the `dbc` twins are written for the Yocto
//! build host — enabling `applet-ui` needs the MapLibre sysroot and the cross
//! GL/DRM stack, which the dev host does not have (BLOCKED-BY-HOST, not skipped).

#![cfg(any(feature = "mdb", feature = "dbc"))]

use std::os::unix::process::CommandExt;
use std::process::{Command, Output};

#[cfg(feature = "mdb")]
const MDB_PRESET: &[&str] = &[
    "broker",
    "cli",
    "link",
    "update",
    "alarm",
    "battery",
    "bluetooth",
    "ecu",
    "keycard",
    "modem",
    "motion",
    "pm",
    "telemetry",
    "vehicle",
];

#[cfg(feature = "dbc")]
const DBC_PRESET: &[&str] = &[
    "broker", "cli", "link", "update", "ui", "router", "mapstore",
];

fn output_text(output: &Output) -> String {
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    text
}

/// Run the binary with the default `argv[0]` (its own path, basename `scootie`),
/// i.e. the `scootie <applet> …` shape.
fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_scootie"))
        .args(args)
        .output()
        .expect("spawn scootie")
}

/// Run the binary with an explicit `argv[0]`, i.e. the symlink `scootie-<applet>`
/// shape.
fn run_as(arg0: &str, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_scootie"));
    command.arg0(arg0).args(args);
    command.output().expect("spawn scootie with arg0")
}

fn list_lines(output: &Output) -> Vec<String> {
    assert!(output.status.success(), "`--list` must exit 0");
    let stdout = String::from_utf8(output.stdout.clone()).expect("--list is UTF-8");
    assert!(stdout.ends_with('\n'), "--list ends with a newline");
    assert!(
        !stdout.ends_with("\n\n"),
        "--list has no trailing blank line"
    );
    stdout.lines().map(str::to_string).collect()
}

fn assert_sorted_bytewise(lines: &[String]) {
    for pair in lines.windows(2) {
        assert!(
            pair[0].as_bytes() < pair[1].as_bytes(),
            "--list is not sorted bytewise and unique: {:?} then {:?}",
            pair[0],
            pair[1]
        );
    }
}

fn expected_sorted(preset: &[&str]) -> Vec<String> {
    let mut names: Vec<String> = preset.iter().map(|name| name.to_string()).collect();
    names.sort();
    names
}

// ---------------------------------------------------------------------------
// MDB preset — runs locally.
// ---------------------------------------------------------------------------

#[cfg(feature = "mdb")]
#[test]
fn mdb_list_is_the_preset_sorted() {
    let lines = list_lines(&run(&["--list"]));
    assert_sorted_bytewise(&lines);
    assert_eq!(lines, expected_sorted(MDB_PRESET));
}

#[cfg(feature = "mdb")]
#[test]
fn mdb_arg0_help_exits_zero_and_names_the_applet() {
    let output = run_as("scootie-alarm", &["--help"]);
    assert!(output.status.success(), "arg0 --help must exit 0");
    assert!(
        output_text(&output).contains("usage: scootie-alarm"),
        "arg0 --help names the applet: {}",
        output_text(&output)
    );
}

#[cfg(feature = "mdb")]
#[test]
fn mdb_arg0_with_path_prefix_still_dispatches() {
    // s6 fragments exec `/usr/bin/scootie-<applet>`; the basename is what counts.
    let output = run_as("/usr/bin/scootie-cli", &["--help"]);
    assert!(output.status.success());
    assert!(output_text(&output).contains("scootie-cli"));
}

#[cfg(feature = "mdb")]
#[test]
fn mdb_subcommand_help_exits_zero_and_names_the_applet() {
    let output = run(&["alarm", "--help"]);
    assert!(output.status.success(), "`scootie alarm --help` exits 0");
    assert!(output_text(&output).contains("usage: scootie-alarm"));
}

#[cfg(feature = "mdb")]
#[test]
fn mdb_unknown_applet_exits_two() {
    let output = run(&["nope"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(output_text(&output).contains("nope"));
}

#[cfg(feature = "mdb")]
#[test]
fn mdb_disabled_applet_exits_two_and_is_absent_from_list() {
    let output = run(&["ui"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(output_text(&output).contains("ui"));
    assert!(!list_lines(&run(&["--list"]))
        .iter()
        .any(|line| line == "ui"));
}

#[cfg(feature = "mdb")]
#[test]
fn mdb_every_enabled_applet_help_exits_zero_and_names_itself() {
    for applet in list_lines(&run(&["--list"])) {
        let output = run_as(&format!("scootie-{applet}"), &["--help"]);
        assert!(
            output.status.success(),
            "scootie-{applet} --help exited {:?}",
            output.status.code()
        );
        assert!(
            output_text(&output).contains(&format!("scootie-{applet}")),
            "scootie-{applet} --help does not name itself: {}",
            output_text(&output)
        );
    }
}

// ---------------------------------------------------------------------------
// DBC preset — BLOCKED-BY-HOST: `applet-ui` pulls scootie-ui/linuxkms,map.
// Written here for the Yocto build host; re-run with
// `cargo test -p scootie --no-default-features --features dbc`.
// ---------------------------------------------------------------------------

#[cfg(feature = "dbc")]
#[test]
fn dbc_list_is_the_preset_sorted() {
    let lines = list_lines(&run(&["--list"]));
    assert_sorted_bytewise(&lines);
    assert_eq!(lines, expected_sorted(DBC_PRESET));
}

#[cfg(feature = "dbc")]
#[test]
fn dbc_arg0_help_exits_zero_and_names_the_applet() {
    let output = run_as("scootie-ui", &["--help"]);
    assert!(output.status.success(), "arg0 --help must exit 0");
    assert!(
        output_text(&output).contains("usage: scootie-ui"),
        "arg0 --help names the applet: {}",
        output_text(&output)
    );
}

#[cfg(feature = "dbc")]
#[test]
fn dbc_subcommand_help_exits_zero_and_names_the_applet() {
    let output = run(&["ui", "--help"]);
    assert!(output.status.success(), "`scootie ui --help` exits 0");
    assert!(output_text(&output).contains("usage: scootie-ui"));
}

#[cfg(feature = "dbc")]
#[test]
fn dbc_unknown_applet_exits_two() {
    let output = run(&["nope"]);
    assert_eq!(output.status.code(), Some(2));
}

#[cfg(feature = "dbc")]
#[test]
fn dbc_disabled_applet_exits_two_and_is_absent_from_list() {
    let output = run(&["modem"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(!list_lines(&run(&["--list"]))
        .iter()
        .any(|line| line == "modem"));
}

#[cfg(feature = "dbc")]
#[test]
fn dbc_every_enabled_applet_help_exits_zero_and_names_itself() {
    for applet in list_lines(&run(&["--list"])) {
        let output = run_as(&format!("scootie-{applet}"), &["--help"]);
        assert!(
            output.status.success(),
            "scootie-{applet} --help exited {:?}",
            output.status.code()
        );
        assert!(
            output_text(&output).contains(&format!("scootie-{applet}")),
            "scootie-{applet} --help does not name itself: {}",
            output_text(&output)
        );
    }
}
