use super::*;

#[test]
fn reads_cloud_credentials() {
    let text = r#"
# /data/uplink-service/uplink.yaml
environment: production
uplink:
  server_url: "wss://uplink.example.invalid/ws"   # cloud endpoint
  keepalive_interval: 5m
scooter:
  identifier: "VEHICLE-1"
  token: 'secret#with-hash'
  name: ignored
ignored_top_level: value
"#;
    assert_eq!(
        parse(text),
        FileConfig {
            server_url: "wss://uplink.example.invalid/ws".into(),
            identifier: "VEHICLE-1".into(),
            token: "secret#with-hash".into(),
            environment: "production".into(),
        }
    );
}

#[test]
fn missing_keys_keep_their_empty_defaults() {
    assert_eq!(
        parse("uplink:\n  server_url: ws://127.0.0.1:1/ws\n"),
        FileConfig {
            server_url: "ws://127.0.0.1:1/ws".into(),
            ..FileConfig::default()
        }
    );
    assert_eq!(parse(""), FileConfig::default());
}

#[test]
fn unknown_and_malformed_lines_are_ignored() {
    let text = "not yaml\n\n  orphan: value\nuplink:\n  server_url: wss://x/ws\n: bad\n";
    assert_eq!(parse(text).server_url, "wss://x/ws");
    assert_eq!(parse(text).identifier, "");
}

#[test]
fn a_top_level_environment_is_read_but_indented_one_is_not() {
    assert_eq!(
        parse("environment: development\n").environment,
        "development"
    );
    assert_eq!(
        parse("uplink:\n  environment: development\n").environment,
        ""
    );
}

fn settings(pairs: &[(&str, &str)]) -> CloudSettings {
    let fields: std::collections::BTreeMap<String, String> = pairs
        .iter()
        .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
        .collect();
    CloudSettings::from_fields(&fields)
}

fn file_config() -> FileConfig {
    FileConfig {
        server_url: "wss://file.example/ws".into(),
        identifier: "FILE-ID".into(),
        token: "file-token".into(),
        environment: "production".into(),
    }
}

#[test]
fn cloud_settings_are_authoritative_when_enabled_key_is_present() {
    let cloud = settings(&[
        ("cloud.enabled", "true"),
        ("cloud.server-url", "wss://settings.example/ws"),
        ("cloud.identifier", "SETTINGS-ID"),
        ("cloud.token", "settings-token"),
    ]);
    let endpoint = resolve_endpoint(&FileConfig::default(), &file_config(), &cloud);
    assert!(endpoint.is_complete());
    assert_eq!(endpoint.server_url, "wss://settings.example/ws");
    assert_eq!(endpoint.identifier, "SETTINGS-ID");
    assert_eq!(endpoint.token, "settings-token");
}

#[test]
fn non_empty_cli_values_override_settings_and_file() {
    let cloud = settings(&[
        ("cloud.enabled", "true"),
        ("cloud.server-url", "wss://settings.example/ws"),
        ("cloud.identifier", "SETTINGS-ID"),
        ("cloud.token", "settings-token"),
    ]);
    let cli = FileConfig {
        server_url: "wss://cli.example/ws".into(),
        identifier: String::new(),
        token: "cli-token".into(),
        environment: String::new(),
    };
    let endpoint = resolve_endpoint(&cli, &file_config(), &cloud);
    assert_eq!(endpoint.server_url, "wss://cli.example/ws");
    assert_eq!(endpoint.identifier, "SETTINGS-ID");
    assert_eq!(endpoint.token, "cli-token");
}

#[test]
fn cloud_enabled_false_disables_even_with_cli_and_file_values() {
    let cloud = settings(&[
        ("cloud.enabled", "false"),
        ("cloud.server-url", "wss://settings.example/ws"),
        ("cloud.identifier", "SETTINGS-ID"),
        ("cloud.token", "settings-token"),
    ]);
    let cli = FileConfig {
        server_url: "wss://cli.example/ws".into(),
        identifier: "CLI-ID".into(),
        token: "cli-token".into(),
        environment: String::new(),
    };
    let endpoint = resolve_endpoint(&cli, &file_config(), &cloud);
    assert!(!endpoint.enabled);
    assert!(!endpoint.is_complete());
}

#[test]
fn enabled_settings_with_a_missing_required_field_are_disabled() {
    for missing in ["server-url", "identifier", "token"] {
        let mut pairs = vec![
            ("cloud.enabled", "true"),
            ("cloud.server-url", "wss://settings.example/ws"),
            ("cloud.identifier", "SETTINGS-ID"),
            ("cloud.token", "settings-token"),
        ];
        pairs.retain(|(key, _)| *key != format!("cloud.{missing}"));
        let cloud = settings(&pairs);
        let endpoint = resolve_endpoint(&FileConfig::default(), &file_config(), &cloud);
        assert!(!endpoint.enabled, "missing {missing} must disable it");
        assert!(!endpoint.is_complete());
    }
}

