//! The `ota` status reporter.
//!
//! Every state transition writes all affected `ota` fields in **one atomic
//! batch** (a bus `Transaction`) so a consumer never sees an inconsistent
//! snapshot such as `status=downloading` without a `download-progress`.
//! Terminal transitions also append a `reset` event and failures append an
//! `error` event to the bounded `ota:errors` stream.

use crate::bus::Bus;
use scootie_bus::broker::Val;
use scootie_bus::client::Op;
use scootie_bus::state_keys_capnp::StateKey;

use crate::bus::*;
use crate::config::Component;

/// Typed error returned by [`Reporter`] bus publication operations.
#[derive(Debug)]
pub enum StatusError {
    Bus(scootie_bus::BusError),
}

impl std::fmt::Display for StatusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StatusError::Bus(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for StatusError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            StatusError::Bus(err) => Some(err),
        }
    }
}

impl From<scootie_bus::BusError> for StatusError {
    fn from(err: scootie_bus::BusError) -> Self {
        StatusError::Bus(err)
    }
}

impl From<StatusError> for String {
    fn from(err: StatusError) -> Self {
        err.to_string()
    }
}

/// The published status values (`status.Status`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Idle,
    Downloading,
    Preparing,
    Installing,
    PendingReboot,
    Error,
    /// `apply-staged-updates` found nothing applicable.
    StagedNoop,
}

impl Status {
    pub fn wire(self) -> &'static str {
        match self {
            Status::Idle => "idle",
            Status::Downloading => "downloading",
            Status::Preparing => "preparing",
            Status::Installing => "installing",
            Status::PendingReboot => "pending-reboot",
            Status::Error => "error",
            Status::StagedNoop => "staged-noop",
        }
    }

    pub fn parse(s: &str) -> Option<Status> {
        match s {
            "idle" => Some(Status::Idle),
            "downloading" => Some(Status::Downloading),
            "preparing" => Some(Status::Preparing),
            "installing" => Some(Status::Installing),
            "pending-reboot" => Some(Status::PendingReboot),
            "error" => Some(Status::Error),
            "staged-noop" => Some(Status::StagedNoop),
            _ => None,
        }
    }
}

/// `preview-status` values (`status.Preview*`). A preview answers what a
/// channel switch would fetch now; it never touches the update state machine.
pub const PREVIEW_CHECKING: &str = "checking";
pub const PREVIEW_READY: &str = "ready";
pub const PREVIEW_UNAVAILABLE: &str = "unavailable";
pub const PREVIEW_ERROR: &str = "error";

/// MDB-side DBC preflight assessment values (`preflight-result:dbc`).
pub const DBC_PREFLIGHT_AVAILABLE: &str = "available";
pub const DBC_PREFLIGHT_UP_TO_DATE: &str = "up-to-date";
pub const DBC_PREFLIGHT_PENDING_REBOOT: &str = "pending-reboot";
pub const DBC_PREFLIGHT_NO_RELEASE: &str = "no-release";
pub const DBC_PREFLIGHT_UNKNOWN: &str = "unknown";

/// Provenance markers for `state-origin:dbc`.
pub const STATE_ORIGIN_LIVE: &str = "live";
pub const STATE_ORIGIN_CACHED: &str = "cached";

/// What one transfer moved, and how. This is the only transfer
/// accounting the status carries: the zchunk model reports reused bytes,
/// fetched bytes and the plan's total — nothing else is tracked.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TransferStats {
    /// Bytes reused from the active slot / range cache.
    pub reused: u64,
    /// Bytes fetched from the chosen source.
    pub fetched: u64,
    /// The plan's total byte count.
    pub total: u64,
    /// Where the bytes came from.
    pub source: crate::swupdate::SourceKind,
    /// The install method the plan chose.
    pub method: crate::config::Method,
}

