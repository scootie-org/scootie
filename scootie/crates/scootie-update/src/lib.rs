//! `scootie-update` — OTA update service.
//!
//! Manages OTA updates for one component (`mdb` or `dbc`): discovers releases
//! on a channel, stages and verifies `.swu` images, installs them with
//! `swupdate`, and coordinates reboot and power holds with the rest of the
//! vehicle. Runs as an explicit, virtual-clock-driven state machine backed by
//! bus state (`ota`), the error stream (`ota:errors`), command queues
//! (`scooter:update*`, `scooter:power`), and the `power:inhibits` set.
//!
//! Network, HTTP and block-device access live behind
//! [`crate::device::UpdateTransport`] (the same shape `scootie-battery` uses
//! for its NFC reader): the scenario drives a scripted transport, and the
//! on-target driver runs real HTTP, `/usr/share/boot-assets`, U-Boot
//! environment updates, and `swupdate` against the inactive A/B collection
//! ([`crate::swupdate`]).
//!
//! ```text
//! let mut svc = Service::new(cfg);
//! svc.start(&mut bus, &mut dev);
//! svc.advance_to(now_ms, &mut bus, &mut dev);
//! ```

mod atomic_file;
pub mod boot;
pub mod bus;
pub mod cache;
pub mod commitgate;
pub mod config;
pub mod dbcstate;
pub mod device;
pub mod gate;
pub mod http;
pub mod installstate;
pub mod range;
pub mod service;
pub mod sourceindex;
pub mod staged;
pub mod status;
pub mod swupdate;
pub mod version;
pub mod zckplan;

pub use service::Service;

// ---------------------------------------------------------------------------
// Applet entry point
//
// Connects to the scootie broker, runs the update core on a real monotonic
// clock, and drives the channel/check/download/install/reboot lifecycle.
//
// Everything physical goes behind [`UpdateTransport`]. The release index, the
// resumable checksum-verified download ([`http`]), the SWUpdate install
// ([`swupdate`]: one `swupdate -i` run into the inactive collection) and the
// U-Boot boot region ([`boot`]: asset verification, region comparison,
// guarded write) are real here. An image that carries no boot-asset bundle
// makes the boot update fail loudly (`boot-not-available`), never silently.
// Board-to-board DBC delta bytes are served by `dbc_peer_server` on
// `192.168.7.1:9180` (allowing only the DBC at `192.168.7.2`) while
// `vehicle.dbc-updating` is active.

use crate::config::{Channel, Component, ServiceConfig};
#[cfg(test)]
use crate::device::UpdatePhase;
use crate::device::{
    DeviceError, ProbeResult, ReleaseIndex, UpdateObservation, UpdateState, UpdateTransport,
};
use crate::gate::{
    PROBE_BUS, PROBE_OTA_STATUS, PROBE_POWER_MANAGER, PROBE_SERVICES, PROBE_SUPERVISOR,
    PROBE_UPTIME, PROBE_VEHICLE,
};
use crate::http::HttpTransport;
use crate::swupdate::SourceKind;
use crate::version::version_from_asset_name;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, FileTypeExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The boot slot's release identity.
const OS_RELEASE_PATH: &str = "/etc/os-release";
/// The boot identity, the trial-install window's clock.
const BOOT_ID_PATH: &str = "/proc/sys/kernel/random/boot_id";

/// The process-wide stop flag. `SIGTERM`/`SIGINT` only store it; the loop
/// notices at its next pass and `Service::stop` flushes in normal context.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// The on-target transport.
///
/// The index/download/digest methods delegate to the real HTTP transport, the
/// install to [`swupdate`], the durable install record to [`installstate`], and
/// the U-Boot region to [`boot`]: a missing asset bundle is published as
/// `boot-not-available`, never silently skipped.
struct TargetTransport {
    /// The board role, so the download dir and the install record are known.
    component: Component,
    /// The real index/download/digest half.
    http: HttpTransport,
    /// The durable install record under `/data/ota/`.
    install: installstate::Store,
    /// The broker socket the gate's `bus`/`services`/`vehicle`/`pm`/`ota-status`
    /// probes read. The service reads its own state through the client it was
    /// started with; the probes open their own short-lived read connection.
    socket: String,
    /// The packaged U-Boot bundle. A field, not a constant, so the binary's
    /// asset verification is testable against a scratch bundle.
    boot_assets: PathBuf,
}

/// Whether the kernel considers the clock synchronised (`STA_UNSYNC` clear).
///
/// The kernel sets `STA_UNSYNC` at boot and on every `settimeofday` (so the
/// `scootie-hwclock` floor does not count). chronyd clears it once it is
/// synchronised to a source, but on Linux only with `rtcsync` enabled, which
/// both board configurations carry (`chrony-mdb.conf`, `chrony-dbc.conf`).
#[cfg(target_os = "linux")]
fn kernel_clock_synced() -> bool {
    // SAFETY: `modes == 0` makes adjtimex a pure read of the kernel's NTP
    // state into the zeroed struct we own.
    let mut tx: libc::timex = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::adjtimex(&mut tx) };
    rc >= 0 && tx.status & libc::STA_UNSYNC == 0
}

