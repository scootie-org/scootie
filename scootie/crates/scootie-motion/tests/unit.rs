//! Unit tests for the pure motion logic — the tables and the arithmetic the MOT
//! scenarios lean on (the profile mapping, the interrupt-status decode, the
//! tilt-compensated heading and the EMAs). The chip profile *application* and
//! the interrupt path are exercised in the harness against a real broker.

use scootie_bus::broker::{Hash, Val};
use scootie_bus::state_keys_capnp::StateKey;
use scootie_motion::consts::{
    engine_for_status, status_latched, ACCEL_INT_STATUS_SLOPE, ACCEL_INT_STATUS_SLOW_NO_MOT,
};
use scootie_motion::device::{Imu, ImuError};
use scootie_motion::heading::{
    apply_orientation, estimate_accuracy_deg, heading_from_vector, leveled_horizontal,
    tilt_compensated, tilt_from_specific_force, to_microtesla, Calibration, HeadingFilter,
};
use scootie_motion::profile::{
    configs, derive, is_hibernation_imminent, InterruptMode, InterruptPin, Profile,
};
use scootie_motion::{Service, ServiceConfig};

#[test]
fn derive_maps_every_alarm_state_to_the_catalogue_profile() {
    let cases = [
        // (alarm.status, power-manager.state, want)
        ("disabled", "", Profile::Idle),
        ("disarmed", "running", Profile::Idle),
        ("delay-armed", "running", Profile::Idle),
        ("seatbox-access", "running", Profile::Idle),
        ("", "", Profile::Idle),
        ("armed", "running", Profile::ArmedAwake),
        ("armed", "", Profile::ArmedAwake),
        ("armed", "hibernating-imminent", Profile::ArmedHibernation),
        ("armed", "hibernating-timer", Profile::ArmedHibernation),
        (
            "armed",
            "hibernating-manual-imminent",
            Profile::ArmedHibernation,
        ),
        ("armed", "hibernating", Profile::ArmedHibernation),
        ("level-1-triggered", "", Profile::Level1),
        ("level-2-triggered", "", Profile::Waiting),
        // The hibernation state only matters while armed.
        ("level-1-triggered", "hibernating-imminent", Profile::Level1),
    ];
    for (alarm, pm, want) in cases {
        assert_eq!(derive(alarm, pm), want, "derive({alarm:?}, {pm:?})");
    }
}

#[test]
fn is_hibernation_imminent_covers_all_pm_sleep_labels() {
    for s in [
        "hibernating-imminent",
        "hibernating-manual-imminent",
        "hibernating-timer-imminent",
        "hibernating",
        "hibernating-manual",
        "hibernating-timer",
        "hibernating-for",
        "hibernating-for-imminent",
        "suspending",
        "suspending-imminent",
    ] {
        assert!(is_hibernation_imminent(s), "{s}");
    }
    for s in ["", "running", "hibernating-x"] {
        assert!(!is_hibernation_imminent(s), "{s}");
    }
}

#[test]
fn profile_configs_match_expected_table() {
    // Note that `waiting` routes slow motion to INT1 with the interrupt
    // enabled so the poller can observe latched events during the waiting window.
    // (profile, mode, bw, threshold, duration, pin, enable)
    let cases = [
        (
            Profile::Idle,
            InterruptMode::SlowMotion,
            0x08,
            0x14,
            0x02,
            InterruptPin::None,
            false,
        ),
        (
            Profile::ArmedAwake,
            InterruptMode::AnyMotion,
            0x0A,
            0x06,
            0x03,
            InterruptPin::Both,
            true,
        ),
        (
            Profile::ArmedHibernation,
            InterruptMode::AnyMotion,
            0x0A,
            0x08,
            0x03,
            InterruptPin::Both,
            true,
        ),
        (
            Profile::Level1,
            InterruptMode::SlowMotion,
            0x09,
            0x08,
            0x03,
            InterruptPin::Both,
            true,
        ),
        (
            Profile::Waiting,
            InterruptMode::SlowMotion,
            0x08,
            0x06,
            0x03,
            InterruptPin::Int1,
            true,
        ),
    ];
    for (p, mode, bw, thr, dur, pin, enable) in cases {
        let s = configs(p);
        assert_eq!(s.mode, mode, "{} mode", p.as_str());
        assert_eq!(s.bandwidth, bw, "{} bw", p.as_str());
        assert_eq!(s.threshold, thr, "{} threshold", p.as_str());
        assert_eq!(s.duration, dur, "{} duration", p.as_str());
        assert_eq!(s.pin, pin, "{} pin", p.as_str());
        assert_eq!(s.enable_interrupt, enable, "{} enable", p.as_str());
    }
}

