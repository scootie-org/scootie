//! The boot-region update's fail-closed guard order.
//!
//! Every test drives the shipped [`scootie_update::Service`] against the **real
//! `scootie-broker`**; only the hardware seam is scripted — the rootfs state,
//! the packaged asset identity, the region comparison/write and pm's
//! acknowledgement behind the same [`UpdateTransport`] the binary implements
//! by reading the install record, the boot assets and the eMMC.
//!
//! The test names are the acceptance list.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use scootie_bus::broker::Val;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_harness::broker_proc::{broker_binary, BrokerProc};
use scootie_harness::{default_base_dir, unique_run_dir};
use scootie_update::boot;
use scootie_update::bus::{inhibit_member, SET_POWER_INHIBITS};
use scootie_update::commitgate::{Marker, Store as GateStore};
use scootie_update::config::{Component, ServiceConfig};
use scootie_update::device::{
    DeviceError, ReleaseIndex, UpdateObservation, UpdatePhase, UpdateState, UpdateTransport,
};
use scootie_update::service;
use scootie_update::swupdate::SourceKind;
use scootie_update::Service;

const BOOT_ID: &str = "boot-a";
const ARTIFACT: &str = "release-1.2.3";

// --------------------------------------------------------------- the script

/// The scripted system: the install record's rootfs state, the packaged boot
/// asset and the region writer. Nothing here is a mock of service logic.
struct Model {
    phase: UpdatePhase,
    pending_artifact: String,
    pending_version: String,
    boot_id: String,
    /// `None` = this image carries no boot-asset bundle.
    identity: Option<String>,
    up_to_date: bool,
    write_error: bool,
    /// Fail the packaged-asset verification / the region comparison.
    identity_error: bool,
    uptodate_error: bool,
    observation_error: bool,
    state_error: bool,
    boot_id_error: bool,
    writes: usize,
}

impl Model {
    fn settled() -> Model {
        Model {
            phase: UpdatePhase::NoUpdate,
            pending_artifact: String::new(),
            pending_version: String::new(),
            boot_id: BOOT_ID.to_string(),
            identity: Some("ab".repeat(32)),
            up_to_date: false,
            write_error: false,
            identity_error: false,
            uptodate_error: false,
            observation_error: false,
            state_error: false,
            boot_id_error: false,
            writes: 0,
        }
    }

