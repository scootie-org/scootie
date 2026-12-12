//! The uplink service's typed view of the bus: which state keys it collects,
//! what it may let off the vehicle, the command queues it fans remote commands
//! into, and the telemetry priority policy.

use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::Client;
use scootie_bus::mirror::MirrorSpec;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::{BusError, MirroredClient, StateMirror};

/// The narrow bus surface [`crate::Service`] requires: implemented for both
/// synchronous [`Client`] (used by tests) and push-backed [`MirroredClient`]
/// (used by the shipped binary).
pub trait Bus {
    fn status(&mut self) -> Result<(bool, u32), BusError>;
    fn state_get(&mut self, key: StateKey) -> Result<Hash, BusError>;
    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, BusError>;
    fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), BusError>;

    /// Current mirror generation when backed by a connected [`MirroredClient`],
    /// or `None` when polling directly through a synchronous [`Client`] (or
    /// while the mirror is disconnected and falling back to direct RPCs).
    fn mirror_generation(&self) -> Option<u64> {
        None
    }
}

impl Bus for Client {
    fn status(&mut self) -> Result<(bool, u32), BusError> {
        Client::status(self)
    }

    fn state_get(&mut self, key: StateKey) -> Result<Hash, BusError> {
        Client::state_get(self, key)
    }

    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, BusError> {
        Client::state_push(self, key, fields)
    }

    fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), BusError> {
        Client::queue_send(self, queue, payload)
    }
}

impl Bus for MirroredClient {
    fn status(&mut self) -> Result<(bool, u32), BusError> {
        MirroredClient::status(self)
    }

    fn state_get(&mut self, key: StateKey) -> Result<Hash, BusError> {
        MirroredClient::state_get(self, key)
    }

    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, BusError> {
        MirroredClient::state_push(self, key, fields)
    }

    fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), BusError> {
        MirroredClient::queue_send(self, queue, payload)
    }

    fn mirror_generation(&self) -> Option<u64> {
        self.is_mirror_connected().then(|| self.generation())
    }
}

/// Build the [`MirrorSpec`] subscribing to all 26 collected state hashes.
pub fn mirror_spec() -> MirrorSpec {
    let mut builder = StateMirror::builder();
    for src in COLLECTED {
        builder = builder.state_all(src.key);
    }
    builder.build()
}

/// One collected hash: the typed handle plus the wire name the telemetry
/// payload uses as its top-level key (the cloud protocol is keyed by wire name).
pub struct Src {
    pub key: StateKey,
    pub wire: &'static str,
}

/// The state hashes collected for the cloud in wire order.
pub const COLLECTED: &[Src] = &[
    Src {
        key: StateKey::Vehicle,
        wire: "vehicle",
    },
    Src {
        key: StateKey::Battery0,
        wire: "battery:0",
    },
    Src {
        key: StateKey::Battery1,
        wire: "battery:1",
    },
    Src {
        key: StateKey::AuxBattery,
        wire: "aux-battery",
    },
    Src {
        key: StateKey::CbBattery,
        wire: "cb-battery",
    },
    Src {
        key: StateKey::EngineEcu,
        wire: "engine-ecu",
    },
    Src {
        key: StateKey::PowerManager,
        wire: "power-manager",
    },
    Src {
        key: StateKey::PowerManagerBusy,
        wire: "power-manager:busy-services",
    },
    Src {
        key: StateKey::PowerMux,
        wire: "power-mux",
    },
    Src {
        key: StateKey::Internet,
        wire: "internet",
    },
    Src {
        key: StateKey::Modem,
        wire: "modem",
    },
    Src {
        key: StateKey::Gps,
        wire: "gps",
    },
    Src {
        key: StateKey::Keycard,
        wire: "keycard",
    },
    Src {
        key: StateKey::Ble,
        wire: "ble",
    },
    Src {
        key: StateKey::Dashboard,
        wire: "dashboard",
    },
    Src {
        key: StateKey::System,
        wire: "system",
    },
    Src {
        key: StateKey::VersionMdb,
        wire: "version:mdb",
    },
    Src {
        key: StateKey::VersionDbc,
        wire: "version:dbc",
    },
    Src {
        key: StateKey::Ota,
        wire: "ota",
    },
    Src {
        key: StateKey::Alarm,
        wire: "alarm",
    },
    Src {
        key: StateKey::Navigation,
        wire: "navigation",
    },
    Src {
        key: StateKey::Scooter,
        wire: "scooter",
    },
    Src {
        key: StateKey::Trip,
        wire: "trip",
    },
    Src {
        key: StateKey::TripCounter,
        wire: "trip:counter",
    },
    Src {
        key: StateKey::RemoteAccess,
        wire: "remote-access",
    },
    Src {
        key: StateKey::Settings,
        wire: "settings",
    },
];

/// Connectivity fields reflected by the cloud bridge:
/// `remote-access.uplink-service` and the `internet.unu-cloud` mirror.
pub const F_UPLINK: &str = "uplink-service";
pub const F_UNU_CLOUD: &str = "unu-cloud";

/// Settings that may leave the vehicle. Anything not matching stays on the
/// scooter, so a future secret key cannot leak by omission.
pub fn settings_field_allowed(field: &str) -> bool {
    const PREFIXES: [&str; 5] = ["updates.", "pm.", "alarm.", "trip.", "engine-ecu."];
    const EXACT: [&str; 2] = ["dashboard.service-mode-active", "scooter.dual-battery"];
    EXACT.contains(&field) || PREFIXES.iter().any(|p| field.starts_with(p))
}

