//! The uplink WebSocket wire protocol.
//!
//! Client→server frames are built from the service's virtual clock so a run is
//! deterministic; server→client frames are parsed and turned into [`Inbound`].
//! Serialization uses serde_json through [`crate::json`].

use crate::json::{Json, JsonObject};

const CLIENT: &str = "scootie-uplink";
const PROTOCOL_VERSION: i64 = 0;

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

/// The `auth` frame: identifier + token, protocol version 0.
pub fn auth(identifier: &str, token: &str, version: &str, now_ms: u64) -> String {
    Json::obj()
        .set("type", Json::str("auth"))
        .set("client", Json::str(CLIENT))
        .set("version", Json::str(version))
        .set("identifier", Json::str(identifier))
        .set("token", Json::str(token))
        .set("protocol_version", Json::from(PROTOCOL_VERSION))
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

/// `telemetry_batch` for the buffered snapshots drained after a reconnect. Each
/// snapshot keeps its own collection timestamp.
pub fn telemetry_batch(snapshots: &[(Json, String)], now_ms: u64) -> String {
    let snaps = snapshots
        .iter()
        .map(|(data, ts)| {
            Json::obj()
                .set("data", data.clone())
                .set("timestamp", Json::str(ts.clone()))
        })
        .collect();
    Json::obj()
        .set("type", Json::str("telemetry_batch"))
        .set("snapshots", Json::Array(snaps))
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
    now_ms: u64,
) -> String {
    let mut m = Json::obj()
        .set("type", Json::str("command_response"))
        .set("request_id", Json::str(request_id))
        .set("status", Json::str(status));
    if let Some(e) = error {
        m = m.set("error", Json::str(e));
    }
    m.set("timestamp", Json::str(timestamp(now_ms))).to_string()
}

/// A parsed server→client frame.
#[derive(Clone, Debug, PartialEq)]
pub enum Inbound {
    AuthResponse {
        status: String,
        error: String,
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
    Unknown(String),
}

/// Parse a server frame. Malformed JSON is a protocol error, not a panic.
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
        other => Inbound::Unknown(other.to_string()),
    })
}

#[cfg(test)]
#[path = "../tests/unit/protocol.rs"]
mod tests;