    fn observation(&self) -> UpdateObservation {
        UpdateObservation {
            phase: self.phase,
            committed_artifact: ARTIFACT.to_string(),
            committed_version: "1.2.3".to_string(),
            pending_artifact: self.pending_artifact.clone(),
            pending_version: self.pending_version.clone(),
        }
    }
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
        unreachable!("no download in the boot tests")
    }
    fn download_step(&mut self, _u: &str, _m: u64) -> Result<(u64, bool), DeviceError> {
        unreachable!("no download in the boot tests")
    }
    fn verify_sha256(&mut self, _p: &str, _e: &str) -> Result<(), DeviceError> {
        Ok(())
    }
    fn install(&mut self, _artifact: &str, _source: SourceKind) -> Result<(), DeviceError> {
        unreachable!("the boot tests start after the rootfs install")
    }
    fn update_state(&mut self) -> Result<UpdateState, DeviceError> {
        let model = self.model.borrow();
        if model.state_error || model.observation_error {
            return Err(DeviceError::Missing("scripted install state".into()));
        }
        Ok(UpdateState::from_observation(&model.observation(), "1.2.3"))
    }
    fn observe_install(&mut self) -> Result<UpdateObservation, DeviceError> {
        let model = self.model.borrow();
        if model.observation_error {
            return Err(DeviceError::Missing("scripted install observation".into()));
        }
        Ok(model.observation())
    }
    fn commit(&mut self, _version: &str) -> Result<(), DeviceError> {
        Ok(())
    }
    fn rollback(&mut self) -> Result<(), DeviceError> {
        Ok(())
    }
    fn read_boot_id(&mut self) -> Result<String, DeviceError> {
        let model = self.model.borrow();
        if model.boot_id_error {
            return Err(DeviceError::Missing("scripted boot id".into()));
        }
        Ok(model.boot_id.clone())
    }
    fn boot_up_to_date(&mut self) -> Result<bool, DeviceError> {
        let model = self.model.borrow();
        if model.uptodate_error {
            return Err(DeviceError::BootWrite("scripted region read".into()));
        }
        Ok(model.up_to_date)
    }
    fn boot_asset_identity(&mut self) -> Result<Option<String>, DeviceError> {
        let model = self.model.borrow();
        if model.identity_error {
            return Err(DeviceError::Missing("scripted asset bundle".into()));
        }
        Ok(model.identity.clone())
    }
    fn boot_write(&mut self) -> Result<(), DeviceError> {
        let mut model = self.model.borrow_mut();
        model.writes += 1;
        if model.write_error {
            return Err(DeviceError::BootWrite("scripted region fault".into()));
        }
        model.up_to_date = true;
        Ok(())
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
        let mut client = broker
            .connect(Duration::from_secs(10))
            .expect("connect broker");
        client
            .state_push(
                StateKey::Vehicle,
                &[("state".into(), Val::Text("parked".into()))],
            )
            .expect("parked vehicle");
        Rig {
            _broker: broker,
            client,
            dir,
        }
    }

    /// A boot-updating MDB service with the gate pinned off (this fixture's own
    /// guard is what is under test) and both durable records in scratch space.
    fn service(&self) -> Service {
        self.service_for(Component::Mdb)
    }

    fn service_for(&self, component: Component) -> Service {
        let wire = component.wire();
        let mut svc = Service::new(ServiceConfig::new(component));
        svc.cfg.boot_update = true;
        svc.cfg.commit_gate = Some(false);
        svc.cfg.check_interval_ms = 0;
        svc.gate_store = GateStore::at(
            self.dir.join(format!("commit-gate-{wire}.json")),
            self.dir.join(format!("commit-gate-quarantine-{wire}.json")),
        );
        svc.boot_store = boot::Store::at(self.dir.join(format!("boot-attempt-{wire}.json")));
        svc
    }

    /// A client whose peer has already gone away: no broker answers on it.
    fn closed_bus(&self) -> scootie_bus::client::Client {
        let path = self.dir.join("dead");
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind closed bus");
        let client = scootie_bus::client::Client::connect(&path).expect("connect closed bus");
        drop(listener.accept().expect("accept closed bus"));
        client
    }

    fn ota(&mut self, name: &str) -> Option<String> {
        self.ota_component(Component::Mdb, name)
    }

    fn ota_component(&mut self, component: Component, name: &str) -> Option<String> {
        let key = format!("{name}:{}", component.wire());
        self.client
            .state_get(StateKey::Ota)
            .ok()
            .and_then(|h| h.get(&key).map(text))
    }

    fn hold(&mut self) -> bool {
        let member = inhibit_member(Component::Mdb, "boot");
        self.client
            .set_has(SET_POWER_INHIBITS, &member)
            .expect("set_has")
    }

    /// The pm acknowledgement the service waits for: pm republishes the member
    /// it processed, using the producer's `power:inhibits` member string.
    fn ack_boot_block(&mut self, _now_ms: u64) {
        let member = inhibit_member(Component::Mdb, "boot");
        self.client
            .state_push(
                StateKey::PowerManager,
                &[("state".to_string(), Val::Text("running".into()))],
            )
            .expect("power-manager state");
        self.client
            .state_push(
                StateKey::PowerManagerBusy,
                &[(member, Val::Text("block".into()))],
            )
            .expect("busy-services");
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

/// Bring a fresh service up and run two advances: the first arms the boot
/// attempt, the second is where an armed write would land.
fn start_and_advance(rig: &mut Rig, svc: &mut Service, model: &Rc<RefCell<Model>>, now_ms: u64) {
    let mut dev = Scripted::new(model);
    svc.start(&mut rig.client, &mut dev);
    svc.advance_to(now_ms, &mut rig.client, &mut dev);
    svc.advance_to(now_ms + 1_000, &mut rig.client, &mut dev);
}

// -------------------------------------------------------------------- tests

/// An unsettled rootfs — an armed or pending record — refuses the write: a
/// pending rootfs could reboot into an image we did not compare.
#[test]
fn boot_refuses_when_rootfs_unsettled() {
    for phase in [UpdatePhase::Inconsistent, UpdatePhase::NeedsCommit] {
        let mut rig = Rig::new();
        let model = Rc::new(RefCell::new(Model::settled()));
        {
            let mut model = model.borrow_mut();
            model.phase = phase;
            model.pending_artifact = ARTIFACT.to_string();
            model.pending_version = "1.2.4".to_string();
        }
        let mut svc = rig.service();
        // Everything else is satisfied: only the settled guard stands between
        // this model and a write.
        rig.ack_boot_block(1_000);
        let mut dev = Scripted::new(&model);
        svc.maybe_boot_update(&mut rig.client, &mut dev)
            .expect_err("an unsettled rootfs must refuse the boot update");

        assert_eq!(
            model.borrow().writes,
            0,
            "{phase:?}: the region was written"
        );
        assert_eq!(
            rig.ota("error").as_deref(),
            Some("install-failed"),
            "{phase:?}: no honest failure was published"
        );
        let message = rig.ota("error-message").unwrap_or_default();
        assert!(
            message.contains("not settled"),
            "{phase:?}: error message {message:?}"
        );
        assert!(!rig.hold(), "{phase:?}: the block was left held");
        assert_eq!(
            svc.boot_store.load().expect("attempt store"),
            None,
            "{phase:?}: an attempt was recorded before the guard passed"
        );
    }
}

/// The persistent block must be observed as *processed* by pm before the
/// region is touched; without it nothing is written and the hold is released.
#[test]
fn boot_requires_pm_block_ack_before_write() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::settled()));

    // pm is not running: the guard refuses.
    let mut denied = rig.service();
    start_and_advance(&mut rig, &mut denied, &model, 1_000);
    assert_eq!(model.borrow().writes, 0, "written without pm's ack");
    assert!(rig.hold(), "hold must remain while waiting for pm");
    denied.advance_to(
        service::BOOT_GUARD_TIMEOUT_MS + 1_000,
        &mut rig.client,
        &mut Scripted::new(&model),
    );
    assert!(
        !rig.hold(),
        "the block was left held after the guard failed"
    );
    assert_eq!(denied.boot_store.load().expect("attempt store"), None);
    // The MDB names its own requirement: pm must report the boot block as
    // processed. It never waits for the DBC, a different computer.
    let message = rig.ota("error-message").unwrap_or_default();
    assert!(message.contains("power-manager"), "{message}");
    assert!(!message.contains("DBC"), "{message}");

    // pm processes the block: the write is armed, and lands on the next
    // advance (so the held block is observable first).
    let mut allowed = rig.service();
    {
        let mut dev = Scripted::new(&model);
        allowed.start(&mut rig.client, &mut dev);
    }
    rig.ack_boot_block(2_000);
    {
        let mut dev = Scripted::new(&model);
        allowed.advance_to(2_000, &mut rig.client, &mut dev);
    }
    assert_eq!(
        model.borrow().writes,
        0,
        "the write did not wait an advance"
    );
    assert!(rig.hold(), "the block was not held across the write");
    {
        let mut dev = Scripted::new(&model);
        allowed.advance_to(3_000, &mut rig.client, &mut dev);
    }
    assert_eq!(model.borrow().writes, 1, "the write did not run once");
    assert!(!rig.hold(), "the block was left held after the write");
    let attempt = allowed
        .boot_store
        .load()
        .expect("attempt store")
        .expect("attempt recorded");
    assert!(attempt.written && !attempt.armed, "{attempt:?}");
}

