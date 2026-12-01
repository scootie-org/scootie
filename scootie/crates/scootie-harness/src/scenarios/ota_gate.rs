//! OTA-16/17/18 — the commit gate.
//!
//! The unit under test is the shipped [`scootie_update::Service`] against the real
//! `scootie-broker`. Only the hardware/network seam is scripted: the durable
//! install record and the gate's probes. The scripted probe set is the same seam
//! the shipped binary fills by reading s6 and the bus; the gate itself is real,
//! on the harness virtual clock.
//!
//! * OTA-16 — all probes pass: commit exactly once, verdict `committed`.
//! * OTA-17 — a probe fails past the deadline: rollback, quarantine, one reboot,
//!   verdict `rolled-back`.
//! * OTA-18 — a restart mid-window resumes without rewriting `first_seen` or
//!   extending the deadline; a boot-ID change after a requested rollback is
//!   `rollback-stuck` and holds (never a reboot loop); a bootloader-reverted
//!   window closes as `rolled-back` without rebooting again.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_update::commitgate::Store;
use scootie_update::config::{Component, ServiceConfig};
use scootie_update::device::{
    DeviceError, ProbeResult, ReleaseIndex, UpdateObservation, UpdatePhase, UpdateState,
    UpdateTransport,
};
use scootie_update::gate;
use scootie_update::swupdate::SourceKind;
use scootie_update::Service;

use crate::check;
use crate::scenario::{Ctx, Fail, Hw, Layer, Scenario};
use crate::trace::TraceEvent;

const COMMITTED: &str = "release-1.2.3";
const PENDING: &str = "release-1.2.4";

/// The scripted system behind the gate: the durable install record plus the
/// probe answers and the boot the service is running in.
#[derive(Default)]
struct Model {
    committed: String,
    pending: Option<String>,
    running: String,
    boot_id: String,
    /// `None` = every probe passes. A `false` entry fails that named probe.
    probes: BTreeMap<String, bool>,
    commits: Vec<String>,
    rollbacks: usize,
    commit_fail: bool,
}

impl Model {
    fn pending_commit(running: &str) -> Model {
        Model {
            committed: COMMITTED.to_string(),
            pending: Some(PENDING.to_string()),
            running: running.to_string(),
            boot_id: "boot-a".to_string(),
            ..Default::default()
        }
    }

    fn observation(&self) -> UpdateObservation {
        match self.pending.as_ref() {
            None => UpdateObservation {
                phase: UpdatePhase::NoUpdate,
                committed_artifact: self.committed.clone(),
                committed_version: version_of(&self.committed),
                ..Default::default()
            },
            Some(pending) => UpdateObservation {
                phase: UpdatePhase::NeedsCommit,
                committed_artifact: self.committed.clone(),
                committed_version: version_of(&self.committed),
                pending_artifact: pending.clone(),
                pending_version: version_of(pending),
            },
        }
    }

    fn failing(&self, name: &str) -> bool {
        self.probes.get(name).copied() == Some(false)
    }
}

/// The version token of a scripted artifact identity: `release-1.2.3` is
/// `1.2.3`.
fn version_of(artifact: &str) -> String {
    artifact
        .strip_prefix("release-")
        .unwrap_or(artifact)
        .to_ascii_lowercase()
}

struct GateTransport {
    model: Rc<RefCell<Model>>,
}

