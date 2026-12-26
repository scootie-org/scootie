//! Installed-version races, single-flight update ownership and the DBC
//! activation-attempt branch.
//!
//! Every test drives the shipped [`scootie_update::Service`] against the **real
//! `scootie-broker`** over the typed bus. Only the install record, the network
//! and the DBC reboot are scripted behind the same [`UpdateTransport`] seam the
//! on-target binary fills with the real `swupdate` run and `/data/ota/`.
//!
//! The test names are the acceptance list.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use scootie_bus::broker::Val;
use scootie_bus::client::{Client, Notification};
use scootie_bus::state_keys_capnp::StateKey;
use scootie_harness::broker_proc::{broker_binary, BrokerProc};
use scootie_harness::{default_base_dir, unique_run_dir};
use scootie_update::config::{Component, ServiceConfig};
use scootie_update::dbcstate::{self, ActivationAttempt};
use scootie_update::device::{
    DeviceError, Release, ReleaseIndex, UpdateObservation, UpdatePhase, UpdateState,
    UpdateTransport,
};
use scootie_update::swupdate::SourceKind;
use scootie_update::Service;

const COMMITTED: &str = "release-1.2.3";
const PENDING: &str = "release-1.2.4";
const BOOT: &str = "boot-test";

// --------------------------------------------------------------- the script

#[derive(Default)]
struct Model {
    observation: UpdateObservation,
    running: String,
    boot_id: String,
    index: ReleaseIndex,
    installs: Vec<String>,
    commits: Vec<String>,
    rollbacks: usize,
    /// The release index was fetched.
    index_fetches: usize,
    /// The staged drop was listed.
    staged_lists: usize,
    /// One gate probe fails (keeps the window open while it waits).
    fail_probe: bool,
    /// `observe_update` fails (the request must not fall back to a default).
    observe_error: bool,
    /// `read_boot_id` fails.
    boot_id_error: bool,
    /// Optional scripted return for `boot_upgrade_armed()`.
    boot_upgrade_armed: Option<bool>,
    /// When `Some`, `local_reboot()` handles DBC reboots locally instead of
    /// falling back to `scooter:power`.
    local_reboot_enabled: bool,
    local_reboots: usize,
    finalize_rollbacks: usize,
    staged_files: Option<Vec<String>>,
}

fn observed(
    phase: UpdatePhase,
    committed_artifact: &str,
    committed_version: &str,
    pending_artifact: &str,
    pending_version: &str,
) -> UpdateObservation {
    UpdateObservation {
        phase,
        committed_artifact: committed_artifact.to_string(),
        committed_version: committed_version.to_string(),
        pending_artifact: pending_artifact.to_string(),
        pending_version: pending_version.to_string(),
    }
}

fn pending_commit(phase: UpdatePhase) -> UpdateObservation {
    observed(phase, COMMITTED, "1.2.3", PENDING, "1.2.4")
}

fn settled(committed_artifact: &str, committed_version: &str) -> UpdateObservation {
    UpdateObservation {
        phase: UpdatePhase::NoUpdate,
        committed_artifact: committed_artifact.to_string(),
        committed_version: committed_version.to_string(),
        ..Default::default()
    }
}

fn release(tag: &str) -> Release {
    Release {
        channel: "nightly".to_string(),
        tag: tag.to_string(),
        variant: "mdb".to_string(),
        asset_name: format!("{tag}.swu"),
        asset_url: format!("https://idx/{tag}.swu"),
        size: 4096,
        sha256: String::new(),
    }
}

fn nightly_index(tag: &str) -> ReleaseIndex {
    let mut index = ReleaseIndex::default();
    index.latest.push(release(tag));
    index
}

struct Scripted {
    model: RefCell<Model>,
}

impl Scripted {
    fn new(model: Model) -> Scripted {
        Scripted {
            model: RefCell::new(model),
        }
    }
    fn borrow(&self) -> std::cell::RefMut<'_, Model> {
        self.model.borrow_mut()
    }
}

impl UpdateTransport for Scripted {
    fn release_index(&mut self) -> Result<ReleaseIndex, DeviceError> {
        let mut model = self.borrow();
        model.index_fetches += 1;
        Ok(model.index.clone())
    }
    fn local_file_size(&mut self, path: &str) -> Result<Option<u64>, DeviceError> {
        Ok(path.ends_with(".swu").then_some(4096))
    }
    fn download_open(&mut self, _u: &str, _d: &str, _r: u64) -> Result<u64, DeviceError> {
        Ok(4096)
    }
    fn download_step(&mut self, _u: &str, _m: u64) -> Result<(u64, bool), DeviceError> {
        Ok((4096, true))
    }
    fn verify_sha256(&mut self, _p: &str, _e: &str) -> Result<(), DeviceError> {
        Ok(())
    }
    fn install(&mut self, artifact: &str, _source: SourceKind) -> Result<(), DeviceError> {
        self.borrow().installs.push(artifact.to_string());
        Ok(())
    }
    fn update_state(&mut self) -> Result<UpdateState, DeviceError> {
        let model = self.borrow();
        if model.observe_error {
            return Err(DeviceError::InstallFailed("scripted observe".into()));
        }
        Ok(UpdateState::from_observation(
            &model.observation,
            &model.running,
        ))
    }
    fn observe_install(&mut self) -> Result<UpdateObservation, DeviceError> {
        let model = self.borrow();
        if model.observe_error {
            return Err(DeviceError::InstallFailed("scripted observe".into()));
        }
        Ok(model.observation.clone())
    }
    fn commit(&mut self, version: &str) -> Result<(), DeviceError> {
        let mut model = self.borrow();
        model.commits.push(version.to_string());
        let pending = model.observation.pending_artifact.clone();
        model.observation = settled(&pending, &model.observation.pending_version.clone());
        Ok(())
    }
    fn rollback(&mut self) -> Result<(), DeviceError> {
        self.borrow().rollbacks += 1;
        Ok(())
    }
    fn finalize_rollback(&mut self) -> Result<(), DeviceError> {
        let mut model = self.borrow();
        model.finalize_rollbacks += 1;
        model.rollbacks += 1;
        model.observation.pending_artifact.clear();
        model.observation.pending_version.clear();
        model.observation.phase = UpdatePhase::NoUpdate;
        Ok(())
    }
    fn boot_upgrade_armed(&mut self) -> Option<bool> {
        self.borrow().boot_upgrade_armed
    }
    fn local_reboot(&mut self) -> Option<Result<(), DeviceError>> {
        let mut model = self.borrow();
        if !model.local_reboot_enabled {
            return None;
        }
        model.local_reboots += 1;
        Some(Ok(()))
    }
    fn boot_up_to_date(&mut self) -> Result<bool, DeviceError> {
        Ok(true)
    }
    fn boot_write(&mut self) -> Result<(), DeviceError> {
        Ok(())
    }
    fn read_boot_id(&mut self) -> Result<String, DeviceError> {
        let model = self.borrow();
        if model.boot_id_error {
            return Err(DeviceError::Missing("scripted boot ID".into()));
        }
        Ok(model.boot_id.clone())
    }
    fn list_staged(&mut self, _dir: &str) -> Result<Vec<String>, DeviceError> {
        let mut model = self.borrow();
        model.staged_lists += 1;
        Ok(model
            .staged_files
            .clone()
            .unwrap_or_else(|| vec!["/data/ota/mdb/staged.swu".to_string()]))
    }
    fn probe_gate(
        &mut self,
        _cfg: &ServiceConfig,
    ) -> Result<Vec<scootie_update::device::ProbeResult>, DeviceError> {
        let fail = self.borrow().fail_probe;
        Ok(scootie_update::gate::probe_set(|name| {
            !(fail && name == scootie_update::gate::PROBE_ORDER[0])
        }))
    }
}