#[cfg(not(target_os = "linux"))]
fn kernel_clock_synced() -> bool {
    true
}

impl UpdateTransport for TargetTransport {
    fn release_index(&mut self) -> Result<ReleaseIndex, DeviceError> {
        self.http.release_index()
    }
    fn set_releases_url(&mut self, url: &str) {
        self.http.set_base_url(url);
    }
    fn clock_synced(&mut self) -> bool {
        kernel_clock_synced()
    }
    /// A missing dir is empty (nothing staged yet), not a failure.
    fn list_staged(&mut self, dir: &str) -> Result<Vec<String>, DeviceError> {
        staged::list(dir)
            .map_err(|e| DeviceError::Missing(format!("cannot read staged updates in {dir}: {e}")))
    }
    fn local_file_size(&mut self, path: &str) -> Result<Option<u64>, DeviceError> {
        Ok(std::fs::metadata(path).ok().map(|m| m.len()))
    }
    fn download_open(
        &mut self,
        url: &str,
        dest: &str,
        resume_from: u64,
    ) -> Result<u64, DeviceError> {
        self.http.download_open(url, dest, resume_from)
    }
    fn download_step(&mut self, url: &str, max_bytes: u64) -> Result<(u64, bool), DeviceError> {
        self.http.download_step(url, max_bytes)
    }
    fn verify_sha256(&mut self, path: &str, expected: &str) -> Result<(), DeviceError> {
        self.http.verify_sha256(path, expected)
    }
    /// One install into the inactive collection: record the attempt
    /// **before** SWUpdate runs, then flip the boot environment only on exit 0.
    /// The SWU digest was verified against the index by the service before this
    /// method is called.
    fn install(&mut self, swu: &str, source: SourceKind) -> Result<(), DeviceError> {
        let running = self.running_version().unwrap_or_default();
        let mut env = boot::FwEnv;
        let mut exec = crate::swupdate::Process;
        install_with(
            &self.install,
            &mut exec,
            &mut env,
            self.component,
            swu,
            source,
            &running,
        )
    }
    fn update_state(&mut self) -> Result<UpdateState, DeviceError> {
        // The record plus the running rootfs; a corrupt record or a missing
        // os-release is an honest error, never a defaulted state.
        let observation = self.observe_install()?;
        Ok(UpdateState::from_observation(
            &observation,
            &self.running_version()?,
        ))
    }
    fn running_version(&mut self) -> Result<String, DeviceError> {
        let text = std::fs::read_to_string(OS_RELEASE_PATH).map_err(|e| {
            DeviceError::Missing(format!("os-release: read {OS_RELEASE_PATH}: {e}"))
        })?;
        version_id(&text).ok_or_else(|| {
            DeviceError::Missing(format!("os-release: {OS_RELEASE_PATH} has no VERSION_ID"))
        })
    }
    fn commit(&mut self, version: &str) -> Result<(), DeviceError> {
        let mut env = boot::FwEnv;
        let cmdline = std::fs::read_to_string("/proc/cmdline").ok();
        commit_with(&mut env, &self.install, version, cmdline.as_deref())
    }
    /// Initiate rollback before reboot: point U-Boot back to the committed slot
    /// (derived from the currently booted slot, never a blind toggle) and clear
    /// `upgrade_available=0`, while preserving `pending_artifact` so post-reboot
    /// reconciliation can run `finalize_reverted_gate` / `finalize_stuck_gate`.
    fn rollback(&mut self) -> Result<(), DeviceError> {
        let mut env = boot::FwEnv;
        let running = self.running_version().ok();
        let cmdline = std::fs::read_to_string("/proc/cmdline").ok();
        initiate_rollback(
            &mut env,
            &self.install,
            cmdline.as_deref(),
            running.as_deref(),
        )
    }
    /// Finalize rollback after reboot (or on hold without reboot): ensure U-Boot
    /// points to the good committed slot with `upgrade_available=0` (never
    /// permanently locking U-Boot onto a rejected trial slot) and clear the
    /// pending install record.
    fn finalize_rollback(&mut self) -> Result<(), DeviceError> {
        let mut env = boot::FwEnv;
        let running = self.running_version().ok();
        let cmdline = std::fs::read_to_string("/proc/cmdline").ok();
        finalize_rollback_with(
            &mut env,
            &self.install,
            cmdline.as_deref(),
            running.as_deref(),
        )
    }
    fn boot_upgrade_armed(&mut self) -> Option<bool> {
        let booted = boot::booted_collection_from_cmdline()?;
        let mut env = boot::FwEnv;
        boot::is_upgrade_armed(&mut env, booted).ok()
    }
    fn local_reboot(&mut self) -> Option<Result<(), DeviceError>> {
        if self.component != Component::Dbc {
            return None;
        }
        Some(local_reboot_cmd("/sbin/reboot"))
    }
    fn observe_install(&mut self) -> Result<UpdateObservation, DeviceError> {
        let record = self
            .install
            .load()
            .map_err(|e| DeviceError::InstallFailed(e.to_string()))?;
        Ok(installstate::observation(record.as_ref()))
    }
    fn read_boot_id(&mut self) -> Result<String, DeviceError> {
        std::fs::read_to_string(BOOT_ID_PATH)
            .map(|s| s.trim().to_string())
            .map_err(|e| DeviceError::Missing(format!("boot_id: {BOOT_ID_PATH}: {e}")))
    }
    /// The packaged asset's identity, computed by verifying the manifest and the
    /// i.MX IVT-v2 structure. A missing bundle means this image carries no boot
    /// assets; a present-but-corrupt bundle is an honest error.
    fn boot_asset_identity(&mut self) -> Result<Option<String>, DeviceError> {
        if !self.boot_assets.join(boot::UBOOT_ASSET).exists() {
            return Ok(None);
        }
        boot::load_asset(&self.boot_assets)
            .map(|asset| Some(asset.identity))
            .map_err(|e| DeviceError::Missing(format!("boot assets: {e}")))
    }

