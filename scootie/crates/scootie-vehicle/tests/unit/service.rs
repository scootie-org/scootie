//! Integration tests for `scootie-vehicle`: DBC update watchdog cuts,
//! `dashboard:off:force` override and clean-halt grace, shutdown poweroff
//! suppression during updates, state restoration, and physical controls against
//! a real `scootie-broker`.

use std::time::Duration;

use scootie_bus::client::Client;
use scootie_bus::{SetBus, StateBus};
use scootie_harness::broker_proc::{broker_binary, BrokerProc};
use scootie_harness::{default_base_dir, unique_run_dir, Clock, Devices};

use super::*;
use crate::bus::LiveBus;
use crate::device::{HwError, VehicleHardware};

/// The only thing that may refuse a rider's pulse is a pm already committed to
/// sleeping; the power-hold bookkeeping must not. A failed inhibit write or an
/// unreadable pm state cannot cost the rider the seatbox. A committed sleep
/// *is* refused and published on the bus (`vehicle seatbox:refused`).
#[test]
fn pulse_survives_hold_bookkeeping_and_a_committed_sleep_refuses_observably() {
    let mut r = Rig::new();
    // A committed sleep refuses, with a reason the board can be asked for.
    r.bus
        .state_push(
            StateKey::PowerManager,
            &[("state".into(), Val::Text("suspending".into()))],
        )
        .unwrap();
    r.svc.open_seatbox(&mut r.bus, &mut Hw::new(&r.dev));
    assert!(r.svc.seatbox_pulse_off_at.is_none());
    assert_eq!(
        r.veh("seatbox:refused").as_deref(),
        Some("reason=suspending"),
        "the refusal must be observable"
    );
    assert!(
        r.svc
            .journal()
            .iter()
            .any(|l| l.starts_with("seatbox pulse refused: power-manager=suspending")),
        "the refusal must be logged: {:?}",
        r.svc.journal()
    );

    // Awake again: the pulse runs and the stale reason is cleared.
    r.bus
        .state_push(
            StateKey::PowerManager,
            &[("state".into(), Val::Text("running".into()))],
        )
        .unwrap();
    r.svc.open_seatbox(&mut r.bus, &mut Hw::new(&r.dev));
    assert!(r.svc.safety.coil_maybe_high[0]);
    assert_eq!(
        r.veh("seatbox:refused").as_deref(),
        Some(""),
        "the reason clears on a permitted press"
    );
    assert!(r.members().iter().any(|m| m == "vehicle-actuator"));
    let deadline = r.svc.seatbox_pulse_off_at.unwrap();
    r.svc.advance_to(
        deadline,
        &mut r.bus,
        &mut Hw {
            dev: &r.dev,
            fail: Some(OUT_SEATBOX_LOCK),
        },
    );
    assert!(r.svc.safety.coil_maybe_high[0]);
    assert!(
        r.members().iter().any(|m| m == "vehicle-actuator"),
        "failed low must retain hold"
    );
    r.svc.pump(&mut r.bus, &mut Hw::new(&r.dev));
    assert!(!r.svc.safety.coil_maybe_high[0]);
    assert!(!r.members().iter().any(|m| m == "vehicle-actuator"));
}

/// Fail closed: if `power:inhibits` cannot be acquired (disconnected bus),
/// neither seatbox nor steering solenoids may be energized.
#[test]
fn pulse_fails_closed_when_inhibit_cannot_be_acquired() {
    let mut r = Rig::new();
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("drop.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let close = std::thread::spawn(move || {
        drop(listener.accept().unwrap().0);
    });
    r.bus = Client::connect(&socket).unwrap();
    close.join().unwrap();

    r.svc.open_seatbox(&mut r.bus, &mut Hw::new(&r.dev));
    assert!(
        r.svc.seatbox_pulse_off_at.is_none(),
        "seatbox solenoid must not energize without a confirmed suspend inhibitor"
    );
    assert!(!r.svc.safety.coil_maybe_high[0]);
    assert!(
        !r.svc
            .pulse_handlebar_lock(&mut r.bus, &mut Hw::new(&r.dev), false),
        "handlebar unlock solenoid must not energize without a confirmed suspend inhibitor"
    );
    assert!(!r.svc.safety.coil_maybe_high[2]);
}

/// Fail closed: even when `set_add` succeeds, if `state_get_fresh(PowerManager)`
/// fails, the pulse is refused and the acquired inhibitor is released.
#[test]
fn pulse_fails_closed_when_pm_state_is_unreadable() {
    struct FailPmReadBus {
        inhibits: Vec<String>,
        removed: Vec<String>,
    }
    impl StateBus for FailPmReadBus {
        fn state_get(
            &mut self,
            _key: StateKey,
        ) -> Result<scootie_bus::broker::Hash, scootie_bus::BusError> {
            Err(scootie_bus::BusError::Disconnected("pm unreadable".into()))
        }
        fn state_push(
            &mut self,
            _key: StateKey,
            _fields: &[(String, Val)],
        ) -> Result<Vec<String>, scootie_bus::BusError> {
            Ok(Vec::new())
        }
    }
    impl scootie_bus::QueueBus for FailPmReadBus {
        fn queue_send(&mut self, _q: &str, _p: &[u8]) -> Result<(), scootie_bus::BusError> {
            Ok(())
        }
        fn queue_receive(
            &mut self,
            _q: &str,
            _d: u64,
        ) -> Result<Option<Vec<u8>>, scootie_bus::BusError> {
            Ok(None)
        }
        fn queue_try_receive(
            &mut self,
            _q: &str,
        ) -> Result<Option<Vec<u8>>, scootie_bus::BusError> {
            Ok(None)
        }
    }
    impl SetBus for FailPmReadBus {
        fn set_add(&mut self, _set: &str, member: &str) -> Result<bool, scootie_bus::BusError> {
            self.inhibits.push(member.to_string());
            Ok(true)
        }
        fn set_remove(&mut self, _set: &str, member: &str) -> Result<bool, scootie_bus::BusError> {
            self.removed.push(member.to_string());
            Ok(true)
        }
        fn set_has(&mut self, _set: &str, _member: &str) -> Result<bool, scootie_bus::BusError> {
            Ok(false)
        }
        fn set_all(&mut self, _set: &str) -> Result<Vec<String>, scootie_bus::BusError> {
            Ok(Vec::new())
        }
    }
    impl scootie_bus::TopicBus for FailPmReadBus {
        fn topic_publish(
            &mut self,
            _t: &str,
            _p: &[u8],
            _m: u32,
        ) -> Result<u64, scootie_bus::BusError> {
            Ok(1)
        }
    }
    impl scootie_bus::FaultBus for FailPmReadBus {
        fn fault_raise(&mut self, _g: &str, _c: &str) -> Result<bool, scootie_bus::BusError> {
            Ok(true)
        }
        fn fault_clear(&mut self, _g: &str, _c: &str) -> Result<bool, scootie_bus::BusError> {
            Ok(true)
        }
    }
    impl scootie_bus::StatusBus for FailPmReadBus {
        fn status(&mut self) -> Result<scootie_bus::BrokerStatus, scootie_bus::BusError> {
            Ok((true, 0))
        }
    }
    impl scootie_bus::RpcBus for FailPmReadBus {
        fn rpc_call(
            &mut self,
            _method: &str,
            _payload: &[u8],
            _deadline_ms: u64,
        ) -> Result<Vec<u8>, scootie_bus::BusError> {
            Ok(Vec::new())
        }
    }
    impl scootie_bus::MirrorMeta for FailPmReadBus {}

    let r = Rig::new();
    let mut svc = Service::new(ServiceConfig::default());
    let mut fake_bus = FailPmReadBus {
        inhibits: Vec::new(),
        removed: Vec::new(),
    };
    svc.open_seatbox(&mut fake_bus, &mut Hw::new(&r.dev));
    assert!(svc.seatbox_pulse_off_at.is_none());
    assert!(!svc.safety.coil_maybe_high[0]);
    assert!(fake_bus.inhibits.iter().any(|m| m == "vehicle-actuator"));
    assert!(
        fake_bus.removed.iter().any(|m| m == "vehicle-actuator"),
        "inhibitor must be released when PM read refuses the pulse"
    );
    assert!(!svc.pulse_handlebar_lock(&mut fake_bus, &mut Hw::new(&r.dev), false));
    assert!(!svc.safety.coil_maybe_high[2]);
}

/// Handlebar unlock retries are bounded to `HANDLEBAR_UNLOCK_MAX_ATTEMPTS`:
/// when the lock sensor stays locked, verification raises
/// `FAULT_STEERING_UNLOCK_FAILED` and cancels instead of pulsing forever.
#[test]
fn handlebar_unlock_caps_retries_and_raises_fault() {
    let mut r = Rig::new();
    r.svc.state = VehicleState::Parked;
    // Sensor reads 0 = locked (never unlocks).
    r.dev.inject(&format!("in:{IN_HANDLEBAR_LOCK_SENSOR}"), "0");

    r.svc.unlock_handlebar(&mut r.bus, &mut Hw::new(&r.dev));
    let mut steps = 0;
    while let Some(due) = r.svc.steering.unlock_at {
        steps += 1;
        assert!(
            steps <= HANDLEBAR_UNLOCK_MAX_ATTEMPTS + 2,
            "unlock verification must terminate"
        );
        r.svc.advance_to(due, &mut r.bus, &mut Hw::new(&r.dev));
    }

    assert_eq!(steps, HANDLEBAR_UNLOCK_MAX_ATTEMPTS);
    assert_eq!(r.svc.steering.unlock_at, None);
    assert_eq!(r.svc.steering.unlock_attempts, 0);
    let unlock_pulses = r
        .svc
        .journal()
        .iter()
        .filter(|l| l.starts_with(&format!("gpio:{OUT_HANDLEBAR_LOCK_OPEN}=1")))
        .count();
    assert_eq!(unlock_pulses, HANDLEBAR_UNLOCK_MAX_ATTEMPTS as usize);

    assert!(
        r.fault_active(&FAULT_STEERING_UNLOCK_FAILED.to_string()),
        "expected FAULT_STEERING_UNLOCK_FAILED in faults, got {:?}",
        r.faults()
    );

    // Advancing far into the future must not trigger any further unlock pulse.
    let now = r.svc.now();
    r.svc
        .advance_to(now + 60_000, &mut r.bus, &mut Hw::new(&r.dev));
    let unlock_pulses_after = r
        .svc
        .journal()
        .iter()
        .filter(|l| l.starts_with(&format!("gpio:{OUT_HANDLEBAR_LOCK_OPEN}=1")))
        .count();
    assert_eq!(unlock_pulses_after, HANDLEBAR_UNLOCK_MAX_ATTEMPTS as usize);
}

struct Hw<'a> {
    dev: &'a Devices,
    /// Optional line name whose writes fail for fault-injection testing.
    fail: Option<&'a str>,
}

impl<'a> Hw<'a> {
    fn new(dev: &'a Devices) -> Hw<'a> {
        Hw { dev, fail: None }
    }
}

impl VehicleHardware for Hw<'_> {
    fn read_input(&mut self, line: &str) -> Result<bool, HwError> {
        Ok(self.dev.input(&format!("in:{line}")).as_deref() == Some("1"))
    }
    fn write_output(&mut self, line: &str, value: bool) -> Result<(), HwError> {
        if self.fail == Some(line) {
            return Err(HwError::LineFailed);
        }
        self.dev
            .record(&format!("out:{line}"), if value { "1" } else { "0" });
        Ok(())
    }
    fn play_cue(&mut self, cue: u8) -> Result<(), HwError> {
        self.dev.record("cue", &cue.to_string());
        Ok(())
    }
    fn set_dbc_led(&mut self, color: &str, brightness: u8) -> Result<(), HwError> {
        self.dev.record("dbc_led", &format!("{color}:{brightness}"));
        Ok(())
    }
    fn set_usb0(&mut self, enabled: bool) -> Result<(), HwError> {
        self.dev.record("usb0", if enabled { "1" } else { "0" });
        Ok(())
    }
    fn leds_off(&mut self) {
        self.dev.record("leds_off", "1");
    }
}

#[test]
fn physical_timer_pass_releases_coils_without_running_trip_work() {
    let mut r = Rig::new();
    r.svc.use_realtime_clock();
    r.svc.usb0.failsafe_at = None;
    r.svc.usb0.resolve_at = None;
    r.svc
        .write_output(&mut Hw::new(&r.dev), OUT_SEATBOX_LOCK, true);
    r.svc
        .write_output(&mut Hw::new(&r.dev), OUT_HANDLEBAR_LOCK_OPEN, true);
    r.svc.seatbox_pulse_off_at = Some(r.svc.now.saturating_sub(1));
    r.svc.steering.coast_at = Some(r.svc.now.saturating_sub(1));
    for _ in 0..10 {
        r.svc.advance_realtime(&mut r.bus, &mut Hw::new(&r.dev));
    }
    assert!(r.svc.seatbox_pulse_off_at.is_none());
    assert!(r.svc.steering.coast_at.is_none());
    assert!(!r.svc.safety.coil_maybe_high.iter().any(|high| *high));
    assert!(
        !r.svc.trip.started(),
        "timer checks never attempt optional trip RPC"
    );
    r.svc.pump(&mut r.bus, &mut Hw::new(&r.dev));
    assert!(r.svc.trip.started(), "pump starts trip in realtime mode");
    assert!(!r.svc.trip_work_failed);
}

#[test]
fn live_bus_state_mirror_serves_watched_state_and_sets_in_memory() {
    let mut r = Rig::new();
    let mut live_bus = LiveBus::connect(r._broker.socket()).expect("connect LiveBus");
    assert!(
        live_bus.is_mirror_connected(),
        "LiveBus must seed its StateMirror on connect"
    );
    let mut svc = Service::new(ServiceConfig::default());
    svc.use_realtime_clock();
    svc.start(&mut live_bus, &mut Hw::new(&r.dev))
        .expect("start with LiveBus");

    // Push updates on watched keys & set via peer and verify StateMirror delivers them.
    let gen_before = live_bus.generation();
    r.peer
        .state_push(StateKey::Dashboard, &[("ready".into(), Val::Bool(true))])
        .unwrap();
    r.peer
        .set_add(SET_POWER_INHIBITS, "install:dbc:block")
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut cur_gen = gen_before;
    while std::time::Instant::now() < deadline {
        cur_gen = live_bus.wait_change(cur_gen, Duration::from_millis(50));
        let has_dash = live_bus
            .state_get(StateKey::Dashboard)
            .ok()
            .and_then(|h| field_text(&h, "ready"))
            .as_deref()
            == Some("true");
        let has_inhibit = live_bus
            .set_all(SET_POWER_INHIBITS)
            .ok()
            .is_some_and(|m| m.iter().any(|x| x == "install:dbc:block"));
        if has_dash && has_inhibit {
            break;
        }
    }

    // Wake fd should have been signalled by StateMirror notifications.
    if let Some(fd) = live_bus.wake_fd() {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1, 0) };
        assert!(ready > 0, "wake pipe must signal on mirror update");
        live_bus.drain_wake();
    }

    svc.pump(&mut live_bus, &mut Hw::new(&r.dev));
    assert!(
        svc.dashboard_ready(),
        "Service::pump must react to mirrored Dashboard.ready"
    );
    assert!(
        svc.trip.started(),
        "Service::pump must start trip using mirrored state"
    );
    let members = live_bus.set_all(SET_POWER_INHIBITS).unwrap();
    assert!(
        members.iter().any(|m| m == "install:dbc:block"),
        "LiveBus::set_all must reflect mirrored power:inhibits: {members:?}"
    );
}

