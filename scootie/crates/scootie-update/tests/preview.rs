//! The channel-preview contract.
//!
//! A preview answers "what would switching to this channel fetch" and writes
//! only `preview-*` fields: channel, status (`checking`/`ready`/`unavailable`/
//! `error`), version, full size, method (`none`/`full`/`delta`) and download
//! size. Every early return terminates the preview explicitly, so a consumer
//! never reads a stale answer; the update state machine is untouched.
//!
//! The service runs against the real `scootie-broker`; only the index/install
//! seam is scripted.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use scootie_bus::broker::Val;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_harness::broker_proc::{broker_binary, BrokerProc};
use scootie_harness::{default_base_dir, unique_run_dir};
use scootie_update::bus::update_queue;
use scootie_update::config::{Component, ServiceConfig};
use scootie_update::device::{DeviceError, Release, ReleaseIndex, UpdateState, UpdateTransport};
use scootie_update::swupdate::SourceKind;
use scootie_update::Service;

// --------------------------------------------------------------- the script

fn release(channel: &str, tag: &str, size: u64) -> Release {
    Release {
        channel: channel.to_string(),
        tag: tag.to_string(),
        variant: "unu-mdb".to_string(),
        asset_name: format!("scootie-mdb-{tag}.swu"),
        asset_url: format!("http://releases/{tag}.swu"),
        size,
        sha256: String::new(),
    }
}

struct Model {
    running: String,
    index: ReleaseIndex,
    index_error: bool,
}

impl Model {
    fn new(running: &str, index: ReleaseIndex) -> Model {
        Model {
            running: running.to_string(),
            index,
            index_error: false,
        }
    }
}

struct Scripted {
    model: Rc<RefCell<Model>>,
}

impl UpdateTransport for Scripted {
    fn release_index(&mut self) -> Result<ReleaseIndex, DeviceError> {
        let model = self.model.borrow();
        if model.index_error {
            return Err(DeviceError::Network("index unreachable".into()));
        }
        Ok(model.index.clone())
    }
    fn local_file_size(&mut self, _path: &str) -> Result<Option<u64>, DeviceError> {
        Ok(None)
    }
    fn download_open(&mut self, _u: &str, _d: &str, _r: u64) -> Result<u64, DeviceError> {
        unreachable!("a preview never downloads")
    }
    fn download_step(&mut self, _u: &str, _m: u64) -> Result<(u64, bool), DeviceError> {
        unreachable!("a preview never downloads")
    }
    fn verify_sha256(&mut self, _p: &str, _e: &str) -> Result<(), DeviceError> {
        Ok(())
    }
    fn install(&mut self, _a: &str, _s: SourceKind) -> Result<(), DeviceError> {
        unreachable!("a preview never installs")
    }
    fn update_state(&mut self) -> Result<UpdateState, DeviceError> {
        Ok(UpdateState {
            running_version: self.model.borrow().running.clone(),
            ..Default::default()
        })
    }
    fn commit(&mut self, _v: &str) -> Result<(), DeviceError> {
        unreachable!("a preview never commits")
    }
    fn rollback(&mut self) -> Result<(), DeviceError> {
        unreachable!("a preview never rolls back")
    }
    fn boot_up_to_date(&mut self) -> Result<bool, DeviceError> {
        Ok(true)
    }
    fn boot_write(&mut self) -> Result<(), DeviceError> {
        unreachable!("a preview never writes the boot region")
    }
}

// ------------------------------------------------------------------ the rig

struct Rig {
    _broker: BrokerProc,
    client: scootie_bus::client::Client,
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
        }
    }

    fn service() -> Service {
        let mut svc = Service::new(ServiceConfig::new(Component::Mdb));
        svc.cfg.check_interval_ms = 0;
        svc.cfg.commit_gate = Some(false);
        svc
    }

    fn ota(&mut self, name: &str) -> Option<String> {
        let key = format!("{name}:mdb");
        self.client
            .state_get(StateKey::Ota)
            .ok()
            .and_then(|h| h.get(&key).map(|v| match v {
                Val::Text(t) => t.clone(),
                Val::Int(i) => i.to_string(),
                Val::Bool(b) => b.to_string(),
                Val::Absent => String::new(),
                Val::Float(f) => f.to_string(),
            }))
    }

    fn preview(&mut self, svc: &mut Service, model: &Rc<RefCell<Model>>, channel: &str) {
        let mut dev = Scripted {
            model: Rc::clone(model),
        };
        svc.start(&mut self.client, &mut dev);
        self.client
            .queue_send(
                &update_queue(Component::Mdb),
                format!("preview-channel:{channel}").as_bytes(),
            )
            .expect("queue preview");
        svc.advance_to(1_000, &mut self.client, &mut dev);
    }
}

