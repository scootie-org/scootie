use super::{parse_args, quarantine_malformed_settings, DEFAULT_SETTINGS_FILE};
use std::path::PathBuf;

fn temp_file(tag: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "scootie-broker-settings-{}-{tag}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    (dir.clone(), dir.join("settings.toml"))
}

#[test]
fn a_malformed_settings_file_is_quarantined_and_defaults_would_seed() {
    let (dir, path) = temp_file("malformed");
    std::fs::write(&path, "[scooter\nbroken = ").unwrap();

    quarantine_malformed_settings(&path).expect("quarantine succeeds");

    assert!(!path.exists(), "the bad file must not remain in place");
    let bad = dir.join("settings.toml.bad");
    assert!(bad.exists(), "the bad bytes must be kept for a technician");
    assert_eq!(
        std::fs::read_to_string(&bad).unwrap(),
        "[scooter\nbroken = ",
        "the quarantine copy is byte-identical"
    );
    // With the file gone, the loader sees no overrides and seeds schema defaults.
    let schema = scootie_bus::settings::Schema::load();
    let over = scootie_bus::settings::load_overrides(&path, &schema).unwrap();
    assert!(
        over.is_empty(),
        "defaults must seed, not the broken file: {over:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_quarantined_file_lets_the_broker_seed_defaults() {
    let (dir, path) = temp_file("seeds");
    std::fs::write(&path, "[scooter\nauto-standby-seconds = ").unwrap();

    quarantine_malformed_settings(&path).expect("quarantine succeeds");
    // The exact call the binary makes next: no file means schema defaults.
    let broker =
        scootie_bus::broker::Broker::new(scootie_bus::settings::Schema::load(), path.clone());
    let seeded = broker
        .seed_settings()
        .expect("a quarantined file must not be FATAL");
    assert!(seeded > 0, "the defaults were not seeded");
    assert!(broker.settings_ready(), "the settings barrier never opened");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_valid_settings_file_is_untouched() {
    let (dir, path) = temp_file("valid");
    let text = "[scooter]\nauto-standby-seconds = 300\n";
    std::fs::write(&path, text).unwrap();

    quarantine_malformed_settings(&path).expect("valid file");

    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    assert!(!dir.join("settings.toml.bad").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_absent_or_empty_file_is_already_the_factory_reset_path() {
    let (dir, path) = temp_file("empty");
    // Absent: no error, nothing to move.
    quarantine_malformed_settings(&path).expect("absent file");
    // Empty and section-only files both trigger factory-reset defaults.
    for body in ["", "\n", "[scooter]\n"] {
        std::fs::write(&path, body).unwrap();
        quarantine_malformed_settings(&path).expect("empty file");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
        assert!(!dir.join("settings.toml.bad").exists());
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn argv(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[test]
fn socket_flag_consumes_its_value_in_order() {
    let parsed = parse_args(&argv(&[
        "--socket",
        "/tmp/bus.sock",
        "--settings-file",
        "/tmp/settings.toml",
        "--bridge-listen",
        "127.0.0.1:7000",
    ]))
    .unwrap();
    assert_eq!(parsed.socket, PathBuf::from("/tmp/bus.sock"));
    assert_eq!(parsed.settings_file, PathBuf::from("/tmp/settings.toml"));
    assert_eq!(parsed.bridge_listen.as_deref(), Some("127.0.0.1:7000"));
    assert!(parsed.bridge_connect.is_none());

    // The last `--socket` wins and the flags between it are still parsed: the
    // shared lookup consumes exactly the pair, not the rest of the line.
    let parsed = parse_args(&argv(&[
        "--socket",
        "/a.sock",
        "--bridge-connect",
        "peer:7000",
        "--socket",
        "/b.sock",
    ]))
    .unwrap();
    assert_eq!(parsed.socket, PathBuf::from("/b.sock"));
    assert_eq!(parsed.bridge_connect.as_deref(), Some("peer:7000"));

    let parsed = parse_args(&[]).unwrap();
    assert_eq!(parsed.socket, PathBuf::from(scootie_bus::DEFAULT_SOCKET));
    assert_eq!(parsed.settings_file, PathBuf::from(DEFAULT_SETTINGS_FILE));

    // A valueless flag is the unknown-argument diagnostic, exactly as before.
    assert_eq!(parse_args(&argv(&["--socket"])).unwrap_err(), "--socket");
    assert_eq!(
        parse_args(&argv(&["--settings-file"])).unwrap_err(),
        "--settings-file"
    );
    assert_eq!(parse_args(&argv(&["--bogus"])).unwrap_err(), "--bogus");
}
