use super::*;
use crate::commitgate::Store;
use crate::config::ServiceConfig;
use crate::device::{DeviceError, ReleaseIndex, UpdateObservation, UpdatePhase, UpdateState};
use crate::swupdate::SourceKind;
use scootie_bus::client::Client;
use std::cell::Cell;
use std::rc::Rc;

/// The minimum transport the gate's startup path asks for: a pending
/// artifact that is already running, and probes that all pass.
struct FakeDev {
    boot_id: String,
    pending: Option<String>,
    commits: Vec<String>,
}

impl FakeDev {
    fn new(boot_id: &str) -> FakeDev {
        FakeDev {
            boot_id: boot_id.to_string(),
            pending: Some("release-1.2.4".to_string()),
            commits: Vec::new(),
        }
    }

    fn observation(&self) -> UpdateObservation {
        UpdateObservation {
            phase: UpdatePhase::NeedsCommit,
            committed_artifact: "release-1.2.3".into(),
            committed_version: "1.2.3".into(),
            pending_artifact: self.pending.clone().unwrap_or_default(),
            pending_version: "1.2.4".into(),
        }
    }
}

impl UpdateTransport for FakeDev {
    fn release_index(&mut self) -> Result<ReleaseIndex, DeviceError> {
        unreachable!()
    }
    fn local_file_size(&mut self, _p: &str) -> Result<Option<u64>, DeviceError> {
        unreachable!()
    }
    fn download_open(&mut self, _u: &str, _d: &str, _r: u64) -> Result<u64, DeviceError> {
        unreachable!()
    }
    fn download_step(&mut self, _u: &str, _m: u64) -> Result<(u64, bool), DeviceError> {
        unreachable!()
    }
    fn verify_sha256(&mut self, _p: &str, _e: &str) -> Result<(), DeviceError> {
        unreachable!()
    }
    fn install(&mut self, _a: &str, _s: SourceKind) -> Result<(), DeviceError> {
        unreachable!()
    }
    fn update_state(&mut self) -> Result<UpdateState, DeviceError> {
        Ok(UpdateState::from_observation(&self.observation(), "1.2.4"))
    }
    fn observe_install(&mut self) -> Result<UpdateObservation, DeviceError> {
        Ok(self.observation())
    }
    fn read_boot_id(&mut self) -> Result<String, DeviceError> {
        Ok(self.boot_id.clone())
    }
    fn probe_gate(
        &mut self,
        _cfg: &ServiceConfig,
    ) -> Result<Vec<crate::device::ProbeResult>, DeviceError> {
        Ok(probe_set(|_| true))
    }
    fn commit(&mut self, version: &str) -> Result<(), DeviceError> {
        self.commits.push(version.to_string());
        self.pending = None;
        Ok(())
    }
    fn rollback(&mut self) -> Result<(), DeviceError> {
        Ok(())
    }
    fn boot_up_to_date(&mut self) -> Result<bool, DeviceError> {
        Ok(true)
    }
    fn boot_write(&mut self) -> Result<(), DeviceError> {
        unreachable!()
    }
}

fn bus(tag: &str) -> Client {
    let path = std::env::temp_dir().join(format!("scootie-gate-{}-{tag}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind bus");
    let client = Client::connect(&path).expect("connect bus");
    drop(listener.accept().expect("accept bus"));
    client
}

fn store(tag: &str) -> Store {
    let dir = std::env::temp_dir().join(format!("scootie-gate-store-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    Store::at(
        dir.join("commit-gate-mdb.json"),
        dir.join("commit-gate-quarantine-mdb.json"),
    )
}

fn service(tag: &str) -> Service {
    let mut svc = Service::new(ServiceConfig::new(Component::Mdb));
    svc.cfg.commit_gate = Some(true);
    svc.cfg.commit_gate_floor_ms = 0;
    svc.gate_store = store(tag);
    svc
}

/// Opening a window resets U-Boot's boot counter exactly once.
#[test]
fn opening_a_window_holds_the_trial_boot() {
    let mut svc = service("open");
    let calls = Rc::new(Cell::new(0));
    let seen = Rc::clone(&calls);
    svc.boot_count_hold = Box::new(move || {
        seen.set(seen.get() + 1);
        Ok(())
    });
    let mut dev = FakeDev::new("boot-a");
    svc.reconcile_pending_update(&mut bus("open"), &mut dev);
    assert_eq!(calls.get(), 1, "fw_setenv bootcount 0 was not run on open");
    assert_eq!(
        dev.commits.len(),
        1,
        "the window did not proceed to a commit"
    );
}

/// A boot joining an existing window (the resume path) also holds it.
#[test]
fn resuming_after_a_reboot_holds_the_trial_boot() {
    let mut svc = service("resume");
    svc.gate_store
        .save(&Marker {
            artifact: "release-1.2.4".into(),
            pending_version: "1.2.4".into(),
            boot_id: "boot-a".into(),
            verdict: VERDICT_WAITING.into(),
            ..Default::default()
        })
        .expect("seed marker");
    let calls = Rc::new(Cell::new(0));
    let seen = Rc::clone(&calls);
    svc.boot_count_hold = Box::new(move || {
        seen.set(seen.get() + 1);
        Ok(())
    });
    let mut dev = FakeDev::new("boot-b");
    svc.reconcile_pending_update(&mut bus("resume"), &mut dev);
    assert_eq!(calls.get(), 1, "a resumed window was not re-held");
}

/// A failing `fw_setenv` is logged and ignored: the gate still decides.
#[test]
fn a_failed_hold_does_not_stop_the_gate() {
    let mut svc = service("fail");
    let calls = Rc::new(Cell::new(0));
    let seen = Rc::clone(&calls);
    svc.boot_count_hold = Box::new(move || {
        seen.set(seen.get() + 1);
        Err("no fw_setenv on this host".to_string())
    });
    let mut dev = FakeDev::new("boot-a");
    svc.reconcile_pending_update(&mut bus("fail"), &mut dev);
    assert_eq!(calls.get(), 1);
    assert_eq!(
        dev.commits.len(),
        1,
        "a failed boot-counter reset stopped the gate"
    );
}
