//! The state-key handles, wire names, and bus abstraction the modem service
//! reads and writes.
//!
//! [`Bus`] has two implementations: bare [`scootie_bus::client::Client`] for
//! synchronous unit/harness tests and [`scootie_bus::MirroredClient`] (opened
//! via [`connect_mirrored`]) for the shipped service runtime, which backs
//! watched state reads (`Vehicle`, `Settings`) with a push-driven
//! [`scootie_bus::StateMirror`] so monitor ticks issue zero `state_get` broker
//! polls.
//!
//! ## State keys
//!
//! `internet` — the service's own hash: `status`, `modem-state`,
//! `connectivity`, `modem-health`, `reachability`, `link-layer`, `ip-address`,
//! `access-tech`, `signal-quality`, `sim-imei`/`sim-imsi`/`sim-iccid`.
//!
//! `modem` — `power-state`, `sim-state`, `sim-lock`, `pin-action`, `apn-action`,
//! `operator-name`/`operator-code`, `is-roaming`, `registration`,
//! `registration-fail`, `error-state`.
//!
//! `settings` — the broker's settings capability: `cellular.*`.
//!
//! `vehicle` — the service enables the modem in the online vehicle states.
//!
//! `gps` — written by [`crate::gps::GpsService::publish`] every monitor tick:
//! `state`/`fix`/`active`/`connected`, `snr`, the DOP and error figures, the
//! satellite counts and the last known position.
//!
//! `clock` — written only when a GPS `chronyc settime` succeeds: `source`
//! (`gps`), `synced-at` (the accepted fix time) and `updated`.
//!
//! `sms` — convenience hash: send state, the last sent/received message, and
//! the unread count.

/// The modem fault set: codes `1` recovery failed, `2` modem unavailable,
/// `3` gps unavailable, `4` dns unavailable in group `internet`.
pub mod faults;

/// Hash fields on `internet`.
pub const F_STATUS: &str = "status";
pub const F_MODEM_STATE: &str = "modem-state";
pub const F_CONNECTIVITY: &str = "connectivity";
pub const F_MODEM_HEALTH: &str = "modem-health";
pub const F_REACHABILITY: &str = "reachability";
pub const F_LINK_LAYER: &str = "link-layer";

/// Hash fields on `modem`.
pub const F_POWER_STATE: &str = "power-state";
pub const F_SIM_STATE: &str = "sim-state";
pub const F_SIM_LOCK: &str = "sim-lock";
pub const F_PIN_ACTION: &str = "pin-action";
pub const F_APN_ACTION: &str = "apn-action";
/// Effective modem profile APN; credentials are never published here.
pub const F_APN: &str = "apn";
/// Distinguishes an explicitly empty (operator-default) profile from a failed read.
pub const F_APN_KNOWN: &str = "apn-known";
pub const F_REGISTRATION: &str = "registration";
pub const F_ERROR_STATE: &str = "error-state";

/// Hash fields on `sms`.
pub const F_SMS_STATE: &str = "state";
pub const F_SMS_LAST_SENT_TO: &str = "last-sent-to";
pub const F_SMS_LAST_SENT_AT: &str = "last-sent-at";
pub const F_SMS_LAST_RECEIVED_FROM: &str = "last-received-from";
pub const F_SMS_LAST_RECEIVED_TEXT: &str = "last-received-text";
pub const F_SMS_LAST_RECEIVED_AT: &str = "last-received-at";
pub const F_SMS_UNREAD_COUNT: &str = "unread-count";

/// The command queue power-manager pushes `disable` onto.
pub const Q_MODEM: &str = "scooter:modem";
/// The outbound-SMS command queue.
pub const Q_SMS: &str = "scooter:sms";

/// The bounded SMS streams. Key names are data, so they stay free-form.
pub const T_SMS_RECEIVED: &str = "sms:received";
pub const T_SMS_SENT: &str = "sms:sent";
pub const SMS_STREAM_MAX_LEN: u32 = 100;

/// The bus **set** the service holds while the modem is powered, so
/// power-manager does not suspend/hibernate mid-data-session.
pub const SET_POWER_INHIBITS: &str = "power:inhibits";
pub const INHIBIT_MODEM: &str = "scootie-modem";

