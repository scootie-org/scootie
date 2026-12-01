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