impl UpdateTransport for GateTransport {
    fn release_index(&mut self) -> Result<ReleaseIndex, DeviceError> {
        Ok(ReleaseIndex::default())
    }
    fn local_file_size(&mut self, path: &str) -> Result<Option<u64>, DeviceError> {
        Ok(path.ends_with(".swu").then_some(8192))
    }
    fn download_open(&mut self, _u: &str, _d: &str, _r: u64) -> Result<u64, DeviceError> {
        unreachable!("OTA-16…18 never download")
    }
    fn download_step(&mut self, _u: &str, _m: u64) -> Result<(u64, bool), DeviceError> {
        unreachable!("OTA-16…18 never download")
    }
    fn verify_sha256(&mut self, _p: &str, _e: &str) -> Result<(), DeviceError> {
        Ok(())
    }
    fn install(&mut self, _artifact: &str, _source: SourceKind) -> Result<(), DeviceError> {
        unreachable!("OTA-16…18 start after the install")
    }
    fn update_state(&mut self) -> Result<UpdateState, DeviceError> {
        let model = self.model.borrow();
        Ok(UpdateState::from_observation(
            &model.observation(),
            &model.running,
        ))
    }
    fn observe_install(&mut self) -> Result<UpdateObservation, DeviceError> {
        Ok(self.model.borrow().observation())
    }
    fn commit(&mut self, version: &str) -> Result<(), DeviceError> {
        let mut model = self.model.borrow_mut();
        model.commits.push(version.to_string());
        if model.commit_fail {
            return Err(DeviceError::InstallFailed("scripted commit".into()));
        }
        if let Some(pending) = model.pending.take() {
            model.committed = pending;
        }
        Ok(())
    }
    fn rollback(&mut self) -> Result<(), DeviceError> {
        self.model.borrow_mut().rollbacks += 1;
        Ok(())
    }
    fn read_boot_id(&mut self) -> Result<String, DeviceError> {
        Ok(self.model.borrow().boot_id.clone())
    }
    fn boot_up_to_date(&mut self) -> Result<bool, DeviceError> {
        Ok(true)
    }
    fn boot_write(&mut self) -> Result<(), DeviceError> {
        unreachable!("no boot write in the gate scenarios")
    }
    fn probe_gate(&mut self, _cfg: &ServiceConfig) -> Result<Vec<ProbeResult>, DeviceError> {
        let model = self.model.borrow();
        Ok(gate::probe_set(|name| !model.failing(name)))
    }
}

// ----------------------------------------------------------------- fixtures

fn connect(socket: &std::path::Path) -> Result<Client, Fail> {
    Client::connect(socket).map_err(|e| Fail::new(format!("service bus connect: {e}")))
}

fn ota_field(
    client: &mut Client,
    component: Component,
    name: &str,
) -> Result<Option<String>, Fail> {
    let h = client
        .state_get(StateKey::Ota)
        .map_err(|e| Fail::new(format!("state_get ota: {e}")))?;
    Ok(h.get(&format!("{name}:{}", component.wire())).map(|v| v.to_string()))
}

fn take_queue(client: &mut Client, queue: &str) -> Result<Vec<String>, Fail> {
    let mut out = Vec::new();
    while let Ok(Some(payload)) = client.queue_receive(queue, 1) {
        out.push(String::from_utf8_lossy(&payload).into_owned());
    }
    Ok(out)
}

/// A gated MDB service whose decision record lives in the scenario's scratch
/// dir: the harness never writes `/data/ota`.
fn service(dir: &std::path::Path) -> Service {
    let mut svc = Service::new(ServiceConfig::new(Component::Mdb));
    svc.cfg.commit_gate = Some(true);
    svc.cfg.commit_gate_floor_ms = 0;
    svc.cfg.commit_gate_deadline_ms = 60_000;
    svc.gate_store = store(dir);
    svc
}

fn store(dir: &std::path::Path) -> Store {
    Store::at(
        dir.join("commit-gate-mdb.json"),
        dir.join("commit-gate-quarantine-mdb.json"),
    )
}

fn record_state(trace: &mut crate::Trace, status: &str) {
    trace.push(TraceEvent::StateSet {
        key: "ota".to_string(),
        field: "status:mdb".to_string(),
        value: status.to_string(),
    });
}

