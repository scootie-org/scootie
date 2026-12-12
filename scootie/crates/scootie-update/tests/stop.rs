//! SIGTERM cleanup for the update service: `Service::stop` disarms the
//! automatic check, flushes the live OTA status (heartbeat / download
//! progress) and leaves every staged file in place. The next start resumes the
//! install record (`reconcile_pending_update`) and reclaims the staged files;
//! nothing staged is installed at startup.

use std::time::Duration;

use scootie_bus::broker::Val;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_harness::broker_proc::{broker_binary, BrokerProc};
use scootie_harness::{default_base_dir, unique_run_dir};
use scootie_update::config::{Component, ServiceConfig};
use scootie_update::device::{
    DeviceError, ReleaseIndex, UpdateObservation, UpdateState, UpdateTransport,
};
use scootie_update::swupdate::SourceKind;
use scootie_update::Service;

/// A transport that answers only the startup reads and refuses the rest: a stop
/// test never reaches the network.
struct Scripted;

impl UpdateTransport for Scripted {
    fn release_index(&mut self) -> Result<ReleaseIndex, DeviceError> {
        Ok(ReleaseIndex::default())
    }
    fn local_file_size(&mut self, _path: &str) -> Result<Option<u64>, DeviceError> {
        Ok(None)
    }
    fn download_open(&mut self, _u: &str, _d: &str, _r: u64) -> Result<u64, DeviceError> {
        unreachable!("a stop test never downloads")
    }
    fn download_step(&mut self, _u: &str, _m: u64) -> Result<(u64, bool), DeviceError> {
        unreachable!("a stop test never downloads")
    }
    fn verify_sha256(&mut self, _p: &str, _e: &str) -> Result<(), DeviceError> {
        Ok(())
    }
    fn install(&mut self, _a: &str, _s: SourceKind) -> Result<(), DeviceError> {
        unreachable!("a stop test never installs")
    }
    fn update_state(&mut self) -> Result<UpdateState, DeviceError> {
        Err(DeviceError::Missing(
            "no install record on this host".into(),
        ))
    }
    fn commit(&mut self, _v: &str) -> Result<(), DeviceError> {
        unreachable!("a stop test never commits")
    }
    fn rollback(&mut self) -> Result<(), DeviceError> {
        unreachable!("a stop test never rolls back")
    }
    fn observe_install(&mut self) -> Result<UpdateObservation, DeviceError> {
        Err(DeviceError::Missing(
            "no install record on this host".into(),
        ))
    }
    fn boot_up_to_date(&mut self) -> Result<bool, DeviceError> {
        Ok(true)
    }
    fn boot_write(&mut self) -> Result<(), DeviceError> {
        unreachable!("a stop test never writes the boot region")
    }
}

struct Rig {
    _broker: BrokerProc,
    client: scootie_bus::client::Client,
    staging: std::path::PathBuf,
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
        let staging = dir.join("ota-mdb");
        std::fs::create_dir_all(&staging).expect("staging dir");
        std::fs::write(staging.join("resume-me.swu"), b"partial artifact").expect("staged file");
        Rig {
            _broker: broker,
            client,
            staging,
        }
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
fn stop_disarms_the_check_and_flushes_the_status() {
    let mut rig = Rig::new();
    let mut dev = Scripted;
    let mut cfg = ServiceConfig::new(Component::Mdb);
    cfg.check_interval_ms = 1_000;
    cfg.download_dir = rig.staging.to_string_lossy().into_owned();
    cfg.commit_gate = Some(false);
    let mut svc = Service::new(cfg);
    svc.start(&mut rig.client, &mut dev);
    assert!(
        svc.check_due_ms() > 0 && svc.check_due_ms() != u64::MAX,
        "the automatic check is armed at start"
    );

    svc.advance_to(100, &mut rig.client, &mut dev);
    svc.stop(&mut rig.client, &mut dev);

    assert_eq!(
        svc.check_due_ms(),
        u64::MAX,
        "no automatic check may fire after a stop"
    );
    assert_eq!(
        rig.ota("heartbeat").as_deref(),
        Some("100"),
        "the last service timestamp is flushed"
    );
}

#[test]
fn stop_leaves_the_staging_dir_untouched_and_does_not_fail_the_update() {
    let mut rig = Rig::new();
    let mut dev = Scripted;
    let mut cfg = ServiceConfig::new(Component::Mdb);
    cfg.check_interval_ms = 0;
    cfg.download_dir = rig.staging.to_string_lossy().into_owned();
    cfg.commit_gate = Some(false);
    let mut svc = Service::new(cfg);
    svc.start(&mut rig.client, &mut dev);
    // Startup already recorded the honest "no Mender store on this host"
    // failure; a stop must leave whatever state exists alone.
    let status_before = rig.ota("status");
    let error_before = rig.ota("error");

    svc.stop(&mut rig.client, &mut dev);

    // The staged artifact survives byte-for-byte: the restart resumes from it.
    let staged = rig.staging.join("resume-me.swu");
    assert_eq!(
        std::fs::read(&staged).expect("staged file survived"),
        b"partial artifact"
    );
    assert_eq!(
        rig.ota("status"),
        status_before,
        "a stop must not change the phase"
    );
    assert_eq!(
        rig.ota("error"),
        error_before,
        "a stop must not publish or clear an error"
    );
}
