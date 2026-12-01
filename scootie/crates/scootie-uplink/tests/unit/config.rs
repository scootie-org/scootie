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
redis_url: localhost:6379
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
