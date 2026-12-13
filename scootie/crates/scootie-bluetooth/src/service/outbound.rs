//! Outbound state mirroring from the bus to the nRF52 and USOCK frame encoders.

use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;

use crate::cbor::{self, Value};
use crate::consts::*;
use crate::link::NrfLink;
use crate::usock;

use super::Service;

/// The watched keys and the fields forwarded to the nRF. `system.mdb-version`
/// only: `system.nrf-fw-version` is what the nRF itself reported, and echoing it
/// back would be a frame loop.
pub(super) const WATCH: &[(StateKey, &[&str])] = &[
    (
        StateKey::Vehicle,
        &["state", "seatbox:lock", "handlebar:lock-sensor"],
    ),
    (StateKey::EngineEcu, &["odometer"]),
    (StateKey::System, &["mdb-version"]),
    (
        StateKey::Battery0,
        &["state", "present", "charge", "cycle-count"],
    ),
    (
        StateKey::Battery1,
        &["state", "present", "charge", "cycle-count"],
    ),
    (
        StateKey::PowerManager,
        &["state", "wakeup-seq", "wake-timer-seconds"],
    ),
    (StateKey::Navigation, &["destination"]),
    // `tap` makes every physical authentication distinct, so a repeat tap
    // re-arms the pairing window while a re-sent identical hash does not.
    (
        StateKey::Keycard,
        &["command-result", "authentication", "tap"],
    ),
    (StateKey::Alarm, &["status", "trigger:source"]),
    (StateKey::Ble, &["pin-code"]),
];

impl Service {
    /// Read every watched key and forward the fields that changed. On the first
    /// pass nothing is cached, so this also serves as the initial state push.
    pub(super) fn forward_watched(
        &mut self,
        bus: &mut Client,
        link: &mut dyn NrfLink,
    ) -> Result<(), String> {
        for (key, fields) in WATCH {
            let Ok((hash, gens)) = self.read_state_gen(bus, *key) else {
                continue;
            };
            for field in *fields {
                let Some(value) = hash.get(*field) else {
                    continue;
                };
                let text = value.to_string();
                // A cleared pairing PIN is the removal command; every other
                // watched field only forwards truthy values.
                let clearing_pin = *key == StateKey::Ble && *field == "pin-code";
                if text.is_empty() && !clearing_pin {
                    continue;
                }
                let generation = gens.get(*field).copied().unwrap_or(0);
                let slot = format!("{key:?}.{field}");
                if self.bridge.seen.get(&slot) == Some(&(text.clone(), generation)) {
                    continue;
                }
                self.emit(*key, field, &text, &hash, bus, link)?;
                // Only a delivered value is marked seen: a failed write must be
                // retried on the next tick instead of being lost.
                self.bridge.seen.insert(slot, (text, generation));
            }
        }
        Ok(())
    }