    fn boot_up_to_date(&mut self) -> Result<bool, DeviceError> {
        let asset = boot::load_asset(&self.boot_assets)
            .map_err(|e| DeviceError::Missing(format!("boot assets: {e}")))?;
        boot_up_to_date_for(&asset, boot_target())
    }

    fn boot_write(&mut self) -> Result<(), DeviceError> {
        let asset = boot::load_asset(&self.boot_assets)
            .map_err(|e| DeviceError::Missing(format!("boot assets: {e}")))?;
        boot_write_for(&asset, boot_target(), &mut set_force_ro)
    }

    /// The commit gate's probe set, in the gate's priority
    /// order. A probe that cannot be read is a **failure with a detail**, never
    /// a pass and never a seam error: the gate's decision needs the answer.
    fn probe_gate(&mut self, cfg: &ServiceConfig) -> Result<Vec<ProbeResult>, DeviceError> {
        let mut probes = Vec::with_capacity(7);
        let floor_ms = cfg.commit_gate_floor_ms;

        let (uptime_ok, uptime_detail) = match read_uptime_ms("/proc/uptime") {
            Ok(uptime) => (
                uptime >= floor_ms,
                format!("up to {}s, need {}s", uptime / 1000, floor_ms / 1000),
            ),
            Err(e) => (false, format!("cannot read uptime: {e}")),
        };
        probes.push(ProbeResult {
            name: PROBE_UPTIME.into(),
            ok: uptime_ok,
            detail: uptime_detail,
        });

        let socket = std::path::Path::new(&self.socket);
        let socket_present = socket.exists();
        probes.push(ProbeResult {
            name: PROBE_SUPERVISOR.into(),
            ok: socket_present,
            detail: format!("supervisor socket {}", socket.display()),
        });

        let mut client = match scootie_bus::client::Client::connect(socket) {
            Ok(client) => {
                probes.push(ProbeResult {
                    name: PROBE_BUS.into(),
                    ok: true,
                    detail: format!("bus reachable at {}", socket.display()),
                });
                Some(client)
            }
            Err(e) => {
                probes.push(ProbeResult {
                    name: PROBE_BUS.into(),
                    ok: false,
                    detail: format!("cannot reach bus at {}: {e}", socket.display()),
                });
                None
            }
        };

        let read = |client: &mut Option<scootie_bus::client::Client>,
                    key: scootie_bus::state_keys_capnp::StateKey| {
            client
                .as_mut()
                .and_then(|c| c.state_get(key).ok())
                .unwrap_or_default()
        };
        let text = |hash: &scootie_bus::broker::Hash, name: &str| -> Option<String> {
            match hash.get(name) {
                Some(scootie_bus::broker::Val::Text(t)) => Some(t.clone()),
                Some(scootie_bus::broker::Val::Bool(b)) => Some(b.to_string()),
                Some(scootie_bus::broker::Val::Int(i)) => Some(i.to_string()),
                _ => None,
            }
        };

        // Required services: the version publisher, the settings capability, and
        // — on the MDB — vehicle and pm, which live on the same bus there.
        let version_key = match cfg.component {
            Component::Mdb => scootie_bus::state_keys_capnp::StateKey::VersionMdb,
            Component::Dbc => scootie_bus::state_keys_capnp::StateKey::VersionDbc,
        };
        let version = read(&mut client, version_key);
        let settings = read(
            &mut client,
            scootie_bus::state_keys_capnp::StateKey::Settings,
        );
        let vehicle = read(
            &mut client,
            scootie_bus::state_keys_capnp::StateKey::Vehicle,
        );
        let power = read(
            &mut client,
            scootie_bus::state_keys_capnp::StateKey::PowerManager,
        );
        let ota = read(&mut client, scootie_bus::state_keys_capnp::StateKey::Ota);

        let mut missing = Vec::new();
        if text(&version, "version_id").unwrap_or_default().is_empty() {
            missing.push("version".to_string());
        }
        if settings.is_empty() {
            missing.push("settings".to_string());
        }
        if cfg.component == Component::Mdb {
            if text(&vehicle, "state").unwrap_or_default().is_empty() {
                missing.push("vehicle".to_string());
            }
            if power.is_empty() {
                missing.push("power-manager".to_string());
            }
        }
        probes.push(ProbeResult {
            name: PROBE_SERVICES.into(),
            ok: missing.is_empty(),
            detail: if missing.is_empty() {
                "all required services are present on the bus".to_string()
            } else {
                format!("missing on the bus: {}", missing.join(", "))
            },
        });

        if cfg.component == Component::Mdb {
            let state = text(&vehicle, "state").unwrap_or_default();
            probes.push(ProbeResult {
                name: PROBE_VEHICLE.into(),
                ok: !state.is_empty(),
                detail: format!("vehicle state {state:?}"),
            });
            let state = text(&power, "state").unwrap_or_default();
            probes.push(ProbeResult {
                name: PROBE_POWER_MANAGER.into(),
                ok: matches!(
                    state.as_str(),
                    "running" | "suspending-pending" | "suspending-imminent"
                ),
                detail: format!("power-manager state {state:?}"),
            });
        }

        let component = cfg.component.wire();
        let status = text(&ota, &format!("status:{component}")).unwrap_or_default();
        let error = text(&ota, &format!("error:{component}")).unwrap_or_default();
        let (ota_ok, ota_detail) = if !error.is_empty() {
            (false, format!("component error {error:?} is set"))
        } else if status != "pending-reboot" {
            (false, format!("status is {status:?}, not pending-reboot"))
        } else {
            (true, "status is pending-reboot with no error".to_string())
        };
        probes.push(ProbeResult {
            name: PROBE_OTA_STATUS.into(),
            ok: ota_ok,
            detail: ota_detail,
        });

        Ok(probes)
    }
}

