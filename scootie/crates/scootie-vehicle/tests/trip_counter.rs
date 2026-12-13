//! The counter core: distance/duration/average, every reset policy, and
//! durable state across a restart.

use std::path::Path;

use scootie_vehicle::trip::counter::{
    BusStore, Counter, POLICY_BATTERY, POLICY_DAY, POLICY_MANUAL, POLICY_RIDE,
};

struct TestBroker {
    dir: tempfile::TempDir,
    socket: std::path::PathBuf,
}

impl TestBroker {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("bus.sock");
        Self::serve(&socket, &dir.path().join("settings.toml"));
        Self { dir, socket }
    }

    fn serve(socket: &Path, settings: &Path) {
        let broker = scootie_bus::broker::Broker::new(
            scootie_bus::settings::Schema::load(),
            settings.to_path_buf(),
        );
        broker.seed_settings().unwrap();
        let listener = scootie_bus::broker::bind(socket).unwrap();
        std::thread::spawn(move || {
            let _ = scootie_bus::broker::serve(std::sync::Arc::new(broker), listener);
        });
    }

    fn path(&self) -> &Path {
        &self.socket
    }
}

fn local(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
    use chrono::TimeZone;
    chrono::Local
        .with_ymd_and_hms(y, mo, d, h, mi, 0)
        .single()
        .expect("a local instant")
        .timestamp()
}

fn open(dir: &Path, now: i64) -> Counter {
    let mut c = Counter::new(Box::new(BusStore::new(dir))).expect("open");
    c.set_clock(now);
    c.hydrate(1000, true).expect("hydrate");
    c
}

fn reopen(dir: &Path, now: i64, odometer: i64) -> Counter {
    let mut c = Counter::new(Box::new(BusStore::new(dir))).expect("reopen");
    c.set_clock(now);
    c.hydrate(odometer, true).expect("hydrate");
    c
}

#[test]
fn ride_policy_keeps_a_parked_session_and_resets_between_sessions() {
    let dir = TestBroker::new();
    let start = local(2025, 1, 1, 10, 0);
    let mut c = open(dir.path(), start);
    c.vehicle_state("ready-to-drive").unwrap();
    c.odometer(1100).unwrap();
    c.set_clock(start + 60);
    c.vehicle_state("parked").unwrap();
    c.set_clock(start + 120);
    c.vehicle_state("ready-to-drive").unwrap();
    c.odometer(1150).unwrap();
    let snap = c.snapshot();
    assert_eq!((snap.distance_m, snap.generation), (150, 1), "{snap:?}");

    c.vehicle_state("stand-by").unwrap();
    c.set_clock(start + 180);
    c.vehicle_state("ready-to-drive").unwrap();
    let snap = c.snapshot();
    assert_eq!((snap.distance_m, snap.generation), (0, 2), "{snap:?}");
    assert_eq!(snap.reset_reason, "ride");
}

#[test]
fn ride_policy_keeps_a_hop_on_session() {
    let dir = TestBroker::new();
    let start = local(2025, 1, 1, 10, 0);
    let mut c = open(dir.path(), start);
    c.vehicle_state("ready-to-drive").unwrap();
    c.odometer(1100).unwrap();
    c.set_clock(start + 60);
    c.vehicle_state("hop-on").unwrap();
    c.set_clock(start + 120);
    c.vehicle_state("hop-on-learning").unwrap();
    c.vehicle_state("ready-to-drive").unwrap();
    c.odometer(1150).unwrap();
    let snap = c.snapshot();
    assert_eq!((snap.distance_m, snap.generation), (150, 1), "{snap:?}");
}

#[test]
fn day_policy_anchors_and_never_moves_backward() {
    let dir = TestBroker::new();
    let day2 = local(2025, 1, 2, 10, 0);
    let mut c = open(dir.path(), day2);
    c.policy(POLICY_DAY).unwrap();
    c.vehicle_state("ready-to-drive").unwrap();
    assert_eq!(c.snapshot().generation, 0);

    c.vehicle_state("stand-by").unwrap();
    c.set_clock(day2 - 24 * 3600);
    c.vehicle_state("ready-to-drive").unwrap();
    assert_eq!(c.snapshot().generation, 0, "an earlier date must not reset");

    c.vehicle_state("stand-by").unwrap();
    c.set_clock(local(2025, 1, 3, 10, 0));
    c.vehicle_state("ready-to-drive").unwrap();
    let snap = c.snapshot();
    assert_eq!((snap.generation, snap.reset_reason.as_str()), (1, "day"));
}

