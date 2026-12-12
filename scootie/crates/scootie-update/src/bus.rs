//! Bus state keys, queues, topics, and inhibitor conventions used by the update
//! service.
//!
//! ## State keys
//!
//! `ota` — the service's own hash: `status:<c>`, `update-version:<c>`,
//! `update-method:<c>`, `download-*:<c>`, `install-progress:<c>`,
//! `error:<c>`, `error-message:<c>`, `heartbeat:<c>`.
//!
//! `version:mdb` — the installed MDB version (`version_id`, `variant_id`).
//!
//! `version:dbc` — the installed DBC version (written by the DBC, read here).
//!
//! `vehicle` — `state`, `state:timestamp` and `dbc-updating`.
//!
//! `power-manager` — `state`, read by the boot-install guard.
//!
//! `power-manager:busy-services` — power-manager's inhibitor acknowledgement.
//!
//! `settings` — the broker's settings capability, `updates.<c>.*`.

use crate::config::Component;

/// `ota:errors` — the bounded error stream (max 200 entries).
pub const TOPIC_OTA_ERRORS: &str = "ota:errors";
pub const TOPIC_OTA_ERRORS_MAX_LEN: u32 = 200;

/// `scooter:update` — the DBC lifecycle queue. The update service is
/// **publish-only** here: it emits `start-dbc` / `complete-dbc` for the MDB
/// vehicle service, the sole consumer, and never receives from it. Its own
/// input is [`update_queue`].
pub const Q_UPDATE: &str = "scooter:update";
/// `scooter:power` — where the MDB reboot request rides.
pub const Q_POWER: &str = "scooter:power";
/// The reboot command payload.
pub const CMD_REBOOT: &str = "reboot";

/// `scooter:update:<component>` — the per-component command queue.
pub fn update_queue(component: Component) -> String {
    format!("scooter:update:{}", component.wire())
}

/// The bus **set** of free-form suspend inhibitors. A member is `who` with an
/// optional `:<block|delay|suspend-only>` suffix; a plain member is a `block`.
pub const SET_POWER_INHIBITS: &str = "power:inhibits";

/// The update service's inhibitor member for a phase.
///
/// Format: `<inhibit id>[:<type>]`, where the type suffix is omitted when it is
/// `block`. The same string is used as the `power:inhibits` set member, the
/// `power-manager:busy-services` field name, and the key read back for
/// acknowledgement.
///
/// Types are fixed by the phase: a boot write and a DBC rootfs write are
/// `block` (neither has an A/B fallback, so hibernate must not cut them), a
/// transfer is `suspend-only` (a download must not stop hibernate), and
/// `preparing`/an MDB install use `delay`. The DBC install id is `install:dbc`
/// so the vehicle service matches it directly by `who`.
pub fn inhibit_member(component: Component, phase: &str) -> String {
    let c = component.wire();
    match phase {
        "download" => format!("download-transfer:{c}:suspend-only"),
        "preparing" => format!("preparing:{c}:delay"),
        // A DBC rootfs write is an untimed block; an MDB install uses a delay.
        "install" if component == Component::Dbc => "install:dbc".to_string(),
        "install" => format!("install:{c}:delay"),
        "boot" => format!("install:{c}-boot"),
        // Keep the board awake while the commit gate evaluates the trial boot
        // (180 s floor), without blocking hibernate or reboot.
        "commit-gate" => format!("commit-gate:{c}:suspend-only"),
        other => format!("{other}:{c}:block"),
    }
}

/// `dbc:command` — the MDB vehicle service's clean halt request to the DBC.
/// The DBC's updater is the consumer: it stops taking work and flushes the
/// store before the rail is cut.
pub const Q_DBC_COMMAND: &str = "dbc:command";
/// Payload sent on `dbc:command` before rail cut.
pub const CMD_DBC_POWEROFF: &str = "poweroff";

// --------------------------------------------------------------- ota hash fields

