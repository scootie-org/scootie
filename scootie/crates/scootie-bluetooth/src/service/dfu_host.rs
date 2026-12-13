//! Serial DFU flash orchestration and host adapters (`ServiceDfuBus`,
//! `ServiceLinkControl`, `ServiceClock`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use scootie_bus::broker::Val;
use scootie_bus::client::Client;
use scootie_bus::mirror::StateMirror;
use scootie_bus::state_keys_capnp::StateKey;

use crate::cbor::{self, Value};
use crate::consts::*;
use crate::dfu::{self, FirmwareVersion};
use crate::firmware_update::{
    Clock as FwClock, DfuBus, FirmwareUpdateError, InhibitRecord, LinkControl,
};
use crate::link::{LinkManager, NrfLink};
use crate::usock::{self, Decoder};

use super::mirror::{mirror_state_get, MirrorCache};
use super::Service;

/// Which updater entry point the next tick runs.
pub(super) enum PendingFlash {
    /// The version-triggered check compares the nRF's version against the zip.
    Version(String),
    /// The `firmware-update` command flashes the newest zip unconditionally.
    Force,
    /// A zip streamed over the BLE OTA channel (`ota.start{component:"nrf"}`).
    File(PathBuf),
}

impl Service {
    /// Compare the nRF's firmware against the shipped bundle, publish
    /// the resulting DFU plan and queue the flash for the next tick.
    ///
    /// `ble.firmware-update-status` follows the updater: `checking`, `idle`,
    /// then `updating` before the manifest is read and `failed:manifest` if it
    /// cannot be. The terminal statuses (`success`, `failed:nrfupdate`,
    /// `failed:dfu`, `failed:reconnect`) are published by
    /// [`Service::run_pending_flash`] once the tool runs. A
    /// `firmware-update-file:` path that fails the local file check there is
    /// `failed:file`; the tool never runs.
    pub(super) fn check_and_update(
        &mut self,
        current: &str,
        bus: &mut Client,
    ) -> Result<(), String> {
        self.set_fw_status(bus, "checking")?;
        let Ok(installed) = FirmwareVersion::parse(current) else {
            return self.set_fw_status(bus, "idle");
        };
        let Some(pair) = dfu::find_latest_zip_pair(&self.lifecycle.cfg.firmware_dir) else {
            // No zip pair: "No firmware zip pair found", status idle.
            return self.set_fw_status(bus, "idle");
        };
        let Ok(target) = FirmwareVersion::parse(&pair.version) else {
            return self.set_fw_status(bus, "idle");
        };
        if !target.is_newer_than(&installed) {
            return self.set_fw_status(bus, "idle");
        }

        // Publish the visible updating status before reading the zip archives.
        self.set_fw_status(bus, "updating")?;
        let Ok(bl_info) = dfu::parse_zip_dfu_info(&pair.bl_path) else {
            return self.set_fw_status(bus, "failed:manifest");
        };
        let Some(bl_target) = bl_info.bootloader() else {
            return self.set_fw_status(bus, "failed:manifest");
        };
        let Ok(app_info) = dfu::parse_zip_dfu_info(&pair.app_path) else {
            return self.set_fw_status(bus, "failed:manifest");
        };
        let Some(app_target) = app_info.application() else {
            return self.set_fw_status(bus, "failed:manifest");
        };

        let plan = dfu::build_dfu_plan(&pair, 0, bl_target.fw_version, app_target.fw_version);
        self.update.plan = Some(plan);
        // The handler never blocks on the tool; the tick runs the update.
        self.update.pending_flash = Some(PendingFlash::Version(current.to_string()));
        Ok(())
    }

