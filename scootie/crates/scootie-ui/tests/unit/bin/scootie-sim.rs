use super::*;

#[test]
fn menu_hazards_roundtrip_through_the_private_vehicle_command_queue() {
    use scootie_bus::client::{Inbound, Notification};
    use scootie_ui::{Display, DisplayError, Service};
    struct Panel;
    impl Display for Panel {
        fn first_frame(&mut self) -> Result<(), DisplayError> {
            Ok(())
        }
        fn blackout(&mut self) -> Result<(), DisplayError> {
            Ok(())
        }
        fn backlight(&mut self, _: bool) -> Result<(), DisplayError> {
            Ok(())
        }
    }
    let tap = |svc: &mut Service, bus: &mut Client, input: &str| {
        for level in ["on", "off"] {
            svc.handle_inbound(
                bus,
                &mut Panel,
                Inbound::Notification(Notification::TopicEntry {
                    topic: "buttons".into(),
                    seq: 1,
                    payload: format!("{input}:{level}").into_bytes(),
                }),
            )
            .unwrap();
        }
    };
    let (_session, socket) = Session::start().unwrap();
    let mut bus = Client::connect(&socket).unwrap();
    apply(&mut bus, Sim::new().preset("parked").ops()).unwrap();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut Panel, 0).unwrap();
    svc.pump(&mut bus, &mut Panel).unwrap();
    assert!(svc.open_menu());
    for _ in 0..svc.menu().items().len() {
        if svc.menu().items()[svc.menu().selected()].id == "hazard_lights" {
            break;
        }
        tap(&mut svc, &mut bus, "brake:left");
    }
    assert_eq!(
        svc.menu().items()[svc.menu().selected()].id,
        "hazard_lights"
    );
    assert_eq!(svc.menu_value("hazard_lights"), "Off");
    // Invalid vehicle commands are ignored, as on the real service.
    bus.queue_send("scooter:blinker", b"invalid").unwrap();
    for (state, value) in [("both", "On"), ("off", "Off")] {
        tap(&mut svc, &mut bus, "brake:right");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            svc.pump(&mut bus, &mut Panel).unwrap();
            if svc.menu_value("hazard_lights") == value {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "menu never became {value}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            field_text(&bus.state_get(StateKey::Vehicle).unwrap(), "blinker:state").as_deref(),
            Some(state)
        );
    }
}

#[test]
fn attached_controls_leave_vehicle_command_queues_to_the_owner() {
    let directory =
        std::env::temp_dir().join(format!("scootie-sim-attached-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let socket = directory.join("bus.sock");
    let broker = Arc::new(Broker::new(Schema::load(), directory.join("settings.toml")));
    let listener = broker::bind(&socket).unwrap();
    std::thread::spawn(move || broker::serve(broker, listener).unwrap());
    // This is the --socket branch: a client and controls, no owned Session.
    let mut controls = Controls {
        bus: Client::connect(&socket).unwrap(),
        socket,
        drive: None,
        route: false,
        target: 25.0,
    };
    controls.bus.queue_send("scooter:blinker", b"both").unwrap();
    controls.run("speed 12").unwrap();
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(
        controls.bus.queue_receive("scooter:blinker", 0).unwrap(),
        Some(b"both".to_vec())
    );
    assert_eq!(
        field_text(
            &controls.bus.state_get(StateKey::Vehicle).unwrap(),
            "blinker:state"
        ),
        None
    );
    drop(controls);
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn route_controls_pause_resume_and_rewind_the_broker_position() {
    use scootie_bus::state_keys_capnp::StateKey;
    let (session, socket) = Session::start().unwrap();
    let mut controls = Controls {
        bus: Client::connect(&socket).unwrap(),
        socket,
        drive: None,
        route: false,
        target: 25.0,
    };
    controls.run("preset ready").unwrap();
    controls.run("route berlin").unwrap();
    let position = |controls: &mut Controls| {
        let gps = controls.bus.state_get(StateKey::Gps).unwrap();
        (field_text(&gps, "latitude"), field_text(&gps, "longitude"))
    };
    let start = position(&mut controls);
    assert!(start.0.is_some() && start.1.is_some());
    controls.run("autodrive 25").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while position(&mut controls) == start {
        assert!(std::time::Instant::now() < deadline, "route never advanced");
        std::thread::sleep(Duration::from_millis(20));
    }
    controls.run("pause").unwrap();
    while controls
        .drive
        .as_ref()
        .unwrap()
        .running
        .load(Ordering::Relaxed)
    {
        assert!(std::time::Instant::now() < deadline, "pause not applied");
        std::thread::sleep(Duration::from_millis(10));
    }
    let paused = position(&mut controls);
    std::thread::sleep(Duration::from_millis(350));
    assert_eq!(position(&mut controls), paused);
    assert_eq!(
        field_int(
            &controls.bus.state_get(StateKey::EngineEcu).unwrap(),
            "speed"
        ),
        Some(0)
    );
    controls.run("resume").unwrap();
    while position(&mut controls) == paused {
        assert!(
            std::time::Instant::now() < deadline,
            "resume never advanced"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    controls.run("reset").unwrap();
    while position(&mut controls) != start {
        assert!(std::time::Instant::now() < deadline, "reset never rewound");
        std::thread::sleep(Duration::from_millis(10));
    }
    controls.run("preset parked").unwrap();
    assert!(controls.drive.is_none());
    drop(controls);
    drop(session);
}

#[test]
fn private_broker_seeds_controls_and_cleans_up_without_an_external_process() {
    let (session, socket) = Session::start().unwrap();
    let directory = session.directory.clone();
    let mut controls = Controls {
        bus: Client::connect(&socket).unwrap(),
        socket,
        drive: None,
        route: false,
        target: 25.0,
    };
    controls.run("preset driving").unwrap();
    assert!(controls.drive.is_some());
    // A reset must join auto-drive before writing its stationary state.
    controls.run("preset parked").unwrap();
    assert!(controls.drive.is_none());
    assert_eq!(
        field_int(
            &controls.bus.state_get(StateKey::EngineEcu).unwrap(),
            "speed"
        ),
        Some(0)
    );
    assert_eq!(
        field_text(&controls.bus.state_get(StateKey::Vehicle).unwrap(), "state").as_deref(),
        Some("parked")
    );
    controls.run("roadmode overspeed").unwrap();
    controls.run("preset charging").unwrap();
    assert_eq!(
        scootie_ui::viewmodel::field_bool(
            &controls.bus.state_get(StateKey::Battery0).unwrap(),
            "charging"
        ),
        Some(true)
    );
    controls.run("preset ready").unwrap();
    assert_eq!(
        scootie_ui::viewmodel::field_bool(
            &controls.bus.state_get(StateKey::Battery0).unwrap(),
            "charging"
        ),
        Some(false)
    );
    drop(controls);
    drop(session);
    assert!(!directory.exists(), "owned session files must be removed");
}