pub const F_STATUS: &str = "status";
pub const F_UPDATE_VERSION: &str = "update-version";
pub const F_UPDATE_METHOD: &str = "update-method";
pub const F_DOWNLOAD_PROGRESS: &str = "download-progress";
pub const F_DOWNLOAD_BYTES: &str = "download-bytes";
pub const F_DOWNLOAD_TOTAL: &str = "download-total";
pub const F_INSTALL_PROGRESS: &str = "install-progress";
pub const F_ERROR: &str = "error";
pub const F_ERROR_MESSAGE: &str = "error-message";
pub const F_HEARTBEAT: &str = "heartbeat";
/// `commit-gate:<c>` / `commit-gate-reason:<c>` / `commit-gate-deadline:<c>` —
/// current commit-gate status fields.
pub const F_COMMIT_GATE: &str = "commit-gate";
pub const F_COMMIT_GATE_REASON: &str = "commit-gate-reason";
pub const F_COMMIT_GATE_DEADLINE: &str = "commit-gate-deadline";
/// `completion-pending:<c>` — the verified committed artifact, written before
/// idle and cleared only after `complete-dbc` and the attempt clear.
pub const F_COMPLETION_PENDING: &str = "completion-pending";
/// The transfer accounting of the current plan: bytes reused, bytes
/// fetched, the plan's total, and where they came from. One install per board
/// has no intermediate steps, so these four numbers are the whole plan.
pub const F_REUSED: &str = "reused";
pub const F_FETCHED: &str = "fetched";
pub const F_TOTAL: &str = "total";
pub const F_SOURCE: &str = "source";

/// Namespace an `ota` field for a component (`status` → `status:mdb`).
pub fn field(name: &str, component: Component) -> String {
    format!("{name}:{}", component.wire())
}

// --------------------------------------------------------------- settings keys

/// `updates.<c>.last-check-time` — the timestamp the service writes back.
pub fn setting_last_check_time(component: Component) -> String {
    format!("updates.{}.last-check-time", component.wire())
}

// --------------------------------------------------------------- bus adapter

use std::path::Path;

use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::{Client, Op};
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::{BusError, DisconnectPolicy, MirroredClient, StateMirror};

/// Narrow bus surface used by the update service.
pub trait Bus {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, String>;
    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, String>;
    fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), String>;
    fn queue_receive(&mut self, queue: &str, deadline_ms: u64) -> Result<Option<Vec<u8>>, String>;
    fn set_add(&mut self, set: &str, member: &str) -> Result<bool, String>;
    fn set_remove(&mut self, set: &str, member: &str) -> Result<bool, String>;
    fn set_has(&mut self, set: &str, member: &str) -> Result<bool, String>;
    fn transaction(&mut self, ops: &[Op]) -> Result<(), String>;
}

macro_rules! impl_bus {
    ($ty:ty) => {
        impl Bus for $ty {
            fn state_get(&mut self, key: StateKey) -> Result<Hash, String> {
                Ok(<$ty>::state_get(self, key)?)
            }

            fn state_push(
                &mut self,
                key: StateKey,
                fields: &[(String, Val)],
            ) -> Result<Vec<String>, String> {
                Ok(<$ty>::state_push(self, key, fields)?)
            }

            fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), String> {
                Ok(<$ty>::queue_send(self, queue, payload)?)
            }

            fn queue_receive(
                &mut self,
                queue: &str,
                deadline_ms: u64,
            ) -> Result<Option<Vec<u8>>, String> {
                Ok(<$ty>::queue_receive(self, queue, deadline_ms)?)
            }

            fn set_add(&mut self, set: &str, member: &str) -> Result<bool, String> {
                Ok(<$ty>::set_add(self, set, member)?)
            }

            fn set_remove(&mut self, set: &str, member: &str) -> Result<bool, String> {
                Ok(<$ty>::set_remove(self, set, member)?)
            }

            fn set_has(&mut self, set: &str, member: &str) -> Result<bool, String> {
                Ok(<$ty>::set_has(self, set, member)?)
            }

            fn transaction(&mut self, ops: &[Op]) -> Result<(), String> {
                Ok(<$ty>::transaction(self, ops)?)
            }
        }
    };
}