#[test]
fn actual_trip_transport_failure_backs_off_even_after_broker_recovers() {
    let mut r = Rig::new();
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("drop.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let close = std::thread::spawn(move || {
        drop(listener.accept().unwrap().0);
    });
    r.bus = Client::connect(&socket).unwrap();
    close.join().unwrap();
    r.svc.pump_trip(&mut r.bus, None, None);
    assert!(r.svc.trip_work_failed);
    let retry_at = r.svc.trip_work_at;
    assert_eq!(retry_at, r.svc.now + 1_000);
    r.bus = Client::connect(r._broker.socket()).unwrap();
    r.svc.now = retry_at - 1;
    r.svc.pump_trip(&mut r.bus, None, None);
    assert!(
        r.svc.trip_work_failed,
        "healthy broker still obeys retry backoff"
    );
    r.svc.now = retry_at;
    r.svc.pump_trip(&mut r.bus, None, None);
    assert!(!r.svc.trip_work_failed);
}

#[test]
fn realtime_start_arms_boot_timeout_in_monotonic_domain() {
    let mut r = Rig::new();
    let mut svc = Service::new(ServiceConfig::default());
    svc.use_realtime_clock();
    let before = monotonic_ms();
    svc.start(&mut r.bus, &mut Hw::new(&r.dev)).unwrap();
    assert!(svc.usb0.failsafe_at.unwrap() >= before + T_USB0_FAILSAFE);
    svc.advance_realtime(&mut r.bus, &mut Hw::new(&r.dev));
    assert!(svc.usb0.failsafe_at.unwrap() > monotonic_ms());
}

#[test]
fn realtime_scheduler_coalesces_overdue_blinkers_instead_of_replaying() {
    let mut r = Rig::new();
    r.svc.use_realtime_clock();
    r.svc.usb0.failsafe_at = None;
    r.svc.usb0.resolve_at = None;
    r.svc.blinker.blinker = Blinker::Left;
    r.svc.blinker.tick_at = Some(r.svc.now.saturating_sub(10_000));
    let before = r.dev.recorded().iter().filter(|a| a.line == "cue").count();
    r.svc.advance_realtime(&mut r.bus, &mut Hw::new(&r.dev));
    let after = r.dev.recorded().iter().filter(|a| a.line == "cue").count();
    assert_eq!(after - before, 1);
    assert!(r.svc.blinker.tick_at.unwrap() > monotonic_ms());
}

#[test]
fn blinker_replay_deadlines_stay_on_the_fixed_phase_grid() {
    let due = 10_000;
    let cycle = T_BLINKER_CYCLE;
    assert_eq!(
        super::blinker::next_blinker_replay_ms(due, due, cycle),
        due + cycle
    );
    assert_eq!(
        super::blinker::next_blinker_replay_ms(due, due + 250, cycle),
        due + cycle
    );
    // One full cycle late skips the missed replay rather than firing twice.
    assert_eq!(
        super::blinker::next_blinker_replay_ms(due, due + cycle, cycle),
        due + 2 * cycle
    );
    let now = due + 10_000;
    let next = super::blinker::next_blinker_replay_ms(due, now, cycle);
    assert!(next > now);
    assert_eq!((next - due) % cycle, 0);
    assert_eq!(next, due + 13 * cycle);
}

#[test]
fn physical_dwell_is_armed_after_a_slow_gpio_write_completes() {
    struct Slow<'a>(Hw<'a>);
    impl VehicleHardware for Slow<'_> {
        fn read_input(&mut self, line: &str) -> Result<bool, HwError> {
            self.0.read_input(line)
        }
        fn write_output(&mut self, line: &str, value: bool) -> Result<(), HwError> {
            if line == OUT_SEATBOX_LOCK && value {
                std::thread::sleep(Duration::from_millis(30));
            }
            self.0.write_output(line, value)
        }
        fn play_cue(&mut self, cue: u8) -> Result<(), HwError> {
            self.0.play_cue(cue)
        }
        fn set_usb0(&mut self, on: bool) -> Result<(), HwError> {
            self.0.set_usb0(on)
        }
    }
    let mut r = Rig::new();
    r.svc.use_realtime_clock();
    r.svc.open_seatbox(&mut r.bus, &mut Slow(Hw::new(&r.dev)));
    let completed = monotonic_ms();
    assert!(r.svc.seatbox_pulse_off_at.unwrap() >= completed + r.svc.cfg.seatbox_pulse_ms - 1);
}

#[test]
fn raw_steering_close_requires_fresh_stopped_proof_and_never_allows_drive() {
    let mut r = Rig::new();
    for line in [
        IN_KICKSTAND,
        IN_HANDLEBAR_POSITION,
        IN_HANDLEBAR_LOCK_SENSOR,
    ] {
        r.dev.inject(&format!("in:{line}"), "1");
    }
    r.svc.now = 6_000;
    for (state, sample) in [
        (VehicleState::ReadyToDrive, Some((6_000, true))),
        (VehicleState::Standby, None),
        (VehicleState::Standby, Some((999, true))),
        (VehicleState::Standby, Some((6_000, false))),
        (VehicleState::Standby, Some((6_001, true))),
    ] {
        r.svc.state = state;
        r.svc.safety.motion_sample = sample;
        r.svc
            .hardware_request("handlebar:lock", &mut r.bus, &mut Hw::new(&r.dev));
        assert_ne!(r.out(OUT_HANDLEBAR_LOCK_CLOSE).as_deref(), Some("1"));
    }
    r.svc.safety.motion_sample = Some((6_000, true));
    r.svc
        .hardware_request("handlebar:lock", &mut r.bus, &mut Hw::new(&r.dev));
    assert_eq!(r.out(OUT_HANDLEBAR_LOCK_CLOSE).as_deref(), Some("1"));
    // The same lowest-level funnel protects restoration/retry callers.
    r.svc.state = VehicleState::ReadyToDrive;
    assert!(!r
        .svc
        .write_output(&mut Hw::new(&r.dev), OUT_HANDLEBAR_LOCK_CLOSE, true));
}

#[test]
fn manual_drive_entry_cannot_bypass_a_locked_or_unreadable_steering_sensor() {
    let mut r = Rig::new();
    r.svc
        .force_state(VehicleState::ReadyToDrive, &mut r.bus, &mut Hw::new(&r.dev));
    assert_eq!(r.svc.state(), VehicleState::Parked);
    assert_eq!(r.out(OUT_ENGINE_BRAKE).as_deref(), Some("1"));
    assert!(r.fault_active(&FAULT_STEERING_UNLOCK_FAILED.to_string()));
}

#[test]
fn lost_motion_proof_coasts_an_already_active_closing_coil() {
    let mut r = Rig::new();
    for line in [
        IN_KICKSTAND,
        IN_HANDLEBAR_POSITION,
        IN_HANDLEBAR_LOCK_SENSOR,
    ] {
        r.dev.inject(&format!("in:{line}"), "1");
    }
    r.svc.safety.motion_sample = Some((0, true));
    assert!(r
        .svc
        .pulse_handlebar_lock(&mut r.bus, &mut Hw::new(&r.dev), true));
    // No ECU proof exists on the bus: the next pump must release the coil.
    r.svc.pump(&mut r.bus, &mut Hw::new(&r.dev));
    assert_eq!(r.out(OUT_HANDLEBAR_LOCK_CLOSE).as_deref(), Some("0"));
    assert_eq!(r.svc.steering.lock_verify_at, None);
}

#[test]
fn normal_shutdown_keeps_ecu_until_lock_is_confirmed_then_cuts_it() {
    let mut r = Rig::new();
    for line in [
        IN_KICKSTAND,
        IN_SEATBOX_LOCK_SENSOR,
        IN_HANDLEBAR_LOCK_SENSOR,
    ] {
        r.dev.inject(&format!("in:{line}"), "1");
    }
    r.svc.safety.motion_sample = Some((0, true));
    r.send(Q_STATE, "unlock");
    r.send(Q_STATE, "lock");
    assert_eq!(r.engine_rail().as_deref(), Some("1"));
    assert_eq!(r.state(), "shutting-down");
    r.input(IN_HANDLEBAR_POSITION, true);
    assert_eq!(r.out(OUT_HANDLEBAR_LOCK_CLOSE).as_deref(), Some("1"));
    r.dev.inject(&format!("in:{IN_HANDLEBAR_LOCK_SENSOR}"), "0");
    r.advance(1600);
    assert_eq!(r.engine_rail().as_deref(), Some("0"));
    r.advance(T_SHUTDOWN_TIMEOUT - 1600);
    assert_eq!(r.state(), "stand-by");
}

#[test]
fn normal_shutdown_cuts_dbc_at_shutdown_timeout_while_lock_window_stays_open() {
    let mut r = Rig::new();
    for line in [
        IN_KICKSTAND,
        IN_SEATBOX_LOCK_SENSOR,
        IN_HANDLEBAR_LOCK_SENSOR,
    ] {
        r.dev.inject(&format!("in:{line}"), "1");
    }
    r.dev.inject(&format!("in:{IN_HANDLEBAR_POSITION}"), "0");
    r.svc.safety.motion_sample = Some((0, true));
    r.send(Q_STATE, "unlock");
    assert_eq!(r.rail().as_deref(), Some("1"));
    r.send(Q_STATE, "lock");
    assert_eq!(r.state(), "shutting-down");
    assert_eq!(r.engine_rail().as_deref(), Some("1"));
    assert_eq!(r.rail().as_deref(), Some("1"));

    // At T_SHUTDOWN_TIMEOUT (5 s), the DBC power rail must cut and the vehicle
    // must enter stand-by even though the 60 s steering-lock window is still
    // open (bars out of detent). The ECU rail stays on until locking finishes.
    r.advance(T_SHUTDOWN_TIMEOUT);
    assert_eq!(r.state(), "stand-by");
    assert_eq!(r.rail().as_deref(), Some("0"));
    assert_eq!(r.engine_rail().as_deref(), Some("1"));

    // Turning the bars into the detent in stand-by completes locking and cuts
    // the ECU rail.
    r.svc.safety.motion_sample = Some((r.svc.now, true));
    r.input(IN_HANDLEBAR_POSITION, true);
    assert_eq!(r.out(OUT_HANDLEBAR_LOCK_CLOSE).as_deref(), Some("1"));
    r.dev.inject(&format!("in:{IN_HANDLEBAR_LOCK_SENSOR}"), "0");
    r.advance(1600);
    assert_eq!(r.engine_rail().as_deref(), Some("0"));
}

/// A running broker, the service on one client and the scenario on another.
struct Rig {
    _broker: BrokerProc,
    peer: Client,
    bus: Client,
    svc: Service,
    clock: Clock,
    dev: Devices,
    /// Optional GPIO output whose writes fail for fault-injection testing.
    fail: Option<String>,
}

impl Rig {
    fn new() -> Rig {
        Self::with_peer(|_| {})
    }

    /// Build a rig, letting the caller seed the bus before `start()` runs
    /// (the clean-boot cleanup case).
    fn with_peer(seed: impl FnOnce(&mut Client)) -> Rig {
        Self::with_peer_and_dev(seed, |_| {})
    }

    /// As `with_peer`, but the caller also seeds the scripted device's input
    /// lines before `start()` reads them (a lever already held at boot).
    fn with_peer_and_dev(seed: impl FnOnce(&mut Client), seed_dev: impl FnOnce(&Devices)) -> Rig {
        Self::with_config(ServiceConfig::default(), seed, seed_dev)
    }

    /// Build a rig with a non-default configuration.
    fn with_config(
        cfg: ServiceConfig,
        seed: impl FnOnce(&mut Client),
        seed_dev: impl FnOnce(&Devices),
    ) -> Rig {
        let bin = broker_binary(None).unwrap_or_else(|e| {
            panic!("scootie-broker not built: {e}\nrepro: cargo build --workspace")
        });
        let dir = unique_run_dir(&default_base_dir());
        let mut broker = BrokerProc::start(&bin, &dir, "").expect("start broker");
        let mut peer = broker
            .connect(Duration::from_secs(10))
            .expect("connect broker");
        seed(&mut peer);
        let mut bus = Client::connect(broker.socket()).expect("service connect");
        let clock = Clock::virtual_clock();
        let dev = Devices::scripted(clock.clone());
        seed_dev(&dev);
        let mut svc = Service::new(cfg);
        let mut hw = Hw::new(&dev);
        svc.start(&mut bus, &mut hw).expect("service start");
        Rig {
            _broker: broker,
            peer,
            bus,
            svc,
            clock,
            dev,
            fail: None,
        }
    }

    fn send(&mut self, queue: &str, payload: &str) {
        self.peer
            .queue_send(queue, payload.as_bytes())
            .unwrap_or_else(|e| panic!("queue_send {queue}={payload}: {e}"));
        let mut hw = Hw {
            dev: &self.dev,
            fail: self.fail.as_deref(),
        };
        self.svc.drain_commands(&mut self.bus, &mut hw);
    }

    /// Advance the virtual clock by `ms`, firing every timer on the way.
    fn advance(&mut self, ms: u64) {
        self.clock.advance(ms);
        let now = self.clock.now_ms();
        let mut hw = Hw {
            dev: &self.dev,
            fail: self.fail.as_deref(),
        };
        self.svc.advance_to(now, &mut self.bus, &mut hw);
    }

    /// The last value driven onto `line`.
    fn rail_of(&self, line: &str) -> Option<String> {
        let line = format!("out:{line}");
        self.dev
            .recorded()
            .into_iter()
            .rfind(|a| a.line == line)
            .map(|a| a.value)
    }

    /// The last value driven onto the dashboard rail.
    fn rail(&self) -> Option<String> {
        self.rail_of(OUT_DASHBOARD_POWER)
    }

    /// The last value driven onto the engine rail.
    fn engine_rail(&self) -> Option<String> {
        self.rail_of(OUT_ENGINE_POWER)
    }

    fn flag(&mut self) -> Option<String> {
        self.peer
            .state_get(StateKey::Vehicle)
            .expect("state_get vehicle")
            .get(F_DBC_UPDATING)
            .map(|v| v.to_string())
    }

