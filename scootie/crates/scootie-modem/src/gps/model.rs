//! The `gps` hash and `gps:tpv` snapshot payloads.
//!
//! Fields published: `state`, `fix`, `active`, `connected`, `snr`,
//! `hdop`/`vdop`/`pdop`, `eph`/`eps`/`ept`,
//! `satellites-used`/`satellites-visible`, `latitude`/`longitude`/`altitude`/
//! `speed` (m/s → km/h), `course`, `timestamp`, `updated`.
//!
//! Both payloads come from one [`Status`], so the hash and the JSON topic can
//! never disagree. The separate `clock` hash is written by
//! [`crate::gps::GpsService::publish`] only when a clock set succeeds;
//! `gps.active` reflects valid fix plus accepted clock sync.

use scootie_bus::broker::Val;
use serde_json::{json, Map, Value as Json};

use super::clock::rfc3339;

/// Topic carrying the full GPS snapshot as JSON (`gps:tpv`).
pub const T_GPS_TPV: &str = "gps:tpv";
/// The snapshot is a complete view of the hash, so the topic only needs enough
/// entries to bridge a consumer's reconnect; it is not an event log.
pub const SNAPSHOT_MAX_LEN: u32 = 16;

/// `gps.state` wire values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum State {
    #[default]
    Off,
    Searching,
    FixEstablished,
    Error,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Off => "off",
            State::Searching => "searching",
            State::FixEstablished => "fix-established",
            State::Error => "error",
        }
    }
}

/// `gps.fix` wire values; `None` is a receiver that has no fix yet or lost it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FixMode {
    #[default]
    None,
    TwoD,
    ThreeD,
}

impl FixMode {
    pub fn as_str(self) -> &'static str {
        match self {
            FixMode::None => "none",
            FixMode::TwoD => "2d",
            FixMode::ThreeD => "3d",
        }
    }
}

/// The last known position. Retained after a fix is lost so the snapshot stays
/// a complete view with `active=false`; the timestamp is cleared when the
/// service shuts down so stale GPS time is never replayed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Location {
    pub latitude: f64,
    pub longitude: f64,
    pub altitude: f64,
    /// m/s as reported by gpsd; published as km/h.
    pub speed: f64,
    pub course: f64,
    pub timestamp_ms: Option<i64>,
}

/// The SKY/TPV quality fields.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Quality {
    /// Average carrier-to-noise over satellites used in the fix, else over
    /// visible satellites with signal, else 0.
    pub snr: f64,
    pub hdop: f64,
    pub vdop: f64,
    pub pdop: f64,
    /// Horizontal position error (m), speed error (m/s), time precision (s) —
    /// properties of the current fix only.
    pub eph: f64,
    pub eps: f64,
    pub ept: f64,
    pub satellites_used: i64,
    pub satellites_visible: i64,
}

/// Everything published in one tick.
#[derive(Clone, Debug)]
pub struct Status<'a> {
    pub state: State,
    pub fix: FixMode,
    /// Valid fix **and** a clock set chrony accepted.
    pub active: bool,
    pub connected: bool,
    pub quality: &'a Quality,
    pub location: &'a Location,
    pub updated_ms: i64,
}

fn fixed(v: f64) -> String {
    format!("{v:.6}")
}

/// The `gps` hash fields, in the registry's order.
pub fn describe(status: &Status<'_>) -> Vec<(String, Val)> {
    let q = status.quality;
    let loc = &status.location;
    let has_fix = status.fix != FixMode::None;
    // EPH/EPS/EPT describe the current fix; publishing a stale last-good value
    // during a search would read as accuracy the receiver no longer has.
    let (eph, eps, ept) = if has_fix {
        (q.eph, q.eps, q.ept)
    } else {
        (0.0, 0.0, 0.0)
    };
    let fields: [(&str, Val); 20] = [
        ("state", Val::Text(status.state.as_str().into())),
        ("fix", Val::Text(status.fix.as_str().into())),
        ("active", Val::Bool(status.active)),
        ("connected", Val::Bool(status.connected)),
        ("snr", Val::Float(q.snr)),
        ("hdop", Val::Float(q.hdop)),
        ("vdop", Val::Float(q.vdop)),
        ("pdop", Val::Float(q.pdop)),
        ("eph", Val::Float(eph)),
        ("eps", Val::Float(eps)),
        ("ept", Val::Float(ept)),
        ("satellites-used", Val::Int(q.satellites_used)),
        ("satellites-visible", Val::Int(q.satellites_visible)),
        ("latitude", Val::Text(fixed(loc.latitude))),
        ("longitude", Val::Text(fixed(loc.longitude))),
        ("altitude", Val::Text(fixed(loc.altitude))),
        ("speed", Val::Text(fixed(loc.speed * 3.6))),
        ("course", Val::Text(fixed(loc.course))),
        (
            "timestamp",
            Val::Text(loc.timestamp_ms.map(rfc3339).unwrap_or_default()),
        ),
        ("updated", Val::Text(rfc3339(status.updated_ms))),
    ];
    fields
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect()
}

/// The `gps:tpv` JSON snapshot: the same fields and values as [`describe`].
pub fn snapshot_json(status: &Status<'_>) -> String {
    let mut map = Map::new();
    for (k, v) in describe(status) {
        let value = match v {
            Val::Text(t) => Json::String(t),
            Val::Int(i) => json!(i),
            Val::Float(f) => json!(f),
            Val::Bool(b) => json!(b),
            Val::Absent => Json::Null,
        };
        map.insert(k, value);
    }
    Json::Object(map).to_string()
}

#[cfg(test)]
#[path = "../../tests/unit/gps/model.rs"]
mod tests;
