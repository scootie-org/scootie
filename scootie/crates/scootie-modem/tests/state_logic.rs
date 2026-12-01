//! Characterization tests for the state logic the modem service already
//! carries. These pin the behaviour this service must preserve;
//! they are not a re-implementation. Hardware seams (`ModemDevice`,
//! `LinkDevice`, `NetProbe`) are faked; `Service`, `SmsManager`, `Assessor`
//! and `Health` are the real types.

mod support;

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use scootie_modem::apn::{ApnManager, Config as ApnConfig, Input as ApnInput, Outcome as ApnOutcome};
use scootie_modem::connectivity::{Classifier, ConnState, Inputs};
use scootie_modem::datausage::{Counter, Sample, BACKSTOP_INTERVAL_MS};
use scootie_modem::device::{BearerProfile, DataSession, LinkDevice, ModemError, NetProbe, SmsProps};
use scootie_modem::health::{
    Health, MAX_RECOVERY_ATTEMPTS, STATE_NORMAL, STATE_RECOVERING, STATE_RECOVERY_FAILED_WAIT,
};
use scootie_modem::link::{Assessor, Layer, Remedy, Snapshot as LinkSnapshot};
use scootie_modem::service::next_probe_interval;
use scootie_modem::sim::{Input as SimInput, Outcome as SimOutcome, SimManager};
use scootie_modem::sms::{parse_send_request, Outcome as SmsOutcome, SendRequest, SmsManager};
use support::{FakeLink, FakeModem, FakeProbe};

// ---------------------------------------------------------------- helpers

fn inputs(modem: &str, sim: &str, reg: &str) -> Inputs {
    Inputs {
        modem_status: modem.into(),
        sim_state: sim.into(),
        registration: reg.into(),
        enabled: true,
        hard_failed: false,
    }
}

/// A link snapshot that passes every local layer.
fn link_healthy() -> LinkSnapshot {
    LinkSnapshot {
        modem_present: true,
        power_state: "on".into(),
        registration: "home".into(),
        packet_service: "attached".into(),
        bearer_known: true,
        bearer_connected: true,
        bearer_connected_known: true,
        bearer_session_known: true,
        bearer_attempts: 0,
        bearer_duration_s: 0,
        carrier_known: true,
        carrier: true,
        default_route_known: true,
        has_default_route: true,
        ..LinkSnapshot::default()
    }
}

fn link_session(attempts: u32, duration: u64) -> LinkSnapshot {
    LinkSnapshot {
        bearer_attempts: attempts,
        bearer_duration_s: duration,
        ..link_healthy()
    }
}

fn temp_path() -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "scootie-modem-state-logic-{}-{}",
        std::process::id(),
        n
    ))
}

fn sample(session: &str, rx: u64, tx: u64, roaming: bool) -> Sample {
    Sample {
        session: session.into(),
        rx_bytes: rx,
        tx_bytes: tx,
        roaming,
    }
}

fn sim_input(lock: &str, enabled: bool) -> SimInput {
    SimInput {
        lock_status: lock.into(),
        lock_status_known: true,
        pin_lock_enabled: enabled,
        pin_lock_known: true,
        unlock_retries: 3,
        configured_pin: "1234".into(),
    }
}

fn apn_input(iccid: &str, cfg: ApnConfig) -> ApnInput {
    ApnInput {
        iccid: iccid.into(),
        desired: cfg,
    }
}

fn apn_config(apn: &str) -> ApnConfig {
    ApnConfig {
        apn: apn.into(),
        ..ApnConfig::default()
    }
}

// ---------------------------------------------------- connectivity

#[test]
fn classifier_starts_unknown_and_commits_first_raw_state() {
    let mut c = Classifier::new();
    assert_eq!(c.committed(), ConnState::Unknown);
    assert_eq!(
        c.classify(&inputs("disconnected", "present", "home"), 0),
        ConnState::Disconnected
    );
    assert!(c.committed() == ConnState::Disconnected);
}

#[test]
fn classifier_connected_needs_sixty_seconds_of_quiet() {
    let mut c = Classifier::new();
    c.classify(&inputs("disconnected", "present", "home"), 0);
    assert_eq!(
        c.classify(&inputs("connected", "present", "home"), 1_000),
        ConnState::Disconnected
    );
    assert_eq!(
        c.classify(&inputs("connected", "present", "home"), 60_999),
        ConnState::Disconnected
    );
    assert_eq!(
        c.classify(&inputs("connected", "present", "home"), 61_000),
        ConnState::Connected
    );
    assert!(c.is_connected());
}

#[test]
fn classifier_drop_from_connected_is_absorbed_for_three_minutes() {
    let mut c = Classifier::new();
    c.classify(&inputs("connected", "present", "home"), 0);
    assert_eq!(
        c.classify(&inputs("disconnected", "present", "home"), 1_000),
        ConnState::Connected
    );
    assert_eq!(
        c.classify(&inputs("disconnected", "present", "home"), 180_999),
        ConnState::Connected
    );
    assert_eq!(
        c.classify(&inputs("disconnected", "present", "home"), 181_000),
        ConnState::Disconnected
    );
}

#[test]
fn classifier_no_sim_and_hard_failure_commit_immediately() {
    let mut c = Classifier::new();
    c.classify(&inputs("disconnected", "present", "home"), 0);
    assert_eq!(
        c.classify(&inputs("disconnected", "missing", "home"), 1),
        ConnState::NoSim
    );
    let mut c = Classifier::new();
    c.classify(&inputs("disconnected", "present", "home"), 0);
    let mut i = inputs("disconnected", "present", "home");
    i.hard_failed = true;
    assert_eq!(c.classify(&i, 1), ConnState::Failed);
}

