use super::*;
use crate::device::PlatformError;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::{
    broker::{self, Broker},
    settings::Schema,
};
use std::{
    os::unix::net::{UnixListener, UnixStream},
    sync::Arc,
    time::Duration,
};

struct Bus {
    _root: tempfile::TempDir,
    client: Client,
}
impl Bus {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("broker.sock");
        let broker = Broker::new(Schema::load(), root.path().join("settings.toml"));
        broker.seed_settings().unwrap();
        let listener = broker::bind(&path).unwrap();
        std::thread::spawn(move || {
            let _ = broker::serve(Arc::new(broker), listener);
        });
        let mut client = Client::connect(&path).unwrap();
        // `Bus::safe()` writes settings (`fsync` on settings.toml); give CI
        // runners headroom under parallel test I/O contention.
        client.set_io_timeout(Duration::from_secs(3));
        Self {
            _root: root,
            client,
        }
    }
    fn state(&mut self, key: StateKey, values: &[(&str, &str)]) {
        self.client
            .state_push(
                key,
                &values
                    .iter()
                    .map(|(k, v)| ((*k).into(), Val::Text((*v).into())))
                    .collect::<Vec<_>>(),
            )
            .unwrap();
    }
    fn safe(&mut self) {
        // These tests isolate the other power guards; readiness has its
        // own positive/negative RPC tests below.
        self.state(StateKey::Settings, &[("alarm.enabled", "false")]);
        self.state(StateKey::Vehicle, &[(F_STATE, VEHICLE_STANDBY)]);
        for key in [StateKey::Battery0, StateKey::Battery1] {
            self.state(
                key,
                &[
                    (F_STATE, "idle"),
                    (F_PRESENT, "false"),
                    ("power-confirmed-off", "true"),
                ],
            );
        }
    }
}
#[derive(Default)]
struct Device {
    calls: Vec<PowerCmd>,
    fail: bool,
    wakealarms: Vec<Option<u64>>,
    fail_wakeup: bool,
    rtc_irq: Option<String>,
}
impl PmDevice for Device {
    fn power(&mut self, cmd: PowerCmd) -> Result<Option<String>, PlatformError> {
        self.calls.push(cmd);
        if self.fail {
            Err(PlatformError::Command("refused".into()))
        } else {
            Ok((cmd == PowerCmd::Suspend).then(|| "45".into()))
        }
    }
    fn set_governor(&mut self, _: &str) -> Result<(), PlatformError> {
        Ok(())
    }
    fn enable_wakeup(&mut self, _: &str) -> Result<(), PlatformError> {
        if self.fail_wakeup {
            Err(PlatformError::Io("wakeup denied".into()))
        } else {
            Ok(())
        }
    }
    fn write_marker(&mut self, _: &str) -> Result<(), PlatformError> {
        Ok(())
    }
    fn take_marker(&mut self, _: &str) -> Result<bool, PlatformError> {
        Ok(false)
    }
    fn set_rtc_wakealarm(&mut self, epoch_secs: Option<u64>) -> Result<(), PlatformError> {
        self.wakealarms.push(epoch_secs);
        Ok(())
    }
    fn rtc_wakeup_irq(&self) -> Option<String> {
        self.rtc_irq.clone()
    }
}
fn issuing(target: &str) -> Service {
    let mut service = Service::new(ServiceConfig::default());
    service.transition.target = target.into();
    service.state = S_ISSUING_LOW_POWER;
    service.transition.vehicle = VEHICLE_STANDBY.into();
    service.transition.vehicle_standby = true;
    service.set_clock_sources(ClockSources::injected(
        PathBuf::from("/nonexistent"),
        || None,
        || None,
    ));
    service
}
fn unresponsive_bus() -> (tempfile::TempDir, Client, UnixStream) {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("silent.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let mut client = Client::connect(&path).unwrap();
    let (peer, _) = listener.accept().unwrap();
    client.set_io_timeout(Duration::from_millis(20));
    (root, client, peer)
}
#[test]
fn suspend_requires_positive_off_proof_from_both_slots() {
    for proof in [None, Some("false"), Some("unknown"), Some("1")] {
        for missing in [StateKey::Battery0, StateKey::Battery1] {
            let mut bus = Bus::new();
            bus.safe();
            bus.client.state_expire(missing, 0).unwrap();
            bus.state(missing, &[(F_STATE, "idle"), (F_PRESENT, "false")]);
            if let Some(proof) = proof {
                bus.state(missing, &[("power-confirmed-off", proof)]);
            }
            let mut service = issuing(T_SUSPEND);
            let mut dev = Device::default();
            service.transition.battery0 = "idle".into();
            service.transition.battery1 = "idle".into();
            service.commit_issue(&mut bus.client, &mut dev);
            assert!(
                dev.calls.is_empty(),
                "missing/negative proof must block even cached idle/absent"
            );
        }
    }
    let mut bus = Bus::new();
    bus.safe();
    let mut service = issuing(T_SUSPEND);
    let mut dev = Device::default();
    service.commit_issue(&mut bus.client, &mut dev);
    assert_eq!(dev.calls, [PowerCmd::Suspend]);
}
#[test]
fn active_state_overrules_an_inconsistent_off_proof() {
    let mut bus = Bus::new();
    bus.safe();
    bus.state(StateKey::Battery1, &[(F_STATE, "active")]);
    let mut service = issuing(T_SUSPEND);
    let mut dev = Device::default();
    service.commit_issue(&mut bus.client, &mut dev);
    assert!(dev.calls.is_empty());
}
#[test]
fn proof_revoked_during_nrf_ack_margin_aborts_suspend() {
    let mut bus = Bus::new();
    bus.safe();
    let mut service = issuing(T_SUSPEND);
    let mut dev = Device::default();
    service.begin_issue(&mut bus.client, &mut dev);
    assert!(service.quiesce.awaiting);
    service.quiesce.acked = true;
    service.resolve_pending_issue(&mut bus.client, &mut dev);
    service.now_ms = service.quiesce.margin_until.unwrap();
    bus.state(StateKey::Battery0, &[("power-confirmed-off", "false")]);
    service.resolve_pending_issue(&mut bus.client, &mut dev);
    assert!(dev.calls.is_empty());
    assert!(!service.quiesce.awaiting);
}
#[test]
fn unknown_inhibitor_snapshot_blocks_every_power_target() {
    for target in [
        T_SUSPEND,
        T_HIBERNATE,
        T_HIBERNATE_MANUAL,
        T_HIBERNATE_TIMER,
        T_HIBERNATE_FOR,
        T_REBOOT,
    ] {
        let (_root, mut bus, _peer) = unresponsive_bus();
        let mut service = issuing(target);
        let mut dev = Device::default();
        assert!(service.inhibitors.is_empty());
        service.commit_issue(&mut bus, &mut dev);
        assert!(
            dev.calls.is_empty(),
            "unconfirmed inhibitors allowed {target}"
        );
    }
}
#[test]
fn failed_poll_installs_a_block_instead_of_erasing_inhibitors() {
    let (_root, mut bus, _peer) = unresponsive_bus();
    let mut service = issuing(T_HIBERNATE);
    let mut dev = Device::default();
    service.inhibitor_members = vec!["updater".into()];
    service.inhibitors = inhibitor::decode(&service.inhibitor_members);
    service.pump(&mut bus, &mut dev);
    assert!(inhibitor::has_blocking(&service.inhibitors, T_HIBERNATE));
    assert!(service
        .inhibitor_members
        .iter()
        .any(|member| member.contains("unknown")));
    assert!(dev.calls.is_empty());
}
#[test]
fn a_late_blocking_inhibitor_is_rechecked_for_every_target() {
    for target in [T_SUSPEND, T_HIBERNATE, T_REBOOT] {
        let mut bus = Bus::new();
        bus.safe();
        let mut service = issuing(target);
        let mut dev = Device::default();
        bus.client.set_add(SET_POWER_INHIBITS, "installer").unwrap();
        service.commit_issue(&mut bus.client, &mut dev);
        assert!(dev.calls.is_empty());
        assert!(service
            .queue
            .iter()
            .any(|ev| ev.id == EV_LATE_BLOCKING_INHIBITOR));
    }
}
#[test]
fn vehicle_motion_or_missing_state_cancels_all_targets_at_commit() {
    for target in [
        T_SUSPEND,
        T_HIBERNATE,
        T_HIBERNATE_MANUAL,
        T_HIBERNATE_TIMER,
        T_HIBERNATE_FOR,
        T_REBOOT,
    ] {
        for state in [None, Some("ready-to-drive"), Some("parked")] {
            let mut bus = Bus::new();
            bus.safe();
            bus.client.state_expire(StateKey::Vehicle, 0).unwrap();
            if let Some(state) = state {
                bus.state(StateKey::Vehicle, &[(F_STATE, state)]);
            }
            let mut service = issuing(target);
            let mut dev = Device::default();
            service.commit_issue(&mut bus.client, &mut dev);
            assert!(
                dev.calls.is_empty(),
                "{target} ignored live vehicle {state:?}"
            );
        }
    }
}
#[test]
fn wake_timer_ack_does_not_override_a_vehicle_that_started_driving() {
    let mut bus = Bus::new();
    bus.safe();
    let mut service = issuing(T_HIBERNATE_FOR);
    let mut dev = Device::default();
    service.wake_timer.hibernate_for_wake_seconds = 60;
    service.begin_issue(&mut bus.client, &mut dev);
    assert!(service.wake_timer.awaiting);
    bus.state(StateKey::Vehicle, &[(F_STATE, "ready-to-drive")]);
    service.wake_timer.ack_seconds = Some(60);
    service.resolve_pending_issue(&mut bus.client, &mut dev);
    assert!(dev.calls.is_empty());
}
#[test]
fn orderly_poweroff_can_stop_active_pack_owners_but_still_obeys_vehicle_and_inhibitors() {
    for (target, cmd) in [
        (T_HIBERNATE, PowerCmd::PowerOff),
        (T_REBOOT, PowerCmd::Reboot),
    ] {
        let mut bus = Bus::new();
        bus.safe();
        bus.state(
            StateKey::Battery0,
            &[
                (F_STATE, "active"),
                (F_PRESENT, "true"),
                ("power-confirmed-off", "false"),
            ],
        );
        bus.client
            .set_add(SET_POWER_INHIBITS, "alarm:suspend-only")
            .unwrap();
        let mut service = issuing(target);
        let mut dev = Device::default();
        service.commit_issue(&mut bus.client, &mut dev);
        assert_eq!(
            dev.calls,
            [cmd],
            "suspend-only policy must not disable orderly {target}"
        );
    }
}
#[test]
fn reboot_retains_orderly_shutdown_allowance_but_hibernate_waits_for_standby() {
    for (target, expected) in [(T_REBOOT, true), (T_HIBERNATE, false)] {
        let mut bus = Bus::new();
        bus.safe();
        bus.state(StateKey::Vehicle, &[(F_STATE, VEHICLE_SHUTTING_DOWN)]);
        let mut service = issuing(target);
        let mut dev = Device::default();
        service.commit_issue(&mut bus.client, &mut dev);
        assert_eq!(!dev.calls.is_empty(), expected);
    }
}
#[test]
fn rejected_platform_request_does_not_leave_a_poweroff_success_state() {
    for target in [T_SUSPEND, T_HIBERNATE_MANUAL, T_REBOOT] {
        let mut bus = Bus::new();
        bus.safe();
        let mut service = issuing(target);
        service.transition.hibernate_request_id = "test-request".into();
        let mut dev = Device {
            fail: true,
            ..Default::default()
        };
        service.commit_issue(&mut bus.client, &mut dev);
        assert_eq!(dev.calls.len(), 1);
        assert!(service.queue.iter().any(|ev| ev.id == EV_LOW_POWER_ABORTED));
        if target == T_HIBERNATE_MANUAL {
            assert_eq!(
                get_field(&mut bus.client, StateKey::PowerManager, F_HIBERNATE_STATUS).as_deref(),
                Some("failed")
            );
        }
    }
}
#[test]
fn operational_power_events_reach_the_logger_without_debug_poll_noise() {
    struct Capture(
        std::sync::Mutex<Vec<String>>,
        std::sync::OnceLock<std::thread::ThreadId>,
    );
    static CAPTURE: Capture = Capture(
        std::sync::Mutex::new(Vec::new()),
        std::sync::OnceLock::new(),
    );
    impl log::Log for Capture {
        fn enabled(&self, _: &log::Metadata<'_>) -> bool {
            true
        }
        fn log(&self, record: &log::Record<'_>) {
            if self.1.get() == Some(&std::thread::current().id()) {
                self.0
                    .lock()
                    .unwrap()
                    .push(format!("{} {}", record.level(), record.args()));
            }
        }
        fn flush(&self) {}
    }
    CAPTURE.1.set(std::thread::current().id()).unwrap();
    log::set_logger(&CAPTURE).unwrap();
    log::set_max_level(log::LevelFilter::Info);
    let mut bus = Bus::new();
    bus.safe();
    let mut dev = Device::default();
    let mut service = issuing(T_REBOOT);
    service.commit_issue(&mut bus.client, &mut dev);
    service.log_debug("no transition running/poll");
    service.abort_low_power(&mut bus.client, "vehicle left stand-by");
    let text = CAPTURE.0.lock().unwrap().join("\n");
    assert!(text.contains("INFO issue:reboot"), "{text}");
    assert!(
        text.contains("WARN abort low power: vehicle left stand-by"),
        "{text}"
    );
    assert!(
        !text.contains("no transition"),
        "routine polling must stay DEBUG"
    );
}

fn motion_reply(
    bus: &Bus,
    reply: &'static [u8],
    changed: Option<(StateKey, &'static str, &'static str)>,
) -> std::thread::JoinHandle<()> {
    let path = bus._root.path().join("broker.sock");
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        let mut client = Client::connect(&path).unwrap();
        client.set_io_timeout(Duration::from_secs(3));
        client.rpc_register("motion.prepare-hibernation").unwrap();
        ready_tx.send(()).unwrap();
        let scootie_bus::client::Inbound::Invoke(call) = client.read().unwrap() else {
            panic!("expected motion RPC")
        };
        assert_eq!(call.payload, br#"{"profile":"armed-hibernation"}"#);
        if let Some((key, field, value)) = changed {
            client
                .state_push(key, &[(field.into(), Val::Text(value.into()))])
                .unwrap();
        }
        client.rpc_reply(call.call_id, reply, "").unwrap();
    });
    ready_rx.recv().unwrap();
    thread
}
#[test]
fn every_sleep_target_requires_fresh_positive_hardware_readiness() {
    for target in [
        T_SUSPEND,
        T_HIBERNATE,
        T_HIBERNATE_MANUAL,
        T_HIBERNATE_TIMER,
        T_HIBERNATE_FOR,
    ] {
        let mut bus = Bus::new();
        bus.safe();
        bus.state(StateKey::Settings, &[("alarm.enabled", "true")]);
        // A cached status from an earlier attempt is deliberately useless.
        bus.state(StateKey::Motion, &[("profile", "armed-hibernation")]);
        let mut service = issuing(target);
        let mut dev = Device::default();
        service.commit_issue(&mut bus.client, &mut dev);
        assert!(
            dev.calls.is_empty(),
            "{target} bypassed missing motion owner"
        );
        let handler = motion_reply(
            &bus,
            br#"{"programmed":true,"profile":"armed-hibernation"}"#,
            None,
        );
        service.commit_issue(&mut bus.client, &mut dev);
        handler.join().unwrap();
        assert_eq!(dev.calls.len(), 1, "{target} ignored hardware confirmation");
    }
}
#[test]
fn false_wrong_profile_and_malformed_wake_replies_never_allow_sleep() {
    for reply in [
        br#"{"programmed":false,"profile":"armed-hibernation"}"#.as_slice(),
        br#"{"programmed":true,"profile":"armed-awake"}"#.as_slice(),
        br#"{"programmed":"true","profile":"armed-hibernation"}"#.as_slice(),
        br#"{"garbage":{"programmed":true},"profile":"armed-hibernation"}"#.as_slice(),
        br#"not JSON "programmed":true"#.as_slice(),
    ] {
        let mut bus = Bus::new();
        bus.safe();
        bus.state(StateKey::Settings, &[("alarm.enabled", "true")]);
        let handler = motion_reply(&bus, reply, None);
        let mut service = issuing(T_SUSPEND);
        let mut dev = Device::default();
        service.commit_issue(&mut bus.client, &mut dev);
        handler.join().unwrap();
        assert!(dev.calls.is_empty(), "accepted {reply:?}");
    }
}
#[test]
fn conditions_are_rechecked_after_the_wake_profile_rpc() {
    for changed in [
        (StateKey::Vehicle, F_STATE, VEHICLE_READY),
        (StateKey::Battery1, "power-confirmed-off", "false"),
    ] {
        let mut bus = Bus::new();
        bus.safe();
        bus.state(StateKey::Settings, &[("alarm.enabled", "true")]);
        let handler = motion_reply(
            &bus,
            br#"{"programmed":true,"profile":"armed-hibernation"}"#,
            Some(changed),
        );
        let mut service = issuing(T_SUSPEND);
        let mut dev = Device::default();
        service.commit_issue(&mut bus.client, &mut dev);
        handler.join().unwrap();
        assert!(dev.calls.is_empty(), "RPC delay hid {changed:?}");
    }
}
#[test]
fn disabled_motion_and_reboot_do_not_require_a_motion_owner() {
    for target in [T_SUSPEND, T_REBOOT] {
        let mut bus = Bus::new();
        bus.safe();
        bus.state(
            StateKey::Settings,
            &[("alarm.enabled", "true"), ("alarm.trigger.motion", "false")],
        );
        let mut service = issuing(target);
        let mut dev = Device::default();
        service.commit_issue(&mut bus.client, &mut dev);
        assert_eq!(dev.calls.len(), 1);
    }
}
#[test]
fn modem_commands_retry_after_outage_and_latest_desired_state_wins() {
    let (_root, mut silent, _peer) = unresponsive_bus();
    let mut service = issuing(T_SUSPEND);
    service.disable_modem(&mut silent);
    assert_eq!(service.transition.modem_command_pending, Some(false));
    let mut bus = Bus::new();
    bus.safe();
    let mut dev = Device::default();
    service.pump(&mut bus.client, &mut dev);
    assert_eq!(
        bus.client.queue_receive(Q_MODEM, 1).unwrap(),
        Some(b"disable".to_vec())
    );
    assert_eq!(service.transition.modem_command_pending, None);
    service.enable_modem(&mut silent);
    assert_eq!(service.transition.modem_command_pending, Some(true));
    service.pump(&mut bus.client, &mut dev);
    assert_eq!(
        bus.client.queue_receive(Q_MODEM, 1).unwrap(),
        Some(b"enable".to_vec())
    );
    assert_eq!(service.transition.modem_command_pending, None);
    service.disable_modem(&mut silent);
    service.enable_modem(&mut silent);
    service.pump(&mut bus.client, &mut dev);
    assert_eq!(
        bus.client.queue_receive(Q_MODEM, 1).unwrap(),
        Some(b"enable".to_vec())
    );
    assert_eq!(bus.client.queue_receive(Q_MODEM, 1).unwrap(), None);
}