// ------------------------------------------------------------------ the rig

struct Event {
    delta: Vec<(String, Val)>,
}

struct Subscriber {
    rx: mpsc::Receiver<Event>,
}

impl Subscriber {
    fn attach(socket: &Path) -> Subscriber {
        let mut client = Client::connect(socket).expect("subscriber connect");
        client
            .state_subscribe(StateKey::Ota, "")
            .expect("subscriber state_subscribe");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || loop {
            match client.next_notification() {
                Ok(Notification::StateDelta {
                    key: StateKey::Ota,
                    changed,
                }) => {
                    if tx.send(Event { delta: changed }).is_err() {
                        break;
                    }
                }
                Ok(_) => continue,
                Err(_) => break,
            }
        });
        Subscriber { rx }
    }

    fn deltas(&self) -> Vec<Vec<(String, Val)>> {
        let mut out = Vec::new();
        while let Ok(event) = self.rx.recv_timeout(Duration::from_millis(200)) {
            out.push(event.delta);
        }
        out
    }
}

fn text(val: &Val) -> String {
    match val {
        Val::Text(t) => t.clone(),
        Val::Int(i) => i.to_string(),
        Val::Bool(b) => b.to_string(),
        Val::Absent => String::new(),
        Val::Float(f) => f.to_string(),
    }
}

fn field_of(delta: &[(String, Val)], name: &str) -> Option<String> {
    delta
        .iter()
        .find(|(field, _)| field == name)
        .map(|(_, value)| text(value))
}

struct Rig {
    _broker: BrokerProc,
    client: Client,
    socket: PathBuf,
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
        let socket = broker.socket().to_path_buf();
        Rig {
            _broker: broker,
            client,
            socket,
            dir,
        }
    }

    fn ota(&mut self, component: Component, name: &str) -> Option<String> {
        let key = format!("{name}:{}", component.wire());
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

    fn push(&mut self, key: StateKey, fields: &[(&str, &str)]) {
        let fields: Vec<(String, Val)> = fields
            .iter()
            .map(|(k, v)| ((*k).to_string(), Val::Text((*v).to_string())))
            .collect();
        self.client.state_push(key, &fields).expect("state_push");
    }

    /// A client whose peer has already gone away: a private socket this test
    /// binds, connects to, and then drops the accepted end of.
    fn closed_bus(&self) -> Client {
        let path = self
            .dir
            .join(format!("dead-{}", self.dir.components().count()));
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind closed bus");
        let client = Client::connect(&path).expect("connect closed bus");
        drop(listener.accept().expect("accept closed bus"));
        client
    }
}

fn service(rig: &Rig, component: Component) -> Service {
    let mut svc = Service::new(ServiceConfig::new(component));
    svc.activation_attempt_path = rig.dir.join(format!("{}-attempt", component.wire()));
    let wire = component.wire();
    svc.gate_store = scootie_update::commitgate::Store::at(
        rig.dir.join(format!("gate-{wire}.json")),
        rig.dir.join(format!("quarantine-{wire}.json")),
    );
    svc
}

fn attempt_path(rig: &Rig, component: Component) -> PathBuf {
    rig.dir.join(format!("{}-attempt", component.wire()))
}

fn read_attempt(path: &Path) -> Option<ActivationAttempt> {
    dbcstate::load(path).expect("read activation attempt")
}

// -------------------------------------------------------------------- tests

/// The bus is refreshed before every decision, and the running rootfs wins over
/// a stale/empty published value. A version pushed mid-run is used for the very
/// next check.
#[test]
fn version_refresh_before_decision_uses_new_value() {
    let mut rig = Rig::new();
    let tag = "nightly-20260105-bbb";

    // (a) The bus said the old version while the service ran the new one.
    rig.push(
        StateKey::VersionMdb,
        &[("version_id", "nightly-20260101-aaa")],
    );
    let mut model = Model {
        observation: settled("", ""),
        running: tag.to_string(),
        boot_id: BOOT.to_string(),
        index: nightly_index(tag),
        ..Default::default()
    };
    model.index.latest.push(release(tag));
    let mut dev = Scripted::new(model);
    let mut svc = service(&rig, Component::Mdb);
    svc.start(&mut rig.client, &mut dev);
    rig.client
        .queue_send("scooter:update:mdb", b"check-now")
        .expect("queue check-now");
    svc.advance_to(1_000, &mut rig.client, &mut dev);
    assert!(
        dev.borrow().installs.is_empty(),
        "a stale published version made the service re-install the running release"
    );

    // (b) The bus is updated mid-run: the next decision uses the new value.
    rig.push(StateKey::VersionMdb, &[("version_id", tag)]);
    let model = Model {
        observation: settled("", ""),
        running: tag.to_string(),
        boot_id: BOOT.to_string(),
        index: nightly_index(tag),
        ..Default::default()
    };
    let mut dev = Scripted::new(model);
    let mut svc = service(&rig, Component::Mdb);
    svc.start(&mut rig.client, &mut dev);
    rig.push(StateKey::VersionMdb, &[("version_id", tag)]);
    rig.client
        .queue_send("scooter:update:mdb", b"check-now")
        .expect("queue check-now");
    svc.advance_to(1_000, &mut rig.client, &mut dev);
    assert!(
        dev.borrow().installs.is_empty(),
        "the decision used the version cached at startup"
    );
    assert_eq!(dev.borrow().index_fetches, 1, "the check did not run");
}

