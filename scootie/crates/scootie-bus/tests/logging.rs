//! Exercise the shipped logger through a real broker startup failure.
use std::{fs, process::Command};

#[test]
fn startup_logs_are_leveled_and_do_not_echo_malformed_settings() {
    let dir = std::env::temp_dir().join(format!("scootie-broker-log-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let settings = dir.join("settings.toml");
    fs::write(dir.join("not-a-directory"), "").unwrap();
    // A TOML parser's normal error display includes this source line.
    fs::write(&settings, "secret = \"DO-NOT-LOG-CREDENTIAL").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_scootie-broker"))
        .arg("--settings-file")
        .arg(&settings)
        .arg("--socket")
        .arg(dir.join("not-a-directory/bus.sock"))
        .args(["--log-level", "warn"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(log.contains("WARN scootie_broker:"), "{log}");
    assert!(log.contains("ERROR scootie_broker:"), "{log}");
    assert!(!log.contains("INFO "), "{log}");
    assert!(!log.contains("DO-NOT-LOG-CREDENTIAL"), "{log}");
    assert!(settings.with_extension("toml.bad").exists());
    fs::remove_dir_all(dir).unwrap();
}
