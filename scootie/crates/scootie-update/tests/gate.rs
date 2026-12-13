//! The commit gate's durable behaviour.
//!
//! Every test drives the shipped [`scootie_update::Service`] against the **real
//! `scootie-broker`**; only the hardware seam is scripted — the durable install
//! record and the gate's probes behind the same [`UpdateTransport`] the binary
//! implements by reading s6, the bus and `/proc`. Nothing about the gate is
//! mocked.
//!
//! The test names are the acceptance list.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use scootie_bus::state_keys_capnp::StateKey;
use scootie_harness::broker_proc::{broker_binary, BrokerProc};
use scootie_harness::{default_base_dir, unique_run_dir};
use scootie_update::commitgate::Store;
use scootie_update::config::{Component, ServiceConfig};
use scootie_update::device::{
    DeviceError, ProbeResult, ReleaseIndex, UpdateObservation, UpdatePhase, UpdateState,
    UpdateTransport,
};
use scootie_update::gate;
use scootie_update::swupdate::SourceKind;
use scootie_update::Service;

const COMMITTED: &str = "release-1.2.3";
const PENDING: &str = "release-1.2.4";
const DEADLINE_MS: u64 = 60_000;
const TICKS_TO_DEADLINE: usize = (DEADLINE_MS / gate::TICK_MS) as usize;

// --------------------------------------------------------------- the script

/// The scripted system: the install record, the boot identity and the probe
/// answers.
#[derive(Default)]
struct Model {
    committed: String,
    pending: Option<String>,
    running: String,
    boot_id: String,
    probes: BTreeMap<String, bool>,
    commits: Vec<String>,
    rollbacks: usize,
    /// The scripted probe read itself fails (not a probe result: a broken seam).
    probe_error: bool,
    /// Fail `update_state` / `observe_install` from this 1-based call onwards.
    state_fail_from: Option<usize>,
    observe_fail_from: Option<usize>,
    state_calls: usize,
    observe_calls: usize,
    boot_error: bool,
    rollback_error: bool,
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

struct Scripted {
    model: Rc<RefCell<Model>>,
}

impl Scripted {
    fn new(model: &Rc<RefCell<Model>>) -> Scripted {
        Scripted {
            model: Rc::clone(model),
        }
    }
}

impl UpdateTransport for Scripted {
    fn release_index(&mut self) -> Result<ReleaseIndex, DeviceError> {
        Ok(ReleaseIndex::default())
    }
    fn local_file_size(&mut self, _path: &str) -> Result<Option<u64>, DeviceError> {
        Ok(None)
    }
    fn download_open(&mut self, _u: &str, _d: &str, _r: u64) -> Result<u64, DeviceError> {
        unreachable!("no download in the gate tests")
    }
    fn download_step(&mut self, _u: &str, _m: u64) -> Result<(u64, bool), DeviceError> {
        unreachable!("no download in the gate tests")
    }
    fn verify_sha256(&mut self, _p: &str, _e: &str) -> Result<(), DeviceError> {
        Ok(())
    }
    fn install(&mut self, _artifact: &str, _source: SourceKind) -> Result<(), DeviceError> {
        unreachable!("the gate tests start after the install")
    }
    fn running_version(&mut self) -> Result<String, DeviceError> {
        Ok(self.model.borrow().running.clone())
    }
    fn update_state(&mut self) -> Result<UpdateState, DeviceError> {
        {
            let mut model = self.model.borrow_mut();
            model.state_calls += 1;
            if model
                .state_fail_from
                .is_some_and(|n| model.state_calls >= n)
            {
                return Err(DeviceError::Missing("scripted state".into()));
            }
        }
        // The production snapshot reads the record once and then os-release.
        let observation = self.observe_install()?;
        Ok(UpdateState::from_observation(
            &observation,
            &self.running_version()?,
        ))
    }
    fn observe_install(&mut self) -> Result<UpdateObservation, DeviceError> {
        let mut model = self.model.borrow_mut();
        model.observe_calls += 1;
        if model
            .observe_fail_from
            .is_some_and(|n| model.observe_calls >= n)
        {
            return Err(DeviceError::Missing("scripted observation".into()));
        }
        Ok(model.observation())
    }
    fn commit(&mut self, version: &str) -> Result<(), DeviceError> {
        let mut model = self.model.borrow_mut();
        model.commits.push(version.to_string());
        if let Some(pending) = model.pending.take() {
            model.committed = pending;
        }
        Ok(())
    }
    fn rollback(&mut self) -> Result<(), DeviceError> {
        let mut model = self.model.borrow_mut();
        model.rollbacks += 1;
        if model.rollback_error {
            return Err(DeviceError::InstallFailed("scripted rollback".into()));
        }
        Ok(())
    }
    fn read_boot_id(&mut self) -> Result<String, DeviceError> {
        let model = self.model.borrow();
        if model.boot_error {
            return Err(DeviceError::Missing("scripted boot id".into()));
        }
        Ok(model.boot_id.clone())
    }
    fn boot_up_to_date(&mut self) -> Result<bool, DeviceError> {
        Ok(true)
    }
    fn boot_write(&mut self) -> Result<(), DeviceError> {
        unreachable!("no boot write in the gate tests")
    }
    fn probe_gate(&mut self, _cfg: &ServiceConfig) -> Result<Vec<ProbeResult>, DeviceError> {
        let model = self.model.borrow();
        if model.probe_error {
            return Err(DeviceError::Missing("scripted probe seam".into()));
        }
        Ok(gate::probe_set(|name| !model.failing(name)))
    }
}

// ------------------------------------------------------------------ the rig

struct Rig {
    _broker: BrokerProc,
    client: scootie_bus::client::Client,
    dir: PathBuf,
}

impl Rig {
    fn new() -> Rig {
        let bin = broker_binary(None)
            .expect("scootie-broker not built\nrepro: cargo build -p scootie-bus");
        let dir = unique_run_dir(&default_base_dir());
        let mut broker = BrokerProc::start(&bin, &dir, "").expect("start broker");
        let client = broker
            .connect(Duration::from_secs(10))
            .expect("connect broker");
        Rig {
            _broker: broker,
            client,
            dir,
        }
    }