/// The DBC activation record is written with the current boot ID before the
/// reboot request, and kept when that request fails. A pending identity that is
/// empty refuses without writing a record.
#[test]
fn dbc_activation_saved_before_reboot() {
    let mut rig = Rig::new();
    let path = attempt_path(&rig, Component::Dbc);

    // A closed bus: the reboot queue write fails, so the record is the only
    // evidence. It must already exist at that point.
    let mut model = Model {
        observation: pending_commit(UpdatePhase::NeedsCommit),
        running: "1.2.3".to_string(),
        boot_id: BOOT.to_string(),
        ..Default::default()
    };
    model.observation.pending_artifact = PENDING.to_string();
    let mut dev = Scripted::new(model);
    let mut svc = service(&rig, Component::Dbc);
    svc.activation_attempt_path = path.clone();
    let mut dead = rig.closed_bus();
    svc.start(&mut dead, &mut dev);
    assert_eq!(
        read_attempt(&path),
        Some(ActivationAttempt::new(PENDING, BOOT)),
        "the activation attempt was not saved before the reboot"
    );

    // No pending artifact: refuse, no record, no reboot.
    let _ = std::fs::remove_file(&path);
    let model = Model {
        observation: UpdateObservation {
            phase: UpdatePhase::NeedsCommit,
            committed_artifact: COMMITTED.to_string(),
            committed_version: "1.2.3".to_string(),
            pending_artifact: String::new(),
            pending_version: String::new(),
        },
        running: "1.2.3".to_string(),
        boot_id: BOOT.to_string(),
        ..Default::default()
    };
    let mut dev = Scripted::new(model);
    let mut svc = service(&rig, Component::Dbc);
    svc.activation_attempt_path = path.clone();
    svc.start(&mut rig.client, &mut dev);
    assert_eq!(read_attempt(&path), None, "an empty identity was recorded");
    assert!(
        rig.take_queue("scooter:power").is_empty(),
        "an empty identity requested a reboot"
    );

    // An empty boot ID is an absent fact: refuse without saving or rebooting.
    let _ = std::fs::remove_file(&path);
    let model = Model {
        observation: pending_commit(UpdatePhase::NeedsCommit),
        running: "1.2.3".to_string(),
        boot_id: String::new(),
        ..Default::default()
    };
    let mut dev = Scripted::new(model);
    let mut svc = service(&rig, Component::Dbc);
    svc.activation_attempt_path = path.clone();
    svc.start(&mut rig.client, &mut dev);
    assert_eq!(read_attempt(&path), None, "an empty boot ID was recorded");
    assert!(
        rig.take_queue("scooter:power").is_empty(),
        "an empty boot ID requested a reboot"
    );
    assert_eq!(
        rig.ota(Component::Dbc, "status").as_deref(),
        Some("error"),
        "an empty boot ID was not refused"
    );
}

/// Saved boot ID differs from the current boot: the activation reboot already
/// happened and came back on the committed rootfs. Roll back best-effort, clear
/// the record, publish idle — and never reboot.
#[test]
fn reverted_activation_finalises_rollback_not_reboot() {
    let mut rig = Rig::new();
    let path = attempt_path(&rig, Component::Dbc);
    dbcstate::save(&path, &ActivationAttempt::new(PENDING, "boot-old")).unwrap();

    let model = Model {
        observation: pending_commit(UpdatePhase::NeedsCommit),
        running: "1.2.3".to_string(),
        boot_id: BOOT.to_string(),
        ..Default::default()
    };
    let mut dev = Scripted::new(model);
    let mut svc = service(&rig, Component::Dbc);
    svc.activation_attempt_path = path.clone();
    svc.start(&mut rig.client, &mut dev);

    assert_eq!(dev.borrow().rollbacks, 1, "no rollback was attempted");
    assert!(read_attempt(&path).is_none(), "the record was not cleared");
    assert_eq!(
        rig.ota(Component::Dbc, "status").as_deref(),
        Some("idle"),
        "the rolled-back activation did not publish idle"
    );
    assert!(dev.borrow().commits.is_empty(), "a rollback committed");
    svc.advance_to(180_000, &mut rig.client, &mut dev);
    assert!(
        rig.take_queue("scooter:power").is_empty(),
        "a rolled-back activation requested another reboot"
    );
}

