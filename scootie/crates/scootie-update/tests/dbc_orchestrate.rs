//! MDB-orchestrated DBC OTA checks: preflight, dashboard wake/watch, stale
//! power-off cleanup, persistent DBC state cache, and MDB reboot gating.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use scootie_bus::broker::Val;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_harness::broker_proc::{broker_binary, BrokerProc};
use scootie_harness::{default_base_dir, unique_run_dir};
use scootie_update::bus::{
    inhibit_member, update_queue, CMD_DASHBOARD_OFF, CMD_DASHBOARD_ON, CMD_REBOOT, Q_HARDWARE,
    Q_POWER, SET_POWER_INHIBITS,
};
use scootie_update::config::{Component, ServiceConfig};
use scootie_update::dbcstate::{self, DbcSnapshot};
use scootie_update::device::{DeviceError, Release, ReleaseIndex, UpdateState, UpdateTransport};
use scootie_update::service::{DBC_ACTIVITY_TIMEOUT_MS, STANDBY_REBOOT_MS};
use scootie_update::swupdate::SourceKind;
use scootie_update::Service;

const MDB_RUNNING: &str = "nightly-20261213-aaa";
const DBC_RUNNING: &str = "nightly-20261213-aaa";
const NEW_TAG: &str = "nightly-20261214-bbb";

fn release(channel: &str, tag: &str, board: &str) -> Release {
    Release {
        channel: channel.into(),
        tag: tag.into(),
        variant: board.into(),
        asset_name: format!("scootie-{board}-{tag}.swu"),
        asset_url: format!("http://releases/scootie-{board}-{tag}.swu"),
        size: 1024,
        sha256: String::new(),
    }
}

#[derive(Default)]
struct Model {
    index: ReleaseIndex,
    running: String,
    index_calls: u32,
    installs: Vec<String>,
}

struct Scripted {
    model: Rc<RefCell<Model>>,
}