#[test]
fn engine_decode_reads_slope_first_and_only_the_two_engine_bits() {
    assert_eq!(engine_for_status(0x00), None);
    assert_eq!(
        engine_for_status(0x01),
        None,
        "other status bits are not motion"
    );
    assert_eq!(
        engine_for_status(ACCEL_INT_STATUS_SLOPE),
        Some("any-motion")
    );
    assert_eq!(
        engine_for_status(ACCEL_INT_STATUS_SLOW_NO_MOT),
        Some("slow-motion")
    );
    assert_eq!(
        engine_for_status(ACCEL_INT_STATUS_SLOPE | ACCEL_INT_STATUS_SLOW_NO_MOT),
        Some("any-motion"),
        "slope wins when both are latched"
    );
    assert!(status_latched(ACCEL_INT_STATUS_SLOPE));
    assert!(status_latched(ACCEL_INT_STATUS_SLOW_NO_MOT));
    assert!(!status_latched(0x00));
    assert!(!status_latched(0x80));
}

#[test]
fn heading_is_tilt_compensated_and_yaw_offset_applied() {
    let cal = Calibration::default();
    // Chip-frame compensated counts: hard-iron removed leaves +160 on the Y axis
    // after the remap → 10 µT on vehicle Y, level → -90° + 107° = 17°.
    let comp = [
        (13.0 + 160.0) as i16,
        (339.0 + 0.0) as i16,
        (989.0 + 0.0) as i16,
    ];
    let m = to_microtesla(&cal, comp);
    assert!((m[0]).abs() < 1e-9, "vehicle N {m:?}");
    assert!((m[1] - 10.0).abs() < 1e-9, "vehicle E {m:?}");
    assert!((m[2]).abs() < 1e-9, "vehicle D {m:?}");

    let h = heading_from_vector(&cal, m, 0.0, 0.0);
    assert!((h - 17.0).abs() < 1e-6, "heading {h}");

    // NaN roll/pitch (no trustworthy accelerometer) must not tilt-compensate.
    let h_flat = heading_from_vector(&cal, m, f64::NAN, f64::NAN);
    assert!((h_flat - 17.0).abs() < 1e-6, "flat heading {h_flat}");
}

#[test]
fn orientation_remap_is_chip_y_to_vehicle_north_with_a_sign_flip() {
    let cal = Calibration::default();
    assert_eq!(apply_orientation(&cal, [1.0, 2.0, 3.0]), [-2.0, 1.0, 3.0]);
}

#[test]
fn tilt_from_specific_force_is_level_at_one_g_down() {
    let (roll, pitch) = tilt_from_specific_force(0.0, 0.0, -1.0);
    assert!(roll.abs() < 1e-12, "roll {roll}");
    assert!(pitch.abs() < 1e-12, "pitch {pitch}");
    let (roll, pitch) = tilt_from_specific_force(0.0, -1.0, 0.0);
    assert!(
        (roll - std::f64::consts::FRAC_PI_2).abs() < 1e-12,
        "roll {roll}"
    );
    assert!(pitch.abs() < 1e-12, "pitch {pitch}");
}

#[test]
fn leveled_horizontal_leaves_the_vector_alone_without_attitude() {
    let (bx, by) = leveled_horizontal([1.0, 2.0, 3.0], f64::NAN, 0.0);
    assert_eq!((bx, by), (1.0, 2.0));
    // A level set of trig functions is the identity.
    let (bx, by) = leveled_horizontal([1.0, 2.0, 3.0], 0.0, 0.0);
    assert!((bx - 1.0).abs() < 1e-12 && (by - 2.0).abs() < 1e-12);
}

#[test]
fn tilt_compensation_is_trusted_only_near_one_g() {
    assert!(tilt_compensated(1.0));
    assert!(tilt_compensated(1.04));
    assert!(!tilt_compensated(1.06));
    assert!(!tilt_compensated(0.9));
}

#[test]
fn accuracy_starts_at_the_datasheet_floor_and_grows_with_error() {
    assert_eq!(estimate_accuracy_deg(0.0, 0.0, 0.0, true), 15.0);
    assert!(estimate_accuracy_deg(20.0, 0.0, 0.0, true) > 15.0);
    assert!(
        estimate_accuracy_deg(20.0, 0.0, 0.0, false) > estimate_accuracy_deg(20.0, 0.0, 0.0, true),
        "an uncompensated tilt is trusted less"
    );
    assert!(estimate_accuracy_deg(0.0, 0.1, 0.0, true) > 15.0);
}