/// A DBC commit publishes the pending version as `version:dbc.version_id`
/// before idle, and the terminal idle clears the pending install claim.
#[test]
fn dbc_commit_publishes_pending_version_and_idle_clears_installed_version() {
    let mut rig = Rig::new();
    rig.push(
        StateKey::VersionDbc,
        &[("version_id", "1.2.3"), ("variant_id", "dbc")],
    );
    rig.push(
        StateKey::Ota,
        &[
            ("status:dbc", "pending-reboot"),
            ("installed-version:dbc", "1.2.4"),
        ],
    );
    let model = Model {
        observation: pending_commit(UpdatePhase::NeedsCommit),
        running: "1.2.4".to_string(),
        boot_id: BOOT.to_string(),
        ..Default::default()
    };
    let mut dev = Scripted::new(model);
    let mut svc = service(&rig, Component::Dbc);
    let sub = Subscriber::attach(&rig.socket);
    svc.start(&mut rig.client, &mut dev);

    assert_eq!(dev.borrow().commits, vec!["1.2.4".to_string()]);
    let ver = rig.client.state_get(StateKey::VersionDbc).unwrap();
    assert_eq!(
        ver.get("version_id").map(text),
        Some("1.2.4".to_string()),
        "commit did not publish the pending version as running"
    );
    assert_eq!(
        rig.ota(Component::Dbc, "installed-version").as_deref(),
        Some("")
    );
    assert_eq!(rig.ota(Component::Dbc, "status").as_deref(), Some("idle"));

    let deltas = sub.deltas();
    assert!(
        deltas
            .iter()
            .any(|d| field_of(d, "installed-version:dbc").as_deref() == Some("1.2.4")),
        "pending install did not publish installed-version:dbc: {deltas:?}"
    );
    assert_eq!(
        deltas
            .iter()
            .rev()
            .find_map(|d| field_of(d, "installed-version:dbc"))
            .as_deref(),
        Some(""),
        "idle did not clear installed-version:dbc: {deltas:?}"
    );
}

/// A finalized DBC rollback keeps the old running version published and clears
/// the pending install claim so the rejected slot is not reported as installed.
#[test]
fn dbc_rollback_publishes_running_version_and_clears_installed_version() {
    let mut rig = Rig::new();
    let path = attempt_path(&rig, Component::Dbc);
    dbcstate::save(&path, &ActivationAttempt::new(PENDING, "boot-old")).unwrap();
    rig.push(
        StateKey::VersionDbc,
        &[("version_id", "0.9.0"), ("variant_id", "dbc")],
    );
    rig.push(
        StateKey::Ota,
        &[
            ("status:dbc", "pending-reboot"),
            ("installed-version:dbc", "1.2.4"),
        ],
    );
    let model = Model {
        observation: pending_commit(UpdatePhase::NeedsCommit),
        running: "1.2.3".to_string(),
        boot_id: BOOT.to_string(),
        ..Default::default()
    };
    let mut dev = Scripted::new(model);
    let mut svc = service(&rig, Component::Dbc);
    svc.activation_attempt_path = path.clone();
    svc.start(&mut rig.client, &mut dev);

    assert_eq!(dev.borrow().rollbacks, 1);
    let ver = rig.client.state_get(StateKey::VersionDbc).unwrap();
    assert_eq!(
        ver.get("version_id").map(text),
        Some("1.2.3".to_string()),
        "rollback did not publish the running version"
    );
    assert_eq!(
        rig.ota(Component::Dbc, "installed-version").as_deref(),
        Some("")
    );
    assert_eq!(rig.ota(Component::Dbc, "status").as_deref(), Some("idle"));
}

/// Same boot ID: the reboot never happened. Clear the unperformed record and
/// retry exactly once; a second observation in the same boot must not loop.
#[test]
fn same_boot_unperformed_activation_retries_once() {
    let mut rig = Rig::new();
    let path = attempt_path(&rig, Component::Dbc);
    dbcstate::save(&path, &ActivationAttempt::new(PENDING, BOOT)).unwrap();

    let model = Model {
        observation: pending_commit(UpdatePhase::NeedsCommit),
        running: "1.2.3".to_string(),
        boot_id: BOOT.to_string(),
        ..Default::default()
    };
    let mut dev = Scripted::new(model);
    let mut svc = service(&rig, Component::Dbc);
    svc.activation_attempt_path = path.clone();
    svc.start(&mut rig.client, &mut dev);

    let reboots = rig.take_queue("scooter:power");
    assert_eq!(
        reboots.iter().filter(|c| *c == "reboot").count(),
        1,
        "reboots={reboots:?}, want exactly one retry"
    );
    assert_eq!(
        read_attempt(&path),
        Some(ActivationAttempt::new(PENDING, BOOT)),
        "the retry did not save a fresh attempt"
    );
    assert_eq!(dev.borrow().rollbacks, 0, "a same-boot retry rolled back");
    assert!(dev.borrow().commits.is_empty());

    // A second startup inside the same boot must not retry again.
    svc.start(&mut rig.client, &mut dev);
    assert!(
        rig.take_queue("scooter:power").is_empty(),
        "the same-boot activation retried a second time"
    );
}

/// Commit-enter with a running version that is neither side: fail closed with no
/// commit, no reboot and the record byte-identical.
#[test]
fn pending_commit_rejects_wrong_running_version() {
    let mut rig = Rig::new();
    let path = attempt_path(&rig, Component::Dbc);
    let saved = ActivationAttempt::new(PENDING, BOOT);
    dbcstate::save(&path, &saved).unwrap();
    let before = std::fs::read(&path).unwrap();

    let model = Model {
        observation: pending_commit(UpdatePhase::NeedsCommit),
        running: "9.9.9".to_string(),
        boot_id: BOOT.to_string(),
        ..Default::default()
    };
    let mut dev = Scripted::new(model);
    let mut svc = service(&rig, Component::Dbc);
    svc.activation_attempt_path = path.clone();
    svc.start(&mut rig.client, &mut dev);

    assert!(
        dev.borrow().commits.is_empty(),
        "an unresolved identity committed"
    );
    assert_eq!(
        dev.borrow().rollbacks,
        0,
        "an unresolved identity rolled back"
    );
    assert_eq!(
        rig.ota(Component::Dbc, "status").as_deref(),
        Some("error"),
        "an unresolved identity was not refused"
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "the activation record was mutated on refusal"
    );
    svc.advance_to(180_000, &mut rig.client, &mut dev);
    assert!(
        rig.take_queue("scooter:power").is_empty(),
        "refusal rebooted"
    );
}