#[test]
fn c1_cold_boot_power_confirmed_off_and_present_false_arm_pre_suspend() {
    // Scenario A: cold boot where state="unknown", present="false",
    // power-confirmed-off="false", then later power-confirmed-off becomes "true"
    // without battery:N.state changing.
    let mut bus = Bus::new();
    bus.state(StateKey::Settings, &[("alarm.enabled", "false")]);
    bus.state(StateKey::Vehicle, &[(F_STATE, VEHICLE_STANDBY)]);
    for key in [StateKey::Battery0, StateKey::Battery1] {
        bus.state(
            key,
            &[
                (F_STATE, "unknown"),
                (F_PRESENT, "false"),
                (F_POWER_CONFIRMED_OFF, "false"),
            ],
        );
    }
    let mut dev = Device::default();
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus.client, &mut dev).unwrap();
    assert_eq!(svc.state(), S_RUNNING, "unconfirmed-off must stay running");

    for key in [StateKey::Battery0, StateKey::Battery1] {
        bus.state(key, &[(F_POWER_CONFIRMED_OFF, "true")]);
    }
    svc.pump(&mut bus.client, &mut dev);
    svc.advance_to(1_000, &mut bus.client, &mut dev);
    assert_eq!(
        svc.state(),
        S_PRE_SUSPEND,
        "power-confirmed-off=true must trigger S_PRE_SUSPEND without state changing"
    );

    // Scenario B: pack removed (present true->false) while state stays "idle".
    let mut bus2 = Bus::new();
    bus2.state(StateKey::Settings, &[("alarm.enabled", "false")]);
    bus2.state(StateKey::Vehicle, &[(F_STATE, VEHICLE_STANDBY)]);
    bus2.state(
        StateKey::Battery0,
        &[
            (F_STATE, "idle"),
            (F_PRESENT, "true"),
            (F_POWER_CONFIRMED_OFF, "true"),
        ],
    );
    bus2.state(
        StateKey::Battery1,
        &[
            (F_STATE, "idle"),
            (F_PRESENT, "false"),
            (F_POWER_CONFIRMED_OFF, "true"),
        ],
    );
    let mut svc2 = Service::new(ServiceConfig::default());
    svc2.start(&mut bus2.client, &mut dev).unwrap();
    assert_eq!(svc2.state(), S_RUNNING);

    bus2.state(StateKey::Battery0, &[(F_PRESENT, "false")]);
    svc2.pump(&mut bus2.client, &mut dev);
    svc2.advance_to(1_000, &mut bus2.client, &mut dev);
    assert_eq!(
        svc2.state(),
        S_PRE_SUSPEND,
        "present=false must trigger S_PRE_SUSPEND without state changing"
    );
}