/// A failed region write releases the hold, publishes the honest failure and
/// keeps the attempt armed so this boot never retries a partial write.
#[test]
fn boot_write_failure_releases_hold() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::settled()));
    model.borrow_mut().write_error = true;

    let mut svc = rig.service();
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    rig.ack_boot_block(2_000);
    {
        let mut dev = Scripted::new(&model);
        svc.advance_to(2_000, &mut rig.client, &mut dev);
        svc.advance_to(3_000, &mut rig.client, &mut dev);
    }

    assert_eq!(model.borrow().writes, 1);
    assert!(!rig.hold(), "the block was left held after a write failure");
    assert_eq!(rig.ota("error").as_deref(), Some("install-failed"));
    assert!(rig
        .ota("error-message")
        .unwrap_or_default()
        .contains("scripted region fault"));
    let attempt = svc
        .boot_store
        .load()
        .expect("attempt store")
        .expect("the armed attempt is kept");
    assert!(attempt.armed && !attempt.written, "{attempt:?}");

    // A retry in the same boot is refused.
    let mut retried = rig.service();
    start_and_advance(&mut rig, &mut retried, &model, 4_000);
    assert_eq!(model.borrow().writes, 1, "a partial write was retried");
}

/// A commit-gate rollback that names the boot attempt discards it: it is never
/// re-armed, and the discard is recorded so a restart agrees.
#[test]
fn boot_update_after_gate_rollback_does_not_rearm() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::settled()));
    let mut svc = rig.service();
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    rig.ack_boot_block(2_000);

    // The gate rolled back the rootfs this boot wrote for.
    svc.gate_store
        .save(&Marker {
            artifact: ARTIFACT.to_string(),
            pending_version: "1.2.3".to_string(),
            boot_id: BOOT_ID.to_string(),
            rollback_attempted: true,
            verdict: "rolled-back".to_string(),
            ..Default::default()
        })
        .expect("gate marker");
    svc.boot_store
        .save(&boot::Attempt {
            boot_id: BOOT_ID.to_string(),
            asset: "ab".repeat(32),
            artifact: ARTIFACT.to_string(),
            armed: true,
            written: true,
            discarded: false,
        })
        .expect("attempt marker");

    let mut dev = Scripted::new(&model);
    svc.maybe_boot_update(&mut rig.client, &mut dev)
        .expect("a discarded attempt is not an error");
    assert_eq!(
        model.borrow().writes,
        0,
        "the discarded attempt was re-armed"
    );
    let attempt = svc
        .boot_store
        .load()
        .expect("attempt store")
        .expect("attempt kept");
    assert!(
        attempt.discarded,
        "the discard was not recorded: {attempt:?}"
    );

    // A restart in the same boot still refuses.
    let mut restarted = rig.service();
    start_and_advance(&mut rig, &mut restarted, &model, 3_000);
    assert_eq!(model.borrow().writes, 0, "a restart re-armed the attempt");
}

