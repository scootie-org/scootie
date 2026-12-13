use super::*;
use crate::health::{Health, MAX_RECOVERY_ATTEMPTS, STATE_NORMAL, STATE_RECOVERY_FAILED_WAIT};
use std::cell::Cell;
use std::collections::VecDeque;
use std::rc::Rc;

struct Scripted {
    calls: Vec<String>,
    clock_ms: u64,
    finds: VecDeque<bool>,
    ready: VecDeque<bool>,
    resets: VecDeque<Result<(), ModemError>>,
    rebinds: VecDeque<UsbRebind>,
    powers: VecDeque<Result<(), ModemError>>,
    cancelled: bool,
}

impl Scripted {
    fn new() -> Self {
        Scripted {
            calls: Vec::new(),
            clock_ms: 0,
            finds: VecDeque::new(),
            ready: VecDeque::new(),
            resets: VecDeque::new(),
            rebinds: VecDeque::new(),
            powers: VecDeque::new(),
            cancelled: false,
        }
    }

    fn count(&self, prefix: &str) -> usize {
        self.calls.iter().filter(|c| c.starts_with(prefix)).count()
    }
}

fn next_or<T>(q: &mut VecDeque<T>, default: T) -> T {
    q.pop_front().unwrap_or(default)
}

impl RecoveryDevice for Scripted {
    fn find(&mut self) -> bool {
        self.calls.push("find".to_string());
        next_or(&mut self.finds, false)
    }

    fn wait_ready(&mut self, timeout_ms: u64) -> bool {
        self.calls.push(format!("wait_ready:{timeout_ms}"));
        self.clock_ms += timeout_ms;
        next_or(&mut self.ready, false)
    }

    fn reset(&mut self) -> Result<(), ModemError> {
        self.calls.push("reset".to_string());
        next_or(&mut self.resets, Ok(()))
    }

    fn usb_rebind(&mut self) -> UsbRebind {
        self.calls.push("usb_rebind".to_string());
        next_or(
            &mut self.rebinds,
            UsbRebind::Failed(ModemError::Unavailable),
        )
    }

    fn power_cycle(&mut self) -> Result<(), ModemError> {
        self.calls.push("power_cycle".to_string());
        next_or(&mut self.powers, Err(ModemError::Unavailable))
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled
    }
}

// ------------------------------------------------ ladder rung ordering

#[test]
fn readiness_on_the_first_wait_skips_the_destructive_rungs() {
    let mut dev = Scripted::new();
    dev.ready.push_back(true);
    let mut h = Health::new();
    let mut l = RecoveryLadder::new();

    assert_eq!(l.poll(&mut dev, &mut h), Outcome::Recovered);
    assert_eq!(dev.calls, vec!["find", "wait_ready:60000"]);
    assert_eq!(l.rung_taken(), Some(Rung::Stabilization));
    assert_eq!(l.rungs_run(), vec![Rung::Stabilization]);
    assert_eq!(
        dev.count("reset") + dev.count("usb_rebind") + dev.count("power_cycle"),
        0
    );
    assert_eq!(h.state, STATE_NORMAL);
    assert!(!h.is_terminal());
}

#[test]
fn reset_then_ready_stops_at_the_second_rung() {
    let mut dev = Scripted::new();
    dev.finds.extend([false, true]);
    dev.ready.extend([false, true]);
    dev.resets.push_back(Ok(()));
    let mut h = Health::new();
    let mut l = RecoveryLadder::new();

    assert_eq!(l.poll(&mut dev, &mut h), Outcome::Recovered);
    assert_eq!(
        dev.calls,
        vec![
            "find",
            "wait_ready:60000",
            "find",
            "reset",
            "wait_ready:60000"
        ]
    );
    assert_eq!(l.rung_taken(), Some(Rung::Reset));
    assert_eq!(l.rungs_run(), vec![Rung::Stabilization, Rung::Reset]);
    assert_eq!(dev.count("usb_rebind"), 0);
    assert_eq!(dev.count("power_cycle"), 0);
    assert_eq!(h.state, STATE_NORMAL);
}

#[test]
fn failed_reset_escalates_to_usb() {
    let mut dev = Scripted::new();
    dev.finds.extend([false, true]);
    dev.ready.extend([false, true]);
    dev.resets
        .push_back(Err(ModemError::Io("dms reset refused".into())));
    dev.rebinds.push_back(UsbRebind::Rebound);
    let mut h = Health::new();
    let mut l = RecoveryLadder::new();

    assert_eq!(l.poll(&mut dev, &mut h), Outcome::Recovered);
    assert_eq!(l.rung_taken(), Some(Rung::UsbRebind));
    assert_eq!(
        l.rungs_run(),
        vec![Rung::Stabilization, Rung::Reset, Rung::UsbRebind]
    );
    assert_eq!(dev.count("usb_rebind"), 1);
    assert_eq!(dev.count("power_cycle"), 0);
    assert_eq!(h.state, STATE_NORMAL);
}