    fn members(&mut self) -> Vec<String> {
        self.peer.set_all(SET_POWER_INHIBITS).expect("set_all")
    }

    fn journal_has(&self, needle: &str) -> bool {
        self.svc.journal().iter().any(|l| l.contains(needle))
    }

    /// The published `vehicle.state`.
    fn state(&mut self) -> String {
        self.peer
            .state_get(StateKey::Vehicle)
            .expect("state_get vehicle")
            .get("state")
            .map(|v| v.to_string())
            .unwrap_or_default()
    }

    /// The `vehicle.restore-attempt` marker, or `None` when it is absent.
    fn marker(&mut self) -> Option<String> {
        self.peer
            .state_get(StateKey::Vehicle)
            .expect("state_get vehicle")
            .get(F_RESTORE_ATTEMPT)
            .map(|v| v.to_string())
    }

    /// The `vehicle:fault` set members.
    fn faults(&mut self) -> Vec<String> {
        self.peer
            .set_all(&format!("{FAULT_GROUP}:fault"))
            .expect("set_all vehicle:fault")
    }

    /// Is this fault code active on `vehicle:fault`?
    fn fault_active(&mut self, code: &str) -> bool {
        self.faults().iter().any(|c| c == code)
    }

    /// The cue block `Start()` plays after a restore, isolated from the entry
    /// action's own cues: the block runs between the restore's state publish
    /// and the final one. A refused (or declined) restore publishes no state
    /// in between, so the window is empty for it.
    fn restore_cues(&self) -> Vec<u8> {
        let journal = self.svc.journal();
        let publishes: Vec<usize> = journal
            .iter()
            .enumerate()
            .filter(|(_, l)| l.starts_with("bus:vehicle.state=") && !l.contains("(early)"))
            .map(|(i, _)| i)
            .collect();
        let stop = *publishes.last().expect("start always publishes state");
        let start = publishes[publishes.len().saturating_sub(2)];
        journal[start + 1..stop]
            .iter()
            .filter_map(|l| l.strip_prefix("cue:")?.split('@').next()?.parse().ok())
            .collect()
    }

    /// Press/release both brake levers, delivering each edge the way the
    /// GPIO callback does.
    fn set_both_brakes(&mut self, on: bool) {
        for line in [IN_BRAKE_LEFT, IN_BRAKE_RIGHT] {
            self.dev
                .inject(&format!("in:{line}"), if on { "1" } else { "0" });
            let mut hw = Hw {
                dev: &self.dev,
                fail: self.fail.as_deref(),
            };
            self.svc.input(line, on, &mut self.bus, &mut hw);
        }
    }

    /// Write a settings field and let the watcher observe it.
    fn write_setting(&mut self, key: &str, value: &str) {
        self.peer
            .state_push(
                StateKey::Settings,
                &[(key.to_string(), Val::Text(value.to_string()))],
            )
            .expect("settings write");
        let mut hw = Hw {
            dev: &self.dev,
            fail: self.fail.as_deref(),
        };
        self.svc.pump(&mut self.bus, &mut hw);
    }

    /// Publish the live `power-manager.hibernate-request-id`.
    fn set_pm_request(&mut self, id: &str) {
        self.peer
            .state_push(
                StateKey::PowerManager,
                &[(
                    F_HIBERNATE_REQUEST_ID.to_string(),
                    Val::Text(id.to_string()),
                )],
            )
            .expect("pm write");
    }

    /// Deliver one physical input edge, the way the GPIO callback does.
    fn input(&mut self, line: &str, value: bool) {
        self.dev
            .inject(&format!("in:{line}"), if value { "1" } else { "0" });
        let mut hw = Hw {
            dev: &self.dev,
            fail: self.fail.as_deref(),
        };
        self.svc.input(line, value, &mut self.bus, &mut hw);
    }

    /// A field of the `vehicle` hash.
    fn veh(&mut self, field: &str) -> Option<String> {
        self.peer
            .state_get(StateKey::Vehicle)
            .expect("state_get vehicle")
            .get(field)
            .map(|v| v.to_string())
    }

    /// The last value driven onto an output line.
    fn out(&self, line: &str) -> Option<String> {
        let line = format!("out:{line}");
        self.dev
            .recorded()
            .into_iter()
            .rfind(|a| a.line == line)
            .map(|a| a.value)
    }

    /// Every `set_usb0` the service performed, in order.
    fn usb0_writes(&self) -> Vec<String> {
        self.dev
            .recorded()
            .into_iter()
            .filter(|a| a.line == "usb0")
            .map(|a| a.value)
            .collect()
    }

    /// Every `set_dbc_led` the service performed, in order (`color:brightness`).
    fn dbc_writes(&self) -> Vec<String> {
        self.dev
            .recorded()
            .into_iter()
            .filter(|a| a.line == "dbc_led")
            .map(|a| a.value)
            .collect()
    }

    /// `system.usb0-gate`, absent when the service has recorded nothing.
    fn usb0_gate_field(&mut self) -> Option<String> {
        self.peer
            .state_get(StateKey::System)
            .expect("state_get system")
            .get("usb0-gate")
            .map(|v| v.to_string())
    }

    /// How many times the gate decision was published (journal notes).
    fn usb0_gate_publications(&self) -> usize {
        self.svc
            .journal()
            .iter()
            .filter(|l| l.starts_with("bus:system.usb0-gate="))
            .count()
    }

    /// Drive the dashboard rail through the same path the FSM uses.
    fn set_dashboard_power(&mut self, enabled: bool) {
        let mut hw = Hw {
            dev: &self.dev,
            fail: self.fail.as_deref(),
        };
        self.svc
            .set_power(&mut self.bus, &mut hw, OUT_DASHBOARD_POWER, enabled);
    }

    /// One bus watcher step (no clock movement).
    fn pump(&mut self) {
        let mut hw = Hw {
            dev: &self.dev,
            fail: self.fail.as_deref(),
        };
        self.svc.pump(&mut self.bus, &mut hw);
    }

    /// Publish the keycard hash and let the watcher see it.
    fn set_keycard(&mut self, auth: Option<&str>, tap: Option<i64>) {
        let mut fields = Vec::new();
        if let Some(a) = auth {
            fields.push(("authentication".to_string(), Val::Text(a.to_string())));
        }
        if let Some(t) = tap {
            fields.push(("tap".to_string(), Val::Int(t)));
        }
        self.peer
            .state_push(StateKey::Keycard, &fields)
            .expect("keycard write");
        self.pump();
    }

    /// How often the service dispatched `KeycardAuth` (a transition or an
    /// explicit drop both name the event in the journal).
    fn keycard_auth_count(&self) -> usize {
        self.svc
            .journal()
            .iter()
            .filter(|l| l.contains("keycard-auth"))
            .count()
    }

    /// Publish `ble.status` and let the watcher see it.
    fn set_ble(&mut self, status: &str) {
        self.peer
            .state_push(
                StateKey::Ble,
                &[("status".into(), Val::Text(status.into()))],
            )
            .expect("ble write");
        let mut hw = Hw {
            dev: &self.dev,
            fail: self.fail.as_deref(),
        };
        self.svc.pump(&mut self.bus, &mut hw);
    }

    /// The next `count` retained `input-events` entries, decoded.
    fn input_events(&mut self, count: usize) -> Vec<String> {
        self.peer
            .topic_subscribe(TOPIC_INPUT_EVENTS, 0)
            .expect("subscribe input-events");
        let mut out = Vec::new();
        while out.len() < count {
            match self.peer.next_notification() {
                Ok(scootie_bus::client::Notification::TopicEntry { topic, payload, .. })
                    if topic == TOPIC_INPUT_EVENTS =>
                {
                    out.push(String::from_utf8_lossy(&payload).into_owned());
                }
                Ok(_) => {}
                Err(e) => panic!("input-events read: {e}"),
            }
        }
        out
    }
}

/// The DBC update watchdog cut is scheduled five seconds out, not synchronous.
#[test]
fn watchdog_expiry_schedules_the_cut_five_seconds_out() {
    let mut r = Rig::new();
    r.peer
        .set_add(SET_POWER_INHIBITS, INHIBIT_DBC_INSTALL)
        .expect("seed install:dbc");
    r.send(Q_UPDATE, CMD_UPDATE_START_DBC);
    assert_eq!(
        r.rail().as_deref(),
        Some("1"),
        "start-dbc must hold the rail"
    );

    r.advance(T_DBC_WATCHDOG - 1);
    assert_eq!(
        r.flag().as_deref(),
        Some("true"),
        "the fallback watchdog must not fire one ms early"
    );

    r.advance(1);
    assert_eq!(
        r.flag().as_deref(),
        Some("false"),
        "the watchdog must clear the flag"
    );
    assert_eq!(
        r.rail().as_deref(),
        Some("1"),
        "the cut must be deferred, not immediate"
    );
    assert!(
        r.journal_has("timer:dashboard-cut="),
        "the deferred cut must be noted in the journal"
    );
    assert!(
        !r.members().iter().any(|m| m == INHIBIT_DBC_INSTALL),
        "install:dbc must go on expiry"
    );

    r.advance(T_DASHBOARD_CUT_DELAY - 1);
    assert_eq!(
        r.rail().as_deref(),
        Some("1"),
        "the cut must not fire before its deadline"
    );
    r.advance(1);
    assert_eq!(
        r.rail().as_deref(),
        Some("0"),
        "the scheduled cut must fire five seconds after the watchdog"
    );
}

/// `dashboard:off` is refused mid-update unless the `force` third part is
/// present.
#[test]
fn dashboard_off_is_refused_mid_update_and_force_overrides_it() {
    let mut r = Rig::new();
    r.send(Q_UPDATE, CMD_UPDATE_START_DBC);

    r.send(Q_HARDWARE, "dashboard:off");
    assert_eq!(
        r.rail().as_deref(),
        Some("1"),
        "dashboard:off must be refused while dbc-updating"
    );
    assert!(r.journal_has("refused"), "the refusal must be recorded");

    r.send(Q_HARDWARE, "dashboard:off:force");
    assert_eq!(
        r.rail().as_deref(),
        Some("0"),
        "dashboard:off:force must override the hold"
    );
}

/// `install:dbc` is the installer's block, and the vehicle removes it at a
/// clean boot and on `complete-dbc`.
#[test]
fn clean_boot_and_complete_dbc_remove_install_dbc() {
    let mut r = Rig::with_peer(|peer| {
        peer.set_add(SET_POWER_INHIBITS, INHIBIT_DBC_INSTALL)
            .expect("seed install:dbc");
    });
    assert!(
        !r.members().iter().any(|m| m == INHIBIT_DBC_INSTALL),
        "a non-restore boot must clear the stale install:dbc block"
    );

    r.peer
        .set_add(SET_POWER_INHIBITS, INHIBIT_DBC_INSTALL)
        .expect("seed install:dbc");
    r.send(Q_UPDATE, CMD_UPDATE_START_DBC);
    r.send(Q_UPDATE, CMD_UPDATE_COMPLETE_DBC);
    let members = r.members();
    assert!(
        !members.iter().any(|m| m == INHIBIT_DBC_INSTALL),
        "complete-dbc must clear install:dbc: {members:?}"
    );
    assert!(
        !members.iter().any(|m| m == INHIBIT_DBC_UPDATE),
        "complete-dbc must clear the update marker: {members:?}"
    );
}

/// A non-force `dashboard:off` asks the DBC to halt cleanly and waits
/// `T_DBC_POWEROFF_GRACE` before cutting the rail; `:force` skips both.
#[test]
fn dashboard_off_waits_for_the_dbc_to_halt_unless_forced() {
    let mut r = Rig::new();
    r.send(Q_HARDWARE, "dashboard:on");
    r.send(Q_HARDWARE, "dashboard:off");
    assert!(
        r.journal_has("queue:dbc:command=poweroff") && !r.journal_has("suppressed"),
        "a clean off must ask the DBC to halt"
    );
    assert_eq!(
        r.rail().as_deref(),
        Some("1"),
        "the rail must survive the grace window"
    );
    r.advance(T_DBC_POWEROFF_GRACE - 1);
    assert_eq!(
        r.rail().as_deref(),
        Some("1"),
        "the cut must not fire before its deadline"
    );
    r.advance(1);
    assert_eq!(
        r.rail().as_deref(),
        Some("0"),
        "the cut must land after the grace"
    );

    let mut r = Rig::new();
    r.send(Q_HARDWARE, "dashboard:on");
    r.send(Q_HARDWARE, "dashboard:off:force");
    assert_eq!(r.rail().as_deref(), Some("0"), ":force must cut at once");
    assert!(
        !r.journal_has("queue:dbc:command=poweroff"),
        ":force must skip the clean halt"
    );
}

/// During shutdown, the clean `dbc:command poweroff` is suppressed while a DBC
/// update is in progress so the DBC is not told to halt mid-install.
///
/// The rig starts in `stand-by`, whose only exit to `shutting-down` is
/// `DbcUpdateComplete` — and that clears the flag first, which is the clean
/// case. So the load-bearing case needs a real rider shutdown: `unlock` to
/// `parked`, then `lock` with the seatbox closed.
#[test]
fn shutdown_suppresses_the_dbc_poweroff_during_an_update() {
    let mut r = Rig::new();
    r.dev.inject(&format!("in:{IN_SEATBOX_LOCK_SENSOR}"), "1");
    r.send(Q_STATE, "unlock");
    r.send(Q_UPDATE, CMD_UPDATE_START_DBC);
    r.send(Q_STATE, "lock");
    assert!(
        r.journal_has("queue:dbc:command=poweroff suppressed"),
        "an update in flight must suppress the clean halt"
    );

    let mut r = Rig::new();
    r.dev.inject(&format!("in:{IN_SEATBOX_LOCK_SENSOR}"), "1");
    r.send(Q_STATE, "unlock");
    r.send(Q_STATE, "lock");
    assert!(
        r.journal_has("queue:dbc:command=poweroff") && !r.journal_has("suppressed"),
        "an ordinary shutdown still asks the DBC for the clean halt"
    );
}

// ------------------------------------------------------------ hibernation

/// The shutdown abort is a guard on the transition, not a caller-side check:
/// once the DBC has been told to halt, `unlock` cannot turn the vehicle around.
#[test]
fn can_abort_shutdown_guards_the_abort_transition() {
    let mut r = Rig::new();
    r.dev.inject(&format!("in:{IN_SEATBOX_LOCK_SENSOR}"), "1");
    r.send(Q_STATE, "unlock");
    r.send(Q_STATE, "lock");
    assert_eq!(r.state(), "shutting-down", "setup: not shutting down");
    assert!(
        r.svc.dbc_ota.poweroff_sent,
        "the clean halt must have set the veto"
    );

    let mut hw = Hw::new(&r.dev);
    r.svc.dispatch(Event::Unlock, &mut r.bus, &mut hw);
    assert_eq!(
        r.state(),
        "shutting-down",
        "a halted DBC must block the abort"
    );

    r.svc.dbc_ota.poweroff_sent = false;
    let mut hw = Hw::new(&r.dev);
    r.svc.dispatch(Event::Unlock, &mut r.bus, &mut hw);
    assert_eq!(
        r.state(),
        "parked",
        "the abort must run once the DBC is not halting"
    );
}