/// An unreadable asset bundle, region or attempt record is an honest refusal:
/// never "up to date", never a write, never a held block.
#[test]
fn boot_fails_closed_on_an_unreadable_asset_or_region() {
    let mut rig = Rig::new();

    for (identity_error, uptodate_error, expected) in [
        (true, false, "verify boot assets"),
        (false, true, "compare boot region"),
    ] {
        let model = Rc::new(RefCell::new(Model::settled()));
        model.borrow_mut().identity_error = identity_error;
        model.borrow_mut().uptodate_error = uptodate_error;
        let mut svc = rig.service();
        rig.ack_boot_block(1_000);
        start_and_advance(&mut rig, &mut svc, &model, 1_000);

        assert_eq!(
            model.borrow().writes,
            0,
            "{expected}: the region was written"
        );
        assert_eq!(rig.ota("error").as_deref(), Some("install-failed"));
        let message = rig.ota("error-message").unwrap_or_default();
        assert!(
            message.contains(expected),
            "{expected}: message {message:?}"
        );
        assert!(!rig.hold(), "{expected}: the block was left held");
        assert_eq!(svc.boot_store.load().expect("attempt store"), None);
    }

    // A corrupt attempt record refuses before any region access.
    std::fs::write(rig.dir.join("boot-attempt-mdb.json"), b"{").expect("corrupt record");
    let model = Rc::new(RefCell::new(Model::settled()));
    let mut svc = rig.service();
    start_and_advance(&mut rig, &mut svc, &model, 1_000);
    assert_eq!(model.borrow().writes, 0);
    assert!(rig
        .ota("error-message")
        .unwrap_or_default()
        .contains("read boot attempt marker"));
    assert!(!rig.hold());
}

/// Every transport fault before the write is an honest refusal: no region
/// write, no held block, no attempt record.
#[test]
fn boot_refuses_transport_failures() {
    for case in 0..4 {
        let mut rig = Rig::new();
        let model = Rc::new(RefCell::new(Model::settled()));
        {
            let mut m = model.borrow_mut();
            match case {
                0 => m.observation_error = true,
                1 => m.state_error = true,
                2 => m.boot_id = "  ".to_string(),
                3 => m.boot_id_error = true,
                _ => unreachable!(),
            }
        }
        let mut svc = rig.service();
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
        rig.ack_boot_block(1_000);
        let mut dev = Scripted::new(&model);
        svc.advance_to(1_000, &mut rig.client, &mut dev);
        svc.advance_to(2_000, &mut rig.client, &mut dev);

        let expected = match case {
            0 | 1 => "check rootfs state",
            2 => "boot ID is empty",
            _ => "read boot ID",
        };
        assert_eq!(
            model.borrow().writes,
            0,
            "case {case}: the region was written"
        );
        assert!(!rig.hold(), "case {case}: the block was left held");
        assert_eq!(
            rig.ota("error").as_deref(),
            Some("install-failed"),
            "case {case}"
        );
        let message = rig.ota("error-message").unwrap_or_default();
        assert!(message.contains(expected), "case {case}: {message:?}");
        assert_eq!(
            svc.boot_store.load().expect("attempt store"),
            None,
            "case {case}"
        );
    }
}

/// An image with no bundled boot assets cannot honour the requested boot
/// update: it is a loud `boot-not-available` failure with an `ota:errors`
/// entry, not a silent skip. An already-current region remains a no-op.
#[test]
fn boot_without_assets_is_loud_and_an_update_is_a_no_op() {
    // No bundle: publish the failure, write nothing, hold nothing.
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::settled()));
    model.borrow_mut().identity = None;
    let mut svc = rig.service();
    start_and_advance(&mut rig, &mut svc, &model, 1_000);

    assert_eq!(model.borrow().writes, 0);
    assert!(!rig.hold(), "the block was held");
    assert_eq!(rig.ota("status").as_deref(), Some("error"));
    assert_eq!(rig.ota("error").as_deref(), Some("boot-not-available"));
    assert!(
        rig.ota("error-message")
            .unwrap_or_default()
            .contains("not available"),
        "message {:?}",
        rig.ota("error-message")
    );
    assert_eq!(svc.boot_store.load().expect("attempt store"), None);

    // Already current: no write, no error, nothing held.
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::settled()));
    model.borrow_mut().up_to_date = true;
    let mut svc = rig.service();
    start_and_advance(&mut rig, &mut svc, &model, 1_000);

    assert_eq!(model.borrow().writes, 0);
    assert!(!rig.hold(), "the block was held");
    assert!(
        rig.ota("error-message").unwrap_or_default().is_empty(),
        "an error was published"
    );
    assert_eq!(svc.boot_store.load().expect("attempt store"), None);
}