    fn store(&self) -> Store {
        store_in(&self.dir)
    }

    fn ota(&mut self, name: &str) -> Option<String> {
        let key = format!("{name}:mdb");
        self.client
            .state_get(StateKey::Ota)
            .ok()
            .and_then(|h| h.get(&key).map(text))
    }

    fn take_queue(&mut self, queue: &str) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(Some(payload)) = self.client.queue_receive(queue, 1) {
            out.push(String::from_utf8_lossy(&payload).into_owned());
        }
        out
    }

    fn marker(&self) -> scootie_update::commitgate::Marker {
        self.store()
            .load()
            .expect("marker decode")
            .expect("marker present")
    }
}

fn text(val: &scootie_bus::broker::Val) -> String {
    match val {
        scootie_bus::broker::Val::Text(t) => t.clone(),
        scootie_bus::broker::Val::Int(i) => i.to_string(),
        scootie_bus::broker::Val::Bool(b) => b.to_string(),
        scootie_bus::broker::Val::Absent => String::new(),
        scootie_bus::broker::Val::Float(f) => f.to_string(),
    }
}

/// A client whose peer is already gone: a private socket bound, connected to,
/// then dropped on the server side. No broker answers on it.
fn closed_bus(dir: &Path) -> scootie_bus::client::Client {
    let path = dir.join("dead");
    let _ = std::fs::remove_file(&path);
    let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind closed bus");
    let client = scootie_bus::client::Client::connect(&path).expect("connect closed bus");
    drop(listener.accept().expect("accept closed bus"));
    client
}

fn store_in(dir: &Path) -> Store {
    Store::at(
        dir.join("commit-gate-mdb.json"),
        dir.join("commit-gate-quarantine-mdb.json"),
    )
}

/// A gated MDB service: gate pinned on, floor 0 (the scripted probes judge the
/// floor), a 60 s window, and its decision record in the rig's scratch dir.
fn service(dir: &Path) -> Service {
    let mut svc = Service::new(ServiceConfig::new(Component::Mdb));
    svc.cfg.commit_gate = Some(true);
    svc.cfg.commit_gate_floor_ms = 0;
    svc.cfg.commit_gate_deadline_ms = DEADLINE_MS;
    svc.gate_store = store_in(dir);
    svc
}

/// Drive one 15 s tick of the gate.
fn tick(svc: &mut Service, rig: &mut Rig, model: &Rc<RefCell<Model>>, now_ms: u64) {
    let mut dev = Scripted::new(model);
    svc.advance_to(now_ms, &mut rig.client, &mut dev);
}

// -------------------------------------------------------------------- tests

/// A restart inside the window resumes the marker: `first_seen` is never
/// rewritten and `waiting` — hence the deadline — survives.
#[test]
fn gate_marker_survives_restart() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model
        .borrow_mut()
        .probes
        .insert(gate::PROBE_SERVICES.into(), false);

    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    tick(&mut svc, &mut rig, &model, gate::TICK_MS);
    tick(&mut svc, &mut rig, &model, 2 * gate::TICK_MS);

    let before = rig.marker();
    assert_eq!(before.first_seen_ms, 0);
    assert_eq!(before.waiting_ms, 2 * gate::TICK_MS);
    assert_eq!(before.verdict, "waiting");
    assert!(model.borrow().commits.is_empty());

    // Restart: a fresh process over the same durable marker and the same boot.
    let mut restarted = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        restarted.start(&mut rig.client, &mut dev);
    }
    let resumed = rig.marker();
    assert_eq!(resumed.first_seen_ms, before.first_seen_ms);
    assert_eq!(resumed.waiting_ms, before.waiting_ms);
    assert_eq!(
        rig.ota("commit-gate").as_deref(),
        Some("waiting"),
        "the restarted window is not waiting"
    );
    assert!(model.borrow().commits.is_empty());

    // Two more ticks reach the initial 60 s deadline. A reset deadline would
    // need four; the rollback is the proof it was preserved.
    tick(&mut restarted, &mut rig, &model, 3 * gate::TICK_MS);
    tick(&mut restarted, &mut rig, &model, 4 * gate::TICK_MS);
    assert_eq!(model.borrow().rollbacks, 1);
    assert_eq!(rig.ota("commit-gate").as_deref(), Some("rolled-back"));
}

/// The status the service seeds at startup must describe the durable record:
/// a boot into an image that still awaits its verdict is `pending-reboot`, not
/// `idle`. The gate's own probe requires exactly that, so seeding `idle` made
/// every window fail on its first evaluation and roll a healthy image back
/// (~20 min after the update, with no error published anywhere).
#[test]
fn startup_seeds_pending_reboot_while_a_commit_is_awaited() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model
        .borrow_mut()
        .probes
        .insert(gate::PROBE_SERVICES.into(), false);

    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }

    assert_eq!(
        rig.ota("status").as_deref(),
        Some("pending-reboot"),
        "a boot awaiting commit must not report idle"
    );
    assert_eq!(rig.ota("update-version").as_deref(), Some("1.2.4"));

    // And the gate's OTA probe therefore passes it: only the deliberately
    // failing service probe keeps the window waiting.
    tick(&mut svc, &mut rig, &model, gate::TICK_MS);
    assert_eq!(rig.marker().verdict, "waiting");
    assert!(model.borrow().rollbacks == 0);
}