/// The `scooter.brake-hibernation` setting gates the **entry** transition only.
/// Turning it off mid-hold must still let the rider cancel by releasing the
/// levers, while with it off a fresh hold goes nowhere.
#[test]
fn brake_hibernation_setting_gates_entry_not_cancel() {
    let mut r = Rig::new();
    r.send(Q_STATE, "unlock");
    assert_eq!(r.state(), "parked", "setup: not parked");

    r.set_both_brakes(true);
    assert!(
        r.journal_has("fsm:hibernation-initial-hold"),
        "both brakes must arm the silent hold"
    );

    // The rider turns the setting off mid-hold, then releases the levers.
    r.write_setting(S_BRAKE_HIBERNATION, "disabled");
    r.set_both_brakes(false);
    assert_eq!(
        r.state(),
        "parked",
        "releasing the levers must cancel the hold"
    );

    // With the setting off, holding both levers goes nowhere.
    let before = r.svc.journal().len();
    r.set_both_brakes(true);
    assert_eq!(r.state(), "parked", "a disabled setting must block entry");
    assert!(
        !r.svc.journal()[before..]
            .iter()
            .any(|l| l.contains("hibernation-initial-hold")),
        "no hold may be entered with the setting disabled"
    );
}

/// With `scooter.brake-hibernation` disabled from the start, holding both
/// levers in parked stays parked.
#[test]
fn brake_hibernation_disabled_blocks_entry() {
    let mut r = Rig::new();
    r.send(Q_STATE, "unlock");
    r.write_setting(S_BRAKE_HIBERNATION, "disabled");
    r.set_both_brakes(true);
    assert_eq!(r.state(), "parked", "a disabled setting must block entry");
    assert!(!r.journal_has("fsm:hibernation-initial-hold"));
}

/// A brake-hold confirmation runs the full 15 s / 15 s force / 3 s sequence,
/// reaches shutdown, and submits exactly one `hibernate-manual` **after**
/// stand-by is published.
#[test]
fn physical_hibernate_submits_one_request_after_standby() {
    let mut r = Rig::new();
    r.send(Q_STATE, "unlock");
    r.set_both_brakes(true);
    // 15 s hold -> awaiting-confirm (published waiting-hibernation).
    r.advance(T_HIBERNATION_INITIAL);
    assert_eq!(
        r.state(),
        "waiting-hibernation",
        "the hold must announce itself"
    );
    // Both levers held -> the force window advances to the final confirm.
    r.advance(T_HIBERNATION_FORCE);
    assert_eq!(r.state(), "waiting-hibernation-confirm");
    // Final dwell -> shutdown.
    r.advance(T_HIBERNATION_FINAL);
    assert_eq!(r.state(), "shutting-down");
    assert!(
        !r.journal_has("queue:scooter:power=hibernate-manual"),
        "no request before standby"
    );

    r.advance(T_SHUTDOWN_TIMEOUT);
    assert_eq!(r.state(), "stand-by");
    assert_eq!(
        r.svc
            .journal()
            .iter()
            .filter(|l| l.contains("queue:scooter:power=hibernate-manual"))
            .count(),
        1,
        "the physical confirmation must submit exactly one manual request"
    );
    let standby = r.svc.journal_pos("bus:vehicle.state=stand-by").unwrap();
    let manual = r
        .svc
        .journal_pos("queue:scooter:power=hibernate-manual")
        .unwrap();
    assert!(
        standby < manual,
        "the request must follow the stand-by publish"
    );
}

/// A `prepare-hibernate:<id>` for a live request from `parked` prepares the
/// vehicle (shutting-down, engine power cut, DBC asked to halt) and, being
/// PM-originated, submits **no** `hibernate-manual` at standby.
#[test]
fn pm_preparation_from_parked_shuts_down_without_a_manual_request() {
    let mut r = Rig::new();
    r.send(Q_STATE, "unlock");
    r.set_pm_request("req-1");
    r.send(Q_STATE, "prepare-hibernate:req-1");
    assert_eq!(
        r.state(),
        "shutting-down",
        "a live preparation must prepare the vehicle"
    );
    assert!(
        r.journal_has("queue:dbc:command=poweroff"),
        "the DBC must be asked to halt"
    );

    r.advance(T_SHUTDOWN_TIMEOUT);
    assert_eq!(r.state(), "stand-by");
    assert!(
        !r.journal_has("queue:scooter:power=hibernate-manual"),
        "vehicle preparation must not overwrite scootie-pm's own intent"
    );
}

/// A preparation whose state is not parked, or whose id no longer matches,
/// changes nothing and reports the failure back to `scootie-pm`.
#[test]
fn stale_or_wrong_state_preparation_is_reported_failed() {
    // Not parked: stand-by, with a matching id.
    let mut r = Rig::new();
    r.set_pm_request("req-1");
    r.send(Q_STATE, "prepare-hibernate:req-1");
    assert_eq!(
        r.state(),
        "stand-by",
        "preparation must not move a non-parked state"
    );
    assert!(r.journal_has("hibernate-preparation-failed:req-1"));

    // Parked, but the id was replaced by a newer request.
    let mut r = Rig::new();
    r.send(Q_STATE, "unlock");
    r.set_pm_request("replacement");
    r.send(Q_STATE, "prepare-hibernate:obsolete");
    assert_eq!(
        r.state(),
        "parked",
        "a stale preparation must not shut down"
    );
    assert!(r.journal_has("hibernate-preparation-failed:obsolete"));
    assert!(!r.journal_has("queue:dbc:command=poweroff"));
}

/// An `unlock` that arrives once the DBC is already halting drops the armed
/// request and tells `scootie-pm`, then replays from stand-by.
#[test]
fn unlock_during_preparation_cancels_the_power_intent() {
    let mut r = Rig::new();
    r.send(Q_STATE, "unlock");
    r.set_pm_request("req-1");
    r.send(Q_STATE, "prepare-hibernate:req-1");
    assert_eq!(r.state(), "shutting-down");

    r.send(Q_STATE, "unlock");
    assert_eq!(
        r.state(),
        "shutting-down",
        "the committed shutdown cannot abort"
    );
    assert_eq!(
        r.svc
            .journal()
            .iter()
            .filter(|l| l.contains("queue:scooter:power=hibernate-cancel"))
            .count(),
        1,
        "the deferred unlock must cancel the hibernation request"
    );
    assert!(!r.svc.hibernation.request && !r.svc.hibernation.physical_request);
}

/// A hibernation request drops a DBC-download hold so the poweroff proceeds
/// when no installer-owned `install:dbc` block is present.
#[test]
fn hibernation_overrides_a_dbc_update_hold() {
    let mut r = Rig::new();
    r.send(Q_STATE, "unlock");
    r.send(Q_UPDATE, CMD_UPDATE_START_DBC);
    r.set_pm_request("req-1");
    r.send(Q_STATE, "prepare-hibernate:req-1");

    assert_eq!(r.state(), "shutting-down");
    assert!(
        r.journal_has("dropping the DBC update hold"),
        "the hold must be dropped"
    );
    assert!(
        r.journal_has("queue:dbc:command=poweroff") && !r.journal_has("suppressed"),
        "the poweroff must proceed once the hold is dropped"
    );
    assert!(
        !r.members().iter().any(|m| m == INHIBIT_DBC_UPDATE),
        "the update marker must be removed: {:?}",
        r.members()
    );
}

/// An installer-owned `install:dbc` block outranks a hibernation request: the
/// DBC is not told to halt, the rail stays powered, and neither inhibitor is
/// removed.
#[test]
fn hibernation_does_not_remove_a_dashboard_install_block() {
    let mut r = Rig::new();
    r.peer
        .set_add(SET_POWER_INHIBITS, INHIBIT_DBC_INSTALL)
        .expect("seed install:dbc");
    r.send(Q_STATE, "unlock");
    r.send(Q_UPDATE, CMD_UPDATE_START_DBC);
    r.set_pm_request("req-1");
    r.send(Q_STATE, "prepare-hibernate:req-1");

    assert_eq!(r.state(), "shutting-down");
    assert!(
        r.journal_has("queue:dbc:command=poweroff suppressed"),
        "an install block must keep the DBC halt suppressed"
    );
    assert_eq!(
        r.rail().as_deref(),
        Some("1"),
        "the install must keep the dashboard powered"
    );
    let members = r.members();
    assert!(
        members.iter().any(|m| m == INHIBIT_DBC_INSTALL),
        "install:dbc must survive: {members:?}"
    );
    assert!(
        members.iter().any(|m| m == INHIBIT_DBC_UPDATE),
        "dbc-update must survive: {members:?}"
    );
}

// -------------------------------------------------------------- restore

/// Build a rig whose previous session left `saved` as the published state
/// and, when given, a restore marker naming `marker`.
fn with_saved(saved: &str, marker: Option<&str>) -> Rig {
    let saved = saved.to_string();
    let marker = marker.map(str::to_string);
    Rig::with_peer(move |peer| {
        peer.state_push(
            StateKey::Vehicle,
            &[("state".to_string(), Val::Text(saved))],
        )
        .expect("seed vehicle.state");
        if let Some(m) = marker {
            peer.state_push(
                StateKey::Vehicle,
                &[(F_RESTORE_ATTEMPT.to_string(), Val::Text(m))],
            )
            .expect("seed restore marker");
        }
    })
}

/// As `with_saved`, with input lines already asserted at boot (a lever held
/// through the restart).
fn with_saved_and_inputs(saved: &str, inputs: &'static [(&'static str, bool)]) -> Rig {
    let saved = saved.to_string();
    Rig::with_peer_and_dev(
        move |peer| {
            peer.state_push(
                StateKey::Vehicle,
                &[("state".to_string(), Val::Text(saved))],
            )
            .expect("seed vehicle.state");
        },
        move |dev| {
            for (line, on) in inputs {
                dev.inject(&format!("in:{line}"), if *on { "1" } else { "0" });
            }
        },
    )
}

/// A restart into each restorable state resumes that leaf, then drops the
/// restore-attempt marker.
///
/// One case deliberately does **not** publish back unchanged:
/// `waiting-hibernation` resumes `HibernationInitialHold`, which publishes
/// `parked` during the silent 15 s wait. The loop below therefore compares
/// against the leaf's own `wire()`, not the saved string.
#[test]
fn restart_resumes_each_restorable_state() {
    for (saved, want) in [
        ("stand-by", VehicleState::Standby),
        ("parked", VehicleState::Parked),
        ("ready-to-drive", VehicleState::ReadyToDrive),
        ("hop-on", VehicleState::HopOn),
        ("hop-on-learning", VehicleState::HopOnLearning),
        ("waiting-seatbox", VehicleState::WaitingSeatbox),
        // Deliberately asymmetric decode: the hold leaf publishes `parked`.
        ("waiting-hibernation", VehicleState::HibernationInitialHold),
        (
            "waiting-hibernation-advanced",
            VehicleState::HibernationAwaitingConfirm,
        ),
        (
            "waiting-hibernation-seatbox",
            VehicleState::HibernationSeatbox,
        ),
        (
            "waiting-hibernation-confirm",
            VehicleState::HibernationConfirm,
        ),
    ] {
        let mut r = if want == VehicleState::ReadyToDrive {
            with_saved_and_inputs(saved, &[(IN_HANDLEBAR_LOCK_SENSOR, true)])
        } else {
            with_saved(saved, None)
        };
        assert_eq!(
            r.svc.state(),
            want,
            "restore of {saved:?} resumed the wrong leaf"
        );
        assert_eq!(
            r.state(),
            want.wire(),
            "restore of {saved:?} published the wrong state"
        );
        assert!(
            r.journal_has("restore:"),
            "restore of {saved:?} was not journalled"
        );
        assert_eq!(
            r.marker(),
            None,
            "a concluded restore must clear the marker ({saved:?})"
        );
        assert!(
            !r.fault_active("20"),
            "a successful restore must not raise fault 20 ({saved:?})"
        );
        let want_cues: &[u8] = match want {
            VehicleState::Parked => &[CUE_STANDBY_TO_PARKED_BRAKE_OFF],
            VehicleState::ReadyToDrive => &[CUE_STANDBY_TO_PARKED_BRAKE_OFF, CUE_PARKED_TO_DRIVE],
            _ => &[],
        };
        assert_eq!(
            r.restore_cues(),
            want_cues,
            "restore of {saved:?} replayed the wrong cues"
        );
    }
}

/// A state outside [`VehicleState::from_restorable_wire`] is refused — the
/// machine stays in stand-by, fault 20 is raised, and `start()` still
/// **succeeds**, so a bad restore never becomes a restart loop.
#[test]
fn an_unrestorable_saved_state_is_refused_without_failing_start() {
    for saved in ["wat", "updating", "Parked"] {
        let mut r = with_saved(saved, None);
        assert_eq!(
            r.svc.state(),
            VehicleState::Standby,
            "{saved:?} must not move the machine"
        );
        assert_eq!(
            r.state(),
            "stand-by",
            "{saved:?} must leave stand-by published"
        );
        assert!(
            r.fault_active("20"),
            "{saved:?} must raise fault 20: {:?}",
            r.faults()
        );
        assert_eq!(r.marker(), None, "{saved:?} must leave no marker");
        assert_eq!(
            r.restore_cues(),
            Vec::<u8>::new(),
            "a refused restore must replay no cue ({saved:?})"
        );
    }
}

/// `shutting-down` is handed over, not refused: `start()` forces the state
/// after restore so its entry action arms the shutdown timeout and asks the
/// DBC to halt, and the timeout then lands the vehicle in stand-by.
#[test]
fn a_saved_shutting_down_is_handed_over_not_refused() {
    let mut r = with_saved("shutting-down", None);
    assert_eq!(r.svc.state(), VehicleState::ShuttingDown);
    assert_eq!(r.state(), "shutting-down");
    assert!(
        !r.fault_active("20"),
        "shutting-down must not raise the refusal fault"
    );
    assert_eq!(r.marker(), None);
    assert!(
        r.journal_has("queue:dbc:command=poweroff") && !r.journal_has("suppressed"),
        "the handover must ask the DBC for its clean halt"
    );
    assert!(r.svc.dbc_ota.poweroff_sent, "the DBC halt veto must be set");
    assert_eq!(
        r.svc.shutdown_at,
        Some(T_SHUTDOWN_TIMEOUT),
        "the handover must arm the shutdown timeout"
    );
    assert_eq!(
        r.restore_cues(),
        Vec::<u8>::new(),
        "shutting-down plays no restore cue"
    );

    r.advance(T_SHUTDOWN_TIMEOUT);
    assert_eq!(r.svc.state(), VehicleState::Standby);
    assert_eq!(r.state(), "stand-by", "the timeout must complete the cut");
    let published = r
        .svc
        .journal()
        .iter()
        .rposition(|l| l.starts_with("bus:vehicle.state=stand-by"))
        .expect("the timeout must publish stand-by");
    let timeout = r
        .svc
        .journal_pos("fsm:shutting-down -> stand-by on shutdown-timeout")
        .expect("the timeout must dispatch the shutdown transition");
    assert!(
        timeout < published,
        "the stand-by publish must follow the fired shutdown timeout"
    );
}

