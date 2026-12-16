//! The uplink WebSocket wire protocol.
//!
//! Client→server frames are built from the service's virtual clock so a run is
//! deterministic; server→client frames are parsed and turned into [`Inbound`].
//! Version 0 is JSON text through [`crate::json`]; version 1 is the binary
//! envelope from [`crate::codec`].

use crate::codec::{self, Delta, EventBatch, Field, FrameType, Hash, Removed, State};
use crate::json::{Json, JsonObject};

const CLIENT: &str = "scootie-telemetry";
/// New firmware requests v1 first and falls back to v0 on rejection.
pub const DEFAULT_PROTOCOL_VERSION: u32 = 1;

/// RFC3339 UTC for `now_ms` milliseconds since the epoch. The service's clock is
/// virtual, so the same run always produces the same frames.
pub fn timestamp(now_ms: u64) -> String {
    let secs = now_ms / 1000;
    let ms = now_ms % 1000;
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (y, mo, d) = civil_from_days(days);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}.{ms:03}Z")
}

/// Days since the Unix epoch → (year, month, day). Hinnant's civil algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// The `auth` frame: identifier + token and the requested protocol version.
pub fn auth(
    identifier: &str,
    token: &str,
    version: &str,
    protocol_version: u32,
    now_ms: u64,
) -> String {
    Json::obj()
        .set("type", Json::str("auth"))
        .set("client", Json::str(CLIENT))
        .set("version", Json::str(version))
        .set("identifier", Json::str(identifier))
        .set("token", Json::str(token))
        .set("protocol_version", Json::from(protocol_version))
        .set("timestamp", Json::str(timestamp(now_ms)))
        .to_string()
}

pub fn keepalive(now_ms: u64) -> String {
    Json::obj()
        .set("type", Json::str("keepalive"))
        .set("timestamp", Json::str(timestamp(now_ms)))
        .to_string()
}

pub fn state(data: Json, now_ms: u64) -> String {
    Json::obj()
        .set("type", Json::str("state"))
        .set("data", data)
        .set("timestamp", Json::str(timestamp(now_ms)))
        .to_string()
}

pub fn telemetry_delta(changes: Json, removed: &[String], now_ms: u64) -> String {
    let removed = removed.iter().map(Json::str).collect();
    Json::obj()
        .set("type", Json::str("telemetry_delta"))
        .set("changes", changes)
        .set("removed", Json::Array(removed))
        .set("timestamp", Json::str(timestamp(now_ms)))
        .to_string()
}

pub fn event(event: &str, data: Json, now_ms: u64) -> String {
    Json::obj()
        .set("type", Json::str("event"))
        .set("event", Json::str(event))
        .set("data", data)
        .set("timestamp", Json::str(timestamp(now_ms)))
        .to_string()
}

pub fn command_response(
    request_id: &str,
    status: &str,
    error: Option<&str>,
    data: Option<&Json>,
    now_ms: u64,
) -> String {
    let mut m = Json::obj()
        .set("type", Json::str("command_response"))
        .set("request_id", Json::str(request_id))
        .set("status", Json::str(status));
    if let Some(e) = error {
        m = m.set("error", Json::str(e));
    }
    if let Some(data) = data {
        m = m.set("data", data.clone());
    }
    m.set("timestamp", Json::str(timestamp(now_ms))).to_string()
}

// --------------------------------------------------------------- v1 binary

fn json_value_string(value: &Json) -> String {
    match value {
        Json::String(s) => s.clone(),
        Json::Null => String::new(),
        other => other.to_string(),
    }
}