#[test]
fn heading_filter_is_the_identity_on_the_first_sample_and_smooths_after() {
    let mut filt = HeadingFilter::default();
    let (fast, med, slow) = filt.smooth(90.0);
    assert!((fast - 90.0).abs() < 1e-9, "fast {fast}");
    assert!((med - 90.0).abs() < 1e-9, "med {med}");
    assert!((slow - 90.0).abs() < 1e-9, "slow {slow}");

    // A step to 180°: fast leads, slow lags. At 5 Hz, alpha_fast = 0.50.
    let (fast, med, slow) = filt.smooth(180.0);
    assert!(fast > 120.0 && fast < 180.0, "fast {fast}");
    assert!(med > 90.0 && med < fast, "med {med}");
    assert!(slow > 90.0 && slow < med, "slow {slow}");

    // A constant input converges to itself on every channel.
    let mut filt = HeadingFilter::default();
    for _ in 0..200 {
        filt.smooth(270.0);
    }
    let (fast, med, slow) = filt.smooth(270.0);
    assert!(
        (fast - 270.0).abs() < 1e-6 && (med - 270.0).abs() < 1e-6 && (slow - 270.0).abs() < 1e-6
    );
}

// ------------------------------------------------------------------- doubles
//
// The second `Bus` implementation the trait module doc names, plus a scripted
// `Imu`. They let the 100 ms apply settle be driven by the virtual clock with
// no broker, so the RPC path's timing is unit-testable.

#[derive(Default)]
struct FakeBus {
    invoke: Option<(u64, String, Vec<u8>)>,
    replies: Vec<(u64, String)>,
    pushes: Vec<(String, String)>,
    topics: Vec<(String, Vec<u8>)>,
    registered: Vec<String>,
    alarm: String,
    pm: String,
    wakeup_seq: Option<String>,
}