/// The deadline counts component-up time: a long gap with the service not
/// running accrues one observed tick, not the whole wall-clock gap.
#[test]
fn gate_deadline_excludes_power_off_time() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model
        .borrow_mut()
        .probes
        .insert(gate::PROBE_POWER_MANAGER.into(), false);

    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    assert_eq!(rig.marker().waiting_ms, 0);

    // Ten minutes pass with the gate not evaluating (powered off / suspended).
    tick(&mut svc, &mut rig, &model, 10 * 60_000);
    assert_eq!(
        rig.marker().waiting_ms,
        gate::TICK_MS,
        "a powered-off gap counted against the deadline"
    );
    assert_eq!(model.borrow().rollbacks, 0);

    // Three evaluated ticks later the window does expire.
    for n in 1..=3 {
        tick(&mut svc, &mut rig, &model, 10 * 60_000 + n * gate::TICK_MS);
    }
    assert_eq!(model.borrow().rollbacks, 1);
    assert_eq!(rig.ota("commit-gate").as_deref(), Some("rolled-back"));
}

/// A commit is earned only for the artifact the window was opened for, running
/// as the pending release. A moved pending artifact is abandoned; a changed
/// running version is rolled back.
#[test]
fn gate_commit_requires_identity_match() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model
        .borrow_mut()
        .probes
        .insert(gate::PROBE_VEHICLE.into(), false);

    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    // The install record moves on under the gate: the artifact it now holds is
    // not the one this window judged.
    model.borrow_mut().pending = Some("release-1.2.5".to_string());
    model
        .borrow_mut()
        .probes
        .insert(gate::PROBE_VEHICLE.into(), true);
    tick(&mut svc, &mut rig, &model, gate::TICK_MS);

    assert!(
        model.borrow().commits.is_empty(),
        "the gate committed an artifact it did not judge: {:?}",
        model.borrow().commits
    );
    assert_eq!(rig.ota("commit-gate").as_deref(), Some("abandoned"));
    // The abandoned window is gone, but the record still holds an install that
    // has not rebooted into its slot: that is `pending-reboot`, not `idle`.
    assert_eq!(rig.ota("status").as_deref(), Some("pending-reboot"));
    assert!(
        rig.store().load().unwrap().is_none(),
        "the abandoned window kept its marker"
    );

    // A second window: the running rootfs changes before the probes pass.
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model
        .borrow_mut()
        .probes
        .insert(gate::PROBE_VEHICLE.into(), false);
    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    model.borrow_mut().running = "9.9.9".to_string();
    model
        .borrow_mut()
        .probes
        .insert(gate::PROBE_VEHICLE.into(), true);
    tick(&mut svc, &mut rig, &model, gate::TICK_MS);

    assert!(
        model.borrow().commits.is_empty(),
        "a changed running version was committed"
    );
    assert_eq!(model.borrow().rollbacks, 1);
    assert!(
        rig.ota("commit-gate-reason")
            .unwrap_or_default()
            .contains("running version changed"),
        "reason={:?}",
        rig.ota("commit-gate-reason")
    );
}

/// An artifact an earlier window rolled back is never committed again, even if
/// the install record still holds it and every probe now passes.
#[test]
fn gate_rollback_quarantine_prevents_reinstall() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model
        .borrow_mut()
        .probes
        .insert(gate::PROBE_VEHICLE.into(), false);

    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    for n in 1..=TICKS_TO_DEADLINE {
        tick(&mut svc, &mut rig, &model, n as u64 * gate::TICK_MS);
    }
    assert_eq!(model.borrow().rollbacks, 1);
    assert_eq!(
        rig.store().list().unwrap(),
        vec![PENDING.to_string()],
        "the rejected artifact was not quarantined"
    );

    // Same boot, the record still holds the artifact, every probe passes: the
    // gate must not turn the quarantine into a commit.
    model.borrow_mut().probes.clear();
    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    assert!(
        model.borrow().commits.is_empty(),
        "a quarantined artifact was committed: {:?}",
        model.borrow().commits
    );
    assert_eq!(
        rig.ota("error").as_deref(),
        Some("commit-gate-held"),
        "error={:?}",
        rig.ota("error")
    );
    assert_eq!(rig.store().list().unwrap(), vec![PENDING.to_string()]);
}

/// A rollback that never landed (the reboot came back on the rejected image) is
/// `rollback-stuck` and held: no second rollback, no reboot loop.
#[test]
fn gate_unlanded_rollback_is_stuck_not_looping() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model
        .borrow_mut()
        .probes
        .insert(gate::PROBE_VEHICLE.into(), false);

    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    for n in 1..=TICKS_TO_DEADLINE {
        tick(&mut svc, &mut rig, &model, n as u64 * gate::TICK_MS);
    }
    assert_eq!(model.borrow().rollbacks, 1);
    let reboots: Vec<String> = rig.take_queue("scooter:power");
    assert_eq!(reboots.iter().filter(|c| *c == "reboot").count(), 1);

    // The next boot comes back on the rejected image: the rollback did not land.
    model.borrow_mut().boot_id = "boot-b".to_string();
    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    // The held outcome still asks the transport to discard the stale
    // pending record; what it must not do is request another reboot.
    assert!(
        model.borrow().rollbacks >= 1,
        "the stuck window did not settle the stale pending record"
    );
    assert_eq!(
        rig.ota("error").as_deref(),
        Some("commit-gate-stuck"),
        "error={:?}",
        rig.ota("error")
    );
    assert_eq!(rig.ota("commit-gate").as_deref(), Some("rollback-stuck"));
    assert!(
        rig.take_queue("scooter:power").is_empty(),
        "a stuck window rebooted again"
    );
    assert!(
        rig.store().quarantined(PENDING).unwrap(),
        "the stuck artifact left quarantine"
    );
    assert!(
        rig.store().load().unwrap().is_none(),
        "the stuck window kept its marker"
    );
}

