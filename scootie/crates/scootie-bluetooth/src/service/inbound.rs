//! Inbound USOCK frame dispatch, nRF52 message handlers, and control-board
//! battery fault/field decoding.

use scootie_bus::broker::Val;
use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::Origin;

use crate::cbor::{self, Value};
use crate::consts::*;
use crate::dfu::{self, FirmwareVersion};
use crate::link::NrfLink;

use super::Service;

/// Fault group for the control-board pack: `alert:N` and `fault:N` codes keep
/// the two wire slots apart in one broker set.
const CB_BATTERY_FAULT_GROUP: &str = "cb-battery";

impl Service {
    /// Dispatch one validated USOCK frame.
    ///
    /// The command-origin latch has exactly one set/clear site: this function.
    /// A `0xB6` ATT write that carries a tunnel path for an established session
    /// is a peer frame, so every queue write it causes is tagged with the
    /// session's principal; anything else (including the `0xB7`/`0xB8` frames
    /// the nRF emits itself) is local. `rpc::queue` is never routed through the
    /// tag — `Q_POWER`/`Q_BLUETOOTH` consumers read their payload verbatim.
    pub fn handle_frame(
        &mut self,
        id: u8,
        payload: &[u8],
        bus: &mut Client,
        link: &mut dyn NrfLink,
    ) -> Result<(), String> {
        if self.lifecycle.fatal {
            return Ok(());
        }
        self.lifecycle.frame_origin = if id == T_BLE_TUNNEL_IN
            && payload.first().is_some_and(|p| *p <= PATH_SHARE)
            && self.phone.session.hello_received
        {
            Origin::Remote {
                role: self.phone.session.role.code(),
                scopes: self.phone.session.scopes,
            }
        } else {
            Origin::Local
        };
        let result = self.dispatch_frame(id, payload, bus, link);
        self.lifecycle.frame_origin = Origin::Local;
        result
    }

