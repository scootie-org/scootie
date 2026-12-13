use super::*;
use crate::commitgate::Store;
use crate::config::ServiceConfig;
use crate::device::{DeviceError, ReleaseIndex, UpdateObservation, UpdatePhase, UpdateState};
use crate::swupdate::SourceKind;
use scootie_bus::client::Client;
use std::cell::Cell;
use std::rc::Rc;

/// The minimum transport the gate's startup path asks for: a pending
/// artifact that is already running, and configurable probe outcomes.
struct FakeDev {
    boot_id: String,
    pending: Option<String>,
    probes_pass: bool,
    commits: Vec<String>,
    rollbacks: usize,
}

impl FakeDev {
    fn new(boot_id: &str) -> FakeDev {
        FakeDev {
            boot_id: boot_id.to_string(),
            pending: Some("release-1.2.4".to_string()),
            probes_pass: true,
            commits: Vec::new(),
            rollbacks: 0,
        }
    }

    fn waiting(boot_id: &str) -> FakeDev {
        FakeDev {
            probes_pass: false,
            ..FakeDev::new(boot_id)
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
        let ok = self.probes_pass;
        Ok(probe_set(|_| ok))
    }
    fn commit(&mut self, version: &str) -> Result<(), DeviceError> {
        self.commits.push(version.to_string());
        self.pending = None;
        Ok(())
    }
    fn rollback(&mut self) -> Result<(), DeviceError> {
        self.rollbacks += 1;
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
    svc.cfg.check_interval_ms = 0;
    svc.gate_store = store(tag);
    svc
}

/// Opening a window must NOT reset U-Boot's boot counter eagerly at t=0; it
/// holds the trial boot once after surviving at least one stability tick (`TICK_MS`).
#[test]
fn opening_a_window_holds_the_trial_boot() {
    let mut svc = service("open");
    let calls = Rc::new(Cell::new(0));
    let seen = Rc::clone(&calls);
    svc.boot_count_hold = Box::new(move || {
        seen.set(seen.get() + 1);
        Ok(())
    });
    let mut dev = FakeDev::waiting("boot-a");
    let mut client = bus("open");
    svc.reconcile_pending_update(&mut client, &mut dev);
    assert_eq!(
        calls.get(),
        0,
        "fw_setenv bootcount 0 must not run eagerly at t=0"
    );
    assert!(
        svc.gate_window_open(),
        "window should stay open while probes fail"
    );

    // Surviving one stability tick holds the trial boot exactly once.
    svc.advance_to(TICK_MS, &mut client, &mut dev);
    assert_eq!(
        calls.get(),
        1,
        "fw_setenv bootcount 0 must run after surviving TICK_MS"
    );

    // Subsequent ticks in the same boot do not re-hold, and passing probes commit.
    dev.probes_pass = true;
    svc.advance_to(TICK_MS * 2, &mut client, &mut dev);
    assert_eq!(
        calls.get(),
        1,
        "bootcount hold must run at most once per boot"
    );
    assert_eq!(
        dev.commits.len(),
        1,
        "the window did not proceed to a commit"
    );
}

/// A boot joining an existing window (the resume path) leaves `bootcount`
/// untouched at t=0 and only holds it after surviving `TICK_MS`.
#[test]
fn resuming_after_a_reboot_holds_the_trial_boot() {
    let mut svc = service("resume");
    svc.gate_store
        .save(&Marker {
            artifact: "release-1.2.4".into(),
            pending_version: "1.2.4".into(),
            boot_id: "boot-a".into(),
            boot_attempts: 1,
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
    let mut dev = FakeDev::waiting("boot-b");
    let mut client = bus("resume");
    svc.reconcile_pending_update(&mut client, &mut dev);
    assert_eq!(
        calls.get(),
        0,
        "a resumed window must not reset bootcount eagerly at t=0"
    );
    let marker = svc.gate_store.load().unwrap().expect("marker persisted");
    assert_eq!(marker.boot_attempts, 2);
    assert_eq!(marker.waiting_ms, TICK_MS);

    svc.advance_to(TICK_MS, &mut client, &mut dev);
    assert_eq!(
        calls.get(),
        1,
        "a resumed window must hold bootcount after surviving TICK_MS"
    );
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
    let mut dev = FakeDev::waiting("boot-a");
    let mut client = bus("fail");
    svc.reconcile_pending_update(&mut client, &mut dev);
    assert_eq!(calls.get(), 0);
    dev.probes_pass = true;
    svc.advance_to(TICK_MS, &mut client, &mut dev);
    assert_eq!(calls.get(), 1);
    assert_eq!(
        dev.commits.len(),
        1,
        "a failed boot-counter reset stopped the gate"
    );
}

/// Regression test for `<15 s` crash-loop rollback neutralization:
/// crashing before `TICK_MS` never resets `bootcount`, charges a crash penalty,
/// and triggers rollback once `MAX_TRIAL_BOOTS` is exceeded.
#[test]
fn crash_loop_before_stability_tick_never_resets_bootcount_and_rolls_back() {
    let shared_store = store("crash-loop");
    let calls = Rc::new(Cell::new(0));

    let make_svc = |calls: &Rc<Cell<usize>>| {
        let mut svc = Service::new(ServiceConfig::new(Component::Mdb));
        svc.cfg.commit_gate = Some(true);
        svc.cfg.commit_gate_floor_ms = 0;
        svc.cfg.check_interval_ms = 0;
        svc.gate_store = shared_store.clone();
        let seen = Rc::clone(calls);
        svc.boot_count_hold = Box::new(move || {
            seen.set(seen.get() + 1);
            Ok(())
        });
        svc
    };

    // Boots 1..=MAX_TRIAL_BOOTS each crash after 5 s (< TICK_MS):
    // bootcount is never cleared, boot_attempts increments, waiting_ms accrues
    // a TICK_MS penalty per reboot.
    for attempt in 1..=MAX_TRIAL_BOOTS {
        let mut svc = make_svc(&calls);
        let mut dev = FakeDev::waiting(&format!("boot-{attempt}"));
        let mut client = bus(&format!("crash-loop-{attempt}"));
        svc.reconcile_pending_update(&mut client, &mut dev);
        // Simulate running for 5 s (< TICK_MS) before crashing.
        svc.advance_to(5_000, &mut client, &mut dev);
        assert_eq!(
            calls.get(),
            0,
            "boot {attempt} crashed before TICK_MS and must never clear bootcount"
        );
        assert_eq!(
            dev.rollbacks, 0,
            "should not roll back on attempt {attempt}"
        );
        assert!(svc.gate_window_open());
        let marker = shared_store.load().unwrap().expect("marker");
        assert_eq!(marker.boot_attempts, attempt);
        assert_eq!(marker.waiting_ms, u64::from(attempt - 1) * TICK_MS);
    }

    // Boot MAX_TRIAL_BOOTS + 1 triggers immediate rollback without clearing bootcount.
    let mut svc = make_svc(&calls);
    let mut dev = FakeDev::waiting("boot-over-limit");
    let mut client = bus("crash-loop-final");
    svc.reconcile_pending_update(&mut client, &mut dev);
    assert_eq!(
        calls.get(),
        0,
        "bootcount must never be cleared on rollback"
    );
    assert_eq!(
        dev.rollbacks, 1,
        "exceeding MAX_TRIAL_BOOTS must trigger rollback"
    );
    assert!(!svc.gate_window_open(), "window must close after rollback");
    let marker = shared_store.load().unwrap().expect("rollback marker");
    assert!(marker.rollback_attempted);
    assert_eq!(marker.boot_attempts, MAX_TRIAL_BOOTS + 1);
    assert!(shared_store.quarantined("release-1.2.4").unwrap());
}