impl TransferStats {
    /// The `ota` fields for one component, as one atomic batch.
    pub fn fields(&self, component: Component) -> Vec<(String, Val)> {
        let t = |s: String| Val::Text(s);
        vec![
            (field(F_REUSED, component), t(self.reused.to_string())),
            (field(F_FETCHED, component), t(self.fetched.to_string())),
            (field(F_TOTAL, component), t(self.total.to_string())),
            (
                field(F_SOURCE, component),
                t(self.source.wire().to_string()),
            ),
            (
                field(F_UPDATE_METHOD, component),
                t(self.method.wire().to_string()),
            ),
        ]
    }
}

/// The `ota` hash view for one component.
#[derive(Clone, Copy, Debug)]
pub struct Reporter {
    pub component: Component,
}

impl Reporter {
    pub fn new(component: Component) -> Reporter {
        Reporter { component }
    }

    pub fn field(&self, name: &str) -> String {
        field(name, self.component)
    }

    fn push(&self, bus: &mut dyn Bus, fields: Vec<(String, Val)>) -> Result<(), StatusError> {
        let phase = fields
            .iter()
            .find(|(key, _)| key == &self.field(F_STATUS))
            .and_then(|(_, value)| match value {
                Val::Text(s) => Status::parse(s),
                _ => None,
            });
        let result = bus.state_push(StateKey::Ota, &fields).map(|_| ());
        if let Some(phase) = phase {
            if result.is_ok() {
                log::info!("OTA {} phase={}", self.component.wire(), phase.wire());
            } else {
                log::warn!("OTA {} phase publication failed", self.component.wire());
            }
        }
        result.map_err(StatusError::from)
    }

    /// A terminal transition: set the status and clear everything else, with a
    /// `reset` stream event in the same batch.
    fn terminal(&self, bus: &mut dyn Bus, st: Status) -> Result<(), StatusError> {
        log::info!("OTA {} terminal phase={}", self.component.wire(), st.wire());
        let mut fields = self.cleared_fields();
        fields[0] = (self.field(F_STATUS), Val::Text(st.wire().to_string()));
        if self.component == Component::Dbc {
            fields.push((
                self.field(F_STATE_ORIGIN),
                Val::Text(STATE_ORIGIN_LIVE.to_string()),
            ));
        }
        let ops = [
            Op::Push(StateKey::Ota, fields),
            Op::TopicPublish(
                TOPIC_OTA_ERRORS.to_string(),
                json_obj(&[("event", "reset"), ("component", self.component.wire())]),
                TOPIC_OTA_ERRORS_MAX_LEN,
            ),
        ];
        bus.transaction(&ops).map_err(StatusError::from)
    }

    fn cleared_fields(&self) -> Vec<(String, Val)> {
        let t = |s: &str| Val::Text(s.to_string());
        vec![
            (self.field(F_STATUS), t("")),
            (self.field(F_UPDATE_VERSION), t("")),
            (self.field(F_UPDATE_METHOD), t("")),
            (self.field(F_INSTALLED_VERSION), t("")),
            (self.field(F_DOWNLOAD_PROGRESS), t("")),
            (self.field(F_DOWNLOAD_BYTES), t("")),
            (self.field(F_DOWNLOAD_TOTAL), t("")),
            (self.field(F_INSTALL_PROGRESS), t("")),
            (self.field(F_ERROR), t("")),
            (self.field(F_ERROR_MESSAGE), t("")),
            (self.field(F_COMMIT_GATE), t("")),
            (self.field(F_COMMIT_GATE_REASON), t("")),
            (self.field(F_COMMIT_GATE_DEADLINE), t("")),
            (self.field(F_REUSED), t("")),
            (self.field(F_FETCHED), t("")),
            (self.field(F_TOTAL), t("")),
            (self.field(F_SOURCE), t("")),
        ]
    }

    /// Startup: `status=idle` and the plan default method (`Initialize`).
    pub fn initialize(&self, bus: &mut dyn Bus, method: &str) -> Result<(), StatusError> {
        let mut fields = self.cleared_fields();
        fields[0] = (
            self.field(F_STATUS),
            Val::Text(Status::Idle.wire().to_string()),
        );
        fields[2] = (self.field(F_UPDATE_METHOD), Val::Text(method.to_string()));
        if self.component == Component::Dbc {
            fields.push((
                self.field(F_STATE_ORIGIN),
                Val::Text(STATE_ORIGIN_LIVE.to_string()),
            ));
        }
        self.push(bus, fields)
    }