/// Time since boot from `/proc/uptime`: monotonic and independent of the wall
/// clock, which has no trustworthy source this early in a boot.
fn read_uptime_ms(path: &str) -> Result<u64, String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let seconds: f64 = text
        .split_whitespace()
        .next()
        .ok_or_else(|| "/proc/uptime is empty".to_string())?
        .parse()
        .map_err(|e| format!("parse /proc/uptime: {e}"))?;
    Ok((seconds * 1000.0) as u64)
}

/// The eMMC whole device U-Boot is written to. `/data` is the persistent
/// partition on that eMMC; the squashfs root is a loop device
/// and is never a boot target. The device path decides the region kind, so a
/// target cannot drift from the kind it was classified as.
fn boot_target() -> Result<(boot::TargetKind, String), DeviceError> {
    let mounts = std::fs::read_to_string("/proc/mounts").map_err(|e| {
        DeviceError::BootWrite(format!("locate the eMMC device: open /proc/mounts: {e}"))
    })?;
    boot_target_in(&mounts)
}

/// [`boot_target`] against a `/proc/mounts` document (tests). `/data` is the
/// persistent partition on the eMMC; `/` is the fallback.
fn boot_target_in(mounts: &str) -> Result<(boot::TargetKind, String), DeviceError> {
    let device = boot::device_from_mounts(mounts, "/data")
        .or_else(|_| boot::device_from_mounts(mounts, "/"))
        .map_err(|e| DeviceError::BootWrite(format!("locate the eMMC device: {e}")))?;
    let kind = boot::TargetKind::classify(&device);
    if kind == boot::TargetKind::Unknown {
        return Err(DeviceError::BootWrite(format!(
            "{device} is not a supported boot region"
        )));
    }
    Ok((kind, device))
}

/// Validate the write against the region kind and the partition gap before
/// the device is opened.
fn boot_offset(
    kind: boot::TargetKind,
    device: &str,
    asset: &boot::VerifiedAsset,
) -> Result<u64, DeviceError> {
    let first_partition = if kind == boot::TargetKind::UserArea {
        Some(
            boot::first_partition_start(device)
                .map_err(|e| DeviceError::BootWrite(format!("partition layout: {e}")))?,
        )
    } else {
        None
    };
    boot::write_offset(asset.extent, kind, first_partition)
        .map_err(|e| DeviceError::BootWrite(format!("refusing to write {device}: {e}")))
}

/// Compare the region, once the target has been resolved (the target is an
/// argument so resolution and action are both testable).
fn boot_up_to_date_for(
    asset: &boot::VerifiedAsset,
    target: Result<(boot::TargetKind, String), DeviceError>,
) -> Result<bool, DeviceError> {
    let (kind, device) = target?;
    boot_up_to_date_at(kind, &device, asset)
}

/// Write the region, once the target has been resolved.
fn boot_write_for(
    asset: &boot::VerifiedAsset,
    target: Result<(boot::TargetKind, String), DeviceError>,
    set_ro: &mut dyn FnMut(&str, bool) -> std::io::Result<()>,
) -> Result<(), DeviceError> {
    let (kind, device) = target?;
    let force_ro = boot::force_ro_path(&device);
    boot_write_at(kind, &device, asset, force_ro.as_deref(), set_ro)
}

/// Compare the region with the asset, for an already-resolved target.
fn boot_up_to_date_at(
    kind: boot::TargetKind,
    device: &str,
    asset: &boot::VerifiedAsset,
) -> Result<bool, DeviceError> {
    let offset = boot_offset(kind, device, asset)?;
    region_matches(device, offset, &asset.data)
}

