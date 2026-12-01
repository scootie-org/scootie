//! OTA-20 — installed-version races, single-flight update ownership and the
//! pre-/post-commit identity decisions.
//!
//! The unit under test is the shipped [`scootie_update::Service`] against the
//! **real `scootie-broker`**. Only the network, the durable install record and
//! the DBC reboot are scripted through the same [`UpdateTransport`] seam the
//! on-target binary fills with `swupdate`, HTTP and the block device.
//!
//! The three contracts pinned here:
//!
//! 1. `check-now`, `apply-staged-updates` and `update-from-file` delivered in
//!    one pump start **one** operation: the first owns the service and the rest
//!    are consumed without touching the staged drop.
//! 2. The installed fact is refreshed at every decision boundary: a version
//!    pushed mid-run is used by the very next check, and a committed-but-
//!    unrecorded rootfs republishes `version:<c>` instead of re-installing.
//! 3. A commit-enter state is committed only when the running rootfs is the
//!    pending release; a mismatch is refused with no commit and no rollback.

use std::cell::RefCell;
use std::rc::Rc;

use scootie_bus::broker::Val;
use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_update::config::{Channel, Component, ServiceConfig};
use scootie_update::dbcstate::{self, ActivationAttempt};
use scootie_update::device::{
    DeviceError, Release, ReleaseIndex, UpdateObservation, UpdatePhase, UpdateState,
    UpdateTransport,
};
use scootie_update::swupdate::SourceKind;
use scootie_update::Service;

use crate::check;
use crate::scenario::{Ctx, Fail, Hw, Layer, Scenario};
use crate::trace::TraceEvent;

const OLD: &str = "nightly-20260101-aaa";
const NEW: &str = "nightly-20260105-bbb";
const BOOT: &str = "boot-ota-20";

