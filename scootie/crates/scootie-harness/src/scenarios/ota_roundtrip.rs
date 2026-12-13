//! `ota-full-roundtrip` — integrated OTA round-trip scenario.
//!
//! Composes the per-service OTA behaviour across `scootie-update`,
//! `scootie-vehicle`, `scootie-pm` (`scooter:power`), and
//! `scootie-link::put` (`dbc_put`). Nothing about those services is
//! re-implemented here: the real `scootie_update::Service`,
//! `scootie_vehicle::Service`, and `scootie_pm::Service` all run in-process
//! against one real `scootie-broker`, and every boundary is read back out of
//! the bus or device record.
//!
//! ## End-to-end chain and seams verified
//!
//! `a release is published → the MDB fetches it → verifies → stages → hands off
//! to the power/vehicle seams → (board) installs`.
//!
//! | boundary | seam checked |
//! |---|---|
//! | fetch path | the artifact URL fetched is the one the published manifest names, read out of the device record |
//! | verification | the checksum verified is the manifest's `sha256`, plus a falsifying mismatch control |
//! | staging | the `.swu` lands at `<download dir>/<asset_name>` and is what `install` is handed |
//! | reboot handoff (power) | the `scooter:power reboot` the update service pushes is consumed by the real pm FSM, which issues `reboot` on its platform seam |
//! | reboot/DBC handoff (vehicle) | the `start-dbc`/`complete-dbc` the update service pushes is consumed by the real vehicle FSM, which holds the dashboard rail and publishes `vehicle.dbc-updating` |
//! | SSH transfer | the board-to-board artifact delivery uses the SSH `dbc_put` path (`scootie_update::peer` ⇒ `scootie_link::put`), and nothing listens |
//!
//! The actual `swupdate` A/B install and reboot run on target hardware. On the
//! host, the `.swu` write is behind `UpdateTransport::install`, so this
//! scenario asserts the hand-off into that seam rather than the partition write.
//!
//! Every expectation is a literal transcribed from the manifest this scenario
//! publishes or a value read from outside the service under test (a
//! device-record entry or a bus field written by another service), with a
//! deliberate-failure control on verification.

use std::collections::BTreeMap;

use scootie_bus::broker::Val;
use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;

use scootie_update::bus::SET_POWER_INHIBITS;
use scootie_update::config::Component;
use scootie_update::device::{DeviceError, Release, ReleaseIndex, UpdateState, UpdateTransport};
use scootie_update::swupdate::SourceKind;
use scootie_update::Service as UpdateService;

use scootie_link::put::Put;
use scootie_link::tools::Tools;

use scootie_vehicle::consts::*;
use scootie_vehicle::device::{HwError, VehicleHardware};
use scootie_vehicle::{Service as VehicleService, ServiceConfig as VehicleConfig};

use scootie_pm::device::{PlatformError, PmDevice, PowerCmd};
use scootie_pm::{Service as PmService, ServiceConfig as PmConfig};

use crate::check;
use crate::scenario::{Ctx, Fail, Hw, Layer, Scenario};
use crate::trace::TraceEvent;

// The published release. A literal, not derived from the SUT: it is the
// "manifest" this scenario publishes, and every fetch/verify assertion below is
// grounded in these three strings.
const RELEASE_TAG: &str = "nightly-20260201-bbb";
const RELEASE_URL: &str = "https://downloads.scootie.org/nightly-20260201-bbb.swu";
const RELEASE_ASSET: &str = "nightly-20260201-bbb.swu";
const RELEASE_SHA: &str = "9f2c1a4e7b8d0f3c5e6a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60";
const INSTALLED: &str = "nightly-20260101-aaa";

// Bus wire names asserted as literals rather than imported from the SUT's helpers.
const Q_UPDATE_MDB: &str = "scooter:update:mdb";
const Q_UPDATE_DBC: &str = "scooter:update:dbc";
const Q_POWER_WIRE: &str = "scooter:power";
const Q_LIFECYCLE: &str = "scooter:update";
const INHIBIT_DOWNLOAD_MEMBER: &str = "download-transfer:mdb:suspend-only";
const INHIBIT_DBC_UPDATE_MEMBER: &str = "dbc-update:suspend-only";

