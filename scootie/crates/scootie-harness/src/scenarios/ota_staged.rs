//! OTA-14 — staged install (`apply-staged-updates`).
//!
//! A `.swu` staged in the component's dir (`/data/ota/mdb` here) by the
//! installer or over SSH; `scootie-update` discovers the dir itself and
//! installs it when the path-free command `apply-staged-updates` arrives on
//! `scooter:update:<component>`. The staged artifacts are real `.swu` files and
//! only the `swupdate` install write is scripted.
//!
//! The drops pin the contract:
//!
//! 1. one newer image staged: it is installed **once** (one `swupdate` run, one
//!    reboot) and the one `apply-staged-updates` is consumed exactly once;
//! 2. two newer images staged: the set is ambiguous, so it is refused whole —
//!    nothing is installed;
//! 3. nothing newer than the running version: `staged-noop` — terminal, not
//!    `idle` — and nothing installed;
//! 4. a partial transfer (`*.swu.part`) is not an installable image.
//!
//! No step ever queues or needs `check-now`: the update service's release index
//! is never fetched (`staged:index` stays empty), because discovery is local.
//! There is one install per drop: no chain is resolved and nothing is assembled.

use std::fs;
use std::path::Path;

use scootie_bus::broker::Val;
use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;

use scootie_update::config::Component;
use scootie_update::device::{
    DeviceError, ReleaseIndex, UpdateObservation, UpdateState, UpdateTransport,
};
use scootie_update::swupdate::SourceKind;
use scootie_update::Service;

use crate::check;
use crate::scenario::{Ctx, Fail, Hw, Layer, Scenario};
use crate::trace::TraceEvent;

/// The running image and the releases above it.
const TAGS: [&str; 4] = [
    "nightly-20260101-aaa",
    "nightly-20260105-bbb",
    "nightly-20260109-ccc",
    "nightly-20260115-ddd",
];

/// The queue the drop's command rides.
const UPDATE_QUEUE_MDB: &str = "scooter:update:mdb";

// ---------------------------------------------------------------- fixtures

fn swu_name(tag: &str) -> String {
    format!("scootie-mdb-{tag}.swu")
}

/// A staged `.swu`'s bytes. The install itself is the board seam, so the payload
/// only has to be distinguishable per release.
fn swu_bytes(seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
    (0..8 * 1024)
        .map(|_| {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (x >> 33) as u8
        })
        .collect()
}

struct Fixtures {
    swus: Vec<Vec<u8>>,
}

fn build_fixtures() -> Fixtures {
    Fixtures {
        swus: (0..TAGS.len())
            .map(|i| swu_bytes(100 + i as u64))
            .collect(),
    }
}

// --------------------------------------------------------- update-side seam

/// The update transport: the staged files are the shipped listing; only the
/// `swupdate` install write is recorded.
struct StagedTransport<'a> {
    dev: &'a crate::Devices,
}

impl UpdateTransport for StagedTransport<'_> {
    fn release_index(&mut self) -> Result<ReleaseIndex, DeviceError> {
        // Reaching here would mean the staged path synthesised a check.
        self.dev.record("staged:index", "fetch");
        Ok(ReleaseIndex::default())
    }
    fn local_file_size(&mut self, path: &str) -> Result<Option<u64>, DeviceError> {
        Ok(fs::metadata(path).ok().map(|m| m.len()))
    }
    fn download_open(&mut self, _url: &str, _dest: &str, _r: u64) -> Result<u64, DeviceError> {
        unreachable!("a staged drop never downloads")
    }
    fn download_step(&mut self, _url: &str, _max: u64) -> Result<(u64, bool), DeviceError> {
        unreachable!("a staged drop never downloads")
    }
    fn verify_sha256(&mut self, path: &str, expected: &str) -> Result<(), DeviceError> {
        // A staged drop carries no index digest; if one is ever supplied, the
        // real check is the shipped transport's.
        self.dev.record("staged:sha256", path);
        let _ = expected;
        Ok(())
    }
    fn install(&mut self, artifact: &str, source: SourceKind) -> Result<(), DeviceError> {
        self.dev.record("staged:install", artifact);
        self.dev.record("staged:source", source.wire());
        Ok(())
    }
    fn update_state(&mut self) -> Result<UpdateState, DeviceError> {
        Ok(UpdateState::default())
    }
    fn observe_install(&mut self) -> Result<UpdateObservation, DeviceError> {
        Ok(UpdateObservation::default())
    }
    fn read_boot_id(&mut self) -> Result<String, DeviceError> {
        Ok("boot-1".into())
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
    fn list_staged(&mut self, dir: &str) -> Result<Vec<String>, DeviceError> {
        scootie_update::staged::list(dir)
            .map_err(|e| DeviceError::Missing(format!("cannot read staged updates in {dir}: {e}")))
    }
}