/// A saved `shutting-down` during a DBC install still hands over — the
/// timeout must run — while the clean halt stays suppressed just as during a
/// normal lock.
#[test]
fn a_saved_shutting_down_during_a_dbc_update_suppresses_the_halt() {
    let r = Rig::with_peer(|peer| {
        peer.state_push(
            StateKey::Vehicle,
            &[
                ("state".to_string(), Val::Text("shutting-down".to_string())),
                (F_DBC_UPDATING.to_string(), Val::Text("true".to_string())),
            ],
        )
        .expect("seed saved shutting-down during an update");
    });
    assert_eq!(r.svc.state(), VehicleState::ShuttingDown);
    assert!(
        r.journal_has("queue:dbc:command=poweroff suppressed"),
        "an update in flight must suppress the clean halt"
    );
    assert!(!r.svc.dbc_ota.poweroff_sent);
    assert_eq!(r.svc.shutdown_at, Some(T_SHUTDOWN_TIMEOUT));
}

/// The post-restore cue is chosen from the state the machine actually reached
/// and the two brake sensors — cue 1 for `parked`, cues 1 then 3 for
/// `ready-to-drive`, and cue 4 iff a lever reads pressed.
#[test]
fn a_restore_replays_cue_4_only_with_a_brake_pressed() {
    let r = with_saved_and_inputs("parked", &[(IN_BRAKE_LEFT, true)]);
    assert_eq!(
        r.restore_cues(),
        vec![CUE_STANDBY_TO_PARKED_BRAKE_OFF, CUE_BRAKE_OFF_TO_ON],
        "parked with a lever held must finish with cue 4"
    );

    let r = with_saved_and_inputs(
        "ready-to-drive",
        &[(IN_BRAKE_RIGHT, true), (IN_HANDLEBAR_LOCK_SENSOR, true)],
    );
    assert_eq!(
        r.restore_cues(),
        vec![
            CUE_STANDBY_TO_PARKED_BRAKE_OFF,
            CUE_PARKED_TO_DRIVE,
            CUE_BRAKE_OFF_TO_ON
        ],
        "ready-to-drive with a lever held must play 1, 3, 4"
    );
}

/// `shutting-down` is the one saved state whose marker does not decide
/// anything (`restore_fsm_state` returns before reading the marker): the
/// handover still runs, and entering the state drops the marker.
#[test]
fn a_saved_shutting_down_drops_the_restore_marker() {
    for marker in ["shutting-down", "parked"] {
        let mut r = with_saved("shutting-down", Some(marker));
        assert_eq!(r.svc.state(), VehicleState::ShuttingDown);
        assert!(!r.fault_active("20"));
        assert_eq!(
            r.marker(),
            None,
            "entering shutting-down must drop marker {marker:?}"
        );
    }
}

/// The marker a crash leaves behind suppresses the next restore of the same
/// state.
#[test]
fn a_restore_marker_suppresses_the_immediate_restore() {
    let mut r = with_saved("parked", Some("parked"));
    assert_eq!(
        r.svc.state(),
        VehicleState::Standby,
        "an interrupted restore must be refused"
    );
    assert_eq!(r.state(), "stand-by");
    assert!(r.fault_active("20"), "the refusal must raise fault 20");
    assert_eq!(r.marker(), None, "the marker is dropped once acted on");
}

/// A marker naming a *different* state is not this state's crash: the
/// restore proceeds and the marker is overwritten then cleared.
#[test]
fn a_marker_for_another_state_does_not_suppress_the_restore() {
    let mut r = with_saved("parked", Some("hop-on"));
    assert_eq!(
        r.svc.state(),
        VehicleState::Parked,
        "a stale marker must not block the restore"
    );
    assert!(!r.fault_active("20"));
    assert_eq!(r.marker(), None);
}

/// The clean-shutdown path drops the marker instead of waiting for a TTL the
/// bus does not have (`enter_shutting_down`).
#[test]
fn a_clean_shutdown_drops_the_restore_marker() {
    let mut r = Rig::new();
    // The restore path always clears its own marker; plant one the way a
    // mid-session crash would leave it.
    r.peer
        .state_push(
            StateKey::Vehicle,
            &[(
                F_RESTORE_ATTEMPT.to_string(),
                Val::Text("parked".to_string()),
            )],
        )
        .expect("plant marker");
    // A closed seatbox is what makes an at-rest lock shut down rather than
    // fall back to `waiting-seatbox`.
    r.dev.inject(&format!("in:{IN_SEATBOX_LOCK_SENSOR}"), "1");
    r.send(Q_STATE, "unlock");
    r.send(Q_STATE, "lock");
    assert_eq!(
        r.state(),
        "shutting-down",
        "setup: lock must reach shutting-down"
    );
    assert_eq!(
        r.marker(),
        None,
        "entering shutting-down must drop the marker"
    );
}

/// A restore-refusal fault from a previous power session is reconciled at boot
/// so it cannot outlive its cause.
#[test]
fn a_clean_boot_clears_a_stale_restore_fault() {
    let mut r = Rig::with_peer(|peer| {
        peer.fault_raise(FAULT_GROUP, "20").expect("seed fault");
    });
    assert!(
        !r.fault_active("20"),
        "a boot must drop the previous refusal: {:?}",
        r.faults()
    );
}

// -------------------------------------------------- pre-init rail seeding

/// A rig whose previous session left `saved` published, plus any extra
/// `vehicle` fields the case needs (the persisted dashboard rail, the
/// DBC-updating flag).
fn with_saved_and(saved: &str, extra: &[(&str, &str)]) -> Rig {
    let saved = saved.to_string();
    let extra: Vec<(String, String)> = extra
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    Rig::with_peer(move |peer| {
        let mut fields = vec![("state".to_string(), Val::Text(saved))];
        fields.extend(extra.iter().map(|(k, v)| (k.clone(), Val::Text(v.clone()))));
        peer.state_push(StateKey::Vehicle, &fields)
            .expect("seed vehicle");
    })
}

/// Boot seeding of the **engine** rail from the saved state.
///
/// The write is checked against the journal rather than only the final line
/// value: for `parked` and `ready-to-drive` the entry action writes engine
/// power too, so the final value cannot tell the seeding from the entry. The
/// seeding is the only writer ahead of the restore, so a seeded rail must sit
/// in the journal *before* the restore it belongs to.
#[test]
fn boot_seeds_the_engine_rail_from_the_saved_state() {
    for (saved, want) in [
        ("ready-to-drive", "1"),
        ("parked", "1"),
        ("hop-on", "1"),
        ("hop-on-learning", "1"),
        ("stand-by", "0"),
        ("waiting-seatbox", "0"),
        ("waiting-hibernation", "0"),
        // Refused by restore and outside the powered set.
        ("updating", "0"),
        ("wat", "0"),
        // Nothing persisted: defaults to low.
        ("", "0"),
    ] {
        let r = with_saved(saved, None);
        let seeded = r.svc.journal_pos(&format!("gpio:{OUT_ENGINE_POWER}=1"));
        let restored = r.svc.journal_pos("restore:");
        assert_eq!(
            seeded.is_some(),
            want == "1",
            "engine rail seeded for {saved:?}: journal={:?}",
            r.svc.journal()
        );
        if want == "1" {
            assert!(
                    seeded < restored,
                    "the {saved:?} seed must precede the restore: seeded={seeded:?} restored={restored:?}"
                );
        }
        // A restored `hop-on` touches no rail, so what the seed wrote is what
        // the vehicle runs on.
        if saved == "hop-on" {
            assert_eq!(
                r.engine_rail().as_deref(),
                Some(want),
                "hop-on must keep the seeded rail"
            );
        }
    }
}

/// The dashboard rail is seeded from the **persisted** `vehicle.dashboard:power`
/// field — not from the saved state — and stand-by's own entry still cuts it,
/// so a seeded `on` survives as the write before the cut.
#[test]
fn boot_seeds_the_dashboard_rail_from_the_persisted_value() {
    let r = with_saved_and("stand-by", &[("dashboard:power", "on")]);
    let seeded = r
        .svc
        .journal_pos(&format!("gpio:{OUT_DASHBOARD_POWER}=1"))
        .expect("the persisted rail must be seeded on");
    let cut = r
        .svc
        .journal_pos(&format!("gpio:{OUT_DASHBOARD_POWER}=0"))
        .expect("stand-by must cut the rail");
    assert!(
        seeded < cut,
        "the seed must precede stand-by's cut: seeded={seeded} cut={cut}"
    );
    assert_eq!(
        r.rail().as_deref(),
        Some("0"),
        "stand-by leaves the rail off"
    );

    // An absent `dashboard:power` field reads as off rather than falling back
    // to the state-derived rail level.
    let r = with_saved("stand-by", None);
    assert!(
        r.svc
            .journal_pos(&format!("gpio:{OUT_DASHBOARD_POWER}=1"))
            .is_none(),
        "an absent persisted rail must seed off: {:?}",
        r.svc.journal()
    );
}

/// An in-flight DBC update outranks stand-by's own cut: a restored update
/// seeds the rail **high** and `enter_standby`'s cut is refused by `set_power`,
/// so the rail stays powered when `start()` returns.
#[test]
fn a_restored_dbc_update_holds_the_dashboard_rail_through_standby() {
    let mut r = with_saved_and("stand-by", &[(F_DBC_UPDATING, "true")]);
    assert!(
        r.journal_has("restore:dbc-updating status="),
        "setup: the update must have been restored"
    );
    assert_eq!(
        r.flag().as_deref(),
        Some("true"),
        "setup: the flag must be republished"
    );
    assert!(
        r.journal_has("bus:dashboard-power=held (update in progress)"),
        "stand-by's cut must be the refused one: {:?}",
        r.svc.journal()
    );
    assert_eq!(
        r.rail().as_deref(),
        Some("1"),
        "the restored update must hold the rail"
    );
}

/// The restore path outranks boot seeding: a **refused** restore cuts the
/// engine rail that pre-init seeding had raised.
#[test]
fn a_refused_restore_cuts_the_seeded_engine_rail() {
    let mut r = with_saved("hop-on", Some("hop-on"));
    assert_eq!(
        r.svc.state(),
        VehicleState::Standby,
        "setup: the restore must be refused"
    );
    let seeded = r
        .svc
        .journal_pos(&format!("gpio:{OUT_ENGINE_POWER}=1"))
        .expect("the saved hop-on must seed the rail on");
    let cut = r
        .svc
        .journal_pos(&format!("gpio:{OUT_ENGINE_POWER}=0"))
        .expect("the refusal must cut engine power");
    assert!(
        seeded < cut,
        "the seed must precede the refusal: seeded={seeded} cut={cut}"
    );
    assert_eq!(
        r.engine_rail().as_deref(),
        Some("0"),
        "a refused restore leaves the engine rail off"
    );
    assert!(
        r.fault_active("20"),
        "the refusal must still raise fault 20: {:?}",
        r.faults()
    );
}

// ------------------------------------------- user-facing behaviour tests

/// `auto-standby-deadline` is published in **Unix seconds** so the dashboard
/// can compute the remaining countdown against wall time. A boot-relative
/// millisecond value would read as "already expired" on the scooter.
#[test]
fn auto_standby_deadline_is_published_in_unix_seconds() {
    let mut r = Rig::new();
    r.write_setting(S_ONBOARDING_COMPLETED, "true");
    // Move to a plausible epoch-ish point before entering the family.
    r.clock.advance(1_700_000_000_000);
    let now = r.clock.now_ms();
    {
        let mut hw = Hw::new(&r.dev);
        r.svc.advance_to(now, &mut r.bus, &mut hw);
    }
    r.send(Q_STATE, "unlock");
    let deadline: u64 = r
        .veh("auto-standby-deadline")
        .expect("deadline must be published")
        .parse()
        .expect("deadline must be numeric");
    assert_eq!(
        deadline,
        now / 1_000 + u64::from(AUTO_STANDBY_DEFAULT_S),
        "deadline must be Unix seconds, not virtual milliseconds"
    );
    assert_eq!(
        r.svc.auto_standby_at,
        Some(now + 900_000),
        "the timer itself stays in ms"
    );
}

#[test]
fn auto_standby_is_disabled_until_onboarding_completes() {
    let mut r = Rig::new();
    r.send(Q_STATE, "unlock");
    assert_eq!(r.state(), "parked");
    assert_eq!(
        r.svc.auto_standby_at, None,
        "auto-standby must not arm while onboarding is incomplete"
    );
    assert_eq!(r.veh("auto-standby-deadline"), None);

    // Waiting well past 15 minutes must not lock out the rider.
    r.advance(1_200_000);
    assert_eq!(r.state(), "parked");

    // Completing onboarding while parked immediately arms the 15-minute timer.
    r.write_setting(S_ONBOARDING_COMPLETED, "true");
    assert!(
        r.svc.auto_standby_at.is_some(),
        "auto-standby must arm once onboarding completes"
    );
}

/// `blinker:start_nanos` is published as an absolute Unix-nanosecond anchor so
/// the dashboard can compute blink phase against wall time.
#[test]
fn blinker_start_nanos_is_an_absolute_unix_anchor() {
    let mut r = Rig::new();
    r.clock.advance(1_700_000_000_000);
    let now = r.clock.now_ms();
    {
        let mut hw = Hw::new(&r.dev);
        r.svc.advance_to(now, &mut r.bus, &mut hw);
    }
    r.send(Q_STATE, "unlock");
    r.input(IN_BLINKER_LEFT, true);
    let anchor: u64 = r
        .veh("blinker:start_nanos")
        .expect("anchor must be published")
        .parse()
        .expect("anchor must be numeric");
    assert_eq!(
        anchor,
        now * 1_000_000,
        "start_nanos must be Unix nanoseconds"
    );
    assert_eq!(r.veh("blinker:state").as_deref(), Some("left"));
}