fn index_of(releases: Vec<Release>) -> ReleaseIndex {
    let mut index = ReleaseIndex::default();
    index.latest = releases;
    index
}

// -------------------------------------------------------------------- tests

#[test]
fn preview_ignores_the_removed_method_setting() {
    let mut rig = Rig::new();
    // `updates.<c>.method` is gone: the broker refuses the key, so no settings
    // value can steer the plan. The same-channel release previews its delta SWU.
    let refused = rig
        .client
        .state_push(
            StateKey::Settings,
            &[("updates.mdb.method".into(), Val::Text("full".into()))],
        )
        .err();
    assert!(
        refused.is_some(),
        "the broker accepted the removed updates.mdb.method key"
    );
    let model = Rc::new(RefCell::new(Model::new(
        "v1.1.0",
        index_of(vec![release("stable", "v1.2.0", 401_234_432)]),
    )));
    let mut svc = Rig::service();
    rig.preview(&mut svc, &model, "stable");

    assert_eq!(rig.ota("preview-channel").as_deref(), Some("stable"));
    assert_eq!(rig.ota("preview-status").as_deref(), Some("ready"));
    assert_eq!(rig.ota("preview-result").as_deref(), Some("available"));
    assert_eq!(rig.ota("preview-version").as_deref(), Some("v1.2.0"));
    assert_eq!(rig.ota("preview-size").as_deref(), Some("401234432"));
    assert_eq!(rig.ota("preview-method").as_deref(), Some("delta"));
    assert_eq!(rig.ota("preview-download-size").as_deref(), Some(""));
}

/// The preview still reports the full image when the plan must use it: a
/// channel switch always fetches the full SWU.
#[test]
fn preview_publishes_the_full_contract_for_a_full_image() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::new(
        "nightly-20260926T000000",
        index_of(vec![release("stable", "v1.2.0", 401_234_432)]),
    )));
    let mut svc = Rig::service();
    rig.preview(&mut svc, &model, "stable");

    assert_eq!(rig.ota("preview-channel").as_deref(), Some("stable"));
    assert_eq!(rig.ota("preview-status").as_deref(), Some("ready"));
    assert_eq!(rig.ota("preview-result").as_deref(), Some("available"));
    assert_eq!(rig.ota("preview-version").as_deref(), Some("v1.2.0"));
    assert_eq!(rig.ota("preview-size").as_deref(), Some("401234432"));
    assert_eq!(rig.ota("preview-method").as_deref(), Some("full"));
    assert_eq!(
        rig.ota("preview-download-size").as_deref(),
        Some("401234432")
    );
}

#[test]
fn preview_reports_up_to_date_with_no_download() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::new(
        "v1.2.0",
        index_of(vec![release("stable", "v1.2.0", 401_234_432)]),
    )));
    let mut svc = Rig::service();
    rig.preview(&mut svc, &model, "stable");

    assert_eq!(rig.ota("preview-status").as_deref(), Some("ready"));
    assert_eq!(rig.ota("preview-result").as_deref(), Some("up-to-date"));
    assert_eq!(rig.ota("preview-method").as_deref(), Some("none"));
    assert_eq!(rig.ota("preview-download-size").as_deref(), Some("0"));
    assert_eq!(rig.ota("preview-version").as_deref(), Some("v1.2.0"));
}

#[test]
fn preview_plans_the_delta_swu_by_default() {
    let base = release("testing", "testing-20260926T000000", 200_000_000);
    let target = release("testing", "testing-20260927T000000", 220_000_000);
    let mut index = index_of(vec![target.clone()]);
    index.per_channel.insert(
        "testing".to_string(),
        vec![base, target],
    );
    let model = Rc::new(RefCell::new(Model::new(
        "testing-20260926T000000",
        index,
    )));
    let mut rig = Rig::new();
    let mut svc = Rig::service();
    rig.preview(&mut svc, &model, "testing");

    assert_eq!(rig.ota("preview-status").as_deref(), Some("ready"));
    assert_eq!(rig.ota("preview-method").as_deref(), Some("delta"));
    // The index carries no delta SWU size; an absent estimate is honest.
    assert_eq!(rig.ota("preview-download-size").as_deref(), Some(""));
    assert_eq!(rig.ota("preview-size").as_deref(), Some("220000000"));
}