/// Debug probe (temporary): a window whose rollback landed is closed as
/// `rolled-back` on the next boot without another reboot.
#[test]
fn gate_reverted_window_closes() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model
        .borrow_mut()
        .probes
        .insert(gate::PROBE_BUS.into(), false);
    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    for n in 1..=TICKS_TO_DEADLINE {
        tick(&mut svc, &mut rig, &model, n as u64 * gate::TICK_MS);
    }
    assert_eq!(model.borrow().rollbacks, 1);
    assert_eq!(rig.ota("commit-gate").as_deref(), Some("rolled-back"));
    let reboots = rig.take_queue("scooter:power");
    assert_eq!(reboots.iter().filter(|c| *c == "reboot").count(), 1);
    assert!(rig.store().load().unwrap().is_some());

    model.borrow_mut().boot_id = "boot-c".into();
    model.borrow_mut().running = "1.2.3".into();
    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    assert_eq!(model.borrow().rollbacks, 2, "reverted path");
    assert_eq!(rig.ota("commit-gate").as_deref(), Some("rolled-back"));
    assert!(rig.store().load().unwrap().is_none());
    assert!(rig.take_queue("scooter:power").is_empty());
}

/// The kill switch: gating turned off while a window is open commits without a
/// health verdict (`disabled-runtime`), exactly once.
#[test]
fn gate_kill_switch_commits_without_a_verdict() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model
        .borrow_mut()
        .probes
        .insert(gate::PROBE_VEHICLE.into(), false);

    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    assert_eq!(rig.ota("commit-gate").as_deref(), Some("waiting"));

    svc.cfg.commit_gate = Some(false);
    tick(&mut svc, &mut rig, &model, gate::TICK_MS);
    assert_eq!(
        model.borrow().commits,
        vec!["1.2.4".to_string()],
        "the kill switch did not earn the commit"
    );
    assert_eq!(rig.ota("commit-gate").as_deref(), Some("disabled-runtime"));
    assert!(rig.store().load().unwrap().is_none());

    // A second tick commits nothing.
    tick(&mut svc, &mut rig, &model, 2 * gate::TICK_MS);
    assert_eq!(model.borrow().commits.len(), 1);
}

/// A probe seam that cannot answer holds the window (`commit-gate-held`) rather
/// than guessing either outcome.
#[test]
fn gate_holds_when_the_probes_cannot_be_read() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model.borrow_mut().probe_error = true;
    // The hold must survive the transport refusing the rollback too.
    model.borrow_mut().rollback_error = true;

    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    assert!(model.borrow().commits.is_empty(), "a blind gate committed");
    assert_eq!(rig.ota("error").as_deref(), Some("commit-gate-held"));
    assert!(
        rig.store().load().unwrap().is_none(),
        "a held window kept its marker"
    );
}

/// A rollback on the DBC closes the activation attempt through `dbcstate`: the
/// gate never writes that file itself.
#[test]
fn gate_rollback_clears_dbc_activation() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model {
        committed: COMMITTED.into(),
        pending: Some(PENDING.into()),
        running: "1.2.4".into(),
        boot_id: "boot-a".into(),
        ..Default::default()
    }));
    model
        .borrow_mut()
        .probes
        .insert(gate::PROBE_VEHICLE.into(), false);

    let attempt = rig.dir.join("dbc-activation-attempt");
    scootie_update::dbcstate::save(
        &attempt,
        &scootie_update::dbcstate::ActivationAttempt::new(PENDING, "boot-a"),
    )
    .unwrap();
    let mut svc = Service::new(ServiceConfig::new(Component::Dbc));
    svc.cfg.commit_gate = Some(true);
    svc.cfg.commit_gate_floor_ms = 0;
    svc.cfg.commit_gate_deadline_ms = DEADLINE_MS;
    svc.activation_attempt_path = attempt.clone();
    svc.gate_store = store_in(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
        for n in 1..=TICKS_TO_DEADLINE {
            svc.advance_to(n as u64 * gate::TICK_MS, &mut rig.client, &mut dev);
        }
    }
    assert_eq!(model.borrow().rollbacks, 1);
    assert_eq!(
        scootie_update::dbcstate::load(&attempt).unwrap(),
        None,
        "the gate rollback left the DBC activation attempt armed"
    );
}

/// A window that cannot record its marker holds instead of committing: without
/// the record the next boot could not tell an unlanded rollback from a fresh
/// attempt.
#[test]
fn gate_refuses_to_open_a_window_it_cannot_record() {
    let mut rig = Rig::new();
    // A read-only directory: loading the (absent) marker succeeds, writing it
    // cannot.
    let blocked = rig.dir.join("blocked-marker");
    std::fs::create_dir_all(&blocked).unwrap();
    let mut perms = std::fs::metadata(&blocked).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o555);
    std::fs::set_permissions(&blocked, perms).unwrap();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    let mut svc = service(&rig.dir);
    svc.gate_store = Store::at(
        blocked.join("commit-gate-mdb.json"),
        rig.dir.join("quarantine.json"),
    );
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    assert!(
        model.borrow().commits.is_empty(),
        "an unrecorded window committed"
    );
    assert_eq!(
        rig.ota("error").as_deref(),
        Some("commit-gate-held"),
        "message={:?}",
        rig.ota("error-message")
    );
    let mut perms = std::fs::metadata(&blocked).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    let _ = std::fs::set_permissions(&blocked, perms);
}

// ------------------------------------------------- failure-injection cases