/// Horn mode and open-seatbox muting gate both the physical button and the
/// `scooter:horn` command, while the button level is still published for the
/// UI.
#[test]
fn horn_mode_and_open_seatbox_gate_the_output_not_the_button_level() {
    let mut r = Rig::new();
    r.dev.inject(&format!("in:{IN_HANDLEBAR_LOCK_SENSOR}"), "1");
    r.write_setting(S_HORN_ENABLE, "false");
    r.send(Q_STATE, "unlock");
    assert_eq!(r.state(), "parked");
    r.input(IN_HORN_BUTTON, true);
    assert_eq!(
        r.out(OUT_HORN).as_deref(),
        Some("0"),
        "mode=false must mute the horn"
    );
    assert_eq!(
        r.veh("horn:button").as_deref(),
        Some("on"),
        "the level is still published"
    );

    r.send(Q_HORN, "on");
    assert_eq!(
        r.out(OUT_HORN).as_deref(),
        Some("0"),
        "the queue is gated too"
    );

    // `in-drive` allows the horn only in ready-to-drive.
    r.write_setting(S_HORN_ENABLE, "in-drive");
    r.input(IN_HORN_BUTTON, true);
    assert_eq!(
        r.out(OUT_HORN).as_deref(),
        Some("0"),
        "in-drive mode is silent while parked"
    );
    r.input(IN_HORN_BUTTON, false);
    r.input(IN_SEATBOX_LOCK_SENSOR, true);

    {
        let mut hw = Hw::new(&r.dev);
        r.svc
            .force_state(VehicleState::ReadyToDrive, &mut r.bus, &mut hw);
    }
    r.input(IN_HORN_BUTTON, true);
    assert_eq!(
        r.out(OUT_HORN).as_deref(),
        Some("1"),
        "in-drive mode sounds in drive"
    );
    r.input(IN_HORN_BUTTON, false);

    // Open seatbox + unlocked state mutes the manual button unless the
    // advanced setting allows it.
    r.write_setting(S_HORN_ENABLE, "true");
    {
        let mut hw = Hw::new(&r.dev);
        r.svc.force_state(VehicleState::Parked, &mut r.bus, &mut hw);
    }
    r.input(IN_SEATBOX_LOCK_SENSOR, false);
    r.input(IN_HORN_BUTTON, true);
    assert_eq!(
        r.out(OUT_HORN).as_deref(),
        Some("0"),
        "an open lid mutes the horn"
    );
    r.input(IN_HORN_BUTTON, false);
    r.write_setting(S_HORN_SEATBOX_OPEN, "true");
    r.input(IN_HORN_BUTTON, true);
    assert_eq!(
        r.out(OUT_HORN).as_deref(),
        Some("1"),
        "the setting unmutes it"
    );
}

/// A connected→disconnected `ble.status` edge while parked starts the
/// configured grace countdown; the value is clamped to the 5 s floor, a
/// reconnect cancels it, and expiry locks (shuts down).
#[test]
fn ble_disconnect_arms_a_grace_countdown_and_reconnect_cancels_it() {
    let mut r = Rig::new();
    r.write_setting(S_ONBOARDING_COMPLETED, "true");
    r.write_setting(S_LOCK_ON_BLE_DISCONNECT, "1");
    assert_eq!(
        r.svc.settings.lock_on_ble_disconnect_seconds, LOCK_ON_DISCONNECT_MIN_S,
        "1 s clamps up to 5"
    );
    r.send(Q_STATE, "unlock");
    assert_eq!(r.state(), "parked");

    r.set_ble("connected");
    r.set_ble("disconnected");
    let now = r.svc.now();
    let deadline: u64 = r
        .veh("auto-standby-deadline")
        .expect("countdown deadline")
        .parse()
        .unwrap();
    assert_eq!(deadline, now / 1_000 + u64::from(LOCK_ON_DISCONNECT_MIN_S));

    r.set_ble("connected");
    let restored: u64 = r
        .veh("auto-standby-deadline")
        .expect("idle timer restored")
        .parse()
        .unwrap();
    assert_eq!(
        restored,
        now / 1_000 + u64::from(AUTO_STANDBY_DEFAULT_S),
        "reconnect cancels the countdown and restores the idle timer"
    );
    assert_eq!(r.state(), "parked");

    r.set_ble("disconnected");
    r.advance(u64::from(LOCK_ON_DISCONNECT_MIN_S) * 1_000);
    assert_eq!(
        r.state(),
        "shutting-down",
        "the grace countdown locks the scooter"
    );
}

/// Handlebar lock when out of position arms the 60 s window instead of
/// actuating; position arrival pulses the lock, and only a sensor-confirmed
/// engagement publishes `handlebar:lock-state`.
#[test]
fn handlebar_lock_waits_for_the_detent_and_publishes_the_latched_state() {
    let mut r = Rig::new();
    r.dev.inject(&format!("in:{IN_KICKSTAND}"), "1");
    r.svc.safety.motion_sample = Some((0, true));
    r.input(IN_HANDLEBAR_LOCK_SENSOR, true);
    r.input(IN_SEATBOX_LOCK_SENSOR, true);
    r.send(Q_STATE, "unlock");
    r.send(Q_STATE, "lock");
    assert_eq!(r.state(), "shutting-down");
    assert_ne!(
        r.out(OUT_HANDLEBAR_LOCK_CLOSE).as_deref(),
        Some("1"),
        "out-of-position must not pulse (startup coast is permitted)"
    );

    r.input(IN_HANDLEBAR_POSITION, true);
    assert_eq!(
        r.out(OUT_HANDLEBAR_LOCK_CLOSE).as_deref(),
        Some("1"),
        "arrival pulses the lock"
    );

    // After the 1100 ms pulse and 500 ms retry settle delay: still unlocked ->
    // retry; then the sensor confirms.
    r.svc.safety.motion_sample = Some((1_600, true));
    r.advance(1_600);
    assert_eq!(r.out(OUT_HANDLEBAR_LOCK_CLOSE).as_deref(), Some("1"));
    r.dev.inject(&format!("in:{IN_HANDLEBAR_LOCK_SENSOR}"), "0");
    r.advance(1_600);
    assert_eq!(r.veh("handlebar:lock-state").as_deref(), Some("locked"));
}

#[test]
fn boot_led_lights_green_on_start_and_turns_off_after_two_seconds() {
    let mut r = Rig::new();
    assert_eq!(r.dbc_writes(), vec!["green:255"]);
    r.advance(T_BOOT_LED_OFF - 1);
    assert_eq!(r.dbc_writes(), vec!["green:255"]);
    r.advance(1);
    assert_eq!(r.dbc_writes(), vec!["green:255", "off:0"]);
}

/// `enter_parked`'s brake-before-power ordering interlock: a failed brake write
/// leaves the ECU dark and raises fault 7; the next successful engine power-up
/// clears it.
#[test]
fn engine_brake_failure_holds_the_ecu_unpowered_with_fault_7() {
    let mut r = Rig::new();
    r.input(IN_SEATBOX_LOCK_SENSOR, true);
    r.fail = Some(OUT_ENGINE_BRAKE.into());
    r.send(Q_STATE, "unlock");
    assert_eq!(r.state(), "parked");
    assert_eq!(
        r.engine_rail().as_deref(),
        Some("0"),
        "the ECU must be driven dark"
    );
    assert!(
        r.fault_active("7"),
        "fault 7 must be raised: {:?}",
        r.faults()
    );

    r.fail = None;
    r.send(Q_STATE, "lock");
    r.advance(T_SHUTDOWN_TIMEOUT);
    assert_eq!(r.state(), "stand-by");
    r.send(Q_STATE, "unlock");
    assert_eq!(r.engine_rail().as_deref(), Some("1"));
    assert!(
        !r.fault_active("7"),
        "engine power resolves the interlock: {:?}",
        r.faults()
    );
}

/// The kickstand level is not published in stand-by.
#[test]
fn kickstand_level_is_suppressed_in_standby() {
    let mut r = Rig::new();
    assert_eq!(r.veh("kickstand").as_deref(), Some("up"));
    r.input(IN_KICKSTAND, true);
    assert_eq!(
        r.veh("kickstand").as_deref(),
        Some("up"),
        "stand-by must not publish the edge"
    );
}

/// A physical blinker switch works in the hibernation substates too.
#[test]
fn blinker_switch_is_active_in_the_hibernation_states() {
    let mut r = Rig::new();
    r.input(IN_HANDLEBAR_LOCK_SENSOR, true);
    {
        let mut hw = Hw::new(&r.dev);
        r.svc.force_state(
            VehicleState::HibernationAwaitingConfirm,
            &mut r.bus,
            &mut hw,
        );
    }
    r.input(IN_BLINKER_RIGHT, true);
    assert_eq!(r.veh("blinker:state").as_deref(), Some("right"));
}

/// A keycard hash already `passed` when the process starts is state, not a
/// tap — the first pump must dispatch nothing and the FSM must not move.
#[test]
fn stale_keycard_auth_at_boot_is_not_a_tap() {
    let mut r = Rig::with_peer(|peer| {
        peer.state_push(
            StateKey::Keycard,
            &[
                ("authentication".into(), Val::Text("passed".into())),
                ("tap".into(), Val::Int(7)),
            ],
        )
        .expect("seed keycard");
    });
    r.pump();
    assert_eq!(r.state(), "stand-by", "boot must not move the FSM");
    assert_eq!(
        r.keycard_auth_count(),
        0,
        "a stale authentication/tap must not dispatch: {:?}",
        r.svc.journal()
    );
}

/// Every changed `tap` is exactly one `KeycardAuth`, even though
/// `authentication` stays the constant `passed`.
#[test]
fn each_tap_change_dispatches_the_keycard_event_once() {
    let mut r = Rig::with_peer(|peer| {
        peer.state_push(
            StateKey::Keycard,
            &[
                ("authentication".into(), Val::Text("passed".into())),
                ("tap".into(), Val::Int(7)),
            ],
        )
        .expect("seed keycard");
    });
    r.pump();
    let boot = r.keycard_auth_count();
    assert_eq!(boot, 0, "the seed dispatches nothing");

    r.set_keycard(Some("passed"), Some(8));
    assert_eq!(r.keycard_auth_count() - boot, 1, "tap 7→8 is one dispatch");

    r.set_keycard(Some("passed"), Some(9));
    assert_eq!(r.keycard_auth_count() - boot, 2, "tap 8→9 is one more");

    // Re-observing the same tap is not a new tap.
    r.set_keycard(Some("passed"), Some(9));
    assert_eq!(
        r.keycard_auth_count() - boot,
        2,
        "an unchanged tap is silent"
    );
}

/// Fallback when no `tap` field is present: a producer without `tap` gets one
/// dispatch per changed `authentication`, and nothing on boot.
#[test]
fn without_a_tap_field_the_authentication_change_is_the_edge() {
    let mut r = Rig::with_peer(|peer| {
        peer.state_push(
            StateKey::Keycard,
            &[("authentication".into(), Val::Text("nonce-1".into()))],
        )
        .expect("seed keycard");
    });
    r.pump();
    assert_eq!(r.keycard_auth_count(), 0, "boot replay is not a tap");

    r.set_keycard(Some("nonce-2"), None);
    assert_eq!(r.keycard_auth_count(), 1, "a changed value is one dispatch");

    r.set_keycard(Some("nonce-2"), None);
    assert_eq!(r.keycard_auth_count(), 1, "an unchanged value is silent");
}

/// Force-standby gesture: three keycard taps inside the 3 s window while a
/// brake is held force-lock from ready-to-drive.
#[test]
fn three_taps_with_a_brake_force_standby() {
    let mut r = Rig::new();
    r.dev.inject(&format!("in:{IN_HANDLEBAR_LOCK_SENSOR}"), "1");
    {
        let mut hw = Hw::new(&r.dev);
        r.svc
            .force_state(VehicleState::ReadyToDrive, &mut r.bus, &mut hw);
    }
    assert_eq!(r.state(), "ready-to-drive");
    r.set_both_brakes(true);

    r.set_keycard(Some("passed"), Some(1));
    r.advance(1_000);
    r.set_keycard(Some("passed"), Some(2));
    r.advance(1_000);
    r.set_keycard(Some("passed"), Some(3));

    assert_eq!(
        r.state(),
        "shutting-down",
        "three taps with a brake held must force-lock: journal={:?}",
        r.svc.journal()
    );
}

/// Press/long-tap/release edges become `input-events`; a release before 800 ms
/// is a tap, and a second tap within 800 ms emits a double-tap.
#[test]
fn physical_edges_are_synthesized_into_input_events() {
    let mut r = Rig::new();
    r.input(IN_BRAKE_LEFT, true);
    r.advance(T_GESTURE_LONG_TAP);
    r.input(IN_BRAKE_LEFT, false);
    r.input(IN_BRAKE_LEFT, true);
    r.input(IN_BRAKE_LEFT, false);
    r.input(IN_BRAKE_LEFT, true);
    r.input(IN_BRAKE_LEFT, false);
    let events = r.input_events(10);
    assert_eq!(
        events,
        [
            "brake:left:press",
            "brake:left:long-tap",
            "brake:left:release",
            "brake:left:press",
            "brake:left:release",
            "brake:left:tap",
            "brake:left:press",
            "brake:left:release",
            "brake:left:tap",
            "brake:left:double-tap",
        ]
        .into_iter()
        .map(String::from)
        .collect::<Vec<_>>(),
        "gesture stream"
    );
}

/// The boot failsafe is independent of the count wait: with a 200 s wait
/// it still opens (and records exactly once) at +120 000 ms.
#[test]
fn usb0_failsafe_opens_120s_after_start_when_no_gate_was_recorded() {
    let cfg = ServiceConfig {
        usb0_gate_wait_ms: 200_000,
        ..ServiceConfig::default()
    };
    let mut r = Rig::with_config(cfg, |_| {}, |_| {});
    assert_eq!(r.usb0_gate_field(), None, "no gate at start");

    r.advance(T_USB0_FAILSAFE - 1);
    assert!(
        !r.usb0_writes().iter().any(|v| v == "1"),
        "must not raise usb0 at +119 999 ms: {:?}",
        r.usb0_writes()
    );
    assert_eq!(r.usb0_gate_field(), None);

    r.advance(1);
    assert_eq!(
        r.usb0_writes().iter().filter(|v| *v == "1").count(),
        1,
        "exactly one raise: {:?}",
        r.usb0_writes()
    );
    assert_eq!(r.usb0_gate_field().as_deref(), Some("open"));
    assert_eq!(
        r.usb0_gate_publications(),
        1,
        "the gate is recorded exactly once: {:?}",
        r.svc.journal()
    );
    assert!(r.journal_has("usb0:FAILSAFE"));
}

/// A gate recorded by an earlier writer is a decision: the deadline stands
/// down without touching the link or publishing again.
#[test]
fn usb0_failsafe_is_silent_when_a_gate_was_already_recorded() {
    let cfg = ServiceConfig {
        usb0_gate_wait_ms: 200_000,
        ..ServiceConfig::default()
    };
    let mut r = Rig::with_config(
        cfg,
        |peer| {
            peer.state_push(
                StateKey::System,
                &[("usb0-gate".into(), Val::Text("closed".into()))],
            )
            .expect("seed gate");
        },
        |_| {},
    );
    r.advance(T_USB0_FAILSAFE);
    assert!(
        !r.usb0_writes().iter().any(|v| v == "1"),
        "recorded gate must not raise usb0: {:?}",
        r.usb0_writes()
    );
    assert_eq!(r.usb0_gate_field().as_deref(), Some("closed"));
    assert_eq!(r.usb0_gate_publications(), 0, "no duplicate publication");
    assert!(r.journal_has("usb0:failsafe cleared"));
}