#[test]
fn c1_remote_grace_deadline_and_disconnect_trigger_pre_suspend() {
    let mut bus = Bus::new();
    bus.safe();
    bus.state(StateKey::Settings, &[(S_SUSPEND_WHEN_ONLINE, "false")]);
    bus.state(StateKey::RemoteAccess, &[("cloud", "connected")]);
    let mut dev = Device::default();
    let cfg = ServiceConfig {
        remote_access_grace_ms: 5_000,
        ..ServiceConfig::default()
    };
    let mut svc = Service::new(cfg);
    svc.start(&mut bus.client, &mut dev).unwrap();
    assert_eq!(svc.state(), S_RUNNING);
    assert_eq!(
        svc.next_deadline(),
        Some(5_000),
        "remote_grace_until must be exposed in next_deadline when suspend-when-online=false"
    );

    // Grace passes while still connected -> stays running.
    svc.pump(&mut bus.client, &mut dev);
    svc.advance_to(5_000, &mut bus.client, &mut dev);
    assert_eq!(svc.state(), S_RUNNING);

    // Remote access drops -> immediately re-evaluates and enters S_PRE_SUSPEND.
    bus.state(StateKey::RemoteAccess, &[("cloud", "disconnected")]);
    svc.pump(&mut bus.client, &mut dev);
    svc.advance_to(5_100, &mut bus.client, &mut dev);
    assert_eq!(svc.state(), S_PRE_SUSPEND);

    // Also verify grace expiry alone triggers when offline from the start.
    let mut bus2 = Bus::new();
    bus2.safe();
    bus2.state(StateKey::Settings, &[(S_SUSPEND_WHEN_ONLINE, "false")]);
    let mut svc2 = Service::new(ServiceConfig {
        remote_access_grace_ms: 5_000,
        ..ServiceConfig::default()
    });
    svc2.start(&mut bus2.client, &mut dev).unwrap();
    assert_eq!(svc2.state(), S_RUNNING);
    svc2.advance_to(4_999, &mut bus2.client, &mut dev);
    assert_eq!(svc2.state(), S_RUNNING);
    svc2.advance_to(5_000, &mut bus2.client, &mut dev);
    assert_eq!(svc2.state(), S_PRE_SUSPEND);
}

