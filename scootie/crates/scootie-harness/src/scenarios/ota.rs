//! OTA-01…OTA-10 — the update service.
//!
//! The unit under test is `scootie_update::Service`, driven in-process against
//! the real `scootie-broker` process (with its own bus client) and the harness
//! `Devices` facade standing in for the release index (HTTP),
//! the `swupdate` install, the U-Boot boot region and the peer push — so the
//! download budget, the 3-minute standby dwell and the boot guard are exercised
//! on the virtual clock with no sleep. Nothing about the service is mocked: the
//! inhibitor set, the command queues and the `ota` hash are read back out of the
//! real broker.
//!
//! The physical half — the real HTTP transfer, the `swupdate` run, the U-Boot
//! region — is the H3 row set in `HARDWARE-CHECKLIST.md`, deferred. The SSH
//! transfer itself is proven by `scootie_update::peer` with a stub
//! `sshd` (its own test) and by the absence of any listener in the unit.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};

use scootie_bus::broker::Val;
use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_update::bus::SET_POWER_INHIBITS;
use scootie_update::config::{Channel, Component, ServiceConfig};
use scootie_update::device::{
    DeviceError, Release, ReleaseIndex, UpdateObservation, UpdatePhase, UpdateState,
    UpdateTransport,
};
use scootie_update::swupdate::SourceKind;
use scootie_update::Service;

use crate::check;
use crate::scenario::{Ctx, Fail, Hw, Layer, Scenario};
use crate::trace::TraceEvent;

// ------------------------------------------------------------------- the stub

/// The scripted transport: every network/HTTP/block-device action is read out of
/// the `Devices` inputs and every action it performs is recorded there.
///
/// Inputs (`devices.inject`), all optional unless stated:
/// * `ota:index:fail` — `1` makes the release index fetch fail (OTA-08).
/// * `ota:release:<channel>` — `tag|variant|asset_name|asset_url|size|sha256`.
/// * `ota:file:<path>` — the local file's size (absent = not there, OTA-07).
/// * `ota:sha256:<path>` — the digest `verify_sha256` observes (OTA-02/OTA-07).
/// * `ota:download:fail` — `1` makes the next download step fail (OTA-08).
/// * `ota:download:chunk` — bytes per step (default 1 MiB).
/// * `ota:install:fail` / `ota:install:too-large` — install failures (OTA-08).
/// * `ota:install:needs-commit` / `ota:install:needs-reboot` /
///   `ota:install:pending-version` — the durable install record (OTA-09).
/// * `ota:commit:fail` — the commit gate's commit failure (OTA-09).
/// * `ota:boot:uptodate` — default `1` (boot assets current); `ota:boot:write-fail`.
struct ScriptedTransport<'a> {
    dev: &'a crate::Devices,
    /// Bytes downloaded per URL, so a step sequence is stateful.
    progress: RefCell<BTreeMap<String, (u64, u64)>>,
}

impl<'a> ScriptedTransport<'a> {
    fn new(dev: &'a crate::Devices) -> ScriptedTransport<'a> {
        ScriptedTransport {
            dev,
            progress: RefCell::new(BTreeMap::new()),
        }
    }

    fn flag(&self, key: &str) -> bool {
        self.dev.input(key).as_deref() == Some("1")
    }

    fn text(&self, key: &str) -> Option<String> {
        self.dev.input(key)
    }

    /// The scripted record's observation for an explicit phase, read from the
    /// `ota:install:*` inputs.
    fn observation(&self, phase: UpdatePhase) -> UpdateObservation {
        let committed_artifact = self.text("ota:install:committed-artifact").unwrap_or_default();
        let pending_artifact = self.text("ota:install:pending-artifact").unwrap_or_default();
        UpdateObservation {
            phase,
            committed_version: version_token(&committed_artifact),
            pending_version: self
                .text("ota:install:pending-version")
                .unwrap_or_else(|| version_token(&pending_artifact)),
            committed_artifact,
            pending_artifact,
        }
    }
}

/// The version token a scripted artifact identity carries
/// (`nightly-20260201-bbb.swu` is `nightly-20260201-bbb`).
fn version_token(artifact: &str) -> String {
    let stem = artifact.rsplit('/').next().unwrap_or(artifact);
    stem.strip_suffix(".swu").unwrap_or(stem).to_string()
}

impl UpdateTransport for ScriptedTransport<'_> {
    fn release_index(&mut self) -> Result<ReleaseIndex, DeviceError> {
        self.dev.record("ota:index", "fetch");
        if self.flag("ota:index:fail") {
            return Err(DeviceError::Network("scripted index failure".into()));
        }
        let mut index = ReleaseIndex::default();
        for channel in ["stable", "testing", "nightly"] {
            let Some(spec) = self.text(&format!("ota:release:{channel}")) else {
                continue;
            };
            // `;`-separated entries, ascending by tag; the last is the newest.
            // Each entry is `tag|variant|asset_name|asset_url|size|sha256`.
            let releases: Vec<Release> = spec
                .split(';')
                .filter(|entry| !entry.trim().is_empty())
                .map(|entry| {
                    let mut parts = entry.split('|');
                    let mut text = || parts.next().unwrap_or_default().to_string();
                    let (tag, variant, asset_name, asset_url, size, sha256) =
                        (text(), text(), text(), text(), text().parse().unwrap_or(0), text());
                    Release {
                        channel: channel.to_string(),
                        tag,
                        variant,
                        asset_name,
                        asset_url,
                        size,
                        sha256,
                    }
                })
                .collect();
            if let Some(latest) = releases.last() {
                index.latest.push(latest.clone());
            }
            if releases.len() > 1 {
                index.per_channel.insert(channel.to_string(), releases);
            }
        }
        Ok(index)
    }

    fn local_file_size(&mut self, path: &str) -> Result<Option<u64>, DeviceError> {
        Ok(self
            .text(&format!("ota:file:{path}"))
            .and_then(|s| s.parse().ok()))
    }

    fn download_open(
        &mut self,
        url: &str,
        _dest: &str,
        resume_from: u64,
    ) -> Result<u64, DeviceError> {
        self.dev.record("ota:download-open", url);
        let total = self
            .text("ota:download:total")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let resume = if resume_from == 0 {
            self.text(&format!("ota:download:resume:{url}"))
                .and_then(|s| s.parse().ok())
                .unwrap_or(0)
        } else {
            resume_from
        };
        self.progress
            .borrow_mut()
            .insert(url.to_string(), (resume, total));
        Ok(total)
    }

    fn download_step(&mut self, url: &str, max_bytes: u64) -> Result<(u64, bool), DeviceError> {
        self.dev.record("ota:download-step", url);
        if self.flag("ota:download:fail") {
            return Err(DeviceError::Network("scripted download failure".into()));
        }
        let chunk = self
            .text("ota:download:chunk")
            .and_then(|s| s.parse().ok())
            .unwrap_or(max_bytes);
        let mut map = self.progress.borrow_mut();
        let entry = map.entry(url.to_string()).or_insert((0, 0));
        entry.0 = (entry.0 + chunk).min(entry.1);
        Ok((entry.0, entry.0 >= entry.1))
    }

    fn verify_sha256(&mut self, path: &str, expected: &str) -> Result<(), DeviceError> {
        self.dev.record("ota:sha256", path);
        let want = expected.strip_prefix("sha256:").unwrap_or(expected);
        match self.text(&format!("ota:sha256:{path}")) {
            Some(actual) if actual != want => {
                Err(DeviceError::ChecksumMismatch(format!("{actual} != {want}")))
            }
            _ => Ok(()),
        }
    }

    fn install(&mut self, artifact: &str, source: SourceKind) -> Result<(), DeviceError> {
        self.dev.record("ota:install", artifact);
        self.dev.record("ota:install-source", source.wire());
        if self.flag("ota:install:too-large") {
            return Err(DeviceError::ArtifactTooLarge("scripted".into()));
        }
        if self.flag("ota:install:fail") {
            return Err(DeviceError::InstallFailed(
                "scripted install failure".into(),
            ));
        }
        Ok(())
    }