#[test]
fn classifier_disabled_commits_on_first_sight() {
    let mut c = Classifier::new();
    c.classify(&inputs("connected", "present", "home"), 0);
    let mut off = inputs("off", "present", "home");
    off.enabled = false;
    assert_eq!(c.classify(&off, 1), ConnState::Disabled);
    assert!(!c.is_connected());
}

#[test]
fn classifier_denied_is_debounced_sixty_seconds() {
    let mut c = Classifier::new();
    c.classify(&inputs("disconnected", "present", "home"), 0);
    assert_eq!(
        c.classify(&inputs("disconnected", "present", "denied"), 10),
        ConnState::Disconnected
    );
    assert_eq!(
        c.classify(&inputs("disconnected", "present", "denied"), 60_009),
        ConnState::Disconnected
    );
    assert_eq!(
        c.classify(&inputs("disconnected", "present", "denied"), 60_010),
        ConnState::Denied
    );
}

#[test]
fn classifier_raw_priority_is_disabled_failed_nosim_denied_connected() {
    let mut c = Classifier::new();
    let mut i = inputs("connected", "missing", "denied");
    i.enabled = false;
    assert_eq!(c.classify(&i, 0), ConnState::Disabled);

    let mut c = Classifier::new();
    let mut i = inputs("connected", "missing", "denied");
    i.hard_failed = true;
    assert_eq!(c.classify(&i, 0), ConnState::Failed);

    let mut c = Classifier::new();
    assert_eq!(
        c.classify(&inputs("connected", "missing", "denied"), 0),
        ConnState::NoSim
    );
    let mut c = Classifier::new();
    assert_eq!(
        c.classify(&inputs("connected", "present", "denied"), 0),
        ConnState::Denied
    );
}

#[test]
fn classifier_force_overrides_committed_state() {
    let mut c = Classifier::new();
    c.force(ConnState::Disabled, 5);
    assert_eq!(c.committed(), ConnState::Disabled);
    let mut off = inputs("off", "present", "home");
    off.enabled = false;
    assert_eq!(c.classify(&off, 6), ConnState::Disabled);

    c.force(ConnState::Connected, 7);
    assert!(c.is_connected());
    assert_eq!(c.committed(), ConnState::Connected);
}

#[test]
fn classifier_wire_names_are_the_dashboard_contract() {
    assert_eq!(ConnState::Unknown.wire(), "");
    assert_eq!(ConnState::Connected.wire(), "connected");
    assert_eq!(ConnState::Disconnected.wire(), "disconnected");
    assert_eq!(ConnState::Disabled.wire(), "disabled");
    assert_eq!(ConnState::NoSim.wire(), "no-sim");
    assert_eq!(ConnState::Denied.wire(), "denied");
    assert_eq!(ConnState::Failed.wire(), "failed");
}

// ---------------------------------------------------- link assessor

#[test]
fn assessor_healthy_snapshot_passes_every_layer() {
    let mut a = Assessor::new();
    let r = a.assess(link_healthy());
    assert!(r.healthy);
    assert_eq!(r.remedy, Remedy::None);
    assert_eq!(r.reason, "");
}

#[test]
fn assessor_walks_layers_in_order_and_reports_hardware_first() {
    let mut a = Assessor::new();
    let mut s = link_healthy();
    s.modem_present = false;
    s.sim_lock = "sim-pin".into();
    s.packet_service = "detached".into();
    let r = a.assess(s);
    assert!(!r.healthy);
    assert_eq!(r.failed_layer, Layer::Hardware);
    assert_eq!(r.remedy, Remedy::ModemReset);
    assert!(r.reason.contains("not present"));
}

#[test]
fn assessor_power_off_is_hardware_failure() {
    let mut a = Assessor::new();
    let mut s = link_healthy();
    s.power_state = "off".into();
    let r = a.assess(s);
    assert_eq!(r.failed_layer, Layer::Hardware);
    assert_eq!(r.remedy, Remedy::ModemReset);
    assert!(r.reason.contains("off"));
}

#[test]
fn assessor_pin2_is_not_a_lock() {
    let mut a = Assessor::new();
    let mut s = link_healthy();
    s.sim_lock = "sim-pin2".into();
    assert!(a.assess(s).healthy);

    let mut a = Assessor::new();
    let mut s = link_healthy();
    s.sim_lock = "sim-puk2".into();
    assert!(a.assess(s).healthy);
}

#[test]
fn assessor_sim_pin_is_a_sim_layer_failure_with_no_automatic_remedy() {
    let mut a = Assessor::new();
    let mut s = link_healthy();
    s.sim_lock = "sim-pin".into();
    let r = a.assess(s);
    assert_eq!(r.failed_layer, Layer::Sim);
    assert_eq!(r.remedy, Remedy::None);
    assert!(r.reason.contains("sim-pin"));
}

#[test]
fn assessor_roaming_registration_is_as_healthy_as_home() {
    let mut a = Assessor::new();
    let mut s = link_healthy();
    s.registration = "roaming".into();
    assert!(a.assess(s).healthy);
}

#[test]
fn assessor_denied_registration_fails_without_remedy() {
    let mut a = Assessor::new();
    let mut s = link_healthy();
    s.registration = "denied".into();
    let r = a.assess(s);
    assert_eq!(r.failed_layer, Layer::Registration);
    assert_eq!(r.remedy, Remedy::None);
    assert!(r.reason.contains("denied"));
}

#[test]
fn assessor_detached_packet_service_asks_for_reattach() {
    let mut a = Assessor::new();
    let mut s = link_healthy();
    s.packet_service = "detached".into();
    let r = a.assess(s);
    assert_eq!(r.failed_layer, Layer::PacketService);
    assert_eq!(r.remedy, Remedy::Reattach);
}

#[test]
fn assessor_bearer_down_asks_for_bearer_bounce() {
    let mut a = Assessor::new();
    let mut s = link_healthy();
    s.bearer_connected = false;
    let r = a.assess(s);
    assert_eq!(r.failed_layer, Layer::Bearer);
    assert_eq!(r.remedy, Remedy::BearerBounce);
}