#[test]
fn c2_transient_suspend_abort_keeps_default_target_and_retries_after_backoff() {
    let mut bus = Bus::new();
    bus.safe();
    let mut dev = Device {
        fail: true,
        ..Default::default()
    };
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus.client, &mut dev).unwrap();
    assert_eq!(svc.state(), S_PRE_SUSPEND);

    // Advance through pre-suspend (60s) + suspend-imminent (5s) -> quiesce wait.
    svc.advance_to(60_000, &mut bus.client, &mut dev);
    svc.advance_to(65_000, &mut bus.client, &mut dev);
    assert_eq!(svc.state(), S_ISSUING_LOW_POWER);
    bus.state(
        StateKey::PowerManager,
        &[(F_POWER_STATE_SENT, "suspending")],
    );
    svc.pump(&mut bus.client, &mut dev);
    svc.advance_to(65_000, &mut bus.client, &mut dev);
    // 200 ms margin elapses -> dev.power(Suspend) returns Err (-EBUSY).
    svc.advance_to(65_200, &mut bus.client, &mut dev);
    assert_eq!(dev.calls, vec![PowerCmd::Suspend]);
    assert_eq!(
        svc.state(),
        S_RUNNING,
        "failed suspend must return to running"
    );
    assert_eq!(
        svc.target(),
        T_SUSPEND,
        "transient abort must not permanently pin target=run"
    );

    // Inside 10 s backoff: does not hot-loop.
    svc.advance_to(75_199, &mut bus.client, &mut dev);
    assert_eq!(svc.state(), S_RUNNING);
    assert_eq!(dev.calls.len(), 1);

    // Backoff expires at 65_200 + 10_000 = 75_200 -> re-arms S_PRE_SUSPEND!
    dev.fail = false;
    svc.advance_to(75_200, &mut bus.client, &mut dev);
    assert_eq!(svc.state(), S_PRE_SUSPEND);

    // Second attempt succeeds cleanly!
    svc.advance_to(135_200, &mut bus.client, &mut dev);
    svc.advance_to(140_200, &mut bus.client, &mut dev);
    bus.state(
        StateKey::PowerManager,
        &[(F_POWER_STATE_SENT, "suspending")],
    );
    svc.pump(&mut bus.client, &mut dev);
    svc.advance_to(140_200, &mut bus.client, &mut dev);
    svc.advance_to(140_400, &mut bus.client, &mut dev);
    assert_eq!(dev.calls, vec![PowerCmd::Suspend, PowerCmd::Suspend]);
    assert_eq!(svc.wakeup_seq(), 1);
}

#[test]
fn c3_wakeup_seq_increments_and_persists_across_immediate_re_suspend_state() {
    let mut bus = Bus::new();
    bus.safe();
    let mut dev = Device::default();
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus.client, &mut dev).unwrap();
    svc.advance_to(60_000, &mut bus.client, &mut dev);
    svc.advance_to(65_000, &mut bus.client, &mut dev);
    bus.state(
        StateKey::PowerManager,
        &[(F_POWER_STATE_SENT, "suspending")],
    );
    svc.pump(&mut bus.client, &mut dev);
    svc.advance_to(65_000, &mut bus.client, &mut dev);
    svc.advance_to(65_200, &mut bus.client, &mut dev);

    // Device returned RTC irq 45 -> state immediately jumped to suspending-imminent,
    // yet wakeup-seq MUST be "1" and never overwritten.
    assert_eq!(
        get_field(&mut bus.client, StateKey::PowerManager, F_STATE).as_deref(),
        Some("suspending-imminent")
    );
    assert_eq!(
        get_field(&mut bus.client, StateKey::PowerManager, F_WAKEUP_SEQ).as_deref(),
        Some("1")
    );
}

#[test]
fn c4_hibernate_publishes_state_and_waits_for_quiesce_ack_or_timeout() {
    // Part 1: hibernate-for does NOT publish hibernating-for while awaiting wake-timer ACK,
    // then publishes hibernating-for and waits for quiesce ACK before poweroff.
    let mut bus = Bus::new();
    bus.safe();
    bus.state(StateKey::Settings, &[(S_DEFAULT_STATE, "run")]);
    let mut dev = Device::default();
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus.client, &mut dev).unwrap();
    bus.client
        .queue_send(Q_POWER, b"hibernate-for:300")
        .unwrap();
    svc.pump(&mut bus.client, &mut dev);
    svc.advance_to(0, &mut bus.client, &mut dev);
    svc.advance_to(5_000, &mut bus.client, &mut dev);
    assert_eq!(svc.state(), S_ISSUING_LOW_POWER);
    assert_eq!(
        get_field(&mut bus.client, StateKey::PowerManager, F_STATE).as_deref(),
        Some("hibernating-for-imminent"),
        "must NOT publish hibernating-for before wake-timer ACK"
    );
    assert!(dev.calls.is_empty());

    // Wake timer ACK arrives -> now publishes hibernating-for and clears power-state-sent.
    bus.state(
        StateKey::PowerManager,
        &[
            (F_WAKE_TIMER_ARMED, "true"),
            (F_WAKE_TIMER_ACK_SECONDS, "300"),
        ],
    );
    svc.pump(&mut bus.client, &mut dev);
    svc.advance_to(6_000, &mut bus.client, &mut dev);
    assert_eq!(
        get_field(&mut bus.client, StateKey::PowerManager, F_STATE).as_deref(),
        Some("hibernating-for")
    );
    assert_eq!(
        get_field(&mut bus.client, StateKey::PowerManager, F_POWER_STATE_SENT).as_deref(),
        Some("")
    );
    assert!(
        dev.calls.is_empty(),
        "poweroff must wait for bluetooth quiesce ACK"
    );

    // Bluetooth ACKs power-state-sent -> poweroff runs!
    bus.state(
        StateKey::PowerManager,
        &[(F_POWER_STATE_SENT, "hibernating-for")],
    );
    svc.pump(&mut bus.client, &mut dev);
    svc.advance_to(6_100, &mut bus.client, &mut dev);
    assert_eq!(dev.calls, vec![PowerCmd::PowerOff]);

    // Part 2: missing bluetooth daemon -> 3 s timeout still proceeds with warning.
    let mut bus2 = Bus::new();
    bus2.safe();
    bus2.state(StateKey::Settings, &[(S_DEFAULT_STATE, "run")]);
    let mut dev2 = Device::default();
    let mut svc2 = Service::new(ServiceConfig::default());
    svc2.start(&mut bus2.client, &mut dev2).unwrap();
    bus2.client.queue_send(Q_POWER, b"hibernate").unwrap();
    svc2.pump(&mut bus2.client, &mut dev2);
    svc2.advance_to(0, &mut bus2.client, &mut dev2);
    svc2.advance_to(5_000, &mut bus2.client, &mut dev2);
    assert_eq!(
        get_field(&mut bus2.client, StateKey::PowerManager, F_STATE).as_deref(),
        Some("hibernating-manual")
    );
    svc2.advance_to(7_999, &mut bus2.client, &mut dev2);
    assert!(
        dev2.calls.is_empty(),
        "must wait full 3 s before timeout fallback"
    );
    svc2.advance_to(8_000, &mut bus2.client, &mut dev2);
    assert_eq!(dev2.calls, vec![PowerCmd::PowerOff]);
    assert!(
        svc2.journal()
            .iter()
            .any(|l| l.contains("hibernate quiesce ACK timeout")),
        "expected timeout warning in journal: {:?}",
        svc2.journal()
    );
}

#[test]
fn c5_suspend_programs_earliest_rtc_wakealarm_from_idle_timer_and_cron() {
    let mut bus = Bus::new();
    bus.safe();
    let mut dev = Device::default();
    let mut svc = issuing(T_SUSPEND);
    svc.sched = Scheduler::new_in(svc.cfg.wake_timer_max_seconds, TimeZone::Utc);
    let wall_base = 1_767_225_600_000i64 + 21 * 3_600_000; // 21:00:00Z
    svc.set_wall(wall_base);
    svc.timer.set_value(7_200, 0); // 2h idle timer -> 23:00:00Z
    svc.timer.reset(true, 0);
    svc.sched.start(wall_base, 0);
    svc.sched.set_cron("0 22 * * *", wall_base); // 22:00:00Z (earlier!)
    svc.sched.set_duration_ms(8 * 3_600_000);
    svc.sched.set_enabled(true, wall_base);
    svc.sched.set_clock_valid(true);
    svc.sched.set_time_synced(true, wall_base, 0);

    svc.commit_issue(&mut bus.client, &mut dev);
    assert_eq!(dev.calls, vec![PowerCmd::Suspend]);
    assert_eq!(dev.wakealarms, vec![Some(3_600)]);

    // With cron disabled, idle timer (2h = 7200s) wins.
    dev.wakealarms.clear();
    svc.sched.set_enabled(false, wall_base);
    svc.commit_issue(&mut bus.client, &mut dev);
    assert_eq!(dev.wakealarms, vec![Some(7_200)]);
}

