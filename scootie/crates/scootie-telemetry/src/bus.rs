//! The telemetry service's typed view of the bus: which state keys it collects,
//! what it may let off the vehicle, the command queues it fans remote commands
//! into, and the telemetry priority policy.

use scootie_bus::mirror::MirrorSpec;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::{MirrorMeta, QueueBus, RpcBus, StateBus, StateMirror, StatusBus};

/// The narrow bus surface [`crate::Service`] requires: satisfied automatically
/// by both synchronous `Client` and push-backed `MirroredClient`.
pub trait Bus: StateBus + QueueBus + StatusBus + MirrorMeta + RpcBus {}

impl<T: StateBus + QueueBus + StatusBus + MirrorMeta + RpcBus + ?Sized> Bus for T {}

/// Build the [`MirrorSpec`] subscribing to all 27 collected state hashes.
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
    Src {
        key: StateKey::Access,
        wire: "access",
    },
];

/// Connectivity fields reflected by the cloud bridge:
/// `remote-access.telemetry-service` and the `internet.unu-cloud` mirror.
pub const F_UPLINK: &str = "telemetry-service";
pub const F_UNU_CLOUD: &str = "unu-cloud";

/// Settings that may leave the vehicle. Anything not matching stays on the
/// scooter, so a future secret key cannot leak by omission.
pub fn settings_field_allowed(field: &str) -> bool {
    const PREFIXES: [&str; 6] = [
        "updates.",
        "pm.",
        "alarm.",
        "trip.",
        "engine-ecu.",
        "dashboard.saved-locations.",
    ];
    const EXACT: [&str; 5] = [
        "dashboard.service-mode-active",
        "scooter.dual-battery",
        "cellular.apn",
        "keycard.authorized",
        "keycard.labels",
    ];
    EXACT.contains(&field) || PREFIXES.iter().any(|p| field.starts_with(p))
}

/// Settings the cloud may write by `setting_set`. Exact allowlist; cloud
/// provisioning and credential keys stay local.
pub fn remote_setting_writable(key: &str) -> bool {
    const WRITABLE: [&str; 15] = [
        "alarm.enabled",
        "alarm.honk",
        "alarm.duration",
        "alarm.hairtrigger",
        "alarm.hairtrigger-duration",
        "alarm.l1-cooldown",
        "alarm.seatbox-trigger",
        "alarm.trigger.motion",
        "alarm.trigger.handlebar",
        "pm.scheduled-hibernate-enabled",
        "pm.scheduled-hibernate-cron",
        "pm.scheduled-hibernate-duration",
        "updates.mdb.channel",
        "updates.dbc.channel",
        "cellular.apn",
    ];
    WRITABLE.contains(&key)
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
        "find_scooter" => ("scooter:blinker", "both"),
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
        "wakeup" => ("scooter:power", "run"),
        "alarm_disarm" => ("scooter:alarm", "disarm"),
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
/// table, else `Medium`.
pub fn priority_for(wire: &str, field: &str) -> Priority {
    if wire == "access" {
        return Priority::Immediate;
    }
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
        | "alarm[alarm-active]"
        | "settings[alarm.enabled]" => return Priority::Immediate,
        "aux-battery[voltage]"
        | "cb-battery[cell-voltage]"
        | "cb-battery[current]"
        | "cb-battery[remaining-capacity]"
        | "cb-battery[time-to-full]"
        | "ble[last-update]"
        | "scooter[temperature]" => return Priority::Slow,
        _ => {}
    }
    if wire == "settings"
        && (matches!(
            field,
            "updates.mdb.channel"
                | "updates.dbc.channel"
                | "cellular.apn"
                | "keycard.authorized"
                | "keycard.labels"
        ) || field.starts_with("alarm.")
            || field.starts_with("dashboard.saved-locations.")
            || field.starts_with("pm.scheduled-hibernate-"))
    {
        return Priority::Quick;
    }
    match wire {
        "gps" | "battery:0" | "battery:1" | "navigation" => Priority::Quick,
        "remote-access"
        | "version:mdb"
        | "version:dbc"
        | "power-manager:busy-services"
        | "settings" => Priority::Slow,
        _ => Priority::Medium,
    }
}

/// Fields that stay in snapshots but never trigger a flush on their own.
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
/// schedule a flush. Non-numeric or unbucketed values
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