impl scootie_bus::StateBus for FakeBus {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, scootie_bus::BusError> {
        Ok(match key {
            StateKey::Alarm => [("status".into(), Val::Text(self.alarm.clone()))].into(),
            StateKey::PowerManager => {
                let mut h = Hash::new();
                h.insert("state".into(), Val::Text(self.pm.clone()));
                if let Some(seq) = &self.wakeup_seq {
                    h.insert("wakeup-seq".into(), Val::Text(seq.clone()));
                }
                h
            }
            _ => Hash::new(),
        })
    }
    fn state_push(
        &mut self,
        _key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, scootie_bus::BusError> {
        for (k, v) in fields {
            self.pushes.push((k.clone(), format!("{v:?}")));
        }
        Ok(Vec::new())
    }
}

impl scootie_bus::TopicBus for FakeBus {
    fn topic_publish(
        &mut self,
        topic: &str,
        payload: &[u8],
        _max_len: u32,
    ) -> Result<u64, scootie_bus::BusError> {
        self.topics.push((topic.to_string(), payload.to_vec()));
        Ok(0)
    }
}

impl scootie_bus::RpcBus for FakeBus {
    fn rpc_call(
        &mut self,
        _method: &str,
        _payload: &[u8],
        _deadline_ms: u64,
    ) -> Result<Vec<u8>, scootie_bus::BusError> {
        Err(scootie_bus::BusError::Idle)
    }
    fn rpc_register(&mut self, method: &str) -> Result<(), scootie_bus::BusError> {
        self.registered.push(method.to_string());
        Ok(())
    }
    fn next_invoke(&mut self) -> Result<scootie_bus::client::Invoke, scootie_bus::BusError> {
        self.invoke
            .take()
            .map(|(call_id, method, payload)| scootie_bus::client::Invoke {
                call_id,
                method,
                payload,
            })
            .ok_or_else(|| scootie_bus::BusError::Broker("no invoke queued".to_string()))
    }
    fn try_next_invoke(
        &mut self,
    ) -> Result<Option<scootie_bus::client::Invoke>, scootie_bus::BusError> {
        Ok(self
            .invoke
            .take()
            .map(|(call_id, method, payload)| scootie_bus::client::Invoke {
                call_id,
                method,
                payload,
            }))
    }
    fn rpc_reply(
        &mut self,
        call_id: u64,
        payload: &[u8],
        _error: &str,
    ) -> Result<(), scootie_bus::BusError> {
        self.replies
            .push((call_id, String::from_utf8_lossy(payload).into_owned()));
        Ok(())
    }
}

#[derive(Default)]
struct FakeImu {
    ops: Vec<&'static str>,
    int_status: u8,
    init_fails: bool,
    fail_op: Option<&'static str>,
}

impl FakeImu {
    fn rec(&mut self, op: &'static str) {
        self.ops.push(op);
    }
    fn clears(&self) -> usize {
        self.ops.iter().filter(|o| **o == "clear").count()
    }
}

impl Imu for FakeImu {
    fn unbind_kernel_driver(&mut self) -> Result<(), ImuError> {
        self.rec("unbind");
        Ok(())
    }
    fn init(&mut self) -> Result<(), ImuError> {
        self.rec("init");
        if self.init_fails {
            return Err(ImuError::Hal);
        }
        Ok(())
    }
    fn soft_reset(&mut self) -> Result<(), ImuError> {
        self.rec("reset");
        if self.fail_op == Some("reset") {
            return Err(ImuError::Hal);
        }
        Ok(())
    }
    fn configure_gyro(&mut self) -> Result<(), ImuError> {
        self.rec("gyro");
        Ok(())
    }
    fn calibrate_gyro(&mut self, _samples: u32) -> Result<(), ImuError> {
        Ok(())
    }
    fn suspend_aux_sensors(&mut self) -> Result<(), ImuError> {
        self.rec("suspend-aux");
        if self.fail_op == Some("suspend-aux") {
            return Err(ImuError::Hal);
        }
        Ok(())
    }
    fn resume_aux_sensors(&mut self) -> Result<(), ImuError> {
        self.rec("resume-aux");
        if self.fail_op == Some("resume-aux") {
            return Err(ImuError::Hal);
        }
        Ok(())
    }
    fn set_bandwidth(&mut self, _bw: u8) -> Result<(), ImuError> {
        self.rec("bw");
        Ok(())
    }
    fn disable_any_motion(&mut self) -> Result<(), ImuError> {
        Ok(())
    }
    fn enable_any_motion(&mut self, _t: u8, _d: u8) -> Result<(), ImuError> {
        Ok(())
    }
    fn disable_slow_no_motion(&mut self) -> Result<(), ImuError> {
        Ok(())
    }
    fn configure_slow_no_motion(&mut self, _t: u8, _d: u8) -> Result<(), ImuError> {
        Ok(())
    }
    fn enable_slow_no_motion(&mut self, _on: bool) -> Result<(), ImuError> {
        Ok(())
    }
    fn configure_interrupt_pins(&mut self, _p: InterruptPin, _l: bool) -> Result<(), ImuError> {
        Ok(())
    }
    fn disable_interrupt_mapping(&mut self) -> Result<(), ImuError> {
        Ok(())
    }
    fn map_any_motion_to_pins(&mut self, _p: InterruptPin) -> Result<(), ImuError> {
        self.rec("map");
        if self.fail_op == Some("map") {
            return Err(ImuError::Hal);
        }
        Ok(())
    }
    fn map_slow_motion_to_pins(&mut self, _p: InterruptPin) -> Result<(), ImuError> {
        self.rec("map");
        if self.fail_op == Some("map") {
            return Err(ImuError::Hal);
        }
        Ok(())
    }
    fn clear_latched_interrupt(&mut self) -> Result<(), ImuError> {
        self.rec("clear");
        if self.fail_op == Some("clear") {
            return Err(ImuError::Hal);
        }
        self.int_status = 0;
        Ok(())
    }
    fn read_int_status_0(&mut self) -> Result<u8, ImuError> {
        Ok(self.int_status)
    }
    fn int_edge_pending(&mut self) -> bool {
        false
    }
    fn read_accel(&mut self) -> Result<[i16; 3], ImuError> {
        Ok([0, 0, -1024])
    }
    fn read_gyro(&mut self) -> Result<[i16; 3], ImuError> {
        Ok([0, 0, 0])
    }
    fn read_mag(&mut self) -> Result<[i16; 3], ImuError> {
        Ok([173, 339, 989])
    }
}

#[test]
fn the_hibernation_rpc_waits_out_the_settle_before_it_replies() {
    let mut bus = FakeBus {
        invoke: Some((
            7,
            "motion.prepare-hibernation".to_string(),
            br#"{"profile":"armed-hibernation"}"#.to_vec(),
        )),
        ..Default::default()
    };
    let mut dev = FakeImu::default();
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus, &mut dev);
    svc.advance_to(100, &mut bus, &mut dev); // the startup Idle settle closes