/// Flatten a JSON object into repeated `Field` entries. Scalars keep their
/// string form; nested values serialize as JSON text.
pub fn json_to_fields(value: &Json) -> Vec<Field> {
    match value {
        Json::Object(map) => map
            .iter()
            .map(|(key, value)| Field {
                key: key.clone(),
                value: json_value_string(value),
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn hashes_from_json(data: &Json) -> Vec<Hash> {
    match data {
        Json::Object(map) => map
            .iter()
            .filter_map(|(name, value)| match value {
                Json::Object(_) => Some(Hash {
                    name: name.clone(),
                    fields: json_to_fields(value),
                }),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn state_message(data: &Json) -> State {
    State {
        hashes: hashes_from_json(data),
    }
}

pub fn state_binary(data: &Json, now_ms: u64) -> Vec<u8> {
    let inner = codec::encode_state(&state_message(data));
    codec::encode_frame(FrameType::State, 0, now_ms, &inner)
}

pub fn telemetry_delta_binary(changes: &Json, removed: &[String], now_ms: u64) -> Vec<u8> {
    let delta = Delta {
        changes: hashes_from_json(changes),
        removed: removed
            .iter()
            .map(|path| match path.split_once('.') {
                Some((hash, field)) => Removed {
                    hash: hash.to_string(),
                    field: field.to_string(),
                },
                None => Removed {
                    hash: path.clone(),
                    field: String::new(),
                },
            })
            .collect(),
    };
    let inner = codec::encode_delta(&delta);
    codec::encode_frame(FrameType::Delta, 0, now_ms, &inner)
}

pub fn event_batch_binary(events: &[codec::Event], now_ms: u64) -> Vec<u8> {
    let batch = EventBatch {
        events: events.to_vec(),
    };
    let inner = codec::encode_event_batch(&batch);
    codec::encode_frame(FrameType::EventBatch, 0, now_ms, &inner)
}

pub fn command_response_binary(
    request_id: &str,
    status: &str,
    error: Option<&str>,
    data: Option<&Json>,
    now_ms: u64,
) -> Vec<u8> {
    let data_json = match data {
        Some(value) => serde_json::to_vec(value).unwrap_or_default(),
        None => Vec::new(),
    };
    let response = codec::CommandResponse {
        request_id: request_id.to_string(),
        status: status.to_string(),
        error: error.unwrap_or("").to_string(),
        data_json,
    };
    let inner = codec::encode_command_response(&response);
    codec::encode_frame(FrameType::CommandResponse, 0, now_ms, &inner)
}

pub fn keepalive_binary(now_ms: u64) -> Vec<u8> {
    codec::encode_frame(FrameType::Keepalive, 0, now_ms, &[])
}

pub fn history_batch_binary(start_cursor: u64, records: &[u8], now_ms: u64) -> Vec<u8> {
    let batch = codec::HistoryBatch {
        start_cursor,
        records: records.to_vec(),
    };
    let inner = codec::encode_history_batch(&batch);
    codec::encode_frame(FrameType::HistoryBatch, 0, now_ms, &inner)
}

pub fn history_ack_binary(end_cursor: u64, now_ms: u64) -> Vec<u8> {
    let ack = codec::HistoryAck { end_cursor };
    let inner = codec::encode_history_ack(&ack);
    codec::encode_frame(FrameType::HistoryAck, 0, now_ms, &inner)
}

/// Decode a server→client binary frame. Unknown field numbers and unknown
/// wire types 0/1/2/5 are skipped by the codec.
pub fn parse_binary(frame: &[u8]) -> Result<Inbound, String> {
    let (envelope, inner) = codec::decode_frame(frame)?;
    if envelope.version != codec::ENVELOPE_VERSION {
        return Err(format!(
            "unsupported binary envelope version {}",
            envelope.version
        ));
    }
    match envelope.frame_type {
        FrameType::Command => {
            let command = codec::decode_command(&inner)?;
            let params = if command.params_json.is_empty() {
                Json::obj()
            } else {
                let text = std::str::from_utf8(&command.params_json)
                    .map_err(|e| format!("command params_json is not utf-8: {e}"))?;
                crate::json::parse(text)?
            };
            Ok(Inbound::Command {
                request_id: command.request_id,
                command: command.command,
                params,
            })
        }
        FrameType::Keepalive => Ok(Inbound::Keepalive),
        FrameType::Ack => Ok(Inbound::Ack { ack: envelope.ack }),
        FrameType::HistoryBatch => {
            let batch = codec::decode_history_batch(&inner)?;
            Ok(Inbound::HistoryBatch {
                start_cursor: batch.start_cursor,
                records: batch.records,
            })
        }
        FrameType::HistoryAck => {
            let ack = codec::decode_history_ack(&inner)?;
            Ok(Inbound::HistoryAck {
                end_cursor: ack.end_cursor,
            })
        }
        other => Ok(Inbound::Unknown(format!("binary:{other:?}"))),
    }
}

// --------------------------------------------------------------- v0 inbound

/// A parsed server→client frame.
#[derive(Clone, Debug, PartialEq)]
pub enum Inbound {
    AuthResponse {
        status: String,
        error: String,
        protocol_version: u32,
    },
    Command {
        request_id: String,
        command: String,
        params: Json,
    },
    ConfigUpdate {
        deltas: Vec<(String, String)>,
        restart: bool,
    },
    Keepalive,
    Ack {
        ack: u64,
    },
    HistoryBatch {
        start_cursor: u64,
        records: Vec<u8>,
    },
    HistoryAck {
        end_cursor: u64,
    },
    Unknown(String),
}

/// Parse a JSON server frame. Malformed JSON is a protocol error, not a panic.
pub fn parse_inbound(frame: &str) -> Result<Inbound, String> {
    let v = crate::json::parse(frame)?;
    let ty = v
        .get("type")
        .and_then(Json::as_str)
        .ok_or_else(|| "frame has no string `type`".to_string())?;
    Ok(match ty {
        "auth_response" => Inbound::AuthResponse {
            status: v
                .get("status")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_string(),
            error: v
                .get("error")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_string(),
            protocol_version: v
                .get("protocol_version")
                .and_then(Json::as_u64)
                .unwrap_or(0) as u32,
        },
        "command" => Inbound::Command {
            request_id: v
                .get("request_id")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_string(),
            command: v
                .get("command")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_string(),
            params: v.get("params").cloned().unwrap_or(Json::obj()),
        },
        "config_update" => {
            let deltas = match v.get("deltas") {
                Some(Json::Object(m)) => m
                    .iter()
                    .filter_map(|(k, val)| val.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect(),
                _ => Vec::new(),
            };
            Inbound::ConfigUpdate {
                deltas,
                restart: v.get("restart").and_then(Json::as_bool).unwrap_or(false),
            }
        }
        "keepalive" => Inbound::Keepalive,
        "ack" => Inbound::Ack {
            ack: v.get("ack").and_then(Json::as_u64).unwrap_or(0),
        },
        other => Inbound::Unknown(other.to_string()),
    })
}

#[cfg(test)]
#[path = "../tests/unit/protocol.rs"]
mod tests;