/// The same refusal on the MDB (no record store involved) must never commit.
#[test]
fn unresolved_running_version_refuses_commit() {
    let mut rig = Rig::new();
    let model = Model {
        observation: pending_commit(UpdatePhase::NeedsCommit),
        running: "9.9.9".to_string(),
        boot_id: BOOT.to_string(),
        ..Default::default()
    };
    let mut dev = Scripted::new(model);
    let mut svc = service(&rig, Component::Mdb);
    svc.start(&mut rig.client, &mut dev);

    assert!(dev.borrow().commits.is_empty());
    assert_eq!(dev.borrow().rollbacks, 0);
    assert_eq!(
        rig.ota(Component::Mdb, "error").as_deref(),
        Some("recovery-failed")
    );
    let message = rig.ota(Component::Mdb, "error-message").unwrap_or_default();
    assert!(message.contains("matches neither"), "{message}");
}

/// A committed-but-unrecorded rootfs is reconciled: the published version is
/// republished and idle follows; no install runs.
#[test]
fn pending_commit_recognises_pre_reboot_committed_rootfs() {
    let mut rig = Rig::new();
    let path = attempt_path(&rig, Component::Dbc);
    let model = Model {
        observation: pending_commit(UpdatePhase::NeedsCommit),
        running: "1.2.3".to_string(),
        boot_id: BOOT.to_string(),
        ..Default::default()
    };
    let mut dev = Scripted::new(model);
    let mut svc = service(&rig, Component::Dbc);
    svc.activation_attempt_path = path.clone();
    svc.start(&mut rig.client, &mut dev);

    assert!(
        dev.borrow().commits.is_empty(),
        "a pre-reboot state committed"
    );
    assert_eq!(
        read_attempt(&path),
        Some(ActivationAttempt::new(PENDING, BOOT)),
        "the activation attempt was not recorded"
    );
    let reboots = rig.take_queue("scooter:power");
    assert_eq!(
        reboots.iter().filter(|c| *c == "reboot").count(),
        1,
        "reboots={reboots:?}, want the one activation reboot"
    );
    assert!(
        dev.borrow().installs.is_empty(),
        "a pre-reboot state installed"
    );
}

/// Startup with `completion-pending:dbc` naming the observed committed artifact
/// re-runs the finish: exactly one `complete-dbc`, record cleared last, no
/// commits/installs/rollback.
#[test]
fn completion_retry_after_failed_complete_dbc() {
    let mut rig = Rig::new();
    let path = attempt_path(&rig, Component::Dbc);
    dbcstate::save(&path, &ActivationAttempt::new(COMMITTED, BOOT)).unwrap();
    rig.push(StateKey::Ota, &[("completion-pending:dbc", COMMITTED)]);
    let model = Model {
        observation: settled(COMMITTED, "1.2.3"),
        running: "1.2.3".to_string(),
        boot_id: BOOT.to_string(),
        ..Default::default()
    };
    let mut dev = Scripted::new(model);
    let mut svc = service(&rig, Component::Dbc);
    svc.activation_attempt_path = path.clone();

    let sub = Subscriber::attach(&rig.socket);
    svc.start(&mut rig.client, &mut dev);

    let queue = rig.take_queue("scooter:update");
    assert_eq!(
        queue
            .iter()
            .filter(|c| c.as_str() == "complete-dbc")
            .count(),
        1,
        "queue={queue:?}, want exactly one complete-dbc"
    );
    assert!(read_attempt(&path).is_none(), "the attempt was not cleared");
    assert_eq!(
        rig.ota(Component::Dbc, "completion-pending").as_deref(),
        Some(""),
        "the completion record was not cleared"
    );
    assert_eq!(rig.ota(Component::Dbc, "status").as_deref(), Some("idle"));
    assert!(dev.borrow().commits.is_empty());
    assert!(dev.borrow().installs.is_empty());
    assert_eq!(dev.borrow().rollbacks, 0);
    // The retry's first step re-stores the same `completion-pending:dbc`
    // value; with change-only notifications that write is intentionally
    // invisible. The observable proof that the finish sequence ran is the
    // final clearing write.
    let deltas = sub.deltas();
    assert!(
        deltas
            .iter()
            .any(|d| field_of(d, "completion-pending:dbc").as_deref() == Some("")),
        "the completion record was not cleared in a published delta: {deltas:?}"
    );
}

/// A completion record that does not name the observed committed artifact fails
/// closed: no idle, no `complete-dbc`, no mutation, no rollback, no install.
#[test]
fn completion_record_mismatch_fails_closed() {
    let mut rig = Rig::new();
    let path = attempt_path(&rig, Component::Dbc);
    let saved = ActivationAttempt::new("release-9.9.9", BOOT);
    dbcstate::save(&path, &saved).unwrap();
    let before = std::fs::read(&path).unwrap();
    rig.push(
        StateKey::Ota,
        &[("completion-pending:dbc", "release-9.9.9")],
    );
    let model = Model {
        observation: settled(COMMITTED, "1.2.3"),
        running: "1.2.3".to_string(),
        boot_id: BOOT.to_string(),
        ..Default::default()
    };
    let mut dev = Scripted::new(model);
    let mut svc = service(&rig, Component::Dbc);
    svc.activation_attempt_path = path.clone();

    let sub = Subscriber::attach(&rig.socket);
    svc.start(&mut rig.client, &mut dev);

    assert_eq!(
        rig.ota(Component::Dbc, "error").as_deref(),
        Some("recovery-failed"),
        "the mismatch was not refused"
    );
    assert!(
        rig.take_queue("scooter:update").is_empty(),
        "complete-dbc ran"
    );
    assert_eq!(
        rig.ota(Component::Dbc, "completion-pending").as_deref(),
        Some("release-9.9.9")
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "the record was mutated"
    );
    assert!(dev.borrow().commits.is_empty());
    assert!(dev.borrow().installs.is_empty());
    assert_eq!(dev.borrow().rollbacks, 0);
    let deltas = sub.deltas();
    let statuses: Vec<String> = deltas
        .iter()
        .filter_map(|d| field_of(d, "status:dbc"))
        .collect();
    assert_eq!(
        statuses.last().map(String::as_str),
        Some("error"),
        "a mismatch did not leave the failure as the last status: {statuses:?}"
    );
}