// ------------------------------------------------------------------- the stub

/// The scripted transport: the release index (HTTP), the download, the checksum
/// and the `swupdate` install are read out of the harness `Devices` inputs and
/// every action the service performs is recorded there. This is the
/// *hardware/network* side; the service under test is never mocked.
///
/// Inputs (`devices.inject`):
/// * `rt:release` — `tag|variant|asset_name|asset_url|size|sha256` on `nightly`.
/// * `rt:download-total`, `rt:download-chunk` — the transfer shape.
/// * `rt:sha256:<path>` — the digest `verify_sha256` observes at `path`.
/// * `rt:file:<path>` — a local staged artifact's size (`update-from-file`).
/// * `rt:install:fail` — make the install fail (not exercised here).
struct ScriptedTransport<'a> {
    dev: &'a crate::Devices,
    progress: BTreeMap<String, (u64, u64)>,
}

impl<'a> ScriptedTransport<'a> {
    fn new(dev: &'a crate::Devices) -> ScriptedTransport<'a> {
        ScriptedTransport {
            dev,
            progress: BTreeMap::new(),
        }
    }

    fn flag(&self, key: &str) -> bool {
        self.dev.input(key).as_deref() == Some("1")
    }

    fn num(&self, key: &str) -> Option<u64> {
        self.dev.input(key).and_then(|s| s.parse().ok())
    }
}

impl UpdateTransport for ScriptedTransport<'_> {
    fn release_index(&mut self) -> Result<ReleaseIndex, DeviceError> {
        self.dev.record("rt:index", "fetch");
        let mut index = ReleaseIndex::default();
        let Some(spec) = self.dev.input("rt:release") else {
            return Ok(index);
        };
        let mut p = spec.split('|');
        index.latest.push(Release {
            channel: "nightly".to_string(),
            tag: p.next().unwrap_or_default().to_string(),
            variant: p.next().unwrap_or_default().to_string(),
            asset_name: p.next().unwrap_or_default().to_string(),
            asset_url: p.next().unwrap_or_default().to_string(),
            size: p.next().unwrap_or("0").parse().unwrap_or(0),
            sha256: p.next().unwrap_or_default().to_string(),
        });
        Ok(index)
    }

    fn local_file_size(&mut self, path: &str) -> Result<Option<u64>, DeviceError> {
        Ok(self.num(&format!("rt:file:{path}")))
    }

    fn download_open(
        &mut self,
        url: &str,
        _dest: &str,
        resume_from: u64,
    ) -> Result<u64, DeviceError> {
        self.dev.record("rt:download-open", url);
        let total = self.num("rt:download-total").unwrap_or(0);
        self.progress.insert(url.to_string(), (resume_from, total));
        Ok(total)
    }

    fn download_step(&mut self, url: &str, max_bytes: u64) -> Result<(u64, bool), DeviceError> {
        self.dev.record("rt:download-step", url);
        let chunk = self.num("rt:download-chunk").unwrap_or(max_bytes);
        let entry = self.progress.entry(url.to_string()).or_insert((0, 0));
        entry.0 = (entry.0 + chunk).min(entry.1);
        Ok((entry.0, entry.0 >= entry.1))
    }

    fn verify_sha256(&mut self, path: &str, expected: &str) -> Result<(), DeviceError> {
        self.dev.record("rt:sha256", path);
        let want = expected.strip_prefix("sha256:").unwrap_or(expected);
        match self.dev.input(&format!("rt:sha256:{path}")) {
            Some(actual) if actual != want => {
                Err(DeviceError::ChecksumMismatch(format!("{actual} != {want}")))
            }
            // An unscripted digest compares equal: this scenario always scripts it.
            _ => Ok(()),
        }
    }

