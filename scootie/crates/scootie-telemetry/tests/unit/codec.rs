use super::*;
use crate::json::{Json, JsonObject};
use crate::protocol;

fn push_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn push_tag(out: &mut Vec<u8>, field: u32, wire: u8) {
    push_varint(out, ((field as u64) << 3) | wire as u64);
}

fn sample_state() -> State {
    State {
        hashes: vec![
            Hash {
                name: "vehicle".into(),
                fields: vec![
                    Field {
                        key: "state".into(),
                        value: "parked".into(),
                    },
                    Field {
                        key: "main-power".into(),
                        value: "true".into(),
                    },
                ],
            },
            Hash {
                name: "battery:0".into(),
                fields: vec![Field {
                    key: "charge".into(),
                    value: "87".into(),
                }],
            },
        ],
    }
}

fn sample_event(id: u64) -> Event {
    Event {
        id,
        name: "fault".into(),
        data: vec![
            Field {
                key: "group".into(),
                value: "engine".into(),
            },
            Field {
                key: "code".into(),
                value: "42".into(),
            },
        ],
        ts_ms: 1_700_000_000_123,
    }
}

#[test]
fn inner_messages_round_trip_through_the_wire_codec() {
    let state = sample_state();
    assert_eq!(decode_state(&encode_state(&state)).unwrap(), state);

    let delta = Delta {
        changes: vec![Hash {
            name: "vehicle".into(),
            fields: vec![Field {
                key: "state".into(),
                value: "ready".into(),
            }],
        }],
        removed: vec![Removed {
            hash: "battery:0".into(),
            field: "temperature".into(),
        }],
    };
    assert_eq!(decode_delta(&encode_delta(&delta)).unwrap(), delta);

    let event = sample_event(7);
    assert_eq!(decode_event(&encode_event(&event)).unwrap(), event);

    let batch = EventBatch {
        events: vec![sample_event(8), sample_event(9)],
    };
    assert_eq!(
        decode_event_batch(&encode_event_batch(&batch)).unwrap(),
        batch
    );

    let command = Command {
        request_id: "req-1".into(),
        command: "unlock".into(),
        params_json: br#"{"delay":5}"#.to_vec(),
    };
    assert_eq!(decode_command(&encode_command(&command)).unwrap(), command);

    let response = CommandResponse {
        request_id: "req-1".into(),
        status: "failed".into(),
        error: "busy".into(),
        data_json: br#"{"grant":{"id":"abcd"},"code":"x"}"#.to_vec(),
    };
    assert_eq!(
        decode_command_response(&encode_command_response(&response)).unwrap(),
        response
    );

    // Empty data_json is omitted from the wire; a response without field 4 decodes empty.
    let plain = CommandResponse {
        request_id: "req-1".into(),
        status: "success".into(),
        error: String::new(),
        data_json: Vec::new(),
    };
    let encoded = encode_command_response(&plain);
    assert_eq!(
        decode_command_response(&encoded).unwrap(),
        plain,
        "field 4 must be omitted when data_json is empty"
    );
    assert_eq!(encoded, encode_command_response(&plain));
    let encoded_without_data = {
        let mut out = Vec::new();
        write_string(&mut out, 1, "req-1");
        write_string(&mut out, 2, "success");
        out
    };
    assert_eq!(
        decode_command_response(&encoded_without_data)
            .unwrap()
            .data_json,
        Vec::<u8>::new()
    );

    // Envelope round-trip without compression.
    let inner = encode_state(&state);
    let frame = encode_frame(FrameType::State, 0, 1234, &inner);
    let (env, decoded) = decode_frame(&frame).unwrap();
    assert_eq!(env.version, ENVELOPE_VERSION);
    assert_eq!(env.frame_type, FrameType::State);
    assert_eq!(env.ts_ms, 1234);
    assert_eq!(env.ack, 0);
    assert_eq!(env.flags, 0);
    assert_eq!(decoded, inner);

    // ACK carries its id in the envelope and an empty payload.
    let ack = encode_frame(FrameType::Ack, 42, 0, &[]);
    let (env, decoded) = decode_frame(&ack).unwrap();
    assert_eq!(env.frame_type, FrameType::Ack);
    assert_eq!(env.ack, 42);
    assert!(decoded.is_empty());
}