/// Every failure in the activation sequence is honest and leaves no record and
/// no reboot: an unreadable boot ID, an observation error, and an unwritable
/// record.
#[test]
fn dbc_activation_failures_write_nothing_and_never_reboot() {
    let mut rig = Rig::new();
    let path = attempt_path(&rig, Component::Dbc);
    let pending = pending_commit(UpdatePhase::NeedsCommit);

    // `read_boot_id` fails.
    let model = Model {
        observation: pending.clone(),
        running: "1.2.3".to_string(),
        boot_id_error: true,
        ..Default::default()
    };
    let mut dev = Scripted::new(model);
    let mut svc = service(&rig, Component::Dbc);
    svc.activation_attempt_path = path.clone();
    svc.start(&mut rig.client, &mut dev);
    assert_eq!(read_attempt(&path), None);
    assert!(rig.take_queue("scooter:power").is_empty());
    assert_eq!(rig.ota(Component::Dbc, "status").as_deref(), Some("error"));

    // `observe_update` fails while the record is being written.
    let model = Model {
        observation: pending.clone(),
        running: "1.2.3".to_string(),
        boot_id: BOOT.to_string(),
        observe_error: true,
        ..Default::default()
    };
    let mut dev = Scripted::new(model);
    let mut svc = service(&rig, Component::Dbc);
    svc.activation_attempt_path = path.clone();
    svc.start(&mut rig.client, &mut dev);
    assert_eq!(read_attempt(&path), None);
    assert!(rig.take_queue("scooter:power").is_empty());
    assert_eq!(rig.ota(Component::Dbc, "status").as_deref(), Some("error"));

    // The record cannot be written: no reboot is requested on top of it.
    let readonly = rig.dir.join("readonly");
    std::fs::create_dir_all(&readonly).expect("readonly dir");
    let mut perms = std::fs::metadata(&readonly).unwrap().permissions();
    use std::os::unix::fs::PermissionsExt;
    perms.set_mode(0o555);
    std::fs::set_permissions(&readonly, perms).expect("chmod");
    let unwritable = readonly.join("attempt");
    let model = Model {
        observation: pending,
        running: "1.2.3".to_string(),
        boot_id: BOOT.to_string(),
        ..Default::default()
    };
    let mut dev = Scripted::new(model);
    let mut svc = service(&rig, Component::Dbc);
    svc.activation_attempt_path = unwritable.clone();
    svc.start(&mut rig.client, &mut dev);
    let mut perms = std::fs::metadata(&readonly).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&readonly, perms).expect("chmod back");
    assert_eq!(read_attempt(&unwritable), None);
    assert!(rig.take_queue("scooter:power").is_empty());
    assert_eq!(rig.ota(Component::Dbc, "status").as_deref(), Some("error"));
}

/// One operation owns the service: commands queued behind a running check are
/// consumed but never start a second update, and an open commit gate blocks a
/// check outright.
#[test]
fn single_flight_serialises_commands() {
    let mut rig = Rig::new();
    rig.push(
        StateKey::VersionMdb,
        &[
            ("version_id", "nightly-20260101-aaa"),
            ("variant_id", "mdb"),
        ],
    );
    let model = Model {
        observation: settled("", ""),
        running: "nightly-20260101-aaa".to_string(),
        boot_id: BOOT.to_string(),
        index: nightly_index("nightly-20260105-bbb"),
        ..Default::default()
    };
    let mut dev = Scripted::new(model);
    let mut svc = service(&rig, Component::Mdb);
    svc.cfg.channel = Some(scootie_update::config::Channel::Nightly);
    svc.start(&mut rig.client, &mut dev);

    rig.client
        .queue_send("scooter:update:mdb", b"check-now")
        .expect("queue check-now");
    svc.pump(&mut rig.client, &mut dev);
    // The startup scan already listed the drop. Commands behind that active
    // download must not list it again.
    let staged_lists = dev.borrow().staged_lists;
    rig.client
        .queue_send("scooter:update:mdb", b"apply-staged-updates")
        .expect("queue apply-staged-updates");
    rig.client
        .queue_send(
            "scooter:update:mdb",
            b"update-from-file:/data/ota/mdb/staged.swu",
        )
        .expect("queue update-from-file");
    svc.pump(&mut rig.client, &mut dev);
    svc.advance_to(1_000, &mut rig.client, &mut dev);
    svc.advance_to(2_000, &mut rig.client, &mut dev);

    assert_eq!(
        dev.borrow().installs.len(),
        1,
        "installs={:?}, want exactly one operation",
        dev.borrow().installs
    );
    assert_eq!(
        dev.borrow().staged_lists,
        staged_lists,
        "a second operation listed the drop"
    );

    // A command that arrives while the install waits out its pending reboot is
    // consumed without starting another operation.
    rig.client
        .queue_send(
            "scooter:update:mdb",
            b"update-from-file:/data/ota/mdb/other.swu",
        )
        .expect("queue update-from-file");
    svc.pump(&mut rig.client, &mut dev);
    assert_eq!(
        dev.borrow().installs.len(),
        1,
        "a pending-reboot operation was overlapped"
    );

    // An open gate is a busy owner too: a queued check must not fetch an index.
    let mut rig = Rig::new();
    rig.push(
        StateKey::VersionMdb,
        &[
            ("version_id", "nightly-20260105-bbb"),
            ("variant_id", "mdb"),
        ],
    );
    let mut gate_observation = pending_commit(UpdatePhase::NeedsCommit);
    gate_observation.committed_version = "nightly-20260101-aaa".to_string();
    gate_observation.pending_version = "nightly-20260105-bbb".to_string();
    gate_observation.committed_artifact = "nightly-20260101-aaa.swu".to_string();
    gate_observation.pending_artifact = "nightly-20260105-bbb.swu".to_string();
    let model = Model {
        observation: gate_observation,
        running: "nightly-20260105-bbb".to_string(),
        boot_id: BOOT.to_string(),
        index: nightly_index("nightly-20260109-ccc"),
        fail_probe: true,
        ..Default::default()
    };
    let mut dev = Scripted::new(model);
    let mut svc = service(&rig, Component::Mdb);
    svc.cfg.channel = Some(scootie_update::config::Channel::Nightly);
    svc.cfg.commit_gate = Some(true);
    let marker = scootie_update::commitgate::Marker {
        artifact: "nightly-20260105-bbb.swu".to_string(),
        pending_version: "nightly-20260105-bbb".to_string(),
        boot_id: BOOT.to_string(),
        first_seen_ms: 0,
        ..Default::default()
    };
    svc.gate_store.save(&marker).expect("save gate marker");
    svc.start(&mut rig.client, &mut dev);
    assert!(svc.gate_window_open(), "the gate did not open");
    rig.client
        .queue_send("scooter:update:mdb", b"check-now")
        .expect("queue check-now");
    svc.pump(&mut rig.client, &mut dev);
    assert_eq!(
        dev.borrow().index_fetches,
        0,
        "a check ran while the commit gate owned the service"
    );
    assert!(dev.borrow().installs.is_empty());
}