#[test]
fn assessor_missing_carrier_or_route_bounces_the_bearer() {
    let mut a = Assessor::new();
    let mut s = link_healthy();
    s.bearer_if = "wwan0".into();
    s.carrier = false;
    let r = a.assess(s);
    assert_eq!(r.failed_layer, Layer::Netdev);
    assert_eq!(r.remedy, Remedy::BearerBounce);
    assert!(r.reason.contains("no carrier on wwan0"));

    let mut a = Assessor::new();
    let mut s = link_healthy();
    s.bearer_if = "wwan0".into();
    s.has_default_route = false;
    let r = a.assess(s);
    assert_eq!(r.failed_layer, Layer::Netdev);
    assert_eq!(r.remedy, Remedy::BearerBounce);
    assert!(r.reason.contains("no default route via wwan0"));
}

#[test]
fn assessor_address_disagreement_bounces_the_bearer() {
    let mut a = Assessor::new();
    let mut s = link_healthy();
    s.bearer_ip = "10.0.0.2".into();
    s.netdev_ip = "10.0.0.3".into();
    let r = a.assess(s);
    assert_eq!(r.failed_layer, Layer::Netdev);
    assert_eq!(r.remedy, Remedy::BearerBounce);
    assert!(r.reason.contains("disagrees"));
}

#[test]
fn assessor_unknown_fields_are_treated_as_passing() {
    let mut a = Assessor::new();
    let s = LinkSnapshot {
        modem_present: true,
        ..LinkSnapshot::default()
    };
    let r = a.assess(s);
    assert!(r.healthy);
    assert_eq!(r.remedy, Remedy::None);
}

#[test]
fn assessor_flaps_fail_after_the_third_short_session() {
    let mut a = Assessor::new();
    assert!(a.assess(link_session(0, 0)).healthy);
    assert!(a.assess(link_session(1, 30)).healthy);
    assert!(a.assess(link_session(2, 30)).healthy);
    let r = a.assess(link_session(3, 30));
    assert!(!r.healthy);
    assert_eq!(r.failed_layer, Layer::Liveness);
    assert_eq!(r.remedy, Remedy::BearerBounce);
    assert!(r.reason.contains("3 short-lived sessions"));
}

#[test]
fn assessor_stable_session_resets_the_flap_and_ladder_state() {
    let mut a = Assessor::new();
    a.assess(link_session(0, 0));
    a.assess(link_session(1, 30));
    a.assess(link_session(2, 30));
    // 120 s of uptime counts as stable: history is cleared.
    assert!(a.assess(link_session(3, 120)).healthy);
    assert!(a.assess(link_session(4, 30)).healthy);
    let r = a.assess(link_session(5, 30));
    assert!(r.healthy, "only two flaps since the reset");
}

#[test]
fn assessor_remedy_applied_advances_only_the_liveness_ladder() {
    let mut a = Assessor::new();
    for (i, d) in [(0, 0), (1, 30), (2, 30), (3, 30)] {
        a.assess(link_session(i, d));
    }
    // Non-liveness and None do not promote.
    a.note_remedy_applied(Layer::Netdev, Remedy::BearerBounce);
    a.note_remedy_applied(Layer::Liveness, Remedy::None);
    let r = a.assess(link_session(4, 30));
    assert_eq!(r.remedy, Remedy::BearerBounce);

    a.note_remedy_applied(Layer::Liveness, Remedy::BearerBounce);
    let r = a.assess(link_session(5, 30));
    assert_eq!(r.remedy, Remedy::Reattach);

    // The ladder is capped at the costliest rung it knows.
    a.note_remedy_applied(Layer::Liveness, Remedy::Reattach);
    let r = a.assess(link_session(6, 30));
    assert_eq!(r.remedy, Remedy::Reattach);
}

#[test]
fn assessor_layer_and_remedy_wire_names_are_the_contract() {
    assert_eq!(Layer::Hardware.wire(), "hardware");
    assert_eq!(Layer::Sim.wire(), "sim");
    assert_eq!(Layer::Registration.wire(), "registration");
    assert_eq!(Layer::PacketService.wire(), "packet-service");
    assert_eq!(Layer::Bearer.wire(), "bearer");
    assert_eq!(Layer::Netdev.wire(), "netdev");
    assert_eq!(Layer::Liveness.wire(), "liveness");
    assert_eq!(Remedy::None.wire(), "none");
    assert_eq!(Remedy::Reattach.wire(), "reattach");
    assert_eq!(Remedy::BearerBounce.wire(), "bearer-bounce");
    assert_eq!(Remedy::ModemReset.wire(), "modem-reset");
}

// ---------------------------------------------------------- health

#[test]
fn health_starts_normal_and_can_recover() {
    let h = Health::new();
    assert_eq!(h.state, STATE_NORMAL);
    assert_eq!(h.recovery_attempts, 0);
    assert!(h.can_recover());
    assert!(!h.is_terminal());
    assert!(!h.is_recovering());
}

#[test]
fn health_start_recovery_counts_an_attempt() {
    let mut h = Health::new();
    h.start_recovery();
    assert_eq!(h.state, STATE_RECOVERING);
    assert_eq!(h.recovery_attempts, 1);
    assert!(h.is_recovering());
}

#[test]
fn health_attempt_cap_is_five() {
    let mut h = Health::new();
    for i in 0..MAX_RECOVERY_ATTEMPTS {
        assert!(h.can_recover(), "round {i} may run");
        h.start_recovery();
    }
    assert!(!h.can_recover());
    h.mark_recovery_failed();
    assert_eq!(h.state, STATE_RECOVERY_FAILED_WAIT);
    assert!(h.is_terminal());
}