    fn install(&mut self, artifact: &str, _source: SourceKind) -> Result<(), DeviceError> {
        self.dev.record("rt:install", artifact);
        if self.flag("rt:install:fail") {
            return Err(DeviceError::InstallFailed(
                "scripted install failure".into(),
            ));
        }
        Ok(())
    }

    fn update_state(&mut self) -> Result<UpdateState, DeviceError> {
        // A settled rootfs and no pending commit: `recover_pending` is a no-op.
        Ok(UpdateState::default())
    }

    fn commit(&mut self, _version: &str) -> Result<(), DeviceError> {
        Ok(())
    }

    fn rollback(&mut self) -> Result<(), DeviceError> {
        Ok(())
    }

    fn boot_up_to_date(&mut self) -> Result<bool, DeviceError> {
        Ok(true)
    }

    fn boot_write(&mut self) -> Result<(), DeviceError> {
        Ok(())
    }
}

// -------------------------------------------------------------- scripted hw

/// The vehicle GPIO/LED backend over the harness `Devices` stub.
struct ScriptedVehicleHw<'a> {
    dev: &'a crate::Devices,
}

impl VehicleHardware for ScriptedVehicleHw<'_> {
    fn read_input(&mut self, line: &str) -> Result<bool, HwError> {
        Ok(self.dev.input(&format!("in:{line}")).as_deref() == Some("1"))
    }
    fn write_output(&mut self, line: &str, value: bool) -> Result<(), HwError> {
        self.dev
            .record(&format!("out:{line}"), if value { "1" } else { "0" });
        Ok(())
    }
    fn play_cue(&mut self, cue: u8) -> Result<(), HwError> {
        self.dev.record("cue", &cue.to_string());
        Ok(())
    }
    fn set_usb0(&mut self, enabled: bool) -> Result<(), HwError> {
        self.dev.record("usb0", if enabled { "1" } else { "0" });
        Ok(())
    }
}

/// The pm platform backend over the harness `Devices` stub. `power:issue` is the
/// independent observable that pm acted on a power command.
struct ScriptedPlatform<'a> {
    dev: &'a crate::Devices,
}

impl PmDevice for ScriptedPlatform<'_> {
    fn power(&mut self, cmd: PowerCmd) -> Result<Option<String>, PlatformError> {
        self.dev.record("power:issue", cmd.wire());
        Ok(None)
    }
    fn set_governor(&mut self, governor: &str) -> Result<(), PlatformError> {
        self.dev.record("sys:governor", governor);
        Ok(())
    }
    fn enable_wakeup(&mut self, tty: &str) -> Result<(), PlatformError> {
        self.dev.record("tty:wakeup", tty);
        Ok(())
    }
    fn write_marker(&mut self, path: &str) -> Result<(), PlatformError> {
        self.dev.record("marker:write", path);
        Ok(())
    }
    fn take_marker(&mut self, _path: &str) -> Result<bool, PlatformError> {
        Ok(false)
    }
}

// ---------------------------------------------------------------- scaffolding

fn connect(socket: &std::path::Path) -> Result<Client, Fail> {
    Client::connect(socket).map_err(|e| Fail::new(format!("service bus connect: {e}")))
}

fn push(client: &mut Client, key: StateKey, fields: &[(&str, &str)]) -> Result<(), Fail> {
    let owned: Vec<(String, Val)> = fields
        .iter()
        .map(|(k, v)| ((*k).to_string(), Val::Text((*v).to_string())))
        .collect();
    client
        .state_push(key, &owned)
        .map(|_| ())
        .map_err(|e| Fail::new(format!("state_push {fields:?}: {e}")))
}

fn send(client: &mut Client, queue: &str, payload: &str) -> Result<(), Fail> {
    client
        .queue_send(queue, payload.as_bytes())
        .map_err(|e| Fail::new(format!("queue_send {queue}: {e}")))
}