#[test]
fn c6_pre_suspend_timeout_when_guard_becomes_false_returns_to_running() {
    let mut bus = Bus::new();
    bus.safe();
    let mut dev = Device::default();
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus.client, &mut dev).unwrap();
    assert_eq!(svc.state(), S_PRE_SUSPEND);

    // Proof drops while in S_PRE_SUSPEND (e.g. NFC reinit) without battery state changing.
    bus.state(StateKey::Battery0, &[(F_POWER_CONFIRMED_OFF, "false")]);
    svc.advance_to(60_000, &mut bus.client, &mut dev);
    assert_eq!(
        svc.state(),
        S_RUNNING,
        "pre-suspend timeout must fall back to S_RUNNING instead of wedging"
    );
    assert_eq!(
        get_field(&mut bus.client, StateKey::PowerManager, F_STATE).as_deref(),
        Some("running")
    );
}

#[test]
fn c7_modem_wait_timeout_proceeds_without_ping_pong_and_re_disables_restarted_modem() {
    let mut bus = Bus::new();
    bus.safe();
    bus.client
        .set_add(SET_POWER_INHIBITS, INHIBIT_MODEM)
        .unwrap();
    let mut dev = Device::default();
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus.client, &mut dev).unwrap();
    assert_eq!(svc.state(), S_PRE_SUSPEND);

    svc.advance_to(60_000, &mut bus.client, &mut dev);
    svc.advance_to(65_000, &mut bus.client, &mut dev);
    assert_eq!(svc.state(), S_WAITING_INHIBITORS);
    assert_eq!(
        bus.client.queue_receive(Q_MODEM, 1).unwrap(),
        Some(b"disable".to_vec())
    );

    // 15 s inhibitor wait expires while scootie-modem is STILL held.
    svc.advance_to(80_000, &mut bus.client, &mut dev);
    assert_eq!(svc.state(), S_ISSUING_LOW_POWER);
    bus.state(
        StateKey::PowerManager,
        &[(F_POWER_STATE_SENT, "suspending")],
    );
    svc.pump(&mut bus.client, &mut dev);
    svc.advance_to(80_000, &mut bus.client, &mut dev);
    svc.advance_to(80_200, &mut bus.client, &mut dev);
    assert_eq!(
        dev.calls,
        vec![PowerCmd::Suspend],
        "commit_issue must ignore retained scootie-modem after 15 s wait timeout"
    );

    // Now verify another late blocker is still rejected even after modem wait timeout.
    let mut bus2 = Bus::new();
    bus2.safe();
    bus2.client
        .set_add(SET_POWER_INHIBITS, INHIBIT_MODEM)
        .unwrap();
    let mut dev2 = Device::default();
    let mut svc2 = Service::new(ServiceConfig::default());
    svc2.start(&mut bus2.client, &mut dev2).unwrap();
    svc2.advance_to(60_000, &mut bus2.client, &mut dev2);
    svc2.advance_to(65_000, &mut bus2.client, &mut dev2);
    assert_eq!(svc2.state(), S_WAITING_INHIBITORS);
    let _ = bus2.client.queue_receive(Q_MODEM, 1).unwrap();

    // Modem disappears and re-appears (simulating scootie-modem restart) while modem_disabled=true.
    bus2.client
        .set_remove(SET_POWER_INHIBITS, INHIBIT_MODEM)
        .unwrap();
    bus2.client
        .set_add(SET_POWER_INHIBITS, "installer")
        .unwrap();
    svc2.pump(&mut bus2.client, &mut dev2);
    bus2.client
        .set_add(SET_POWER_INHIBITS, INHIBIT_MODEM)
        .unwrap();
    svc2.pump(&mut bus2.client, &mut dev2);
    assert_eq!(
        bus2.client.queue_receive(Q_MODEM, 1).unwrap(),
        Some(b"disable".to_vec()),
        "re-appearing scootie-modem while modem_disabled=true must re-send disable"
    );
}

#[test]
fn h2_stale_wake_timer_ack_is_cleared_and_duration_validated() {
    let mut bus = Bus::new();
    bus.safe();
    bus.state(StateKey::Settings, &[(S_DEFAULT_STATE, "run")]);
    // Stale ACK left from an earlier hibernate-for cycle.
    bus.state(
        StateKey::PowerManager,
        &[
            (F_WAKE_TIMER_ARMED, "true"),
            (F_WAKE_TIMER_ACK_SECONDS, "600"),
        ],
    );
    let mut dev = Device::default();
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus.client, &mut dev).unwrap();
    bus.client
        .queue_send(Q_POWER, b"hibernate-for:300")
        .unwrap();
    svc.pump(&mut bus.client, &mut dev);
    svc.advance_to(0, &mut bus.client, &mut dev);

    // Entering LowPowerImminent cleared both stale fields on the bus.
    assert_eq!(
        get_field(&mut bus.client, StateKey::PowerManager, F_WAKE_TIMER_ARMED).as_deref(),
        Some("")
    );
    assert_eq!(
        get_field(
            &mut bus.client,
            StateKey::PowerManager,
            F_WAKE_TIMER_ACK_SECONDS
        )
        .as_deref(),
        Some("")
    );

    // Mismatched duration ACK must NOT pass validation even with wake-timer-armed=true.
    bus.state(
        StateKey::PowerManager,
        &[
            (F_WAKE_TIMER_ARMED, "true"),
            (F_WAKE_TIMER_ACK_SECONDS, "600"),
        ],
    );
    svc.pump(&mut bus.client, &mut dev);
    svc.advance_to(5_000, &mut bus.client, &mut dev);
    assert!(
        svc.wake_timer.awaiting,
        "mismatched ack_seconds must not validate"
    );

    // Matching duration validates and transitions to hibernate quiesce.
    bus.state(StateKey::PowerManager, &[(F_WAKE_TIMER_ACK_SECONDS, "300")]);
    svc.pump(&mut bus.client, &mut dev);
    svc.advance_to(5_100, &mut bus.client, &mut dev);
    assert!(!svc.wake_timer.awaiting);
    assert!(svc.quiesce.awaiting);
}

#[test]
fn h3_persisted_default_state_run_is_applied_on_boot() {
    let mut bus = Bus::new();
    bus.safe();
    bus.state(StateKey::Settings, &[(S_DEFAULT_STATE, "run")]);
    bus.state(StateKey::Vehicle, &[(F_STATE, VEHICLE_PARKED)]);
    let mut dev = Device::default();
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus.client, &mut dev).unwrap();
    assert_eq!(svc.target(), T_RUN);

    // Locking to stand-by must NOT autosuspend when persisted default-state is run.
    bus.state(StateKey::Vehicle, &[(F_STATE, VEHICLE_STANDBY)]);
    svc.pump(&mut bus.client, &mut dev);
    svc.advance_to(1_000, &mut bus.client, &mut dev);
    assert_eq!(svc.state(), S_RUNNING);
    assert_eq!(svc.target(), T_RUN);
}

#[test]
fn h4_start_cleans_stale_busy_services_from_previous_crash() {
    let mut bus = Bus::new();
    bus.safe();
    bus.state(
        StateKey::PowerManagerBusy,
        &[("crashed-service", "block"), ("live-service", "block")],
    );
    bus.client
        .set_add(SET_POWER_INHIBITS, "live-service")
        .unwrap();
    let mut dev = Device::default();
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus.client, &mut dev).unwrap();

    assert_eq!(
        get_field(
            &mut bus.client,
            StateKey::PowerManagerBusy,
            "crashed-service"
        ),
        None
    );
    assert_eq!(
        get_field(&mut bus.client, StateKey::PowerManagerBusy, "live-service").as_deref(),
        Some("block")
    );
}