#[test]
fn health_mark_normal_clears_attempts_and_terminal_state() {
    let mut h = Health::new();
    for _ in 0..MAX_RECOVERY_ATTEMPTS {
        h.start_recovery();
    }
    h.mark_recovery_failed();
    h.mark_normal();
    assert_eq!(h.state, STATE_NORMAL);
    assert_eq!(h.recovery_attempts, 0);
    assert!(!h.is_terminal());
}

#[test]
fn health_finish_attempt_only_transitions_from_recovering() {
    let mut h = Health::new();
    assert!(!h.finish_recovery_attempt());
    h.start_recovery();
    assert!(h.finish_recovery_attempt());
    assert_eq!(h.state, STATE_NORMAL);
    assert!(!h.finish_recovery_attempt());
}

#[test]
fn health_wire_states_are_the_published_strings() {
    assert_eq!(STATE_NORMAL, "normal");
    assert_eq!(STATE_RECOVERING, "recovering");
    assert_eq!(STATE_RECOVERY_FAILED_WAIT, "recovery-failed-waiting-reboot");
}

// ------------------------------------------------------ datausage

#[test]
fn datausage_same_session_accumulates_only_the_delta() {
    let path = temp_path();
    let mut c = Counter::new(&path, 1_000);
    c.observe(&sample("s1", 100, 50, false));
    c.observe(&sample("s1", 300, 80, false));
    let t = c.totals();
    assert_eq!((t.rx_bytes, t.tx_bytes), (300, 80));
    let _ = fs::remove_file(&path);
}

#[test]
fn datausage_new_session_counts_the_reading_in_full() {
    let path = temp_path();
    let mut c = Counter::new(&path, 1_000);
    c.observe(&sample("s1", 100, 50, false));
    c.observe(&sample("s2", 20, 10, false));
    let t = c.totals();
    assert_eq!((t.rx_bytes, t.tx_bytes), (120, 60));
    let _ = fs::remove_file(&path);
}

#[test]
fn datausage_backwards_reading_is_not_a_negative_delta() {
    let path = temp_path();
    let mut c = Counter::new(&path, 1_000);
    c.observe(&sample("s1", 100, 100, false));
    c.observe(&sample("s1", 40, 30, false));
    let t = c.totals();
    assert_eq!((t.rx_bytes, t.tx_bytes), (140, 130));
    let _ = fs::remove_file(&path);
}

#[test]
fn datausage_roaming_totals_are_a_subset_of_the_overall_totals() {
    let path = temp_path();
    let mut c = Counter::new(&path, 1_000);
    c.observe(&sample("home", 100, 40, false));
    c.observe(&sample("roam", 200, 60, true));
    let t = c.totals();
    assert_eq!((t.rx_bytes, t.tx_bytes), (300, 100));
    assert_eq!((t.rx_bytes_roaming, t.tx_bytes_roaming), (200, 60));
    let _ = fs::remove_file(&path);
}

#[test]
fn datausage_zero_reading_does_not_double_count() {
    let path = temp_path();
    let mut c = Counter::new(&path, 1_000);
    c.observe(&sample("s1", 100, 100, false));
    c.observe(&sample("s1", 100, 100, false));
    assert_eq!(c.totals().rx_bytes, 100);
    let _ = fs::remove_file(&path);
}

#[test]
fn datausage_round_trips_totals_and_live_baseline() {
    let path = temp_path();
    let mut c = Counter::new(&path, 1_000);
    c.observe(&sample("s1", 100, 40, false));
    c.flush(2_000).unwrap();

    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("rx-bytes 100"));
    assert!(text.contains("last-session s1"));

    let mut reloaded = Counter::new(&path, 9_000);
    assert_eq!(reloaded.totals().since_ms, 1_000);
    assert_eq!(reloaded.totals().rx_bytes, 100);
    // The persisted live counters are the delta baseline again.
    reloaded.observe(&sample("s1", 250, 60, false));
    let t = reloaded.totals();
    assert_eq!((t.rx_bytes, t.tx_bytes), (250, 60));
    let _ = fs::remove_file(&path);
}

#[test]
fn datausage_missing_file_starts_at_zero_with_a_fresh_since() {
    let path = temp_path();
    let c = Counter::new(&path, 7_777);
    assert_eq!(c.totals().rx_bytes, 0);
    assert_eq!(c.totals().since_ms, 7_777);
}

#[test]
fn datausage_flush_without_dirty_data_writes_nothing() {
    let path = temp_path();
    let mut c = Counter::new(&path, 1_000);
    c.flush(2_000).unwrap();
    assert!(!path.exists());
}

#[test]
fn datausage_backstop_waits_for_the_interval() {
    let path = temp_path();
    let mut c = Counter::new(&path, 1_000);
    c.observe(&sample("s1", 10, 5, false));
    c.backstop(1_000 + BACKSTOP_INTERVAL_MS - 1);
    assert!(!path.exists());
    c.backstop(1_000 + BACKSTOP_INTERVAL_MS);
    assert!(path.exists());
    let _ = fs::remove_file(&path);
}

#[test]
fn datausage_empty_path_disables_persistence() {
    let mut c = Counter::new("", 1_000);
    c.observe(&sample("s1", 10, 5, false));
    assert_eq!(c.totals().rx_bytes, 10);
    assert!(c.flush(2_000).is_ok());
    c.backstop(1_000 + BACKSTOP_INTERVAL_MS);
    assert_eq!(c.totals().rx_bytes, 10);
}

#[test]
fn datausage_sample_mirrors_a_bearer_usage_reading() {
    let u = scootie_modem::device::BearerUsage {
        session: "h1".into(),
        rx_bytes: 12,
        tx_bytes: 34,
        roaming: true,
    };
    let s = Sample::from_usage(&u);
    assert_eq!(s.session, "h1");
    assert_eq!((s.rx_bytes, s.tx_bytes), (12, 34));
    assert!(s.roaming);
}