fn field(client: &mut Client, key: StateKey, name: &str) -> Result<Option<String>, Fail> {
    let h = client
        .state_get(key)
        .map_err(|e| Fail::new(format!("state_get {key:?}: {e}")))?;
    Ok(h.get(name).map(|v| v.to_string()))
}

fn ota(client: &mut Client, name: &str) -> Result<Option<String>, Fail> {
    field(
        client,
        StateKey::Ota,
        &scootie_update::bus::field(name, Component::Mdb),
    )
}

fn vehicle_state(client: &mut Client) -> Result<String, Fail> {
    Ok(field(client, StateKey::Vehicle, "state")?.unwrap_or_default())
}

fn actions(dev: &crate::Devices, line: &str) -> Vec<String> {
    dev.recorded()
        .into_iter()
        .filter(|a| a.line == line)
        .map(|a| a.value)
        .collect()
}

fn set_members(client: &mut Client, set: &str) -> Result<Vec<String>, Fail> {
    client
        .set_all(set)
        .map_err(|e| Fail::new(format!("set_all({set}): {e}")))
}

fn set_has(client: &mut Client, set: &str, member: &str) -> Result<bool, Fail> {
    client
        .set_has(set, member)
        .map_err(|e| Fail::new(format!("set_has({set},{member}): {e}")))
}

fn stand_by(client: &mut Client) -> Result<(), Fail> {
    push(client, StateKey::Vehicle, &[("state", "stand-by")])
}

/// Every physical condition the vehicle FSM reads at start.
fn vehicle_defaults(dev: &crate::Devices) {
    for (line, on) in [
        (IN_KICKSTAND, true),
        (IN_BRAKE_LEFT, false),
        (IN_BRAKE_RIGHT, false),
        (IN_SEATBOX_LOCK_SENSOR, true),
        (IN_HANDLEBAR_LOCK_SENSOR, true),
    ] {
        dev.inject(&format!("in:{line}"), if on { "1" } else { "0" });
    }
}

/// One virtual-clock step of the update service.
fn step_update(
    svc: &mut UpdateService,
    bus: &mut Client,
    tr: &mut ScriptedTransport<'_>,
    clock: &crate::Clock,
    ms: u64,
) {
    clock.advance(ms);
    svc.advance_to(clock.now_ms(), bus, tr);
}

fn step_vehicle(
    svc: &mut VehicleService,
    bus: &mut Client,
    hw: &mut ScriptedVehicleHw<'_>,
    clock: &crate::Clock,
    ms: u64,
) {
    clock.advance(ms);
    svc.advance_to(clock.now_ms(), bus, hw);
}

/// One virtual-clock step of pm: the watcher pass, then the FSM drain,
/// so an input change read in `pump` is acted on at the new time.
fn step_pm(
    svc: &mut PmService,
    bus: &mut Client,
    dev: &mut ScriptedPlatform<'_>,
    clock: &crate::Clock,
    ms: u64,
) {
    clock.advance(ms);
    let now = clock.now_ms();
    svc.advance_to(now, bus, dev);
    svc.pump(bus, dev);
    svc.advance_to(now, bus, dev);
}

// ------------------------------------------------------------------ scenario

