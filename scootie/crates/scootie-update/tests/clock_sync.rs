//! A channel check waits (bounded) for a trustworthy clock.
//!
//! Right after boot the DBC runs on its image floor until chrony has synced
//! from the MDB; a TLS handshake in that window rejects every certificate
//! issued after the image was built ("certificate not valid yet"). The check
//! therefore waits up to `CLOCK_SYNC_WAIT_MS` for the transport to report a
//! synchronised clock, and treats a not-yet-valid certificate as the same
//! condition, before it publishes `download-failed`.
//!
//! The service runs against the real `scootie-broker`; only the index seam is
//! scripted.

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
use scootie_update::service::{CLOCK_RETRY_MS, CLOCK_SYNC_WAIT_MS};
use scootie_update::swupdate::SourceKind;
use scootie_update::Service;

const RUNNING: &str = "v1.2.0";
const NOT_VALID_YET: &str = "https://scootie-org.github.io/scootie/releases/latest.json: \
    Connection Failed: tls connection init failed: invalid peer certificate: \
    certificate not valid yet: verification time 1520598899 (UNIX), but certificate \
    is not valid before 1795909545 (275310646 seconds in future)";

#[derive(Default)]
struct Model {
    synced: bool,
    not_valid_yet: bool,
    index_calls: u32,
}

struct Scripted {
    model: Rc<RefCell<Model>>,
}

impl UpdateTransport for Scripted {
    fn release_index(&mut self) -> Result<ReleaseIndex, DeviceError> {
        let mut model = self.model.borrow_mut();
        model.index_calls += 1;
        if model.not_valid_yet {
            return Err(DeviceError::Network(NOT_VALID_YET.into()));
        }
        // The running release is the newest: an up-to-date check ends idle.
        Ok(ReleaseIndex {
            latest: vec![Release {
                channel: "stable".into(),
                tag: RUNNING.into(),
                variant: "unu-mdb".into(),
                asset_name: format!("scootie-mdb-{RUNNING}.swu"),
                asset_url: format!("http://releases/{RUNNING}.swu"),
                size: 1,
                sha256: String::new(),
            }],
            ..ReleaseIndex::default()
        })
    }
    fn clock_synced(&mut self) -> bool {
        self.model.borrow().synced
    }
    fn local_file_size(&mut self, _path: &str) -> Result<Option<u64>, DeviceError> {
        Ok(None)
    }
    fn download_open(&mut self, _u: &str, _d: &str, _r: u64) -> Result<u64, DeviceError> {
        unreachable!("an up-to-date check never downloads")
    }
    fn download_step(&mut self, _u: &str, _m: u64) -> Result<(u64, bool), DeviceError> {
        unreachable!("an up-to-date check never downloads")
    }
    fn verify_sha256(&mut self, _p: &str, _e: &str) -> Result<(), DeviceError> {
        Ok(())
    }
    fn install(&mut self, _a: &str, _s: SourceKind) -> Result<(), DeviceError> {
        unreachable!("an up-to-date check never installs")
    }
    fn update_state(&mut self) -> Result<UpdateState, DeviceError> {
        Ok(UpdateState {
            running_version: RUNNING.into(),
            ..Default::default()
        })
    }
    fn commit(&mut self, _v: &str) -> Result<(), DeviceError> {
        unreachable!("a check never commits")
    }
    fn rollback(&mut self) -> Result<(), DeviceError> {
        unreachable!("a check never rolls back")
    }
    fn boot_up_to_date(&mut self) -> Result<bool, DeviceError> {
        Ok(true)
    }
    fn boot_write(&mut self) -> Result<(), DeviceError> {
        unreachable!("a check never writes the boot region")
    }
}

struct Rig {
    _broker: BrokerProc,
    client: scootie_bus::client::Client,
    svc: Service,
    model: Rc<RefCell<Model>>,
    dev: Scripted,
}