    let handled = svc.serve_rpc_once(&mut bus, &mut dev).expect("serve");
    assert!(!handled.replied, "the handler answered before the settle");
    assert!(bus.replies.is_empty(), "no reply before the settle");
    let clears = dev.clears();

    // Inside the 100 ms window: no second clear, no pin map, no reply.
    svc.advance_to(199, &mut bus, &mut dev);
    assert_eq!(
        dev.clears(),
        clears,
        "the latch was cleared inside the settle"
    );
    assert!(bus.replies.is_empty(), "replied inside the settle window");

    // The settle elapses: second clear, pin map, then the deferred reply.
    svc.advance_to(200, &mut bus, &mut dev);
    assert_eq!(
        dev.clears(),
        clears + 1,
        "the second clear did not wait out the settle"
    );
    assert!(
        dev.ops.contains(&"map"),
        "the engine was not mapped to the pin"
    );
    assert_eq!(bus.replies.len(), 1, "the deferred reply was not sent");
    assert!(
        bus.replies[0].1.contains("\"programmed\":true"),
        "reply={:?}",
        bus.replies[0]
    );
}

#[test]
fn a_failed_init_still_registers_and_refuses_prepare_hibernation() {
    let mut bus = FakeBus {
        invoke: Some((
            9,
            "motion.prepare-hibernation".to_string(),
            br#"{"profile":"armed-hibernation"}"#.to_vec(),
        )),
        ..Default::default()
    };
    let mut dev = FakeImu {
        init_fails: true,
        ..Default::default()
    };
    let mut svc = Service::new(ServiceConfig::default());

    svc.start(&mut bus, &mut dev);
    assert!(
        bus.registered
            .iter()
            .any(|m| m == "motion.prepare-hibernation"),
        "start returned before registering the RPC: {:?}",
        bus.registered
    );

    let handled = svc.serve_rpc_once(&mut bus, &mut dev).expect("serve");
    assert!(handled.replied, "the uninitialised chip parked the call");
    assert_eq!(bus.replies.len(), 1, "no reply for the uninitialised chip");
    let reply = &bus.replies[0].1;
    assert!(reply.contains("\"programmed\":false"), "reply={reply}");
    assert!(
        reply.contains("\"profile\":\"armed-hibernation\""),
        "reply={reply}"
    );
    // Nothing was programmed into a chip that never answered.
    assert!(
        !dev.ops.contains(&"reset"),
        "wrote the chip after a failed init"
    );
}

#[test]
fn late_hardware_is_reopened_without_restarting_the_service() {
    let mut bus = FakeBus::default();
    let mut dev = FakeImu {
        init_fails: true,
        ..Default::default()
    };
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus, &mut dev);
    assert_eq!(dev.ops.iter().filter(|op| **op == "init").count(), 1);
    svc.advance_to(1_999, &mut bus, &mut dev);
    assert_eq!(dev.ops.iter().filter(|op| **op == "init").count(), 1);
    dev.init_fails = false;
    svc.advance_to(2_000, &mut bus, &mut dev);
    assert_eq!(dev.ops.iter().filter(|op| **op == "init").count(), 2);
    svc.advance_to(2_100, &mut bus, &mut dev);
    assert!(bus
        .pushes
        .iter()
        .any(|(k, v)| k == "initialized" && v.contains("true")));
    assert_eq!(
        bus.registered.len(),
        1,
        "hardware retry must not steal the RPC reader registration"
    );
}

fn prepare(svc: &mut Service, bus: &mut FakeBus, dev: &mut FakeImu, id: u64) -> bool {
    bus.invoke = Some((id, "motion.prepare-hibernation".into(), b"{}".to_vec()));
    svc.serve_rpc_once(bus, dev).unwrap().replied
}