/// `always-on` opens during `start`, before any clock movement.
#[test]
fn usb0_always_on_opens_at_start() {
    let mut r = Rig::with_peer(|peer| {
        peer.state_push(
            StateKey::Settings,
            &[(S_USB0_POLICY.into(), Val::Text("always-on".into()))],
        )
        .expect("seed policy");
    });
    assert_eq!(r.out("usb0"), None, "usb0 is not an output line");
    assert_eq!(r.usb0_writes().last().map(String::as_str), Some("1"));
    assert_eq!(r.usb0_gate_field().as_deref(), Some("open"));
}

/// `auto` with absent counts never treats them as zero: it waits the full
/// 30 s count deadline (and no longer), then opens.
#[test]
fn usb0_auto_waits_for_absent_counts_then_opens_at_30s() {
    let mut r = Rig::new();
    r.advance(T_USB0_GATE_WAIT - 1);
    assert!(
        !r.usb0_writes().iter().any(|v| v == "1"),
        "absent counts are not zero: {:?}",
        r.usb0_writes()
    );
    r.advance(1);
    assert_eq!(r.usb0_writes().last().map(String::as_str), Some("1"));
    assert_eq!(r.usb0_gate_field().as_deref(), Some("open"));
}

/// An open gate keeps usb0 up across a dashboard cut; a closed gate follows
/// the rail in both directions.
#[test]
fn usb0_open_gate_ignores_dashboard_power_and_closed_gate_follows_it() {
    let mut open = Rig::with_peer(|peer| {
        peer.state_push(
            StateKey::System,
            &[
                ("keycard-master-count".into(), Val::Text("0".into())),
                ("keycard-authorized-count".into(), Val::Text("0".into())),
            ],
        )
        .expect("seed counts");
    });
    assert_eq!(open.usb0_gate_field().as_deref(), Some("open"));
    open.set_dashboard_power(false);
    open.set_dashboard_power(true);
    assert_eq!(
        open.usb0_writes().last().map(String::as_str),
        Some("1"),
        "an open gate keeps usb0 up when the rail drops"
    );
    assert_eq!(
        open.usb0_gate_publications(),
        1,
        "rail transitions must not re-record the decision: {:?}",
        open.svc.journal()
    );

    let mut closed = Rig::with_peer(|peer| {
        peer.state_push(
            StateKey::System,
            &[
                ("keycard-master-count".into(), Val::Text("1".into())),
                ("keycard-authorized-count".into(), Val::Text("1".into())),
            ],
        )
        .expect("seed counts");
    });
    assert_eq!(closed.usb0_gate_field().as_deref(), Some("closed"));
    closed.set_dashboard_power(false);
    assert_eq!(closed.usb0_writes().last().map(String::as_str), Some("0"));
    closed.set_dashboard_power(true);
    assert_eq!(closed.usb0_writes().last().map(String::as_str), Some("1"));
}

/// Completing onboarding closes the usb0 gate even with zero keycards, so
/// `usb0` is disabled in standby both on reboot and immediately at runtime.
#[test]
fn onboarding_completed_closes_usb0_gate_in_standby_without_keycards() {
    // Boot with onboarding already completed and zero keycards: gate closes immediately.
    let mut booted = Rig::with_peer(|peer| {
        peer.state_push(
            StateKey::Settings,
            &[(S_ONBOARDING_COMPLETED.into(), Val::Text("true".into()))],
        )
        .expect("seed onboarding completed");
    });
    assert_eq!(booted.usb0_gate_field().as_deref(), Some("closed"));
    assert_eq!(
        booted.usb0_writes().last().map(String::as_str),
        Some("0"),
        "standby at boot must disable usb0 once onboarding is completed"
    );
    booted.set_dashboard_power(true);
    assert_eq!(booted.usb0_writes().last().map(String::as_str), Some("1"));
    booted.set_dashboard_power(false);
    assert_eq!(booted.usb0_writes().last().map(String::as_str), Some("0"));

    // Runtime transition: starts unboarded (open) in standby, then onboarding completes -> usb0 down.
    let mut live = Rig::with_peer(|peer| {
        peer.state_push(
            StateKey::System,
            &[
                ("keycard-master-count".into(), Val::Text("0".into())),
                ("keycard-authorized-count".into(), Val::Text("0".into())),
            ],
        )
        .expect("seed zero counts");
    });
    assert_eq!(live.usb0_gate_field().as_deref(), Some("open"));
    assert_eq!(live.usb0_writes().last().map(String::as_str), Some("1"));
    live.peer
        .state_push(
            StateKey::Settings,
            &[(S_ONBOARDING_COMPLETED.into(), Val::Text("true".into()))],
        )
        .expect("complete onboarding");
    live.pump();
    assert_eq!(live.usb0_gate_field().as_deref(), Some("closed"));
    assert_eq!(
        live.usb0_writes().last().map(String::as_str),
        Some("0"),
        "completing onboarding in standby must immediately disable usb0"
    );
}

/// A disabled setting is silent even while the blinker (and its cue) runs.
#[test]
fn dbc_mirror_is_silent_when_the_setting_is_not_enabled() {
    let mut r = Rig::new();
    let base = r.dbc_writes().len();
    r.send(Q_STATE, "unlock");
    r.input(IN_BLINKER_LEFT, true);
    r.advance(500);
    assert!(
        r.dbc_writes()[base..].is_empty(),
        "disabled mirror wrote {:?}",
        &r.dbc_writes()[base..]
    );
    r.input(IN_BLINKER_LEFT, false);
    assert!(
        r.dbc_writes()[base..].is_empty(),
        "stop with the setting off wrote"
    );
}

#[test]
fn dbc_mirror_square_sequence_and_single_stop_zero() {
    let mut r = Rig::new();
    let base = r.dbc_writes().len();
    r.send(Q_STATE, "unlock");
    r.write_setting(S_DBC_BLINKER_LED, "enabled");
    r.input(IN_BLINKER_LEFT, true);
    assert_eq!(
        &r.dbc_writes()[base..],
        ["blinker_green:255"],
        "the first sample is written immediately"
    );
    // Samples 33…396 are still first-half; no write.
    r.advance(396);
    assert_eq!(r.dbc_writes()[base..].len(), 1);
    // 429 crosses the midpoint.
    r.advance(33);
    assert_eq!(
        &r.dbc_writes()[base..],
        ["blinker_green:255", "blinker_green:0"]
    );
    // The rest of the cycle is dark; the 800 ms replay stays on the original
    // phase grid, and the sample at 825 is bright again.
    r.advance(404 + 33);
    assert_eq!(
        &r.dbc_writes()[base..],
        ["blinker_green:255", "blinker_green:0", "blinker_green:255"]
    );
    let before = r.dbc_writes().len();
    r.input(IN_BLINKER_LEFT, false);
    let after = r.dbc_writes();
    assert_eq!(after.len(), before + 1, "stop wrote {after:?}");
    assert_eq!(after.last().map(String::as_str), Some("blinker_green:0"));
}

#[test]
fn dbc_mirror_run_switch_stops_the_old_run() {
    let mut r = Rig::new();
    let base = r.dbc_writes().len();
    r.send(Q_STATE, "unlock");
    r.write_setting(S_DBC_BLINKER_LED, "enabled");
    r.input(IN_BLINKER_LEFT, true);
    assert_eq!(&r.dbc_writes()[base..], ["blinker_green:255"]);
    // Left held, right pressed: the Both run replaces the Left run.
    r.input(IN_BLINKER_RIGHT, true);
    assert_eq!(
        &r.dbc_writes()[base..],
        ["blinker_green:255", "blinker_green:0", "blinker_red:255"],
        "the old run must be zeroed before the new first sample"
    );
    // Stop: one final 0 for the red run.
    r.send(Q_BLINKER, "off");
    let writes = r.dbc_writes();
    assert_eq!(writes.last().map(String::as_str), Some("blinker_red:0"));
    assert_eq!(
        writes[base..].iter().filter(|w| w.ends_with(":0")).count(),
        2,
        "one 0 for the replaced run, one for the stop: {writes:?}"
    );
}