/// An attempt record that cannot be written aborts before the block is
/// acknowledged, and the held block is released.
#[test]
fn boot_refuses_when_the_attempt_cannot_be_recorded() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::settled()));
    let mut svc = rig.service();
    let blocked = rig.dir.join("read-only");
    std::fs::create_dir(&blocked).expect("read-only dir");
    let mut perms = std::fs::metadata(&blocked).expect("stat").permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o555);
    std::fs::set_permissions(&blocked, perms).expect("chmod");
    svc.boot_store = boot::Store::at(blocked.join("boot-attempt-mdb.json"));

    rig.ack_boot_block(1_000);
    start_and_advance(&mut rig, &mut svc, &model, 1_000);

    assert_eq!(model.borrow().writes, 0);
    assert!(!rig.hold(), "the block was left held");
    assert_eq!(rig.ota("error").as_deref(), Some("install-failed"));
    assert!(rig
        .ota("error-message")
        .unwrap_or_default()
        .contains("record boot attempt"));
}

/// A discarded record from an earlier boot is cleared, not carried forward.
#[test]
fn boot_forgets_a_discarded_attempt_from_an_earlier_boot() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::settled()));
    model.borrow_mut().up_to_date = true;
    let mut svc = rig.service();
    svc.boot_store
        .save(&boot::Attempt {
            boot_id: "boot-old".to_string(),
            asset: "ab".repeat(32),
            artifact: ARTIFACT.to_string(),
            armed: false,
            written: false,
            discarded: true,
        })
        .expect("seed attempt");
    let mut dev = Scripted::new(&model);
    svc.maybe_boot_update(&mut rig.client, &mut dev)
        .expect("an earlier boot's discard is not an error");
    assert_eq!(model.borrow().writes, 0);
    assert_eq!(
        svc.boot_store.load().expect("attempt store"),
        None,
        "the stale discard was kept"
    );
}

/// A quarantined artifact discards the attempt even when the gate marker was
/// already cleared.
#[test]
fn boot_discards_a_quarantined_artifact() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::settled()));
    let mut svc = rig.service();
    svc.gate_store
        .add_quarantine(ARTIFACT)
        .expect("quarantine artifact");
    svc.boot_store
        .save(&boot::Attempt {
            boot_id: BOOT_ID.to_string(),
            asset: "ab".repeat(32),
            artifact: ARTIFACT.to_string(),
            armed: true,
            written: true,
            discarded: false,
        })
        .expect("attempt marker");

    let mut dev = Scripted::new(&model);
    svc.maybe_boot_update(&mut rig.client, &mut dev)
        .expect("a quarantined attempt is not an error");
    assert_eq!(
        model.borrow().writes,
        0,
        "a quarantined attempt was re-armed"
    );
    let attempt = svc
        .boot_store
        .load()
        .expect("attempt store")
        .expect("attempt kept");
    assert!(
        attempt.discarded,
        "the discard was not recorded: {attempt:?}"
    );
}

/// A gate rollback names the artifact even when the boot ID differs (the
/// marker was written in the boot that rolled back): it still discards.
#[test]
fn boot_discards_the_artifact_a_gate_rollback_names() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::settled()));
    let mut svc = rig.service();
    svc.gate_store
        .save(&Marker {
            artifact: ARTIFACT.to_string(),
            pending_version: "1.2.3".to_string(),
            boot_id: "boot-rolled-back".to_string(),
            rollback_attempted: true,
            verdict: "rolled-back".to_string(),
            ..Default::default()
        })
        .expect("gate marker");
    svc.boot_store
        .save(&boot::Attempt {
            boot_id: BOOT_ID.to_string(),
            asset: "ab".repeat(32),
            artifact: ARTIFACT.to_string(),
            armed: true,
            written: true,
            discarded: false,
        })
        .expect("attempt marker");

    let mut dev = Scripted::new(&model);
    svc.maybe_boot_update(&mut rig.client, &mut dev)
        .expect("a rolled-back artifact is not an error");
    assert_eq!(model.borrow().writes, 0);
    let attempt = svc
        .boot_store
        .load()
        .expect("attempt store")
        .expect("attempt kept");
    assert!(attempt.discarded, "{attempt:?}");
}