#[test]
fn h6_reboot_outranks_suspend_and_hibernate_timer() {
    let mut svc = Service::new(ServiceConfig::default());
    svc.transition.target = T_REBOOT.into();
    assert!(!svc.higher_priority(T_SUSPEND));
    assert!(!svc.higher_priority(T_HIBERNATE_TIMER));
    assert!(svc.higher_priority(T_RUN));
    assert!(svc.higher_priority(T_HIBERNATE));
    assert!(svc.higher_priority(T_HIBERNATE_MANUAL));

    svc.transition.target = T_HIBERNATE_TIMER.into();
    assert!(svc.higher_priority(T_REBOOT));
    assert!(!svc.higher_priority(T_SUSPEND));
}

#[test]
fn h7_dynamic_rtc_irq_and_enable_wakeup_failure_logged() {
    let mut bus = Bus::new();
    bus.safe();
    let mut dev = Device {
        fail_wakeup: true,
        rtc_irq: Some("52".into()),
        ..Default::default()
    };
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus.client, &mut dev).unwrap();
    assert_eq!(svc.cfg.rtc_wakeup_irq, "52");
    assert!(
        svc.journal()
            .iter()
            .any(|l| l.contains("enable wakeup ttymxc0 failed")),
        "expected wakeup failure warning: {:?}",
        svc.journal()
    );
}

#[test]
fn reboot_is_not_blocked_by_modem_inhibitor_but_still_honors_other_blockers() {
    let mut bus = Bus::new();
    bus.safe();
    bus.state(StateKey::Settings, &[(S_DEFAULT_STATE, "run")]);
    bus.client
        .set_add(SET_POWER_INHIBITS, INHIBIT_MODEM)
        .unwrap();
    bus.client
        .set_add(SET_POWER_INHIBITS, "install:mdb")
        .unwrap();
    let mut dev = Device::default();
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus.client, &mut dev).unwrap();

    bus.client.queue_send(Q_POWER, b"reboot").unwrap();
    svc.pump(&mut bus.client, &mut dev);
    svc.advance_to(0, &mut bus.client, &mut dev);
    svc.advance_to(5_000, &mut bus.client, &mut dev);
    // Non-modem blocker (`install:mdb`) still holds reboot.
    assert_eq!(svc.state(), S_WAITING_INHIBITORS);
    assert!(dev.calls.is_empty());

    // Once `install:mdb` releases, reboot must proceed immediately without
    // waiting on `scootie-modem` or sending `scooter:modem disable`.
    bus.client
        .set_remove(SET_POWER_INHIBITS, "install:mdb")
        .unwrap();
    svc.pump(&mut bus.client, &mut dev);
    svc.advance_to(5_000, &mut bus.client, &mut dev);
    assert_eq!(dev.calls, vec![PowerCmd::Reboot]);
    assert_eq!(bus.client.queue_receive(Q_MODEM, 1).unwrap(), None);
}

#[test]
fn ble_and_nrf_rtc_clock_publications_validate_time_sync_in_pm() {
    for (source, expected_log) in [
        ("ble", "clock:validated-ble"),
        ("nrf-rtc", "clock:validated-nrf-rtc"),
    ] {
        let mut bus = Bus::new();
        bus.safe();
        let mut dev = Device::default();
        let mut svc = Service::new(ServiceConfig::default());
        svc.wall_ms = 1_750_000_000_000;
        svc.clock_sync.floor = Some(1_704_067_200_000);
        svc.clock_sync.sources = ClockSources::injected(
            bus._root.path().to_path_buf(),
            || Some(60_000),
            || None, // NTP offline
        );
        svc.start(&mut bus.client, &mut dev).unwrap();
        svc.pump(&mut bus.client, &mut dev);
        assert!(
            !svc.clock_sync.time_synced,
            "unsynced before clock publish ({source})"
        );

        bus.state(
            StateKey::Clock,
            &[(F_SOURCE, source), (F_SYNCED_AT, "2025-06-15T12:00:00Z")],
        );
        svc.pump(&mut bus.client, &mut dev);
        assert!(
            svc.clock_sync.time_synced,
            "PM must accept {source} clock evidence"
        );
        assert!(
            svc.journal().iter().any(|l| l == expected_log),
            "expected {expected_log} in {:?}",
            svc.journal()
        );
    }
}

#[test]
fn commit_issue_uses_fresh_broker_reads_before_suspend_and_poweroff() {
    use scootie_bus::broker::Hash;
    use scootie_bus::{BusError, MirrorMeta, QueueBus, RpcBus, SetBus, StateBus, StatusBus};

    struct FreshSpyBus {
        inner: Client,
        fresh_states: Vec<StateKey>,
        fresh_sets: Vec<String>,
        cached_states: Vec<StateKey>,
        cached_sets: Vec<String>,
    }

    impl FreshSpyBus {
        fn new(inner: Client) -> Self {
            Self {
                inner,
                fresh_states: Vec::new(),
                fresh_sets: Vec::new(),
                cached_states: Vec::new(),
                cached_sets: Vec::new(),
            }
        }
    }

    impl StateBus for FreshSpyBus {
        fn state_get(&mut self, key: StateKey) -> Result<Hash, BusError> {
            self.cached_states.push(key);
            self.inner.state_get(key)
        }
        fn state_get_fresh(&mut self, key: StateKey) -> Result<Hash, BusError> {
            self.fresh_states.push(key);
            self.inner.state_get(key)
        }
        fn state_push(
            &mut self,
            key: StateKey,
            fields: &[(String, Val)],
        ) -> Result<Vec<String>, BusError> {
            self.inner.state_push(key, fields)
        }
    }

    impl QueueBus for FreshSpyBus {
        fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), BusError> {
            self.inner.queue_send(queue, payload)
        }
        fn queue_receive(
            &mut self,
            queue: &str,
            deadline_ms: u64,
        ) -> Result<Option<Vec<u8>>, BusError> {
            self.inner.queue_receive(queue, deadline_ms)
        }
        fn queue_try_receive(&mut self, queue: &str) -> Result<Option<Vec<u8>>, BusError> {
            self.inner.queue_try_receive(queue)
        }
    }

    impl SetBus for FreshSpyBus {
        fn set_add(&mut self, set: &str, member: &str) -> Result<bool, BusError> {
            self.inner.set_add(set, member)
        }
        fn set_remove(&mut self, set: &str, member: &str) -> Result<bool, BusError> {
            self.inner.set_remove(set, member)
        }
        fn set_has(&mut self, set: &str, member: &str) -> Result<bool, BusError> {
            self.inner.set_has(set, member)
        }
        fn set_all(&mut self, set: &str) -> Result<Vec<String>, BusError> {
            self.cached_sets.push(set.to_string());
            self.inner.set_all(set)
        }
        fn set_all_fresh(&mut self, set: &str) -> Result<Vec<String>, BusError> {
            self.fresh_sets.push(set.to_string());
            self.inner.set_all(set)
        }
    }

    impl RpcBus for FreshSpyBus {
        fn rpc_call(
            &mut self,
            method: &str,
            payload: &[u8],
            deadline_ms: u64,
        ) -> Result<Vec<u8>, BusError> {
            self.inner.rpc_call(method, payload, deadline_ms)
        }
    }

    impl StatusBus for FreshSpyBus {
        fn status(&mut self) -> Result<(bool, u32), BusError> {
            self.inner.status()
        }
    }

    impl MirrorMeta for FreshSpyBus {}

    // 1. Suspend boundary: Settings, power:inhibits, Vehicle, Battery0, Battery1 must all use fresh reads.
    let mut bus = Bus::new();
    bus.safe();
    let mut spy = FreshSpyBus::new(bus.client);
    let mut dev = Device::default();
    let mut svc = issuing(T_SUSPEND);
    svc.commit_issue(&mut spy, &mut dev);
    assert_eq!(dev.calls, vec![PowerCmd::Suspend]);
    assert!(spy.fresh_states.contains(&StateKey::Settings));
    assert!(spy.fresh_states.contains(&StateKey::Vehicle));
    assert!(spy.fresh_states.contains(&StateKey::Battery0));
    assert!(spy.fresh_states.contains(&StateKey::Battery1));
    assert_eq!(spy.fresh_sets, vec![SET_POWER_INHIBITS.to_string()]);
    assert!(
        spy.cached_sets.is_empty(),
        "commit_issue must not use cached set_all"
    );

    // 2. Poweroff boundary: Settings, power:inhibits, and Vehicle must use fresh reads.
    let mut bus2 = Bus::new();
    bus2.safe();
    let mut spy2 = FreshSpyBus::new(bus2.client);
    let mut dev2 = Device::default();
    let mut svc2 = issuing(T_HIBERNATE);
    svc2.commit_issue(&mut spy2, &mut dev2);
    assert_eq!(dev2.calls, vec![PowerCmd::PowerOff]);
    assert!(spy2.fresh_states.contains(&StateKey::Settings));
    assert!(spy2.fresh_states.contains(&StateKey::Vehicle));
    assert_eq!(spy2.fresh_sets, vec![SET_POWER_INHIBITS.to_string()]);
    assert!(
        spy2.cached_states.is_empty(),
        "poweroff commit_issue must not use cached state_get"
    );
    assert!(
        spy2.cached_sets.is_empty(),
        "poweroff commit_issue must not use cached set_all"
    );
}