/// A reboot inside the window (new boot ID, same artifact, same running rootfs)
/// is adopted and the window keeps waiting; the marker records the new boot.
#[test]
fn gate_reboot_mid_window_is_adopted() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model
        .borrow_mut()
        .probes
        .insert(gate::PROBE_SERVICES.into(), false);
    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
        assert!(svc.gate_window_open(), "the window is not open");
    }
    tick(&mut svc, &mut rig, &model, gate::TICK_MS);
    assert!(svc.gate_window_open());
    model.borrow_mut().boot_id = "boot-b".into();
    let mut restarted = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        restarted.start(&mut rig.client, &mut dev);
    }
    assert_eq!(rig.marker().boot_id, "boot-b");
    assert_eq!(rig.marker().boot_attempts, 2);
    assert_eq!(rig.marker().waiting_ms, gate::TICK_MS * 2);
    assert_eq!(rig.ota("commit-gate").as_deref(), Some("waiting"));
}

/// A marker for another artifact is discarded, and the ordinary recovery path
/// owns the commit again.
#[test]
fn gate_stale_marker_is_discarded() {
    let mut rig = Rig::new();
    let mut stale = scootie_update::commitgate::Marker {
        artifact: "release-1.2.0".into(),
        pending_version: "1.2.0".into(),
        boot_id: "boot-a".into(),
        verdict: "waiting".into(),
        ..Default::default()
    };
    stale.waiting_ms = 30_000;
    rig.store().save(&stale).unwrap();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    assert_eq!(model.borrow().commits, vec!["1.2.4".to_string()]);
    assert!(rig.store().load().unwrap().is_none());
}

/// A marker whose boot never rebooted (running is still the committed slot)
/// leaves the decision to the ordinary recovery path.
#[test]
fn gate_unarmed_marker_defers_to_recovery() {
    let mut rig = Rig::new();
    let marker = scootie_update::commitgate::Marker {
        artifact: PENDING.into(),
        pending_version: "1.2.4".into(),
        boot_id: "boot-a".into(),
        verdict: "waiting".into(),
        ..Default::default()
    };
    rig.store().save(&marker).unwrap();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.3")));
    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    assert!(model.borrow().commits.is_empty());
    assert_eq!(rig.ota("status").as_deref(), Some("pending-reboot"));
    assert!(rig.store().load().unwrap().is_none());
}

/// A fresh gate with nothing owed, or with the reboot still outstanding, defers
/// to the ordinary path: the gate is only for a commit that is earned.
#[test]
fn gate_defers_to_recovery_when_no_commit_is_owed() {
    // No pending artifact at all.
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model {
        committed: COMMITTED.into(),
        running: "1.2.3".into(),
        boot_id: "boot-a".into(),
        ..Default::default()
    }));
    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    assert!(model.borrow().commits.is_empty());
    assert_eq!(rig.ota("commit-gate").as_deref(), Some(""));

    // Pending, but the reboot has not happened yet.
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.3")));
    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    assert!(model.borrow().commits.is_empty());
    assert_eq!(rig.ota("status").as_deref(), Some("pending-reboot"));
}

/// A pre-quarantined artifact is never opened as a window, however the install
/// record presents it.
#[test]
fn gate_pre_quarantined_artifact_is_held_at_open() {
    let mut rig = Rig::new();
    rig.store().add_quarantine(PENDING).unwrap();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    assert!(model.borrow().commits.is_empty());
    assert_eq!(rig.ota("error").as_deref(), Some("commit-gate-held"));
}

/// Unreadable install state, boot identity and quarantine are honest holds or
/// rollbacks, never a commit and never a panic.
#[test]
fn gate_fails_closed_on_unreadable_seams() {
    // Boot ID unreadable at open.
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model.borrow_mut().boot_error = true;
    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    assert!(model.borrow().commits.is_empty());
    assert_eq!(rig.ota("error").as_deref(), Some("commit-gate-held"));

    // Observation unreadable at reconciliation.
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model.borrow_mut().observe_fail_from = Some(1);
    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    assert_eq!(rig.ota("error").as_deref(), Some("recovery-failed"));

    // The running version cannot be read while opening a window.
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model.borrow_mut().state_fail_from = Some(1);
    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    assert_eq!(rig.ota("error").as_deref(), Some("recovery-failed"));

    // A marker present, but the store cannot be observed or its boot read.
    for boot_error in [false, true] {
        let mut rig = Rig::new();
        rig.store()
            .save(&scootie_update::commitgate::Marker {
                artifact: PENDING.into(),
                pending_version: "1.2.4".into(),
                boot_id: "boot-a".into(),
                verdict: "waiting".into(),
                ..Default::default()
            })
            .unwrap();
        let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
        model.borrow_mut().observe_fail_from = Some(1);
        model.borrow_mut().boot_error = boot_error;
        // The observation fails before the boot ID is read in both branches.
        let mut svc = service(&rig.dir);
        {
            let mut dev = Scripted::new(&model);
            svc.start(&mut rig.client, &mut dev);
        }
        assert_eq!(rig.ota("error").as_deref(), Some("recovery-failed"));
    }

    // A marker present, observation fine, boot ID unreadable.
    let mut rig = Rig::new();
    rig.store()
        .save(&scootie_update::commitgate::Marker {
            artifact: PENDING.into(),
            pending_version: "1.2.4".into(),
            boot_id: "boot-a".into(),
            verdict: "waiting".into(),
            ..Default::default()
        })
        .unwrap();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model.borrow_mut().boot_error = true;
    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    assert_eq!(rig.ota("error").as_deref(), Some("recovery-failed"));
}