#[test]
fn a_skipped_reset_is_not_reported_as_run() {
    let mut dev = Scripted::new();
    dev.finds.extend([false, false]);
    dev.ready.extend([false, true]);
    dev.rebinds.push_back(UsbRebind::Rebound);
    let mut h = Health::new();
    let mut l = RecoveryLadder::new();

    assert_eq!(l.poll(&mut dev, &mut h), Outcome::Recovered);
    assert!(!l.rung_ran(Rung::Reset));
    assert!(!l.rungs_run().contains(&Rung::Reset));
    assert_eq!(l.rungs_run(), vec![Rung::Stabilization, Rung::UsbRebind]);
}

#[test]
fn usb_not_present_waits_then_escalates_to_power_cycle() {
    let mut dev = Scripted::new();
    dev.finds.extend([false, true]);
    dev.resets.push_back(Ok(()));
    // stabilization wait, reset wait, USB-absence wait, power-cycle wait
    dev.ready.extend([false, false, false, true]);
    dev.rebinds.push_back(UsbRebind::NotPresent);
    dev.powers.push_back(Ok(()));
    let mut h = Health::new();
    let mut l = RecoveryLadder::new();

    assert_eq!(l.poll(&mut dev, &mut h), Outcome::Recovered);
    assert_eq!(l.rung_taken(), Some(Rung::PowerCycle));
    assert_eq!(
        l.rungs_run(),
        vec![
            Rung::Stabilization,
            Rung::Reset,
            Rung::UsbRebind,
            Rung::PowerCycle
        ]
    );
    // Every 60 s wait came from the virtual clock (the fake advanced it).
    assert_eq!(dev.count("wait_ready:60000"), 4);
    assert_eq!(dev.clock_ms, 4 * 60_000);
}

#[test]
fn usb_absence_wait_that_succeeds_ends_at_usb() {
    let mut dev = Scripted::new();
    dev.finds.extend([false, false]);
    dev.ready.extend([false, true]);
    dev.rebinds.push_back(UsbRebind::NotPresent);
    let mut h = Health::new();
    let mut l = RecoveryLadder::new();

    assert_eq!(l.poll(&mut dev, &mut h), Outcome::Recovered);
    assert_eq!(l.rung_taken(), Some(Rung::UsbRebind));
    assert_eq!(dev.count("power_cycle"), 0);
}

#[test]
fn usb_failure_escalates_without_an_extra_wait() {
    let mut dev = Scripted::new();
    dev.finds.extend([false, true]);
    dev.resets.push_back(Ok(()));
    dev.ready.extend([false, false, true]);
    dev.rebinds
        .push_back(UsbRebind::Failed(ModemError::Io("bind: EPERM".into())));
    dev.powers.push_back(Ok(()));
    let mut h = Health::new();
    let mut l = RecoveryLadder::new();

    assert_eq!(l.poll(&mut dev, &mut h), Outcome::Recovered);
    assert_eq!(l.rung_taken(), Some(Rung::PowerCycle));
    // stabilization, the failed reset, then the power cycle; a hard USB
    // failure does not wait again before escalating.
    assert_eq!(dev.count("wait_ready:60000"), 3);
}

#[test]
fn power_cycle_ready_ends_the_attempt() {
    let mut dev = Scripted::new();
    dev.finds.extend([false, true]);
    dev.resets.push_back(Ok(()));
    dev.ready.extend([false, false, true]);
    dev.rebinds
        .push_back(UsbRebind::Failed(ModemError::Unavailable));
    dev.powers.push_back(Ok(()));
    let mut h = Health::new();
    let mut l = RecoveryLadder::new();

    assert_eq!(l.poll(&mut dev, &mut h), Outcome::Recovered);
    assert_eq!(l.rung_taken(), Some(Rung::PowerCycle));
}