/// The DBC lifecycle owns the DBC board: a boot write waits for it, and the
/// refusal is a guard error, not a published failure (nothing was attempted).
#[test]
fn boot_refuses_while_the_dbc_lifecycle_is_active() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::settled()));
    let mut svc = rig.service_for(Component::Dbc);
    rig.client
        .state_push(
            StateKey::Vehicle,
            &[("dbc-updating".to_string(), Val::Text("true".into()))],
        )
        .expect("vehicle state");
    rig.ack_boot_block(1_000);
    {
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
    }
    let mut dev = Scripted::new(&model);
    let err = svc
        .maybe_boot_update(&mut rig.client, &mut dev)
        .expect_err("the DBC lifecycle must hold the boot write");
    assert!(err.contains("DBC lifecycle"), "{err}");
    assert_eq!(model.borrow().writes, 0);
    assert!(!rig.hold(), "the block was left held");
    assert_eq!(svc.boot_store.load().expect("attempt store"), None);
}

/// A bus that cannot take the inhibitor is an honest refusal, not a write.
#[test]
fn boot_refuses_when_the_block_cannot_be_acquired() {
    let rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::settled()));
    let mut svc = rig.service();
    let mut dead = rig.closed_bus();
    let mut dev = Scripted::new(&model);

    let err = svc
        .maybe_boot_update(&mut dead, &mut dev)
        .expect_err("a dead bus cannot hold the block");
    assert!(err.contains("power block"), "{err}");
    assert_eq!(model.borrow().writes, 0);
    assert_eq!(svc.boot_store.load().expect("attempt store"), None);
}

/// A gate marker that cannot be read does not arm a discard by itself: the
/// boot ID guard still refuses the same-boot retry.
#[test]
fn boot_ignores_an_unreadable_gate_marker() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::settled()));
    let mut svc = rig.service();
    svc.boot_store
        .save(&boot::Attempt {
            boot_id: BOOT_ID.to_string(),
            asset: "ab".repeat(32),
            artifact: ARTIFACT.to_string(),
            armed: true,
            written: true,
            discarded: false,
        })
        .expect("attempt marker");
    std::fs::write(rig.dir.join("commit-gate-mdb.json"), b"{ not a marker").expect("corrupt");
    let mut dev = Scripted::new(&model);
    svc.maybe_boot_update(&mut rig.client, &mut dev)
        .expect("an unreadable gate marker is not a boot refusal");
    assert_eq!(model.borrow().writes, 0);
    let attempt = svc
        .boot_store
        .load()
        .expect("attempt store")
        .expect("attempt kept");
    assert!(
        !attempt.discarded,
        "a corrupt gate marker discarded the attempt"
    );
}

/// An attempt with no artifact identity cannot match the quarantine list; the
/// boot ID decision still applies.
#[test]
fn boot_ignores_an_attempt_without_an_artifact() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::settled()));
    model.borrow_mut().up_to_date = true;
    let mut svc = rig.service();
    svc.gate_store
        .add_quarantine(ARTIFACT)
        .expect("quarantine artifact");
    svc.boot_store
        .save(&boot::Attempt {
            boot_id: "boot-old".to_string(),
            asset: "ab".repeat(32),
            artifact: String::new(),
            armed: false,
            written: false,
            discarded: false,
        })
        .expect("attempt marker");
    let mut dev = Scripted::new(&model);
    svc.maybe_boot_update(&mut rig.client, &mut dev)
        .expect("an artifact-less attempt is not discarded by name");
    assert_eq!(model.borrow().writes, 0);
    let attempt = svc
        .boot_store
        .load()
        .expect("attempt store")
        .expect("attempt kept");
    assert!(!attempt.discarded, "{attempt:?}");
}

#[test]
fn startup_waits_for_pm_to_process_new_hold() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::settled()));
    let mut svc = rig.service();
    let mut dev = Scripted::new(&model);
    svc.start(&mut rig.client, &mut dev);
    svc.advance_to(100, &mut rig.client, &mut dev);
    svc.advance_to(200, &mut rig.client, &mut dev);
    assert!(rig.hold());
    assert_eq!(model.borrow().writes, 0);
    rig.ack_boot_block(300);
    svc.advance_to(300, &mut rig.client, &mut dev);
    assert_eq!(model.borrow().writes, 1);
}

#[test]
fn boot_defers_until_parked_and_aborts_if_drive_starts_after_arming() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::settled()));
    let mut svc = rig.service();
    let mut dev = Scripted::new(&model);
    rig.client
        .state_push(
            StateKey::Vehicle,
            &[("state".into(), Val::Text("driving".into()))],
        )
        .unwrap();
    svc.start(&mut rig.client, &mut dev);
    svc.advance_to(100, &mut rig.client, &mut dev);
    assert!(!rig.hold());
    rig.client
        .state_push(
            StateKey::Vehicle,
            &[("state".into(), Val::Text("parked".into()))],
        )
        .unwrap();
    svc.advance_to(200, &mut rig.client, &mut dev);
    assert!(rig.hold());
    rig.ack_boot_block(200);
    rig.client
        .state_push(
            StateKey::Vehicle,
            &[("state".into(), Val::Text("driving".into()))],
        )
        .unwrap();
    svc.advance_to(300, &mut rig.client, &mut dev);
    assert_eq!(model.borrow().writes, 0);
    assert!(!rig.hold());
}