/// Integrated OTA round-trip across `update` × `pm` × `vehicle` × SSH delivery.
fn ota_full_roundtrip(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let dir = ctx.dir.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    let dev: &crate::Devices = devices;
    vehicle_defaults(dev);

    // ---- start the real services on the one broker -------------------------
    // The settings the MDB board would seed (pm's default state) and the absent
    // main batteries, before pm reads them at start.
    push(client, StateKey::Settings, &[("pm.default-state", "run")])?;
    push(
        client,
        StateKey::Battery0,
        &[("present", "false"), ("charge", "0")],
    )?;
    push(
        client,
        StateKey::Battery1,
        &[("present", "false"), ("charge", "0")],
    )?;

    let mut vbus = connect(&socket)?;
    let mut vhw = ScriptedVehicleHw { dev };
    let mut vehicle = VehicleService::new(VehicleConfig::default());
    vehicle.start(&mut vbus, &mut vhw).map_err(Fail::new)?;

    let mut pbus = connect(&socket)?;
    let mut plat = ScriptedPlatform { dev };
    let mut pm = PmService::new(PmConfig {
        last_ditch_boot_grace_ms: 1_000,
        ..PmConfig::default()
    });
    pm.start(&mut pbus, &mut plat).map_err(Fail::new)?;

    // The installed versions the broker would carry (read by both updaters).
    push(
        client,
        StateKey::VersionMdb,
        &[("version_id", INSTALLED), ("variant_id", "mdb")],
    )?;
    push(
        client,
        StateKey::VersionDbc,
        &[("version_id", INSTALLED), ("variant_id", "dbc")],
    )?;

    check!(
        vehicle_state(client)? == "stand-by",
        "setup: the real vehicle service published state={:?}, want stand-by",
        vehicle_state(client)?
    );

    let mut mbus = connect(&socket)?;
    let mut mdb = UpdateService::new(scootie_update::config::ServiceConfig::new(Component::Mdb));
    let mut mtr = ScriptedTransport::new(dev);
    mdb.start(&mut mbus, &mut mtr);

    // =====================================================================
    steps.push("the release is published on the nightly channel".into());
    dev.inject(
        "rt:release",
        &format!("{RELEASE_TAG}|mdb|{RELEASE_ASSET}|{RELEASE_URL}|4096|{RELEASE_SHA}"),
    );
    dev.inject("rt:download-total", "4096");
    dev.inject("rt:download-chunk", "1024"); // four steps, so the download hold is observable

    // ---- boundary: fetch path ------------------------------------------
    steps.push("check-now: the MDB fetches the release the manifest names".into());
    send(client, Q_UPDATE_MDB, "check-now")?;
    step_update(&mut mdb, &mut mbus, &mut mtr, &clock, 1_000);

    let fetched = actions(dev, "rt:download-open");
    check!(
        fetched.as_slice() == [RELEASE_URL.to_string()],
        "the fetched URL was {fetched:?}, want exactly the published {RELEASE_URL:?}"
    );
    check!(
        actions(dev, "rt:download-step") == vec![RELEASE_URL.to_string()],
        "the first download step did not read {RELEASE_URL:?}: {:?}",
        actions(dev, "rt:download-step")
    );
    let target = ota(client, "update-version")?;
    check!(
        target.as_deref() == Some(RELEASE_TAG),
        "update-version={target:?}, want {RELEASE_TAG:?}"
    );
    let status = ota(client, "status")?;
    check!(
        status.as_deref() == Some("downloading"),
        "status={status:?}, want downloading"
    );
    trace.push(TraceEvent::QueuePush {
        queue: Q_UPDATE_MDB.into(),
        payload: "check-now".into(),
    });
    trace.push(TraceEvent::StateSet {
        key: "ota".into(),
        field: "status:mdb".into(),
        value: "downloading".into(),
    });

    // ---- boundary: power inhibit across the transfer --------------------
    let download_member = INHIBIT_DOWNLOAD_MEMBER;
    check!(
        set_has(client, SET_POWER_INHIBITS, download_member)?,
        "no {download_member:?} while the download ran: {:?}",
        set_members(client, SET_POWER_INHIBITS)?
    );

    // ---- boundary: staging ----------------------------------------------
    steps.push("the download completes: the .swu is staged and installed".into());
    for _ in 0..3 {
        step_update(&mut mdb, &mut mbus, &mut mtr, &clock, 1_000);
    }
    let staged = format!("/data/ota/mdb/{RELEASE_ASSET}");
    let installed = actions(dev, "rt:install");
    check!(
        installed.as_slice() == [staged.clone()],
        "install was handed {installed:?}, want the staged {staged:?}"
    );
    check!(
        !set_has(client, SET_POWER_INHIBITS, download_member)?,
        "the download hold was not released after the write"
    );
    let status = ota(client, "status")?;
    check!(
        status.as_deref() == Some("pending-reboot"),
        "status={status:?}, want pending-reboot"
    );
    trace.push(TraceEvent::StateSet {
        key: "ota".into(),
        field: "status:mdb".into(),
        value: "pending-reboot".into(),
    });

    // =====================================================================
    // ---- boundary: verification ----------------------------------------
    // The published checksum is verified before install; a wrong digest is
    // refused. This is the checksum-verified fetch path
    // (`update-from-url:<url>#sha256=<hex>`), driven against the same
    // published artifact.
    steps.push("the published sha256 is verified before install".into());
    dev.inject("rt:download-chunk", "4096"); // one step
    let staged_url = format!("/data/ota/mdb/{RELEASE_ASSET}");
    dev.inject(&format!("rt:sha256:{staged_url}"), RELEASE_SHA);
    let mut mdb2 = UpdateService::new(scootie_update::config::ServiceConfig::new(Component::Mdb));
    let mut mtr2 = ScriptedTransport::new(dev);
    mdb2.start(&mut mbus, &mut mtr2);
    send(
        client,
        Q_UPDATE_MDB,
        &format!("update-from-url:{RELEASE_URL}#sha256={RELEASE_SHA}"),
    )?;
    step_update(&mut mdb2, &mut mbus, &mut mtr2, &clock, 1_000);
    check!(
        actions(dev, "rt:sha256").contains(&staged_url),
        "the staged artifact was not checksum-verified: {:?}",
        actions(dev, "rt:sha256")
    );
    let err = ota(client, "error")?;
    check!(
        err.as_deref().unwrap_or("").is_empty(),
        "a matching checksum produced error={err:?}"
    );

    steps.push("a tampered artifact is refused (the control that the check is real)".into());
    dev.inject(
        &format!("rt:sha256:{staged_url}"),
        "0000000000000000000000000000000000000000000000000000000000000000",
    );
    let mut mdb3 = UpdateService::new(scootie_update::config::ServiceConfig::new(Component::Mdb));
    let mut mtr3 = ScriptedTransport::new(dev);
    mdb3.start(&mut mbus, &mut mtr3);
    send(
        client,
        Q_UPDATE_MDB,
        &format!("update-from-url:{RELEASE_URL}#sha256={RELEASE_SHA}"),
    )?;
    step_update(&mut mdb3, &mut mbus, &mut mtr3, &clock, 1_000);
    let err = ota(client, "error")?;
    check!(
        err.as_deref() == Some("checksum-mismatch"),
        "error={err:?}, want checksum-mismatch"
    );
    trace.push(TraceEvent::StateSet {
        key: "ota".into(),
        field: "error:mdb".into(),
        value: "checksum-mismatch".into(),
    });

    // =====================================================================
    // ---- boundary: reboot handoff (power seam) --------------------------
    steps.push("the MDB is in stand-by: after 3 minutes it pushes scooter:power reboot".into());
    dev.inject(&format!("rt:sha256:{staged_url}"), RELEASE_SHA);
    stand_by(client)?;
    step_vehicle(&mut vehicle, &mut vbus, &mut vhw, &clock, 0);
    // The dwell the row names is 3 min (`STANDBY_REBOOT_MS`, update.md "Reboot
    // Behavior"); advance past it and let the MDB updater push.
    step_update(&mut mdb, &mut mbus, &mut mtr, &clock, 180_000);
    trace.push(TraceEvent::QueuePush {
        queue: Q_POWER_WIRE.into(),
        payload: "reboot".into(),
    });

    steps.push("the real pm FSM consumes the reboot and issues it on its platform".into());
    let before = actions(dev, "power:issue").len();
    step_pm(&mut pm, &mut pbus, &mut plat, &clock, 0);
    step_pm(&mut pm, &mut pbus, &mut plat, &clock, 5_000);
    let issues = actions(dev, "power:issue");
    check!(
        issues.len() > before && issues.contains(&"reboot".to_string()),
        "pm did not issue the reboot it was handed: power:issue={issues:?}"
    );

    // =====================================================================
    // ---- boundary: DBC lifecycle handoff (vehicle seam) -----------------
    steps.push("a DBC update installs; the real vehicle holds the dashboard for it".into());
    let dbc_artifact = "/data/ota/dbc/nightly-20260201-bbb.swu";
    dev.inject(&format!("rt:file:{dbc_artifact}"), "8192");
    let mut dbus = connect(&socket)?;
    let mut dbc = UpdateService::new(scootie_update::config::ServiceConfig::new(Component::Dbc));
    let mut dtr = ScriptedTransport::new(dev);
    dbc.start(&mut dbus, &mut dtr);
    send(
        client,
        Q_UPDATE_DBC,
        &format!("update-from-file:{dbc_artifact}"),
    )?;
    // One step: the DBC installs and pushes `start-dbc` / `complete-dbc` onto
    // `scooter:update`. The update service never receives from that queue, so
    // the items are left for the MDB vehicle service (their only consumer).
    step_update(&mut dbc, &mut dbus, &mut dtr, &clock, 1_000);
    let dbc_status = field(
        client,
        StateKey::Ota,
        &scootie_update::bus::field("status", Component::Dbc),
    )?;
    check!(
        dbc_status.as_deref() == Some("pending-reboot"),
        "dbc status={dbc_status:?}"
    );

    steps.push("the real vehicle FSM consumes start-dbc / complete-dbc".into());
    vehicle.drain_commands(&mut vbus, &mut vhw);
    let journal = vehicle.journal().to_vec();
    let started = journal
        .iter()
        .position(|l| l.contains("command:scooter:update=start-dbc"));
    let completed = journal
        .iter()
        .position(|l| l.contains("command:scooter:update=complete-dbc"));
    let held = journal
        .iter()
        .position(|l| l.contains("bus:vehicle.dbc-updating=true"));
    let rail = journal
        .iter()
        .position(|l| l.contains("gpio:dashboard_power=1"));
    let cleared = journal
        .iter()
        .position(|l| l.contains("bus:vehicle.dbc-updating=false"));
    check!(
        started.is_some() && completed.is_some() && held.is_some() && rail.is_some() && cleared.is_some(),
        "the update→vehicle handoff is incomplete: start={started:?} complete={completed:?} held={held:?} rail={rail:?} cleared={cleared:?}\njournal={journal:?}"
    );
    check!(
        held < rail && rail < cleared,
        "the dashboard rail must be held for the update: held={held:?} rail={rail:?} cleared={cleared:?}"
    );
    check!(
        vehicle_state(client)? == "shutting-down",
        "after complete-dbc vehicle.state={:?}, want shutting-down",
        vehicle_state(client)?
    );
    let flag = field(client, StateKey::Vehicle, F_DBC_UPDATING)?;
    check!(
        flag.as_deref() == Some("false"),
        "vehicle.dbc-updating={flag:?}, want false"
    );
    check!(
        !set_has(client, SET_POWER_INHIBITS, INHIBIT_DBC_UPDATE_MEMBER)?,
        "the DBC update inhibitor was left held: {:?}",
        set_members(client, SET_POWER_INHIBITS)?
    );
    trace.push(TraceEvent::QueuePush {
        queue: Q_LIFECYCLE.into(),
        payload: "start-dbc".into(),
    });
    trace.push(TraceEvent::QueuePush {
        queue: Q_LIFECYCLE.into(),
        payload: "complete-dbc".into(),
    });

    // =====================================================================
    // ---- boundary: SSH transfer (no listener) ---------------------------------
    steps.push("the board-to-board artifact delivery uses the SSH dbc_put path".into());
    ssh_delivery(dev, &dir)?;

    // =====================================================================
    steps.push(
        "OPEN (board): the real `swupdate` A/B write + reboot on the board with \
         `--boot-update`; not faked here"
            .into(),
    );
    Ok(())
}