    pub fn set_idle(&self, bus: &mut dyn Bus) -> Result<(), StatusError> {
        self.terminal(bus, Status::Idle)
    }

    pub fn set_staged_noop(&self, bus: &mut dyn Bus) -> Result<(), StatusError> {
        self.terminal(bus, Status::StagedNoop)
    }

    /// `SetDownloading(version, method)`.
    pub fn set_downloading(
        &self,
        bus: &mut dyn Bus,
        version: &str,
        method: &str,
    ) -> Result<(), StatusError> {
        let t = |s: &str| Val::Text(s.to_string());
        let mut fields = vec![
            (self.field(F_STATUS), t(Status::Downloading.wire())),
            (self.field(F_UPDATE_VERSION), t(version)),
            (self.field(F_UPDATE_METHOD), t(method)),
            (self.field(F_DOWNLOAD_PROGRESS), t("0")),
            (self.field(F_DOWNLOAD_BYTES), t("0")),
            (self.field(F_DOWNLOAD_TOTAL), t("0")),
            (self.field(F_INSTALL_PROGRESS), t("0")),
            (self.field(F_INSTALLED_VERSION), t("")),
            (self.field(F_ERROR), t("")),
            (self.field(F_ERROR_MESSAGE), t("")),
        ];
        if self.component == Component::Dbc {
            fields.push((self.field(F_STATE_ORIGIN), t(STATE_ORIGIN_LIVE)));
        }
        self.push(bus, fields)
    }

    pub fn set_preparing(&self, bus: &mut dyn Bus) -> Result<(), StatusError> {
        let t = |s: &str| Val::Text(s.to_string());
        let mut fields = vec![
            (self.field(F_STATUS), t(Status::Preparing.wire())),
            (self.field(F_DOWNLOAD_PROGRESS), t("")),
            (self.field(F_DOWNLOAD_BYTES), t("")),
            (self.field(F_DOWNLOAD_TOTAL), t("")),
            (self.field(F_INSTALL_PROGRESS), t("0")),
        ];
        if self.component == Component::Dbc {
            fields.push((self.field(F_STATE_ORIGIN), t(STATE_ORIGIN_LIVE)));
        }
        self.push(bus, fields)
    }

    pub fn set_installing(&self, bus: &mut dyn Bus) -> Result<(), StatusError> {
        let t = |s: &str| Val::Text(s.to_string());
        let mut fields = vec![
            (self.field(F_STATUS), t(Status::Installing.wire())),
            (self.field(F_DOWNLOAD_PROGRESS), t("")),
            (self.field(F_DOWNLOAD_BYTES), t("")),
            (self.field(F_DOWNLOAD_TOTAL), t("")),
            (self.field(F_INSTALL_PROGRESS), t("0")),
        ];
        if self.component == Component::Dbc {
            fields.push((self.field(F_STATE_ORIGIN), t(STATE_ORIGIN_LIVE)));
        }
        self.push(bus, fields)
    }

    /// `SetPendingReboot` / `SetPendingRebootForVersion`.
    pub fn set_pending_reboot(
        &self,
        bus: &mut dyn Bus,
        target: Option<&str>,
    ) -> Result<(), StatusError> {
        let t = |s: &str| Val::Text(s.to_string());
        let mut fields = vec![
            (self.field(F_STATUS), t(Status::PendingReboot.wire())),
            (self.field(F_DOWNLOAD_PROGRESS), t("")),
            (self.field(F_DOWNLOAD_BYTES), t("")),
            (self.field(F_DOWNLOAD_TOTAL), t("")),
            (self.field(F_INSTALL_PROGRESS), t("")),
        ];
        if let Some(v) = target {
            fields.push((self.field(F_UPDATE_VERSION), t(v)));
            fields.push((self.field(F_INSTALLED_VERSION), t(v)));
        }
        if self.component == Component::Dbc {
            fields.push((self.field(F_STATE_ORIGIN), t(STATE_ORIGIN_LIVE)));
        }
        self.push(bus, fields)
    }