#[test]
fn failed_settle_never_confirms_wake_configuration() {
    for failing_op in ["clear", "map"] {
        let mut bus = FakeBus::default();
        let mut dev = FakeImu::default();
        let mut svc = Service::new(ServiceConfig::default());
        svc.start(&mut bus, &mut dev);
        svc.advance_to(100, &mut bus, &mut dev);
        assert!(!prepare(&mut svc, &mut bus, &mut dev, 1));
        dev.fail_op = Some(failing_op);
        svc.advance_to(200, &mut bus, &mut dev);
        assert_eq!(bus.replies.len(), 1);
        assert!(bus.replies[0].1.contains("\"programmed\":false"));
        assert_eq!(svc.current_profile(), None);
        assert!(!svc.interrupt_enabled());
        dev.fail_op = None;
        assert!(!prepare(&mut svc, &mut bus, &mut dev, 2));
        svc.advance_to(300, &mut bus, &mut dev);
        assert!(bus.replies[1].1.contains("\"programmed\":true"));
    }
}

#[test]
fn reactive_cancellation_refuses_every_pending_prepare() {
    let mut bus = FakeBus {
        pm: "running".into(),
        ..Default::default()
    };
    let mut dev = FakeImu::default();
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus, &mut dev);
    svc.advance_to(100, &mut bus, &mut dev);
    assert!(!prepare(&mut svc, &mut bus, &mut dev, 1));
    assert!(!prepare(&mut svc, &mut bus, &mut dev, 2));
    svc.pump(&mut bus, &mut dev); // disarmed/running cancels the wake profile
    assert_eq!(bus.replies.len(), 2);
    assert!(bus
        .replies
        .iter()
        .all(|(_, body)| body.contains("\"programmed\":false")));
    svc.advance_to(200, &mut bus, &mut dev);
    assert_eq!(svc.current_profile(), Some(Profile::Idle));
    assert_eq!(bus.replies.len(), 2);
}

#[test]
fn overlapping_prepare_calls_share_one_settle_without_overwriting_callers() {
    let mut bus = FakeBus::default();
    let mut dev = FakeImu::default();
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus, &mut dev);
    svc.advance_to(100, &mut bus, &mut dev);
    assert!(!prepare(&mut svc, &mut bus, &mut dev, 1));
    let resets = dev.ops.iter().filter(|op| **op == "reset").count();
    svc.advance_to(150, &mut bus, &mut dev);
    for id in 2..=16 {
        assert!(!prepare(&mut svc, &mut bus, &mut dev, id));
    }
    assert!(prepare(&mut svc, &mut bus, &mut dev, 17));
    assert_eq!(bus.replies[0].0, 17);
    assert!(bus.replies[0].1.contains("\"programmed\":false"));
    assert_eq!(dev.ops.iter().filter(|op| **op == "reset").count(), resets);
    svc.advance_to(200, &mut bus, &mut dev);
    assert_eq!(bus.replies.len(), 17);
    for (id, body) in &bus.replies[1..] {
        assert!((1..=16).contains(id));
        assert!(body.contains("\"programmed\":true"));
    }
}

#[test]
fn all_actual_pm_sleep_labels_keep_a_prepared_wake_profile() {
    for label in [
        "suspending-imminent",
        "suspending",
        "hibernating-for-imminent",
        "hibernating-for",
    ] {
        let mut bus = FakeBus {
            alarm: "armed".into(),
            pm: label.into(),
            ..Default::default()
        };
        let mut dev = FakeImu::default();
        let mut svc = Service::new(ServiceConfig::default());
        svc.start(&mut bus, &mut dev);
        svc.advance_to(100, &mut bus, &mut dev);
        assert!(!prepare(&mut svc, &mut bus, &mut dev, 1));
        svc.pump(&mut bus, &mut dev);
        svc.advance_to(200, &mut bus, &mut dev);
        assert_eq!(
            svc.current_profile(),
            Some(Profile::ArmedHibernation),
            "{label}"
        );
        assert!(bus.replies[0].1.contains("\"programmed\":true"), "{label}");
    }
}

#[test]
fn failed_reconfiguration_cannot_leave_an_old_profile_proof() {
    use scootie_motion::controller::Controller;
    let mut bus = FakeBus::default();
    let mut dev = FakeImu::default();
    let mut control = Controller::new();
    control
        .begin_apply(Profile::ArmedHibernation, &mut dev, 0)
        .unwrap();
    control.advance(&mut bus, &mut dev, 100).unwrap();
    dev.fail_op = Some("reset");
    assert!(control.begin_apply(Profile::Idle, &mut dev, 100).is_err());
    assert_eq!(control.current(), None);
    assert_eq!(control.pending_profile(), None);
    assert!(!control.interrupt_enabled());
    dev.fail_op = None;
    assert_eq!(
        control
            .begin_apply(Profile::ArmedHibernation, &mut dev, 100)
            .unwrap(),
        scootie_motion::controller::Apply::Started
    );
}