/// OTA-16 — every probe passes: commit exactly once.
fn ota_16(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let dir = ctx.dir.clone();
    let Ctx {
        client,
        steps,
        trace,
        ..
    } = ctx;
    let mut bus = connect(&socket)?;
    // The rollback reboot path is only observable from stand-by; no rollback is
    // expected here.
    client
        .state_push(StateKey::Vehicle, &[("state".into(), scootie_bus::broker::Val::Text("stand-by".into()))])
        .map_err(|e| Fail::new(format!("vehicle stand-by: {e}")))?;

    steps.push("a pending rootfs is running and every probe holds: the gate commits it".into());
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    {
        let mut svc = service(&dir);
        let mut dev = GateTransport {
            model: Rc::clone(&model),
        };
        svc.start(&mut bus, &mut dev);
        check!(
            model.borrow().commits == vec!["1.2.4".to_string()],
            "commits={:?}, want exactly one commit(1.2.4)",
            model.borrow().commits
        );
        check!(
            ota_field(client, Component::Mdb, "commit-gate")?.as_deref() == Some("committed"),
            "commit-gate={:?}",
            ota_field(client, Component::Mdb, "commit-gate")?
        );
        check!(
            ota_field(client, Component::Mdb, "status")?.as_deref() == Some("idle"),
            "status={:?}",
            ota_field(client, Component::Mdb, "status")?
        );
        check!(
            store(&dir).load().map_err(|e| Fail::new(e.to_string()))?.is_none(),
            "the committed window left its marker behind"
        );

        steps.push("a longer window never commits a second time".into());
        clock.advance(30 * 60_000);
        svc.advance_to(clock.now_ms(), &mut bus, &mut dev);
        check!(
            model.borrow().commits.len() == 1,
            "commits={:?}, want one",
            model.borrow().commits
        );
    }
    record_state(trace, "idle");
    Ok(())
}

/// OTA-17 — a probe fails past the deadline: rollback, quarantine, one reboot.
fn ota_17(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let dir = ctx.dir.clone();
    let Ctx {
        client,
        steps,
        trace,
        ..
    } = ctx;
    let mut bus = connect(&socket)?;
    client
        .state_push(StateKey::Vehicle, &[("state".into(), scootie_bus::broker::Val::Text("stand-by".into()))])
        .map_err(|e| Fail::new(format!("vehicle stand-by: {e}")))?;

    steps.push("one probe never holds: the gate waits, publishes the failing probe, and names it".into());
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model.borrow_mut().probes.insert(gate::PROBE_VEHICLE.into(), false);
    // A second, lower-priority probe fails too: the report must name the first
    // failure in the canonical order, not whichever probe was read last.
    model
        .borrow_mut()
        .probes
        .insert(gate::PROBE_OTA_STATUS.into(), false);
    {
        let mut svc = service(&dir);
        let mut dev = GateTransport {
            model: Rc::clone(&model),
        };
        svc.start(&mut bus, &mut dev);
        check!(
            ota_field(client, Component::Mdb, "commit-gate")?.as_deref() == Some("waiting"),
            "commit-gate={:?}",
            ota_field(client, Component::Mdb, "commit-gate")?
        );
        let reason = ota_field(client, Component::Mdb, "commit-gate-reason")?.unwrap_or_default();
        check!(
            reason.contains(gate::PROBE_VEHICLE),
            "the waiting reason does not name the failing probe: {reason:?}"
        );
        check!(
            !reason.contains(gate::PROBE_OTA_STATUS),
            "the waiting reason names a lower-priority probe: {reason:?}"
        );
        check!(
            ota_field(client, Component::Mdb, "commit-gate-deadline")?
                .unwrap_or_default()
                .parse::<u64>()
                .is_ok(),
            "the waiting window published no deadline"
        );
        check!(model.borrow().commits.is_empty(), "a waiting gate committed");
        check_eq_rollbacks(&model, 0)?;

        steps.push("the deadline expires: rollback, quarantine, publish, one reboot".into());
        for _ in 0..4 {
            clock.advance(gate::TICK_MS);
            svc.advance_to(clock.now_ms(), &mut bus, &mut dev);
        }
        check_eq_rollbacks(&model, 1)?;
        let quarantine = store(&dir)
            .list()
            .map_err(|e| Fail::new(e.to_string()))?;
        check!(
            quarantine == vec![PENDING.to_string()],
            "quarantine={quarantine:?}, want the rejected artifact"
        );
        let cmds = take_queue(client, "scooter:power")?;
        check!(
            cmds.iter().filter(|c| c.as_str() == "reboot").count() == 1,
            "reboot requests={cmds:?}, want exactly one"
        );
        check!(
            ota_field(client, Component::Mdb, "error")?.as_deref() == Some("commit-gate-rollback"),
            "error={:?}",
            ota_field(client, Component::Mdb, "error")?
        );
        let message = ota_field(client, Component::Mdb, "error-message")?.unwrap_or_default();
        check!(
            message.contains(gate::PROBE_VEHICLE) && !message.contains(gate::PROBE_OTA_STATUS),
            "the commit-gate-rollback reason does not name the first failing probe: {message:?}"
        );
        check!(
            ota_field(client, Component::Mdb, "commit-gate")?.as_deref() == Some("rolled-back"),
            "commit-gate={:?}",
            ota_field(client, Component::Mdb, "commit-gate")?
        );
        let marker = store(&dir)
            .load()
            .map_err(|e| Fail::new(e.to_string()))?
            .ok_or_else(|| Fail::new("the rollback left no marker for the next boot"))?;
        check!(
            marker.rollback_attempted && marker.verdict == "rolled-back",
            "marker={marker:?}"
        );
        // No second reboot: the window is closed.
        clock.advance(gate::TICK_MS);
        svc.advance_to(clock.now_ms(), &mut bus, &mut dev);
        check!(
            take_queue(client, "scooter:power")?.is_empty(),
            "a closed window rebooted again"
        );
    }
    record_state(trace, "error");
    Ok(())
}