/// What the transport was asked to install, cloned so an assertion can format
/// it without holding a second `RefCell` borrow.
fn installed(dev: &Scripted) -> Vec<String> {
    dev.borrow().installs.clone()
}

const RUNNING: &str = "1.2.3";

/// A settled install record: the rootfs is running `running`, nothing pending.
fn settled_model(running: &str) -> Model {
    Model {
        observation: settled("", ""),
        running: running.to_string(),
        boot_id: BOOT.to_string(),
        ..Default::default()
    }
}

/// The two command sources dispatch to the shared install tail: a local
/// `.swu` installs without downloading, a URL one downloads first.
#[test]
fn update_from_file_and_url_commands_install_through_the_tail() {
    let mut rig = Rig::new();
    let file = "/data/ota/mdb/scootie-mdb-v1.2.5.swu";
    let mut dev = Scripted::new(settled_model(RUNNING));
    rig.client
        .queue_send(
            "scooter:update:mdb",
            format!("update-from-file:{file}").as_bytes(),
        )
        .expect("queue update-from-file");
    let mut svc = service(&rig, Component::Mdb);
    svc.pump(&mut rig.client, &mut dev);
    assert_eq!(installed(&dev), vec![file.to_string()]);
    assert_eq!(
        rig.ota(Component::Mdb, "status").as_deref(),
        Some("pending-reboot")
    );
    assert_eq!(
        rig.ota(Component::Mdb, "installed-version").as_deref(),
        Some("v1.2.5")
    );

    let url = "https://idx/scootie-mdb-v1.2.6.swu";
    let dest = "/data/ota/mdb/scootie-mdb-v1.2.6.swu";
    let mut dev = Scripted::new(settled_model(RUNNING));
    rig.client
        .queue_send(
            "scooter:update:mdb",
            format!("update-from-url:{url}").as_bytes(),
        )
        .expect("queue update-from-url");
    let mut svc = service(&rig, Component::Mdb);
    svc.pump(&mut rig.client, &mut dev);
    assert_eq!(svc.phase, scootie_update::service::Phase::Downloading);
    svc.advance_to(1_000, &mut rig.client, &mut dev);
    assert_eq!(installed(&dev), vec![dest.to_string()]);
    assert_eq!(
        rig.ota(Component::Mdb, "status").as_deref(),
        Some("pending-reboot")
    );
    assert_eq!(
        rig.ota(Component::Mdb, "installed-version").as_deref(),
        Some("v1.2.6")
    );
}

/// MDB post-reboot return onto the committed slot (U-Boot auto-rollback before
/// `scootie-update` started, or an unswitched slot) must finalize rollback,
/// quarantine the artifact, and NEVER enter a 3-minute reboot loop.
#[test]
fn mdb_post_reboot_return_to_committed_slot_finalizes_rollback_not_reboot_loop() {
    // (a) Activation attempt recorded in an earlier boot; reboot came back on
    //     the committed slot.
    let mut rig = Rig::new();
    let path = attempt_path(&rig, Component::Mdb);
    dbcstate::save(&path, &ActivationAttempt::new(PENDING, "boot-old")).unwrap();
    rig.push(StateKey::Vehicle, &[("state", "stand-by")]);

    let model = Model {
        observation: pending_commit(UpdatePhase::NeedsCommit),
        running: "1.2.3".to_string(),
        boot_id: "boot-new".to_string(),
        ..Default::default()
    };
    let mut dev = Scripted::new(model);
    let mut svc = service(&rig, Component::Mdb);
    svc.start(&mut rig.client, &mut dev);

    assert_eq!(dev.borrow().finalize_rollbacks, 1);
    assert!(svc.gate_store.quarantined(PENDING).unwrap());
    assert!(read_attempt(&path).is_none());
    assert_eq!(rig.ota(Component::Mdb, "status").as_deref(), Some("idle"));
    assert_eq!(
        rig.ota(Component::Mdb, "commit-gate").as_deref(),
        Some("rolled-back")
    );
    // Wait well past the standby reboot dwell: must NEVER reboot.
    svc.advance_to(300_000, &mut rig.client, &mut dev);
    assert!(
        rig.take_queue("scooter:power").is_empty(),
        "reverted MDB activation must never loop reboots"
    );

    // (b) Even without an activation attempt file, if U-Boot already disarmed
    //     (`boot_upgrade_armed() == Some(false)`), finalize rollback instead of
    //     rebooting forever.
    let mut rig2 = Rig::new();
    rig2.push(StateKey::Vehicle, &[("state", "stand-by")]);
    let model2 = Model {
        observation: pending_commit(UpdatePhase::NeedsCommit),
        running: "1.2.3".to_string(),
        boot_id: "boot-new".to_string(),
        boot_upgrade_armed: Some(false),
        ..Default::default()
    };
    let mut dev2 = Scripted::new(model2);
    let mut svc2 = service(&rig2, Component::Mdb);
    svc2.start(&mut rig2.client, &mut dev2);
    assert_eq!(dev2.borrow().finalize_rollbacks, 1);
    assert!(svc2.gate_store.quarantined(PENDING).unwrap());
    svc2.advance_to(300_000, &mut rig2.client, &mut dev2);
    assert!(rig2.take_queue("scooter:power").is_empty());

    // (c) Same boot ID with U-Boot still armed IS a legitimate pre-reboot
    //     restart: enters PendingReboot and reboots once after standby dwell.
    let mut rig3 = Rig::new();
    let path3 = attempt_path(&rig3, Component::Mdb);
    dbcstate::save(&path3, &ActivationAttempt::new(PENDING, BOOT)).unwrap();
    rig3.push(StateKey::Vehicle, &[("state", "stand-by")]);
    let model3 = Model {
        observation: pending_commit(UpdatePhase::NeedsCommit),
        running: "1.2.3".to_string(),
        boot_id: BOOT.to_string(),
        boot_upgrade_armed: Some(true),
        ..Default::default()
    };
    let mut dev3 = Scripted::new(model3);
    let mut svc3 = service(&rig3, Component::Mdb);
    svc3.start(&mut rig3.client, &mut dev3);
    assert_eq!(dev3.borrow().finalize_rollbacks, 0);
    assert_eq!(
        rig3.ota(Component::Mdb, "status").as_deref(),
        Some("pending-reboot")
    );
    svc3.advance_to(180_000, &mut rig3.client, &mut dev3);
    assert_eq!(rig3.take_queue("scooter:power"), vec!["reboot".to_string()]);
}