#[test]
fn all_rungs_failing_exhausts_health_after_five_rounds() {
    // Reset is skipped (modem never found), the USB rebind fails hard and
    // the GPIO power cycle fails: the whole ladder misses.
    let mut dev = Scripted::new();
    let mut h = Health::new();
    let mut l = RecoveryLadder::new();

    for round in 0..(MAX_RECOVERY_ATTEMPTS as usize) {
        let out = l.poll(&mut dev, &mut h);
        assert_eq!(h.recovery_attempts, round as i32 + 1);
        if round + 1 < MAX_RECOVERY_ATTEMPTS as usize {
            assert_eq!(out, Outcome::Deferred);
            assert!(!h.is_terminal());
            assert_eq!(h.state, STATE_NORMAL);
        } else {
            assert_eq!(out, Outcome::Exhausted);
            assert!(h.is_terminal());
            assert_eq!(h.state, STATE_RECOVERY_FAILED_WAIT);
        }
    }
    assert_eq!(l.outcome(), Outcome::Exhausted);

    let calls = dev.calls.len();
    assert_eq!(l.poll(&mut dev, &mut h), Outcome::Exhausted);
    assert_eq!(dev.calls.len(), calls, "a terminal health runs no rung");
}

#[test]
fn a_ladder_round_never_runs_a_rung_twice() {
    let mut dev = Scripted::new();
    dev.finds.extend([false, true]);
    dev.resets.push_back(Ok(()));
    dev.ready.extend([false, false, false, true]);
    dev.rebinds.push_back(UsbRebind::NotPresent);
    dev.powers.push_back(Ok(()));
    let mut h = Health::new();
    let mut l = RecoveryLadder::new();

    l.poll(&mut dev, &mut h);
    assert_eq!(dev.count("find"), 2);
    assert_eq!(dev.count("reset"), 1);
    assert_eq!(dev.count("usb_rebind"), 1);
    assert_eq!(dev.count("power_cycle"), 1);
}

#[test]
fn recovering_and_capped_health_defer_or_exhaust_without_device_calls() {
    let mut dev = Scripted::new();
    let mut h = Health::new();
    h.start_recovery();
    let mut l = RecoveryLadder::new();
    assert_eq!(l.poll(&mut dev, &mut h), Outcome::Deferred);
    assert!(dev.calls.is_empty());

    let mut h = Health::new();
    for _ in 0..MAX_RECOVERY_ATTEMPTS {
        h.start_recovery();
    }
    h.finish_recovery_attempt();
    assert!(!h.can_recover() && !h.is_terminal());
    let mut l = RecoveryLadder::new();
    assert_eq!(l.poll(&mut dev, &mut h), Outcome::Exhausted);
    assert!(h.is_terminal());
    assert!(dev.calls.is_empty());
}

#[test]
fn gps_reset_callback_fires_only_on_success() {
    let fired = Rc::new(Cell::new(0));
    let f = Rc::clone(&fired);
    let mut l = RecoveryLadder::new();
    l.on_gps_reset(move || f.set(f.get() + 1));

    let mut dev = Scripted::new();
    dev.ready.push_back(true);
    let mut h = Health::new();
    assert_eq!(l.poll(&mut dev, &mut h), Outcome::Recovered);
    assert_eq!(fired.get(), 1);

    let mut dev = Scripted::new();
    let mut h = Health::new();
    assert_eq!(l.poll(&mut dev, &mut h), Outcome::Deferred);
    assert_eq!(fired.get(), 1);
}

#[test]
fn a_fresh_ladder_is_deferred() {
    let l = RecoveryLadder::default();
    assert_eq!(l.outcome(), Outcome::Deferred);
    assert!(l.rungs_run().is_empty());
    assert_eq!(l.rung_taken(), None);
}

#[test]
fn wire_names_are_the_journal_contract() {
    assert_eq!(Rung::Stabilization.wire(), "stabilization");
    assert_eq!(Rung::Reset.wire(), "reset");
    assert_eq!(Rung::UsbRebind.wire(), "usb-rebind");
    assert_eq!(Rung::PowerCycle.wire(), "power-cycle");
    assert_eq!(Outcome::Recovered.wire(), "recovered");
    assert_eq!(Outcome::Exhausted.wire(), "exhausted");
    assert_eq!(Outcome::Deferred.wire(), "deferred");
    assert_eq!(Rung::ALL.len(), 4);
}

// ------------------------------------------------------ USB sysfs rung

#[derive(Clone)]
struct FakeClock(Rc<Cell<u64>>);

impl Clock for FakeClock {
    fn now_ms(&self) -> u64 {
        self.0.get()
    }
    fn sleep_ms(&mut self, ms: u64) {
        self.0.set(self.0.get() + ms);
    }
}

struct FakeFs {
    now: Rc<Cell<u64>>,
    present: bool,
    appear_at: Option<u64>,
    /// Applied on the bind write: the node re-enumerates this long later.
    bind_delay_ms: Option<u64>,
    writes: Vec<(String, String)>,
    fail_path: Option<&'static str>,
}

