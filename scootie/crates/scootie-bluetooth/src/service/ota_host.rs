//! OTA receiver host bridge (`TunnelHost`) and bus-side power-inhibitor /
//! range-capability cleanup helpers.

use std::path::Path;

use scootie_bus::broker::Val;
use scootie_bus::client::Client;
use scootie_bus::mirror::StateMirror;
use scootie_bus::state_keys_capnp::StateKey;

use super::mirror::{mirror_set_all, mirror_state_get};

use crate::consts::*;
use crate::mux::Mux;
use crate::ota;
use crate::ota::dbc_handoff::Handoff;
use crate::ota::handoff::{Installer, QueueInstaller};
use crate::ota::INHIBITOR_ID;

/// `power:inhibits` prefixes owned exclusively by `scootie-bluetooth`.
const OWNED_INHIBITOR_PREFIXES: &[&str] = &[
    "ble-files",
    INHIBITOR_ID,
    crate::firmware_update::INHIBIT_ID,
];

/// Clear every component's published `ota.range-*` fields on the bus.
pub(super) fn clear_published_range_capability(bus: &mut Client) {
    let fields: Vec<(String, Val)> = [
        ota::Component::Mdb,
        ota::Component::Dbc,
        ota::Component::Map,
    ]
    .into_iter()
    .flat_map(|component| ota::handoff::range_capability_fields(component, None))
    .collect();
    if let Err(e) = bus.state_push(StateKey::Ota, &fields) {
        log::warn!("OTA: clearing the range capability failed: {e}");
    }
}

fn is_owned_inhibitor(member: &str) -> bool {
    OWNED_INHIBITOR_PREFIXES.iter().any(|&base| {
        member == base
            || member
                .strip_prefix(base)
                .is_some_and(|rest| rest.starts_with(':'))
    })
}

/// Remove every `ble-files`, `ble-ota`, and `ble-dfu` member (including any
/// `:delay` / `:suspend-only` / `:block` variants) from `power:inhibits`.
pub(super) fn clear_owned_inhibitors(bus: &mut Client, mirror: Option<&StateMirror>) {
    if let Ok(members) = mirror_set_all(mirror, bus, "power:inhibits") {
        for member in members {
            if is_owned_inhibitor(&member) {
                let _ = bus.set_remove("power:inhibits", &member);
            }
        }
    } else {
        for base in OWNED_INHIBITOR_PREFIXES {
            let _ = bus.set_remove("power:inhibits", base);
        }
    }
}

/// The bus side of the OTA receiver: status/progress go out as CTRL events,
/// the install handoff is the existing update-service queue.
pub(super) struct TunnelHost<'a> {
    pub(super) bus: &'a mut Client,
    pub(super) mirror: Option<&'a StateMirror>,
    pub(super) mux: &'a mut Mux,
    pub(super) dbc: &'a mut Handoff,
    pub(super) now_ms: u64,
    pub(super) bulk_busy: bool,
}