    /// The durable install record, scripted.
    ///
    /// `ota:install:state` (+ `running-version`, `committed-artifact`,
    /// `pending-artifact`) is projected exactly as the real transport projects
    /// its record. The two phase flags keep their meaning by translating to
    /// (`phase=NeedsCommit`, running=committed) and (`phase=NeedsCommit`,
    /// running=pending), as the install record specifies.
    fn update_state(&mut self) -> Result<UpdateState, DeviceError> {
        if let Some(phase) = self.text("ota:install:state") {
            let phase = match phase.as_str() {
                "none" => UpdatePhase::NoUpdate,
                "needs-commit" => UpdatePhase::NeedsCommit,
                "inconsistent" => UpdatePhase::Inconsistent,
                other => {
                    return Err(DeviceError::InstallFailed(format!(
                        "scripted install phase {other:?}"
                    )))
                }
            };
            let observation = self.observation(phase);
            let running = self.text("ota:install:running-version").unwrap_or_default();
            return Ok(UpdateState::from_observation(&observation, &running));
        }

        let needs_commit = self.flag("ota:install:needs-commit");
        let needs_reboot = self.flag("ota:install:needs-reboot") && !needs_commit;
        let pending = needs_commit || needs_reboot;
        // Distinct identities when a scenario only specifies the lifecycle
        // phase: an install record names its artifact and version.
        let pending_version = self.text("ota:install:pending-version").unwrap_or_else(|| {
            if pending { "scripted-pending".into() } else { String::new() }
        });
        let committed_version = if needs_reboot { "scripted-committed".into() } else { String::new() };
        let observation = UpdateObservation {
            phase: if pending { UpdatePhase::NeedsCommit } else { UpdatePhase::NoUpdate },
            committed_artifact: committed_version.clone(),
            committed_version,
            pending_artifact: if pending { pending_version.clone() } else { String::new() },
            pending_version: if pending { pending_version.clone() } else { String::new() },
            ..Default::default()
        };
        let running = if needs_commit { pending_version } else { observation.committed_version.clone() };
        Ok(UpdateState::from_observation(&observation, &running))
    }

    fn running_version(&mut self) -> Result<String, DeviceError> {
        // Unspecified scenarios use the version seeded on the bus.
        Ok(self.text("ota:install:running-version").unwrap_or_default())
    }

    fn observe_install(&mut self) -> Result<UpdateObservation, DeviceError> {
        Ok(self.update_state()?.observation)
    }

    fn commit(&mut self, version: &str) -> Result<(), DeviceError> {
        self.dev.record("ota:commit", version);
        if self.flag("ota:commit:fail") {
            return Err(DeviceError::InstallFailed("scripted commit failure".into()));
        }
        Ok(())
    }

    fn rollback(&mut self) -> Result<(), DeviceError> {
        self.dev.record("ota:rollback", "");
        Ok(())
    }

    fn read_boot_id(&mut self) -> Result<String, DeviceError> {
        Ok(self
            .text("ota:boot-id")
            .unwrap_or_else(|| "boot-ota".to_string()))
    }

    /// The gate's probes, scripted: `ota:gate:<name>=0` fails one probe; every
    /// probe passes by default.
    fn probe_gate(
        &mut self,
        _cfg: &scootie_update::config::ServiceConfig,
    ) -> Result<Vec<scootie_update::device::ProbeResult>, DeviceError> {
        Ok(scootie_update::gate::probe_set(|name| {
            self.text(&format!("ota:gate:{name}")).as_deref() != Some("0")
        }))
    }

    fn boot_up_to_date(&mut self) -> Result<bool, DeviceError> {
        Ok(self.text("ota:boot:uptodate").as_deref() != Some("0"))
    }

    /// The packaged boot asset's identity. `ota:boot:asset` scripts it; the
    /// default is a stable id so every boot-update scenario records one (the boot-region
    /// attempt marker requires a verified identity).
    fn boot_asset_identity(&mut self) -> Result<Option<String>, DeviceError> {
        Ok(Some(
            self.text("ota:boot:asset")
                .unwrap_or_else(|| "scripted-boot-asset".to_string()),
        ))
    }

    fn boot_write(&mut self) -> Result<(), DeviceError> {
        self.dev.record("ota:boot-write", "");
        if self.flag("ota:boot:write-fail") {
            return Err(DeviceError::BootWrite("scripted boot write failure".into()));
        }
        Ok(())
    }
}

// ------------------------------------------------------- real HTTP composite

/// OTA-02's real-HTTP leg: the index, download and verify methods are the
/// **shipped** [`scootie_update::http::HttpTransport`]; `install`/`update_state`
/// and the rest stay scripted so the install is observable in `Devices`, exactly
/// the split the shipped binary composes (`bin/scootie-update.rs`).
struct HttpAndScripted<'a> {
    http: scootie_update::http::HttpTransport,
    scripted: ScriptedTransport<'a>,
}

impl UpdateTransport for HttpAndScripted<'_> {
    fn release_index(&mut self) -> Result<ReleaseIndex, DeviceError> {
        self.http.release_index()
    }

    fn local_file_size(&mut self, path: &str) -> Result<Option<u64>, DeviceError> {
        self.scripted.local_file_size(path)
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

    fn install(&mut self, artifact: &str, source: SourceKind) -> Result<(), DeviceError> {
        self.scripted.install(artifact, source)
    }

    fn update_state(&mut self) -> Result<UpdateState, DeviceError> {
        self.scripted.update_state()
    }

    fn running_version(&mut self) -> Result<String, DeviceError> {
        self.scripted.running_version()
    }

    fn observe_install(&mut self) -> Result<UpdateObservation, DeviceError> {
        self.scripted.observe_install()
    }

    fn read_boot_id(&mut self) -> Result<String, DeviceError> {
        self.scripted.read_boot_id()
    }

    fn commit(&mut self, version: &str) -> Result<(), DeviceError> {
        self.scripted.commit(version)
    }

    fn rollback(&mut self) -> Result<(), DeviceError> {
        self.scripted.rollback()
    }

    fn boot_up_to_date(&mut self) -> Result<bool, DeviceError> {
        self.scripted.boot_up_to_date()
    }

    fn boot_asset_identity(&mut self) -> Result<Option<String>, DeviceError> {
        self.scripted.boot_asset_identity()
    }

    fn boot_write(&mut self) -> Result<(), DeviceError> {
        self.scripted.boot_write()
    }
}