    /// Run a queued flash with the real tool. Every outcome is a status and
    /// (on failure) a `ble`/3 fault; none is fatal to the loop.
    pub(super) fn run_pending_flash(&mut self, bus: &mut Client, link: &mut dyn NrfLink) {
        let Some(pending) = self.update.pending_flash.take() else {
            return;
        };
        let reconnected = {
            let mut clock = ServiceClock {
                now_ms: &mut self.lifecycle.now_ms,
                real: self.update.fw_real_sleeps,
            };
            let mut control = ServiceLinkControl {
                manager: &mut self.nrf.link,
                wire: link,
                reconnected: false,
            };
            let mut dfu_bus = ServiceDfuBus {
                bus,
                mirror: self.bridge.mirror.as_ref().map(MirrorCache::mirror),
            };
            match pending {
                PendingFlash::Version(current) => {
                    let result = self.update.firmware.check_and_update(
                        &current,
                        &mut *self.update.fw_runner,
                        &mut clock,
                        &mut control,
                        &mut dfu_bus,
                    );
                    match &result {
                        Ok(outcome) => log::info!("firmware update check: {outcome:?}"),
                        Err(e) => log::warn!("firmware update failed: {e}"),
                    }
                }
                PendingFlash::Force => {
                    let result = self.update.firmware.force_update(
                        &mut *self.update.fw_runner,
                        &mut clock,
                        &mut control,
                        &mut dfu_bus,
                    );
                    match &result {
                        Ok(()) => log::info!("forced firmware update finished"),
                        Err(e) => log::warn!("forced firmware update failed: {e}"),
                    }
                }
                PendingFlash::File(path) => {
                    if let Some(problem) = firmware_file_problem(&path) {
                        log::warn!("refusing nRF DFU from {}: {problem}", path.display());
                        if let Err(e) =
                            self.set_fw_status(bus, crate::firmware_update::STATUS_FAILED_FILE)
                        {
                            log::warn!("publishing firmware-update-status failed: {e}");
                        }
                        return;
                    }
                    let result = self.update.firmware.perform_update(
                        &path,
                        &mut *self.update.fw_runner,
                        &mut clock,
                        &mut control,
                        &mut dfu_bus,
                    );
                    match &result {
                        Ok(()) => log::info!("streamed nRF DFU finished"),
                        Err(e) => log::warn!("streamed nRF DFU failed: {e}"),
                    }
                }
            }
            control.reconnected
        };
        if reconnected {
            self.after_flash_reconnect(bus, link);
        }
    }

    /// Bootstrap recovery for a device stuck in its bootloader: flash the
    /// newest pair and return the link to the service's control. A failure is
    /// logged and the normal init sequence still runs (degraded mode).
    pub(super) fn recover_from_dfu(&mut self, bus: &mut Client, link: &mut dyn NrfLink) {
        let reconnected = {
            let mut clock = ServiceClock {
                now_ms: &mut self.lifecycle.now_ms,
                real: self.update.fw_real_sleeps,
            };
            let mut control = ServiceLinkControl {
                manager: &mut self.nrf.link,
                wire: link,
                reconnected: false,
            };
            let mut dfu_bus = ServiceDfuBus {
                bus,
                mirror: self.bridge.mirror.as_ref().map(MirrorCache::mirror),
            };
            let result = self.update.firmware.recover_from_dfu(
                &mut *self.update.fw_runner,
                &mut clock,
                &mut control,
                &mut dfu_bus,
            );
            match &result {
                Ok(()) => log::info!("DFU recovery completed"),
                Err(e) => log::warn!("DFU recovery failed: {e}; continuing startup"),
            }
            control.reconnected
        };
        if reconnected {
            // The port was closed and reopened: no stale partial frame.
            self.nrf.decoder = Decoder::new();
        }
    }

    /// Re-initialise and renegotiate after a flash returned the port.
    fn after_flash_reconnect(&mut self, bus: &mut Client, link: &mut dyn NrfLink) {
        self.nrf.decoder = Decoder::new();
        self.init_sequence(bus, link);
        // Negotiate before pushing state: the nRF switches baud only once its TX
        // ring drains, and the state burst's replies queue in that same ring. A
        // push here made the upshift miss its window and both sides fell back to
        // 115200. The push happens when the negotiation completes instead.
        self.nrf.link.start_negotiation(self.lifecycle.now_ms, link);
    }

    fn set_fw_status(&mut self, bus: &mut Client, status: &str) -> Result<(), String> {
        bus.state_push(
            StateKey::Ble,
            &[(
                "firmware-update-status".to_string(),
                Val::Text(status.to_string()),
            )],
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    }
}

struct ServiceDfuBus<'a> {
    bus: &'a mut Client,
    mirror: Option<&'a StateMirror>,
}