    /// Publish MDB-side DBC preflight assessment fields atomically.
    pub fn set_dbc_preflight(
        &self,
        bus: &mut dyn Bus,
        result: &str,
        version: &str,
        checked_at: &str,
    ) -> Result<(), StatusError> {
        let t = |s: &str| Val::Text(s.to_string());
        self.push(
            bus,
            vec![
                (self.field(F_PREFLIGHT_RESULT), t(result)),
                (self.field(F_PREFLIGHT_VERSION), t(version)),
                (self.field(F_PREFLIGHT_TIME), t(checked_at)),
            ],
        )
    }

    /// `SetCommitGate`: what the commit gate is doing, as its own `ota` fields
    /// (`commit-gate`, `commit-gate-reason`, `commit-gate-deadline`). It is not
    /// a status transition: the component keeps `pending-reboot`/`error`.
    ///
    /// `deadline_ms` is `None` for a settled verdict, which clears the field.
    pub fn set_commit_gate(
        &self,
        bus: &mut dyn Bus,
        state: &str,
        reason: &str,
        deadline_ms: Option<u64>,
    ) -> Result<(), StatusError> {
        log::debug!("OTA {} commit gate={state}", self.component.wire());
        let t = |s: &str| Val::Text(s.to_string());
        self.push(
            bus,
            vec![
                (self.field(F_COMMIT_GATE), t(state)),
                (self.field(F_COMMIT_GATE_REASON), t(reason)),
                (
                    self.field(F_COMMIT_GATE_DEADLINE),
                    t(&deadline_ms.map(|ms| ms.to_string()).unwrap_or_default()),
                ),
            ],
        )
    }

    /// `SetPreviewChecking`: a preview of `channel` is in flight. The previous
    /// answer's fields are cleared in the same batch, so a consumer cannot read
    /// a stale result for another channel as if it answered this one.
    pub fn set_preview_checking(
        &self,
        bus: &mut dyn Bus,
        channel: &str,
    ) -> Result<(), StatusError> {
        let t = |s: &str| Val::Text(s.to_string());
        self.push(
            bus,
            vec![
                (self.field("preview-channel"), t(channel)),
                (self.field("preview-status"), t(PREVIEW_CHECKING)),
                (self.field("preview-result"), t("")),
                (self.field("preview-version"), t("")),
                (self.field("preview-size"), t("")),
                (self.field("preview-method"), t("")),
                (self.field("preview-download-size"), t("")),
            ],
        )
    }

    /// Write a finished preview result in one atomic batch. `size` is the full
    /// image size; `download_size` is `None` when the index carries no size for
    /// the selected plan.
    ///
    /// `preview-result` holds the compact summary
    /// (`available` / `up-to-date` / `unavailable` / `error`).
    #[allow(clippy::too_many_arguments)]
    pub fn set_preview_result(
        &self,
        bus: &mut dyn Bus,
        channel: &str,
        status: &str,
        version: &str,
        size: u64,
        method: &str,
        download_size: Option<u64>,
    ) -> Result<(), StatusError> {
        let t = |s: &str| Val::Text(s.to_string());
        let result = match (status, method) {
            (PREVIEW_READY, "none") => "up-to-date",
            (PREVIEW_READY, _) => "available",
            _ => status,
        };
        // A zero size is omitted, and a download size is only emitted once a
        // method names a plan.
        let size = if size > 0 {
            size.to_string()
        } else {
            String::new()
        };
        let download = match (method.is_empty(), download_size) {
            (true, _) | (false, None) => String::new(),
            (false, Some(n)) => n.to_string(),
        };
        self.push(
            bus,
            vec![
                (self.field("preview-channel"), t(channel)),
                (self.field("preview-status"), t(status)),
                (self.field("preview-result"), t(result)),
                (self.field("preview-version"), t(version)),
                (self.field("preview-size"), t(&size)),
                (self.field("preview-method"), t(method)),
                (self.field("preview-download-size"), t(&download)),
            ],
        )
    }