impl ota::Host for TunnelHost<'_> {
    fn send_status(&mut self, payload: &[u8]) {
        // The mux's reliable channel replaces the wire ACK frames; forward
        // `OP_INSTALL_PROGRESS` (`[0x84, phase, pct, msg_len, msg...]`) as
        // `ota.progress` CTRL events so the app sees live install percentage,
        // `pending_reboot`, `success`, and failure messages in real time.
        if payload.len() >= 4 && payload[0] == ota::types::OP_INSTALL_PROGRESS {
            let phase = match payload[1] {
                ota::types::PHASE_VERIFYING => "verifying",
                ota::types::PHASE_INSTALLING => "installing",
                ota::types::PHASE_PENDING_REBOOT => "pending_reboot",
                ota::types::PHASE_SUCCESS => "success",
                ota::types::PHASE_FAILURE => "failure",
                ota::types::PHASE_IDLE => return, // `publish_status("idle")` already emits idle
                _ => return,
            };
            let pct = u64::from(payload[2].min(100));
            let msg_len = usize::from(payload[3]).min(payload.len().saturating_sub(4));
            let detail = std::str::from_utf8(&payload[4..4 + msg_len])
                .unwrap_or("")
                .to_string();
            let event = crate::ble_cbor::map([
                ("phase", crate::ble_cbor::Value::Text(phase.into())),
                ("pct", crate::ble_cbor::Value::U64(pct)),
                ("detail", crate::ble_cbor::Value::Text(detail)),
            ]);
            self.send_event("ota.progress", &event);
        }
    }

    fn set_inhibitor(&mut self) {
        let _ = self.bus.set_add("power:inhibits", INHIBITOR_ID);
    }

    fn clear_inhibitor(&mut self) {
        let _ = self.bus.set_remove("power:inhibits", INHIBITOR_ID);
    }

    fn installed_version(&mut self, component: ota::Component) -> String {
        let (key, field) = match component {
            ota::Component::Mdb => (StateKey::VersionMdb, "version_id"),
            ota::Component::Dbc => (StateKey::VersionDbc, "version_id"),
            ota::Component::Nrf => (StateKey::System, "nrf-fw-version"),
            ota::Component::Map => (StateKey::System, "map-version"),
        };
        mirror_state_get(self.mirror, self.bus, key)
            .ok()
            .and_then(|h| {
                h.get(field)
                    .or_else(|| {
                        (component != ota::Component::Map)
                            .then(|| h.get("version"))
                            .flatten()
                    })
                    .map(|v| v.to_string())
            })
            .unwrap_or_default()
    }

    fn supports_component(&mut self, _component: ota::Component) -> bool {
        true
    }

    fn install(&mut self, component: ota::Component, path: &Path) -> Result<(), String> {
        match component {
            ota::Component::Mdb => {
                let mut installer = QueueInstaller { bus: self.bus };
                installer.install(component, path)
            }
            // The DBC is a separate board: claim its update lock and transfer
            // the bundle from the handoff's worker thread.
            ota::Component::Dbc => self
                .dbc
                .start(self.bus, self.now_ms, path)
                .map_err(|e| e.to_string()),
            // The nRF zip was streamed to staging: hand it to the serial
            // updater on the next tick, outside this callback.
            ota::Component::Nrf => self
                .bus
                .queue_send(
                    Q_BLUETOOTH,
                    format!("firmware-update-file:{}", path.display()).as_bytes(),
                )
                .map_err(|e| e.to_string()),
            // A map is synchronized through its range session, never installed
            // from a staged bundle.
            ota::Component::Map => Err("map updates use a range session".to_owned()),
        }
    }

    fn install_error(&mut self, component: ota::Component) -> Option<String> {
        mirror_state_get(self.mirror, self.bus, StateKey::Ota)
            .ok()
            .and_then(|h| {
                let name = component.name();
                h.get(&format!("error-message:{name}"))
                    .or_else(|| h.get(&format!("error:{name}")))
                    .map(|v| v.to_string())
                    .filter(|v| !v.is_empty())
            })
    }

    fn publish_status(&mut self, status: &ota::Status) {
        let _ = self.bus.state_push(
            StateKey::OtaBle,
            &[
                ("state".to_string(), Val::Text(status.state.to_string())),
                (
                    "received-bytes".to_string(),
                    Val::Text(status.received_bytes.to_string()),
                ),
                (
                    "total-bytes".to_string(),
                    Val::Text(status.total_bytes.to_string()),
                ),
            ],
        );
        // Install progress is a CTRL event, not a telemetry signal.
        let pct = status
            .received_bytes
            .saturating_mul(100)
            .checked_div(status.total_bytes)
            .unwrap_or(0)
            .min(100);
        let payload = crate::ble_cbor::map([
            ("phase", crate::ble_cbor::Value::Text(status.state.into())),
            ("pct", crate::ble_cbor::Value::U64(pct)),
            (
                "detail",
                crate::ble_cbor::Value::Text(status.component.unwrap_or("").to_string()),
            ),
        ]);
        self.send_event("ota.progress", &payload);
    }

    fn file_transfer_busy(&mut self) -> bool {
        self.bulk_busy
    }

    fn publish_range_session(
        &mut self,
        component: ota::Component,
        session: Option<&ota::RangeOpen>,
    ) {
        let fields = ota::handoff::range_capability_fields(component, session);
        let pushed: Vec<(String, Val)> = fields;
        if !pushed.is_empty() {
            let _ = self.bus.state_push(StateKey::Ota, &pushed);
        }
        if session.is_none() {
            // Drain any leftover requests from a failed/aborted session so the
            // next delta install never inherits stale `range-req` entries.
            let req_queue = ota::handoff::range_req_queue(component);
            for _ in 0..512 {
                match self.bus.queue_try_receive(&req_queue) {
                    Ok(Some(_)) => continue,
                    _ => break,
                }
            }
        }
    }

    fn range_stats(&mut self, component: ota::Component) -> (u64, u64) {
        let Ok(hash) = mirror_state_get(self.mirror, self.bus, StateKey::Ota) else {
            return (0, 0);
        };
        let name = component.name();
        let parse = |field: &str| -> u64 {
            hash.get(&format!("{field}:{name}"))
                .and_then(|v| v.to_string().parse::<u64>().ok())
                .unwrap_or(0)
        };
        (parse("fetched"), parse("reused"))
    }

    fn notify_range(&mut self, component: ota::Component, request: &str) {
        let queue = format!("scooter:update:{}", component.name());
        let _ = self.bus.queue_send(&queue, request.as_bytes());
    }

    fn range_data(&mut self, component: ota::Component, offset: u64, data: &[u8]) {
        // update-service's loopback range server consumes `[offset:u64][bytes]`.
        let queue = ota::handoff::range_data_queue(component);
        let mut record = Vec::with_capacity(8 + data.len());
        record.extend_from_slice(&offset.to_le_bytes());
        record.extend_from_slice(data);
        if let Err(e) = self.bus.queue_send(&queue, &record) {
            log::debug!("OTA: range data to {queue} failed: {e}");
        }
    }

    fn clear_range_capability(&mut self) {
        let fields: Vec<(String, Val)> = [
            ota::Component::Mdb,
            ota::Component::Dbc,
            ota::Component::Map,
        ]
        .into_iter()
        .flat_map(|component| ota::handoff::range_capability_fields(component, None))
        .collect();
        let _ = self.bus.state_push(StateKey::Ota, &fields);
    }
}

impl TunnelHost<'_> {
    fn send_event(&mut self, name: &str, payload: &crate::ble_cbor::Value) {
        let event = crate::ble_cbor::map([
            ("ev", crate::ble_cbor::Value::Text(name.to_string())),
            ("p", payload.clone()),
        ]);
        let bytes = crate::ble_cbor::encode(&event);
        let _ = self.mux.send(CH_CTRL, &bytes);
    }
}