/// A window that loses its observation or running version while earning the
/// commit rolls back rather than committing blind.
#[test]
fn gate_commit_needs_a_live_observation_and_running_version() {
    // `observe_update` fails exactly at the commit re-observation.
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model
        .borrow_mut()
        .probes
        .insert(gate::PROBE_VEHICLE.into(), false);
    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    // Calls: reconcile=1; the commit's re-observation is 2.
    model.borrow_mut().observe_fail_from = Some(2);
    model.borrow_mut().probes.clear();
    tick(&mut svc, &mut rig, &model, gate::TICK_MS);
    assert!(model.borrow().commits.is_empty());
    assert_eq!(model.borrow().rollbacks, 1);

    // `update_state` fails at the commit.
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model
        .borrow_mut()
        .probes
        .insert(gate::PROBE_VEHICLE.into(), false);
    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    // Calls: open=1; the commit's is 2.
    model.borrow_mut().state_fail_from = Some(2);
    model.borrow_mut().probes.clear();
    tick(&mut svc, &mut rig, &model, gate::TICK_MS);
    assert!(model.borrow().commits.is_empty());
    assert_eq!(model.borrow().rollbacks, 1);
}

/// An unreadable quarantine is a hold, both at open and before a commit.
#[test]
fn gate_holds_when_the_quarantine_is_unreadable() {
    let mut rig = Rig::new();
    // A directory where the quarantine document must be: every read fails.
    std::fs::create_dir_all(rig.dir.join("commit-gate-quarantine-mdb.json")).unwrap();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    assert!(model.borrow().commits.is_empty());
    assert_eq!(rig.ota("error").as_deref(), Some("commit-gate-held"));

    // At commit time: the window opens fine, the quarantine breaks afterwards.
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model
        .borrow_mut()
        .probes
        .insert(gate::PROBE_VEHICLE.into(), false);
    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    std::fs::create_dir_all(rig.dir.join("commit-gate-quarantine-mdb.json")).unwrap();
    model.borrow_mut().probes.clear();
    tick(&mut svc, &mut rig, &model, gate::TICK_MS);
    assert!(model.borrow().commits.is_empty());
    assert_eq!(rig.ota("error").as_deref(), Some("commit-gate-held"));
}

/// A rollback the transport refuses holds the gate (`commit-gate-held`) with
/// the error detail and does not reboot into the unreverted trial slot.
#[test]
fn gate_rollback_survives_a_transport_refusal() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model
        .borrow_mut()
        .probes
        .insert(gate::PROBE_VEHICLE.into(), false);
    model.borrow_mut().rollback_error = true;
    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
        for n in 1..=TICKS_TO_DEADLINE {
            svc.advance_to(n as u64 * gate::TICK_MS, &mut rig.client, &mut dev);
        }
    }
    assert!(model.borrow().rollbacks >= 1);
    assert_eq!(rig.ota("error").as_deref(), Some("commit-gate-held"));
    assert!(
        rig.ota("error-message")
            .unwrap_or_default()
            .contains("scripted rollback"),
        "error-message={:?}",
        rig.ota("error-message")
    );
    assert!(
        rig.take_queue("scooter:power").is_empty(),
        "a failed rollback must not reboot into an unreverted trial slot"
    );
    assert!(rig.store().quarantined(PENDING).unwrap());
    assert!(rig.store().load().unwrap().is_none());
}

/// A rollback record that cannot be written is a hold, not a reboot.
#[test]
fn gate_hold_when_the_rollback_cannot_be_recorded() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model
        .borrow_mut()
        .probes
        .insert(gate::PROBE_VEHICLE.into(), false);
    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    // The window is open; take the storage away so the rollback cannot be
    // recorded.
    let blockers = rig.dir.join("blocked-marker");
    std::fs::create_dir_all(&blockers).unwrap();
    let mut perms = std::fs::metadata(&blockers).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o555);
    std::fs::set_permissions(&blockers, perms).unwrap();
    svc.gate_store = Store::at(
        blockers.join("commit-gate-mdb.json"),
        rig.dir.join("q.json"),
    );
    for n in 1..=TICKS_TO_DEADLINE {
        tick(&mut svc, &mut rig, &model, n as u64 * gate::TICK_MS);
    }
    assert!(model.borrow().commits.is_empty());
    assert_eq!(rig.ota("error").as_deref(), Some("commit-gate-held"));
    assert!(
        rig.take_queue("scooter:power").is_empty(),
        "a held window rebooted"
    );
    let mut perms = std::fs::metadata(&blockers).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    let _ = std::fs::set_permissions(&blockers, perms);
}