/// The boundary: the artifact reaches the other board over the **SSH** path
/// the trampoline already uses (`dbc_put` ⇒ `scootie_link::put`), and no HTTP file
/// server exists. The far board's `sshd` is a stub that runs the remote command
/// locally and logs it, so what crossed the link is read back from the log —
/// outside the unit under test (the same stub used by the link peer transfer tests).
fn ssh_delivery(dev: &crate::Devices, dir: &std::path::Path) -> Result<(), Fail> {
    let tools = dir.join("rt-tools");
    std::fs::create_dir_all(&tools).map_err(|e| Fail::new(format!("tools dir: {e}")))?;
    let log = dir.join("ssh.log");
    // The stub logs to an absolute path baked in, so no process-global env is
    // touched (the harness may run scenarios in parallel threads).
    let script = format!(
        "#!/bin/sh\nprintf 'ssh %s\\n' \"$*\" >> '{}'\nwhile [ $# -gt 0 ]; do\n    case \"$1\" in\n        -K|-I|-p|-i|-o) shift 2 ;;\n        -*) shift ;;\n        *) break ;;\n    esac\ndone\nshift\ncmd=\"$*\"\nexec /bin/sh -c \"$cmd\"\n",
        log.display()
    );
    let ssh = tools.join("ssh");
    std::fs::write(&ssh, script).map_err(|e| Fail::new(format!("stub ssh: {e}")))?;
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&ssh)
            .map_err(|e| Fail::new(format!("stat ssh: {e}")))?
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&ssh, perms).map_err(|e| Fail::new(format!("chmod ssh: {e}")))?;
    }

    let src = dir.join("staged.swu");
    let payload: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&src, &payload).map_err(|e| Fail::new(format!("write artifact: {e}")))?;
    let remote = dir.join("landed.swu");

    let put = Put {
        host: "root@192.168.7.2".into(),
        src: src.clone(),
        dst: remote.display().to_string(),
        tries: 3,
    };
    let rc = put.run(&Tools::new(Some(tools)), true);
    check!(rc == 0, "ssh put exited with status {rc}");
    let sent = std::fs::metadata(&remote)
        .map_err(|e| Fail::new(format!("stat landed artifact: {e}")))?
        .len();
    check!(
        sent == payload.len() as u64,
        "the SSH transfer moved {sent} bytes, want {}",
        payload.len()
    );
    let landed = std::fs::read(&remote).map_err(|e| Fail::new(format!("landed artifact: {e}")))?;
    check!(
        landed == payload,
        "the delivered artifact differs from the source"
    );
    check!(
        !dir.join("landed.swu.part").exists(),
        "the partial file was left behind"
    );

    let log_text = std::fs::read_to_string(&log).unwrap_or_default();
    check!(
        log_text.contains("ssh -y -y "),
        "the transfer was not the SSH path: {log_text:?}"
    );
    check!(
        log_text.contains("cat > '"),
        "the stream-that-stages path was not used: {log_text:?}"
    );
    check!(
        log_text.contains("wc -c"),
        "the far-side byte count was not checked: {log_text:?}"
    );
    check!(
        !log_text.contains("8080") && !log_text.to_lowercase().contains("curl"),
        "an HTTP/`data-server` transfer appeared: {log_text:?}"
    );
    // Recorded only as an observation of a non-bus side effect.
    dev.record("rt:d15-path", "ssh dbc_put");
    Ok(())
}

// ---------------------------------------------------------------- registration

/// End-to-end OTA round-trip integration scenario (it
/// re-runs the integrated OTA group across `update` × `pm` × `vehicle`).
pub static SCENARIOS: &[Scenario] = &[Scenario {
    id: "ota-full-roundtrip",
    title: "integrated OTA round-trip: publish -> fetch -> verify -> stage -> pm reboot + vehicle handoff (+ SSH)",
    layer: Layer::H2,
    hw: Hw::N,
    corpus: true,
    settings_toml: || String::new(),
    run: ota_full_roundtrip,
}];