impl DfuBus for ServiceDfuBus<'_> {
    fn set_status(&mut self, status: &str) {
        if let Err(e) = self.bus.state_push(
            StateKey::Ble,
            &[(
                "firmware-update-status".to_string(),
                Val::Text(status.to_string()),
            )],
        ) {
            log::warn!("publishing firmware-update-status failed: {e}");
        }
    }

    fn set_inhibitor(&mut self, record: &InhibitRecord) {
        log::info!("setting power inhibitor {}: {}", record.id, record.why);
        if let Err(e) = self.bus.set_add("power:inhibits", &record.id) {
            log::warn!("setting the DFU power inhibitor failed: {e}");
        }
    }

    fn clear_inhibitor(&mut self) {
        if let Err(e) = self
            .bus
            .set_remove("power:inhibits", crate::firmware_update::INHIBIT_ID)
        {
            log::warn!("removing the DFU power inhibitor failed: {e}");
        }
    }

    fn power_state(&mut self) -> Result<String, FirmwareUpdateError> {
        let hash = mirror_state_get(self.mirror, self.bus, StateKey::PowerManager)
            .map_err(|e| FirmwareUpdateError::Bus(e.to_string()))?;
        Ok(hash.get("state").map(|v| v.to_string()).unwrap_or_default())
    }

    fn raise_fault(&mut self, _message: &str) {
        let code = crate::firmware_update::FAULT_FIRMWARE_UPDATE.to_string();
        if let Err(e) = self
            .bus
            .fault_raise(crate::firmware_update::FAULT_GROUP, &code)
        {
            log::warn!("raising the firmware-update fault failed: {e}");
        }
    }

    fn clear_fault(&mut self) {
        let code = crate::firmware_update::FAULT_FIRMWARE_UPDATE.to_string();
        if let Err(e) = self
            .bus
            .fault_clear(crate::firmware_update::FAULT_GROUP, &code)
        {
            log::warn!("clearing the firmware-update fault failed: {e}");
        }
    }
}

/// The DFU updater's exclusive UART ownership over the service link.
struct ServiceLinkControl<'a> {
    manager: &'a mut LinkManager,
    wire: &'a mut dyn NrfLink,
    reconnected: bool,
}

impl LinkControl for ServiceLinkControl<'_> {
    fn suspend(&mut self) {
        self.manager.suspend();
    }

    fn ensure_baud(&mut self, baud: u32) -> Result<(), FirmwareUpdateError> {
        // The bootloader only speaks 115200; retune the wire directly while
        // the manager is suspended. A later reconnect resets manager state.
        self.wire
            .reopen_at_baud(baud)
            .map_err(|e| FirmwareUpdateError::Link(format!("retuning the port to {baud}: {e}")))
    }

    fn stop_data_stream(&mut self) -> Result<(), FirmwareUpdateError> {
        let payload = cbor::encode(T_DATA_STREAM, S_DATA_STREAM_ENABLE, &Value::U64(0));
        let frame = usock::try_encode_frame(T_DATA_STREAM as u8, &payload)
            .map_err(|e| FirmwareUpdateError::Link(e.to_string()))?;
        self.wire
            .write(&frame)
            .map_err(|e| FirmwareUpdateError::Link(e.to_string()))
    }

    fn stop_subscriptions(&mut self) {
        // The bus client is owned by the run loop; a synchronous flash simply
        // stops consuming it, so there is nothing to unsubscribe here.
    }

    fn close(&mut self) -> Result<(), FirmwareUpdateError> {
        self.wire.close();
        Ok(())
    }

    fn reconnect(&mut self) -> Result<(), FirmwareUpdateError> {
        self.manager.resume();
        // Clear the suspended negotiation and return the manager's bookkeeping
        // to the boot rate; the caller re-initialises and renegotiates.
        self.manager.downshift_for_suspend(self.wire);
        self.wire
            .reopen_at_baud(LINK_BAUD_DEFAULT)
            .map_err(|e| FirmwareUpdateError::Link(format!("reopening the port: {e}")))?;
        self.reconnected = true;
        Ok(())
    }

    fn subscribe(&mut self) {
        // The run loop resumes pumping; no subscription list to restore.
    }

    fn probe_bootloader_version(&mut self, timeout_ms: u64) -> Result<u32, FirmwareUpdateError> {
        self.wire
            .probe_bootloader_version(timeout_ms)
            .map_err(FirmwareUpdateError::Link)
    }
}

/// The updater's waits: real sleeps on the board, virtual clock steps in tests.
struct ServiceClock<'a> {
    now_ms: &'a mut u64,
    real: bool,
}

impl FwClock for ServiceClock<'_> {
    fn sleep_ms(&mut self, ms: u64) {
        *self.now_ms = self.now_ms.saturating_add(ms);
        if self.real {
            std::thread::sleep(Duration::from_millis(ms));
        }
    }

    fn now_unix(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }
}

/// A user-named `firmware-update-file:` path must be a readable regular file
/// before the DFU tool touches the serial link. `None` means it is usable.
fn firmware_file_problem(path: &Path) -> Option<String> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) => return Some(format!("cannot stat: {e}")),
    };
    if !meta.is_file() {
        return Some("not a regular file".to_string());
    }
    match std::fs::File::open(path) {
        Ok(_) => None,
        Err(e) => Some(format!("cannot open: {e}")),
    }
}