/// The hazard pair uses `blinker_red`, and the mirror tracks a loaded fade
/// with the gamma-squared mapping (`duty 0` → 0, `duty 0.5` → 63).
#[test]
fn dbc_mirror_uses_the_loaded_fade_and_hazard_colour() {
    let dir = std::env::temp_dir().join(format!(
        "scootie-dbc-fade-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let fades = dir.join("fades");
    let cues = dir.join("cues");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&fades).unwrap();
    std::fs::create_dir_all(&cues).unwrap();
    // pos 0 = 0, every later sample = 6000 (duty 0.5).
    let mut samples = vec![0u16];
    samples.extend(std::iter::repeat_n(6000u16, 199));
    let mut bytes = Vec::new();
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    std::fs::write(fades.join("fade10_test.bin"), bytes).unwrap();
    std::fs::write(cues.join("cue10_left.bin"), [0u8, 0, 10, 0]).unwrap();
    std::fs::write(cues.join("cue11_right.bin"), [0u8, 0, 10, 0]).unwrap();
    std::fs::write(cues.join("cue12_both.bin"), [0u8, 0, 10, 0]).unwrap();

    let mut r = Rig::new();
    let base = r.dbc_writes().len();
    r.send(Q_STATE, "unlock");
    r.svc.load_led_curves_from(&fades, &cues);
    r.write_setting(S_DBC_BLINKER_LED, "enabled");
    r.input(IN_BLINKER_LEFT, true);
    assert_eq!(&r.dbc_writes()[base..], ["blinker_green:0"]);
    r.advance(33);
    assert_eq!(
        &r.dbc_writes()[base..],
        ["blinker_green:0", "blinker_green:63"],
        "gamma(duty=0.5) must be 63"
    );

    // One side released, the other still on: a fresh left run starts, then
    // the hazard pair is the red colour.
    r.input(IN_BLINKER_RIGHT, true);
    assert_eq!(
        r.dbc_writes().last().map(String::as_str),
        Some("blinker_red:0")
    );
    r.input(IN_BLINKER_RIGHT, false);
    assert_eq!(
        r.dbc_writes().last().map(String::as_str),
        Some("blinker_green:0")
    );
    r.write_setting(S_DBC_BLINKER_LED, "disabled");
    let before = r.dbc_writes().len();
    r.input(IN_BLINKER_LEFT, false);
    // Disabling mid-run does not stop the current run (setting is captured at
    // run start): stopping still writes the final 0.
    let after = r.dbc_writes();
    assert_eq!(after.len(), before + 1, "stop wrote {after:?}");
    assert_eq!(after.last().map(String::as_str), Some("blinker_green:0"));

    // A new run after the disable is silent.
    r.input(IN_BLINKER_LEFT, true);
    assert_eq!(r.dbc_writes().len(), after.len());
    std::fs::remove_dir_all(dir).unwrap();
}

/// Graceful shutdown on SIGTERM must leave no timer armed, no blinker running,
/// both solenoid sides low, the PWM channels deactivated, and the DBC mirror
/// dark. Without this, a restart leaves a cue or the 1.1 s lock pulse latched.
#[test]
fn stop_turns_every_output_off_and_disarms_every_timer() {
    let mut r = Rig::new();
    r.send(Q_BLINKER, "both");
    assert!(
        r.svc.next_deadline().is_some(),
        "precondition: the blinker tick and the boot failsafe are armed"
    );

    let mut hw = Hw::new(&r.dev);
    r.svc.stop(&mut r.bus, &mut hw);

    assert!(
        r.svc.next_deadline().is_none(),
        "a stopped service must not keep a deadline"
    );
    assert_eq!(r.rail_of(OUT_HANDLEBAR_LOCK_CLOSE), Some("0".into()));
    assert_eq!(r.rail_of(OUT_HANDLEBAR_LOCK_OPEN), Some("0".into()));
    assert_eq!(r.rail_of(OUT_SEATBOX_LOCK), Some("0".into()));
    assert!(
        r.dev.recorded().iter().any(|a| a.line == "leds_off"),
        "stop must deactivate the PWM channels"
    );
    let cues: Vec<String> = r
        .dev
        .recorded()
        .into_iter()
        .filter(|a| a.line == "cue")
        .map(|a| a.value)
        .collect();
    assert_eq!(cues.last().map(String::as_str), Some("0"), "cues: {cues:?}");
    assert_eq!(
        r.dbc_writes().last().map(String::as_str),
        Some("off:0"),
        "the DBC LP5562 must not keep its last frame"
    );
    assert_eq!(r.veh("blinker:state").as_deref(), Some("off"));
}

/// The in-process trip counter owned by `scootie-vehicle` publishes
/// `trip:counter`, its 90 s `trip:ready`, the `trip` hash for the dashboard
/// bottom bar, and handles the `scooter:trip` reset contract.
#[test]
fn the_folded_trip_counter_publishes_the_wire_contract_and_resets() {
    use scootie_bus::state_keys_capnp::StateKey;

    let mut r = Rig::new();
    r.advance(0); // the counter starts on the first tick (real clock at boot)

    let field = |r: &mut Rig, key: StateKey, name: &str| {
        r.peer
            .state_get(key)
            .expect("state_get trip")
            .get(name)
            .map(|v| v.to_string())
    };
    assert_eq!(
        field(&mut r, StateKey::TripCounter, "api-version").as_deref(),
        Some("1")
    );
    assert_eq!(
        field(&mut r, StateKey::TripCounter, "reset-policy").as_deref(),
        Some("ride")
    );
    assert_eq!(
        field(&mut r, StateKey::TripReady, "value").as_deref(),
        Some("1"),
        "trip:ready is the phone's presence flag"
    );
    // The UI's `StateKey::Trip` producer, now counter-sourced.
    assert_eq!(
        field(&mut r, StateKey::Trip, "distance-m").as_deref(),
        Some("0")
    );
    assert_eq!(
        field(&mut r, StateKey::Trip, "average-speed-kmh").as_deref(),
        Some("0")
    );

    // The Bluetooth reset request: same JSON, same correlation.
    r.peer
        .queue_send(
            "scooter:trip",
            br#"{"id":"ble-1","op":"counter.reset","source":"bluetooth","expires-at":15000}"#,
        )
        .expect("queue reset");
    r.pump();
    assert_eq!(
        field(&mut r, StateKey::TripCommandResult, "status").as_deref(),
        Some("ok")
    );
    assert_eq!(
        field(&mut r, StateKey::TripCommandResult, "id").as_deref(),
        Some("ble-1")
    );
    assert_eq!(
        field(&mut r, StateKey::TripCounter, "generation").as_deref(),
        Some("1")
    );
    assert_eq!(
        field(&mut r, StateKey::TripCounter, "reset-reason").as_deref(),
        Some("manual")
    );
}

/// The physical seatbox button in `parked` with the kickstand down triggers
/// normal seatbox opening: `seatbox_button` reaches the FSM, `open_seatbox`
/// publishes `vehicle seatbox:opened`, drives the solenoid high for 200 ms,
/// and releases it.
#[test]
fn seatbox_button_in_parked_pulses_the_lock_and_publishes_opened() {
    let mut r = Rig::new();
    r.dev.inject("in:kickstand", "1"); // down
    r.dev.inject("in:seatbox_lock_sensor", "1"); // closed
    r.svc
        .dispatch(Event::Unlock, &mut r.bus, &mut Hw::new(&r.dev));
    assert_eq!(r.svc.state, VehicleState::Parked, "precondition: parked");

    r.input(IN_SEATBOX_BUTTON, true);

    assert_eq!(
        r.svc.state,
        VehicleState::Parked,
        "opening the seatbox stays in parked"
    );
    assert!(
        r.svc
            .journal()
            .iter()
            .any(|l| l.starts_with("bus:topic:vehicle=seatbox:opened")),
        "seatbox:opened not published: {:?}",
        r.svc.journal()
    );
    assert_eq!(
        r.out(OUT_SEATBOX_LOCK),
        Some("1".to_string()),
        "the seatbox solenoid was never driven high"
    );

    r.advance(T_SEATBOX_PULSE);
    assert_eq!(
        r.out(OUT_SEATBOX_LOCK),
        Some("0".to_string()),
        "the seatbox solenoid must be released after {T_SEATBOX_PULSE} ms"
    );
    // The inhibit may still be held by the handlebar-unlock pulse enter_parked
    // starts when the lock reads engaged; the seatbox coil itself must be coasted.
    assert!(
        !r.svc.safety.coil_maybe_high[0],
        "the seatbox coil must be coasted"
    );
}

/// The kickstand-down guard selects the opening rule; with the kickstand up
/// and only one brake there is no matching rule, so the press is inert.
#[test]
fn seatbox_button_with_kickstand_up_and_one_brake_is_inert() {
    let mut r = Rig::new();
    r.dev.inject("in:kickstand", "0"); // up
    r.dev.inject("in:seatbox_lock_sensor", "1");
    r.svc
        .dispatch(Event::Unlock, &mut r.bus, &mut Hw::new(&r.dev));
    assert_eq!(r.svc.state, VehicleState::Parked, "precondition: parked");

    r.input(IN_SEATBOX_BUTTON, true);

    assert!(r.svc.seatbox_pulse_off_at.is_none());
    assert_ne!(
        r.out(OUT_SEATBOX_LOCK).as_deref(),
        Some("1"),
        "the solenoid must not fire"
    );
}

/// Physical button inputs are dropped while in `stand-by`
/// (`input:ignored-in-standby`).
#[test]
fn seatbox_button_is_inert_in_standby() {
    let mut r = Rig::new();
    assert_eq!(r.svc.state, VehicleState::Standby);
    r.input(IN_SEATBOX_BUTTON, true);
    assert!(r.svc.seatbox_pulse_off_at.is_none());
    assert_ne!(
        r.out(OUT_SEATBOX_LOCK).as_deref(),
        Some("1"),
        "the solenoid must not fire"
    );
    assert!(r
        .svc
        .journal()
        .iter()
        .any(|l| l.starts_with("input:ignored-in-standby")));
}

#[test]
fn dashboard_power_off_removes_suffixed_dbc_download_inhibitor() {
    let mut r = Rig::new();
    r.peer
        .set_add(SET_POWER_INHIBITS, "download-transfer:dbc:suspend-only")
        .unwrap();
    r.peer
        .set_add(SET_POWER_INHIBITS, "download-transfer:dbc")
        .unwrap();
    r.peer
        .set_add(SET_POWER_INHIBITS, "download-transfer:mdb:suspend-only")
        .unwrap();

    r.set_dashboard_power(false);

    let remaining = r.peer.set_all(SET_POWER_INHIBITS).unwrap();
    assert_eq!(
        remaining,
        vec!["download-transfer:mdb:suspend-only".to_string()],
        "cutting dashboard power must clear download-transfer:dbc regardless of type suffix"
    );
}

#[test]
fn led_ring_queue_drives_solid_blink_off_and_overrides_blinker_mirror() {
    let mut r = Rig::new();
    r.write_setting(S_DBC_BLINKER_LED, "enabled");
    r.send(Q_STATE, "unlock");

    // Start left blinker with DBC blinker LED mirror enabled.
    r.send(Q_BLINKER, "left");
    let before_override: Vec<String> = r
        .dev
        .recorded()
        .into_iter()
        .filter(|a| a.line == "dbc_led")
        .map(|a| a.value)
        .collect();
    assert!(
        before_override
            .iter()
            .any(|v| v.starts_with("blinker_green:")),
        "precondition: blinker mirror must drive LP5562: {before_override:?}"
    );

    // Solid ring override takes immediate priority over blinker mirroring.
    let mark = r.dev.recorded().len();
    r.send(Q_LED_RING, "rgb:amber");
    r.advance(T_DBC_LED_SAMPLE * 3);
    let during_solid: Vec<String> = r.dev.recorded()[mark..]
        .iter()
        .filter(|a| a.line == "dbc_led")
        .map(|a| a.value.clone())
        .collect();
    assert_eq!(
        during_solid,
        vec!["amber:255".to_string()],
        "blinker mirror must not overwrite an active solid ring override"
    );

    // Explicit R,G,B triple is also supported.
    let mark = r.dev.recorded().len();
    r.send(Q_LED_RING, "rgb:255,0,0");
    let rgb_writes: Vec<String> = r.dev.recorded()[mark..]
        .iter()
        .filter(|a| a.line == "dbc_led")
        .map(|a| a.value.clone())
        .collect();
    assert_eq!(rgb_writes, vec!["red:255".to_string()]);

    // Blinking ring override toggles via `Service::next_deadline` with zero extra threads.
    let mark = r.dev.recorded().len();
    r.send(Q_LED_RING, "blink:red:200");
    r.advance(200);
    r.advance(200);
    let during_blink: Vec<String> = r.dev.recorded()[mark..]
        .iter()
        .filter(|a| a.line == "dbc_led")
        .map(|a| a.value.clone())
        .collect();
    assert_eq!(
        during_blink,
        vec![
            "red:255".to_string(),
            "off:0".to_string(),
            "red:255".to_string(),
        ],
        "blink must toggle on/off on deadline without blinker interference"
    );

    // Turning ring override off resumes blinker mirroring while blinker is still active.
    let mark = r.dev.recorded().len();
    r.send(Q_LED_RING, "off");
    let after_off: Vec<String> = r.dev.recorded()[mark..]
        .iter()
        .filter(|a| a.line == "dbc_led")
        .map(|a| a.value.clone())
        .collect();
    assert!(
        after_off.iter().any(|v| v.starts_with("blinker_green:")),
        "releasing ring override must resume active blinker mirror: {after_off:?}"
    );

    // With blinker off, `off` drives LP5562 dark.
    r.send(Q_BLINKER, "off");
    r.send(Q_LED_RING, "rgb:green");
    let mark = r.dev.recorded().len();
    r.send(Q_LED_RING, "off");
    let idle_off: Vec<String> = r.dev.recorded()[mark..]
        .iter()
        .filter(|a| a.line == "dbc_led")
        .map(|a| a.value.clone())
        .collect();
    assert_eq!(idle_off, vec!["off:0".to_string()]);
}

#[test]
fn live_bus_queue_subscription_wakes_and_drains_burst_without_idle_polling() {
    let mut r = Rig::new();
    let mut live_bus = LiveBus::connect(r._broker.socket()).expect("connect LiveBus");
    let mut svc = Service::new(ServiceConfig::default());
    svc.use_realtime_clock();
    svc.start(&mut live_bus, &mut Hw::new(&r.dev))
        .expect("start with LiveBus");

    // Pump once to clear initial dirty sets/queues.
    svc.pump(&mut live_bus, &mut Hw::new(&r.dev));
    live_bus.drain_wake();

    // Send a burst of ring commands from another client.
    let gen0 = live_bus.generation();
    r.peer.queue_send(Q_LED_RING, b"rgb:amber").unwrap();
    r.peer.queue_send(Q_LED_RING, b"rgb:green").unwrap();
    r.peer.queue_send(Q_LED_RING, b"off").unwrap();
    assert!(
        live_bus.wait_change(gen0, Duration::from_secs(2)) > gen0,
        "LiveBus mirror must receive QueueReady push notification"
    );

    let mark = r.dev.recorded().len();
    svc.pump(&mut live_bus, &mut Hw::new(&r.dev));
    let ring_writes: Vec<String> = r.dev.recorded()[mark..]
        .iter()
        .filter(|a| a.line == "dbc_led")
        .map(|a| a.value.clone())
        .collect();
    assert_eq!(
        ring_writes,
        vec![
            "amber:255".to_string(),
            "green:255".to_string(),
            "off:0".to_string(),
        ],
        "entire burst on dirty queue must drain in a single pump"
    );
    live_bus.stop();
}

#[test]
fn kickstand_up_enters_ready_to_drive_without_dashboard_ready() {
    let mut r = Rig::new();
    r.input(IN_HANDLEBAR_LOCK_SENSOR, true);
    r.input(IN_KICKSTAND, true);
    r.send(Q_STATE, "unlock");
    assert_eq!(r.state(), "parked");
    assert!(!r.svc.dashboard_ready());

    // Raising the kickstand must enter ready-to-drive even when dashboard.ready is false.
    r.input(IN_KICKSTAND, false);
    assert_eq!(r.state(), "ready-to-drive");

    // Dashboard reporting ready=false while riding must not kick back to parked.
    r.peer
        .state_push(StateKey::Dashboard, &[("ready".into(), Val::Bool(false))])
        .unwrap();
    r.advance(100);
    assert_eq!(r.state(), "ready-to-drive");

    // Putting the kickstand down returns to parked once park debounce completes.
    r.input(IN_KICKSTAND, true);
    r.advance(1_000);
    assert_eq!(r.state(), "parked");
}

#[test]
fn decline_restore_arms_steering_lock_window_and_locks_after_motion_proof() {
    let mut r = Rig::with_peer_and_dev(
        |peer| {
            // Interrupted restore of `parked` triggers `decline_restore`.
            peer.state_push(
                StateKey::Vehicle,
                &[
                    ("state".into(), Val::Text("parked".into())),
                    (F_RESTORE_ATTEMPT.into(), Val::Text("parked".into())),
                ],
            )
            .unwrap();
        },
        |dev| {
            // Steering is unlocked, bars are in detent, kickstand is down.
            dev.inject(&format!("in:{IN_HANDLEBAR_LOCK_SENSOR}"), "1");
            dev.inject(&format!("in:{IN_HANDLEBAR_POSITION}"), "1");
            dev.inject(&format!("in:{IN_KICKSTAND}"), "1");
        },
    );

    assert_eq!(r.state(), "stand-by");
    assert!(r.fault_active(&FAULT_STATE_RESTORE_REFUSED.to_string()));
    // Brake is asserted and engine power stays on while awaiting motion proof
    // inside the bounded 60 s steering-lock window.
    assert_eq!(r.rail_of(OUT_ENGINE_BRAKE).as_deref(), Some("1"));
    assert_eq!(r.engine_rail().as_deref(), Some("1"));
    assert_ne!(
        r.rail_of(OUT_HANDLEBAR_LOCK_CLOSE).as_deref(),
        Some("1"),
        "steering close coil must not energize before motion proof arrives"
    );

    // Feed two sequential stopped samples from the ECU so continuity proof is fresh.
    let push_motion = |peer: &mut Client, seq: u64, ts_ms: u64| {
        peer.state_push(
            StateKey::EngineEcu,
            &[
                ("motion:source".into(), Val::Text("ecu-boot-1".into())),
                ("motion:sequence".into(), Val::Int(seq as i64)),
                ("motion:sample-boottime-ms".into(), Val::Int(ts_ms as i64)),
                ("motion:stopped".into(), Val::Bool(true)),
            ],
        )
        .unwrap();
    };
    push_motion(&mut r.peer, 1, 0);
    r.svc.pump(&mut r.bus, &mut Hw::new(&r.dev));
    push_motion(&mut r.peer, 2, 100);
    r.clock.advance(100);
    r.svc.pump(&mut r.bus, &mut Hw::new(&r.dev));

    // Advance 100 ms so the deferred lock attempt fires with fresh stopped proof.
    r.advance(0);
    assert_eq!(
        r.rail_of(OUT_HANDLEBAR_LOCK_CLOSE).as_deref(),
        Some("1"),
        "steering close coil must pulse once stopped-motion proof arrives"
    );

    // Sensor reports locked; once the pulse coasts and verify runs, engine power cuts.
    r.dev.inject(&format!("in:{IN_HANDLEBAR_LOCK_SENSOR}"), "0");
    r.advance(r.svc.cfg.handlebar_lock_pulse_ms + T_HANDLEBAR_RETRY_DELAY);
    assert_eq!(r.rail_of(OUT_HANDLEBAR_LOCK_CLOSE).as_deref(), Some("0"));
    assert_eq!(
        r.engine_rail().as_deref(),
        Some("0"),
        "engine power must cut once steering lock completes"
    );
}

#[test]
fn decline_restore_respects_handlebar_unlocked_override() {
    let mut r = Rig::with_peer_and_dev(
        |peer| {
            peer.state_push(
                StateKey::Settings,
                &[(S_HANDLEBAR_UNLOCKED.into(), Val::Text("true".into()))],
            )
            .unwrap();
            peer.state_push(
                StateKey::Vehicle,
                &[
                    ("state".into(), Val::Text("parked".into())),
                    (F_RESTORE_ATTEMPT.into(), Val::Text("parked".into())),
                ],
            )
            .unwrap();
        },
        |dev| {
            dev.inject(&format!("in:{IN_HANDLEBAR_LOCK_SENSOR}"), "1");
            dev.inject(&format!("in:{IN_HANDLEBAR_POSITION}"), "1");
            dev.inject(&format!("in:{IN_KICKSTAND}"), "1");
        },
    );

    assert_eq!(r.state(), "stand-by");
    assert_eq!(r.rail_of(OUT_ENGINE_BRAKE).as_deref(), Some("1"));
    assert_eq!(r.engine_rail().as_deref(), Some("0"));
    assert!(r.journal_has("service-mode: skipping handlebar lock after declined restore"));
    assert_ne!(r.rail_of(OUT_HANDLEBAR_LOCK_CLOSE).as_deref(), Some("1"));
}