#[derive(Default)]
struct Model {
    observation: UpdateObservation,
    running: String,
    index: ReleaseIndex,
    installs: Vec<String>,
    commits: Vec<String>,
    rollbacks: usize,
    index_fetches: usize,
    staged_lists: usize,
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

fn index(tag: &str) -> ReleaseIndex {
    let mut index = ReleaseIndex::default();
    index.latest.push(release(tag));
    index
}

fn settled(committed_artifact: &str, committed_version: &str) -> UpdateObservation {
    UpdateObservation {
        phase: UpdatePhase::NoUpdate,
        committed_artifact: committed_artifact.to_string(),
        committed_version: committed_version.to_string(),
        ..Default::default()
    }
}

fn pending(committed: &str, pending: &str, committed_version: &str, pending_version: &str) -> UpdateObservation {
    UpdateObservation {
        phase: UpdatePhase::NeedsCommit,
        committed_artifact: committed.to_string(),
        committed_version: committed_version.to_string(),
        pending_artifact: pending.to_string(),
        pending_version: pending_version.to_string(),
    }
}

struct Scripted {
    model: Rc<RefCell<Model>>,
}

impl UpdateTransport for Scripted {
    fn release_index(&mut self) -> Result<ReleaseIndex, DeviceError> {
        let mut model = self.model.borrow_mut();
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
        self.model.borrow_mut().installs.push(artifact.to_string());
        Ok(())
    }
    fn update_state(&mut self) -> Result<UpdateState, DeviceError> {
        let model = self.model.borrow();
        Ok(UpdateState::from_observation(
            &model.observation,
            &model.running,
        ))
    }
    fn observe_install(&mut self) -> Result<UpdateObservation, DeviceError> {
        Ok(self.model.borrow().observation.clone())
    }
    fn commit(&mut self, version: &str) -> Result<(), DeviceError> {
        let mut model = self.model.borrow_mut();
        model.commits.push(version.to_string());
        let committed = model.observation.pending_artifact.clone();
        let version = model.observation.pending_version.clone();
        model.observation = settled(&committed, &version);
        Ok(())
    }
    fn rollback(&mut self) -> Result<(), DeviceError> {
        self.model.borrow_mut().rollbacks += 1;
        Ok(())
    }
    fn boot_up_to_date(&mut self) -> Result<bool, DeviceError> {
        Ok(true)
    }
    fn boot_write(&mut self) -> Result<(), DeviceError> {
        Ok(())
    }
    fn read_boot_id(&mut self) -> Result<String, DeviceError> {
        Ok(BOOT.to_string())
    }
    fn list_staged(&mut self, _dir: &str) -> Result<Vec<String>, DeviceError> {
        self.model.borrow_mut().staged_lists += 1;
        Ok(vec!["/data/ota/mdb/staged.swu".to_string()])
    }
    fn probe_gate(
        &mut self,
        _cfg: &ServiceConfig,
    ) -> Result<Vec<scootie_update::device::ProbeResult>, DeviceError> {
        Ok(scootie_update::gate::probe_set(|_| true))
    }
}

// ---------------------------------------------------------------- scaffolding

fn connect(socket: &std::path::Path) -> Result<Client, Fail> {
    Client::connect(socket).map_err(|e| Fail::new(format!("service bus connect: {e}")))
}

fn send(client: &mut Client, queue: &str, payload: &str) -> Result<(), Fail> {
    client
        .queue_send(queue, payload.as_bytes())
        .map_err(|e| Fail::new(format!("queue_send {queue}: {e}")))
}

fn version(client: &mut Client, installed: &str) -> Result<(), Fail> {
    client
        .state_push(
            StateKey::VersionMdb,
            &[
                ("version_id".to_string(), Val::Text(installed.to_string())),
                ("variant_id".to_string(), Val::Text("mdb".to_string())),
            ],
        )
        .map_err(|e| Fail::new(format!("seed version: {e}")))?;
    Ok(())
}

fn published_version(client: &mut Client) -> Result<String, Fail> {
    let h = client
        .state_get(StateKey::VersionMdb)
        .map_err(|e| Fail::new(format!("state_get version:mdb: {e}")))?;
    Ok(h.get("version_id").map(|v| v.to_string()).unwrap_or_default())
}

fn ota(client: &mut Client, component: Component, name: &str) -> Result<Option<String>, Fail> {
    let h = client
        .state_get(StateKey::Ota)
        .map_err(|e| Fail::new(format!("state_get ota: {e}")))?;
    Ok(h.get(&scootie_update::bus::field(name, component))
        .map(|v| v.to_string()))
}

fn take_queue(client: &mut Client, queue: &str) -> Result<Vec<String>, Fail> {
    let mut out = Vec::new();
    while let Ok(Some(payload)) = client.queue_receive(queue, 1) {
        out.push(String::from_utf8_lossy(&payload).into_owned());
    }
    Ok(out)
}

fn service(dir: &std::path::Path, component: Component) -> Service {
    let mut svc = Service::new(ServiceConfig::new(component));
    let wire = component.wire();
    svc.activation_attempt_path = dir.join(format!("{wire}-activation-attempt"));
    svc.gate_store = scootie_update::commitgate::Store::at(
        dir.join(format!("commit-gate-{wire}.json")),
        dir.join(format!("commit-gate-quarantine-{wire}.json")),
    );
    svc
}

fn drive(
    svc: &mut Service,
    bus: &mut Client,
    dev: &mut dyn UpdateTransport,
    clock: &crate::Clock,
    ms: u64,
) {
    clock.advance(ms);
    svc.advance_to(clock.now_ms(), bus, dev);
}

fn record(trace: &mut crate::Trace, component: Component, status: &str) {
    trace.push(TraceEvent::StateSet {
        key: "ota".to_string(),
        field: format!("status:{}", component.wire()),
        value: status.to_string(),
    });
}

// ------------------------------------------------------------------ scenario

fn ota_20(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let dir = ctx.dir.clone();
    let Ctx {
        client,
        steps,
        trace,
        ..
    } = ctx;

    // ------------------------------------------- 1. one operation owns the bus
    steps.push(
        "check-now, apply-staged-updates and update-from-file queued together: one operation"
            .into(),
    );
    version(client, OLD)?;
    let model = Model {
        observation: settled("", ""),
        running: OLD.to_string(),
        index: index(NEW),
        ..Default::default()
    };
    let model = Rc::new(RefCell::new(model));
    let mut dev = Scripted { model: Rc::clone(&model) };
    let mut bus = connect(&socket)?;
    let mut svc = service(&dir, Component::Mdb);
    svc.cfg.channel = Some(Channel::Nightly);
    svc.start(&mut bus, &mut dev);
    send(&mut bus, "scooter:update:mdb", "check-now")?;
    send(&mut bus, "scooter:update:mdb", "apply-staged-updates")?;
    send(
        &mut bus,
        "scooter:update:mdb",
        "update-from-file:/data/ota/mdb/staged.swu",
    )?;
    for _ in 0..3 {
        drive(&mut svc, &mut bus, &mut dev, &clock, 1_000);
    }
    let installs = model.borrow().installs.clone();
    check!(
        installs.len() == 1,
        "installs={installs:?}, want exactly one operation"
    );
    check!(
        model.borrow().staged_lists == 0,
        "a second command listed the staged drop"
    );
    record(trace, Component::Mdb, "pending-reboot");

    // --------------------------------- 2. stale published version is refreshed
    steps.push(
        "a version pushed mid-run is used by the next check; a committed rootfs republishes it"
            .into(),
    );
    version(client, OLD)?;
    let model = Model {
        observation: settled("", ""),
        running: String::new(),
        index: index(NEW),
        ..Default::default()
    };
    let model = Rc::new(RefCell::new(model));
    let mut dev = Scripted { model: Rc::clone(&model) };
    let mut svc = service(&dir, Component::Mdb);
    svc.cfg.channel = Some(Channel::Nightly);
    svc.start(&mut bus, &mut dev);
    // The component publishes the release it just booted into.
    version(client, NEW)?;
    send(&mut bus, "scooter:update:mdb", "check-now")?;
    for _ in 0..2 {
        drive(&mut svc, &mut bus, &mut dev, &clock, 1_000);
    }
    check!(
        model.borrow().installs.is_empty(),
        "the check used the version cached at startup: {:?}",
        model.borrow().installs
    );

    // A committed-but-unrecorded rootfs: the bus still names the old release,
    // the record committed the new one. Reconciliation publishes it; nothing
    // installs.
    version(client, OLD)?;
    let model = Model {
        observation: settled(&format!("{NEW}.swu"), NEW),
        running: NEW.to_string(),
        index: index(NEW),
        ..Default::default()
    };
    let model = Rc::new(RefCell::new(model));
    let mut dev = Scripted { model: Rc::clone(&model) };
    let mut svc = service(&dir, Component::Mdb);
    svc.cfg.channel = Some(Channel::Nightly);
    svc.start(&mut bus, &mut dev);
    let published = published_version(client)?;
    check!(
        published == NEW,
        "published version={published:?}, want the committed {NEW:?}"
    );
    check!(
        ota(client, Component::Mdb, "status")?.as_deref() == Some("idle"),
        "status={:?}, want idle",
        ota(client, Component::Mdb, "status")?
    );
    check!(
        model.borrow().installs.is_empty(),
        "the committed rootfs was re-installed"
    );
    record(trace, Component::Mdb, "idle");

    // --------------------------- 3. pre-/post-commit identity mismatches
    steps.push("a post-commit boot commits exactly once and publishes idle".into());
    version(client, NEW)?;
    let model = Model {
        observation: pending(&format!("{OLD}.swu"), &format!("{NEW}.swu"), OLD, NEW),
        running: NEW.to_string(),
        ..Default::default()
    };
    let model = Rc::new(RefCell::new(model));
    let mut dev = Scripted { model: Rc::clone(&model) };
    let mut svc = service(&dir, Component::Mdb);
    svc.cfg.channel = Some(Channel::Nightly);
    svc.start(&mut bus, &mut dev);
    check!(
        model.borrow().commits == vec![NEW.to_string()],
        "commits={:?}, want exactly one verified commit",
        model.borrow().commits
    );
    check!(
        ota(client, Component::Mdb, "status")?.as_deref() == Some("idle"),
        "status={:?}, want idle",
        ota(client, Component::Mdb, "status")?
    );
    check!(model.borrow().rollbacks == 0, "a verified commit rolled back");
    record(trace, Component::Mdb, "idle");

    steps.push(
        "a commit-enter whose running version matches neither side is refused, never committed"
            .into(),
    );
    let model = Model {
        observation: pending(&format!("{OLD}.swu"), &format!("{NEW}.swu"), OLD, NEW),
        running: "9.9.9".to_string(),
        ..Default::default()
    };
    let model = Rc::new(RefCell::new(model));
    let mut dev = Scripted { model: Rc::clone(&model) };
    let mut svc = service(&dir, Component::Mdb);
    svc.cfg.channel = Some(Channel::Nightly);
    svc.start(&mut bus, &mut dev);
    check!(
        model.borrow().commits.is_empty(),
        "an unverifiable identity was committed"
    );
    check!(
        model.borrow().rollbacks == 0,
        "an unverifiable identity was silently rolled back"
    );
    check!(
        ota(client, Component::Mdb, "error")?.as_deref() == Some("recovery-failed"),
        "error={:?}",
        ota(client, Component::Mdb, "error")?
    );
    record(trace, Component::Mdb, "error");

    // ------------------------------- 4. stale DBC activation is finalised
    steps.push(
        "a DBC activation attempted in an earlier boot rolls back, publishes idle, never reboots"
            .into(),
    );
    let attempt = dir.join("dbc-activation-attempt");
    dbcstate::save(
        &attempt,
        &ActivationAttempt::new(format!("{NEW}.swu"), "boot-old"),
    )
    .map_err(|e| Fail::new(format!("save activation attempt: {e}")))?;
    version(client, OLD)?;
    let model = Model {
        observation: pending(&format!("{OLD}.swu"), &format!("{NEW}.swu"), OLD, NEW),
        running: OLD.to_string(),
        ..Default::default()
    };
    let model = Rc::new(RefCell::new(model));
    let mut dev = Scripted { model: Rc::clone(&model) };
    let mut svc = service(&dir, Component::Dbc);
    svc.start(&mut bus, &mut dev);
    check!(
        model.borrow().rollbacks == 1,
        "rollbacks={}, want the stale activation finalised",
        model.borrow().rollbacks
    );
    check!(
        dbcstate::load(&attempt)
            .map_err(|e| Fail::new(format!("read activation attempt: {e}")))?
            .is_none(),
        "the activation attempt was not cleared"
    );
    check!(
        ota(client, Component::Dbc, "status")?.as_deref() == Some("idle"),
        "status={:?}, want idle",
        ota(client, Component::Dbc, "status")?
    );
    check!(
        take_queue(&mut bus, "scooter:power")?.is_empty(),
        "a rolled-back activation requested a reboot"
    );
    record(trace, Component::Dbc, "idle");

    Ok(())
}

// ---------------------------------------------------------------- registration

/// Installed-version and single-flight guard scenarios.
/// OTA-20).
pub static SCENARIOS: &[Scenario] = &[Scenario {
    id: "OTA-20",
    title: "installed-version races: refresh boundaries, single-flight operation, pending identity",
    layer: Layer::H2,
    hw: Hw::N,
    corpus: true,
    settings_toml: || String::new(),
    run: ota_20,
}];