impl UpdateTransport for Scripted {
    fn release_index(&mut self) -> Result<ReleaseIndex, DeviceError> {
        let mut m = self.model.borrow_mut();
        m.index_calls += 1;
        Ok(m.index.clone())
    }
    fn local_file_size(&mut self, _path: &str) -> Result<Option<u64>, DeviceError> {
        Ok(Some(1024))
    }
    fn download_open(&mut self, _u: &str, _d: &str, _r: u64) -> Result<u64, DeviceError> {
        Ok(1024)
    }
    fn download_step(&mut self, _u: &str, _m: u64) -> Result<(u64, bool), DeviceError> {
        Ok((1024, true))
    }
    fn verify_sha256(&mut self, _p: &str, _e: &str) -> Result<(), DeviceError> {
        Ok(())
    }
    fn install(&mut self, swu: &str, _s: SourceKind) -> Result<(), DeviceError> {
        self.model.borrow_mut().installs.push(swu.to_string());
        Ok(())
    }
    fn update_state(&mut self) -> Result<UpdateState, DeviceError> {
        Ok(UpdateState {
            running_version: self.model.borrow().running.clone(),
            ..Default::default()
        })
    }
    fn commit(&mut self, _v: &str) -> Result<(), DeviceError> {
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

struct Rig {
    _broker: BrokerProc,
    dir: PathBuf,
    client: scootie_bus::client::Client,
    svc: Service,
    dev: Scripted,
}

impl Rig {
    fn new(index: ReleaseIndex) -> Rig {
        Self::new_with(index, |_| {})
    }

    fn new_with(index: ReleaseIndex, seed: impl FnOnce(&mut scootie_bus::client::Client)) -> Rig {
        let bin = broker_binary(None)
            .expect("scootie-broker not built\nrepro: cargo build -p scootie-bus");
        let dir = unique_run_dir(&default_base_dir());
        let mut broker = BrokerProc::start(&bin, &dir, "").expect("start broker");
        let mut client = broker
            .connect(Duration::from_secs(10))
            .expect("connect broker");

        client
            .state_push(
                StateKey::VersionMdb,
                &[
                    ("version_id".into(), Val::Text(MDB_RUNNING.into())),
                    ("variant_id".into(), Val::Text("mdb".into())),
                ],
            )
            .expect("seed mdb version");
        client
            .state_push(
                StateKey::Vehicle,
                &[
                    ("state".into(), Val::Text("stand-by".into())),
                    ("dashboard:power".into(), Val::Text("off".into())),
                    ("dbc-updating".into(), Val::Text("false".into())),
                ],
            )
            .expect("seed vehicle");
        seed(&mut client);

        let mut cfg = ServiceConfig::new(Component::Mdb);
        cfg.check_interval_ms = 0;
        cfg.commit_gate = Some(false);
        let mut svc = Service::new(cfg);
        svc.dbc_state_cache_path = dir.join("dbc-state.json");
        svc.activation_attempt_path = dir.join("mdb-activation-attempt");
        svc.gate_store = scootie_update::commitgate::Store::at(
            dir.join("commit-gate.json"),
            dir.join("quarantine.json"),
        );

        let model = Rc::new(RefCell::new(Model {
            index,
            running: MDB_RUNNING.into(),
            ..Model::default()
        }));
        let mut dev = Scripted {
            model: Rc::clone(&model),
        };
        svc.start(&mut client, &mut dev);
        Rig {
            _broker: broker,
            dir,
            client,
            svc,
            dev,
        }
    }

    fn check_now(&mut self, at_ms: u64) {
        self.client
            .queue_send(&update_queue(Component::Mdb), b"check-now")
            .expect("queue check-now");
        self.advance(at_ms);
    }

    fn advance(&mut self, at_ms: u64) {
        self.svc.advance_to(at_ms, &mut self.client, &mut self.dev);
    }

    fn drain(&mut self, queue: &str) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(Some(raw)) = self.client.queue_receive(queue, 1) {
            out.push(String::from_utf8_lossy(&raw).into_owned());
        }
        out
    }

    fn ota_field(&mut self, key: &str) -> Option<String> {
        self.client.state_get(StateKey::Ota).ok().and_then(|h| {
            h.get(key).map(|v| match v {
                Val::Text(t) => t.clone(),
                Val::Int(i) => i.to_string(),
                Val::Bool(b) => b.to_string(),
                Val::Float(f) => f.to_string(),
                Val::Absent => String::new(),
            })
        })
    }

    fn has_inhibit(&mut self, member: &str) -> bool {
        self.client
            .set_has(SET_POWER_INHIBITS, member)
            .unwrap_or(false)
    }
}

fn fresh_mdb_on_cache(
    cache_path: PathBuf,
    index: ReleaseIndex,
    seed: impl FnOnce(&mut scootie_bus::client::Client),
) -> (BrokerProc, scootie_bus::client::Client, Service, Scripted) {
    let bin = broker_binary(None).expect("scootie-broker not built");
    let dir = unique_run_dir(&default_base_dir());
    let mut broker = BrokerProc::start(&bin, &dir, "").expect("start broker");
    let mut client = broker
        .connect(Duration::from_secs(10))
        .expect("connect broker");
    client
        .state_push(
            StateKey::VersionMdb,
            &[
                ("version_id".into(), Val::Text(MDB_RUNNING.into())),
                ("variant_id".into(), Val::Text("mdb".into())),
            ],
        )
        .unwrap();
    client
        .state_push(
            StateKey::Vehicle,
            &[
                ("state".into(), Val::Text("stand-by".into())),
                ("dashboard:power".into(), Val::Text("off".into())),
            ],
        )
        .unwrap();
    seed(&mut client);
    let mut cfg = ServiceConfig::new(Component::Mdb);
    cfg.check_interval_ms = 0;
    cfg.commit_gate = Some(false);
    let mut svc = Service::new(cfg);
    svc.dbc_state_cache_path = cache_path;
    svc.activation_attempt_path = dir.join("mdb-activation-attempt");
    svc.gate_store = scootie_update::commitgate::Store::at(
        dir.join("commit-gate.json"),
        dir.join("quarantine.json"),
    );
    let model = Rc::new(RefCell::new(Model {
        index,
        running: MDB_RUNNING.into(),
        ..Model::default()
    }));
    let mut dev = Scripted { model };
    svc.start(&mut client, &mut dev);
    (broker, client, svc, dev)
}

#[test]
fn up_to_date_dbc_publishes_preflight_without_waking_dashboard() {
    let mut index = ReleaseIndex::default();
    index.latest.push(release("nightly", MDB_RUNNING, "mdb"));
    index
        .peer_latest
        .push(release("nightly", DBC_RUNNING, "dbc"));

    let mut rig = Rig::new_with(index, |c| {
        c.state_push(
            StateKey::VersionDbc,
            &[
                ("version_id".into(), Val::Text(DBC_RUNNING.into())),
                ("variant_id".into(), Val::Text("dbc".into())),
            ],
        )
        .unwrap();
    });

    rig.check_now(1_000);

    assert_eq!(
        rig.ota_field("preflight-result:dbc").as_deref(),
        Some("up-to-date")
    );
    assert_eq!(
        rig.ota_field("preflight-version:dbc").as_deref(),
        Some(DBC_RUNNING)
    );
    assert!(!rig
        .ota_field("preflight-time:dbc")
        .unwrap_or_default()
        .is_empty());
    assert!(rig.drain(Q_HARDWARE).is_empty());
    assert!(rig.drain(&update_queue(Component::Dbc)).is_empty());
    assert!(!rig.svc.is_dbc_orchestrating());
}

#[test]
fn available_dbc_update_on_dbc_channel_wakes_and_times_out_to_off() {
    let mut index = ReleaseIndex::default();
    index.latest.push(release("nightly", MDB_RUNNING, "mdb"));
    index
        .peer_latest
        .push(release("testing", "testing-20261214-ttt", "dbc"));

    let mut rig = Rig::new_with(index, |c| {
        c.state_push(
            StateKey::Settings,
            &[("updates.dbc.channel".into(), Val::Text("testing".into()))],
        )
        .unwrap();
        c.state_push(
            StateKey::VersionDbc,
            &[
                (
                    "version_id".into(),
                    Val::Text("testing-20261213-sss".into()),
                ),
                ("variant_id".into(), Val::Text("dbc".into())),
            ],
        )
        .unwrap();
    });

    rig.check_now(1_000);

    assert_eq!(
        rig.ota_field("preflight-result:dbc").as_deref(),
        Some("available")
    );
    assert_eq!(
        rig.ota_field("preflight-version:dbc").as_deref(),
        Some("testing-20261214-ttt")
    );
    assert_eq!(rig.drain(Q_HARDWARE), vec![CMD_DASHBOARD_ON]);
    assert_eq!(rig.drain(&update_queue(Component::Dbc)), vec!["check-now"]);
    assert!(rig.svc.is_dbc_orchestrating());
    let hold = inhibit_member(Component::Mdb, "dbc-orchestrate");
    assert!(rig.has_inhibit(&hold));

    // Before timeout: dashboard stays on, inhibitor remains held.
    rig.advance(1_000 + DBC_ACTIVITY_TIMEOUT_MS - 1);
    assert!(rig.drain(Q_HARDWARE).is_empty());
    assert!(rig.has_inhibit(&hold));

    // At timeout: dashboard is powered off and inhibitor is released.
    rig.advance(1_000 + DBC_ACTIVITY_TIMEOUT_MS);
    assert_eq!(rig.drain(Q_HARDWARE), vec![CMD_DASHBOARD_OFF]);
    assert!(!rig.svc.is_dbc_orchestrating());
    assert!(!rig.has_inhibit(&hold));
}

#[test]
fn unknown_dbc_version_wakes_dashboard_in_standby() {
    let mut index = ReleaseIndex::default();
    index.latest.push(release("nightly", MDB_RUNNING, "mdb"));
    index.peer_latest.push(release("nightly", NEW_TAG, "dbc"));

    let mut rig = Rig::new(index);
    rig.check_now(1_000);

    assert_eq!(
        rig.ota_field("preflight-result:dbc").as_deref(),
        Some("unknown")
    );
    assert_eq!(
        rig.ota_field("preflight-version:dbc").as_deref(),
        Some(NEW_TAG)
    );
    assert_eq!(rig.drain(Q_HARDWARE), vec![CMD_DASHBOARD_ON]);
    assert_eq!(rig.drain(&update_queue(Component::Dbc)), vec!["check-now"]);
}

#[test]
fn rider_unlock_during_watch_leaves_dashboard_on() {
    let mut index = ReleaseIndex::default();
    index.latest.push(release("nightly", MDB_RUNNING, "mdb"));
    index.peer_latest.push(release("nightly", NEW_TAG, "dbc"));

    let mut rig = Rig::new(index);
    rig.check_now(1_000);
    assert_eq!(rig.drain(Q_HARDWARE), vec![CMD_DASHBOARD_ON]);

    // Rider unlocks before timeout.
    rig.client
        .state_push(
            StateKey::Vehicle,
            &[
                ("state".into(), Val::Text("parked".into())),
                ("dashboard:power".into(), Val::Text("on".into())),
            ],
        )
        .unwrap();
    rig.advance(10_000);
    assert!(!rig.svc.is_dbc_orchestrating());
    assert!(!rig.has_inhibit(&inhibit_member(Component::Mdb, "dbc-orchestrate")));

    // Advancing past the original deadline must never send dashboard:off.
    rig.advance(1_000 + DBC_ACTIVITY_TIMEOUT_MS + 10_000);
    assert!(rig.drain(Q_HARDWARE).is_empty());
}

#[test]
fn failed_dbc_download_after_orchestrated_wake_powers_dashboard_off() {
    let mut index = ReleaseIndex::default();
    index.latest.push(release("nightly", MDB_RUNNING, "mdb"));
    index.peer_latest.push(release("nightly", NEW_TAG, "dbc"));

    let mut rig = Rig::new(index);
    rig.check_now(1_000);
    assert_eq!(rig.drain(Q_HARDWARE), vec![CMD_DASHBOARD_ON]);

    // DBC starts downloading: wake hold is released, download watch stays active.
    rig.client
        .state_push(
            StateKey::Vehicle,
            &[("dashboard:power".into(), Val::Text("on".into()))],
        )
        .unwrap();
    rig.client
        .state_push(
            StateKey::Ota,
            &[("status:dbc".into(), Val::Text("downloading".into()))],
        )
        .unwrap();
    rig.advance(5_000);
    assert!(!rig.has_inhibit(&inhibit_member(Component::Mdb, "dbc-orchestrate")));
    assert!(rig.svc.is_dbc_orchestrating());
    assert!(rig.drain(Q_HARDWARE).is_empty());

    // Download fails before start-dbc: MDB powers off dashboard cleanly.
    rig.client
        .state_push(
            StateKey::Ota,
            &[("status:dbc".into(), Val::Text("error".into()))],
        )
        .unwrap();
    rig.advance(8_000);
    assert_eq!(rig.drain(Q_HARDWARE), vec![CMD_DASHBOARD_OFF]);
    assert!(!rig.svc.is_dbc_orchestrating());
}

#[test]
fn pending_reboot_dbc_preflight_reports_installed_version_without_wake() {
    let mut index = ReleaseIndex::default();
    index.latest.push(release("nightly", MDB_RUNNING, "mdb"));
    index.peer_latest.push(release("nightly", NEW_TAG, "dbc"));

    let mut rig = Rig::new_with(index, |c| {
        c.state_push(
            StateKey::VersionDbc,
            &[
                ("version_id".into(), Val::Text(DBC_RUNNING.into())),
                ("variant_id".into(), Val::Text("dbc".into())),
            ],
        )
        .unwrap();
        c.state_push(
            StateKey::Ota,
            &[
                ("status:dbc".into(), Val::Text("pending-reboot".into())),
                ("installed-version:dbc".into(), Val::Text(NEW_TAG.into())),
            ],
        )
        .unwrap();
    });

    rig.check_now(1_000);
    assert_eq!(
        rig.ota_field("preflight-result:dbc").as_deref(),
        Some("pending-reboot")
    );
    assert_eq!(
        rig.ota_field("preflight-version:dbc").as_deref(),
        Some(NEW_TAG)
    );
    assert!(rig.drain(Q_HARDWARE).is_empty());
    assert!(rig.drain(&update_queue(Component::Dbc)).is_empty());
    assert!(!rig.svc.is_dbc_orchestrating());
}

#[test]
fn legacy_pending_reboot_dbc_preflight_uses_update_version() {
    let mut index = ReleaseIndex::default();
    index.latest.push(release("nightly", MDB_RUNNING, "mdb"));
    index.peer_latest.push(release("nightly", NEW_TAG, "dbc"));

    let mut rig = Rig::new_with(index, |c| {
        c.state_push(
            StateKey::VersionDbc,
            &[
                ("version_id".into(), Val::Text(DBC_RUNNING.into())),
                ("variant_id".into(), Val::Text("dbc".into())),
            ],
        )
        .unwrap();
        c.state_push(
            StateKey::Ota,
            &[
                ("status:dbc".into(), Val::Text("pending-reboot".into())),
                ("update-version:dbc".into(), Val::Text(NEW_TAG.into())),
            ],
        )
        .unwrap();
    });

    rig.check_now(1_000);
    assert_eq!(
        rig.ota_field("preflight-result:dbc").as_deref(),
        Some("pending-reboot")
    );
    assert_eq!(
        rig.ota_field("preflight-version:dbc").as_deref(),
        Some(NEW_TAG)
    );
    assert!(rig.drain(Q_HARDWARE).is_empty());
    assert!(rig.drain(&update_queue(Component::Dbc)).is_empty());
    assert!(!rig.svc.is_dbc_orchestrating());
}

#[test]
fn parked_with_dashboard_on_forwards_check_without_hardware_commands() {
    let mut index = ReleaseIndex::default();
    index.latest.push(release("nightly", MDB_RUNNING, "mdb"));
    index.peer_latest.push(release("nightly", NEW_TAG, "dbc"));

    let mut rig = Rig::new_with(index, |c| {
        c.state_push(
            StateKey::Vehicle,
            &[
                ("state".into(), Val::Text("parked".into())),
                ("dashboard:power".into(), Val::Text("on".into())),
            ],
        )
        .unwrap();
    });

    rig.check_now(1_000);
    assert!(rig.drain(Q_HARDWARE).is_empty());
    assert_eq!(rig.drain(&update_queue(Component::Dbc)), vec!["check-now"]);
    assert!(!rig.svc.is_dbc_orchestrating());
}

#[test]
fn pending_reboot_dbc_is_not_treated_as_busy_for_orchestration() {
    let mut index = ReleaseIndex::default();
    index.latest.push(release("nightly", MDB_RUNNING, "mdb"));
    index.peer_latest.push(release("nightly", NEW_TAG, "dbc"));

    let mut rig = Rig::new_with(index, |c| {
        c.state_push(
            StateKey::VersionDbc,
            &[("version_id".into(), Val::Text(DBC_RUNNING.into()))],
        )
        .unwrap();
        c.state_push(
            StateKey::Ota,
            &[("status:dbc".into(), Val::Text("pending-reboot".into()))],
        )
        .unwrap();
    });

    rig.check_now(1_000);
    assert_eq!(rig.drain(Q_HARDWARE), vec![CMD_DASHBOARD_ON]);
    assert_eq!(rig.drain(&update_queue(Component::Dbc)), vec!["check-now"]);
}

#[test]
fn dashboard_power_off_clears_stale_downloading_but_preserves_pending_reboot() {
    let mut rig = Rig::new_with(ReleaseIndex::default(), |c| {
        c.state_push(
            StateKey::Vehicle,
            &[("dashboard:power".into(), Val::Text("on".into()))],
        )
        .unwrap();
        c.state_push(
            StateKey::Ota,
            &[("status:dbc".into(), Val::Text("downloading".into()))],
        )
        .unwrap();
    });

    // Cut dashboard power while downloading -> cleared to idle.
    rig.client
        .state_push(
            StateKey::Vehicle,
            &[("dashboard:power".into(), Val::Text("off".into()))],
        )
        .unwrap();
    rig.advance(1_000);
    assert_eq!(rig.ota_field("status:dbc").as_deref(), Some("idle"));

    // Power back on, set pending-reboot, then cut power -> preserved.
    rig.client
        .state_push(
            StateKey::Vehicle,
            &[("dashboard:power".into(), Val::Text("on".into()))],
        )
        .unwrap();
    rig.client
        .state_push(
            StateKey::Ota,
            &[("status:dbc".into(), Val::Text("pending-reboot".into()))],
        )
        .unwrap();
    rig.advance(2_000);
    rig.client
        .state_push(
            StateKey::Vehicle,
            &[("dashboard:power".into(), Val::Text("off".into()))],
        )
        .unwrap();
    rig.advance(3_000);
    assert_eq!(
        rig.ota_field("status:dbc").as_deref(),
        Some("pending-reboot")
    );
}

#[test]
fn dbc_state_cache_persists_live_facts_and_restores_across_restart() {
    let mut index = ReleaseIndex::default();
    index.latest.push(release("nightly", MDB_RUNNING, "mdb"));
    index.peer_latest.push(release("nightly", NEW_TAG, "dbc"));

    let mut rig = Rig::new(index.clone());
    // Live DBC publishes its version and idle status.
    rig.client
        .state_push(
            StateKey::VersionDbc,
            &[
                ("version_id".into(), Val::Text(NEW_TAG.into())),
                ("variant_id".into(), Val::Text("dbc".into())),
            ],
        )
        .unwrap();
    rig.client
        .state_push(
            StateKey::Ota,
            &[
                ("status:dbc".into(), Val::Text("idle".into())),
                ("state-origin:dbc".into(), Val::Text("live".into())),
            ],
        )
        .unwrap();
    rig.advance(1_000);

    let saved = dbcstate::load_snapshot(&rig.svc.dbc_state_cache_path)
        .expect("read snapshot")
        .expect("snapshot persisted");
    assert_eq!(
        saved,
        DbcSnapshot {
            running_version: NEW_TAG.into(),
            variant_id: "dbc".into(),
            installed_version: String::new(),
            status: "idle".into(),
        }
    );

    // Start a fresh broker + MDB service pointing at the same cache file.
    let cache_path = rig.dir.join("dbc-state.json");
    let bin = broker_binary(None).expect("broker");
    let dir2 = unique_run_dir(&default_base_dir());
    let mut broker2 = BrokerProc::start(&bin, &dir2, "").expect("start broker2");
    let mut client2 = broker2.connect(Duration::from_secs(10)).expect("connect2");
    client2
        .state_push(
            StateKey::VersionMdb,
            &[
                ("version_id".into(), Val::Text(MDB_RUNNING.into())),
                ("variant_id".into(), Val::Text("mdb".into())),
            ],
        )
        .unwrap();
    client2
        .state_push(
            StateKey::Vehicle,
            &[
                ("state".into(), Val::Text("stand-by".into())),
                ("dashboard:power".into(), Val::Text("off".into())),
            ],
        )
        .unwrap();

    let mut cfg = ServiceConfig::new(Component::Mdb);
    cfg.check_interval_ms = 0;
    cfg.commit_gate = Some(false);
    let mut svc2 = Service::new(cfg);
    svc2.dbc_state_cache_path = cache_path;
    let model2 = Rc::new(RefCell::new(Model {
        index,
        running: MDB_RUNNING.into(),
        ..Model::default()
    }));
    let mut dev2 = Scripted { model: model2 };
    svc2.start(&mut client2, &mut dev2);

    // Restored into bus with state-origin=cached; preflight knows DBC is up-to-date.
    let ver = client2.state_get(StateKey::VersionDbc).unwrap();
    assert_eq!(ver.get("version_id"), Some(&Val::Text(NEW_TAG.into())));
    let ota = client2.state_get(StateKey::Ota).unwrap();
    assert_eq!(
        ota.get("state-origin:dbc"),
        Some(&Val::Text("cached".into()))
    );

    client2
        .queue_send(&update_queue(Component::Mdb), b"check-now")
        .unwrap();
    svc2.advance_to(1_000, &mut client2, &mut dev2);
    let ota = client2.state_get(StateKey::Ota).unwrap();
    assert_eq!(
        ota.get("preflight-result:dbc"),
        Some(&Val::Text("up-to-date".into()))
    );
    assert!(client2.queue_receive(Q_HARDWARE, 1).unwrap().is_none());
}

#[test]
fn dbc_state_cache_persists_and_restores_pending_install_across_restart() {
    let mut index = ReleaseIndex::default();
    index.latest.push(release("nightly", MDB_RUNNING, "mdb"));
    index.peer_latest.push(release("nightly", NEW_TAG, "dbc"));

    let mut rig = Rig::new_with(index.clone(), |c| {
        c.state_push(
            StateKey::VersionDbc,
            &[
                ("version_id".into(), Val::Text(DBC_RUNNING.into())),
                ("variant_id".into(), Val::Text("dbc".into())),
            ],
        )
        .unwrap();
    });
    rig.client
        .state_push(
            StateKey::Ota,
            &[
                ("status:dbc".into(), Val::Text("pending-reboot".into())),
                ("installed-version:dbc".into(), Val::Text(NEW_TAG.into())),
                ("update-version:dbc".into(), Val::Text(NEW_TAG.into())),
                ("state-origin:dbc".into(), Val::Text("live".into())),
            ],
        )
        .unwrap();
    rig.advance(1_000);

    let saved = dbcstate::load_snapshot(&rig.svc.dbc_state_cache_path)
        .expect("read snapshot")
        .expect("snapshot persisted");
    assert_eq!(
        saved,
        DbcSnapshot {
            running_version: DBC_RUNNING.into(),
            variant_id: "dbc".into(),
            installed_version: NEW_TAG.into(),
            status: "pending-reboot".into(),
        }
    );

    let cache_path = rig.dir.join("dbc-state.json");
    let (_broker2, mut client2, mut svc2, mut dev2) =
        fresh_mdb_on_cache(cache_path.clone(), index, |_| {});

    let ver = client2.state_get(StateKey::VersionDbc).unwrap();
    assert_eq!(ver.get("version_id"), Some(&Val::Text(DBC_RUNNING.into())));
    assert_eq!(ver.get("variant_id"), Some(&Val::Text("dbc".into())));
    let ota = client2.state_get(StateKey::Ota).unwrap();
    assert_eq!(
        ota.get("state-origin:dbc"),
        Some(&Val::Text("cached".into()))
    );
    assert_eq!(
        ota.get("status:dbc"),
        Some(&Val::Text("pending-reboot".into()))
    );
    assert_eq!(
        ota.get("installed-version:dbc"),
        Some(&Val::Text(NEW_TAG.into()))
    );
    assert_eq!(
        ota.get("update-version:dbc"),
        Some(&Val::Text(NEW_TAG.into()))
    );

    client2
        .queue_send(&update_queue(Component::Mdb), b"check-now")
        .unwrap();
    svc2.advance_to(1_000, &mut client2, &mut dev2);
    let ota = client2.state_get(StateKey::Ota).unwrap();
    assert_eq!(
        ota.get("preflight-result:dbc"),
        Some(&Val::Text("pending-reboot".into()))
    );
    assert_eq!(
        ota.get("preflight-version:dbc"),
        Some(&Val::Text(NEW_TAG.into()))
    );
    assert!(client2.queue_receive(Q_HARDWARE, 1).unwrap().is_none());
    assert!(client2
        .queue_receive(&update_queue(Component::Dbc), 1)
        .unwrap()
        .is_none());

    // Live DBC facts change while `state-origin:dbc` remains `cached`: the
    // snapshot must follow them instead of freezing on the restored origin.
    let newer = "nightly-20261215-ccc";
    client2
        .state_push(
            StateKey::VersionDbc,
            &[
                ("version_id".into(), Val::Text(NEW_TAG.into())),
                ("variant_id".into(), Val::Text("dbc".into())),
            ],
        )
        .unwrap();
    client2
        .state_push(
            StateKey::Ota,
            &[
                ("status:dbc".into(), Val::Text("pending-reboot".into())),
                ("installed-version:dbc".into(), Val::Text(newer.into())),
            ],
        )
        .unwrap();
    svc2.advance_to(2_000, &mut client2, &mut dev2);
    let ota = client2.state_get(StateKey::Ota).unwrap();
    assert_eq!(
        ota.get("state-origin:dbc"),
        Some(&Val::Text("cached".into()))
    );
    let saved = dbcstate::load_snapshot(&cache_path)
        .expect("read updated snapshot")
        .expect("updated snapshot persisted");
    assert_eq!(
        saved,
        DbcSnapshot {
            running_version: NEW_TAG.into(),
            variant_id: "dbc".into(),
            installed_version: newer.into(),
            status: "pending-reboot".into(),
        }
    );
}

#[test]
fn live_dbc_version_before_service_start_still_restores_cached_pending_install() {
    let mut index = ReleaseIndex::default();
    index.latest.push(release("nightly", MDB_RUNNING, "mdb"));
    index.peer_latest.push(release("nightly", NEW_TAG, "dbc"));

    let mut rig = Rig::new_with(index.clone(), |c| {
        c.state_push(
            StateKey::VersionDbc,
            &[
                ("version_id".into(), Val::Text(DBC_RUNNING.into())),
                ("variant_id".into(), Val::Text("dbc".into())),
            ],
        )
        .unwrap();
    });
    rig.client
        .state_push(
            StateKey::Ota,
            &[
                ("status:dbc".into(), Val::Text("pending-reboot".into())),
                ("installed-version:dbc".into(), Val::Text(NEW_TAG.into())),
                ("update-version:dbc".into(), Val::Text(NEW_TAG.into())),
                ("state-origin:dbc".into(), Val::Text("live".into())),
            ],
        )
        .unwrap();
    rig.advance(1_000);
    let cache_path = rig.dir.join("dbc-state.json");

    // A fresh MDB broker already has the live version key (the DBC link
    // reconnected before update-service started) but no OTA state.
    let (_broker2, mut client2, mut svc2, mut dev2) = fresh_mdb_on_cache(cache_path, index, |c| {
        c.state_push(
            StateKey::VersionDbc,
            &[
                ("version_id".into(), Val::Text(DBC_RUNNING.into())),
                ("variant_id".into(), Val::Text("dbc".into())),
            ],
        )
        .unwrap();
    });

    let ota = client2.state_get(StateKey::Ota).unwrap();
    assert_eq!(
        ota.get("status:dbc"),
        Some(&Val::Text("pending-reboot".into()))
    );
    assert_eq!(
        ota.get("installed-version:dbc"),
        Some(&Val::Text(NEW_TAG.into()))
    );
    assert_eq!(
        ota.get("update-version:dbc"),
        Some(&Val::Text(NEW_TAG.into()))
    );

    client2
        .queue_send(&update_queue(Component::Mdb), b"check-now")
        .unwrap();
    svc2.advance_to(1_000, &mut client2, &mut dev2);
    let ota = client2.state_get(StateKey::Ota).unwrap();
    assert_eq!(
        ota.get("preflight-result:dbc"),
        Some(&Val::Text("pending-reboot".into()))
    );
    assert!(client2.queue_receive(Q_HARDWARE, 1).unwrap().is_none());
}

#[test]
fn mdb_reboot_waits_for_orchestrated_dbc_update_and_dashboard_poweroff() {
    let mut index = ReleaseIndex::default();
    index.latest.push(release("nightly", NEW_TAG, "mdb"));
    index.peer_latest.push(release("nightly", NEW_TAG, "dbc"));

    let mut rig = Rig::new_with(index, |c| {
        c.state_push(
            StateKey::VersionDbc,
            &[
                ("version_id".into(), Val::Text(DBC_RUNNING.into())),
                ("variant_id".into(), Val::Text("dbc".into())),
            ],
        )
        .unwrap();
    });

    // Check starts MDB download/install AND wakes DBC.
    rig.check_now(1_000);
    assert_eq!(rig.drain(Q_HARDWARE), vec![CMD_DASHBOARD_ON]);
    assert_eq!(rig.drain(&update_queue(Component::Dbc)), vec!["check-now"]);

    // MDB finishes installing in one step -> PendingReboot.
    rig.advance(2_000);
    assert_eq!(
        rig.ota_field("status:mdb").as_deref(),
        Some("pending-reboot")
    );

    // Past the 10 s standby dwell, MDB must NOT reboot while dbc_watch is active.
    rig.advance(2_000 + STANDBY_REBOOT_MS + 1_000);
    assert!(rig.drain(Q_POWER).is_empty());

    // Dashboard powers on and DBC starts installing (dbc-updating=true).
    rig.client
        .state_push(
            StateKey::Vehicle,
            &[
                ("dashboard:power".into(), Val::Text("on".into())),
                ("dbc-updating".into(), Val::Text("true".into())),
            ],
        )
        .unwrap();
    rig.client
        .state_push(
            StateKey::Ota,
            &[("status:dbc".into(), Val::Text("installing".into()))],
        )
        .unwrap();
    rig.advance(20_000);
    assert!(!rig.svc.is_dbc_orchestrating());
    assert!(rig.drain(Q_POWER).is_empty());

    // DBC finishes installing -> pending-reboot + dbc-updating=false, but
    // dashboard is still powering down (dashboard:power=on): still wait!
    rig.client
        .state_push(
            StateKey::Vehicle,
            &[("dbc-updating".into(), Val::Text("false".into()))],
        )
        .unwrap();
    rig.client
        .state_push(
            StateKey::Ota,
            &[("status:dbc".into(), Val::Text("pending-reboot".into()))],
        )
        .unwrap();
    rig.advance(25_000);
    assert!(rig.drain(Q_POWER).is_empty());

    // Dashboard rail is cut -> MDB finally requests reboot!
    rig.client
        .state_push(
            StateKey::Vehicle,
            &[("dashboard:power".into(), Val::Text("off".into()))],
        )
        .unwrap();
    rig.advance(30_000);
    assert_eq!(rig.drain(Q_POWER), vec![CMD_REBOOT]);
}

#[test]
fn check_now_while_mdb_pending_reboot_still_orchestrates_dbc_retry() {
    let mut index = ReleaseIndex::default();
    index.latest.push(release("nightly", NEW_TAG, "mdb"));
    index.peer_latest.push(release("nightly", NEW_TAG, "dbc"));

    let mut rig = Rig::new_with(index, |c| {
        c.state_push(
            StateKey::VersionDbc,
            &[
                ("version_id".into(), Val::Text(DBC_RUNNING.into())),
                ("variant_id".into(), Val::Text("dbc".into())),
            ],
        )
        .unwrap();
    });

    // First check installs MDB and wakes DBC.
    rig.check_now(1_000);
    rig.advance(2_000);
    assert_eq!(rig.drain(Q_HARDWARE), vec![CMD_DASHBOARD_ON]);
    assert_eq!(rig.drain(&update_queue(Component::Dbc)), vec!["check-now"]);
    assert_eq!(
        rig.ota_field("status:mdb").as_deref(),
        Some("pending-reboot")
    );

    // DBC times out and powers off, leaving status:dbc = error.
    rig.client
        .state_push(
            StateKey::Ota,
            &[("status:dbc".into(), Val::Text("error".into()))],
        )
        .unwrap();
    rig.advance(1_000 + DBC_ACTIVITY_TIMEOUT_MS);
    assert_eq!(rig.drain(Q_HARDWARE), vec![CMD_DASHBOARD_OFF]);

    // Move to parked so MDB doesn't auto-reboot, then back to stand-by for retry.
    rig.client
        .state_push(
            StateKey::Vehicle,
            &[("state".into(), Val::Text("stand-by".into()))],
        )
        .unwrap();
    // Second check-now while MDB is PendingReboot still wakes DBC!
    rig.check_now(1_000 + DBC_ACTIVITY_TIMEOUT_MS + 1_000);
    assert_eq!(rig.drain(Q_HARDWARE), vec![CMD_DASHBOARD_ON]);
    assert_eq!(rig.drain(&update_queue(Component::Dbc)), vec!["check-now"]);
    assert_eq!(
        rig.ota_field("status:mdb").as_deref(),
        Some("pending-reboot")
    );
}