/// Write the asset to an already-resolved target: compare, unlock, write, then
/// always re-lock. `set_ro` is the sysfs switch (`set_force_ro` on target); it
/// is a parameter so the ordering is testable without an eMMC node.
fn boot_write_at(
    kind: boot::TargetKind,
    device: &str,
    asset: &boot::VerifiedAsset,
    force_ro: Option<&str>,
    set_ro: &mut dyn FnMut(&str, bool) -> std::io::Result<()>,
) -> Result<(), DeviceError> {
    let offset = boot_offset(kind, device, asset)?;
    // Never touch a live bootloader when the region already holds it.
    if region_matches(device, offset, &asset.data)? {
        return Ok(());
    }
    // A failed unlock may still have changed sysfs: always re-lock even then.
    if let Some(path) = force_ro {
        if let Err(unlock) = set_ro(path, false) {
            let relock = match set_ro(path, true) {
                Ok(()) => String::new(),
                Err(e) => format!("; re-lock {path}: {e}"),
            };
            return Err(DeviceError::BootWrite(format!(
                "unlock {path}: {unlock}{relock}"
            )));
        }
    }
    let outcome = region_write(device, offset, &asset.data);
    if let Some(path) = force_ro {
        if let Err(e) = set_ro(path, true) {
            let write = match &outcome {
                Ok(()) => String::new(),
                Err(w) => format!("{w}; "),
            };
            return Err(DeviceError::BootWrite(format!(
                "{write}re-lock {path}: {e}"
            )));
        }
    }
    outcome
}

/// Linux block nodes have st_size=0. Query their capacity through the same
/// descriptor used for I/O; metadata length is only meaningful for test files.
fn region_capacity(file: &std::fs::File, device: &str) -> Result<u64, DeviceError> {
    let metadata = file
        .metadata()
        .map_err(|e| DeviceError::BootWrite(format!("stat {device}: {e}")))?;
    if metadata.file_type().is_block_device() {
        return block_capacity(file)
            .map_err(|e| DeviceError::BootWrite(format!("BLKGETSIZE64 {device}: {e}")));
    }
    #[cfg(test)]
    if metadata.is_file() {
        return Ok(metadata.len());
    }
    Err(DeviceError::BootWrite(format!(
        "{device} is not a block device"
    )))
}

fn block_capacity(file: &std::fs::File) -> std::io::Result<u64> {
    let mut capacity = 0u64;
    // linux/fs.h defines BLKGETSIZE64 as _IOR(0x12, 114, size_t), despite
    // returning u64. Encoding u64 would use the wrong request on our ARM32
    // boards. libc supplies the architecture's ioctl encoding.
    let request = libc::_IOR::<libc::size_t>(0x12, 114);
    // SAFETY: the descriptor is live and the kernel writes one u64 into the
    // correctly sized, writable output. An ioctl error never becomes a size.
    if unsafe { libc::ioctl(file.as_raw_fd(), request, &mut capacity) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(capacity)
}

/// Compare the region with the asset. Read-only: `force_ro` does not need
/// unlocking to read, so this cannot itself put the boot region at risk.
fn region_matches(device: &str, offset: u64, data: &[u8]) -> Result<bool, DeviceError> {
    let file = std::fs::File::open(device)
        .map_err(|e| DeviceError::BootWrite(format!("open {device}: {e}")))?;
    let size = region_capacity(&file, device)?;
    boot::check_region_size(offset, data.len() as u64, size)
        .map_err(|e| DeviceError::BootWrite(format!("{device}: {e}")))?;
    let mut existing = vec![0u8; data.len()];
    file.read_exact_at(&mut existing, offset)
        .map_err(|e| DeviceError::BootWrite(format!("read {device}: {e}")))?;
    Ok(existing == data)
}

/// Write, sync, then read back and verify. A short write is never success.
fn region_write(device: &str, offset: u64, data: &[u8]) -> Result<(), DeviceError> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(device)
        .map_err(|e| DeviceError::BootWrite(format!("open {device}: {e}")))?;
    let size = region_capacity(&file, device)?;
    boot::check_region_size(offset, data.len() as u64, size)
        .map_err(|e| DeviceError::BootWrite(format!("{device}: {e}")))?;
    file.write_all_at(data, offset)
        .map_err(|e| DeviceError::BootWrite(format!("write {device}: {e}")))?;
    file.sync_all()
        .map_err(|e| DeviceError::BootWrite(format!("sync {device}: {e}")))?;
    let mut read_back = vec![0u8; data.len()];
    file.read_exact_at(&mut read_back, offset)
        .map_err(|e| DeviceError::BootWrite(format!("read back {device}: {e}")))?;
    if read_back != data {
        return Err(DeviceError::BootWrite(format!(
            "verify {device}: read-back differs from the packaged asset"
        )));
    }
    Ok(())
}

fn set_force_ro(path: &str, read_only: bool) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new().write(true).open(path)?;
    file.write_all(if read_only { b"1\n" } else { b"0\n" })?;
    file.sync_all()
}

/// The booted slot's `VERSION_ID` from its `/etc/os-release` text.
fn version_id(text: &str) -> Option<String> {
    for line in text.lines() {
        let Some(rest) = line.trim().strip_prefix("VERSION_ID=") else {
            continue;
        };
        let value = rest.trim().trim_matches(|c| c == '"' || c == '\'');
        if !value.is_empty() {
            return Some(value.to_lowercase());
        }
    }
    None
}