// ------------------------------------------------------------- sim

#[test]
fn sim_unconfigured_pin_does_nothing() {
    let mut dev = FakeModem::new();
    let mut sim = SimManager::new();
    let mut i = sim_input("sim-pin", false);
    i.configured_pin.clear();
    assert_eq!(sim.reconcile(&mut dev, &i), SimOutcome::Unconfigured);
    assert!(dev.calls.is_empty());
}

#[test]
fn sim_unlocked_with_pin_lock_enabled_is_ok() {
    let mut dev = FakeModem::new();
    let mut sim = SimManager::new();
    assert_eq!(
        sim.reconcile(&mut dev, &sim_input("", true)),
        SimOutcome::Ok
    );
    assert!(dev.calls.is_empty());
}

#[test]
fn sim_enables_the_pin_lock_when_it_is_off() {
    let mut dev = FakeModem::new();
    let mut sim = SimManager::new();
    assert_eq!(
        sim.reconcile(&mut dev, &sim_input("", false)),
        SimOutcome::LockEnabled
    );
    assert_eq!(dev.calls, vec!["enable_pin_lock 1234".to_string()]);
}

#[test]
fn sim_unlock_success_is_reported() {
    let mut dev = FakeModem::new();
    let mut sim = SimManager::new();
    assert_eq!(
        sim.reconcile(&mut dev, &sim_input("sim-pin", false)),
        SimOutcome::Unlocked
    );
    assert_eq!(dev.calls, vec!["send_pin 1234".to_string()]);
}

#[test]
fn sim_wrong_pin_is_not_retried_within_the_run() {
    let mut dev = FakeModem::new();
    dev.pin_result = Err(ModemError::WrongPin);
    let mut sim = SimManager::new();
    let i = sim_input("sim-pin", false);
    assert_eq!(sim.reconcile(&mut dev, &i), SimOutcome::WrongPin);
    assert_eq!(sim.reconcile(&mut dev, &i), SimOutcome::WrongPin);
    assert_eq!(dev.calls.len(), 1, "one PIN attempt per run");
}

#[test]
fn sim_bails_below_three_retries_without_touching_the_pin() {
    let mut dev = FakeModem::new();
    let mut sim = SimManager::new();
    let mut i = sim_input("sim-pin", false);
    i.unlock_retries = 2;
    assert_eq!(sim.reconcile(&mut dev, &i), SimOutcome::LowRetriesBail);
    assert!(dev.calls.is_empty());
}

#[test]
fn sim_puk_is_never_acted_on() {
    let mut dev = FakeModem::new();
    let mut sim = SimManager::new();
    assert_eq!(
        sim.reconcile(&mut dev, &sim_input("sim-puk", false)),
        SimOutcome::PukRequired
    );
    assert_eq!(
        sim.reconcile(&mut dev, &sim_input("sim-puk2", false)),
        SimOutcome::PukRequired
    );
    assert!(dev.calls.is_empty());
}

#[test]
fn sim_pin2_does_not_block_data_and_is_left_alone() {
    let mut dev = FakeModem::new();
    let mut sim = SimManager::new();
    assert_eq!(
        sim.reconcile(&mut dev, &sim_input("sim-pin2", false)),
        SimOutcome::Ok
    );
    assert!(dev.calls.is_empty());
}

#[test]
fn sim_modem_puk_response_is_reported() {
    let mut dev = FakeModem::new();
    dev.pin_result = Err(ModemError::Puk);
    let mut sim = SimManager::new();
    assert_eq!(
        sim.reconcile(&mut dev, &sim_input("sim-pin", false)),
        SimOutcome::PukRequired
    );
}

#[test]
fn sim_unknown_lock_or_pin_lock_state_is_an_error() {
    let mut dev = FakeModem::new();
    let mut sim = SimManager::new();
    let mut i = sim_input("", false);
    i.lock_status_known = false;
    assert_eq!(sim.reconcile(&mut dev, &i), SimOutcome::Error);
    let mut i = sim_input("", false);
    i.pin_lock_known = false;
    assert_eq!(sim.reconcile(&mut dev, &i), SimOutcome::Error);
    assert!(dev.calls.is_empty());
}

#[test]
fn sim_other_lock_reasons_are_out_of_scope_and_ok() {
    let mut dev = FakeModem::new();
    let mut sim = SimManager::new();
    assert_eq!(
        sim.reconcile(&mut dev, &sim_input("ph-sim-pin", false)),
        SimOutcome::Ok
    );
    assert!(dev.calls.is_empty());
}

#[test]
fn sim_enable_lock_modem_error_is_reported() {
    let mut dev = FakeModem::new();
    dev.enable_lock_result = Err(ModemError::Io("uim".into()));
    let mut sim = SimManager::new();
    assert_eq!(
        sim.reconcile(&mut dev, &sim_input("", false)),
        SimOutcome::Error
    );
    assert_eq!(dev.calls, vec!["enable_pin_lock 1234".to_string()]);
}

#[test]
fn sim_outcome_wire_names_are_the_contract() {
    assert_eq!(SimOutcome::Unconfigured.wire(), "unconfigured");
    assert_eq!(SimOutcome::Ok.wire(), "ok");
    assert_eq!(SimOutcome::Unlocked.wire(), "unlocked");
    assert_eq!(SimOutcome::LockEnabled.wire(), "lock-enabled");
    assert_eq!(SimOutcome::WrongPin.wire(), "wrong-pin");
    assert_eq!(SimOutcome::LowRetriesBail.wire(), "low-retries-bail");
    assert_eq!(SimOutcome::PukRequired.wire(), "puk-required");
    assert_eq!(SimOutcome::Error.wire(), "error");
}

// ------------------------------------------------------------- apn