/// Quarantined artifacts must be skipped by `check-now` and refused by
/// `apply-staged-updates`, never re-downloaded or re-installed.
#[test]
fn quarantine_blocks_channel_check_and_staged_reinstall() {
    let mut rig = Rig::new();
    let bad_tag = "nightly-20260109-bad";
    let bad_asset = format!("{bad_tag}.swu");
    rig.push(
        StateKey::VersionMdb,
        &[
            ("version_id", "nightly-20260101-aaa"),
            ("variant_id", "mdb"),
        ],
    );
    let model = Model {
        observation: settled("", "nightly-20260101-aaa"),
        running: "nightly-20260101-aaa".to_string(),
        boot_id: BOOT.to_string(),
        index: nightly_index(bad_tag),
        staged_files: Some(vec![format!("/data/ota/mdb/{bad_asset}")]),
        ..Default::default()
    };
    let mut dev = Scripted::new(model);
    let mut svc = service(&rig, Component::Mdb);
    svc.gate_store.add_quarantine(&bad_asset).unwrap();
    svc.start(&mut rig.client, &mut dev);

    rig.client
        .queue_send("scooter:update:mdb", b"check-now")
        .unwrap();
    svc.advance_to(1_000, &mut rig.client, &mut dev);
    assert!(
        dev.borrow().installs.is_empty(),
        "check-now installed a quarantined release"
    );
    assert_eq!(rig.ota(Component::Mdb, "status").as_deref(), Some("idle"));

    rig.client
        .queue_send("scooter:update:mdb", b"apply-staged-updates")
        .unwrap();
    svc.advance_to(2_000, &mut rig.client, &mut dev);
    assert!(
        dev.borrow().installs.is_empty(),
        "apply-staged-updates installed a quarantined artifact"
    );
    assert_eq!(
        rig.ota(Component::Mdb, "error").as_deref(),
        Some("staged-updates-refused")
    );
}

/// Settled startup must NOT overwrite `version:mdb` with a stale
/// `committed_version` when the actual running slot differs.
#[test]
fn settled_startup_does_not_overwrite_bus_with_stale_committed_version() {
    let mut rig = Rig::new();
    rig.push(StateKey::VersionMdb, &[("version_id", "1.0.0")]);
    let model = Model {
        observation: settled("scootie-mdb-v2.0.0.swu", "v2.0.0"),
        running: "1.0.0".to_string(),
        boot_id: BOOT.to_string(),
        ..Default::default()
    };
    let mut dev = Scripted::new(model);
    let mut svc = service(&rig, Component::Mdb);
    svc.start(&mut rig.client, &mut dev);

    let published = rig
        .client
        .state_get(StateKey::VersionMdb)
        .unwrap()
        .get("version_id")
        .map(text);
    assert_eq!(
        published.as_deref(),
        Some("1.0.0"),
        "stale committed_version overwrote the true running version on the bus"
    );
}

/// On DBC hardware (`local_reboot` implemented), DBC activation reboots locally
/// rather than pushing `reboot` to MDB's `scooter:power` queue, and a post-boot
/// bus-bridge disconnect retries `finish_verified_update()` once connected.
#[test]
fn dbc_uses_local_reboot_and_retries_post_commit_bus_closeout() {
    // (a) Local reboot seam avoids touching MDB's `scooter:power`.
    let mut rig = Rig::new();
    let model = Model {
        observation: pending_commit(UpdatePhase::NeedsCommit),
        running: "1.2.3".to_string(),
        boot_id: BOOT.to_string(),
        local_reboot_enabled: true,
        ..Default::default()
    };
    let mut dev = Scripted::new(model);
    let mut svc = service(&rig, Component::Dbc);
    svc.start(&mut rig.client, &mut dev);
    assert_eq!(dev.borrow().local_reboots, 1);
    assert!(
        rig.take_queue("scooter:power").is_empty(),
        "DBC local reboot must not push reboot to MDB's scooter:power queue"
    );

    // (b) Commit succeeds while USB bus bridge is disconnected; once connected,
    //     `advance_work()` retries `finish_verified_update()` and publishes
    //     `idle` + `complete-dbc`.
    let mut rig2 = Rig::new();
    let model2 = Model {
        observation: pending_commit(UpdatePhase::NeedsCommit),
        running: "1.2.4".to_string(),
        boot_id: BOOT.to_string(),
        ..Default::default()
    };
    let mut dev2 = Scripted::new(model2);
    let mut svc2 = service(&rig2, Component::Dbc);
    let mut dead = rig2.closed_bus();
    svc2.start(&mut dead, &mut dev2);
    assert_eq!(dev2.borrow().commits, vec!["1.2.4".to_string()]);

    svc2.advance_to(1_000, &mut rig2.client, &mut dev2);
    assert_eq!(rig2.ota(Component::Dbc, "status").as_deref(), Some("idle"));
    assert_eq!(
        rig2.take_queue("scooter:update"),
        vec!["complete-dbc".to_string()]
    );
    assert_eq!(
        rig2.ota(Component::Dbc, "completion-pending").as_deref(),
        Some("")
    );
}
