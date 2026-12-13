use super::*;

/// The shipped binary seeds the wall before `start` and again every tick.
/// This is the regression: with `Service::new`'s wall 0 left unseeded, the
/// clock reads uptime and never passes the image build floor.
#[test]
fn sync_wall_seeds_a_real_reading_over_the_zero_default() {
    let mut svc = Service::new(ServiceConfig::default());
    assert_eq!(svc.wall_ms(), 0);
    sync_wall(&mut svc);
    assert!(
        svc.wall_ms() >= 1_600_000_000_000,
        "wall {} is not a plausible date",
        svc.wall_ms()
    );
    // A later tick keeps tracking the real clock, not a frozen value.
    let first = svc.wall_ms();
    sync_wall(&mut svc);
    assert!(svc.wall_ms() >= first);
}

#[test]
fn an_idle_loop_sleeps_up_to_idle_cap() {
    // Nothing armed: sleep up to the 60 s idle cap (WakePipe wakes earlier on bus events).
    assert_eq!(sleep_budget(None, 1_000, IDLE_CAP_MS), 60_000);
    assert_eq!(sleep_budget(Some(120_000), 1_000, IDLE_CAP_MS), 60_000);
    // A hibernation-prep/recheck deadline still fires on time.
    assert_eq!(sleep_budget(Some(1_200), 1_000, IDLE_CAP_MS), 200);
    assert_eq!(sleep_budget(Some(900), 1_000, IDLE_CAP_MS), 1);
}

#[test]
fn boottime_clock_tracks_suspend_inclusive_clock() {
    assert!(
        boot_elapsed_ms().is_some(),
        "CLOCK_BOOTTIME should be available on Linux"
    );
    let clock = BoottimeClock::start();
    let t0 = clock.elapsed_ms();
    std::thread::sleep(Duration::from_millis(5));
    let t1 = clock.elapsed_ms();
    assert!(t1 >= t0, "CLOCK_BOOTTIME went backwards: {t0} -> {t1}");
}

#[test]
fn live_bus_mirrors_watched_state_and_inhibitors_and_fails_closed_when_stopped() {
    use crate::bus::{live_bus_builder, SET_POWER_INHIBITS};
    use scootie_bus::broker::{bind, serve, Broker, Val};
    use scootie_bus::client::Client;
    use scootie_bus::settings::Schema;
    use scootie_bus::state_keys_capnp::StateKey;
    use std::sync::Arc;

    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("bus.sock");
    let broker = Broker::new(Schema::load(), dir.path().join("settings.toml"));
    broker.seed_settings().unwrap();
    let listener = bind(&socket).unwrap();
    let broker = Arc::new(broker);
    std::thread::spawn(move || {
        let _ = serve(broker, listener);
    });

    let mut peer = Client::connect(&socket).expect("peer connect");
    peer.state_push(
        StateKey::Vehicle,
        &[("state".into(), Val::Text("parked".into()))],
    )
    .unwrap();
    peer.state_push(
        StateKey::Gps,
        &[("synced-at".into(), Val::Text("1700000000".into()))],
    )
    .unwrap();
    peer.state_push(
        StateKey::Clock,
        &[("source".into(), Val::Text("ntp".into()))],
    )
    .unwrap();
    peer.set_add(SET_POWER_INHIBITS, "scootie-modem").unwrap();

    let mut live = live_bus_builder().connect(&socket).expect("live connect");
    assert!(
        live.mirror().is_connected(),
        "mirror should seed on connect"
    );
    assert_eq!(
        live.state_get(StateKey::Vehicle)
            .unwrap()
            .get("state")
            .map(ToString::to_string)
            .as_deref(),
        Some("parked")
    );
    assert_eq!(
        live.state_get(StateKey::Gps)
            .unwrap()
            .get("synced-at")
            .map(ToString::to_string)
            .as_deref(),
        Some("1700000000")
    );
    assert_eq!(
        live.state_get(StateKey::Clock)
            .unwrap()
            .get("source")
            .map(ToString::to_string)
            .as_deref(),
        Some("ntp")
    );
    assert_eq!(
        live.set_all(SET_POWER_INHIBITS).unwrap(),
        vec!["scootie-modem".to_string()]
    );

    // Push update from peer wakes `wait_change` and updates in-memory mirror.
    let gen0 = live.generation();
    peer.state_push(
        StateKey::Vehicle,
        &[("state".into(), Val::Text("stand-by".into()))],
    )
    .unwrap();
    let gen1 = live.wait_change(gen0, Duration::from_secs(2));
    assert_ne!(gen1, gen0, "wait_change should wake on state delta");
    assert_eq!(
        live.state_get(StateKey::Vehicle)
            .unwrap()
            .get("state")
            .map(ToString::to_string)
            .as_deref(),
        Some("stand-by")
    );

    // QueueSend on Q_POWER / Q_GOVERNOR wakes `wait_change` and marks dirty queues.
    let gen1 = live.generation();
    peer.queue_send(crate::bus::Q_POWER, b"run").unwrap();
    let gen2 = live.wait_change(gen1, Duration::from_secs(2));
    assert_ne!(gen2, gen1, "wait_change should wake on Q_POWER QueueReady");
    let dirty_q = live.take_dirty_queues();
    assert!(
        dirty_q.contains(crate::bus::Q_POWER),
        "Q_POWER must be in dirty queues: {dirty_q:?}"
    );
    assert_eq!(
        live.queue_try_receive(crate::bus::Q_POWER).unwrap(),
        Some(b"run".to_vec())
    );

    // Stopping the mirror must fail closed on watched reads & inhibitors.
    live.stop();
    assert!(
        live.set_all(SET_POWER_INHIBITS).is_err(),
        "disconnected mirror must not report empty inhibitor set"
    );
    assert!(live.state_get(StateKey::Vehicle).is_err());
}