#[test]
fn scheduled_hibernate_fires_when_standby_was_seeded_before_start() {
    let mut bus = Bus::new();
    bus.state(StateKey::Vehicle, &[(F_STATE, VEHICLE_STANDBY)]);
    // Active battery blocks suspend so pm stays running in stand-by.
    bus.state(
        StateKey::Battery0,
        &[
            (F_STATE, "active"),
            (F_PRESENT, "true"),
            ("power-confirmed-off", "false"),
        ],
    );
    bus.state(
        StateKey::Settings,
        &[
            ("alarm.enabled", "false"),
            (S_SCHEDULED_ENABLED, "true"),
            (S_SCHEDULED_CRON, "0 22 * * *"),
            (S_SCHEDULED_DURATION, "8h30m"),
        ],
    );
    let wall_base = 1_767_225_600_000i64 + 21 * 3_600_000; // 21:00:00Z
    bus.state(
        StateKey::Clock,
        &[(F_SOURCE, "nrf-rtc"), (F_SYNCED_AT, "2026-01-01T21:00:00Z")],
    );

    let boot_ms = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let boot_ref = Arc::clone(&boot_ms);
    let mut svc = Service::new(ServiceConfig {
        cron_tz: TimeZone::Utc,
        ..ServiceConfig::default()
    });
    svc.set_wall(wall_base);
    svc.set_clock_sources(ClockSources::injected(
        PathBuf::from("/nonexistent"),
        move || Some(boot_ref.load(std::sync::atomic::Ordering::SeqCst)),
        || None,
    ));

    let mut dev = Device::default();
    svc.start(&mut bus.client, &mut dev).unwrap();
    svc.pump(&mut bus.client, &mut dev);
    assert_eq!(svc.state(), S_RUNNING);

    // Advance to 22:00:00Z without any vehicle-state transition after start.
    boot_ms.store(3_600_000, std::sync::atomic::Ordering::SeqCst);
    svc.pump(&mut bus.client, &mut dev);
    svc.advance_to_wall(3_600_000, wall_base + 3_600_000, &mut bus.client, &mut dev);
    assert_eq!(svc.transition.target, T_HIBERNATE_FOR);
    assert_eq!(svc.wake_timer.hibernate_for_wake_seconds, 8 * 3600 + 1800);
}

#[test]
fn scheduled_hibernate_parses_compound_durations_and_logs_invalid_cron() {
    let mut bus = Bus::new();
    bus.state(
        StateKey::Settings,
        &[
            (S_SCHEDULED_CRON, "*/5 * * * *"),
            (S_SCHEDULED_DURATION, "1.5h"),
        ],
    );
    let mut dev = Device::default();
    let mut svc = Service::new(ServiceConfig::default());
    svc.set_wall(1_767_225_600_000);
    svc.start(&mut bus.client, &mut dev).unwrap();

    assert!(
        svc.journal
            .iter()
            .any(|l| l.contains("scheduled-hibernate cron rejected")),
        "expected warning for <15m cron: {:?}",
        svc.journal
    );

    // Compound durations like "1h0m0s" and "8h30m" parse cleanly.
    bus.state(StateKey::Settings, &[(S_SCHEDULED_DURATION, "1h0m0s")]);
    svc.advance_to(1_000, &mut bus.client, &mut dev);
    assert!(!svc
        .journal
        .iter()
        .any(|l| l.contains("scheduled-hibernate duration rejected")));
}

#[test]
fn clock_guard_reanchors_on_new_trusted_clock_sync() {
    let mut bus = Bus::new();
    bus.state(StateKey::Vehicle, &[(F_STATE, VEHICLE_STANDBY)]);
    bus.state(
        StateKey::Battery0,
        &[
            (F_STATE, "active"),
            (F_PRESENT, "true"),
            ("power-confirmed-off", "false"),
        ],
    );
    bus.state(
        StateKey::Settings,
        &[
            ("alarm.enabled", "false"),
            (S_SCHEDULED_ENABLED, "true"),
            (S_SCHEDULED_CRON, "0 22 * * *"),
            (S_SCHEDULED_DURATION, "8h"),
        ],
    );
    let wall_base = 1_767_225_600_000i64 + 21 * 3_600_000; // 21:00:00Z
                                                           // Start 5 minutes fast via nrf-rtc.
    bus.state(
        StateKey::Clock,
        &[(F_SOURCE, "nrf-rtc"), (F_SYNCED_AT, "2026-01-01T21:05:00Z")],
    );

    let boot_ms = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let boot_ref = Arc::clone(&boot_ms);
    let mut svc = Service::new(ServiceConfig {
        cron_tz: TimeZone::Utc,
        ..ServiceConfig::default()
    });
    svc.set_wall(wall_base + 300_000);
    svc.set_clock_sources(ClockSources::injected(
        PathBuf::from("/nonexistent"),
        move || Some(boot_ref.load(std::sync::atomic::Ordering::SeqCst)),
        || None,
    ));

    let mut dev = Device::default();
    svc.start(&mut bus.client, &mut dev).unwrap();
    svc.pump(&mut bus.client, &mut dev);

    // 10s later, NTP steps wall clock back 5 minutes (> 120s guard slack) with a new synced-at.
    boot_ms.store(10_000, std::sync::atomic::Ordering::SeqCst);
    svc.advance_to_wall(10_000, wall_base + 10_000, &mut bus.client, &mut dev);
    bus.state(
        StateKey::Clock,
        &[(F_SOURCE, "ntp"), (F_SYNCED_AT, "2026-01-01T21:00:10Z")],
    );
    svc.pump(&mut bus.client, &mut dev);
    assert!(svc.journal.iter().any(|l| l == "clock:reanchored-ntp"));

    // At 22:00:00Z, scheduled hibernation must still fire.
    boot_ms.store(3_600_000, std::sync::atomic::Ordering::SeqCst);
    svc.pump(&mut bus.client, &mut dev);
    svc.advance_to_wall(3_600_000, wall_base + 3_600_000, &mut bus.client, &mut dev);
    assert_eq!(svc.transition.target, T_HIBERNATE_FOR);
    assert_eq!(svc.wake_timer.hibernate_for_wake_seconds, 28_800);
}