#[test]
fn preview_switches_to_full_when_the_channel_changes() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::new(
        "nightly-20260926T000000",
        index_of(vec![release("stable", "v1.2.0", 100)]),
    )));
    let mut svc = Rig::service();
    rig.preview(&mut svc, &model, "stable");

    assert_eq!(rig.ota("preview-status").as_deref(), Some("ready"));
    assert_eq!(rig.ota("preview-method").as_deref(), Some("full"));
    assert_eq!(rig.ota("preview-download-size").as_deref(), Some("100"));
}

#[test]
fn preview_reports_unavailable_everywhere_it_cannot_answer() {
    // A channel with no release at all.
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::new(
        "nightly-20260926T000000",
        index_of(vec![]),
    )));
    let mut svc = Rig::service();
    rig.preview(&mut svc, &model, "nightly");
    assert_eq!(rig.ota("preview-status").as_deref(), Some("unavailable"));
    assert_eq!(rig.ota("preview-result").as_deref(), Some("unavailable"));
    assert_eq!(rig.ota("preview-version").as_deref(), Some(""));
    assert_eq!(rig.ota("preview-size").as_deref(), Some(""));

    // A release built for another variant.
    let mut other = release("stable", "v1.2.0", 100);
    other.variant = "unu-dbc".to_string();
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::new("v1.1.0", index_of(vec![other]))));
    let mut svc = Rig::service();
    // The variant comes from `version:mdb` (os-release does not carry it).
    rig.client
        .state_push(
            StateKey::VersionMdb,
            &[("variant_id".into(), Val::Text("unu-mdb".into()))],
        )
        .unwrap();
    rig.preview(&mut svc, &model, "stable");
    assert_eq!(rig.ota("preview-status").as_deref(), Some("unavailable"));
    assert_eq!(rig.ota("preview-size").as_deref(), Some(""));
}

#[test]
fn preview_publishes_error_for_an_invalid_channel_or_unreachable_index() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::new("v1.1.0", index_of(vec![]))));
    let mut svc = Rig::service();
    rig.preview(&mut svc, &model, "bogus");
    assert_eq!(rig.ota("preview-channel").as_deref(), Some("bogus"));
    assert_eq!(rig.ota("preview-status").as_deref(), Some("error"));
    assert_eq!(rig.ota("preview-result").as_deref(), Some("error"));

    let mut broken = Model::new("v1.1.0", index_of(vec![]));
    broken.index_error = true;
    let broken = Rc::new(RefCell::new(broken));
    let mut rig = Rig::new();
    let mut svc = Rig::service();
    rig.preview(&mut svc, &broken, "stable");
    assert_eq!(rig.ota("preview-channel").as_deref(), Some("stable"));
    assert_eq!(rig.ota("preview-status").as_deref(), Some("error"));
}

#[test]
fn a_preview_leaves_the_update_status_alone() {
    let mut rig = Rig::new();
    let model = Rc::new(RefCell::new(Model::new(
        "v1.1.0",
        index_of(vec![release("stable", "v1.2.0", 100)]),
    )));
    let mut svc = Rig::service();
    let mut dev = Scripted {
        model: Rc::clone(&model),
    };
    svc.start(&mut rig.client, &mut dev);
    // Seeded after start: startup legitimately initializes `status` to idle.
    rig.client
        .state_push(
            StateKey::Ota,
            &[
                ("status:mdb".into(), Val::Text("downloading".into())),
                ("update-version:mdb".into(), Val::Text("v9".into())),
            ],
        )
        .unwrap();
    rig.client
        .queue_send(
            &update_queue(Component::Mdb),
            b"preview-channel:stable",
        )
        .expect("queue preview");
    svc.advance_to(1_000, &mut rig.client, &mut dev);

    assert_eq!(rig.ota("status").as_deref(), Some("downloading"));
    assert_eq!(rig.ota("update-version").as_deref(), Some("v9"));
    assert_eq!(rig.ota("preview-status").as_deref(), Some("ready"));
}