/// Run one install against injected `swupdate` executor, `BootEnv`, and
/// `installstate::Store` (testable without eMMC or `swupdate`).
///
/// Order is deliberate:
/// 1. `arm` records `running_version` as `committed_version` on first OTA.
/// 2. `swupdate::run` writes the inactive slot.
/// 3. On exit 0, `flip_if_success` switches U-Boot **before** `install.complete()`.
///    If `flip_if_success` fails, `install.abort()` runs so `install-state` is
///    never stranded in `NeedsCommit` with an unflipped slot.
fn install_with(
    install: &installstate::Store,
    exec: &mut dyn crate::swupdate::Executor,
    env: &mut dyn boot::BootEnv,
    component: Component,
    swu: &str,
    source: SourceKind,
    running_version: &str,
) -> Result<(), DeviceError> {
    let artifact = swu.rsplit('/').next().unwrap_or(swu).to_string();
    let version = version_from_asset_name(swu);
    install
        .arm(&artifact, &version, running_version)
        .map_err(|e| DeviceError::InstallFailed(e.to_string()))?;
    let outcome = crate::swupdate::run(exec, env, Path::new(swu), component, source);
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(e) => {
            let _ = install.abort();
            return Err(DeviceError::InstallFailed(e.to_string()));
        }
    };
    if !outcome.succeeded() {
        let _ = install.abort();
        let interesting: Vec<&str> = outcome
            .phase_log
            .iter()
            .map(|phase| phase.line.as_str())
            .filter(|line| {
                let lower = line.to_ascii_lowercase();
                !lower.contains("get_total_size")
                    && (lower.contains("error")
                        || lower.contains("warn")
                        || lower.contains("fail")
                        || lower.contains("copying chunk")
                        || lower.contains("no swupdate")
                        || lower.contains("delta")
                        || lower.contains("hash")
                        || lower.contains("seek")
                        || lower.contains("download")
                        || lower.contains("source index")
                        || lower.contains("reused")
                        || lower.contains("downloaded"))
            })
            .collect();
        let picked: Vec<&str> = if interesting.is_empty() {
            outcome
                .phase_log
                .iter()
                .rev()
                .take(2)
                .map(|phase| phase.line.as_str())
                .rev()
                .collect()
        } else {
            interesting.iter().rev().take(8).rev().cloned().collect()
        };
        let mut detail = picked.join(" | ");
        if detail.is_empty() {
            detail = "no output".to_string();
        }
        truncate_utf8_bytes(&mut detail, 900);
        return Err(DeviceError::InstallFailed(format!(
            "swupdate exited {}: {detail}",
            outcome.exit
        )));
    }
    // Exit 0: flip the U-Boot environment BEFORE marking `install-state`
    // complete, so a `fw_setenv` failure aborts cleanly instead of stranding
    // `NeedsCommit` with an unflipped slot.
    if let Err(e) = crate::swupdate::flip_if_success(&outcome, env) {
        let _ = install.abort();
        return Err(DeviceError::InstallFailed(e.to_string()));
    }
    if let Err(e) = install.complete() {
        let reverted = match outcome.target {
            Some(target) => boot::revert_to(env, target.other()),
            None => Ok(()),
        };
        match reverted {
            Ok(()) => {
                // U-Boot is back on the committed slot; disarm install-state so the
                // next startup does not treat it as inconsistent.
                let _ = install.abort();
                return Err(DeviceError::InstallFailed(e.to_string()));
            }
            Err(revert_err) => {
                // Keep install-state armed (inconsistent) because U-Boot remains flipped.
                return Err(DeviceError::InstallFailed(format!(
                    "{e}; U-Boot revert also failed: {revert_err}"
                )));
            }
        }
    }
    Ok(())
}

/// Truncate `detail` to at most `max_bytes` bytes without splitting a multi-byte
/// UTF-8 character.
fn truncate_utf8_bytes(detail: &mut String, max_bytes: usize) {
    if detail.len() > max_bytes {
        let mut end = max_bytes;
        while !detail.is_char_boundary(end) {
            end -= 1;
        }
        detail.truncate(end);
    }
}

