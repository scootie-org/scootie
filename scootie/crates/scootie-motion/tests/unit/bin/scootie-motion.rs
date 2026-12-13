use super::*;

#[test]
fn an_idle_loop_sleeps_at_least_500_ms() {
    // No telemetry/interrupt/settle deadline: sleep up to the 500 ms idle cap.
    assert_eq!(sleep_budget(None, 1_000, IDLE_CAP_MS), 500);
    assert_eq!(sleep_budget(Some(60_000), 1_000, IDLE_CAP_MS), 500);
    // The 10 Hz sensor publish is real work, not an idle tick.
    assert_eq!(sleep_budget(Some(1_100), 1_000, IDLE_CAP_MS), 100);
    // An apply-settle boundary still fires on time.
    assert_eq!(sleep_budget(Some(1_040), 1_000, IDLE_CAP_MS), 40);
}

#[test]
fn sync_wall_seeds_unix_epoch_ms() {
    let mut svc = Service::new(ServiceConfig::default());
    assert_eq!(svc.wall_ms(), 0);
    sync_wall(&mut svc);
    assert!(
        svc.wall_ms() >= 1_600_000_000_000,
        "wall_ms {} is not a plausible Unix epoch ms",
        svc.wall_ms()
    );
}

#[test]
fn live_bus_mirrors_alarm_and_power_manager_without_polling() {
    use scootie_bus::broker::{bind, serve, Broker, Val};
    use scootie_bus::client::Client;
    use scootie_bus::settings::Schema;
    use scootie_bus::state_keys_capnp::StateKey;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "scootie-motion-live-bus-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("bus.sock");
    let broker = Broker::new(Schema::load(), dir.join("settings.toml"));
    broker.seed_settings().unwrap();
    let listener = bind(&socket).unwrap();
    let broker = Arc::new(broker);
    std::thread::spawn(move || {
        let _ = serve(broker, listener);
    });

    let mut peer = Client::connect(&socket).expect("peer connect");
    peer.state_push(
        StateKey::Alarm,
        &[("status".into(), Val::Text("disarmed".into()))],
    )
    .unwrap();
    peer.state_push(
        StateKey::PowerManager,
        &[("state".into(), Val::Text("running".into()))],
    )
    .unwrap();

    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&wakes);
    let mut live = live_bus_builder()
        .wake(Arc::new(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
        }))
        .connect(&socket)
        .expect("live connect");
    assert!(live.mirror().is_connected());

    assert_eq!(
        live.state_get(StateKey::Alarm)
            .unwrap()
            .get("status")
            .map(ToString::to_string)
            .as_deref(),
        Some("disarmed")
    );
    assert_eq!(
        live.state_get(StateKey::PowerManager)
            .unwrap()
            .get("state")
            .map(ToString::to_string)
            .as_deref(),
        Some("running")
    );

    let gen0 = live.generation();
    peer.state_push(
        StateKey::Alarm,
        &[("status".into(), Val::Text("armed".into()))],
    )
    .unwrap();
    let gen1 = live.wait_change(gen0, Duration::from_secs(2));
    assert_ne!(gen1, gen0, "mirror must receive pushed alarm delta");
    assert!(wakes.load(Ordering::SeqCst) > 0);
    assert_eq!(
        live.state_get(StateKey::Alarm)
            .unwrap()
            .get("status")
            .map(ToString::to_string)
            .as_deref(),
        Some("armed")
    );

    live.stop();
    assert!(live.state_get(StateKey::Alarm).is_err());
    assert!(live.state_get(StateKey::PowerManager).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn prepare_hibernation_rpc_serves_and_replies_on_single_command_connection() {
    use crate::profile::InterruptPin;
    use scootie_bus::broker::{bind, serve, Broker};
    use scootie_bus::client::Client;
    use scootie_bus::settings::Schema;
    use std::sync::Arc;
    use std::time::Duration;

    #[derive(Default)]
    struct DummyImu;
    impl Imu for DummyImu {
        fn unbind_kernel_driver(&mut self) -> Result<(), ImuError> {
            Ok(())
        }
        fn init(&mut self) -> Result<(), ImuError> {
            Ok(())
        }
        fn soft_reset(&mut self) -> Result<(), ImuError> {
            Ok(())
        }
        fn configure_gyro(&mut self) -> Result<(), ImuError> {
            Ok(())
        }
        fn calibrate_gyro(&mut self, _samples: u32) -> Result<(), ImuError> {
            Ok(())
        }
        fn read_accel(&mut self) -> Result<[i16; 3], ImuError> {
            Ok([0, 0, 1024])
        }
        fn read_gyro(&mut self) -> Result<[i16; 3], ImuError> {
            Ok([0, 0, 0])
        }
        fn read_mag(&mut self) -> Result<[i16; 3], ImuError> {
            Ok([100, 0, 0])
        }
        fn set_bandwidth(&mut self, _bw: u8) -> Result<(), ImuError> {
            Ok(())
        }
        fn disable_any_motion(&mut self) -> Result<(), ImuError> {
            Ok(())
        }
        fn enable_any_motion(&mut self, _threshold: u8, _duration: u8) -> Result<(), ImuError> {
            Ok(())
        }
        fn disable_slow_no_motion(&mut self) -> Result<(), ImuError> {
            Ok(())
        }
        fn configure_slow_no_motion(
            &mut self,
            _threshold: u8,
            _duration: u8,
        ) -> Result<(), ImuError> {
            Ok(())
        }
        fn enable_slow_no_motion(&mut self, _on: bool) -> Result<(), ImuError> {
            Ok(())
        }
        fn configure_interrupt_pins(
            &mut self,
            _pin: InterruptPin,
            _latched: bool,
        ) -> Result<(), ImuError> {
            Ok(())
        }
        fn disable_interrupt_mapping(&mut self) -> Result<(), ImuError> {
            Ok(())
        }
        fn map_any_motion_to_pins(&mut self, _pin: InterruptPin) -> Result<(), ImuError> {
            Ok(())
        }
        fn map_slow_motion_to_pins(&mut self, _pin: InterruptPin) -> Result<(), ImuError> {
            Ok(())
        }
        fn read_int_status_0(&mut self) -> Result<u8, ImuError> {
            Ok(0)
        }
        fn clear_latched_interrupt(&mut self) -> Result<(), ImuError> {
            Ok(())
        }
        fn int_edge_pending(&mut self) -> bool {
            false
        }
        fn suspend_aux_sensors(&mut self) -> Result<(), ImuError> {
            Ok(())
        }
        fn resume_aux_sensors(&mut self) -> Result<(), ImuError> {
            Ok(())
        }
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "scootie-motion-rpc-single-conn-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("bus.sock");
    let broker = Arc::new(Broker::new(Schema::load(), dir.join("settings.toml")));
    broker.seed_settings().unwrap();
    let listener = bind(&socket).unwrap();
    std::thread::spawn(move || {
        let _ = serve(broker, listener);
    });

    let stop = StopHandle::new().unwrap();
    let wake = WakePipe::new().unwrap();
    let mut bus = live_bus_builder()
        .wake(wake.wake_callback())
        .stop(stop.clone())
        .connect(&socket)
        .expect("live connect");
    let mut svc = Service::new(ServiceConfig::default());
    let mut imu = DummyImu;

    svc.start(&mut bus, &mut imu);
    // Complete initial Idle settle (100 ms) so the chip is ready.
    svc.advance_to(150, &mut bus, &mut imu);

    let caller_sock = socket.clone();
    let caller = std::thread::spawn(move || {
        let mut client = Client::connect(&caller_sock).expect("caller connect");
        let first = client
            .rpc_call(
                rpc::METHOD_PREPARE_HIBERNATION,
                br#"{"profile":"armed-hibernation"}"#,
                3_000,
            )
            .expect("first prepare-hibernation RPC must succeed");
        let second = client
            .rpc_call(
                rpc::METHOD_PREPARE_HIBERNATION,
                br#"{"profile":"armed-hibernation"}"#,
                3_000,
            )
            .expect("idempotent second prepare-hibernation RPC must succeed");
        (first, second)
    });

    let start = Instant::now();
    let deadline = start + Duration::from_secs(3);
    while !caller.is_finished() && Instant::now() < deadline {
        let now = 150 + start.elapsed().as_millis() as u64;
        svc.drain_rpcs(&mut bus, &mut imu);
        svc.advance_to(now, &mut bus, &mut imu);
        svc.pump(&mut bus, &mut imu);
        svc.drain_rpcs(&mut bus, &mut imu);
        let wait_ms = sleep_budget(
            svc.next_deadline(),
            150 + start.elapsed().as_millis() as u64,
            IDLE_CAP_MS,
        );
        let extra = bus.cmd_raw_fd().into_iter().collect::<Vec<_>>();
        let mask = poll_wait(&extra, wake.raw_fd(), stop.raw_fd(), wait_ms.min(25));
        if (mask & scootie_bus::sys::POLL_WAKE) != 0 {
            wake.drain();
        }
    }

    let (first, second) = caller.join().expect("caller thread joined");
    let first_str = String::from_utf8(first).unwrap();
    let second_str = String::from_utf8(second).unwrap();
    assert!(
        first_str.contains("\"programmed\":true"),
        "expected programmed:true on first reply, got {first_str}"
    );
    assert!(
        second_str.contains("\"programmed\":true"),
        "expected programmed:true on second reply, got {second_str}"
    );
    assert_eq!(svc.current_profile(), Some(Profile::ArmedHibernation));

    stop.stop();
    bus.stop();
    drop(bus);
    drop(wake);
    let _ = std::fs::remove_dir_all(&dir);
}