    fn emit(
        &mut self,
        key: StateKey,
        field: &str,
        value: &str,
        hash: &Hash,
        bus: &mut Client,
        link: &mut dyn NrfLink,
    ) -> Result<(), String> {
        match (key, field) {
            (StateKey::Vehicle, "state") => {
                if let Some(v) = vehicle_state_to_int(value) {
                    self.w_u16(link, T_VEHICLE_STATE, S_VEHICLE_STATE, v)?;
                }
            }
            (StateKey::Vehicle, "seatbox:lock") => {
                let open = if value == "open" { 1 } else { 0 };
                self.w_u16(link, T_VEHICLE_STATE, S_VEHICLE_SEATBOX, open)?;
            }
            (StateKey::Vehicle, "handlebar:lock-sensor") => {
                let unlocked = u16::from(value == "unlocked");
                self.w_u16(link, T_VEHICLE_STATE, S_VEHICLE_HANDLEBAR, unlocked)?;
            }
            (StateKey::EngineEcu, "odometer") => {
                if let Ok(n) = value.parse::<i32>() {
                    self.w_i32(link, T_SCOOTER_INFO, S_INFO_MILEAGE, n)?;
                }
            }
            (StateKey::System, "mdb-version") => {
                self.w_text(link, T_SCOOTER_INFO, S_INFO_SOFTWARE_VERSION, value)?
            }
            (StateKey::Battery0 | StateKey::Battery1, _) => {
                let slot1 = key == StateKey::Battery1;
                let subtype = match field {
                    "state" => {
                        if slot1 {
                            S_BAT_SLOT1_STATE
                        } else {
                            S_BAT_SLOT0_STATE
                        }
                    }
                    "present" => {
                        if slot1 {
                            S_BAT_SLOT1_PRESENT
                        } else {
                            S_BAT_SLOT0_PRESENT
                        }
                    }
                    "cycle-count" => {
                        if slot1 {
                            S_BAT_SLOT1_CYCLES
                        } else {
                            S_BAT_SLOT0_CYCLES
                        }
                    }
                    "charge" => {
                        if slot1 {
                            S_BAT_SLOT1_CHARGE
                        } else {
                            S_BAT_SLOT0_CHARGE
                        }
                    }
                    _ => return Ok(()),
                };
                let n = match field {
                    "state" => battery_state_to_int(value),
                    "present" => u16::from(matches!(value, "true" | "1")),
                    _ => value.parse::<u16>().unwrap_or(0),
                };
                self.w_u16(link, T_BATTERY, subtype, n)?;
            }
            (StateKey::PowerManager, "state") => self.emit_pm_state(value, hash, bus, link)?,
            (StateKey::PowerManager, "wakeup-seq") => match value.parse::<u64>() {
                Ok(seq) if seq > self.wake.last_wakeup_seq => {
                    self.perform_post_wake_recovery(link)?;
                    self.wake.last_wakeup_seq = seq;
                    self.wake.needs_wake_recovery = false;
                    self.wake.wake_recovered_seq = Some(seq);
                }
                Ok(_) => {}
                Err(e) => log::warn!("invalid wakeup-seq {value:?}: {e}"),
            },
            (StateKey::PowerManager, "wake-timer-seconds") => match value.parse::<u32>() {
                Ok(seconds) => self.w_i32(
                    link,
                    T_POWER_MANAGEMENT,
                    S_PM_WAKE_TIMER_SET,
                    seconds as i32,
                )?,
                Err(e) => log::warn!("invalid wake-timer-seconds {value:?}: {e}"),
            },
            (StateKey::Navigation, "destination") => {
                let active = u16::from(!value.is_empty());
                self.w_u16(link, T_SCOOTER_INFO, S_INFO_NAVIGATION_ACTIVE, active)?;
            }
            (StateKey::Alarm, "status") => {
                self.w_text(link, T_ALARM, S_ALARM_STATUS, value)?;
                let armed = u16::from(matches!(
                    value,
                    "armed" | "level-1-triggered" | "level-2-triggered"
                ));
                self.w_u16(link, T_ALARM, S_ALARM_MOTION_ARMED, armed)?;
            }
            (StateKey::Alarm, "trigger:source") => {
                // The source and its timestamp travel joined by a comma.
                let timestamp = hash
                    .get("trigger:timestamp")
                    .map(|v| v.to_string())
                    .unwrap_or_default();
                self.w_text(
                    link,
                    T_ALARM,
                    S_ALARM_LAST_TRIGGER,
                    &format!("{value},{timestamp}"),
                )?;
            }
            (StateKey::Keycard, "authentication") if value == "passed" => {
                // Physical pairing-window bootstrap. Only `scootie-keycard` publishes
                // this, on a real credential at the reader; a bus state change
                // is not a BLE request, so no share-path session can produce
                // it. The `tap` counter makes each tap distinct, so a repeat
                // tap re-arms but a re-sent identical hash does not.
                let kind = hash.get("type").map(|v| v.to_string()).unwrap_or_default();
                let tap = hash.get("tap").map(|v| v.to_string()).unwrap_or_default();
                if kind == "scooter"
                    && self.phone.keycard_armed_tap.as_deref() != Some(tap.as_str())
                {
                    let frame =
                        usock::try_encode_frame(T_BLE_PAIRING_WINDOW, &[PAIRING_BOOTSTRAP_TTL_S])
                            .map_err(|e| e.to_string())?;
                    link.write(&frame).map_err(|e| e.to_string())?;
                    log::info!(
                        "window armed by keycard authentication, ttl={PAIRING_BOOTSTRAP_TTL_S}s"
                    );
                    self.phone.keycard_armed_tap = Some(tap);
                }
            }
            (StateKey::Ble, "pin-code") if value.is_empty() => {
                self.w_u16(link, T_BLE_PARAM + S_BLE_PIN_REMOVE, 0, 1)?
            }
            _ => {}
        }
        Ok(())
    }