#[test]
fn day_policy_seeds_the_anchor_once_time_is_trustworthy() {
    let dir = TestBroker::new();
    let mut c = Counter::new(Box::new(BusStore::new(dir.path()))).unwrap();
    c.set_clock(0);
    c.hydrate(1000, true).unwrap();
    c.policy(POLICY_DAY).unwrap();
    c.vehicle_state("ready-to-drive").unwrap();
    c.vehicle_state("stand-by").unwrap();
    let first = local(2025, 1, 1, 1, 0);
    c.set_clock(first);
    c.vehicle_state("ready-to-drive").unwrap();
    assert_eq!(c.snapshot().generation, 0);
    c.vehicle_state("stand-by").unwrap();
    c.set_clock(first + 24 * 3600);
    c.vehicle_state("ready-to-drive").unwrap();
    assert_eq!(c.snapshot().generation, 1);
}

#[test]
fn battery_policy_resets_only_on_a_configured_slot_replacement() {
    let dir = TestBroker::new();
    let mut c = open(dir.path(), local(2025, 1, 1, 1, 0));
    c.policy(POLICY_BATTERY).unwrap();
    c.seed_battery(0, true, "a").unwrap();
    c.battery(0, false, "").unwrap();
    c.battery(0, true, "a").unwrap();
    assert_eq!(
        c.snapshot().generation,
        0,
        "the same pack is not a replacement"
    );

    // Slot 1 is ignored while the vehicle is single-battery.
    c.battery(1, true, "b").unwrap();
    c.battery(1, true, "c").unwrap();
    assert_eq!(c.snapshot().generation, 0);

    c.configure_dual_battery(true).unwrap();
    c.seed_battery(1, true, "c").unwrap();
    assert_eq!(c.snapshot().generation, 0, "seeding is not a replacement");
    c.battery(1, true, "d").unwrap();
    let snap = c.snapshot();
    assert_eq!(
        (snap.generation, snap.reset_reason.as_str()),
        (1, "battery")
    );
}

#[test]
fn manual_policy_only_resets_on_a_command() {
    let dir = TestBroker::new();
    let start = local(2025, 1, 1, 1, 0);
    let mut c = open(dir.path(), start);
    c.policy(POLICY_MANUAL).unwrap();
    c.vehicle_state("ready-to-drive").unwrap();
    c.odometer(1100).unwrap();
    c.set_clock(start + 60);
    c.vehicle_state("stand-by").unwrap();
    c.set_clock(start + 120);
    c.vehicle_state("ready-to-drive").unwrap();
    let snap = c.snapshot();
    assert_eq!((snap.distance_m, snap.generation), (100, 0), "{snap:?}");
    c.vehicle_state("stand-by").unwrap();

    let (snap, result) = c.manual_reset("id-1").unwrap();
    assert_eq!((result.status.as_str(), result.error.as_str()), ("ok", ""));
    assert_eq!((snap.distance_m, snap.generation), (0, 1));
    assert_eq!(snap.reset_reason, "manual");
}

#[test]
fn average_speed_is_kilometres_per_hour() {
    let dir = TestBroker::new();
    let start = local(2025, 1, 1, 1, 0);
    let mut c = open(dir.path(), start);
    c.vehicle_state("ready-to-drive").unwrap();
    c.odometer(1100).unwrap();
    c.set_clock(start + 10);
    assert_eq!(c.snapshot().average_speed_kmh, 36);
}

#[test]
fn odometer_rollback_rebases_without_losing_distance() {
    let dir = TestBroker::new();
    let start = local(2025, 1, 1, 1, 0);
    let mut c = open(dir.path(), start);
    c.vehicle_state("ready-to-drive").unwrap();
    for (odometer, distance) in [
        (1100, 100),
        (0, 100),
        (100, 200),
        (100, 200),
        (-1, 200),
        (200, 300),
    ] {
        c.odometer(odometer).unwrap();
        assert_eq!(c.snapshot().distance_m, distance, "odometer {odometer}");
    }
    let stored = Counter::new(Box::new(BusStore::new(dir.path()))).unwrap();
    assert_eq!(stored.state().last_odometer, Some(200));
}

#[test]
fn restart_captures_the_final_odometer_and_discards_the_downtime() {
    let dir = TestBroker::new();
    let start = local(2025, 1, 1, 1, 0);
    let mut c = open(dir.path(), start);
    c.vehicle_state("ready-to-drive").unwrap();
    c.odometer(1000).unwrap();
    c.set_clock(start + 600);
    c.checkpoint().unwrap();

    let mut restarted = reopen(dir.path(), start + 600 + 24 * 3600, 1100);
    restarted.odometer(1100).unwrap();
    restarted.recover_vehicle_state("stand-by").unwrap();
    let snap = restarted.snapshot();
    assert_eq!((snap.distance_m, snap.duration_s), (100, 600), "{snap:?}");
}