/// The gate's own storage failures are honest `recovery-failed` errors, never a
/// silent ordinary recovery.
#[test]
fn gate_marker_storage_failures_are_recovery_failed() {
    // Marker unreadable (a directory where the document belongs).
    let mut rig = Rig::new();
    std::fs::create_dir_all(rig.dir.join("commit-gate-mdb.json")).unwrap();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    assert_eq!(rig.ota("error").as_deref(), Some("recovery-failed"));

    // A marker present but the install state unreadable.
    let mut rig = Rig::new();
    rig.store()
        .save(&scootie_update::commitgate::Marker {
            artifact: PENDING.into(),
            pending_version: "1.2.4".into(),
            boot_id: "boot-a".into(),
            verdict: "waiting".into(),
            ..Default::default()
        })
        .unwrap();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model.borrow_mut().state_fail_from = Some(1);
    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    assert_eq!(rig.ota("error").as_deref(), Some("recovery-failed"));

    // A rebooted window whose adopted boot cannot be persisted.
    let mut rig = Rig::new();
    let sealed = rig.dir.join("sealed");
    std::fs::create_dir_all(&sealed).unwrap();
    let store = Store::at(sealed.join("commit-gate-mdb.json"), rig.dir.join("q.json"));
    store
        .save(&scootie_update::commitgate::Marker {
            artifact: PENDING.into(),
            pending_version: "1.2.4".into(),
            boot_id: "boot-a".into(),
            verdict: "waiting".into(),
            ..Default::default()
        })
        .unwrap();
    let mut perms = std::fs::metadata(&sealed).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o555);
    std::fs::set_permissions(&sealed, perms).unwrap();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model.borrow_mut().boot_id = "boot-b".into();
    let mut svc = service(&rig.dir);
    svc.gate_store = store;
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    assert_eq!(
        rig.ota("error").as_deref(),
        Some("recovery-failed"),
        "message={:?}",
        rig.ota("error-message")
    );
    let mut perms = std::fs::metadata(&sealed).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    let _ = std::fs::set_permissions(&sealed, perms);

    // A stale marker (another artifact) that cannot be cleared.
    let mut rig = Rig::new();
    let sealed = rig.dir.join("sealed-stale");
    std::fs::create_dir_all(&sealed).unwrap();
    let store = Store::at(sealed.join("commit-gate-mdb.json"), rig.dir.join("q.json"));
    store
        .save(&scootie_update::commitgate::Marker {
            artifact: "release-1.2.0".into(),
            pending_version: "1.2.0".into(),
            boot_id: "boot-a".into(),
            verdict: "waiting".into(),
            ..Default::default()
        })
        .unwrap();
    let mut perms = std::fs::metadata(&sealed).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o555);
    std::fs::set_permissions(&sealed, perms).unwrap();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    let mut svc = service(&rig.dir);
    svc.gate_store = store;
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    assert_eq!(rig.ota("error").as_deref(), Some("recovery-failed"));
    let mut perms = std::fs::metadata(&sealed).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    let _ = std::fs::set_permissions(&sealed, perms);

    // An unarmed marker that cannot be cleared.
    let mut rig = Rig::new();
    let sealed = rig.dir.join("sealed-clear");
    std::fs::create_dir_all(&sealed).unwrap();
    let store = Store::at(sealed.join("commit-gate-mdb.json"), rig.dir.join("q.json"));
    store
        .save(&scootie_update::commitgate::Marker {
            artifact: PENDING.into(),
            pending_version: "1.2.4".into(),
            boot_id: "boot-a".into(),
            verdict: "waiting".into(),
            ..Default::default()
        })
        .unwrap();
    let mut perms = std::fs::metadata(&sealed).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o555);
    std::fs::set_permissions(&sealed, perms).unwrap();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.3")));
    let mut svc = service(&rig.dir);
    svc.gate_store = store;
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    assert_eq!(rig.ota("error").as_deref(), Some("recovery-failed"));
    let mut perms = std::fs::metadata(&sealed).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    let _ = std::fs::set_permissions(&sealed, perms);
}

/// An advance before the next tick is due does nothing: the window is not
/// evaluated twice for the same 15 s.
#[test]
fn gate_tick_only_fires_when_due() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model
        .borrow_mut()
        .probes
        .insert(gate::PROBE_VEHICLE.into(), false);
    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    tick(&mut svc, &mut rig, &model, 0);
    assert_eq!(rig.marker().waiting_ms, 0);
}

/// A commit whose marker cannot be cleared is an honest recovery failure, not a
/// success: the next boot must still see the attempt.
#[test]
fn gate_commit_without_a_clearable_marker_fails_closed() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model
        .borrow_mut()
        .probes
        .insert(gate::PROBE_VEHICLE.into(), false);
    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    let blockers = rig.dir.join("sealed-clear");
    std::fs::create_dir_all(&blockers).unwrap();
    let blocked_store = Store::at(
        blockers.join("commit-gate-mdb.json"),
        rig.dir.join("q.json"),
    );
    // The open window's marker, copied where the commit will look for it.
    blocked_store.save(&rig.marker()).unwrap();
    let mut perms = std::fs::metadata(&blockers).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o555);
    std::fs::set_permissions(&blockers, perms).unwrap();
    svc.gate_store = blocked_store;

    model.borrow_mut().probes.clear();
    tick(&mut svc, &mut rig, &model, gate::TICK_MS);
    assert_eq!(model.borrow().commits, vec!["1.2.4".to_string()]);
    assert_eq!(rig.ota("error").as_deref(), Some("recovery-failed"));
    let mut perms = std::fs::metadata(&blockers).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    let _ = std::fs::set_permissions(&blockers, perms);
}

/// The bootloader-reverted outcome survives a transport rollback refusal, and a
/// marker that cannot be cleared is reported rather than silently forgotten.
#[test]
fn gate_reverted_window_reports_storage_failures() {
    let mut rig = Rig::new();
    let sealed = rig.dir.join("sealed-revert");
    std::fs::create_dir_all(&sealed).unwrap();
    let store = Store::at(sealed.join("commit-gate-mdb.json"), rig.dir.join("q.json"));
    store
        .save(&scootie_update::commitgate::Marker {
            artifact: PENDING.into(),
            pending_version: "1.2.4".into(),
            boot_id: "boot-a".into(),
            rollback_attempted: true,
            verdict: "rolled-back".into(),
            ..Default::default()
        })
        .unwrap();
    let mut perms = std::fs::metadata(&sealed).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o555);
    std::fs::set_permissions(&sealed, perms).unwrap();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.3")));
    model.borrow_mut().boot_id = "boot-b".into();
    model.borrow_mut().rollback_error = true;
    let mut svc = service(&rig.dir);
    svc.gate_store = store;
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    assert_eq!(model.borrow().rollbacks, 1);
    assert_eq!(rig.ota("error").as_deref(), Some("recovery-failed"));
    let mut perms = std::fs::metadata(&sealed).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    let _ = std::fs::set_permissions(&sealed, perms);
}