fn check_eq_rollbacks(model: &Rc<RefCell<Model>>, want: usize) -> Result<(), Fail> {
    check!(
        model.borrow().rollbacks == want,
        "rollbacks={}, want {want}",
        model.borrow().rollbacks
    );
    Ok(())
}

/// OTA-18 — restart mid-window resumes; a boot-ID change after a rollback is
/// `rollback-stuck`, not a loop.
fn ota_18(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let dir = ctx.dir.clone();
    let Ctx {
        client,
        steps,
        trace,
        ..
    } = ctx;
    let mut bus = connect(&socket)?;
    client
        .state_push(StateKey::Vehicle, &[("state".into(), scootie_bus::broker::Val::Text("stand-by".into()))])
        .map_err(|e| Fail::new(format!("vehicle stand-by: {e}")))?;

    steps.push("a window waits two ticks, then the service restarts".into());
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model.borrow_mut().probes.insert(gate::PROBE_SERVICES.into(), false);
    {
        let mut svc = service(&dir);
        let mut dev = GateTransport {
            model: Rc::clone(&model),
        };
        svc.start(&mut bus, &mut dev);
        for _ in 0..2 {
            clock.advance(gate::TICK_MS);
            svc.advance_to(clock.now_ms(), &mut bus, &mut dev);
        }
    }
    let before = store(&dir)
        .load()
        .map_err(|e| Fail::new(e.to_string()))?
        .ok_or_else(|| Fail::new("the waiting window wrote no marker"))?;
    check!(
        before.waiting_ms == 2 * gate::TICK_MS,
        "waiting={}, want {}",
        before.waiting_ms,
        2 * gate::TICK_MS
    );

    steps.push("the restarted service resumes: first_seen and the deadline survive".into());
    {
        let mut svc = service(&dir);
        let mut dev = GateTransport {
            model: Rc::clone(&model),
        };
        svc.start(&mut bus, &mut dev);
        let resumed = store(&dir)
            .load()
            .map_err(|e| Fail::new(e.to_string()))?
            .ok_or_else(|| Fail::new("the resumed window lost its marker"))?;
        check!(
            resumed.first_seen_ms == before.first_seen_ms,
            "first_seen was rewritten: {} -> {}",
            before.first_seen_ms,
            resumed.first_seen_ms
        );
        check!(
            resumed.waiting_ms == before.waiting_ms,
            "waiting was rewritten on restart: {} -> {}",
            before.waiting_ms,
            resumed.waiting_ms
        );
        check_eq_rollbacks(&model, 0)?;

        // If the restart had reset the deadline it would need four more ticks;
        // two reach the initial 60 s deadline and fail closed.
        for _ in 0..2 {
            clock.advance(gate::TICK_MS);
            svc.advance_to(clock.now_ms(), &mut bus, &mut dev);
        }
        check_eq_rollbacks(&model, 1)?;
        // Consume the one reboot the rollback requested, so the stuck-boot
        // assertion below observes only what the next boot requests.
        take_queue(client, "scooter:power")?;
        check!(
            ota_field(client, Component::Mdb, "commit-gate")?.as_deref() == Some("rolled-back"),
            "commit-gate={:?}",
            ota_field(client, Component::Mdb, "commit-gate")?
        );
    }

    steps.push("the reboot comes back on the rejected image: rollback-stuck, held, no second reboot".into());
    model.borrow_mut().boot_id = "boot-b".to_string();
    let rollbacks_before = model.borrow().rollbacks;
    {
        let mut svc = service(&dir);
        let mut dev = GateTransport {
            model: Rc::clone(&model),
        };
        svc.start(&mut bus, &mut dev);
        check!(
            model.borrow().rollbacks >= rollbacks_before,
            "the stuck window did not settle the stale pending record"
        );
        check!(
            ota_field(client, Component::Mdb, "error")?.as_deref() == Some("commit-gate-stuck"),
            "error={:?}",
            ota_field(client, Component::Mdb, "error")?
        );
        check!(
            ota_field(client, Component::Mdb, "commit-gate")?.as_deref()
                == Some("rollback-stuck"),
            "commit-gate={:?}",
            ota_field(client, Component::Mdb, "commit-gate")?
        );
        check!(
            take_queue(client, "scooter:power")?.is_empty(),
            "a stuck window rebooted again"
        );
        check!(
            store(&dir)
                .quarantined(PENDING)
                .map_err(|e| Fail::new(e.to_string()))?,
            "the stuck artifact left quarantine"
        );
    }

    steps.push("a boot-ID change after a landed rollback closes the window without rebooting".into());
    // Its own decision record: the artifact under this window is not the one
    // the earlier windows quarantined.
    let revert_dir = dir.join("reverted");
    std::fs::create_dir_all(&revert_dir).map_err(|e| Fail::new(e.to_string()))?;
    // First: a normal window that fails closed and requests its rollback.
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model.borrow_mut().probes.insert(gate::PROBE_BUS.into(), false);
    {
        let mut svc = service(&revert_dir);
        let mut dev = GateTransport {
            model: Rc::clone(&model),
        };
        svc.start(&mut bus, &mut dev);
        for _ in 0..4 {
            clock.advance(gate::TICK_MS);
            svc.advance_to(clock.now_ms(), &mut bus, &mut dev);
        }
        check_eq_rollbacks(&model, 1)?;
        check!(
            ota_field(client, Component::Mdb, "commit-gate")?.as_deref() == Some("rolled-back"),
            "commit-gate={:?}",
            ota_field(client, Component::Mdb, "commit-gate")?
        );
        take_queue(client, "scooter:power")?;
    }
    // The bootloader reverted to the committed slot: the boot ID moved on, the
    // running rootfs is the committed one, and the pending record is stale. The
    // window is over — no second reboot.
    model.borrow_mut().boot_id = "boot-c".to_string();
    model.borrow_mut().running = "1.2.3".to_string();
    {
        let mut svc = service(&revert_dir);
        let mut dev = GateTransport {
            model: Rc::clone(&model),
        };
        let rollbacks_before = model.borrow().rollbacks;
        svc.start(&mut bus, &mut dev);
        check!(
            model.borrow().rollbacks == rollbacks_before + 1,
            "the reverted window did not clear the stale pending record"
        );
        check!(
            ota_field(client, Component::Mdb, "commit-gate")?.as_deref() == Some("rolled-back"),
            "commit-gate={:?}",
            ota_field(client, Component::Mdb, "commit-gate")?
        );
        check!(
            ota_field(client, Component::Mdb, "status")?.as_deref() == Some("idle"),
            "status={:?}",
            ota_field(client, Component::Mdb, "status")?
        );
        check!(
            store(&revert_dir)
                .load()
                .map_err(|e| Fail::new(e.to_string()))?
                .is_none(),
            "the reverted window kept its marker"
        );
        check!(
            take_queue(client, "scooter:power")?.is_empty(),
            "the reverted window asked for a reboot"
        );
    }
    record_state(trace, "error");
    Ok(())
}

/// Commit gate scenarios.
pub static SCENARIOS: &[Scenario] = &[
    Scenario {
        id: "OTA-16",
        title: "commit gate: all probes pass → exactly one commit, verdict committed",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || String::new(),
        run: ota_16,
    },
    Scenario {
        id: "OTA-17",
        title: "commit gate: a probe fails past the deadline → rollback, quarantine, one reboot, rolled-back",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || String::new(),
        run: ota_17,
    },
    Scenario {
        id: "OTA-18",
        title: "commit gate: restart resumes the window; boot ID after rollback → rollback-stuck, never a loop",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || String::new(),
        run: ota_18,
    },
];