/// Settings the service reads (`settings.capnp`).
pub const S_APN: &str = "cellular.apn";
pub const S_AUTH: &str = "cellular.auth";
pub const S_PASSWORD: &str = "cellular.password";
pub const S_SIM_PIN: &str = "cellular.sim-pin";
pub const S_USERNAME: &str = "cellular.username";

/// Vehicle states in which the modem is powered.
pub const MODEM_ONLINE_STATES: &[&str] = &["parked", "ready-to-drive"];

use std::path::Path;

use scootie_bus::mirror::WakeCallback;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::{
    BusError, DisconnectPolicy, FaultBus, MirrorMeta, MirroredClient, QueueBus, SetBus, StateBus,
    StateMirror, StatusBus, StopHandle, TopicBus,
};

/// Narrow bus surface used by the modem service: satisfied automatically by
/// both synchronous `Client` and push-backed `MirroredClient`.
pub trait Bus: StateBus + QueueBus + SetBus + TopicBus + FaultBus + StatusBus + MirrorMeta {}

impl<T: StateBus + QueueBus + SetBus + TopicBus + FaultBus + StatusBus + MirrorMeta + ?Sized> Bus
    for T
{
}

/// Connect a [`MirroredClient`] to the broker at `socket`, mirroring the state
/// keys (`Vehicle`, `Settings`) and `Q_SMS` readiness for the modem service.
pub fn connect_mirrored(socket: impl AsRef<Path>) -> Result<MirroredClient, BusError> {
    connect_mirrored_with(socket, None, None)
}

/// Connect a [`MirroredClient`] to the broker at `socket`, attaching optional
/// push wake and shutdown handles so the main loop wakes immediately on state
/// updates or `Q_SMS` readiness without polling.
pub fn connect_mirrored_with(
    socket: impl AsRef<Path>,
    wake: Option<WakeCallback>,
    stop: Option<StopHandle>,
) -> Result<MirroredClient, BusError> {
    let spec = StateMirror::builder()
        .state_all(StateKey::Vehicle)
        .state_all(StateKey::Settings)
        .queue(Q_SMS)
        .build();
    let mut builder =
        MirroredClient::builder(spec).disconnect_policy(DisconnectPolicy::FallbackToClient);
    if let Some(cb) = wake {
        builder = builder.wake(cb);
    }
    if let Some(handle) = stop {
        builder = builder.stop(handle);
    }
    builder.connect(socket)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    use scootie_bus::broker::{self, Broker, Val};
    use scootie_bus::client::Client;
    use scootie_bus::settings::Schema;

    #[test]
    fn mirrored_client_serves_vehicle_and_settings_in_memory() {
        let dir = std::env::temp_dir().join(format!(
            "scootie-modem-mirrored-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("bus.sock");
        let broker = Arc::new(Broker::new(Schema::load(), dir.join("settings.toml")));
        broker.seed_settings().unwrap();
        let listener = broker::bind(&sock).unwrap();
        std::thread::spawn(move || {
            let _ = broker::serve(broker, listener);
        });

        let mut writer = Client::connect(&sock).unwrap();
        writer
            .state_push(
                StateKey::Vehicle,
                &[("state".into(), Val::Text("parked".into()))],
            )
            .unwrap();

        let mut live = connect_mirrored(&sock).unwrap();
        assert!(live.is_mirror_connected());

        let vehicle = StateBus::state_get(&mut live, StateKey::Vehicle).unwrap();
        assert_eq!(vehicle.get("state"), Some(&Val::Text("parked".into())));

        let mirror_gen = live.generation();
        writer
            .state_push(
                StateKey::Vehicle,
                &[("state".into(), Val::Text("ready-to-drive".into()))],
            )
            .unwrap();
        assert!(live.wait_change(mirror_gen, Duration::from_secs(2)) > mirror_gen);

        let vehicle = StateBus::state_get(&mut live, StateKey::Vehicle).unwrap();
        assert_eq!(
            vehicle.get("state"),
            Some(&Val::Text("ready-to-drive".into()))
        );

        let settings = StateBus::state_get(&mut live, StateKey::Settings).unwrap();
        assert!(settings.contains_key(S_APN));

        drop(live);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