#[test]
fn readers_skip_unknown_fields_of_wire_types_0_1_2_and_5() {
    let state = sample_state();
    let mut inner = encode_state(&state);
    push_tag(&mut inner, 99, 0);
    push_varint(&mut inner, 12345);
    push_tag(&mut inner, 100, 1);
    inner.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
    push_tag(&mut inner, 101, 2);
    push_varint(&mut inner, 2);
    inner.extend_from_slice(&[0xAA, 0xBB]);
    push_tag(&mut inner, 102, 5);
    inner.extend_from_slice(&[9, 8, 7, 6]);
    assert_eq!(decode_state(&inner).unwrap(), state);

    let mut frame = encode_frame(FrameType::State, 0, 99, &encode_state(&state));
    push_tag(&mut frame, 77, 0);
    push_varint(&mut frame, 5);
    push_tag(&mut frame, 78, 1);
    frame.extend_from_slice(&[0; 8]);
    push_tag(&mut frame, 79, 2);
    push_varint(&mut frame, 2);
    frame.extend_from_slice(&[1, 2]);
    push_tag(&mut frame, 80, 5);
    frame.extend_from_slice(&[0; 4]);
    let (env, decoded) = decode_frame(&frame).unwrap();
    assert_eq!(env.frame_type, FrameType::State);
    assert_eq!(decode_state(&decoded).unwrap(), state);

    // Unsupported group wire type (3) is rejected.
    let mut bad = encode_frame(FrameType::Ack, 0, 0, &[]);
    push_tag(&mut bad, 90, 3);
    assert!(decode_envelope(&bad).is_err());
}

#[test]
fn compression_starts_above_256_bytes_and_round_trips() {
    let uncompressed = vec![b'a'; COMPRESS_THRESHOLD];
    let frame = encode_frame(FrameType::Keepalive, 0, 0, &uncompressed);
    let env = decode_envelope(&frame).unwrap();
    assert_eq!(env.flags & FLAG_ZLIB, 0);
    assert_eq!(env.data.len(), COMPRESS_THRESHOLD);
    let (_, decoded) = decode_frame(&frame).unwrap();
    assert_eq!(decoded, uncompressed);

    let compressible = vec![b'a'; COMPRESS_THRESHOLD + 1];
    let frame = encode_frame(FrameType::Keepalive, 0, 0, &compressible);
    let env = decode_envelope(&frame).unwrap();
    assert_ne!(env.flags & FLAG_ZLIB, 0);
    assert!(env.data.len() < compressible.len());
    let (_, decoded) = decode_frame(&frame).unwrap();
    assert_eq!(decoded, compressible);
}

#[test]
fn decompression_limit_rejects_zlib_bombs_and_oversized_payloads() {
    let bomb = vec![0u8; MAX_PAYLOAD + 1024];
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(&bomb).unwrap();
    let compressed = encoder.finish().unwrap();
    assert!(compressed.len() < 16 * 1024, "bomb should be tiny");
    let envelope = Envelope {
        version: ENVELOPE_VERSION,
        frame_type: FrameType::Ack,
        flags: FLAG_ZLIB,
        ack: 0,
        ts_ms: 0,
        data: compressed,
    };
    let encoded = encode_envelope(&envelope);
    let err = decode_frame(&encoded).unwrap_err();
    assert!(err.contains("limit"), "{err}");

    let oversized = Envelope {
        version: ENVELOPE_VERSION,
        frame_type: FrameType::Ack,
        flags: 0,
        ack: 0,
        ts_ms: 0,
        data: vec![0u8; MAX_PAYLOAD + 1],
    };
    let err = decode_frame(&encode_envelope(&oversized)).unwrap_err();
    assert!(err.contains("limit"), "{err}");
}

fn big_state_json() -> Json {
    let mut data = Json::obj();
    for slot in 0..4 {
        let mut fields = Json::obj();
        for i in 0..8 {
            fields = fields.set(
                &format!("sensor-{i}"),
                Json::str(format!("value-{slot}-{i}-0123456789")),
            );
        }
        data = data.set(&format!("hash:{slot}"), fields);
    }
    let mut meta = Json::obj();
    meta = meta
        .set("build-version", Json::str("v1.9.0"))
        .set("environment", Json::str("production"))
        .set("identifier", Json::str("VEHICLE-0001"));
    data.set("meta", meta)
}