impl FakeFs {
    fn new(now: Rc<Cell<u64>>, present: bool) -> Self {
        FakeFs {
            now,
            present,
            appear_at: None,
            bind_delay_ms: None,
            writes: Vec::new(),
            fail_path: None,
        }
    }
}

impl UsbFs for FakeFs {
    fn exists(&self, _path: &str) -> bool {
        self.present && self.appear_at.map(|t| self.now.get() >= t).unwrap_or(true)
    }

    fn write(&mut self, path: &str, value: &str) -> Result<(), String> {
        self.writes.push((path.to_string(), value.to_string()));
        if self.fail_path == Some(path) {
            return Err("EPERM".to_string());
        }
        if path == USB_UNBIND_PATH {
            self.present = false;
        } else if path == USB_BIND_PATH {
            self.present = true;
            self.appear_at = self.bind_delay_ms.map(|d| self.now.get() + d);
        }
        Ok(())
    }
}

fn usb_setup(present: bool) -> (UsbRecovery<FakeClock, FakeFs>, Rc<Cell<u64>>) {
    let now = Rc::new(Cell::new(0));
    let fs = FakeFs::new(Rc::clone(&now), present);
    (UsbRecovery::new(FakeClock(Rc::clone(&now)), fs), now)
}

#[test]
fn usb_rebind_reports_not_present_without_writing() {
    let (mut usb, now) = usb_setup(false);
    assert_eq!(usb.rebind(), UsbRebind::NotPresent);
    assert!(usb.fs.writes.is_empty());
    assert_eq!(now.get(), 0);
}

#[test]
fn usb_rebind_unbinds_waits_two_seconds_then_binds_and_reenumerates() {
    let (mut usb, now) = usb_setup(true);
    assert_eq!(usb.rebind(), UsbRebind::Rebound);
    assert_eq!(
        usb.fs.writes,
        vec![
            (USB_UNBIND_PATH.to_string(), USB_DEVICE.to_string()),
            (USB_BIND_PATH.to_string(), USB_DEVICE.to_string()),
        ]
    );
    assert_eq!(now.get(), USB_STEP_MS);
}

#[test]
fn usb_rebind_polls_for_reenumeration_on_the_virtual_clock() {
    let (mut usb, now) = usb_setup(true);
    // The sysfs node reappears 250 ms after bind.
    usb.fs.bind_delay_ms = Some(250);
    assert_eq!(usb.rebind(), UsbRebind::Rebound);
    // 2 s unbind wait + three 100 ms polls (2000, 2100, 2200 → 2300).
    assert_eq!(now.get(), USB_STEP_MS + 300);
}

#[test]
fn usb_bind_write_failure_is_reported() {
    let (mut usb, now) = usb_setup(true);
    usb.fs.fail_path = Some(USB_BIND_PATH);
    assert!(matches!(usb.rebind(), UsbRebind::Failed(ModemError::Io(_))));
    assert_eq!(now.get(), USB_STEP_MS);
}

#[test]
fn usb_rebind_reenumeration_timeout_reports_io() {
    let (mut usb, now) = usb_setup(true);
    // Bind succeeds but the node never comes back: make bind not restore
    // presence by keeping the appear time far in the future.
    usb.fs.bind_delay_ms = Some(100_000);
    let out = usb.rebind();
    assert!(matches!(out, UsbRebind::Failed(ModemError::Io(_))));
    assert_eq!(now.get(), USB_STEP_MS + USB_STEP_MS);
}

#[test]
fn usb_unbind_write_failure_is_reported() {
    let (mut usb, _now) = usb_setup(true);
    usb.fs.fail_path = Some(USB_UNBIND_PATH);
    assert!(matches!(usb.rebind(), UsbRebind::Failed(ModemError::Io(_))));
}

// ----------------------------------------------- real clock/sysfs seams

#[test]
fn system_clock_is_monotonic_and_sleeps_zero() {
    let mut c = SystemClock::new();
    let a = c.now_ms();
    c.sleep_ms(0);
    let b = c.now_ms();
    assert!(b >= a);
    c.sleep_ms(5);
    assert!(c.now_ms() >= b);
}

