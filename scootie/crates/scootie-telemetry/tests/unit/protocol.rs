use super::*;

#[test]
fn auth_frame_carries_the_credentials_and_requested_protocol_version() {
    let f = auth("VEHICLE-1", "tok", "1.2.3", 1, 0);
    assert_eq!(
        f,
        "{\"type\":\"auth\",\"client\":\"scootie-telemetry\",\"version\":\"1.2.3\",\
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
fn command_response_carries_optional_json_data() {
    let data = Json::obj()
        .set("code", Json::str("scootie-access:1:x"))
        .set("grant", Json::obj().set("id", Json::str("abcd")));
    let frame = command_response("req-1", "success", None, Some(&data), 5);
    assert!(frame.contains("\"type\":\"command_response\""), "{frame}");
    assert!(frame.contains("\"status\":\"success\""), "{frame}");
    assert!(
        frame.contains("\"data\":{\"code\":\"scootie-access:1:x\",\"grant\":{\"id\":\"abcd\"}}"),
        "{frame}"
    );
    let plain = command_response("req-2", "success", None, None, 5);
    assert!(!plain.contains("\"data\""), "{plain}");

    let binary = command_response_binary("req-3", "success", None, Some(&data), 5);
    let (env, inner) = crate::codec::decode_frame(&binary).unwrap();
    assert_eq!(env.frame_type, crate::codec::FrameType::CommandResponse);
    let response = crate::codec::decode_command_response(&inner).unwrap();
    assert_eq!(response.request_id, "req-3");
    assert_eq!(response.status, "success");
    assert_eq!(
        serde_json::from_slice::<Json>(&response.data_json).unwrap(),
        data
    );

    let binary_plain = command_response_binary("req-4", "failed", Some("nope"), None, 5);
    let (_, inner) = crate::codec::decode_frame(&binary_plain).unwrap();
    let response = crate::codec::decode_command_response(&inner).unwrap();
    assert_eq!(response.error, "nope");
    assert!(response.data_json.is_empty());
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

#[test]
fn binary_history_batch_and_ack_parse() {
    let records: Vec<u8> = (0..110).map(|i| (i * 3) as u8).collect();
    let frame = history_batch_binary(42, &records, 1234);
    let (env, inner) = crate::codec::decode_frame(&frame).unwrap();
    assert_eq!(env.frame_type, crate::codec::FrameType::HistoryBatch);
    assert_eq!(env.ts_ms, 1234);
    let batch = crate::codec::decode_history_batch(&inner).unwrap();
    assert_eq!(batch.start_cursor, 42);
    assert_eq!(batch.records, records);
    assert_eq!(
        parse_binary(&frame).unwrap(),
        Inbound::HistoryBatch {
            start_cursor: 42,
            records,
        }
    );

    let ack = history_ack_binary(99, 4321);
    let (env, inner) = crate::codec::decode_frame(&ack).unwrap();
    assert_eq!(env.frame_type, crate::codec::FrameType::HistoryAck);
    assert_eq!(
        crate::codec::decode_history_ack(&inner).unwrap().end_cursor,
        99
    );
    assert_eq!(
        parse_binary(&ack).unwrap(),
        Inbound::HistoryAck { end_cursor: 99 }
    );
}
