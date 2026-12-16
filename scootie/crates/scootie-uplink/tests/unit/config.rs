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