#[test]
fn sysfs_exists_and_write() {
    let fs = Sysfs;
    assert!(fs.exists("/"));
    assert!(!fs.exists("/definitely/not/a/real/sysfs/path"));

    let mut fs = Sysfs;
    let path = std::env::temp_dir().join(format!(
        "scootie-usb-fs-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let p = path.to_string_lossy().to_string();
    fs.write(&p, "1-1").unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "1-1");
    let _ = std::fs::remove_file(&path);
    assert!(fs
        .write("/definitely/not/a/real/sysfs/path", "1-1")
        .is_err());
}

#[test]
fn cancelled_recovery_stops_after_stabilization_without_burning_attempts() {
    let mut dev = Scripted::new();
    dev.finds.extend([true, true]);
    dev.ready.push_back(false);
    dev.cancelled = true;
    let mut h = Health::new();
    let mut l = RecoveryLadder::new();

    assert_eq!(l.poll(&mut dev, &mut h), Outcome::Deferred);
    assert_eq!(l.rungs_run(), vec![Rung::Stabilization]);
    assert_eq!(dev.count("reset"), 0);
    assert_eq!(dev.count("usb_rebind"), 0);
    assert_eq!(dev.count("power_cycle"), 0);
    assert_eq!(h.recovery_attempts, 0);
    assert_eq!(h.state, STATE_NORMAL);
}

#[test]
fn nonblocking_step_escalates_via_deadlines_and_recovers_without_sleeping() {
    struct AsyncDev {
        ready_after: u32,
        probes: u32,
        resets: u32,
        usb_unbinds: u32,
        usb_binds: u32,
        usb_present: bool,
        power_offs: u32,
        power_ons: u32,
    }
    impl RecoveryDevice for AsyncDev {
        fn find(&mut self) -> bool {
            true
        }
        fn wait_ready(&mut self, _: u64) -> bool {
            unreachable!("non-blocking step must not call blocking wait_ready")
        }
        fn reset(&mut self) -> Result<(), ModemError> {
            self.resets += 1;
            Ok(())
        }
        fn usb_rebind(&mut self) -> UsbRebind {
            unreachable!("non-blocking step must not call blocking usb_rebind")
        }
        fn power_cycle(&mut self) -> Result<(), ModemError> {
            unreachable!("non-blocking step must not call blocking power_cycle")
        }
        fn probe_ready(&mut self) -> Option<bool> {
            self.probes += 1;
            Some(self.probes >= self.ready_after)
        }
        fn usb_exists(&mut self) -> Option<bool> {
            Some(self.usb_present)
        }
        fn usb_unbind(&mut self) -> Result<(), ModemError> {
            self.usb_unbinds += 1;
            self.usb_present = false;
            Ok(())
        }
        fn usb_bind(&mut self) -> Result<(), ModemError> {
            self.usb_binds += 1;
            self.usb_present = true;
            Ok(())
        }
        fn power_off(&mut self) -> Option<Result<(), ModemError>> {
            self.power_offs += 1;
            Some(Ok(()))
        }
        fn power_on(&mut self) -> Result<(), ModemError> {
            self.power_ons += 1;
            Ok(())
        }
    }

    let mut dev = AsyncDev {
        ready_after: 500, // forces escalation all the way through PowerCycle
        probes: 0,
        resets: 0,
        usb_unbinds: 0,
        usb_binds: 0,
        usb_present: true,
        power_offs: 0,
        power_ons: 0,
    };
    let mut h = Health::new();
    let mut l = RecoveryLadder::new();
    let mut now = 0u64;

    assert_eq!(l.step(now, &mut dev, &mut h), StepOutcome::InProgress);
    assert!(l.is_active());
    let mut steps = 0usize;
    let outcome = loop {
        steps += 1;
        assert!(steps < 2_000, "ladder did not terminate");
        let due = l.next_deadline().expect("active ladder must arm deadline");
        assert!(due > now);
        now = due;
        if dev.power_ons == 1 {
            dev.ready_after = 0; // recover right after power_on
        }
        if let StepOutcome::Done(out) = l.step(now, &mut dev, &mut h) {
            break out;
        }
    };
    assert_eq!(outcome, Outcome::Recovered);
    assert!(!l.is_active());
    assert_eq!(dev.resets, 1);
    assert_eq!(dev.usb_unbinds, 1);
    assert_eq!(dev.usb_binds, 1);
    assert_eq!(dev.power_offs, 1);
    assert_eq!(dev.power_ons, 1);
    assert_eq!(l.rungs_run(), Rung::ALL.to_vec());

    // Abort mid-recovery must not burn an attempt.
    let mut dev2 = AsyncDev {
        ready_after: u32::MAX,
        probes: 0,
        resets: 0,
        usb_unbinds: 0,
        usb_binds: 0,
        usb_present: true,
        power_offs: 0,
        power_ons: 0,
    };
    let mut h2 = Health::new();
    let mut l2 = RecoveryLadder::new();
    assert_eq!(l2.step(0, &mut dev2, &mut h2), StepOutcome::InProgress);
    assert!(l2.is_active());
    l2.abort(&mut h2);
    assert!(!l2.is_active());
    assert_eq!(h2.recovery_attempts, 0);
}