#[test]
fn absent_cloud_enabled_falls_back_to_yaml_with_cli_overrides() {
    let cloud = settings(&[("cloud.server-url", "wss://ignored.example/ws")]);
    assert!(!cloud.present, "cloud.enabled absence selects YAML mode");
    let endpoint = resolve_endpoint(&FileConfig::default(), &file_config(), &cloud);
    assert_eq!(endpoint.server_url, "wss://file.example/ws");
    assert_eq!(endpoint.identifier, "FILE-ID");
    assert_eq!(endpoint.token, "file-token");

    let cli = FileConfig {
        server_url: String::new(),
        identifier: "CLI-ID".into(),
        token: String::new(),
        environment: String::new(),
    };
    let endpoint = resolve_endpoint(&cli, &file_config(), &cloud);
    assert_eq!(endpoint.server_url, "wss://file.example/ws");
    assert_eq!(endpoint.identifier, "CLI-ID");
    assert_eq!(endpoint.token, "file-token");
}

#[test]
fn cloud_enabled_is_true_only_for_the_exact_lowercase_value() {
    let cloud = settings(&[("cloud.enabled", "TRUE")]);
    assert!(cloud.present);
    assert!(!cloud.enabled);
    let cloud = settings(&[("cloud.enabled", "true")]);
    assert!(cloud.enabled);
}

#[derive(Default)]
struct MockBus {
    settings: std::collections::BTreeMap<String, scootie_bus::broker::Val>,
    fail_push: bool,
}

impl scootie_bus::StateBus for MockBus {
    fn state_get(
        &mut self,
        key: scootie_bus::state_keys_capnp::StateKey,
    ) -> Result<std::collections::BTreeMap<String, scootie_bus::broker::Val>, scootie_bus::BusError>
    {
        if key == scootie_bus::state_keys_capnp::StateKey::Settings {
            Ok(self.settings.clone())
        } else {
            Ok(Default::default())
        }
    }

    fn state_push(
        &mut self,
        key: scootie_bus::state_keys_capnp::StateKey,
        fields: &[(String, scootie_bus::broker::Val)],
    ) -> Result<Vec<String>, scootie_bus::BusError> {
        if self.fail_push {
            return Err(scootie_bus::BusError::Broker("push failed".into()));
        }
        if key == scootie_bus::state_keys_capnp::StateKey::Settings {
            for (name, value) in fields {
                self.settings.insert(name.clone(), value.clone());
            }
        }
        Ok(fields.iter().map(|(name, _)| name.clone()).collect())
    }
}

struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "scootie-telemetry-config-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    fn legacy(&self) -> std::path::PathBuf {
        self.0.join("uplink.yaml")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn legacy_config_is_seeded_into_bus_settings_and_renamed() {
    let dir = TempDir::new("migrate");
    let legacy = dir.legacy();
    let original = "environment: production\nuplink:\n  server_url: wss://legacy.example/ws\nscooter:\n  identifier: LEGACY-1\n  token: legacy-token\n";
    std::fs::write(&legacy, original).unwrap();
    let mut bus = MockBus::default();

    assert!(migrate_legacy_config(&mut bus, &legacy).unwrap());
    assert_eq!(
        bus.settings.get("cloud.enabled").map(ToString::to_string),
        Some("true".to_string())
    );
    assert_eq!(
        bus.settings
            .get("cloud.identifier")
            .map(ToString::to_string),
        Some("LEGACY-1".to_string())
    );
    assert_eq!(
        bus.settings
            .get("cloud.server-url")
            .map(ToString::to_string),
        Some("wss://legacy.example/ws".to_string())
    );
    assert_eq!(
        bus.settings.get("cloud.token").map(ToString::to_string),
        Some("legacy-token".to_string())
    );
    assert!(
        !legacy.exists(),
        "legacy file must be renamed after seeding"
    );
    let migrated = migrated_path(&legacy);
    assert_eq!(migrated.file_name().unwrap(), "uplink.yaml.migrated");
    assert_eq!(std::fs::read_to_string(migrated).unwrap(), original);

    // The settings now carry cloud.enabled, so a second run is a no-op even if
    // the old file were put back.
    std::fs::write(&legacy, original).unwrap();
    assert!(!migrate_legacy_config(&mut bus, &legacy).unwrap());
    assert!(legacy.exists(), "legacy file is ignored when settings win");
}

#[test]
fn existing_cloud_enabled_ignores_legacy_file() {
    let dir = TempDir::new("existing");
    let legacy = dir.legacy();
    std::fs::write(&legacy, "uplink:\n  server_url: wss://old/ws\n").unwrap();
    let mut bus = MockBus::default();
    bus.settings.insert(
        "cloud.enabled".into(),
        scootie_bus::broker::Val::Text("false".into()),
    );
    assert!(!migrate_legacy_config(&mut bus, &legacy).unwrap());
    assert!(legacy.exists());
    assert!(!migrated_path(&legacy).exists());
    assert_eq!(
        bus.settings.get("cloud.enabled").map(ToString::to_string),
        Some("false".to_string())
    );
    assert!(!bus.settings.contains_key("cloud.server-url"));
}

#[test]
fn missing_legacy_file_is_a_noop_and_failed_seed_keeps_it() {
    let dir = TempDir::new("missing");
    let mut bus = MockBus::default();
    assert!(!migrate_legacy_config(&mut bus, &dir.legacy()).unwrap());
    assert!(bus.settings.is_empty());

    let legacy = dir.legacy();
    std::fs::write(&legacy, "uplink:\n  server_url: ws://keep/ws\n").unwrap();
    let mut failing = MockBus {
        fail_push: true,
        ..MockBus::default()
    };
    assert!(migrate_legacy_config(&mut failing, &legacy).is_err());
    assert!(
        legacy.exists(),
        "a failed settings seed must not remove the legacy file"
    );
    assert!(!migrated_path(&legacy).exists());
}
