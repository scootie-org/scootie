use super::*;

#[test]
fn auth_frame_carries_the_credentials_and_requested_protocol_version() {
    let f = auth("VEHICLE-1", "tok", "1.2.3", 1, 0);
    assert_eq!(
        f,
        "{\"type\":\"auth\",\"client\":\"scootie-uplink\",\"version\":\"1.2.3\",\
             \"identifier\":\"VEHICLE-1\",\"token\":\"tok\",\"protocol_version\":1,\
             \"timestamp\":\"1970-01-01T00:00:00.000Z\"}"
    );
    let legacy = auth("VEHICLE-1", "tok", "1.2.3", 0, 0);
    assert!(legacy.contains("\"protocol_version\":0"));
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
fn parses_auth_response_config_update_keepalive_and_ack() {
    assert_eq!(
        parse_inbound("{\"type\":\"auth_response\",\"status\":\"success\"}").expect("parse"),
        Inbound::AuthResponse {
            status: "success".to_string(),
            error: String::new(),
            protocol_version: 0,
        }
    );
    assert_eq!(
        parse_inbound(
            "{\"type\":\"auth_response\",\"status\":\"success\",\"protocol_version\":1,\"encoding\":\"binary\"}"
        )
        .expect("parse"),
        Inbound::AuthResponse {
            status: "success".to_string(),
            error: String::new(),
            protocol_version: 1,
        }
    );
    assert_eq!(
        parse_inbound("{\"type\":\"keepalive\"}").expect("parse"),
        Inbound::Keepalive
    );
    assert_eq!(
        parse_inbound("{\"type\":\"ack\",\"ack\":17}").expect("parse"),
        Inbound::Ack { ack: 17 }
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

#[test]
fn binary_command_parses_params_json_and_empty_params_default_to_object() {
    let command = crate::codec::Command {
        request_id: "r1".into(),
        command: "honk".into(),
        params_json: br#"{"duration":1500}"#.to_vec(),
    };
    let inner = crate::codec::encode_command(&command);
    let frame = crate::codec::encode_frame(crate::codec::FrameType::Command, 0, 1, &inner);
    match parse_binary(&frame).expect("parse") {
        Inbound::Command {
            request_id,
            command,
            params,
        } => {
            assert_eq!(request_id, "r1");
            assert_eq!(command, "honk");
            assert_eq!(params.get("duration").and_then(Json::as_f64), Some(1500.0));
        }
        other => panic!("wrong inbound: {other:?}"),
    }

    let command = crate::codec::Command {
        request_id: "r2".into(),
        command: "ping".into(),
        params_json: Vec::new(),
    };
    let inner = crate::codec::encode_command(&command);
    let frame = crate::codec::encode_frame(crate::codec::FrameType::Command, 0, 1, &inner);
    match parse_binary(&frame).expect("parse") {
        Inbound::Command { params, .. } => assert!(params.is_object()),
        other => panic!("wrong inbound: {other:?}"),
    }
}

#[test]
fn binary_keepalive_ack_and_errors_parse() {
    let keepalive = keepalive_binary(123);
    assert_eq!(parse_binary(&keepalive).unwrap(), Inbound::Keepalive);

    let ack = crate::codec::encode_frame(crate::codec::FrameType::Ack, 55, 0, &[]);
    assert_eq!(parse_binary(&ack).unwrap(), Inbound::Ack { ack: 55 });

    assert!(parse_binary(&[0xff, 0xff]).is_err());

    let wrong_version = crate::codec::encode_envelope(&crate::codec::Envelope {
        version: 9,
        frame_type: crate::codec::FrameType::Keepalive,
        flags: 0,
        ack: 0,
        ts_ms: 0,
        data: Vec::new(),
    });
    assert!(parse_binary(&wrong_version).is_err());
}