#[test]
fn apn_without_a_sim_is_a_no_op() {
    let mut dev = FakeModem::new();
    let mut apn = ApnManager::new();
    assert_eq!(
        apn.reconcile(&mut dev, &apn_input("", apn_config("internet"))),
        ApnOutcome::NoSim
    );
    assert!(dev.calls.is_empty());
}

#[test]
fn apn_unconfigured_clears_stale_credentials() {
    let mut dev = FakeModem::new();
    dev.profile = BearerProfile {
        apn: "stale".into(),
        ..BearerProfile::default()
    };
    let mut apn = ApnManager::new();
    let i = apn_input("iccid-1", ApnConfig::default());
    assert_eq!(apn.reconcile(&mut dev, &i), ApnOutcome::Applied);
    assert!(dev.profile.is_empty());
    assert_eq!(dev.calls.last().unwrap(), "set_bearer_profile ");
    assert_eq!(
        apn.reconcile(&mut dev, &i),
        ApnOutcome::Unconfigured
    );
}

#[test]
fn apn_already_empty_and_unconfigured_is_unconfigured() {
    let mut dev = FakeModem::new();
    let mut apn = ApnManager::new();
    assert_eq!(
        apn.reconcile(&mut dev, &apn_input("iccid-1", ApnConfig::default())),
        ApnOutcome::Unconfigured
    );
    assert_eq!(dev.calls, vec!["get_bearer_profile".to_string()]);
}

#[test]
fn apn_applies_the_configured_profile_once() {
    let mut dev = FakeModem::new();
    let mut apn = ApnManager::new();
    let i = apn_input("iccid-1", apn_config("internet"));
    assert_eq!(apn.reconcile(&mut dev, &i), ApnOutcome::Applied);
    assert_eq!(dev.profile.apn, "internet");
    assert_eq!(
        apn.reconcile(&mut dev, &i),
        ApnOutcome::Ok
    );
    assert_eq!(
        dev.calls
            .iter()
            .filter(|c| c.starts_with("set_bearer_profile"))
            .count(),
        1
    );
}

#[test]
fn apn_iccid_change_clears_and_blocks_the_old_configuration() {
    let mut dev = FakeModem::new();
    let mut apn = ApnManager::new();
    let cfg = apn_config("internet");
    assert_eq!(
        apn.reconcile(&mut dev, &apn_input("iccid-1", cfg.clone())),
        ApnOutcome::Applied
    );
    assert_eq!(
        apn.reconcile(&mut dev, &apn_input("iccid-2", cfg.clone())),
        ApnOutcome::IccidChangedClear
    );
    assert!(dev.profile.is_empty(), "new SIM never inherits old APN");
    // Same desired config for the new SIM stays blocked.
    assert_eq!(
        apn.reconcile(&mut dev, &apn_input("iccid-2", cfg.clone())),
        ApnOutcome::Unconfigured
    );
    // A changed configuration is allowed through.
    assert_eq!(
        apn.reconcile(&mut dev, &apn_input("iccid-2", apn_config("other"))),
        ApnOutcome::Applied
    );
    assert_eq!(dev.profile.apn, "other");
}

#[test]
fn apn_profile_write_failure_is_an_error() {
    let mut dev = FakeModem::new();
    dev.set_profile_result = Err(ModemError::Io("wds".into()));
    let mut apn = ApnManager::new();
    assert_eq!(
        apn.reconcile(&mut dev, &apn_input("iccid-1", apn_config("internet"))),
        ApnOutcome::Error
    );
}

#[test]
fn apn_profile_comparison_treats_unset_and_none_auth_alike() {
    let a = BearerProfile {
        apn: "internet".into(),
        auth: String::new(),
        ..BearerProfile::default()
    };
    let b = BearerProfile {
        apn: "internet".into(),
        auth: "none".into(),
        ..BearerProfile::default()
    };
    assert!(a.eq_profile(&b));
    let c = BearerProfile {
        apn: "internet".into(),
        auth: "chap".into(),
        ..BearerProfile::default()
    };
    assert!(!a.eq_profile(&c));
}

#[test]
fn apn_config_maps_onto_the_bearer_profile() {
    let cfg = ApnConfig {
        apn: "internet".into(),
        username: "u".into(),
        password: "p".into(),
        auth: "pap".into(),
    };
    let p = cfg.to_profile();
    assert_eq!(p.apn, "internet");
    assert_eq!(p.username, "u");
    assert_eq!(p.password, "p");
    assert_eq!(p.auth, "pap");
    assert!(ApnConfig::default().is_empty());
}

// ------------------------------------------------------------- sms