#[test]
fn pump_skips_mirrored_reads_when_generation_is_unchanged_and_fetches_each_key_once() {
    use crate::bus::live_bus_builder;
    use crate::device::{PlatformError, PmDevice, PowerCmd};
    use scootie_bus::broker::{bind, serve, Broker, Hash, Val};
    use scootie_bus::client::Client;
    use scootie_bus::settings::Schema;
    use scootie_bus::state_keys_capnp::StateKey;
    use scootie_bus::{BusError, MirrorMeta, QueueBus, RpcBus, SetBus, StateBus};
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;

    struct CountingBus<B> {
        inner: B,
        gets: BTreeMap<StateKey, usize>,
    }
    impl<B: StateBus> StateBus for CountingBus<B> {
        fn state_get(&mut self, key: StateKey) -> Result<Hash, BusError> {
            *self.gets.entry(key).or_insert(0) += 1;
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
    impl<B: QueueBus> QueueBus for CountingBus<B> {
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
    impl<B: SetBus> SetBus for CountingBus<B> {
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
            self.inner.set_all(set)
        }
    }
    impl<B: RpcBus> RpcBus for CountingBus<B> {
        fn rpc_call(
            &mut self,
            method: &str,
            payload: &[u8],
            deadline_ms: u64,
        ) -> Result<Vec<u8>, BusError> {
            self.inner.rpc_call(method, payload, deadline_ms)
        }
    }
    impl<B: MirrorMeta> MirrorMeta for CountingBus<B> {
        fn take_dirty_queues(&mut self) -> Option<BTreeSet<String>> {
            self.inner.take_dirty_queues()
        }
        fn mirror_generation(&self) -> u64 {
            self.inner.mirror_generation()
        }
    }

    #[derive(Default)]
    struct DummyDev;
    impl PmDevice for DummyDev {
        fn power(&mut self, _cmd: PowerCmd) -> Result<Option<String>, PlatformError> {
            Ok(Some("45".into()))
        }
        fn set_governor(&mut self, _governor: &str) -> Result<(), PlatformError> {
            Ok(())
        }
        fn enable_wakeup(&mut self, _tty: &str) -> Result<(), PlatformError> {
            Ok(())
        }
        fn write_marker(&mut self, _path: &str) -> Result<(), PlatformError> {
            Ok(())
        }
        fn take_marker(&mut self, _path: &str) -> Result<bool, PlatformError> {
            Ok(false)
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("bus.sock");
    let broker = Broker::new(Schema::load(), dir.path().join("settings.toml"));
    broker.seed_settings().unwrap();
    let listener = bind(&socket).unwrap();
    let broker = Arc::new(broker);
    std::thread::spawn(move || {
        let _ = serve(broker, listener);
    });

    let mut peer = Client::connect(&socket).expect("peer connect");
    peer.state_push(
        StateKey::Vehicle,
        &[("state".into(), Val::Text("parked".into()))],
    )
    .unwrap();
    let live = live_bus_builder().connect(&socket).expect("live connect");
    let mut bus = CountingBus {
        inner: live,
        gets: BTreeMap::new(),
    };
    let mut dev = DummyDev;
    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus, &mut dev).unwrap();
    bus.gets.clear();

    // First pump reads each watched StateKey at most once.
    svc.pump(&mut bus, &mut dev);
    for (key, count) in &bus.gets {
        assert!(
            *count <= 1,
            "StateKey::{key:?} fetched {count} times in a single pump()"
        );
    }
    assert!(!bus.gets.is_empty());

    // Subsequent pumps with unchanged mirror_generation() perform 0 state_get calls.
    bus.gets.clear();
    svc.pump(&mut bus, &mut dev);
    svc.pump(&mut bus, &mut dev);
    assert!(
        bus.gets.is_empty(),
        "expected 0 state_get calls when mirror_generation unchanged, got {:?}",
        bus.gets
    );

    // A broker update bumps generation and triggers a fresh pump read.
    let gen0 = bus.inner.generation();
    peer.state_push(
        StateKey::Battery0,
        &[("charge".into(), Val::Text("88".into()))],
    )
    .unwrap();
    assert_ne!(bus.inner.wait_change(gen0, Duration::from_secs(2)), gen0);
    svc.pump(&mut bus, &mut dev);
    assert_eq!(bus.gets.get(&StateKey::Battery0).copied(), Some(1));

    bus.inner.stop();
}