impl Rig {
    fn new(model: Model) -> Rig {
        let bin = broker_binary(None)
            .expect("scootie-broker not built\nrepro: cargo build -p scootie-bus");
        let dir = unique_run_dir(&default_base_dir());
        let mut broker = BrokerProc::start(&bin, &dir, "").expect("start broker");
        let mut client = broker
            .connect(Duration::from_secs(10))
            .expect("connect broker");
        let mut svc = Service::new(ServiceConfig::new(Component::Mdb));
        svc.cfg.check_interval_ms = 0;
        svc.cfg.commit_gate = Some(false);
        let model = Rc::new(RefCell::new(model));
        let mut dev = Scripted {
            model: Rc::clone(&model),
        };
        svc.start(&mut client, &mut dev);
        Rig {
            _broker: broker,
            client,
            svc,
            model,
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

    fn index_calls(&self) -> u32 {
        self.model.borrow().index_calls
    }

    fn ota(&mut self, name: &str) -> Option<String> {
        let key = format!("{name}:mdb");
        self.client.state_get(StateKey::Ota).ok().and_then(|h| {
            h.get(&key).map(|v| match v {
                Val::Text(t) => t.clone(),
                Val::Int(i) => i.to_string(),
                Val::Bool(b) => b.to_string(),
                Val::Absent => String::new(),
                Val::Float(f) => f.to_string(),
            })
        })
    }
}

#[test]
fn check_waits_for_clock_sync_then_runs() {
    let mut rig = Rig::new(Model::default());
    rig.check_now(1_000);
    assert_eq!(
        rig.index_calls(),
        0,
        "fetched the index on an unsynced clock"
    );
    rig.advance(1_000 + 3 * CLOCK_RETRY_MS);
    assert_eq!(
        rig.index_calls(),
        0,
        "fetched the index on an unsynced clock"
    );
    assert_ne!(rig.ota("status").as_deref(), Some("error"));

    rig.model.borrow_mut().synced = true;
    rig.advance(1_000 + 4 * CLOCK_RETRY_MS);
    assert_eq!(
        rig.index_calls(),
        1,
        "the waiting check did not run after sync"
    );
    assert_eq!(rig.ota("status").as_deref(), Some("idle"));

    // Nothing stays scheduled after the check ran.
    rig.advance(1_000 + CLOCK_SYNC_WAIT_MS + 10 * CLOCK_RETRY_MS);
    assert_eq!(
        rig.index_calls(),
        1,
        "the check ran again without a request"
    );
}

#[test]
fn check_goes_ahead_when_the_clock_never_syncs() {
    let mut rig = Rig::new(Model::default());
    rig.check_now(1_000);
    rig.advance(1_000 + CLOCK_SYNC_WAIT_MS - 1);
    assert_eq!(rig.index_calls(), 0, "gave up waiting before the deadline");
    rig.advance(1_000 + CLOCK_SYNC_WAIT_MS);
    assert_eq!(rig.index_calls(), 1, "the wait is not bounded");
    assert_eq!(rig.ota("status").as_deref(), Some("idle"));
}

#[test]
fn not_yet_valid_certificate_is_retried_until_the_clock_catches_up() {
    let mut rig = Rig::new(Model {
        synced: true,
        not_valid_yet: true,
        ..Model::default()
    });
    rig.check_now(1_000);
    assert_eq!(rig.index_calls(), 1);
    assert_ne!(
        rig.ota("status").as_deref(),
        Some("error"),
        "a clock-skewed handshake was reported before the wait ran out"
    );
    rig.advance(1_000 + CLOCK_RETRY_MS);
    assert_eq!(rig.index_calls(), 2, "the handshake was not retried");

    rig.model.borrow_mut().not_valid_yet = false;
    rig.advance(1_000 + 2 * CLOCK_RETRY_MS);
    assert_eq!(rig.index_calls(), 3);
    assert_eq!(rig.ota("status").as_deref(), Some("idle"));
}

#[test]
fn not_yet_valid_certificate_fails_once_the_wait_is_used_up() {
    let mut rig = Rig::new(Model {
        synced: true,
        not_valid_yet: true,
        ..Model::default()
    });
    rig.check_now(1_000);
    let mut at = 1_000;
    while at < 1_000 + CLOCK_SYNC_WAIT_MS {
        at += CLOCK_RETRY_MS;
        rig.advance(at);
    }
    assert_eq!(rig.ota("status").as_deref(), Some("error"));
    assert_eq!(rig.ota("error").as_deref(), Some("download-failed"));
    let calls = rig.index_calls();
    rig.advance(at + 10 * CLOCK_RETRY_MS);
    assert_eq!(rig.index_calls(), calls, "kept retrying after reporting");
}