    /// Power-manager state gates the data stream and asks the nRF
    /// for the hibernation level.
    fn emit_pm_state(
        &mut self,
        state: &str,
        hash: &Hash,
        bus: &mut Client,
        link: &mut dyn NrfLink,
    ) -> Result<(), String> {
        let level = match state {
            "running" => 1,
            "suspending" => 0,
            "hibernating" | "hibernating-manual" | "hibernating-timer" | "hibernating-for"
            | "hibernating-l2" => 2,
            "suspending-imminent" | "suspending-pending" => 3,
            "hibernating-imminent"
            | "hibernating-manual-imminent"
            | "hibernating-timer-imminent"
            | "hibernating-for-imminent"
            | "hibernating-pending"
            | "hibernating-manual-pending"
            | "hibernating-timer-pending"
            | "hibernating-for-pending" => 4,
            "reboot" => 5,
            // reboot-imminent / reboot-pending present as running.
            "reboot-imminent" | "reboot-pending" => 1,
            _ => 1,
        };
        if state == "suspending" {
            self.w_u16(link, T_DATA_STREAM, S_DATA_STREAM_ENABLE, 0)?;
        }
        self.w_u16(link, T_POWER_MANAGEMENT, S_PM_STATE, level)?;

        match state {
            "suspending" => {
                self.wake.needs_wake_recovery = true;
                self.wake.wake_recovered_seq = None;
            }
            "suspending-imminent" => {
                self.wake.needs_wake_recovery = true;
                self.wake.wake_recovered_seq = None;
                self.w_u16(link, T_DATA_STREAM, S_DATA_STREAM_ENABLE, 0)?;
            }
            "running" => {
                let current_seq = wakeup_seq_from_hash(hash);
                let already_recovered =
                    current_seq.is_some() && current_seq == self.wake.wake_recovered_seq;
                if self.wake.needs_wake_recovery && !already_recovered {
                    self.perform_post_wake_recovery(link)?;
                    self.wake.needs_wake_recovery = false;
                    if let Some(seq) = current_seq {
                        if seq > self.wake.last_wakeup_seq {
                            self.wake.last_wakeup_seq = seq;
                        }
                        self.wake.wake_recovered_seq = Some(seq);
                    }
                }
            }
            "hibernating" | "hibernating-manual" | "hibernating-timer" | "hibernating-for" => {
                self.wake.needs_wake_recovery = true;
                self.wake.wake_recovered_seq = None;
                // Silence the stream first, so nothing wakes the iMX again.
                self.w_u16(link, T_DATA_STREAM, S_DATA_STREAM_ENABLE, 0)?;
                self.w_u16(link, T_POWER_MANAGEMENT, S_PM_POWER_REQUEST, HIBERNATION_L1)?;
                bus.state_push(
                    StateKey::PowerManager,
                    &[("power-state-sent".to_string(), Val::Text(state.to_string()))],
                )?;
            }
            "hibernating-l2" => {
                self.wake.needs_wake_recovery = true;
                self.wake.wake_recovered_seq = None;
                self.w_u16(link, T_DATA_STREAM, S_DATA_STREAM_ENABLE, 0)?;
                self.w_u16(link, T_POWER_MANAGEMENT, S_PM_POWER_REQUEST, HIBERNATION_L2)?;
                bus.state_push(
                    StateKey::PowerManager,
                    &[("power-state-sent".to_string(), Val::Text(state.to_string()))],
                )?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Re-enable the nRF data stream and renegotiate the 1 Mbaud UART link
    /// after resuming from suspend.
    fn perform_post_wake_recovery(&mut self, link: &mut dyn NrfLink) -> Result<(), String> {
        self.w_u16(link, T_DATA_STREAM, S_DATA_STREAM_ENABLE, 1)?;
        self.w_u16(link, T_DATA_STREAM, S_DATA_STREAM_SYNC, 1)?;
        // Resume: the port is back at the boot baud, so renegotiate the
        // fast link behind the stream restart.
        self.nrf.link.start_negotiation(self.lifecycle.now_ms, link);
        Ok(())
    }

    /// Send the BLE firmware version request (the 2-minute check-in) and the
    /// host-session capability handshake in one frame.
    pub(super) fn w_host_session(
        &mut self,
        link: &mut dyn NrfLink,
        nonce: i32,
    ) -> Result<(), String> {
        let payload = cbor::encode_entries(
            T_BLE_VERSION,
            &[
                (S_BLE_VERSION_REQUEST, Value::U64(0)),
                (
                    S_BLE_VERSION_HOST_SESSION,
                    Value::Array(vec![
                        Value::I64(HOST_SESSION_PROTOCOL_VERSION as i64),
                        Value::I64(HOST_CAP_EXTERNAL_TEMPERATURE as i64),
                        Value::I64(nonce as i64),
                    ]),
                ),
            ],
        );
        let frame =
            usock::try_encode_frame(T_BLE_VERSION as u8, &payload).map_err(|e| e.to_string())?;
        link.write(&frame).map_err(|e| e.to_string())
    }

    pub(super) fn w_u16(
        &mut self,
        link: &mut dyn NrfLink,
        msg_type: u16,
        subtype: u16,
        v: u16,
    ) -> Result<(), String> {
        let payload = cbor::encode(msg_type, subtype, &Value::U64(v as u64));
        let frame = usock::try_encode_frame(msg_type as u8, &payload).map_err(|e| e.to_string())?;
        link.write(&frame).map_err(|e| e.to_string())
    }

    pub(super) fn w_i32(
        &mut self,
        link: &mut dyn NrfLink,
        msg_type: u16,
        subtype: u16,
        v: i32,
    ) -> Result<(), String> {
        let payload = cbor::encode(msg_type, subtype, &Value::I64(v as i64));
        let frame = usock::try_encode_frame(msg_type as u8, &payload).map_err(|e| e.to_string())?;
        link.write(&frame).map_err(|e| e.to_string())
    }

    /// A 64-bit integer frame (epoch seconds do not fit a `u16`).
    pub(super) fn w_u64_epoch(
        &mut self,
        link: &mut dyn NrfLink,
        msg_type: u16,
        subtype: u16,
        v: i64,
    ) -> Result<(), String> {
        let payload = cbor::encode(msg_type, subtype, &Value::U64(v as u64));
        let frame = usock::try_encode_frame(msg_type as u8, &payload).map_err(|e| e.to_string())?;
        link.write(&frame).map_err(|e| e.to_string())
    }

    pub(super) fn w_text(
        &mut self,
        link: &mut dyn NrfLink,
        msg_type: u16,
        subtype: u16,
        v: &str,
    ) -> Result<(), String> {
        let payload = cbor::encode(msg_type, subtype, &Value::Text(v.to_string()));
        let frame = usock::try_encode_frame(msg_type as u8, &payload).map_err(|e| e.to_string())?;
        link.write(&frame).map_err(|e| e.to_string())
    }
}

pub(super) fn wakeup_seq_from_hash(hash: &Hash) -> Option<u64> {
    hash.get("wakeup-seq")
        .and_then(|v| v.to_string().parse::<u64>().ok())
        .filter(|&seq| seq > 0)
}

/// Map a battery state string onto the nRF wire integer.
fn battery_state_to_int(state: &str) -> u16 {
    match state {
        "asleep" => BATTERY_ASLEEP,
        "idle" => BATTERY_IDLE,
        "active" => BATTERY_ACTIVE,
        _ => BATTERY_UNKNOWN,
    }
}

/// Map a vehicle state string to its BLE wire code. `None` means the string is
/// unrecognized and the BLE side keeps its previous value rather than showing a
/// misleading default.
fn vehicle_state_to_int(state: &str) -> Option<u16> {
    match state {
        "stand-by" => Some(0),
        "parked"
        | "hop-on-learning"
        | "waiting-handlebar"
        | "waiting-seatbox"
        | "waiting-hibernation"
        | "waiting-hibernation-advanced"
        | "waiting-hibernation-seatbox"
        | "waiting-hibernation-confirm" => Some(1),
        "ready-to-drive" => Some(2),
        "shutting-down" => Some(3),
        // Kept although no producer emits it: the
        // wire numbering reserves slot 4 for `updating` even though the state
        // is never entered, and the BLE side's numbering must not diverge from
        // that contract.
        "updating" => Some(4),
        "hop-on" => Some(6),
        _ => None,
    }
}