#[test]
fn boot_rechecks_power_and_rootfs_before_write() {
    for remove_hold in [true, false] {
        let mut rig = Rig::new();
        let model = Rc::new(RefCell::new(Model::settled()));
        let mut svc = rig.service();
        let mut dev = Scripted::new(&model);
        svc.start(&mut rig.client, &mut dev);
        rig.ack_boot_block(100);
        svc.advance_to(100, &mut rig.client, &mut dev);
        if remove_hold {
            rig.client
                .set_remove(SET_POWER_INHIBITS, &inhibit_member(Component::Mdb, "boot"))
                .unwrap();
        } else {
            model.borrow_mut().phase = UpdatePhase::NeedsCommit;
        }
        svc.advance_to(
            if remove_hold { 11_000 } else { 200 },
            &mut rig.client,
            &mut dev,
        );
        assert_eq!(model.borrow().writes, 0);
        assert!(!rig.hold());
    }
}

fn ack_dbc_boot(rig: &mut Rig) {
    rig.client
        .state_push(
            StateKey::PowerManager,
            &[("state".into(), Val::Text("running".into()))],
        )
        .unwrap();
    rig.client
        .state_push(
            StateKey::PowerManagerBusy,
            &[(
                inhibit_member(Component::Dbc, "boot"),
                Val::Text("block".into()),
            )],
        )
        .unwrap();
}

#[test]
fn dbc_boot_waits_for_lifecycle_ack_and_completes_it_after_write() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::settled()));
    let mut svc = rig.service_for(Component::Dbc);
    let mut dev = Scripted::new(&model);
    svc.start(&mut rig.client, &mut dev);
    svc.advance_to(100, &mut rig.client, &mut dev);
    ack_dbc_boot(&mut rig);
    svc.advance_to(200, &mut rig.client, &mut dev);
    assert_eq!(
        rig.client.queue_receive("scooter:update", 1).unwrap(),
        Some(b"start-dbc".to_vec())
    );
    svc.advance_to(300, &mut rig.client, &mut dev);
    assert_eq!(model.borrow().writes, 0);
    rig.client
        .state_push(
            StateKey::Vehicle,
            &[("dbc-updating".into(), Val::Bool(true))],
        )
        .unwrap();
    svc.advance_to(400, &mut rig.client, &mut dev);
    assert_eq!(model.borrow().writes, 1);
    assert_eq!(
        rig.client.queue_receive("scooter:update", 1).unwrap(),
        Some(b"complete-dbc".to_vec())
    );
}

#[test]
fn dbc_boot_timeout_cleans_up_without_writing() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::settled()));
    let mut svc = rig.service_for(Component::Dbc);
    let mut dev = Scripted::new(&model);
    svc.start(&mut rig.client, &mut dev);
    svc.advance_to(100, &mut rig.client, &mut dev);
    ack_dbc_boot(&mut rig);
    svc.advance_to(200, &mut rig.client, &mut dev);
    svc.advance_to(
        service::BOOT_GUARD_TIMEOUT_MS + 100,
        &mut rig.client,
        &mut dev,
    );
    assert_eq!(model.borrow().writes, 0);
    assert_eq!(
        rig.client.queue_receive("scooter:update", 1).unwrap(),
        Some(b"start-dbc".to_vec())
    );
    assert_eq!(
        rig.client.queue_receive("scooter:update", 1).unwrap(),
        Some(b"complete-dbc".to_vec())
    );
    assert!(!rig
        .client
        .set_has(SET_POWER_INHIBITS, &inhibit_member(Component::Dbc, "boot"))
        .unwrap());
}

#[test]
fn dbc_poweroff_cancels_an_armed_boot_update() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::settled()));
    let mut svc = rig.service_for(Component::Dbc);
    let mut dev = Scripted::new(&model);
    svc.start(&mut rig.client, &mut dev);
    svc.advance_to(100, &mut rig.client, &mut dev);
    ack_dbc_boot(&mut rig);
    rig.client.queue_send("dbc:command", b"poweroff").unwrap();
    svc.advance_to(200, &mut rig.client, &mut dev);
    assert!(svc.dbc_poweroff_seen());
    assert_eq!(model.borrow().writes, 0);
    assert!(!rig
        .client
        .set_has(SET_POWER_INHIBITS, &inhibit_member(Component::Dbc, "boot"))
        .unwrap());
}