#[test]
fn sms_parse_reads_id_to_and_text() {
    let r = parse_send_request(r#"{"id":"7","to":"+49123","text":"hello"}"#).unwrap();
    assert_eq!(r.id, "7");
    assert_eq!(r.to, "+49123");
    assert_eq!(r.text, "hello");
}

#[test]
fn sms_parse_decodes_json_escapes() {
    let r = parse_send_request(r#"{"to":"1","text":"a\nb\tc\rd\"e\\f"}"#).unwrap();
    assert_eq!(r.text, "a\nb\tc\rd\"e\\f");
}

#[test]
fn sms_parse_rejects_unterminated_and_empty_payloads() {
    assert_eq!(parse_send_request(r#"{"to":"1"#), None);
    assert_eq!(parse_send_request("{}"), None);
    assert_eq!(parse_send_request(""), None);
}

#[test]
fn sms_parse_skips_non_string_scalars_and_unknown_keys() {
    let r = parse_send_request(r#"{"id":5,"to":"1","text":"x","extra":"y"}"#).unwrap();
    assert_eq!(r.id, "");
    assert_eq!(r.to, "1");
    assert_eq!(r.text, "x");
}

#[test]
fn sms_parse_tolerates_whitespace() {
    let r = parse_send_request(r#"{ "to" : "1" , "text" : "x" }"#).unwrap();
    assert_eq!(r.to, "1");
    assert_eq!(r.text, "x");
}

#[test]
fn sms_parse_preserves_utf8_and_decodes_unicode_escapes() {
    let request = parse_send_request(r#"{"to":"1","text":"Grüße \u00fc \ud83d\udef5"}"#).unwrap();
    assert_eq!(request.text, "Grüße ü 🛵");
    let sent: serde_json::Value = serde_json::from_str(
        &request.sent_payload(SmsOutcome::Ok, "", "2026-10-23T00:00:00Z"),
    ).unwrap();
    assert_eq!(sent["text"], request.text);
}

#[test]
fn sms_parse_requires_a_complete_well_formed_object() {
    for input in [
        r#"{"to":"1"} trailing"#,
        r#"{"to":"1","text":"\q"}"#,
        r#"{"to":"1","text":"\ud800"}"#,
        r#"{"to":"1","text":"x",}"#,
        r#"[{"to":"1"}]"#,
    ] {
        assert_eq!(parse_send_request(input), None, "accepted {input}");
    }
}

fn sms_props(number: &str, text: &str, kind: &str) -> SmsProps {
    SmsProps {
        number: number.into(),
        text: text.into(),
        timestamp: "2026-10-20T00:00:00Z".into(),
        kind: kind.into(),
    }
}

/// The staged API the service drives: drain, commit each message, and return
/// them. `commit_delivered(.., true)` is the same confirmed-commit contract the
/// removed `drain` composition used; ordering is asserted through call logs.
fn drain_committed(
    sms: &mut SmsManager,
    dev: &mut FakeModem,
) -> Result<Vec<scootie_modem::sms::Message>, ModemError> {
    let pending = sms.drain_pending(dev)?;
    for p in &pending {
        sms.commit_delivered(dev, p, true);
    }
    Ok(pending.into_iter().map(|p| p.message).collect())
}

fn modem_with_messages(ids: &[&str], props: Vec<(&str, SmsProps)>) -> FakeModem {
    let mut dev = FakeModem::new();
    dev.sms_ids = ids.iter().map(|s| s.to_string()).collect();
    for (id, p) in props {
        dev.sms.insert(id.to_string(), p);
    }
    dev
}

#[test]
fn sms_receiving_is_left_for_a_later_drain() {
    let mut dev = modem_with_messages(&["1"], vec![("1", sms_props("1", "part", "receiving"))]);
    let mut sms = SmsManager::new();
    assert!(drain_committed(&mut sms, &mut dev).unwrap().is_empty());
    assert!(!dev.calls.iter().any(|c| c.starts_with("delete_sms")));
    assert!(dev.calls.iter().any(|c| c == "sms_props 1"));
}

#[test]
fn sms_status_report_and_stale_outbound_are_deleted_without_delivery() {
    let mut dev = modem_with_messages(
        &["1", "2", "3"],
        vec![
            ("1", sms_props("1", "", "status-report")),
            ("2", sms_props("2", "old", "sending")),
            ("3", sms_props("3", "old", "sent")),
        ],
    );
    let mut sms = SmsManager::new();
    assert!(drain_committed(&mut sms, &mut dev).unwrap().is_empty());
    for id in ["1", "2", "3"] {
        assert!(dev.calls.contains(&format!("delete_sms {id}")));
    }
}

#[test]
fn sms_inbound_is_delivered_and_deleted() {
    let mut dev = modem_with_messages(&["1"], vec![("1", sms_props("42", "hi", "received"))]);
    let mut sms = SmsManager::new();
    let msgs = drain_committed(&mut sms, &mut dev).unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].number, "42");
    assert_eq!(msgs[0].text, "hi");
    assert!(dev.calls.contains(&"delete_sms 1".to_string()));
}

#[test]
fn sms_failed_delete_is_retried_without_redelivery() {
    let mut dev = modem_with_messages(&["1"], vec![("1", sms_props("42", "hi", "received"))]);
    dev.delete_fail.insert("1".into());
    let mut sms = SmsManager::new();
    assert_eq!(drain_committed(&mut sms, &mut dev).unwrap().len(), 1);
    assert!(drain_committed(&mut sms, &mut dev).unwrap().is_empty(), "no second delivery");
    assert_eq!(
        dev.calls
            .iter()
            .filter(|c| *c == "delete_sms 1")
            .count(),
        2
    );
}

#[test]
fn sms_delete_retry_succeeds_and_forgets_the_pending_message() {
    let mut dev = modem_with_messages(&["1"], vec![("1", sms_props("42", "hi", "received"))]);
    dev.delete_fail.insert("1".into());
    let mut sms = SmsManager::new();
    assert_eq!(drain_committed(&mut sms, &mut dev).unwrap().len(), 1);
    dev.delete_fail.clear();
    assert!(drain_committed(&mut sms, &mut dev).unwrap().is_empty());
    // A later appearance of the same id is fresh again (current behaviour).
    assert_eq!(drain_committed(&mut sms, &mut dev).unwrap().len(), 1);
}

#[test]
fn sms_id_reuse_with_a_different_message_is_delivered_again() {
    let mut dev = modem_with_messages(&["1"], vec![("1", sms_props("42", "first", "received"))]);
    let mut sms = SmsManager::new();
    assert_eq!(drain_committed(&mut sms, &mut dev).unwrap().len(), 1);
    dev.sms.insert("1".into(), sms_props("42", "second", "received"));
    let msgs = drain_committed(&mut sms, &mut dev).unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].text, "second");
}

#[test]
fn sms_unreadable_props_are_skipped() {
    let mut dev = modem_with_messages(&["1"], vec![]);
    let mut sms = SmsManager::new();
    assert!(drain_committed(&mut sms, &mut dev).unwrap().is_empty());
    assert!(dev.calls.iter().any(|c| c == "sms_props 1"));
}

#[test]
fn sms_list_failure_propagates() {
    let mut dev = FakeModem::new();
    dev.list_result = Err(ModemError::Unavailable);
    let mut sms = SmsManager::new();
    assert_eq!(drain_committed(&mut sms, &mut dev), Err(ModemError::Unavailable));
}

#[test]
fn sms_send_creates_transmits_then_always_deletes() {
    let mut dev = FakeModem::new();
    dev.create_result = Ok("7".into());
    let mut sms = SmsManager::new();
    let req = SendRequest {
        id: "req-1".into(),
        to: "123".into(),
        text: "hi".into(),
    };
    let (out, detail) = sms.send(&mut dev, &req);
    assert_eq!(out, SmsOutcome::Ok);
    assert_eq!(detail, "");
    assert_eq!(
        dev.calls,
        vec![
            "create_sms 123|hi".to_string(),
            "send_sms 7".to_string(),
            "delete_sms 7".to_string()
        ]
    );
}

#[test]
fn sms_send_without_recipient_fails_before_touching_the_modem() {
    let mut dev = FakeModem::new();
    let mut sms = SmsManager::new();
    let req = SendRequest {
        to: String::new(),
        text: "hi".into(),
        ..SendRequest::default()
    };
    let (out, detail) = sms.send(&mut dev, &req);
    assert_eq!(out, SmsOutcome::Error);
    assert!(detail.contains("recipient"));
    assert!(dev.calls.is_empty());
}

#[test]
fn sms_send_without_a_modem_reports_no_modem() {
    let mut dev = FakeModem::new();
    dev.create_result = Err(ModemError::Unavailable);
    let mut sms = SmsManager::new();
    let req = SendRequest {
        to: "123".into(),
        text: "hi".into(),
        ..SendRequest::default()
    };
    let (out, detail) = sms.send(&mut dev, &req);
    assert_eq!(out, SmsOutcome::NoModem);
    assert!(detail.contains("no modem"));
    assert!(dev.calls.iter().all(|c| !c.starts_with("delete_sms")));
}

#[test]
fn sms_send_failure_still_deletes_the_created_object() {
    let mut dev = FakeModem::new();
    dev.create_result = Ok("7".into());
    dev.send_result = Err(ModemError::Io("wms".into()));
    let mut sms = SmsManager::new();
    let req = SendRequest {
        to: "123".into(),
        text: "hi".into(),
        ..SendRequest::default()
    };
    let (out, detail) = sms.send(&mut dev, &req);
    assert_eq!(out, SmsOutcome::Error);
    assert!(detail.contains("send sms"));
    assert!(dev.calls.contains(&"delete_sms 7".to_string()));
}

#[test]
fn sms_create_failure_is_an_error_with_no_delete() {
    let mut dev = FakeModem::new();
    dev.create_result = Err(ModemError::Io("wms".into()));
    let mut sms = SmsManager::new();
    let req = SendRequest {
        to: "123".into(),
        text: "hi".into(),
        ..SendRequest::default()
    };
    let (out, detail) = sms.send(&mut dev, &req);
    assert_eq!(out, SmsOutcome::Error);
    assert!(detail.contains("create sms"));
    assert!(dev.calls.iter().all(|c| !c.starts_with("delete_sms")));
}

#[test]
fn sms_outcome_wire_maps_success_and_failure_to_the_state_strings() {
    assert_eq!(SmsOutcome::Ok.wire(), "sent");
    assert_eq!(SmsOutcome::Error.wire(), "error");
    assert_eq!(SmsOutcome::NoModem.wire(), "error");
}

// ------------------------------------------- probe interval + fixtures

#[test]
fn probe_interval_doubles() {
    assert_eq!(next_probe_interval(30_000, 30_000, 300_000), 60_000);
    assert_eq!(next_probe_interval(60_000, 30_000, 300_000), 120_000);
}

#[test]
fn probe_interval_has_a_floor_at_the_base() {
    assert_eq!(next_probe_interval(0, 30_000, 300_000), 30_000);
    assert_eq!(next_probe_interval(1_000, 30_000, 300_000), 30_000);
}

#[test]
fn probe_interval_has_a_ceiling_at_the_max() {
    assert_eq!(next_probe_interval(200_000, 30_000, 300_000), 300_000);
    assert_eq!(next_probe_interval(300_000, 30_000, 300_000), 300_000);
}

#[test]
fn probe_interval_saturates_instead_of_overflowing() {
    assert_eq!(next_probe_interval(u64::MAX / 2 + 1, 30_000, 300_000), 300_000);
    assert_eq!(next_probe_interval(u64::MAX, 30_000, 300_000), 300_000);
}

#[test]
fn fake_probe_records_resolvers_and_returns_the_scripted_outcome() {
    let mut probe = FakeProbe::new();
    probe.outcome.reachable = false;
    probe.outcome.detail = "tried 8.8.8.8:53".into();
    let out = probe.probe(&["1.1.1.1".to_string()]);
    assert!(!out.reachable);
    assert_eq!(out.detail, "tried 8.8.8.8:53");
    assert_eq!(probe.calls, vec![vec!["1.1.1.1".to_string()]]);
}

#[test]
fn fake_link_records_every_call_in_order() {
    let mut link = FakeLink::new();
    link.up = true;
    assert!(link.is_up("wwan0"));
    link.bring_up_session("wwan0", &DataSession::default())
        .unwrap();
    link.set_dns("wwan0", &["9.9.9.9".to_string()]).unwrap();
    link.teardown("wwan0").unwrap();
    assert_eq!(
        link.calls,
        vec![
            "is_up wwan0".to_string(),
            "bring_up_session wwan0".to_string(),
            "set_dns wwan0 9.9.9.9".to_string(),
            "teardown wwan0".to_string(),
        ]
    );
}