/// A loopback HTTP/1.1 fixture origin for that leg: the release documents and
/// the artifact bytes, served from one thread and stopped when the scenario
/// drops it. `Range` is not honoured — the transport's range/restart paths are
/// unit-tested, and this phase downloads into a fresh directory.
struct FixtureServer {
    addr: SocketAddr,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl FixtureServer {
    /// `routes(base)` builds the route table once the port is known, so a
    /// document can name absolute asset URLs on this very origin.
    fn start(routes: impl FnOnce(&str) -> BTreeMap<String, Vec<u8>>) -> FixtureServer {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("fixture addr");
        let routes = routes(&format!("http://{addr}"));
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if flag.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else { continue };
                let mut head = Vec::new();
                let mut chunk = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => head.extend_from_slice(&chunk[..n]),
                    }
                }
                let path = String::from_utf8_lossy(&head)
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .split('?')
                    .next()
                    .unwrap_or("/")
                    .to_string();
                let (status, body) = match routes.get(&path) {
                    Some(body) => ("200 OK", body.clone()),
                    None => ("404 Not Found", Vec::new()),
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        });
        FixtureServer {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    fn base(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for FixtureServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

// ------------------------------------------------------------------ fixtures

fn cfg(component: Component) -> ServiceConfig {
    ServiceConfig::new(component)
}

fn connect(socket: &std::path::Path) -> Result<Client, Fail> {
    Client::connect(socket).map_err(|e| Fail::new(format!("service bus connect: {e}")))
}

fn release(
    dev: &crate::Devices,
    channel: &str,
    tag: &str,
    variant: &str,
    url: &str,
    size: u64,
    sha: &str,
) {
    dev.inject(
        &format!("ota:release:{channel}"),
        &format!("{tag}|{variant}|{tag}.swu|{url}|{size}|{sha}"),
    );
}

fn version(
    client: &mut Client,
    component: Component,
    version: &str,
    variant: &str,
) -> Result<(), Fail> {
    let key = if component == Component::Mdb {
        StateKey::VersionMdb
    } else {
        StateKey::VersionDbc
    };
    client
        .state_push(
            key,
            &[
                ("version_id".to_string(), Val::Text(version.to_string())),
                ("variant_id".to_string(), Val::Text(variant.to_string())),
            ],
        )
        .map_err(|e| Fail::new(format!("seed version: {e}")))?;
    Ok(())
}

fn vehicle(client: &mut Client, state: &str) -> Result<(), Fail> {
    client
        .state_push(
            StateKey::Vehicle,
            &[("state".to_string(), Val::Text(state.to_string()))],
        )
        .map_err(|e| Fail::new(format!("push vehicle: {e}")))?;
    Ok(())
}

fn settings(client: &mut Client, field: &str, value: &str) -> Result<(), Fail> {
    client
        .state_push(
            StateKey::Settings,
            &[(field.to_string(), Val::Text(value.to_string()))],
        )
        .map_err(|e| Fail::new(format!("settings {field}: {e}")))?;
    Ok(())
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

fn ota_field(
    client: &mut Client,
    component: Component,
    name: &str,
) -> Result<Option<String>, Fail> {
    field(client, StateKey::Ota, &format!("{name}:{}", component.wire()))
}

fn take_queue(client: &mut Client, queue: &str) -> Result<Vec<String>, Fail> {
    let mut out = Vec::new();
    loop {
        match client.queue_receive(queue, 1) {
            Ok(Some(p)) => out.push(String::from_utf8_lossy(&p).into_owned()),
            _ => break,
        }
    }
    Ok(out)
}

fn actions(dev: &crate::Devices, line: &str) -> Vec<String> {
    dev.recorded()
        .into_iter()
        .filter(|a| a.line == line)
        .map(|a| a.value)
        .collect()
}

fn next_topic(client: &mut Client, topic: &str) -> Result<Option<String>, Fail> {
    for _ in 0..8 {
        match client.next_notification() {
            Ok(scootie_bus::client::Notification::TopicEntry {
                topic: t, payload, ..
            }) => {
                if t == topic {
                    return Ok(Some(String::from_utf8_lossy(&payload).into_owned()));
                }
            }
            Ok(_) => {}
            Err(e) => return Err(Fail::new(format!("next_notification: {e}"))),
        }
    }
    Ok(None)
}

/// Build a service and the scripted transport bound to the context's devices.
fn service(component: Component) -> Service {
    Service::new(cfg(component))
}

/// Point the boot attempt record at the run's scratch dir: the record is a
/// durable file, never the real `/data/ota` on this host.
fn with_boot_store(svc: &mut Service, dir: &std::path::Path, component: Component) {
    svc.boot_store = scootie_update::boot::Store::at(
        dir.join(format!("boot-attempt-{}.json", component.wire())),
    );
}

/// Drive one virtual-clock step.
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

fn record_state(trace: &mut crate::Trace, component: Component, status: &str) {
    trace.push(TraceEvent::StateSet {
        key: "ota".to_string(),
        field: format!("status:{}", component.wire()),
        value: status.to_string(),
    });
}

/// Model a parked scooter with PM's processed boot-maintenance block.
fn arm_boot(
    dev: &crate::Devices,
    client: &mut Client,
    component: Component,
) -> Result<(), Fail> {
    dev.inject("ota:boot:uptodate", "0");
    vehicle(client, "parked")?;
    client
        .state_push(
            StateKey::PowerManager,
            &[("state".to_string(), Val::Text("running".into()))],
        )
        .map_err(|e| Fail::new(format!("power-manager: {e}")))?;
    // pm republishes the member it processed; the ack key is the producer's
    // own `power:inhibits` member.
    client
        .state_push(
            StateKey::PowerManagerBusy,
            &[(
                scootie_update::bus::inhibit_member(component, "boot"),
                Val::Text("block".into()),
            )],
        )
        .map_err(|e| Fail::new(format!("busy-services: {e}")))?;
    Ok(())
}

// ------------------------------------------------------------------ scenarios

/// OTA-01 — the channel is the settings override, then the CLI, then the one the
/// installed version names.
fn ota_01(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    let dev: &crate::Devices = devices;
    version(client, Component::Mdb, "nightly-20260101-aaa", "mdb")?;
    release(
        dev,
        "nightly",
        "nightly-20260201-bbb",
        "mdb",
        "https://idx/nightly.swu",
        4096,
        "",
    );
    release(
        dev,
        "stable",
        "v1.2.0",
        "mdb",
        "https://idx/stable.swu",
        2048,
        "",
    );

    steps.push("installed nightly, no override: the version names the channel".into());
    let mut bus = connect(&socket)?;
    let mut svc = service(Component::Mdb);
    let mut devt = ScriptedTransport::new(dev);
    svc.start(&mut bus, &mut devt);
    send(client, "scooter:update:mdb", "check-now")?;
    drive(&mut svc, &mut bus, &mut devt, &clock, 1_000);
    let target = ota_field(client, Component::Mdb, "update-version")?;
    check!(
        target.as_deref() == Some("nightly-20260201-bbb"),
        "auto-detected channel picked {target:?}, want the nightly release"
    );
    record_state(trace, Component::Mdb, "downloading");

    steps.push("settings updates.mdb.channel = stable wins over the installed version".into());
    settings(client, "updates.mdb.channel", "stable")?;
    let mut svc2 = service(Component::Mdb);
    let mut devt2 = ScriptedTransport::new(dev);
    svc2.start(&mut bus, &mut devt2);
    send(client, "scooter:update:mdb", "check-now")?;
    drive(&mut svc2, &mut bus, &mut devt2, &clock, 1_000);
    let target = ota_field(client, Component::Mdb, "update-version")?;
    check!(
        target.as_deref() == Some("v1.2.0"),
        "settings channel picked {target:?}, want the stable release"
    );
    Ok(())
}

/// OTA-02 — idle with a newer release, `check-now` → `downloading` and progress.
fn ota_02(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        dir,
        ..
    } = ctx;
    let dev: &crate::Devices = devices;
    version(client, Component::Mdb, "nightly-20260101-aaa", "mdb")?;
    release(
        dev,
        "nightly",
        "nightly-20260201-bbb",
        "mdb",
        "https://idx/nightly.swu",
        3_145_728,
        "",
    );
    dev.inject("ota:download:total", "3145728");

    let mut bus = connect(&socket)?;
    let mut svc = service(Component::Mdb);
    let mut devt = ScriptedTransport::new(dev);
    svc.start(&mut bus, &mut devt);
    send(client, "scooter:update:mdb", "check-now")?;
    // `pump` (not `advance`) so the pre-step state is observed: the check enters
    // `downloading` and publishes the totals before any bytes move.
    svc.pump(&mut bus, &mut devt);

    let status = ota_field(client, Component::Mdb, "status")?;
    check!(
        status.as_deref() == Some("downloading"),
        "status={status:?}, want downloading"
    );
    let total = ota_field(client, Component::Mdb, "download-total")?;
    check!(
        total.as_deref() == Some("3145728"),
        "download-total={total:?}"
    );
    let bytes = ota_field(client, Component::Mdb, "download-bytes")?;
    check!(
        bytes.as_deref() == Some("0"),
        "download-bytes={bytes:?} before a step"
    );
    record_state(trace, Component::Mdb, "downloading");

    steps.push("one download step publishes bytes and progress".into());
    drive(&mut svc, &mut bus, &mut devt, &clock, 1_000);
    let bytes = ota_field(client, Component::Mdb, "download-bytes")?;
    let progress = ota_field(client, Component::Mdb, "download-progress")?;
    check!(
        bytes.as_deref() == Some("1048576"),
        "download-bytes={bytes:?}, want 1048576"
    );
    check!(
        progress.as_deref() == Some("33"),
        "download-progress={progress:?}, want 33"
    );

    // The channel-index download must verify the release manifest's `sha256`
    // before the artifact is staged/accepted. The manifest carried by the
    // index is the source of truth here, not a `#sha256=` command suffix.
    // The digest below is a literal this scenario publishes.
    let manifest_sha = "9f2c1a4e7b8d0f3c5e6a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60";
    let staged = "/data/ota/mdb/nightly-20260201-bbb.swu";
    release(
        dev,
        "nightly",
        "nightly-20260201-bbb",
        "mdb",
        "https://idx/nightly.swu",
        3_145_728,
        manifest_sha,
    );
    dev.inject(&format!("ota:sha256:{staged}"), manifest_sha);

    steps.push("a completed channel download verifies the manifest sha256, then installs".into());
    let mut svc_ok = service(Component::Mdb);
    let mut devt_ok = ScriptedTransport::new(dev);
    svc_ok.start(&mut bus, &mut devt_ok);
    send(client, "scooter:update:mdb", "check-now")?;
    for _ in 0..3 {
        drive(&mut svc_ok, &mut bus, &mut devt_ok, &clock, 1_000);
    }
    check!(
        actions(dev, "ota:sha256").contains(&staged.to_string()),
        "the manifest sha256 was never verified: {:?}",
        actions(dev, "ota:sha256")
    );
    check!(
        actions(dev, "ota:install").iter().any(|a| a == staged),
        "the verified artifact was not installed: {:?}",
        actions(dev, "ota:install")
    );
    let err = ota_field(client, Component::Mdb, "error")?;
    check!(
        err.as_deref().unwrap_or("").is_empty(),
        "a matching manifest digest produced error={err:?}"
    );
    record_state(trace, Component::Mdb, "pending-reboot");

    steps.push("a tampered channel artifact is refused, not installed (the check is real)".into());
    dev.inject(
        &format!("ota:sha256:{staged}"),
        "0000000000000000000000000000000000000000000000000000000000000000",
    );
    let mut svc_bad = service(Component::Mdb);
    let mut devt_bad = ScriptedTransport::new(dev);
    svc_bad.start(&mut bus, &mut devt_bad);
    send(client, "scooter:update:mdb", "check-now")?;
    for _ in 0..3 {
        drive(&mut svc_bad, &mut bus, &mut devt_bad, &clock, 1_000);
    }
    let err = ota_field(client, Component::Mdb, "error")?;
    check!(
        err.as_deref() == Some("checksum-mismatch"),
        "error={err:?}, want checksum-mismatch"
    );
    check!(
        actions(dev, "ota:install").len() == 1,
        "a tampered channel artifact reached the install: {:?}",
        actions(dev, "ota:install")
    );
    record_state(trace, Component::Mdb, "error");

    // The same download/install orchestration, now over the shipped transport:
    // index and bytes come from a loopback origin, only the install stays scripted.
    steps.push(
        "the real HttpTransport fetches the index and artifact over loopback, then installs"
            .into(),
    );
    let tag = "nightly-20260301-ddd";
    let asset = "scootie-mdb-nightly-20260301-ddd.swu";
    let body: Vec<u8> = (0..2 * 1024 * 1024u32)
        .map(|i| (i % 251) as u8)
        .collect();
    let digest: String = {
        use sha2::Digest;
        sha2::Sha256::digest(&body)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    };
    let document = |base: &str| {
        format!(
            r#"{{"tag_name":"{tag}","name":"{tag}","published_at":"2026-03-01T00:00:00Z","prerelease":true,"assets":[{{"name":"{asset}","size":{},"url":"{base}/{asset}","sha256":"{digest}"}}]}}"#,
            body.len()
        )
    };
    let server = FixtureServer::start(|base| {
        let release = document(base);
        let mut routes = BTreeMap::new();
        routes.insert(
            "/latest.json".to_string(),
            format!(r#"{{"nightly":{release}}}"#).into_bytes(),
        );
        routes.insert(
            "/nightly.json".to_string(),
            format!("[{release}]").into_bytes(),
        );
        routes.insert(format!("/{asset}"), body.clone());
        routes
    });
    let dl_dir = dir.join("ota-http");
    std::fs::create_dir_all(&dl_dir).map_err(|e| Fail::new(format!("download dir: {e}")))?;
    let mut cfg = ServiceConfig::new(Component::Mdb);
    cfg.channel = Some(Channel::Nightly);
    cfg.releases_url = server.base();
    cfg.download_dir = dl_dir.to_string_lossy().into_owned();

    let installs_before = actions(dev, "ota:install").len();
    let mut svc_http = Service::new(cfg);
    let mut devt_http = HttpAndScripted {
        http: scootie_update::http::HttpTransport::new(server.base(), "mdb"),
        scripted: ScriptedTransport::new(dev),
    };
    svc_http.start(&mut bus, &mut devt_http);
    send(client, "scooter:update:mdb", "check-now")?;
    svc_http.pump(&mut bus, &mut devt_http);

    let status = ota_field(client, Component::Mdb, "status")?;
    check!(
        status.as_deref() == Some("downloading"),
        "real HTTP: status={status:?}, want downloading"
    );
    let total = ota_field(client, Component::Mdb, "download-total")?;
    check!(
        total.as_deref() == Some(body.len().to_string().as_str()),
        "real HTTP: download-total={total:?}, want {}",
        body.len()
    );
    let bytes = ota_field(client, Component::Mdb, "download-bytes")?;
    check!(
        bytes.as_deref() == Some("0"),
        "real HTTP: download-bytes={bytes:?} before a step"
    );
    record_state(trace, Component::Mdb, "downloading");

    drive(&mut svc_http, &mut bus, &mut devt_http, &clock, 1_000);
    let bytes = ota_field(client, Component::Mdb, "download-bytes")?;
    let progress = ota_field(client, Component::Mdb, "download-progress")?;
    check!(
        bytes.as_deref() == Some("1048576"),
        "real HTTP: download-bytes={bytes:?}, want 1048576 after one 1 MiB step"
    );
    check!(
        progress.as_deref() == Some("50"),
        "real HTTP: download-progress={progress:?}, want 50"
    );

    drive(&mut svc_http, &mut bus, &mut devt_http, &clock, 1_000);
    let artifact = dl_dir.join(asset).to_string_lossy().into_owned();
    check!(
        std::fs::read(&artifact).ok().as_deref() == Some(body.as_slice()),
        "real HTTP: the downloaded artifact is not the served bytes"
    );
    let installs = actions(dev, "ota:install");
    check!(
        installs.len() == installs_before + 1 && installs.last() == Some(&artifact),
        "real HTTP: installs={installs:?}, want one install of {artifact}"
    );
    let status = ota_field(client, Component::Mdb, "status")?;
    check!(
        status.as_deref() == Some("pending-reboot"),
        "real HTTP: status={status:?}, want pending-reboot after the install"
    );
    let err = ota_field(client, Component::Mdb, "error")?;
    check!(
        err.as_deref().unwrap_or("").is_empty(),
        "real HTTP: error={err:?}"
    );
    record_state(trace, Component::Mdb, "pending-reboot");
    Ok(())
}

/// OTA-03 — the update method is the plan's, never a setting: the release's own
/// SWU (delta) whenever the plan can use it, and a release with no delta asset
/// is refused when it also publishes no full SWU — never silently served the
/// wrong image. There is no `updates.<c>.method` key any more.
fn ota_03(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        ..
    } = ctx;
    let dev: &crate::Devices = devices;
    version(client, Component::Mdb, "nightly-20260101-aaa", "mdb")?;
    // The release publishes its delta SWU (and, in the index, its .zck).
    dev.inject(
        "ota:release:nightly",
        "nightly-20260201-bbb|mdb|nightly-20260201-bbb.swu|https://idx/nightly-20260201-bbb.swu|4096|",
    );
    dev.inject("ota:download:total", "4096");
    let mut bus = connect(&socket)?;

    steps.push("the removed method key is not a setting any more".into());
    // Revision 9 dropped `updates.<c>.method`; the broker refuses the write, so
    // a device that still carries the value in its TOML cannot affect the plan.
    let refused = client
        .state_push(
            StateKey::Settings,
            &[(
                "updates.mdb.method".to_string(),
                Val::Text("full".to_string()),
            )],
        )
        .err();
    check!(
        refused.is_some(),
        "the broker accepted the removed updates.mdb.method key"
    );

    steps.push("the plan installs the release's own SWU (delta)".into());
    let mut svc = service(Component::Mdb);
    let mut devt = ScriptedTransport::new(dev);
    svc.start(&mut bus, &mut devt);
    send(client, "scooter:update:mdb", "check-now")?;
    drive(&mut svc, &mut bus, &mut devt, &clock, 1_000);
    let method = ota_field(client, Component::Mdb, "update-method")?;
    check!(
        method.as_deref() == Some("delta"),
        "update-method={method:?}, want delta (the plan's choice)"
    );
    let installed = actions(dev, "ota:install");
    check!(
        installed.iter().any(|a| a.ends_with("nightly-20260201-bbb.swu")),
        "the delta plan did not install the release's own SWU: {installed:?}"
    );
    check!(
        installed.iter().all(|a| !a.ends_with(".full.swu")),
        "the full SWU was installed although the delta could be used: {installed:?}"
    );

    steps.push("a release with no delta assets is refused; there is no full-SWU fallback".into());
    dev.inject(
        "ota:release:nightly",
        "nightly-20260203-ccc|mdb|nightly-20260203-ccc.swu|https://idx/nightly-20260203-ccc.img|4096|",
    );
    let before = actions(dev, "ota:install").len();
    let mut svc2 = service(Component::Mdb);
    let mut devt2 = ScriptedTransport::new(dev);
    svc2.start(&mut bus, &mut devt2);
    send(client, "scooter:update:mdb", "check-now")?;
    drive(&mut svc2, &mut bus, &mut devt2, &clock, 1_000);
    let err = ota_field(client, Component::Mdb, "error")?;
    check!(
        err.as_deref() == Some("download-failed"),
        "error={err:?}, want the plan's refusal"
    );
    check_eq(actions(dev, "ota:install").len(), before, "installs after refusal")?;
    Ok(())
}

/// OTA-04 — an install in progress holds a **block** in `power:inhibits`, and
/// releases it when the write is done.
fn ota_04(ctx: &mut Ctx) -> Result<(), Fail> {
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
    version(client, Component::Mdb, "nightly-20260101-aaa", "mdb")?;

    let mut bus = connect(&socket)?;
    let mut svc = service(Component::Mdb);
    svc.cfg.boot_update = true;
    with_boot_store(&mut svc, &dir, Component::Mdb);
    let mut devt = ScriptedTransport::new(dev);
    svc.start(&mut bus, &mut devt);

    // Supply the processed PM acknowledgement before advancing the guard.
    arm_boot(dev, client, Component::Mdb)?;
    clock.advance(1_000_000);
    svc.advance_to(clock.now_ms(), &mut bus, &mut devt);

    steps.push("the boot install is armed: a persistent block is held".into());
    let member = scootie_update::bus::inhibit_member(Component::Mdb, "boot");
    let held = client
        .set_has(SET_POWER_INHIBITS, &member)
        .map_err(|e| Fail::new(format!("set_has: {e}")))?;
    check!(
        held,
        "the boot install did not hold a `power:inhibits` block"
    );
    let all = client
        .set_all(SET_POWER_INHIBITS)
        .map_err(|e| Fail::new(format!("set_all: {e}")))?;
    check!(all.iter().any(|m| m == &member), "held set={all:?}");
    check!(
        actions(dev, "ota:boot-write").is_empty(),
        "the boot region was written before the block was observable"
    );
    record_state(trace, Component::Mdb, "installing");

    steps.push("the write lands and the block is released".into());
    clock.advance(1_000);
    svc.advance_to(clock.now_ms(), &mut bus, &mut devt);
    check!(
        !actions(dev, "ota:boot-write").is_empty(),
        "the boot region was never written"
    );
    let held = client
        .set_has(SET_POWER_INHIBITS, &member)
        .map_err(|e| Fail::new(format!("set_has: {e}")))?;
    check!(
        !held,
        "the boot power block was not released after the write"
    );
    let status = ota_field(client, Component::Mdb, "status")?;
    check!(
        status.as_deref() == Some("pending-reboot"),
        "status={status:?}"
    );
    record_state(trace, Component::Mdb, "pending-reboot");
    Ok(())
}

/// OTA-05 — an MDB update installed, the vehicle in `stand-by` for three
/// minutes, then `scooter:power reboot`.
fn ota_05(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    let dev: &crate::Devices = devices;
    version(client, Component::Mdb, "nightly-20260101-aaa", "mdb")?;
    release(
        dev,
        "nightly",
        "nightly-20260201-bbb",
        "mdb",
        "https://idx/nightly.swu",
        4096,
        "",
    );
    dev.inject("ota:download:total", "4096");
    vehicle(client, "stand-by")?;

    let mut bus = connect(&socket)?;
    let mut svc = service(Component::Mdb);
    let mut devt = ScriptedTransport::new(dev);
    svc.start(&mut bus, &mut devt);
    send(client, "scooter:update:mdb", "check-now")?;
    drive(&mut svc, &mut bus, &mut devt, &clock, 1_000);
    // Finish the download and the install.
    for _ in 0..4 {
        drive(&mut svc, &mut bus, &mut devt, &clock, 1_000);
    }
    check!(
        !actions(dev, "ota:install").is_empty(),
        "the update never installed"
    );
    let status = ota_field(client, Component::Mdb, "status")?;
    check!(
        status.as_deref() == Some("pending-reboot"),
        "status={status:?}"
    );
    record_state(trace, Component::Mdb, "pending-reboot");
    check!(
        take_queue(client, "scooter:power")?.is_empty(),
        "the reboot fired before the standby dwell"
    );

    steps.push("after three minutes in stand-by the MDB reboots".into());
    clock.advance(180_000);
    svc.advance_to(clock.now_ms(), &mut bus, &mut devt);
    let cmds = take_queue(client, "scooter:power")?;
    check!(
        cmds.iter().any(|c| c == "reboot"),
        "scooter:power={cmds:?}, want reboot"
    );
    trace.push(TraceEvent::QueuePush {
        queue: "scooter:power".to_string(),
        payload: "reboot".to_string(),
    });
    Ok(())
}

/// OTA-06 — a DBC update installs, reports `pending-reboot`, and raises no
/// active trigger: it applies on the next natural power-on.
fn ota_06(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    let dev: &crate::Devices = devices;
    version(client, Component::Dbc, "nightly-20260101-aaa", "dbc")?;
    release(
        dev,
        "nightly",
        "nightly-20260201-bbb",
        "dbc",
        "https://idx/dbc.swu",
        4096,
        "",
    );
    dev.inject("ota:download:total", "4096");
    vehicle(client, "stand-by")?;

    let mut bus = connect(&socket)?;
    let mut svc = service(Component::Dbc);
    let mut devt = ScriptedTransport::new(dev);
    svc.start(&mut bus, &mut devt);
    send(client, "scooter:update:dbc", "check-now")?;
    drive(&mut svc, &mut bus, &mut devt, &clock, 1_000);
    for _ in 0..4 {
        drive(&mut svc, &mut bus, &mut devt, &clock, 1_000);
    }
    let status = ota_field(client, Component::Dbc, "status")?;
    check!(
        status.as_deref() == Some("pending-reboot"),
        "status={status:?}, want pending-reboot"
    );
    record_state(trace, Component::Dbc, "pending-reboot");

    steps.push("no active trigger: the DBC waits for the next power-on".into());
    clock.advance(600_000);
    svc.advance_to(clock.now_ms(), &mut bus, &mut devt);
    check!(
        take_queue(client, "scooter:power")?.is_empty(),
        "the DBC raised a reboot trigger; it must apply on the next power-on"
    );
    Ok(())
}

/// OTA-07 — a local file and a URL install, with the checksum verified.
fn ota_07(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    let dev: &crate::Devices = devices;
    let file = "/data/ota/mdb/staged.swu";
    dev.inject(&format!("ota:file:{file}"), "4096");
    dev.inject(&format!("ota:sha256:{file}"), "abc123");

    steps.push("update-from-file with a matching sha256 installs".into());
    let mut bus = connect(&socket)?;
    let mut svc = service(Component::Mdb);
    let mut devt = ScriptedTransport::new(dev);
    svc.start(&mut bus, &mut devt);
    send(
        client,
        "scooter:update:mdb",
        &format!("update-from-file:{file}#sha256=abc123"),
    )?;
    drive(&mut svc, &mut bus, &mut devt, &clock, 1_000);
    check!(
        !actions(dev, "ota:sha256").is_empty(),
        "the checksum was not verified"
    );
    let installed = actions(dev, "ota:install");
    check!(
        installed.iter().any(|a| a == file),
        "the local artifact was not installed: {installed:?}"
    );
    let status = ota_field(client, Component::Mdb, "status")?;
    check!(
        status.as_deref() == Some("pending-reboot"),
        "status={status:?}"
    );
    record_state(trace, Component::Mdb, "pending-reboot");

    steps.push("a mismatched sha256 is refused".into());
    dev.inject(&format!("ota:sha256:{file}"), "wrong");
    // A fresh service, so the phase is Idle again.
    let mut svc2 = service(Component::Mdb);
    let mut devt2 = ScriptedTransport::new(dev);
    svc2.start(&mut bus, &mut devt2);
    send(
        client,
        "scooter:update:mdb",
        &format!("update-from-file:{file}#sha256=abc123"),
    )?;
    drive(&mut svc2, &mut bus, &mut devt2, &clock, 1_000);
    let err = ota_field(client, Component::Mdb, "error")?;
    check!(
        err.as_deref() == Some("checksum-mismatch"),
        "error={err:?}, want checksum-mismatch"
    );
    record_state(trace, Component::Mdb, "error");

    steps.push("an http url downloads, verifies and installs".into());
    let url = "https://idx/remote.swu";
    dev.inject("ota:download:total", "2048");
    dev.inject(
        &format!("ota:sha256:{}", "/data/ota/mdb/remote.swu"),
        "def456",
    );
    let mut svc3 = service(Component::Mdb);
    let mut devt3 = ScriptedTransport::new(dev);
    svc3.start(&mut bus, &mut devt3);
    send(
        client,
        "scooter:update:mdb",
        &format!("update-from-url:{url}#sha256=def456"),
    )?;
    drive(&mut svc3, &mut bus, &mut devt3, &clock, 1_000);
    for _ in 0..3 {
        drive(&mut svc3, &mut bus, &mut devt3, &clock, 1_000);
    }
    check!(
        actions(dev, "ota:install")
            .iter()
            .any(|a| a.ends_with("remote.swu")),
        "the downloaded artifact was not installed"
    );
    Ok(())
}

/// OTA-08 — every phase's failure publishes `status=error` with its code, and an
/// `ota:errors` entry.
fn ota_08(ctx: &mut Ctx) -> Result<(), Fail> {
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
    version(client, Component::Mdb, "nightly-20260101-aaa", "mdb")?;
    release(
        dev,
        "nightly",
        "nightly-20260201-bbb",
        "mdb",
        "https://idx/nightly.swu",
        4096,
        "",
    );
    dev.inject("ota:download:total", "4096");
    client
        .topic_subscribe("ota:errors", 0)
        .map_err(|e| Fail::new(format!("topic_subscribe: {e}")))?;

    steps.push("an invalid release tag for the channel".into());
    release(
        dev,
        "nightly",
        "bogus-1.0",
        "mdb",
        "https://idx/nightly.swu",
        4096,
        "",
    );
    let mut bus = connect(&socket)?;
    let mut svc = service(Component::Mdb);
    let mut devt = ScriptedTransport::new(dev);
    svc.start(&mut bus, &mut devt);
    send(client, "scooter:update:mdb", "check-now")?;
    drive(&mut svc, &mut bus, &mut devt, &clock, 1_000);
    let err = ota_field(client, Component::Mdb, "error")?;
    check!(
        err.as_deref() == Some("invalid-release-tag"),
        "error={err:?}"
    );
    record_state(trace, Component::Mdb, "error");

    steps.push("a download failure".into());
    release(
        dev,
        "nightly",
        "nightly-20260201-bbb",
        "mdb",
        "https://idx/nightly.swu",
        4096,
        "",
    );
    dev.inject("ota:download:fail", "1");
    let mut svc2 = service(Component::Mdb);
    let mut devt2 = ScriptedTransport::new(dev);
    svc2.start(&mut bus, &mut devt2);
    send(client, "scooter:update:mdb", "check-now")?;
    drive(&mut svc2, &mut bus, &mut devt2, &clock, 1_000);
    drive(&mut svc2, &mut bus, &mut devt2, &clock, 1_000);
    let err = ota_field(client, Component::Mdb, "error")?;
    check!(
        err.as_deref() == Some("download-failed"),
        "error={err:?}, want download-failed"
    );

    steps.push("an install failure".into());
    // The stream carries an `error` entry with a documented code (the field
    // level code set is asserted above; the entry corroborates it).
    let entry = next_topic(client, "ota:errors")?;
    let entry = entry.unwrap_or_default();
    check!(
        entry.contains("\"event\":\"error\"")
            && [
                "invalid-release-tag",
                "download-failed",
                "install-failed",
                "reboot-failed"
            ]
            .iter()
            .any(|c| entry.contains(c)),
        "ota:errors entry={entry:?}"
    );
    dev.inject("ota:download:fail", "0");
    dev.inject("ota:install:fail", "1");
    let mut svc3 = service(Component::Mdb);
    let mut devt3 = ScriptedTransport::new(dev);
    svc3.start(&mut bus, &mut devt3);
    send(client, "scooter:update:mdb", "check-now")?;
    drive(&mut svc3, &mut bus, &mut devt3, &clock, 1_000);
    for _ in 0..3 {
        drive(&mut svc3, &mut bus, &mut devt3, &clock, 1_000);
    }
    let err = ota_field(client, Component::Mdb, "error")?;
    check!(
        err.as_deref() == Some("install-failed"),
        "error={err:?}, want install-failed"
    );

    steps.push("a reboot trigger that cannot be delivered is reported, not swallowed".into());
    // Drive a fresh MDB service to pending-reboot on the live bus, then take the
    // bus down: the reboot push cannot reach `scooter:power` and the service must
    // report `reboot-failed` instead of discarding the failed send.
    dev.inject("ota:install:fail", "0");
    vehicle(client, "stand-by")?;
    let mut svc4 = service(Component::Mdb);
    let mut devt4 = ScriptedTransport::new(dev);
    svc4.start(&mut bus, &mut devt4);
    send(client, "scooter:update:mdb", "check-now")?;
    drive(&mut svc4, &mut bus, &mut devt4, &clock, 1_000);
    for _ in 0..3 {
        drive(&mut svc4, &mut bus, &mut devt4, &clock, 1_000);
    }
    let status = ota_field(client, Component::Mdb, "status")?;
    check!(
        status.as_deref() == Some("pending-reboot"),
        "status={status:?}"
    );
    // The bus goes down for the service: a client whose peer has already closed,
    // so its next send fails the way a dead bus does.
    let mut dead = closed_bus(&dir)?;
    clock.advance(180_000);
    svc4.advance_to(clock.now_ms(), &mut dead, &mut devt4);
    let code = svc4.last_error().map(|(c, _)| c.clone());
    check!(
        code.as_deref() == Some("reboot-failed"),
        "last_error code={code:?}, want reboot-failed"
    );
    check!(
        take_queue(client, "scooter:power")?.is_empty(),
        "a reboot was queued despite the failed trigger"
    );
    record_state(trace, Component::Mdb, "error");

    steps.push("a delivered reboot trigger does not publish reboot-failed".into());
    // The same flow on a live bus: the trigger lands and no `reboot-failed` is
    // produced (the failure is reported only when the push actually fails).
    let mut svc5 = service(Component::Mdb);
    let mut devt5 = ScriptedTransport::new(dev);
    svc5.start(&mut bus, &mut devt5);
    send(client, "scooter:update:mdb", "check-now")?;
    drive(&mut svc5, &mut bus, &mut devt5, &clock, 1_000);
    for _ in 0..3 {
        drive(&mut svc5, &mut bus, &mut devt5, &clock, 1_000);
    }
    clock.advance(180_000);
    svc5.advance_to(clock.now_ms(), &mut bus, &mut devt5);
    let cmds = take_queue(client, "scooter:power")?;
    check!(
        cmds.iter().any(|c| c == "reboot"),
        "scooter:power={cmds:?}, want reboot"
    );
    check!(
        svc5.last_error().is_none(),
        "a delivered reboot reported {:?}",
        svc5.last_error()
    );
    let err = ota_field(client, Component::Mdb, "error")?;
    check!(err.as_deref() != Some("reboot-failed"), "error={err:?}");
    Ok(())
}

/// A bus client whose peer has already gone away: a private unix socket the
/// scenario binds, connects to, and then drops the accepted end of. The next
/// call sees the connection close and fails — the way a live bus fails — while
/// the real `scootie-broker` (and the scenario's own client) stay up. Not a
/// second bus: no broker answers on it.
fn closed_bus(dir: &std::path::Path) -> Result<Client, Fail> {
    // Short name: a UDS path is bounded by SUN_LEN, and this must stay within it
    // for any base dir the broker's own `bus.sock` already fits.
    let path = dir.join("dead");
    let _ = std::fs::remove_file(&path);
    let listener = std::os::unix::net::UnixListener::bind(&path)
        .map_err(|e| Fail::new(format!("bind closed bus: {e}")))?;
    let client =
        Client::connect(&path).map_err(|e| Fail::new(format!("connect closed bus: {e}")))?;
    // Accept and drop the server half: the client's peer is closed.
    drop(
        listener
            .accept()
            .map_err(|e| Fail::new(format!("accept closed bus: {e}")))?,
    );
    Ok(client)
}

/// OTA-09 — the boot-region update fails closed on guard order, is serialised
/// with the rootfs, and rolls back on a commit-gate failure.
fn ota_09(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let gate_dir = ctx.dir.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    let dev: &crate::Devices = devices;
    version(client, Component::Mdb, "nightly-20260101-aaa", "mdb")?;
    let mut bus = connect(&socket)?;

    steps.push("a pending rootfs defers the boot write entirely".into());
    dev.inject("ota:boot:uptodate", "0");
    dev.inject("ota:install:needs-reboot", "1");
    let mut svc = service(Component::Mdb);
    svc.cfg.boot_update = true;
    with_boot_store(&mut svc, &gate_dir, Component::Mdb);
    let mut devt = ScriptedTransport::new(dev);
    svc.start(&mut bus, &mut devt);
    clock.advance(1_000);
    svc.advance_to(clock.now_ms(), &mut bus, &mut devt);
    check!(
        actions(dev, "ota:boot-write").is_empty(),
        "the boot region was written while the rootfs was unsettled"
    );
    // The pending rootfs is recovered as `pending-reboot`; the boot write is
    // deferred until it settles (serialised with the rootfs).
    let status = ota_field(client, Component::Mdb, "status")?;
    check!(
        status.as_deref() == Some("pending-reboot"),
        "status={status:?}"
    );
    record_state(trace, Component::Mdb, "pending-reboot");

    steps.push("an unacked block fails closed: no write, no held member".into());
    vehicle(client, "parked")?;
    dev.inject("ota:install:needs-reboot", "0");
    dev.inject("ota:boot:uptodate", "0");
    client
        .state_push(
            StateKey::PowerManager,
            &[("state".to_string(), Val::Text("suspending".into()))],
        )
        .map_err(|e| Fail::new(format!("power-manager: {e}")))?;
    let mut svc2 = service(Component::Mdb);
    svc2.cfg.boot_update = true;
    with_boot_store(&mut svc2, &gate_dir, Component::Mdb);
    let mut devt2 = ScriptedTransport::new(dev);
    svc2.start(&mut bus, &mut devt2);
    clock.advance(1_000);
    svc2.advance_to(clock.now_ms(), &mut bus, &mut devt2);
    // Arming is asynchronous: let the missing acknowledgement time out.
    clock.advance(scootie_update::service::BOOT_GUARD_TIMEOUT_MS + 1_000);
    svc2.advance_to(clock.now_ms(), &mut bus, &mut devt2);
    check!(
        actions(dev, "ota:boot-write").is_empty(),
        "the boot region was written without pm's acknowledgement"
    );
    let held = client
        .set_has(SET_POWER_INHIBITS, &scootie_update::bus::inhibit_member(Component::Mdb, "boot"))
        .map_err(|e| Fail::new(format!("set_has: {e}")))?;
    check!(!held, "the block was left held after the guard failed");

    steps.push("with the guard satisfied the write runs once".into());
    arm_boot(dev, client, Component::Mdb)?;
    let mut svc3 = service(Component::Mdb);
    svc3.cfg.boot_update = true;
    with_boot_store(&mut svc3, &gate_dir, Component::Mdb);
    let mut devt3 = ScriptedTransport::new(dev);
    svc3.start(&mut bus, &mut devt3);
    clock.advance(1_000);
    svc3.advance_to(clock.now_ms(), &mut bus, &mut devt3);
    clock.advance(1_000);
    svc3.advance_to(clock.now_ms(), &mut bus, &mut devt3);
    check_eq(actions(dev, "ota:boot-write").len(), 1, "boot writes")?;

    steps.push("a commit-gate failure rolls back the trial install".into());
    dev.inject("ota:boot:uptodate", "1");
    dev.inject("ota:install:needs-commit", "1");
    dev.inject("ota:install:pending-version", "nightly-20260201-bbb");
    dev.inject("ota:commit:fail", "1");
    let rollbacks_before = actions(dev, "ota:rollback").len();
    let mut svc4 = service(Component::Mdb);
    svc4.cfg.commit_gate = Some(true);
    svc4.gate_store = scootie_update::commitgate::Store::at(
        gate_dir.join("commit-gate-mdb.json"),
        gate_dir.join("commit-gate-quarantine-mdb.json"),
    );
    let mut devt4 = ScriptedTransport::new(dev);
    svc4.start(&mut bus, &mut devt4);
    check_eq(
        actions(dev, "ota:rollback").len(),
        rollbacks_before + 1,
        "rollbacks after a failed commit",
    )?;
    let err = ota_field(client, Component::Mdb, "error")?;
    check!(
        err.as_deref() == Some("commit-gate-rollback"),
        "error={err:?}"
    );
    let cmds = take_queue(client, "scooter:power")?;
    check!(
        cmds.iter().any(|c| c == "reboot"),
        "the rollback did not request a reboot: {cmds:?}"
    );
    record_state(trace, Component::Mdb, "error");
    Ok(())
}

/// OTA-10 — the DBC update lifecycle: `start-dbc`/`complete-dbc` on
/// `scooter:update`, and the DBC deferring while `vehicle.dbc-updating`.
///
/// The vehicle half is live: `scootie-vehicle` consumes `scooter:update`
/// (`consts.rs` `Q_UPDATE`), latches the `vehicle.dbc-updating` flag with the
/// two-timeout watchdog, holds the dashboard power rail and publishes
/// `vehicle.dbc-updating` (`service.rs` `dbc_update_start` /
/// `publish_dbc_updating`) rather than adding a separate `updating` FSM state.
/// This scenario asserts the update-service half (the commands it sends, and
/// its reading of `dbc-updating`); the vehicle's own side is scenario VS-13.
fn ota_10(ctx: &mut Ctx) -> Result<(), Fail> {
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
    version(client, Component::Dbc, "nightly-20260101-aaa", "dbc")?;
    let file = "/data/ota/dbc/staged.swu";
    dev.inject(&format!("ota:file:{file}"), "8192");
    let mut bus = connect(&socket)?;

    steps.push("a DBC install brackets itself with start-dbc / complete-dbc".into());
    let mut svc = service(Component::Dbc);
    let mut devt = ScriptedTransport::new(dev);
    svc.start(&mut bus, &mut devt);
    send(
        client,
        "scooter:update:dbc",
        &format!("update-from-file:{file}"),
    )?;
    drive(&mut svc, &mut bus, &mut devt, &clock, 1_000);
    let lifecycle = take_queue(client, "scooter:update")?;
    check!(
        lifecycle.iter().any(|c| c == "start-dbc"),
        "scooter:update={lifecycle:?}, want start-dbc"
    );
    check!(
        lifecycle.iter().any(|c| c == "complete-dbc"),
        "scooter:update={lifecycle:?}, want the paired complete-dbc"
    );
    trace.push(TraceEvent::QueuePush {
        queue: "scooter:update".to_string(),
        payload: "start-dbc".to_string(),
    });

    steps.push("the DBC rootfs install hold is the installer's block, released on complete".into());
    let install_member = scootie_update::bus::inhibit_member(Component::Dbc, "install");
    check!(
        install_member == "install:dbc",
        "the DBC install member is {install_member:?}, want the vehicle's install:dbc"
    );
    check!(
        !client
            .set_has(SET_POWER_INHIBITS, &install_member)
            .map_err(|e| Fail::new(format!("set_has: {e}")))?,
        "the install:dbc block survived complete-dbc"
    );

    steps
        .push("a pump on the DBC instance leaves the vehicle's start-dbc on scooter:update".into());
    // The update service is publish-only on the shared queue: pumping here must
    // not eat the item the MDB vehicle service consumes (`redis_handlers.go`).
    send(client, "scooter:update", "start-dbc")?;
    svc.pump(&mut bus, &mut devt);
    let survived = take_queue(client, "scooter:update")?;
    check_eq(
        survived
            .iter()
            .filter(|c| c.as_str() == "start-dbc")
            .count(),
        1,
        "start-dbc survived a DBC pump",
    )?;
    check!(
        survived.len() == 1,
        "scooter:update after the pump={survived:?}, want exactly one start-dbc"
    );

    steps.push(
        "check-now on scooter:update:dbc is consumed exactly once by the DBC instance".into(),
    );
    let mut probe = service(Component::Dbc);
    let mut probe_dev = ScriptedTransport::new(dev);
    probe.start(&mut bus, &mut probe_dev);
    let checks_before = actions(dev, "ota:index").len();
    send(client, "scooter:update:dbc", "check-now")?;
    probe.pump(&mut bus, &mut probe_dev);
    probe.pump(&mut bus, &mut probe_dev);
    check_eq(
        actions(dev, "ota:index").len(),
        checks_before + 1,
        "check-now must run once, not once per pump",
    )?;
    let left = take_queue(client, "scooter:update:dbc")?;
    check!(
        left.is_empty(),
        "scooter:update:dbc still holds {left:?} after the pump"
    );

    steps.push("the DBC defers its boot update while vehicle.dbc-updating is set".into());
    client
        .state_push(
            StateKey::Vehicle,
            &[("dbc-updating".to_string(), Val::Text("true".into()))],
        )
        .map_err(|e| Fail::new(format!("dbc-updating: {e}")))?;
    // Satisfy every other boot guard (the pm acknowledgement) so the only thing
    // that can hold the write back is the DBC lifecycle flag.
    arm_boot(dev, client, Component::Dbc)?;
    let before = actions(dev, "ota:boot-write").len();
    let mut svc2 = service(Component::Dbc);
    svc2.cfg.boot_update = true;
    with_boot_store(&mut svc2, &dir, Component::Dbc);
    let mut devt2 = ScriptedTransport::new(dev);
    svc2.start(&mut bus, &mut devt2);
    clock.advance(1_000);
    svc2.advance_to(clock.now_ms(), &mut bus, &mut devt2);
    check_eq(
        actions(dev, "ota:boot-write").len(),
        before,
        "boot writes while dbc-updating",
    )?;

    steps.push("clearing dbc-updating lets the same guarded write land".into());
    // The control: with the identical pm-acknowledged setup the write runs once
    // `dbc-updating` is clear, so the deferral above is caused by that flag and
    // not by the missing acknowledgement.
    client
        .state_push(
            StateKey::Vehicle,
            &[("dbc-updating".to_string(), Val::Text("false".into()))],
        )
        .map_err(|e| Fail::new(format!("dbc-updating: {e}")))?;
    arm_boot(dev, client, Component::Dbc)?;
    let mut svc3 = service(Component::Dbc);
    svc3.cfg.boot_update = true;
    with_boot_store(&mut svc3, &dir, Component::Dbc);
    let mut devt3 = ScriptedTransport::new(dev);
    svc3.start(&mut bus, &mut devt3);
    clock.advance(1_000);
    svc3.advance_to(clock.now_ms(), &mut bus, &mut devt3);
    clock.advance(1_000);
    svc3.advance_to(clock.now_ms(), &mut bus, &mut devt3);
    check_eq(actions(dev, "ota:boot-write").len(), before, "boot write before lifecycle acknowledgement")?;
    let requested = take_queue(client, "scooter:update")?;
    check!(requested.iter().any(|c| c == "start-dbc"), "missing boot start-dbc: {requested:?}");
    client.state_push(StateKey::Vehicle, &[("dbc-updating".into(), Val::Text("true".into()))])
        .map_err(|e| Fail::new(format!("acknowledge boot lifecycle: {e}")))?;
    clock.advance(1_000);
    svc3.advance_to(clock.now_ms(), &mut bus, &mut devt3);
    let completed = take_queue(client, "scooter:update")?;
    check!(completed.iter().any(|c| c == "complete-dbc"), "missing boot complete-dbc: {completed:?}");
    check_eq(
        actions(dev, "ota:boot-write").len(),
        before + 1,
        "boot writes after dbc-updating cleared",
    )?;

    steps.push("the DBC lifecycle seam is live in scootie-vehicle".into());
    // `scootie-vehicle` consumes `scooter:update` `start-dbc`, latches the
    // `vehicle.dbc-updating` flag + watchdog and holds the dashboard rail
    // (its own VS-13), publishing `vehicle.dbc-updating`; that half is asserted
    // in the vehicle service. Recorded here so the cross-crate seam stays visible
    // in the run.
    trace.push(TraceEvent::StateSet {
        key: "vehicle".to_string(),
        field: "dbc-updating".to_string(),
        value: "true".to_string(),
    });
    Ok(())
}

fn check_eq(got: usize, want: usize, what: &str) -> Result<(), Fail> {
    check!(got == want, "{what}: got {got}, want {want}");
    Ok(())
}

/// OTA-21 — the DBC's clean-halt request is consumed, not acked and ignored.
///
/// vehicle-service publishes `dbc:command poweroff` before it cuts the
/// dashboard rail; the DBC updater consumes it, stops taking work and `sync`s
/// the persistent store. An MDB instance on the same board must not consume a
/// request addressed to the DBC.
fn ota_21(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        ..
    } = ctx;
    let dev: &crate::Devices = devices;

    steps.push("a DBC updater starts and has seen no halt request".into());
    let mut bus = connect(&socket)?;
    let mut svc = service(Component::Dbc);
    let mut devt = ScriptedTransport::new(dev);
    svc.start(&mut bus, &mut devt);
    check!(!svc.dbc_poweroff_seen(), "a fresh DBC updater claimed a poweroff");

    steps.push("the MDB vehicle service sends the clean halt".into());
    client
        .queue_send("dbc:command", b"poweroff")
        .map_err(|e| Fail::new(format!("queue_send dbc:command: {e}")))?;
    drive(&mut svc, &mut bus, &mut devt, &clock, 0);
    check!(
        svc.dbc_poweroff_seen(),
        "the DBC updater did not consume dbc:command poweroff"
    );

    steps.push("an MDB instance does not consume a DBC-addressed request".into());
    let mut mdb = service(Component::Mdb);
    mdb.start(&mut bus, &mut ScriptedTransport::new(dev));
    client
        .queue_send("dbc:command", b"poweroff")
        .map_err(|e| Fail::new(format!("queue_send dbc:command: {e}")))?;
    drive(&mut mdb, &mut bus, &mut ScriptedTransport::new(dev), &clock, 0);
    check!(
        !mdb.dbc_poweroff_seen(),
        "the MDB instance consumed the DBC's halt request"
    );
    Ok(())
}

// ---------------------------------------------------------------- registration

/// The rows this unit owns, in catalogue order.
pub static SCENARIOS: &[Scenario] = &[
    Scenario {
        id: "OTA-01",
        title: "channel: settings override, CLI, then the installed version's channel",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || String::new(),
        run: ota_01,
    },
    Scenario {
        id: "OTA-02",
        title: "check-now on a newer release -> downloading with progress published; the manifest sha256 is verified before install",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: ota_02,
    },
    Scenario {
        id: "OTA-03",
        title: "update method: the plan installs the release's SWU (delta); there is no method setting",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || String::new(),
        run: ota_03,
    },
    Scenario {
        id: "OTA-04",
        title: "an install in progress holds a block in power:inhibits",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || String::new(),
        run: ota_04,
    },
    Scenario {
        id: "OTA-05",
        title: "MDB update installed + 3 min stand-by -> scooter:power reboot",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: ota_05,
    },
    Scenario {
        id: "OTA-06",
        title: "DBC update installed -> pending-reboot, applied on the next power-on",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: || String::new(),
        run: ota_06,
    },
    Scenario {
        id: "OTA-07",
        title: "update-from-file / update-from-url install, checksum verified",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || String::new(),
        run: ota_07,
    },
    Scenario {
        id: "OTA-08",
        title: "a failure at any phase -> status=error with its code on ota:errors",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || String::new(),
        run: ota_08,
    },
    Scenario {
        id: "OTA-09",
        title: "boot update fails closed on guard order; commit-gate failure rolls back",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: ota_09,
    },
    Scenario {
        id: "OTA-10",
        title: "DBC lifecycle: start-dbc / complete-dbc; boot deferral while dbc-updating",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || String::new(),
        run: ota_10,
    },
    Scenario {
        id: "OTA-21",
        title: "dbc:command poweroff is consumed by the DBC updater (store flush before the rail cut), never by the MDB",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || String::new(),
        run: ota_21,
    },
];