impl_bus!(Client);
impl_bus!(MirroredClient);

/// Connect a [`MirroredClient`] to the broker at `socket`, mirroring all state
/// keys (`Settings`, `VersionMdb`, `VersionDbc`, `Vehicle.{state,dbc-updating}`,
/// `Ota`, `PowerManager`, `PowerManagerBusy`) and sets (`power:inhibits`) read
/// by the update service.
pub fn connect_mirrored(socket: impl AsRef<Path>) -> Result<MirroredClient, BusError> {
    let spec = StateMirror::builder()
        .state_all(StateKey::Settings)
        .state_all(StateKey::VersionMdb)
        .state_all(StateKey::VersionDbc)
        .state(StateKey::Vehicle, "state")
        .state(StateKey::Vehicle, "dbc-updating")
        .state_all(StateKey::Ota)
        .state_all(StateKey::PowerManager)
        .state_all(StateKey::PowerManagerBusy)
        .set(SET_POWER_INHIBITS)
        .build();
    MirroredClient::builder(spec)
        .disconnect_policy(DisconnectPolicy::FallbackToClient)
        .connect(socket)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    use scootie_bus::broker::{self, Broker};
    use scootie_bus::settings::Schema;

    #[test]
    fn mirrored_client_serves_keys_and_inhibits_in_memory() {
        let dir = std::env::temp_dir().join(format!(
            "scootie-update-mirrored-{}-{}",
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
                &[
                    ("state".into(), Val::Text("parked".into())),
                    ("dbc-updating".into(), Val::Bool(false)),
                ],
            )
            .unwrap();
        writer
            .state_push(
                StateKey::PowerManager,
                &[("state".into(), Val::Text("running".into()))],
            )
            .unwrap();
        writer
            .state_push(
                StateKey::VersionMdb,
                &[("version_id".into(), Val::Text("1.2.3".into()))],
            )
            .unwrap();

        let mut live = connect_mirrored(&sock).unwrap();
        assert!(live.is_mirror_connected());

        assert_eq!(
            Bus::state_get(&mut live, StateKey::Vehicle)
                .unwrap()
                .get("state"),
            Some(&Val::Text("parked".into()))
        );
        assert_eq!(
            Bus::state_get(&mut live, StateKey::PowerManager)
                .unwrap()
                .get("state"),
            Some(&Val::Text("running".into()))
        );
        assert_eq!(
            Bus::state_get(&mut live, StateKey::VersionMdb)
                .unwrap()
                .get("version_id"),
            Some(&Val::Text("1.2.3".into()))
        );
        assert!(!Bus::set_has(&mut live, SET_POWER_INHIBITS, "install:mdb-boot").unwrap());

        let mirror_gen = live.generation();
        writer
            .set_add(SET_POWER_INHIBITS, "install:mdb-boot")
            .unwrap();
        assert!(live.wait_change(mirror_gen, Duration::from_secs(2)) > mirror_gen);
        assert!(Bus::set_has(&mut live, SET_POWER_INHIBITS, "install:mdb-boot").unwrap());

        let mirror_gen = live.generation();
        writer
            .state_push(
                StateKey::PowerManagerBusy,
                &[("install:mdb-boot".into(), Val::Text("block".into()))],
            )
            .unwrap();
        assert!(live.wait_change(mirror_gen, Duration::from_secs(2)) > mirror_gen);
        assert_eq!(
            Bus::state_get(&mut live, StateKey::PowerManagerBusy)
                .unwrap()
                .get("install:mdb-boot"),
            Some(&Val::Text("block".into()))
        );

        drop(live);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