#[test]
fn malformed_field_numbers_and_uint32_overflows_are_rejected() {
    fn varint(mut value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        while value >= 0x80 {
            out.push((value as u8) | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
        out
    }

    let mut huge_tag = vec![];
    huge_tag.extend(varint(((1u64 << 32) + 2) << 3));
    assert!(
        decode_frame(&huge_tag)
            .unwrap_err()
            .contains("field number"),
        "field numbers wider than 29 bits must not truncate into valid fields"
    );

    let mut huge_version = vec![0x08];
    huge_version.extend(varint((1u64 << 32) + 1));
    assert!(
        decode_frame(&huge_version)
            .unwrap_err()
            .contains("overflow"),
        "uint32 envelope fields must reject values wider than 32 bits"
    );
}

#[test]
fn binary_frames_are_measurably_smaller_than_json_fixtures() {
    let data = big_state_json();
    let json_state = protocol::state(data.clone(), 1_700_000_000_000);
    let bin_state = protocol::state_binary(&data, 1_700_000_000_000);
    assert!(
        bin_state.len() * 100 < json_state.len() * 70,
        "state binary {} vs json {}",
        bin_state.len(),
        json_state.len()
    );

    let mut changes = Json::obj();
    for slot in 0..4 {
        let mut fields = Json::obj();
        for i in 0..4 {
            fields = fields.set(
                &format!("sensor-{i}"),
                Json::str(format!("changed-{slot}-{i}-0123456789")),
            );
        }
        changes = changes.set(&format!("hash:{slot}"), fields);
    }
    let removed = vec!["hash:0.sensor-9".to_string()];
    let json_delta = protocol::telemetry_delta(changes.clone(), &removed, 1_700_000_000_000);
    let bin_delta = protocol::telemetry_delta_binary(&changes, &removed, 1_700_000_000_000);
    assert!(
        bin_delta.len() * 100 < json_delta.len() * 70,
        "delta binary {} vs json {}",
        bin_delta.len(),
        json_delta.len()
    );

    let events: Vec<Event> = (1..=12)
        .map(|id| Event {
            id,
            name: "fault".into(),
            data: vec![
                Field {
                    key: "group".into(),
                    value: "engine".into(),
                },
                Field {
                    key: "code".into(),
                    value: (40 + id).to_string(),
                },
                Field {
                    key: "active".into(),
                    value: "true".into(),
                },
            ],
            ts_ms: 1_700_000_000_000 + id,
        })
        .collect();
    let json_events: String = events
        .iter()
        .map(|event| {
            let mut data = Json::obj();
            for field in &event.data {
                data = data.set(&field.key, Json::str(field.value.clone()));
            }
            protocol::event(&event.name, data, event.ts_ms)
        })
        .collect();
    let bin_events = protocol::event_batch_binary(&events, 1_700_000_000_000);
    assert!(
        bin_events.len() * 100 < json_events.len() * 70,
        "event batch binary {} vs json {}",
        bin_events.len(),
        json_events.len()
    );
}

#[test]
fn history_batch_and_ack_follow_the_contract_layout() {
    assert_eq!(FrameType::from_u32(8), Some(FrameType::HistoryBatch));
    assert_eq!(FrameType::from_u32(9), Some(FrameType::HistoryAck));
    let records: Vec<u8> = (0..110).map(|i| i as u8).collect();
    let batch = HistoryBatch {
        start_cursor: 0x0102_0304_0506_0708,
        records: records.clone(),
    };
    let inner = encode_history_batch(&batch);
    assert_eq!(inner.len(), 10 + 2 * 55);
    assert_eq!(&inner[0..8], &batch.start_cursor.to_le_bytes());
    assert_eq!(&inner[8..10], &2u16.to_le_bytes());
    assert_eq!(&inner[10..], records.as_slice());
    assert_eq!(decode_history_batch(&inner).unwrap(), batch);
    assert!(decode_history_batch(&inner[..9]).is_err());
    assert!(decode_history_batch(&inner[..inner.len() - 1]).is_err());

    let frame = encode_frame(FrameType::HistoryBatch, 0, 77, &inner);
    let (env, decoded) = decode_frame(&frame).unwrap();
    assert_eq!(env.frame_type, FrameType::HistoryBatch);
    assert_eq!(env.ts_ms, 77);
    assert_eq!(decode_history_batch(&decoded).unwrap(), batch);

    let ack = HistoryAck { end_cursor: 9532 };
    assert_eq!(encode_history_ack(&ack), 9532u64.to_le_bytes().to_vec());
    assert_eq!(decode_history_ack(&encode_history_ack(&ack)).unwrap(), ack);
    assert!(decode_history_ack(&[0; 7]).is_err());
}