/// Map internal hop-on states to the states recognised by the cloud protocol.
pub fn cloudify_vehicle_state(raw: &str) -> &str {
    match raw {
        "hop-on" => "stand-by",
        "hop-on-learning" => "parked",
        other => other,
    }
}

// ------------------------------------------------------------------ commands

/// Maps a remote command name to its `(queue, payload)` target on the bus.
pub fn command_target(command: &str) -> Option<(&'static str, &'static str)> {
    let pair = match command {
        "unlock" => ("scooter:state", "unlock"),
        "lock" => ("scooter:state", "lock"),
        "lock_hibernate" => ("scooter:state", "lock-hibernate"),
        "force_lock" => ("scooter:state", "force-lock"),
        "open_seatbox" => ("scooter:seatbox", "open"),
        "blinker_left" => ("scooter:blinker", "left"),
        "blinker_right" => ("scooter:blinker", "right"),
        "blinker_both" => ("scooter:blinker", "both"),
        "blinker_off" => ("scooter:blinker", "off"),
        "dashboard_on" => ("scooter:hardware", "dashboard:on"),
        "dashboard_off" => ("scooter:hardware", "dashboard:off"),
        "engine_on" => ("scooter:hardware", "engine:on"),
        "engine_off" => ("scooter:hardware", "engine:off"),
        "handlebar_lock" => ("scooter:hardware", "handlebar:lock"),
        "handlebar_unlock" => ("scooter:hardware", "handlebar:unlock"),
        "reboot" => ("scooter:power", "reboot"),
        "hibernate" => ("scooter:power", "hibernate"),
        "hibernate_manual" => ("scooter:power", "hibernate-manual"),
        "alarm_arm" => ("scooter:alarm", "arm"),
        "alarm_disarm" => ("scooter:alarm", "disarm"),
        "alarm_enable" => ("scooter:alarm", "enable"),
        "alarm_disable" => ("scooter:alarm", "disable"),
        "alarm_stop" => ("scooter:alarm", "stop"),
        // MDB orchestrates the DBC check itself, so one push to the MDB queue.
        "update_check" => ("scooter:update:mdb", "check-now"),
        _ => return None,
    };
    Some(pair)
}

// ----------------------------------------------------------------- priorities

/// Telemetry priority buckets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    Immediate,
    Quick,
    Medium,
    Slow,
}

impl Priority {
    /// The debounce deadline for this bucket (ms).
    pub fn deadline_ms(self) -> u64 {
        match self {
            Priority::Immediate => 1_000,
            Priority::Quick => 5_000,
            Priority::Medium => 60_000,
            Priority::Slow => 15 * 60_000,
        }
    }
}

/// The priority of a change to `wire[field]`: an exact field table, then a hash
/// table, else `Medium` (`fieldPriorities`/`hashPriorities`).
pub fn priority_for(wire: &str, field: &str) -> Priority {
    let full = format!("{wire}[{field}]");
    match full.as_str() {
        "vehicle[state]"
        | "vehicle[seatbox:lock]"
        | "vehicle[handlebar:lock-sensor]"
        | "vehicle[blinker:state]"
        | "vehicle[main-power]"
        | "vehicle[engine-power]"
        | "power-manager[state]"
        | "ota[status]"
        | "alarm[status]"
        | "alarm[alarm-active]" => return Priority::Immediate,
        "aux-battery[voltage]"
        | "cb-battery[cell-voltage]"
        | "cb-battery[current]"
        | "cb-battery[remaining-capacity]"
        | "cb-battery[time-to-full]"
        | "ble[last-update]"
        | "scooter[temperature]" => return Priority::Slow,
        _ => {}
    }
    match wire {
        "gps" | "battery:0" | "battery:1" => Priority::Quick,
        "navigation"
        | "remote-access"
        | "version:mdb"
        | "version:dbc"
        | "power-manager:busy-services"
        | "settings" => Priority::Slow,
        _ => Priority::Medium,
    }
}

/// Fields that stay in snapshots but never trigger a flush on their own
/// (`noisyFields`).
pub fn is_noisy(wire: &str, field: &str) -> bool {
    matches!(
        format!("{wire}[{field}]").as_str(),
        "gps[timestamp]"
            | "gps[latitude]"
            | "gps[longitude]"
            | "gps[altitude]"
            | "gps[course]"
            | "internet[signal-quality]"
    )
}

/// Snap a numeric sensor to its reporting bucket so sub-threshold jitter does not
/// schedule a flush (`quantizationBuckets`). Non-numeric or unbucketed values
/// pass through unchanged.
pub fn quantize(wire: &str, field: &str, value: &str) -> String {
    let bucket = match format!("{wire}[{field}]").as_str() {
        "battery:0[voltage]" | "battery:1[voltage]" => 100.0,
        "battery:0[current]" | "battery:1[current]" => 250.0,
        "engine-ecu[motor:voltage]" => 50.0,
        "engine-ecu[motor:current]" => 100.0,
        "aux-battery[voltage]" | "cb-battery[cell-voltage]" => 50.0,
        "cb-battery[current]" => 100.0,
        "gps[speed]" => 1.0,
        _ => return value.to_string(),
    };
    match value.parse::<f64>() {
        Ok(f) if bucket != 0.0 => {
            let snapped = ((f / bucket) + 0.5).floor() * bucket;
            if snapped.fract() == 0.0 {
                format!("{}", snapped as i64)
            } else {
                format!("{snapped}")
            }
        }
        _ => value.to_string(),
    }
}

#[cfg(test)]
#[path = "../tests/unit/bus.rs"]
mod tests;