    /// Failure: the error fields and the `ota:errors` entry in one batch.
    pub fn set_error(
        &self,
        bus: &mut dyn Bus,
        code: &str,
        message: &str,
    ) -> Result<(), StatusError> {
        // Transport errors may contain signed URLs or credentials. The stable
        // error code identifies the failed operation without exposing payloads.
        log::error!("OTA {} failed code={code}", self.component.wire());
        // An install failure's message is the installer's own last output line:
        // device paths and handler diagnostics, never a URL with credentials.
        // Without it the log says "install-failed" and nothing else, which is
        // exactly the blind spot a field failure leaves.
        if code == "install-failed" {
            log::error!("OTA {} installer said: {message}", self.component.wire());
        }
        let t = |s: &str| Val::Text(s.to_string());
        let mut fields = vec![
            (self.field(F_STATUS), t(Status::Error.wire())),
            (self.field(F_ERROR), t(code)),
            (self.field(F_ERROR_MESSAGE), t(message)),
            (self.field(F_INSTALLED_VERSION), t("")),
            (self.field(F_DOWNLOAD_PROGRESS), t("")),
            (self.field(F_DOWNLOAD_BYTES), t("")),
            (self.field(F_DOWNLOAD_TOTAL), t("")),
            (self.field(F_INSTALL_PROGRESS), t("")),
        ];
        if self.component == Component::Dbc {
            fields.push((self.field(F_STATE_ORIGIN), t(STATE_ORIGIN_LIVE)));
        }
        let ops = [
            Op::Push(StateKey::Ota, fields),
            Op::TopicPublish(
                TOPIC_OTA_ERRORS.to_string(),
                json_obj(&[
                    ("event", "error"),
                    ("component", self.component.wire()),
                    ("code", code),
                    ("message", message),
                ]),
                TOPIC_OTA_ERRORS_MAX_LEN,
            ),
        ];
        bus.transaction(&ops).map_err(StatusError::from)
    }

    /// Partial progress update: `status` is untouched.
    pub fn set_download_progress(
        &self,
        bus: &mut dyn Bus,
        done: u64,
        total: u64,
    ) -> Result<(), StatusError> {
        let pct = (done * 100).checked_div(total).unwrap_or(0);
        self.push(
            bus,
            vec![
                (self.field(F_DOWNLOAD_PROGRESS), Val::Text(pct.to_string())),
                (self.field(F_DOWNLOAD_BYTES), Val::Text(done.to_string())),
                (self.field(F_DOWNLOAD_TOTAL), Val::Text(total.to_string())),
            ],
        )
    }

    /// Partial install progress update (`0..=100`): `status` is untouched.
    pub fn set_install_progress(&self, bus: &mut dyn Bus, pct: u8) -> Result<(), StatusError> {
        let pct = pct.min(100);
        self.push(
            bus,
            vec![(self.field(F_INSTALL_PROGRESS), Val::Text(pct.to_string()))],
        )
    }

    /// Publish the transfer accounting of the current plan. The
    /// range server's [`TransferStats`] is the only source of these numbers.
    pub fn set_transfer_stats(
        &self,
        bus: &mut dyn Bus,
        stats: &TransferStats,
    ) -> Result<(), StatusError> {
        self.push(bus, stats.fields(self.component))
    }

    pub fn set_heartbeat(&self, bus: &mut dyn Bus, at_ms: u64) -> Result<(), StatusError> {
        self.push(
            bus,
            vec![(self.field(F_HEARTBEAT), Val::Text(at_ms.to_string()))],
        )
    }
}

/// Build a compact JSON object payload for the `ota:errors` topic.
pub fn json_obj(pairs: &[(&str, &str)]) -> Vec<u8> {
    let mut map = serde_json::Map::with_capacity(pairs.len());
    for (k, v) in pairs {
        map.insert(
            (*k).to_string(),
            serde_json::Value::String((*v).to_string()),
        );
    }
    serde_json::Value::Object(map).to_string().into_bytes()
}

#[cfg(test)]
#[path = "../tests/unit/status.rs"]
mod tests;