    fn dispatch_frame(
        &mut self,
        id: u8,
        payload: &[u8],
        bus: &mut Client,
        link: &mut dyn NrfLink,
    ) -> Result<(), String> {
        // The new tunnel: `0xB6` carries one ATT write, `0xB8` a link event.
        match id {
            T_BLE_TUNNEL_IN => {
                self.handle_tunnel_in(payload, bus, link);
                return Ok(());
            }
            T_BLE_LINK => {
                self.handle_link_event(payload, bus, link);
                return Ok(());
            }
            _ => {}
        }
        // A decode failure is logged and the frame dropped; it is not
        // propagated as a link error, so no handler runs.
        let Ok(entries) = cbor::decode(payload) else {
            log::warn!("rx: CBOR decode failed ({} bytes)", payload.len());
            return Ok(());
        };
        // The retained-clock reply is one two-key map; route it as a whole.
        if entries.iter().any(|e| e.msg_type == T_RTC) {
            self.h_rtc(&entries, bus);
            return Ok(());
        }
        for e in entries {
            log::debug!("rx msg=0x{:04x} sub=0x{:04x}", e.msg_type, e.subtype);
            match e.msg_type {
                T_BLE_DEBUG => self.h_debug(e.subtype, &e.value, bus, link)?,
                T_BLE_VERSION => self.h_version(e.subtype, &e.value, bus)?,
                T_BLE_PARAM => self.h_param(e.subtype, &e.value, bus)?,
                T_POWER_MANAGEMENT => {
                    self.h_pm(e.subtype.wrapping_sub(e.msg_type), &e.value, bus, link)?
                }
                // The firmware emits the hibernation request with its own id
                // as both the outer frame id and the inner key; route it to
                // the same handler the power-management sub-type uses.
                T_PM_HIBERNATION_REQUEST => {
                    self.h_pm(S_PM_HIBERNATION_REQUEST, &e.value, bus, link)?
                }
                T_ACCELEROMETER => {
                    self.h_accelerometer(e.subtype.wrapping_sub(e.msg_type), &e.value, bus)?
                }
                T_SCOOTER_INFO => self.h_info(e.subtype, &e.value, bus, link)?,
                T_AUX_BATTERY => {
                    self.h_aux_battery(e.subtype.wrapping_sub(e.msg_type), &e.value, bus)?
                }
                T_BATTERY_INFO => {
                    self.h_battery_info(e.subtype.wrapping_sub(e.msg_type), &e.value, bus)?
                }
                // Power-mux state: 0 selects the auxiliary pack, else the
                // control board. The sub-key carries no further meaning.
                T_POWER_MUX => self.h_power_mux(&e.value, bus)?,
                T_LTC_CONTROL => self.h_ltc(e.subtype.wrapping_sub(e.msg_type), &e.value)?,

                T_DATA_STREAM => {
                    self.h_stream(e.subtype.wrapping_sub(e.msg_type), &e.value, bus)?
                }
                // Link-management responses (CAPS/BAUD_SET/PING/STATS) drive the
                // negotiated baud state; nothing reaches the bus from here.
                T_LINK => {
                    self.nrf
                        .link
                        .on_link_message(self.lifecycle.now_ms, e.subtype, &e.value, link)
                }
                // Vehicle state: the external temperature stream (subtype 4).
                T_VEHICLE_STATE => {
                    self.h_vehicle(e.subtype.wrapping_sub(e.msg_type), &e.value, bus)?
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Reset info `[reason, count]` → `power-manager:nrf-reset-reason`
    /// and `nrf-reset-count`, then ACK and re-push the cached state the reset
    /// nRF lost.
    fn h_debug(
        &mut self,
        subtype: u16,
        value: &Value,
        bus: &mut Client,
        link: &mut dyn NrfLink,
    ) -> Result<(), String> {
        if subtype != S_DEBUG_RESET_INFO {
            return Ok(());
        }
        let Value::Array(items) = value else {
            return Ok(());
        };
        if items.len() != 2 {
            return Ok(());
        }
        let (Some(reason), Some(count)) = (items[0].as_i64(), items[1].as_i64()) else {
            return Ok(());
        };
        bus.state_push(
            StateKey::PowerManager,
            &[
                ("nrf-reset-count".to_string(), Val::Text(count.to_string())),
                (
                    "nrf-reset-reason".to_string(),
                    Val::Text(reason.to_string()),
                ),
            ],
        )?;
        // ACK first: the nRF re-sends RESET_INFO until it sees this.
        self.w_u16(link, T_BLE_DEBUG, S_DEBUG_RESET_ACK, 0)?;
        // Several RESET_INFOs can arrive before the ACK lands; re-initialise
        // and re-push at most once per debounce window.
        if let Some(last) = self.nrf.last_resync_ms {
            if self.lifecycle.now_ms.saturating_sub(last) < RESET_RESYNC_DEBOUNCE_MS {
                return Ok(());
            }
        }
        self.nrf.last_resync_ms = Some(self.lifecycle.now_ms);
        // The firmware rebooted and lost its cache: run the init sequence again
        // (which re-sends the check-in, re-enables the data stream and restarts
        // advertising), then push every mirrored field.
        self.init_sequence(bus, link);
        // The rebooted firmware is back at the boot baud: negotiate again.
        self.nrf.link.start_negotiation(self.lifecycle.now_ms, link);
        self.bridge.seen.clear();
        self.forward_watched(bus, link)
    }

    /// The nRF's firmware version identifies it and drives the auto-update check.
    fn h_version(&mut self, subtype: u16, value: &Value, bus: &mut Client) -> Result<(), String> {
        if subtype == T_BLE_VERSION + S_BLE_VERSION_HOST_SESSION {
            self.accept_host_session(value);
            return Ok(());
        }
        let is_string_key = subtype == T_BLE_VERSION + S_BLE_VERSION_STRING;
        // v1.8.x and earlier emit the version string under absolute key 0x0000.
        let text_key = subtype == 0x0000 && value.as_text().is_some();
        if !is_string_key && !text_key {
            return Ok(());
        }
        let Some(version) = value.as_text() else {
            return Ok(());
        };
        bus.state_push(
            StateKey::System,
            &[("nrf-fw-version".to_string(), Val::Text(version.clone()))],
        )?;
        // The minimum-version gate runs before any update attempt.
        let Ok(reported) = FirmwareVersion::parse(&version) else {
            // An unparseable version cannot be checked, so no update is
            // attempted: this is fatal with a fixed error message.
            log::error!("Failed to parse firmware version: {version}");
            return self.set_error_and_park(bus, "Invalid firmware version format");
        };
        if !reported.is_compatible() {
            log::error!(
                "Firmware version {version} incompatible (minimum: v{}.{}.{})",
                dfu::MIN_MAJOR,
                dfu::MIN_MINOR,
                dfu::MIN_PATCH
            );
            // An incompatible application cannot run the normal protocol,
            // but the bootloader still accepts DFU: try a staged upgrade
            // before the version is declared fatal.
            if self.lifecycle.cfg.auto_update {
                log::info!("Attempting upgrade of incompatible firmware {version}");
                self.check_and_update(&version, bus)?;
                if self.update.pending_flash.is_some() {
                    log::info!("Incompatible firmware {version} was scheduled for upgrade");
                    return Ok(());
                }
                log::warn!("No newer firmware available to upgrade incompatible version {version}");
            }
            let message = format!(
                "Firmware version {version} not supported. Minimum required: v{}.{}.{}. Please upgrade firmware.",
                dfu::MIN_MAJOR,
                dfu::MIN_MINOR,
                dfu::MIN_PATCH
            );
            return self.set_error_and_park(bus, message);
        }
        log::info!("Firmware version {version} is compatible");
        if self.lifecycle.cfg.auto_update {
            self.check_and_update(&version, bus)?;
        }
        Ok(())
    }

    /// `[version, capabilities, nonce]`: grant the capabilities only for the
    /// pending nonce, the expected protocol version and a subset of what was
    /// requested. Anything else is ignored, and so is an ACK past the window.
    fn accept_host_session(&mut self, value: &Value) {
        let Value::Array(items) = value else {
            return;
        };
        if items.len() != 3 {
            return;
        }
        let [Some(version), Some(capabilities), Some(nonce)] =
            [items.first(), items.get(1), items.get(2)].map(|v| v.and_then(Value::as_i64))
        else {
            return;
        };
        let Some(pending) = self.nrf.pending_host_nonce else {
            return;
        };
        if self.lifecycle.now_ms > self.nrf.host_session_deadline_ms {
            self.nrf.pending_host_nonce = None;
            return;
        }
        if version != HOST_SESSION_PROTOCOL_VERSION as i64 || nonce != pending as i64 {
            return;
        }
        if capabilities < 0 || capabilities & !(HOST_CAP_EXTERNAL_TEMPERATURE as i64) != 0 {
            return;
        }
        self.nrf.host_capabilities = capabilities as i32;
        self.nrf.pending_host_nonce = None;
        log::info!("nRF host capabilities negotiated: 0x{capabilities:x}");
    }

    /// Vehicle-state subtypes; only the external temperature is streamed.
    fn h_vehicle(&mut self, relative: u16, value: &Value, bus: &mut Client) -> Result<(), String> {
        if relative != S_VEHICLE_TEMPERATURE {
            return Ok(());
        }
        let Some(tenths) = value.as_i64() else {
            return Ok(());
        };
        let celsius = tenths as f64 / 10.0;
        bus.state_push(
            StateKey::Scooter,
            &[(
                "temperature".to_string(),
                Val::Text(format!("{celsius:.1}")),
            )],
        )?;
        Ok(())
    }

    /// Auxiliary battery telemetry: voltage, charge and charger status.
    fn h_aux_battery(
        &mut self,
        relative: u16,
        value: &Value,
        bus: &mut Client,
    ) -> Result<(), String> {
        let (field, text) = match relative {
            S_AUX_VOLTAGE => ("voltage", value.as_i64().map(|v| v.to_string())),
            S_AUX_CHARGE => ("charge", value.as_i64().map(|v| v.to_string())),
            S_AUX_CHARGER_STATUS => ("charge-status", value.as_text()),
            _ => return Ok(()),
        };
        if let Some(text) = text {
            bus.state_push(
                StateKey::AuxBattery,
                &[(field.to_string(), Val::Text(text))],
            )?;
        }
        Ok(())
    }

    /// Map the power-mux selector (`0` -> `aux`, any other integer -> `cb`);
    /// drop non-integer values.
    fn h_power_mux(&mut self, value: &Value, bus: &mut Client) -> Result<(), String> {
        let Some(raw) = value.as_i64() else {
            log::info!("power-mux: non-integer value ignored");
            return Ok(());
        };
        let selected = if raw == 0 { "aux" } else { "cb" };
        bus.state_push(
            StateKey::PowerMux,
            &[(
                "selected-input".to_string(),
                Val::Text(selected.to_string()),
            )],
        )?;
        Ok(())
    }

    /// Control-board fuel-gauge telemetry and its alert/protection faults.
    fn h_battery_info(
        &mut self,
        relative: u16,
        value: &Value,
        bus: &mut Client,
    ) -> Result<(), String> {
        // Sub-types that drive the fault surface instead of a plain field.
        match relative {
            S_CBB_STATUS => {
                if let Some(bits) = value.as_i64() {
                    self.cb_alert(bits, bus);
                }
                return Ok(());
            }
            S_CBB_PROTECTION_STATUS => {
                if let Some(bits) = value.as_i64() {
                    self.cb_protection(bits, bus);
                }
                return Ok(());
            }
            S_CBB_BATT_STATUS => {
                if let Some(bits) = value.as_i64() {
                    self.cb_batt_status(bits, bus);
                }
                return Ok(());
            }
            _ => {}
        }

        let Some((field, text)) = cbb_field(relative, value) else {
            return Ok(());
        };
        bus.state_push(StateKey::CbBattery, &[(field.to_string(), Val::Text(text))])?;
        Ok(())
    }

    /// Sub-type 8: the first set alert bit wins; a clear mask deletes the alert.
    fn cb_alert(&mut self, bits: i64, bus: &mut Client) {
        const ALERTS: &[(u64, &str, &str)] = &[
            (
                CBB_STATUS_CURR_MIN,
                "alert:0",
                "Minimum Current Alert Threshold Exceeded",
            ),
            (
                CBB_STATUS_CURR_MAX,
                "alert:1",
                "Maximum Current Alert Threshold Exceeded",
            ),
            (
                CBB_STATUS_VOLT_MIN,
                "alert:2",
                "Minimum Voltage Alert Threshold Exceeded",
            ),
            (
                CBB_STATUS_VOLT_MAX,
                "alert:3",
                "Maximum Voltage Alert Threshold Exceeded",
            ),
            (
                CBB_STATUS_TEMP_MIN,
                "alert:4",
                "Minimum Temperature Alert Threshold Exceeded",
            ),
            (
                CBB_STATUS_TEMP_MAX,
                "alert:5",
                "Maximum Temperature Alert Threshold Exceeded",
            ),
            (
                CBB_STATUS_SOC_MIN,
                "alert:6",
                "Minimum SOC Alert Threshold Exceeded",
            ),
            (
                CBB_STATUS_SOC_MAX,
                "alert:7",
                "Maximum SOC Alert Threshold Exceeded",
            ),
        ];
        let bits = bits as u64;
        let mask = ALERTS.iter().fold(0, |m, (bit, _, _)| m | bit);
        match ALERTS.iter().find(|(bit, _, _)| bits & bit != 0) {
            Some((_, code, _message)) => {
                if self.bridge.cb_alert != Some(*code) {
                    if let Some(old) = self.bridge.cb_alert.take() {
                        let _ = bus.fault_clear(CB_BATTERY_FAULT_GROUP, old);
                    }
                }
                match bus.fault_raise(CB_BATTERY_FAULT_GROUP, code) {
                    Ok(_) => self.bridge.cb_alert = Some(*code),
                    Err(e) => log::warn!("cb-battery alert {code} not raised: {e}"),
                }
            }
            // Only a status word with none of the known bits clears the alert.
            None if bits & mask == 0 => self.clear_cb_fault(false, bus),
            None => {}
        }
    }

    /// Sub-type 11: discharging faults outrank charging faults.
    fn cb_protection(&mut self, bits: i64, bus: &mut Client) {
        let bits = bits as u64;
        let discharge = CBB_PROT_ODCP | CBB_PROT_UVP | CBB_PROT_TOOHOTD | CBB_PROT_DIEHOT;
        let charge = CBB_PROT_TOOCOLDC
            | CBB_PROT_OVP
            | CBB_PROT_OCCP
            | CBB_PROT_QOVFLW
            | CBB_PROT_TOOHOTC
            | CBB_PROT_FULL
            | CBB_PROT_DIEHOT;
        let mask = discharge | charge;
        if bits & discharge != 0 {
            self.raise_cb_fault("fault:0", "Discharging fault", bus);
        } else if bits & charge != 0 {
            self.raise_cb_fault("fault:1", "Charging fault", bus);
        } else if bits & mask == 0 {
            self.clear_cb_fault(true, bus);
        }
    }

    /// Sub-type 15: charge/discharge FET failures.
    fn cb_batt_status(&mut self, bits: i64, bus: &mut Client) {
        let bits = bits as u64;
        let mask = CBB_BATT_CHG_FET_FAIL | CBB_BATT_DISCHG_FET_FAIL | CBB_BATT_FET_FAIL_OPEN;
        if bits & CBB_BATT_CHG_FET_FAIL != 0 {
            self.raise_cb_fault("fault:2", "ChargeFET Failure-Short Detected", bus);
        } else if bits & CBB_BATT_DISCHG_FET_FAIL != 0 {
            self.raise_cb_fault("fault:3", "DischargeFET Failure-Short Detected", bus);
        } else if bits & CBB_BATT_FET_FAIL_OPEN != 0 {
            self.raise_cb_fault("fault:4", "FET Failure open", bus);
        } else if bits & mask == 0 {
            self.clear_cb_fault(true, bus);
        }
    }

    fn raise_cb_fault(&mut self, code: &'static str, _message: &str, bus: &mut Client) {
        if self.bridge.cb_fault != Some(code) {
            if let Some(old) = self.bridge.cb_fault.take() {
                let _ = bus.fault_clear(CB_BATTERY_FAULT_GROUP, old);
            }
        }
        match bus.fault_raise(CB_BATTERY_FAULT_GROUP, code) {
            Ok(_) => self.bridge.cb_fault = Some(code),
            Err(e) => log::warn!("cb-battery fault {code} not raised: {e}"),
        }
    }

    /// `protection` selects the protection/battery slot; otherwise the alert.
    fn clear_cb_fault(&mut self, protection: bool, bus: &mut Client) {
        let slot = if protection {
            &mut self.bridge.cb_fault
        } else {
            &mut self.bridge.cb_alert
        };
        if let Some(code) = slot.take() {
            let _ = bus.fault_clear(CB_BATTERY_FAULT_GROUP, code);
        }
    }

    /// Pairing PIN, plus MAC/bond-status mirrors.
    fn h_param(&mut self, subtype: u16, value: &Value, bus: &mut Client) -> Result<(), String> {
        match subtype {
            k if k == T_BLE_PARAM + S_BLE_PARAM_MAC => {
                if let Some(mac) = value.as_text() {
                    bus.state_push(
                        StateKey::Ble,
                        &[("mac-address".to_string(), Val::Text(mac))],
                    )?;
                }
            }
            k if k == T_BLE_PARAM + S_BLE_PIN_DISPLAY => {
                if let Some(pin) = value.as_text() {
                    bus.state_push(StateKey::Ble, &[("pin-code".to_string(), Val::Text(pin))])?;
                }
            }
            k if k == T_BLE_PARAM + S_BLE_PIN_REMOVE => {
                // Removed on both sides: the field is cleared, not left stale.
                bus.state_push(
                    StateKey::Ble,
                    &[("pin-code".to_string(), Val::Text(String::new()))],
                )?;
            }
            k if k == T_BLE_PARAM + S_BLE_STATUS => {
                if let Some(status) = value.as_text() {
                    // The phone dropped: no file-transfer session can continue
                    // over the next association, so drop it and its inhibitor.
                    if status == "disconnected" {
                        self.phone.bulk.disconnect();
                        let _ = bus.set_remove("power:inhibits", "ble-files");
                        self.phone.bulk_inhibited = false;
                    }
                    bus.state_push(StateKey::Ble, &[("status".to_string(), Val::Text(status))])?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Hibernation and reboot requests from the nRF.
    fn h_pm(
        &mut self,
        relative: u16,
        value: &Value,
        bus: &mut Client,
        link: &mut dyn NrfLink,
    ) -> Result<(), String> {
        match relative {
            S_PM_STATE => {
                if value.as_i64() == Some(0) {
                    // The nRF acked the suspending state and has retuned itself.
                    // Drop the port to the boot baud first: the reopen is
                    // wire-silent, so nothing can wake the iMX before
                    // pm-service commits the suspend.
                    self.nrf.link.downshift_for_suspend(link);
                    self.wake.needs_wake_recovery = true;
                    self.wake.wake_recovered_seq = None;
                    bus.state_push(
                        StateKey::PowerManager,
                        &[(
                            "power-state-sent".to_string(),
                            Val::Text("suspending".to_string()),
                        )],
                    )?;
                }
            }
            S_PM_HIBERNATION_REQUEST => {
                // A non-integer request is not a hibernation command: drop it.
                if let Some(kind) = value.as_u64() {
                    let cmd = if kind == HIBERNATION_MANUAL as u64 {
                        "hibernate-manual"
                    } else {
                        "hibernate-auto"
                    };
                    bus.queue_send(Q_POWER, cmd.as_bytes())?;
                    log::info!("nRF power request queued: {cmd}");
                }
            }
            S_PM_REBOOT_REQUEST => {
                // Soft reboot: Linux reboots; pm-service owns the path.
                bus.queue_send(Q_POWER, b"reboot")?;
                log::info!("nRF reboot request queued");
            }
            S_PM_WAKE_TIMER_SET => {
                let ack = value.as_u64().unwrap_or(0);
                let armed = if ack > 0 { "true" } else { "false" };
                log::info!("nRF wake timer acknowledgement seconds={ack} armed={armed}");
                bus.state_push(
                    StateKey::PowerManager,
                    &[
                        ("wake-timer-armed".to_string(), Val::Text(armed.to_string())),
                        (
                            "wake-timer-ack-seconds".to_string(),
                            Val::Text(ack.to_string()),
                        ),
                    ],
                )?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Accelerometer wake events reach the alarm path, including the
    /// `subtype == 0` firmware quirk.
    fn h_accelerometer(
        &mut self,
        relative: u16,
        value: &Value,
        bus: &mut Client,
    ) -> Result<(), String> {
        let kind = match relative {
            S_ACCEL_WAKE_SUSPEND => Some("edge"),
            S_ACCEL_WAKE_HIBERNATION => Some("wake-hibernation"),
            // Quirk: outer id and inner key both collapse to 0x0200, and the
            // intended sub-type arrives in the value.
            0 => match value.as_u64() {
                Some(0x0201) => Some("edge"),
                Some(0x0202) => Some("wake-hibernation"),
                _ => None,
            },
            _ => None,
        };
        let Some(kind) = kind else {
            return Ok(());
        };
        log::info!("nRF motion wake event kind={kind}");
        let payload = format!(
            "{{\"timestamp\":{},\"type\":\"{kind}\"}}",
            self.lifecycle.now_ms
        );
        bus.topic_publish(T_MOTION_INTERRUPT, payload.as_bytes(), 0)?;
        if kind == "wake-hibernation" {
            if let Some(boot_ms) = scootie_bus::sys::try_boottime_ms() {
                let _ = bus.state_push(
                    StateKey::Motion,
                    &[(
                        "wake-cause-boottime-ms".to_string(),
                        Val::Text(boot_ms.to_string()),
                    )],
                );
            }
        }
        Ok(())
    }

    /// LTC4020 control/status replies from the nRF.
    fn h_ltc(&mut self, relative: u16, value: &Value) -> Result<(), String> {
        let Some(result) = value.as_i64() else {
            log::warn!("could not decode the LTC control response: {value:?}");
            return Ok(());
        };
        match relative {
            k if k == S_LTC_SET || k == S_LTC_FORCE_SET => {
                if !self.bridge.ltc_pending {
                    return Ok(());
                }
                self.bridge.ltc_pending = false;
                self.bridge.ltc_status = match result {
                    0 => "ok".to_string(),
                    -1 => "error:unsafe".to_string(),
                    -2 => "error:invalid".to_string(),
                    other => format!("error:{other}"),
                };
                Ok(())
            }
            k if k == S_LTC_STATUS => {
                if !self.bridge.ltc_pending {
                    return Ok(());
                }
                self.bridge.ltc_pending = false;
                self.bridge.ltc_status = if result != 0 { "on" } else { "off" }.to_string();
                Ok(())
            }
            _ => {
                log::warn!("unknown LTC control relative subtype: {relative}");
                Ok(())
            }
        }
    }

    /// Scooter info updates from the nRF (system time, mileage, software version).
    fn h_info(
        &mut self,
        subtype: u16,
        value: &Value,
        bus: &mut Client,
        link: &mut dyn NrfLink,
    ) -> Result<(), String> {
        match subtype {
            k if k == T_SCOOTER_INFO + S_INFO_SYSTEM_TIME => match value.as_text() {
                Some(timestamp) => match self.set_system_time_epoch(&timestamp, link) {
                    Ok((epoch, seeded)) => {
                        if seeded {
                            Self::publish_clock_sync(bus, "ble", epoch);
                        }
                    }
                    Err(e) => log::error!("failed to set system time: {e}"),
                },
                None => log::warn!("could not decode system time value"),
            },
            k if k == T_SCOOTER_INFO + S_INFO_MILEAGE => {
                let text = value
                    .as_text()
                    .unwrap_or_else(|| value.as_i64().map(|v| v.to_string()).unwrap_or_default());
                if let Ok(n) = text.parse::<i64>() {
                    bus.state_push(
                        StateKey::EngineEcu,
                        &[("odometer".to_string(), Val::Int(n))],
                    )?;
                }
            }
            k if k == T_SCOOTER_INFO + S_INFO_SOFTWARE_VERSION => {
                if let Some(v) = value.as_text() {
                    bus.state_push(
                        StateKey::System,
                        &[("mdb-version".to_string(), Val::Text(v))],
                    )?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn h_stream(&mut self, relative: u16, value: &Value, bus: &mut Client) -> Result<(), String> {
        if relative == S_DATA_STREAM_ENABLE {
            if let Some(v) = value.as_u64() {
                bus.state_push(
                    StateKey::AuxBattery,
                    &[("data-stream-enable".to_string(), Val::Text(v.to_string()))],
                )?;
            }
        }
        Ok(())
    }
}

/// Field name and wire text for one control-board battery sub-type. `None`
/// means the value has the wrong type or the sub-type carries no field.
fn cbb_field(relative: u16, value: &Value) -> Option<(&'static str, String)> {
    let int = |v: i64| Some(v.to_string());
    match relative {
        S_CBB_CHARGE => value
            .as_i64()
            .map(|v| v.min(100))
            .and_then(int)
            .map(|t| ("charge", t)),
        S_CBB_CURRENT => value.as_i64().and_then(int).map(|t| ("current", t)),
        S_CBB_REMAINING_CAPACITY => value
            .as_i64()
            .and_then(int)
            .map(|t| ("remaining-capacity", t)),
        S_CBB_FULL_CAPACITY => value.as_i64().and_then(int).map(|t| ("full-capacity", t)),
        S_CBB_CELL_VOLTAGE => value.as_i64().and_then(int).map(|t| ("cell-voltage", t)),
        S_CBB_TEMPERATURE => value.as_i64().and_then(int).map(|t| ("temperature", t)),
        S_CBB_CYCLE_COUNT => value.as_i64().and_then(int).map(|t| ("cycle-count", t)),
        S_CBB_TIME_TO_EMPTY => value.as_i64().and_then(int).map(|t| ("time-to-empty", t)),
        S_CBB_TIME_TO_FULL => value.as_i64().and_then(int).map(|t| ("time-to-full", t)),
        S_CBB_STATE_OF_HEALTH => value.as_i64().and_then(int).map(|t| ("state-of-health", t)),
        S_CBB_UNIQUE_ID => value.as_text().map(|t| ("unique-id", t)),
        S_CBB_SERIAL_NUMBER => value.as_text().map(|t| ("serial-number", t)),
        S_CBB_PART_NUMBER => match value.as_i64() {
            Some(5) => Some(("part-number", "MAX17301".to_string())),
            Some(6) => Some(("part-number", "MAX17302".to_string())),
            Some(7) => Some(("part-number", "MAX17303".to_string())),
            Some(v) => Some(("part-number", format!("MAX1730X ({v})"))),
            None => value.as_text().map(|t| ("part-number", t)),
        },
        S_CBB_PRESENT => value.as_i64().map(|v| ("present", (v != 0).to_string())),
        S_CBB_CHARGE_STATUS => value.as_i64().map(|v| {
            let status = match v {
                0 => "not-charging",
                1 => "charging",
                _ => "unknown",
            };
            ("charge-status", status.to_string())
        }),
        _ => None,
    }
}