/// A dead bus during the reverted closeout is reported, and the decision is not
/// pretended to have been published.
#[test]
fn gate_reverted_window_reports_a_dead_bus() {
    let rig = Rig::new();
    rig.store()
        .save(&scootie_update::commitgate::Marker {
            artifact: PENDING.into(),
            pending_version: "1.2.4".into(),
            boot_id: "boot-a".into(),
            rollback_attempted: true,
            verdict: "rolled-back".into(),
            ..Default::default()
        })
        .unwrap();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.3")));
    model.borrow_mut().boot_id = "boot-b".into();
    let mut svc = service(&rig.dir);
    let mut dead = closed_bus(&rig.dir);
    let mut dev = Scripted::new(&model);
    svc.start(&mut dead, &mut dev);
    assert_eq!(
        svc.last_error().map(|(code, _)| code.as_str()),
        Some("recovery-failed")
    );
}

/// Verified commits and settled startups prune quarantined artifacts at or
/// below the running version on the same channel while preserving newer and
/// cross-channel entries.
#[test]
fn gate_commit_and_settled_startup_prune_stale_quarantine() {
    let mut rig = Rig::new();
    let store = rig.store();
    store.add_quarantine("scootie-mdb-v1.2.3.swu").unwrap();
    store.add_quarantine("scootie-mdb-v1.2.4.swu").unwrap();
    store.add_quarantine("scootie-mdb-v1.2.5.swu").unwrap();
    store
        .add_quarantine("scootie-mdb-nightly-20260101-a.swu")
        .unwrap();

    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    assert_eq!(model.borrow().commits, vec!["1.2.4".to_string()]);
    assert_eq!(
        store.list().unwrap(),
        vec![
            "scootie-mdb-v1.2.5.swu".to_string(),
            "scootie-mdb-nightly-20260101-a.swu".to_string(),
        ]
    );

    // On a later settled boot running v1.2.5, the v1.2.5 entry is pruned too,
    // while the other channel's entry survives.
    model.borrow_mut().running = "v1.2.5".to_string();
    let mut svc2 = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc2.start(&mut rig.client, &mut dev);
    }
    assert_eq!(
        store.list().unwrap(),
        vec!["scootie-mdb-nightly-20260101-a.swu".to_string()]
    );
}

/// While the MDB commit gate window is open, it holds a `suspend-only`
/// inhibitor (`commit-gate:mdb:suspend-only`) so `scootie-pm` does not
/// autosuspend the board before the 180 s uptime floor, and releases it as soon
/// as the window commits or rolls back.
#[test]
fn gate_holds_suspend_only_inhibitor_while_open_and_releases_on_verdict() {
    use scootie_update::bus::{inhibit_member, SET_POWER_INHIBITS};

    let member = inhibit_member(Component::Mdb, "commit-gate");
    assert_eq!(member, "commit-gate:mdb:suspend-only");

    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model
        .borrow_mut()
        .probes
        .insert(gate::PROBE_UPTIME.into(), false);

    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    assert!(svc.gate_window_open());
    assert!(
        rig.client.set_has(SET_POWER_INHIBITS, &member).unwrap(),
        "commit gate must hold suspend-only inhibitor while open"
    );

    // Passing probes commit and release the inhibitor.
    model.borrow_mut().probes.clear();
    tick(&mut svc, &mut rig, &model, gate::TICK_MS);
    assert!(!svc.gate_window_open());
    assert_eq!(model.borrow().commits, vec!["1.2.4".to_string()]);
    assert!(
        !rig.client.set_has(SET_POWER_INHIBITS, &member).unwrap(),
        "commit gate must release inhibitor after commit"
    );

    // Rollback also releases the inhibitor.
    let mut rig2 = Rig::new();
    let model2 = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model2
        .borrow_mut()
        .probes
        .insert(gate::PROBE_VEHICLE.into(), false);
    let mut svc2 = service(&rig2.dir);
    {
        let mut dev = Scripted::new(&model2);
        svc2.start(&mut rig2.client, &mut dev);
    }
    assert!(rig2.client.set_has(SET_POWER_INHIBITS, &member).unwrap());
    for n in 1..=TICKS_TO_DEADLINE {
        tick(&mut svc2, &mut rig2, &model2, n as u64 * gate::TICK_MS);
    }
    assert_eq!(model2.borrow().rollbacks, 1);
    assert!(
        !rig2.client.set_has(SET_POWER_INHIBITS, &member).unwrap(),
        "commit gate must release inhibitor on rollback"
    );
}

/// If `dev.commit()` already landed and only the post-commit bus publish fails,
/// `gate_commit()` must NOT roll back, quarantine, or reboot; once the bus
/// returns, `advance_work()` retries the bus closeout and publishes `committed`.
#[test]
fn gate_commit_bus_failure_after_commit_never_rolls_back_and_retries_closeout() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::pending_commit("1.2.4")));
    model
        .borrow_mut()
        .probes
        .insert(gate::PROBE_VEHICLE.into(), false);

    let mut svc = service(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }

    // Probes pass, but the bus is transiently disconnected when commit finishes.
    model.borrow_mut().probes.clear();
    let mut dead = closed_bus(&rig.dir);
    {
        let mut dev = Scripted::new(&model);
        svc.advance_to(gate::TICK_MS, &mut dead, &mut dev);
    }

    assert_eq!(model.borrow().commits, vec!["1.2.4".to_string()]);
    assert_eq!(
        model.borrow().rollbacks,
        0,
        "must NEVER roll back after dev.commit() already landed"
    );
    assert!(
        rig.store().list().unwrap().is_empty(),
        "already-committed artifact must NOT be quarantined"
    );
    assert!(
        rig.take_queue("scooter:power").is_empty(),
        "must NOT reboot after dev.commit() already landed"
    );

    // Bus reconnects: next advance completes the deferred closeout.
    tick(&mut svc, &mut rig, &model, gate::TICK_MS + 500);
    assert_eq!(rig.ota("status").as_deref(), Some("idle"));
    assert_eq!(rig.ota("commit-gate").as_deref(), Some("committed"));
    assert_eq!(rig.store().load().unwrap(), None);
}