#[test]
fn manual_command_is_idempotent_and_busy_while_recording() {
    let dir = TestBroker::new();
    let mut c = open(dir.path(), local(2025, 1, 1, 1, 0));
    let (snap, result) = c.manual_reset("id-1").unwrap();
    assert_eq!((result.status.as_str(), snap.generation), ("ok", 1));

    let (snap, result) = c.manual_reset("id-1").unwrap();
    assert_eq!(
        (result.status.as_str(), snap.generation),
        ("ok", 1),
        "retry must not reset twice"
    );

    c.vehicle_state("ready-to-drive").unwrap();
    let (_, result) = c.manual_reset("busy").unwrap();
    assert_eq!(
        (result.status.as_str(), result.error.as_str()),
        ("error", "busy")
    );
}

#[test]
fn an_empty_command_id_is_invalid() {
    let dir = TestBroker::new();
    let mut c = open(dir.path(), local(2025, 1, 1, 1, 0));
    let (_, result) = c.manual_reset("  ").unwrap();
    assert_eq!(
        (result.op.as_str(), result.error.as_str()),
        ("counter.reset", "invalid")
    );
}

#[test]
fn invalid_policy_retains_the_persisted_one() {
    let dir = TestBroker::new();
    let start = local(2025, 1, 1, 1, 0);
    let mut c = open(dir.path(), start);
    c.policy(POLICY_MANUAL).unwrap();
    assert!(c.policy("invalid").is_err());
    assert_eq!(c.snapshot().reset_policy, POLICY_MANUAL);

    let mut restarted = reopen(dir.path(), start, 1000);
    assert!(restarted.policy("invalid").is_err());
    assert_eq!(restarted.snapshot().reset_policy, POLICY_MANUAL);
}

#[test]
fn ride_is_the_initial_policy_and_reason() {
    let dir = TestBroker::new();
    let c = open(dir.path(), local(2025, 1, 1, 1, 0));
    let snap = c.snapshot();
    assert_eq!(
        (
            snap.reset_policy.as_str(),
            snap.reset_reason.as_str(),
            snap.status.as_str()
        ),
        (POLICY_RIDE, "initial", "idle")
    );
}

#[test]
fn checkpoint_survives_new_broker_and_reset_retry_does_not_reset_twice() {
    let broker = TestBroker::new();
    let now = local(2025, 1, 1, 1, 0);
    let mut counter = open(broker.path(), now);
    counter.policy(POLICY_MANUAL).unwrap();
    let (_, first) = counter.manual_reset("retry-after-reboot").unwrap();
    assert_eq!(first.status, "ok");
    counter.vehicle_state("ready-to-drive").unwrap();
    counter.odometer(1250).unwrap();
    counter.set_clock(now + 60);
    counter.vehicle_state("stand-by").unwrap();
    drop(counter);

    let restarted_socket = broker.dir.path().join("restarted.sock");
    TestBroker::serve(&restarted_socket, &broker.dir.path().join("settings.toml"));
    let mut counter = reopen(&restarted_socket, now + 100, 1250);
    let (snapshot, retried) = counter.manual_reset("retry-after-reboot").unwrap();
    assert_eq!(retried, first);
    assert_eq!(
        (
            snapshot.distance_m,
            snapshot.duration_s,
            snapshot.generation
        ),
        (250, 60, 1)
    );
    assert!(!broker.dir.path().join("trip-counter.json").exists());
}

#[test]
fn idle_checkpoint_does_not_persist_or_bump_updated_at() {
    struct CountingStore {
        saves: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }
    impl scootie_vehicle::trip::counter::Store for CountingStore {
        fn load(
            &mut self,
        ) -> Result<
            Option<scootie_vehicle::trip::counter::CounterState>,
            scootie_vehicle::trip::TripError,
        > {
            Ok(None)
        }
        fn save(
            &mut self,
            _state: &scootie_vehicle::trip::counter::CounterState,
        ) -> Result<(), scootie_vehicle::trip::TripError> {
            self.saves.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    let saves = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut c = Counter::new(Box::new(CountingStore {
        saves: saves.clone(),
    }))
    .unwrap();
    let t0 = local(2025, 1, 1, 1, 0);
    c.set_clock(t0);
    c.hydrate(1000, true).unwrap();
    let saves_after_hydrate = saves.load(std::sync::atomic::Ordering::SeqCst);
    let updated_before = c.snapshot().updated_at;

    c.set_clock(t0 + 30);
    assert!(!c.checkpoint().unwrap());
    assert_eq!(
        saves.load(std::sync::atomic::Ordering::SeqCst),
        saves_after_hydrate
    );
    assert_eq!(c.snapshot().updated_at, updated_before);

    c.vehicle_state("ready-to-drive").unwrap();
    let saves_after_start = saves.load(std::sync::atomic::Ordering::SeqCst);
    c.set_clock(t0 + 60);
    assert!(c.checkpoint().unwrap());
    assert_eq!(
        saves.load(std::sync::atomic::Ordering::SeqCst),
        saves_after_start + 1
    );
    assert_eq!(c.snapshot().duration_s, 30);
}