#[test]
fn acknowledged_wake_profile_survives_alarm_changes_until_pm_returns_running() {
    let mut bus = FakeBus {
        alarm: "armed".into(),
        pm: "suspending-imminent".into(),
        ..Default::default()
    };
    let mut dev = FakeImu::default();
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus, &mut dev);
    svc.advance_to(100, &mut bus, &mut dev);
    assert!(!prepare(&mut svc, &mut bus, &mut dev, 1));
    svc.advance_to(200, &mut bus, &mut dev);
    assert!(bus.replies[0].1.contains("\"programmed\":true"));
    let resets = dev.ops.iter().filter(|op| **op == "reset").count();
    for (alarm, pm) in [
        ("disarmed", "suspending"),
        ("level-1-triggered", "suspending"),
        ("disabled", ""),
    ] {
        bus.alarm = alarm.into();
        bus.pm = pm.into();
        svc.pump(&mut bus, &mut dev);
        assert_eq!(svc.current_profile(), Some(Profile::ArmedHibernation));
        assert!(svc.interrupt_enabled());
        assert_eq!(dev.ops.iter().filter(|op| **op == "reset").count(), resets);
    }
    bus.pm = "running".into();
    svc.pump(&mut bus, &mut dev);
    svc.advance_to(300, &mut bus, &mut dev);
    assert_eq!(svc.current_profile(), Some(Profile::Idle));
    assert!(!svc.interrupt_enabled());
}

#[test]
fn disabled_alarm_without_prepare_rpc_does_not_force_wake_profile() {
    let mut bus = FakeBus {
        alarm: "disabled".into(),
        pm: "suspending".into(),
        ..Default::default()
    };
    let mut dev = FakeImu::default();
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus, &mut dev);
    svc.advance_to(100, &mut bus, &mut dev);
    svc.pump(&mut bus, &mut dev);
    svc.advance_to(200, &mut bus, &mut dev);
    assert_eq!(svc.current_profile(), Some(Profile::Idle));
    assert!(!svc.interrupt_enabled());
}

#[test]
fn wakeup_seq_increase_releases_wake_profile_even_without_observing_running() {
    let mut bus = FakeBus {
        alarm: "armed".into(),
        pm: "suspending-imminent".into(),
        wakeup_seq: None,
        ..Default::default()
    };
    let mut dev = FakeImu::default();
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus, &mut dev);
    svc.advance_to(100, &mut bus, &mut dev);
    assert!(!prepare(&mut svc, &mut bus, &mut dev, 1));
    svc.advance_to(200, &mut bus, &mut dev);
    assert_eq!(svc.current_profile(), Some(Profile::ArmedHibernation));

    // PM resumes and immediately re-enters suspending-pending (skipping a
    // polled `running` observation), incrementing `wakeup-seq`.
    bus.pm = "suspending-pending".into();
    bus.wakeup_seq = Some("1".into());
    svc.pump(&mut bus, &mut dev);
    svc.advance_to(300, &mut bus, &mut dev);
    assert_eq!(
        svc.current_profile(),
        Some(Profile::ArmedAwake),
        "wakeup-seq increment must clear wake_profile_requested and re-derive ArmedAwake"
    );
}

#[test]
fn wake_cause_uses_seeded_unix_epoch_wall_time() {
    let mut bus = FakeBus::default();
    let mut dev = FakeImu {
        int_status: ACCEL_INT_STATUS_SLOPE,
        ..Default::default()
    };
    let mut svc = Service::new(ServiceConfig::default());
    let wall_base = 1_767_225_600_000u64;
    svc.set_wall_ms(wall_base);
    svc.start(&mut bus, &mut dev);
    svc.advance_to(200, &mut bus, &mut dev);
    let want = format!("{:?}", Val::Text((wall_base + 200).to_string()));
    assert!(
        bus.pushes
            .iter()
            .any(|(k, v)| k == "wake-cause" && v == &want),
        "expected wake-cause={want}, got {:?}",
        bus.pushes
    );
}