/// Run the local OS reboot command (used on the DBC, which has no local
/// `scootie-pm` and whose bus bridges to the MDB).
fn local_reboot_cmd(program: &str) -> Result<(), DeviceError> {
    let out = std::process::Command::new(program)
        .output()
        .map_err(|e| DeviceError::InstallFailed(format!("run {program}: {e}")))?;
    if !out.status.success() {
        return Err(DeviceError::InstallFailed(format!(
            "{program} exited {}: {}",
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

/// Mark a pending install permanently committed in both U-Boot (`upgrade_available=0`,
/// `bootcount=0`, plus pinning `mender_boot_part`/`mender_boot_part_hex` to the
/// booted slot when `/proc/cmdline` names it) and `install-state-<c>.json`.
fn commit_with(
    env: &mut dyn boot::BootEnv,
    install: &installstate::Store,
    version: &str,
    cmdline: Option<&str>,
) -> Result<(), DeviceError> {
    let record = install
        .load()
        .map_err(|e| DeviceError::InstallFailed(e.to_string()))?
        .ok_or_else(|| DeviceError::InstallFailed("no install record to commit".into()))?;
    if record.pending_artifact.is_empty() {
        return Err(DeviceError::InstallFailed(
            "no pending install to commit".into(),
        ));
    }
    if !crate::device::same_version(&record.pending_version, version) {
        return Err(DeviceError::InstallFailed(format!(
            "pending install {} is not {version}",
            record.pending_version
        )));
    }
    let boot_res = match cmdline.and_then(boot::collection_from_cmdline) {
        Some(booted) => boot::commit_slot(env, booted),
        None => boot::commit(env),
    };
    boot_res.map_err(|e| DeviceError::InstallFailed(format!("commit U-Boot trial slot: {e}")))?;
    install
        .commit()
        .map_err(|e| DeviceError::InstallFailed(e.to_string()))
}

/// Pre-reboot rollback: point U-Boot back to the good slot without clearing
/// `pending_artifact` so post-reboot reconciliation detects revert vs stuck.
fn initiate_rollback(
    env: &mut dyn boot::BootEnv,
    install: &installstate::Store,
    cmdline: Option<&str>,
    running_version: Option<&str>,
) -> Result<(), DeviceError> {
    let booted = match cmdline.and_then(boot::collection_from_cmdline) {
        Some(collection) => collection,
        None => boot::active_collection(env)
            .map_err(|e| DeviceError::InstallFailed(format!("read the boot slot: {e}")))?,
    };
    let on_committed = install.load().ok().flatten().is_some_and(|rec| {
        !rec.committed_version.is_empty()
            && running_version
                .is_some_and(|rv| crate::device::same_version(rv, &rec.committed_version))
    });
    let target = if on_committed { booted } else { booted.other() };
    boot::revert_to(env, target)
        .map_err(|e| DeviceError::InstallFailed(format!("revert the boot slot: {e}")))
}

/// Post-reboot (or hold) rollback finalization: point U-Boot to the good
/// committed slot (`booted` when already back on the committed slot, or
/// `booted.other()` when holding on a rejected/quarantined trial slot so U-Boot
/// never permanently commits the bad slot) and clear the pending install record.
fn finalize_rollback_with(
    env: &mut dyn boot::BootEnv,
    install: &installstate::Store,
    cmdline: Option<&str>,
    running_version: Option<&str>,
) -> Result<(), DeviceError> {
    let booted = match cmdline.and_then(boot::collection_from_cmdline) {
        Some(collection) => collection,
        None => boot::active_collection(env)
            .map_err(|e| DeviceError::InstallFailed(format!("read the boot slot: {e}")))?,
    };
    let on_pending_trial = install.load().ok().flatten().is_some_and(|rec| {
        !rec.pending_version.is_empty()
            && running_version
                .is_some_and(|rv| crate::device::same_version(rv, &rec.pending_version))
            && (rec.committed_version.is_empty()
                || !running_version
                    .is_some_and(|rv| crate::device::same_version(rv, &rec.committed_version)))
    });
    let target = if on_pending_trial {
        booted.other()
    } else {
        booted
    };
    boot::revert_to(env, target)
        .map_err(|e| DeviceError::InstallFailed(format!("settle the boot slot: {e}")))?;
    install
        .abort()
        .map_err(|e| DeviceError::InstallFailed(e.to_string()))
}

/// Compose the on-target transport for `component` and the effective release
/// origin (unit-testable without the broker main loop).
fn target_transport(component: Component, releases_url: &str) -> TargetTransport {
    TargetTransport {
        component,
        http: HttpTransport::new(releases_url, component.wire()),
        install: installstate::Store::new(component.wire()),
        socket: scootie_bus::DEFAULT_SOCKET.to_string(),
        boot_assets: PathBuf::from(boot::LOCAL_ASSETS_PATH),
    }
}

/// The board's role from `/etc/scootie/netcfg` (written per board by
/// `scootie-supervisor`), the same fact the network step reads.
fn resolve_board_role() -> Component {
    if let Ok(text) = std::fs::read_to_string("/etc/scootie/netcfg") {
        if text.contains("SCOOTIE_ROLE=dbc") {
            return Component::Dbc;
        }
    }
    Component::Mdb
}

#[derive(Debug, PartialEq, Eq)]
struct CliArgs {
    help: bool,
    socket: String,
    component: Option<Component>,
    channel: Option<Channel>,
    releases_url: Option<String>,
    dry_run: bool,
    boot_update: bool,
    commit_gate: Option<bool>,
}

fn parse_args(args: &[String]) -> Result<CliArgs, String> {
    let mut out = CliArgs {
        help: false,
        socket: scootie_bus::DEFAULT_SOCKET.to_string(),
        component: None,
        channel: None,
        releases_url: None,
        dry_run: false,
        boot_update: false,
        commit_gate: None,
    };
    let mut parser = scootie_bus::args::Parser::from_argv(args);
    loop {
        match parser.next_arg() {
            Ok(None) => return Ok(out),
            Err(scootie_bus::args::ArgError::Help) => {
                out.help = true;
                return Ok(out);
            }
            Err(e) => return Err(e.to_string()),
            Ok(Some(scootie_bus::args::Arg::Flag(flag))) => match flag.as_ref() {
                "--socket" => {
                    out.socket = parser.take_value("--socket").map_err(|e| e.to_string())?;
                }
                "--component" => {
                    let value = parser
                        .take_value("--component")
                        .map_err(|e| e.to_string())?;
                    out.component = Some(match value.as_str() {
                        "mdb" => Component::Mdb,
                        "dbc" => Component::Dbc,
                        other => {
                            return Err(format!(
                                "invalid --component value: {other} (expected mdb or dbc)"
                            ));
                        }
                    });
                }
                "--channel" => {
                    let value = parser.take_value("--channel").map_err(|e| e.to_string())?;
                    out.channel = Some(Channel::parse(&value).ok_or_else(|| {
                        format!(
                            "invalid --channel value: {value} (expected stable, testing, or nightly)"
                        )
                    })?);
                }
                "--releases-url" => {
                    out.releases_url = Some(
                        parser
                            .take_value("--releases-url")
                            .map_err(|e| e.to_string())?,
                    );
                }
                "--dry-run" => {
                    out.dry_run = parser.take_bool("--dry-run").map_err(|e| e.to_string())?;
                }
                "--boot-update" => {
                    out.boot_update = parser
                        .take_bool("--boot-update")
                        .map_err(|e| e.to_string())?;
                }
                "--commit-gate" => {
                    out.commit_gate = Some(
                        parser
                            .take_bool("--commit-gate")
                            .map_err(|e| e.to_string())?,
                    );
                }
                other => return Err(parser.unknown_flag(other).to_string()),
            },
            Ok(Some(scootie_bus::args::Arg::Positional(other))) => {
                out.socket = other.to_string();
            }
        }
    }
}

/// The update applet. `args[0]` is `scootie-update` (the multicall binary
/// normalizes it); logging is already initialised by the caller.
pub fn applet_main(args: Vec<String>) -> i32 {
    let prog = scootie_bus::args::prog_name(&args, "scootie-update");
    let parsed = match parse_args(&args) {
        Ok(parsed) => parsed,
        Err(e) => {
            eprintln!("{prog}: {e}");
            return 2;
        }
    };
    if parsed.help {
        println!(
            "usage: {prog} [--socket PATH] [--component mdb|dbc] [--channel CHANNEL] \
[--releases-url URL] [--dry-run] [--boot-update] [--commit-gate[=BOOL]]"
        );
        return 0;
    }
    log::info!("starting update service");
    let socket = parsed.socket;

    // One binary, one service dir, both boards: the component is the board's
    // role, read from the same per-board `/etc/scootie/netcfg` used by
    // `scootie-link`.
    let component = parsed.component.unwrap_or_else(resolve_board_role);

    let mut cfg = ServiceConfig::new(component);
    cfg.channel = parsed.channel;
    if let Some(url) = parsed.releases_url {
        cfg.releases_url = url;
    }
    cfg.dry_run = parsed.dry_run;
    cfg.boot_update = parsed.boot_update;
    cfg.commit_gate = parsed.commit_gate;

    let mut dev = target_transport(component, &cfg.releases_url);
    // Clean stale download cache artifacts before starting. Nothing is
    // installed from the cache at startup; installs start from an explicit
    // source. The running OS identity is not needed for this.
    if !cfg.dry_run {
        if let Err(e) = cache::cleanup(&cfg.dir()) {
            log::warn!("OTA cache cleanup failed: {e}");
        }
    }
    // The gate's probes read the same broker this service connected to.
    dev.socket = socket.clone();
    // The delta install serves its `.zck` through the loopback server,
    // fed by the byte-source precedence over the same broker socket.
    let mut service = Service::new(cfg)
        .with_range_backend(crate::service::RangeBackend::on_target(socket.clone()));
    let stop = match scootie_bus::StopHandle::new() {
        Ok(s) => s,
        Err(e) => {
            log::error!("scootie-update: failed to create shutdown handle: {e}");
            std::process::exit(1);
        }
    };
    let mut bus = match crate::bus::connect_mirrored_with_stop(&socket, Some(stop.clone())) {
        Ok(c) => c,
        Err(e) => {
            log::error!("scootie-update: connect {socket}: {e}");
            std::process::exit(1);
        }
    };

    service.start(&mut bus, &mut dev);
    log::info!("scootie-update: running");
    let (sig_ok, _shutdown_guard) = scootie_bus::sys::install_shutdown_stop(&SHUTDOWN, &stop);
    if !sig_ok {
        log::error!("scootie-update: could not install SIGTERM/SIGINT handlers");
    }
    let start = Instant::now();
    loop {
        if SHUTDOWN.load(Ordering::SeqCst) {
            log::info!("scootie-update: shutting down");
            service.stop(&mut bus, &mut dev);
            stop.stop();
            bus.stop();
            break;
        }
        let mirror_gen = bus.generation();
        let now_ms = start.elapsed().as_millis() as u64;
        service.advance_to(now_ms, &mut bus, &mut dev);
        if SHUTDOWN.load(Ordering::SeqCst) {
            continue;
        }
        bus.wait_change(mirror_gen, Duration::from_millis(500));
    }
    0
}

#[cfg(test)]
#[path = "../tests/unit/bin/scootie-update.rs"]
mod bin_tests;
