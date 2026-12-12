//! The state-key handles, wire names, and bus abstraction the modem service
//! reads and writes.
//!
//! [`Bus`] has two implementations: bare [`scootie_bus::client::Client`] for
//! synchronous unit/harness tests and [`LiveBus`] for the shipped service
//! runtime, which backs watched state reads (`Vehicle`, `Settings`) with a
//! push-driven [`scootie_bus::StateMirror`] so monitor ticks issue zero
//! `state_get` broker polls.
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
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::StateMirror;

/// Narrow bus surface used by the modem service.
pub trait Bus {
    fn status(&mut self) -> Result<(bool, u32), String>;
    fn state_get(&mut self, key: StateKey) -> Result<Hash, String>;
    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, String>;
    fn queue_receive(&mut self, queue: &str, deadline_ms: u64) -> Result<Option<Vec<u8>>, String>;
    fn set_add(&mut self, set: &str, member: &str) -> Result<bool, String>;
    fn set_remove(&mut self, set: &str, member: &str) -> Result<bool, String>;
    fn topic_publish(&mut self, topic: &str, payload: &[u8], max_len: u32) -> Result<u64, String>;
    fn fault_raise(&mut self, group: &str, code: &str, desc: &str) -> Result<bool, String>;
    fn fault_clear(&mut self, group: &str, code: &str) -> Result<bool, String>;
}

impl Bus for Client {
    fn status(&mut self) -> Result<(bool, u32), String> {
        Ok(Client::status(self)?)
    }

    fn state_get(&mut self, key: StateKey) -> Result<Hash, String> {
        Ok(Client::state_get(self, key)?)
    }

    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, String> {
        Ok(Client::state_push(self, key, fields)?)
    }

    fn queue_receive(&mut self, queue: &str, deadline_ms: u64) -> Result<Option<Vec<u8>>, String> {
        Ok(Client::queue_receive(self, queue, deadline_ms)?)
    }

    fn set_add(&mut self, set: &str, member: &str) -> Result<bool, String> {
        Ok(Client::set_add(self, set, member)?)
    }

    fn set_remove(&mut self, set: &str, member: &str) -> Result<bool, String> {
        Ok(Client::set_remove(self, set, member)?)
    }

    fn topic_publish(&mut self, topic: &str, payload: &[u8], max_len: u32) -> Result<u64, String> {
        Ok(Client::topic_publish(self, topic, payload, max_len)?)
    }

    fn fault_raise(&mut self, group: &str, code: &str, desc: &str) -> Result<bool, String> {
        Ok(Client::fault_raise(self, group, code, desc)?)
    }

    fn fault_clear(&mut self, group: &str, code: &str) -> Result<bool, String> {
        Ok(Client::fault_clear(self, group, code)?)
    }
}

/// Production bus adapter: writes, queues, faults, and topics go through the
/// broker [`Client`], while watched state keys (`Vehicle`, `Settings`) are
/// served from an in-memory push-updated [`StateMirror`] with zero polling.
pub struct LiveBus {
    client: Client,
    mirror: StateMirror,
}

impl LiveBus {
    /// Connect to the broker at `socket` and start mirroring all state keys
    /// read by the modem service (`Vehicle.state` and `Settings`).
    pub fn connect(socket: impl AsRef<Path>, stop: Arc<AtomicBool>) -> std::io::Result<Self> {
        let path = socket.as_ref();
        let client = Client::connect(path)?;
        let mirror = StateMirror::builder()
            .state(StateKey::Vehicle, "state")
            .state_all(StateKey::Settings)
            .start(path.to_path_buf(), stop);
        mirror.wait_change(0, Duration::from_secs(2));
        Ok(Self { client, mirror })
    }

    /// Borrow the underlying push-based state mirror.
    pub fn mirror(&self) -> &StateMirror {
        &self.mirror
    }

    fn is_mirrored_state(key: StateKey) -> bool {
        matches!(key, StateKey::Vehicle | StateKey::Settings)
    }
}

impl Bus for LiveBus {
    fn status(&mut self) -> Result<(bool, u32), String> {
        Ok(self.client.status()?)
    }

    fn state_get(&mut self, key: StateKey) -> Result<Hash, String> {
        if Self::is_mirrored_state(key) && self.mirror.is_connected() {
            let fields = self
                .mirror
                .get_state(key)
                .into_iter()
                .map(|(k, v)| (k, Val::Text(v)))
                .collect();
            return Ok(fields);
        }
        Ok(self.client.state_get(key)?)
    }

    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, String> {
        Ok(self.client.state_push(key, fields)?)
    }

    fn queue_receive(&mut self, queue: &str, deadline_ms: u64) -> Result<Option<Vec<u8>>, String> {
        Ok(self.client.queue_receive(queue, deadline_ms)?)
    }

    fn set_add(&mut self, set: &str, member: &str) -> Result<bool, String> {
        Ok(self.client.set_add(set, member)?)
    }

    fn set_remove(&mut self, set: &str, member: &str) -> Result<bool, String> {
        Ok(self.client.set_remove(set, member)?)
    }

    fn topic_publish(&mut self, topic: &str, payload: &[u8], max_len: u32) -> Result<u64, String> {
        Ok(self.client.topic_publish(topic, payload, max_len)?)
    }

    fn fault_raise(&mut self, group: &str, code: &str, desc: &str) -> Result<bool, String> {
        Ok(self.client.fault_raise(group, code, desc)?)
    }

    fn fault_clear(&mut self, group: &str, code: &str) -> Result<bool, String> {
        Ok(self.client.fault_clear(group, code)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scootie_bus::broker::{self, Broker};
    use scootie_bus::settings::Schema;

    #[test]
    fn live_bus_serves_mirrored_vehicle_and_settings_in_memory() {
        let dir = std::env::temp_dir().join(format!(
            "scootie-modem-livebus-{}-{}",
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

        let stop = Arc::new(AtomicBool::new(false));
        let mut live = LiveBus::connect(&sock, Arc::clone(&stop)).unwrap();
        assert!(live.mirror().is_connected());

        let vehicle = live.state_get(StateKey::Vehicle).unwrap();
        assert_eq!(vehicle.get("state"), Some(&Val::Text("parked".into())));

        let mirror_gen = live.mirror().generation();
        writer
            .state_push(
                StateKey::Vehicle,
                &[("state".into(), Val::Text("ready-to-drive".into()))],
            )
            .unwrap();
        assert!(
            live.mirror()
                .wait_change(mirror_gen, Duration::from_secs(2))
                > mirror_gen
        );

        let vehicle = live.state_get(StateKey::Vehicle).unwrap();
        assert_eq!(
            vehicle.get("state"),
            Some(&Val::Text("ready-to-drive".into()))
        );

        let settings = live.state_get(StateKey::Settings).unwrap();
        assert!(settings.contains_key(S_APN));

        drop(live);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