// ---------------------------------------------------------------- scaffolding

fn connect(socket: &Path) -> Result<Client, Fail> {
    Client::connect(socket).map_err(|e| Fail::new(format!("service bus connect: {e}")))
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

fn ota(client: &mut Client, name: &str) -> Result<Option<String>, Fail> {
    let h = client
        .state_get(StateKey::Ota)
        .map_err(|e| Fail::new(format!("state_get(ota): {e}")))?;
    Ok(h.get(&scootie_update::bus::field(name, Component::Mdb))
        .map(|v| v.to_string()))
}

fn actions(dev: &crate::Devices, line: &str) -> Vec<String> {
    dev.recorded()
        .into_iter()
        .filter(|a| a.line == line)
        .map(|a| a.value)
        .collect()
}

fn update_cfg(dl: &Path) -> scootie_update::config::ServiceConfig {
    let mut cfg = scootie_update::config::ServiceConfig::new(Component::Mdb);
    cfg.download_dir = dl.to_string_lossy().into_owned();
    cfg
}

/// Stage one file the way the installer or an operator over SSH does.
fn stage(dl: &Path, name: &str, bytes: &[u8]) -> Result<(), Fail> {
    fs::create_dir_all(dl).map_err(|e| Fail::new(format!("mkdir {}: {e}", dl.display())))?;
    fs::write(dl.join(name), bytes).map_err(|e| Fail::new(format!("write {name}: {e}")))?;
    Ok(())
}

/// Queue the path-free command that announces a staged drop.
fn apply_staged(client: &mut Client) -> Result<(), Fail> {
    client
        .queue_send(UPDATE_QUEUE_MDB, b"apply-staged-updates")
        .map_err(|e| Fail::new(format!("queue_send: {e}")))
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

/// The queue must be empty after the service consumed the one command: a second
/// copy would be handled twice (two installs) or left behind.
fn queue_drained(client: &mut Client) -> Result<bool, Fail> {
    Ok(client
        .queue_receive(UPDATE_QUEUE_MDB, 1)
        .map_err(|e| Fail::new(format!("queue_receive: {e}")))?
        .is_none())
}

fn record(trace: &mut crate::Trace, status: &str) {
    trace.push(TraceEvent::StateSet {
        key: "ota".to_string(),
        field: "status:mdb".to_string(),
        value: status.to_string(),
    });
}

// ------------------------------------------------------------------ scenario

/// OTA-14 — a staged drop is discovered and installed by the service; an
/// ambiguous set is refused whole; nothing newer is `staged-noop`; no
/// `check-now` is ever needed.
fn ota_14(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let root = ctx.dir.clone();
    let dl = root.join("data/ota/mdb");
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    let dev: &crate::Devices = devices;
    let fixtures = build_fixtures();

    // ---------------------------------------------------------- single drop
    version(client, TAGS[0])?;
    // Startup installs nothing from the cache, so the service is simply up
    // before the drop arrives; only the queued command installs it.
    let mut bus = connect(&socket)?;
    let mut devt = StagedTransport { dev };
    let mut svc = Service::new(update_cfg(&dl));
    svc.start(&mut bus, &mut devt);

    steps.push(format!(
        "installed {}; a staged drop of the single newer image {}",
        TAGS[0],
        swu_name(TAGS[1])
    ));
    steps.push("the drop queues apply-staged-updates on scooter:update:mdb".into());
    stage(&dl, &swu_name(TAGS[1]), &fixtures.swus[1])?;
    apply_staged(client)?;

    let staged = dl.join(swu_name(TAGS[1]));
    for _ in 0..3 {
        drive(&mut svc, &mut bus, &mut devt, &clock, 1_000);
    }
    let installs = actions(dev, "staged:install");
    check!(
        installs.len() == 1,
        "installs={installs:?}, want exactly one (one queue payload)"
    );
    check!(
        installs[0] == staged.to_string_lossy(),
        "installed {} instead of the staged image",
        installs[0]
    );
    check!(
        actions(dev, "staged:source") == vec!["local-file".to_string()],
        "the staged install did not record the local-file source: {:?}",
        actions(dev, "staged:source")
    );
    check!(
        ota(client, "status")?.as_deref() == Some("pending-reboot"),
        "status={:?}",
        ota(client, "status")?
    );
    check!(
        ota(client, "update-method")?.as_deref() == Some("full"),
        "update-method={:?}, want full for a staged image",
        ota(client, "update-method")?
    );
    check!(queue_drained(client)?, "the staged command was left on the queue");
    record(trace, "pending-reboot");

    // ------------------------------------------------------- ambiguous drop
    steps.push(format!(
        "running {}; a staged drop of two newer images is ambiguous and refused whole",
        TAGS[1]
    ));
    version(client, TAGS[1])?;
    let mut svc2 = Service::new(update_cfg(&dl));
    let mut devt2 = StagedTransport { dev };
    svc2.start(&mut bus, &mut devt2);
    stage(&dl, &swu_name(TAGS[2]), &fixtures.swus[2])?;
    stage(&dl, &swu_name(TAGS[3]), &fixtures.swus[3])?;
    apply_staged(client)?;

    for _ in 0..3 {
        drive(&mut svc2, &mut bus, &mut devt2, &clock, 1_000);
    }
    let installs = actions(dev, "staged:install");
    check!(
        installs.len() == 1,
        "installs={installs:?}, want only the single-drop install"
    );
    check!(
        ota(client, "error")?.as_deref() == Some("staged-updates-refused"),
        "error={:?}, want the ambiguity refusal",
        ota(client, "error")?
    );
    check!(
        queue_drained(client)?,
        "the ambiguous command was left on the queue"
    );
    record(trace, "error");

    // ------------------------------------------------------- nothing newer
    steps.push(format!(
        "running {} with only older images staged: staged-noop, nothing installed",
        TAGS[3]
    ));
    version(client, TAGS[3])?;
    let mut svc3 = Service::new(update_cfg(&dl));
    let mut devt3 = StagedTransport { dev };
    svc3.start(&mut bus, &mut devt3);
    apply_staged(client)?;
    for _ in 0..3 {
        drive(&mut svc3, &mut bus, &mut devt3, &clock, 1_000);
    }
    check!(
        ota(client, "status")?.as_deref() == Some("staged-noop"),
        "status={:?}, want staged-noop",
        ota(client, "status")?
    );
    check!(
        ota(client, "error")?.as_deref() == Some(""),
        "error={:?}, want empty",
        ota(client, "error")?
    );
    check!(
        actions(dev, "staged:install").len() == 1,
        "an install ran with nothing newer staged"
    );

    // ----------------------------------------------------- partial transfer
    steps.push(
        "a partial transfer (*.swu.part) is not an installable image".to_string(),
    );
    fs::write(dl.join("scootie-mdb-nightly-20260120-eee.swu.part"), b"partial")
        .map_err(|e| Fail::new(format!("write partial transfer: {e}")))?;
    let mut svc4 = Service::new(update_cfg(&dl));
    let mut devt4 = StagedTransport { dev };
    svc4.start(&mut bus, &mut devt4);
    apply_staged(client)?;
    for _ in 0..3 {
        drive(&mut svc4, &mut bus, &mut devt4, &clock, 1_000);
    }
    check!(
        actions(dev, "staged:install").len() == 1,
        "a partial transfer was installed: {:?}",
        actions(dev, "staged:install")
    );

    // Discovery is local in every step: the channel index was never fetched,
    // so no `check-now` was required or synthesised.
    check!(
        actions(dev, "staged:index").is_empty(),
        "the release index was fetched: {:?}",
        actions(dev, "staged:index")
    );
    record(trace, "staged-noop");
    Ok(())
}

// ---------------------------------------------------------------- registration

pub static SCENARIOS: &[Scenario] = &[Scenario {
    id: "OTA-14",
    title: "a staged drop is planned, refused, installed or no-op'd without check-now",
    layer: Layer::H2,
    hw: Hw::N,
    corpus: true,
    settings_toml: || String::new(),
    run: ota_14,
}];