#[test]
fn stale_dbc_poweroff_before_start_is_drained_and_does_not_wedge() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::settled()));
    rig.client.queue_send("dbc:command", b"poweroff").unwrap();

    let mut svc = rig.service_for(Component::Dbc);
    let mut dev = Scripted::new(&model);
    svc.start(&mut rig.client, &mut dev);
    svc.advance_to(100, &mut rig.client, &mut dev);

    assert!(
        !svc.dbc_poweroff_seen(),
        "stale dbc:command poweroff from a prior boot must be drained on startup"
    );
    assert_ne!(svc.check_due_ms(), u64::MAX);
}

#[test]
fn unfulfilled_dbc_poweroff_clears_latch_after_grace_period() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::settled()));
    let mut svc = rig.service_for(Component::Dbc);
    let mut dev = Scripted::new(&model);
    svc.start(&mut rig.client, &mut dev);
    svc.advance_to(100, &mut rig.client, &mut dev);

    rig.client.queue_send("dbc:command", b"poweroff").unwrap();
    svc.advance_to(200, &mut rig.client, &mut dev);
    assert!(svc.dbc_poweroff_seen());
    assert_eq!(svc.check_due_ms(), u64::MAX);

    // Still latched before the 30s grace period elapses.
    svc.advance_to(30_199, &mut rig.client, &mut dev);
    assert!(svc.dbc_poweroff_seen());

    // Self-heals once 30s pass without a rail cut.
    svc.advance_to(30_200, &mut rig.client, &mut dev);
    assert!(!svc.dbc_poweroff_seen());
    assert_ne!(svc.check_due_ms(), u64::MAX);
}

#[test]
fn dbc_boot_loses_power_protection_before_write() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::settled()));
    let mut svc = rig.service_for(Component::Dbc);
    let mut dev = Scripted::new(&model);
    svc.start(&mut rig.client, &mut dev);
    svc.advance_to(100, &mut rig.client, &mut dev);
    ack_dbc_boot(&mut rig);
    svc.advance_to(200, &mut rig.client, &mut dev);
    rig.client
        .state_push(
            StateKey::Vehicle,
            &[("dbc-updating".into(), Val::Bool(true))],
        )
        .unwrap();
    rig.client
        .state_push(
            StateKey::PowerManager,
            &[("state".into(), Val::Text("hibernating".into()))],
        )
        .unwrap();
    svc.advance_to(300, &mut rig.client, &mut dev);
    assert_eq!(model.borrow().writes, 0);
    assert_eq!(
        rig.client.queue_receive("scooter:update", 1).unwrap(),
        Some(b"start-dbc".to_vec())
    );
    assert_eq!(
        rig.client.queue_receive("scooter:update", 1).unwrap(),
        Some(b"complete-dbc".to_vec())
    );
}

#[test]
fn boot_guard_wait_owns_update_operation() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::settled()));
    let mut svc = rig.service();
    let mut dev = Scripted::new(&model);
    svc.start(&mut rig.client, &mut dev);
    svc.advance_to(100, &mut rig.client, &mut dev);
    rig.client
        .queue_send(
            "scooter:update:mdb",
            b"update-from-url:https://example.com/rootfs.swu",
        )
        .unwrap();
    svc.advance_to(200, &mut rig.client, &mut dev);
    // Scripted::download_open panics if another install acquires ownership.
    assert_eq!(svc.phase, scootie_update::service::Phase::BootInstalling);
    rig.ack_boot_block(300);
    svc.advance_to(300, &mut rig.client, &mut dev);
    assert_eq!(model.borrow().writes, 1);
}

#[test]
fn boot_guard_accepts_pm_suspending_imminent_when_boot_block_is_acknowledged() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::settled()));
    let mut svc = rig.service();
    let mut dev = Scripted::new(&model);
    svc.start(&mut rig.client, &mut dev);
    svc.advance_to(100, &mut rig.client, &mut dev);
    assert_eq!(svc.phase, scootie_update::service::Phase::BootInstalling);

    // When `pm.default-state=suspend` in stand-by, pm holds in
    // `S_WAITING_INHIBITORS` (`suspending-imminent`) while acknowledging our
    // boot block. That is a processed power hold and must allow the write.
    let member = inhibit_member(Component::Mdb, "boot");
    rig.client
        .state_push(
            StateKey::PowerManager,
            &[("state".to_string(), Val::Text("suspending-imminent".into()))],
        )
        .unwrap();
    rig.client
        .state_push(
            StateKey::PowerManagerBusy,
            &[(member, Val::Text("block".into()))],
        )
        .unwrap();
    svc.advance_to(200, &mut rig.client, &mut dev);
    assert_eq!(model.borrow().writes, 1);
}