#[test]
fn armed_hibernation_suspends_aux_sensors_and_resumes_on_wake() {
    let mut bus = FakeBus {
        alarm: "armed".into(),
        pm: "hibernating-imminent".into(),
        ..Default::default()
    };
    let mut dev = FakeImu::default();
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus, &mut dev);
    svc.advance_to(100, &mut bus, &mut dev);
    assert!(!svc.aux_suspended());

    let gyros_before = dev.ops.iter().filter(|op| **op == "gyro").count();
    svc.pump(&mut bus, &mut dev);
    svc.advance_to(200, &mut bus, &mut dev);

    assert_eq!(svc.current_profile(), Some(Profile::ArmedHibernation));
    assert!(svc.aux_suspended());
    assert_eq!(
        dev.ops.iter().filter(|op| **op == "gyro").count(),
        gyros_before,
        "ArmedHibernation must not wake gyro into normal mode"
    );
    assert_eq!(
        dev.ops.iter().filter(|op| **op == "suspend-aux").count(),
        1,
        "gyro + mag must be suspended for hibernation"
    );

    // Returning to running resumes gyro + mag.
    bus.pm = "running".into();
    svc.pump(&mut bus, &mut dev);
    svc.advance_to(300, &mut bus, &mut dev);
    assert_eq!(svc.current_profile(), Some(Profile::ArmedAwake));
    assert!(!svc.aux_suspended());
    assert_eq!(
        dev.ops.iter().filter(|op| **op == "resume-aux").count(),
        1,
        "gyro + mag must be resumed when returning to running"
    );
}

#[test]
fn disarmed_hibernation_still_suspends_aux_sensors_without_resetting_accel() {
    let mut bus = FakeBus {
        alarm: "disabled".into(),
        pm: "running".into(),
        ..Default::default()
    };
    let mut dev = FakeImu::default();
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus, &mut dev);
    svc.advance_to(100, &mut bus, &mut dev);
    svc.pump(&mut bus, &mut dev);
    assert!(!svc.aux_suspended());

    let resets_before = dev.ops.iter().filter(|op| **op == "reset").count();
    bus.pm = "hibernating-imminent".into();
    svc.pump(&mut bus, &mut dev);

    assert_eq!(svc.current_profile(), Some(Profile::Idle));
    assert!(svc.aux_suspended());
    assert_eq!(
        dev.ops.iter().filter(|op| **op == "reset").count(),
        resets_before,
        "staying on Idle must not soft-reset the accel"
    );
    assert_eq!(dev.ops.iter().filter(|op| **op == "suspend-aux").count(), 1);

    // Resuming from suspend wakes gyro + mag back up.
    bus.pm = "running".into();
    svc.pump(&mut bus, &mut dev);
    assert!(!svc.aux_suspended());
    assert_eq!(dev.ops.iter().filter(|op| **op == "resume-aux").count(), 1);
}

#[test]
fn idle_has_no_streaming_deadline_and_streaming_deduplicates_i2c_without_bursts() {
    let mut bus = FakeBus::default();
    let mut dev = FakeImu::default();
    // Default config disables streaming while idle -> no deadline once Idle settles.
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus, &mut dev);
    svc.advance_to(100, &mut bus, &mut dev);
    assert_eq!(svc.next_deadline(), None);

    // Enabled streaming deduplicates I2C reads on aligned 200 ms boundary and never catch-up bursts.
    let mut bus2 = FakeBus {
        alarm: "armed".into(),
        pm: "running".into(),
        ..Default::default()
    };
    let mut dev2 = FakeImu::default();
    let mut svc2 = Service::new(ServiceConfig {
        streaming_enabled: true,
        ..ServiceConfig::default()
    });
    svc2.start(&mut bus2, &mut dev2);
    svc2.advance_to(100, &mut bus2, &mut dev2);
    svc2.pump(&mut bus2, &mut dev2);
    svc2.advance_to(200, &mut bus2, &mut dev2); // settle ArmedAwake
    dev2.ops.clear();
    bus2.topics.clear();

    // Jump 10 s ahead: both sensors and heading are due -> single pass, zero catch-up burst.
    svc2.advance_to(10_200, &mut bus2, &mut dev2);
    assert!(bus2.topics.iter().any(|(t, _)| t == "motion:sensors"));
    assert!(bus2.topics.iter().any(|(t, _)| t == "motion:heading"));
    assert_eq!(
        bus2.topics
            .iter()
            .filter(|(t, _)| t == "motion:sensors")
            .count(),
        1
    );
    assert_eq!(
        bus2.topics
            .iter()
            .filter(|(t, _)| t == "motion:heading")
            .count(),
        1
    );

    // Suspending aux sensors drops streaming deadlines.
    bus2.pm = "hibernating-imminent".into();
    svc2.pump(&mut bus2, &mut dev2);
    assert!(svc2.aux_suspended());
}
