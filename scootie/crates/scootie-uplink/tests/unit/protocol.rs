use super::*;

#[test]
fn auth_frame_carries_the_credentials_and_protocol_version() {
    let f = auth("VEHICLE-1", "tok", "1.2.3", 0);
    assert_eq!(
        f,
        "{\"type\":\"auth\",\"client\":\"scootie-uplink\",\"version\":\"1.2.3\",\
             \"identifier\":\"VEHICLE-1\",\"token\":\"tok\",\"protocol_version\":0,\
             \"timestamp\":\"1970-01-01T00:00:00.000Z\"}"
    );
}

#[test]
fn timestamp_is_rfc3339_and_deterministic() {
    assert_eq!(timestamp(0), "1970-01-01T00:00:00.000Z");
    assert_eq!(
        timestamp(86_400_000 + 3_661_007),
        "1970-01-02T01:01:01.007Z"
    );
}

#[test]
fn parses_a_command_with_params() {
    let f = "{\"type\":\"command\",\"request_id\":\"r9\",\"command\":\"honk\",\
                 \"params\":{\"duration\":1500}}";
    match parse_inbound(f).expect("parse") {
        Inbound::Command {
            request_id,
            command,
            params,
        } => {
            assert_eq!(request_id, "r9");
            assert_eq!(command, "honk");
            assert_eq!(params.get("duration").and_then(Json::as_f64), Some(1500.0));
        }
        other => panic!("wrong inbound: {other:?}"),
    }
}

#[test]
fn parses_auth_response_config_update_and_keepalive() {
    assert_eq!(
        parse_inbound("{\"type\":\"auth_response\",\"status\":\"success\"}").expect("parse"),
        Inbound::AuthResponse {
            status: "success".to_string(),
            error: String::new()
        }
    );
    assert_eq!(
        parse_inbound("{\"type\":\"keepalive\"}").expect("parse"),
        Inbound::Keepalive
    );
    match parse_inbound("{\"type\":\"config_update\",\"deltas\":{\"a\":\"b\"},\"restart\":true}")
        .expect("parse")
    {
        Inbound::ConfigUpdate { deltas, restart } => {
            assert_eq!(deltas, vec![("a".to_string(), "b".to_string())]);
            assert!(restart);
        }
        other => panic!("wrong inbound: {other:?}"),
    }
}

#[test]
fn a_malformed_or_typeless_frame_is_an_error() {
    assert!(parse_inbound("{not json").is_err());
    assert!(parse_inbound("{\"no\":\"type\"}").is_err());
}