#[test]
fn hibernate_aborts_before_publishing_hibernating_state_and_commits_after_quiesce() {
    // Part 1: missing motion wake profile aborts before publishing hibernating-manual.
    let mut bus = Bus::new();
    bus.safe();
    bus.state(
        StateKey::Settings,
        &[(S_DEFAULT_STATE, "run"), ("alarm.enabled", "true")],
    );
    let mut dev = Device::default();
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus.client, &mut dev).unwrap();
    bus.client.queue_send(Q_POWER, b"hibernate").unwrap();
    svc.pump(&mut bus.client, &mut dev);
    svc.advance_to(0, &mut bus.client, &mut dev);
    svc.advance_to(5_000, &mut bus.client, &mut dev);
    assert!(
        !svc.published_states()
            .iter()
            .any(|s| s == "hibernating-manual"),
        "must never publish hibernating-manual when pre-quiesce wake profile check fails: {:?}",
        svc.published_states()
    );
    assert_eq!(svc.state(), S_RUNNING);
    assert!(dev.calls.is_empty());

    // Part 2: once hibernating-manual is published (quiesce started), poweroff
    // proceeds on ACK even if a late inhibitor appears during quiesce.
    let mut bus2 = Bus::new();
    bus2.safe();
    bus2.state(StateKey::Settings, &[(S_DEFAULT_STATE, "run")]);
    let mut dev2 = Device::default();
    let mut svc2 = Service::new(ServiceConfig::default());
    svc2.start(&mut bus2.client, &mut dev2).unwrap();
    bus2.client.queue_send(Q_POWER, b"hibernate").unwrap();
    svc2.pump(&mut bus2.client, &mut dev2);
    svc2.advance_to(0, &mut bus2.client, &mut dev2);
    svc2.advance_to(5_000, &mut bus2.client, &mut dev2);
    assert_eq!(
        get_field(&mut bus2.client, StateKey::PowerManager, F_STATE).as_deref(),
        Some("hibernating-manual")
    );
    bus2.client
        .set_add(SET_POWER_INHIBITS, "late-blocker")
        .unwrap();
    bus2.state(
        StateKey::PowerManager,
        &[(F_POWER_STATE_SENT, "hibernating-manual")],
    );
    svc2.pump(&mut bus2.client, &mut dev2);
    svc2.advance_to(5_100, &mut bus2.client, &mut dev2);
    assert_eq!(
        dev2.calls,
        vec![PowerCmd::PowerOff],
        "must commit poweroff once quiesce is armed"
    );
}

#[test]
fn automatic_last_ditch_bypasses_alarm_motion_hold_and_cancels_on_battery_recovery() {
    // Part 1: automatic last-ditch bypasses block-except-last-ditch & missing motion RPC.
    let mut bus = Bus::new();
    bus.safe();
    bus.state(
        StateKey::Settings,
        &[(S_DEFAULT_STATE, "run"), ("alarm.enabled", "true")],
    );
    bus.state(StateKey::AuxBattery, &[(F_VOLTAGE, "11000")]);
    bus.client
        .set_add(
            SET_POWER_INHIBITS,
            "scootie-alarm-motion:block-except-last-ditch",
        )
        .unwrap();
    let mut dev = Device::default();
    let mut svc = Service::new(ServiceConfig {
        last_ditch_boot_grace_ms: 1_000,
        ..ServiceConfig::default()
    });
    svc.start(&mut bus.client, &mut dev).unwrap();
    svc.advance_to(2_000, &mut bus.client, &mut dev);
    assert_eq!(svc.state(), S_LOW_POWER_IMMINENT);
    assert!(svc.battery_guard.automatic_last_ditch);

    svc.advance_to(7_000, &mut bus.client, &mut dev);
    assert_eq!(svc.state(), S_ISSUING_LOW_POWER);
    assert_eq!(
        get_field(&mut bus.client, StateKey::PowerManager, F_STATE).as_deref(),
        Some("hibernating")
    );
    bus.state(
        StateKey::PowerManager,
        &[(F_POWER_STATE_SENT, "hibernating")],
    );
    svc.pump(&mut bus.client, &mut dev);
    svc.advance_to(7_100, &mut bus.client, &mut dev);
    assert_eq!(dev.calls, vec![PowerCmd::PowerOff]);

    // Part 2: inserting a main battery during S_WAITING_INHIBITORS cancels last-ditch.
    let mut bus2 = Bus::new();
    bus2.safe();
    bus2.state(StateKey::Settings, &[(S_DEFAULT_STATE, "run")]);
    bus2.state(StateKey::AuxBattery, &[(F_VOLTAGE, "11000")]);
    bus2.client
        .set_add(SET_POWER_INHIBITS, INHIBIT_MODEM)
        .unwrap();
    let mut dev2 = Device::default();
    let mut svc2 = Service::new(ServiceConfig {
        last_ditch_boot_grace_ms: 1_000,
        ..ServiceConfig::default()
    });
    svc2.start(&mut bus2.client, &mut dev2).unwrap();
    svc2.advance_to(2_000, &mut bus2.client, &mut dev2);
    svc2.advance_to(7_000, &mut bus2.client, &mut dev2);
    assert_eq!(svc2.state(), S_WAITING_INHIBITORS);
    assert_eq!(
        bus2.client.queue_receive(Q_MODEM, 1).unwrap(),
        Some(b"disable".to_vec())
    );

    bus2.state(
        StateKey::Battery0,
        &[(F_PRESENT, "true"), (F_CHARGE, "80"), (F_STATE, "active")],
    );
    svc2.pump(&mut bus2.client, &mut dev2);
    svc2.advance_to(7_100, &mut bus2.client, &mut dev2);
    assert_eq!(svc2.state(), S_RUNNING);
    assert!(!svc2.battery_guard.automatic_last_ditch);
    assert_eq!(
        bus2.client.queue_receive(Q_MODEM, 1).unwrap(),
        Some(b"enable".to_vec()),
        "cancelling last-ditch must re-enable modem"
    );
}

#[test]
fn stop_skips_modem_reenable_during_poweroff_and_reboot() {
    for target in [T_HIBERNATE, T_HIBERNATE_MANUAL, T_REBOOT] {
        let mut bus = Bus::new();
        bus.safe();
        let mut svc = issuing(target);
        svc.transition.modem_disabled = true;
        svc.stop(&mut bus.client);
        assert_eq!(
            bus.client.queue_receive(Q_MODEM, 1).unwrap(),
            None,
            "stop() must not re-enable modem during {target}"
        );
    }

    let mut bus = Bus::new();
    bus.safe();
    let mut svc = Service::new(ServiceConfig::default());
    svc.transition.modem_disabled = true;
    svc.stop(&mut bus.client);
    assert_eq!(
        bus.client.queue_receive(Q_MODEM, 1).unwrap(),
        Some(b"enable".to_vec())
    );
}

#[test]
fn scheduled_hibernate_evaluates_cron_in_configured_local_timezone_and_sets_next_deadline() {
    let mut bus = Bus::new();
    bus.state(StateKey::Vehicle, &[(F_STATE, VEHICLE_STANDBY)]);
    bus.state(
        StateKey::Battery0,
        &[
            (F_STATE, "active"),
            (F_PRESENT, "true"),
            ("power-confirmed-off", "false"),
        ],
    );
    bus.state(
        StateKey::Settings,
        &[
            ("alarm.enabled", "false"),
            (S_SCHEDULED_ENABLED, "true"),
            (S_SCHEDULED_CRON, "30 10 * * *"),
            (S_SCHEDULED_DURATION, "2h"),
        ],
    );
    // 2026-01-01T09:29:00Z == 10:29:00 CET (UTC+1).
    let wall_base = 1_767_225_600_000i64 + 9 * 3_600_000 + 29 * 60_000;
    bus.state(
        StateKey::Clock,
        &[(F_SOURCE, "ntp"), (F_SYNCED_AT, "2026-01-01T09:29:00Z")],
    );

    let boot_ms = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let boot_ref = Arc::clone(&boot_ms);
    let mut svc = Service::new(ServiceConfig {
        cron_tz: TimeZone::FixedOffsetSecs(3_600),
        ..ServiceConfig::default()
    });
    svc.set_wall(wall_base);
    svc.set_clock_sources(ClockSources::injected(
        PathBuf::from("/nonexistent"),
        move || Some(boot_ref.load(std::sync::atomic::Ordering::SeqCst)),
        || None,
    ));

    let mut dev = Device::default();
    svc.start(&mut bus.client, &mut dev).unwrap();
    svc.pump(&mut bus.client, &mut dev);
    assert_eq!(svc.state(), S_RUNNING);
    // Exact 60 s deadline exposed so the event loop wakes on the minute boundary.
    assert_eq!(svc.next_deadline(), Some(60_000));

    // At 09:30:00Z == 10:30:00 CET, scheduled hibernation fires immediately.
    boot_ms.store(60_000, std::sync::atomic::Ordering::SeqCst);
    svc.advance_to_wall(60_000, wall_base + 60_000, &mut bus.client, &mut dev);
    assert_eq!(svc.transition.target, T_HIBERNATE_FOR);
    assert_eq!(svc.wake_timer.hibernate_for_wake_seconds, 7_200);
}
