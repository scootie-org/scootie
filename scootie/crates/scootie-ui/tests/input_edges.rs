//! The dashboard's input is **event-driven** (`scootie-vehicle`'s `buttons`
//! topic), not sampled off the `vehicle` hash.
//!
//! Both tests drive the shipped [`Service`] against a **real** `scootie-broker`
//! (in-process, via [`scootie_bus::broker`]) over its own bus connection — nothing
//! about the system under test is mocked:
//!
//! * [`a_sub_second_brake_double_tap_opens_the_menu`] publishes the four
//!   `buttons` edges of a sub-second double-tap and applies them **as the reader
//!   thread would** (immediately, in arrival order) — the menu opens.
//! * [`dropping_the_edge_subscription_loses_the_sub_second_tap`] is the
//!   mutation control: the same four edges go on the wire and the hash level
//!   is pushed the way the vehicle service does, but the service never consumes
//!   the topic — so the only input path is the ~600 ms hash pump, which samples
//!   the tap away. The menu does **not** open.
//!
//! The asserted screen ids are literals from `ui/main.slint` (1 = cluster,
//! 2 = menu), so a wrong `Screen` mapping cannot make the test pass.

use scootie_bus::state_keys_capnp::StateKey;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use scootie_bus::broker::{self, Broker, Val};
use scootie_bus::client::{Client, Inbound};
use scootie_bus::settings::Schema;

use scootie_ui::{Display, DisplayError, Service};

/// `cluster` and `menu` in `ui/main.slint` / `Screen::index`.
const CLUSTER: i32 = 1;
const MENU: i32 = 2;

/// The `buttons` topic `scootie-vehicle` publishes button edges on.
const TOPIC_BUTTONS: &str = "buttons";

/// A display that does nothing but accept the calls (the panel is the Slint
/// window on the target; here only the service's *state machine* is under test).
struct NullDisplay;

impl Display for NullDisplay {
    fn first_frame(&mut self) -> Result<(), DisplayError> {
        Ok(())
    }
    fn blackout(&mut self) -> Result<(), DisplayError> {
        Ok(())
    }
    fn backlight(&mut self, _on: bool) -> Result<(), DisplayError> {
        Ok(())
    }
}

/// A real broker on a temp socket with onboarding already completed, plus a client connected to it.
fn start_broker(tag: &str) -> (PathBuf, Client) {
    let (sock, mut client) = start_broker_raw(tag);
    client
        .state_push(
            StateKey::Settings,
            &[(
                "scooter.onboarding-completed".into(),
                Val::Text("true".into()),
            )],
        )
        .expect("mark onboarding completed for post-onboarding test");
    (sock, client)
}

/// Register a lightweight in-test RPC handler for `navigation.destination.set`
/// and `navigation.destination.clear` (hosted by `scootie-vehicle` in
/// production), projecting the JSON `{lat, lon, label}` payload onto
/// `StateKey::Navigation`.
fn spawn_nav_rpc_stub(sock: &std::path::Path) {
    let mut rpc = Client::connect(sock).expect("connect nav rpc stub");
    rpc.rpc_register("navigation.destination.set")
        .expect("register navigation.destination.set");
    rpc.rpc_register("navigation.destination.clear")
        .expect("register navigation.destination.clear");
    let mut writer = Client::connect(sock).expect("connect nav state writer");
    std::thread::spawn(move || loop {
        match rpc.read() {
            Ok(Inbound::Invoke(inv)) => {
                let res = match inv.method.as_str() {
                    "navigation.destination.set" => {
                        serde_json::from_slice::<serde_json::Value>(&inv.payload)
                            .map_err(|e| e.to_string())
                            .and_then(|v| {
                                let lat = v
                                    .get("lat")
                                    .and_then(|n| n.as_f64())
                                    .ok_or_else(|| "missing lat".to_string())?;
                                let lon = v
                                    .get("lon")
                                    .and_then(|n| n.as_f64())
                                    .ok_or_else(|| "missing lon".to_string())?;
                                let label = v
                                    .get("label")
                                    .and_then(|s| s.as_str())
                                    .unwrap_or_default()
                                    .to_string();
                                let fields = vec![
                                    (
                                        "destination".into(),
                                        Val::Text(format!("{lat:.6},{lon:.6}")),
                                    ),
                                    ("latitude".into(), Val::Text(format!("{lat:.6}"))),
                                    ("longitude".into(), Val::Text(format!("{lon:.6}"))),
                                    ("address".into(), Val::Text(label)),
                                ];
                                writer
                                    .state_push(StateKey::Navigation, &fields)
                                    .map_err(|e| e.to_string())
                            })
                    }
                    "navigation.destination.clear" => {
                        let fields = vec![
                            ("destination".into(), Val::Text(String::new())),
                            ("latitude".into(), Val::Text(String::new())),
                            ("longitude".into(), Val::Text(String::new())),
                            ("address".into(), Val::Text(String::new())),
                        ];
                        writer
                            .state_push(StateKey::Navigation, &fields)
                            .map_err(|e| e.to_string())
                    }
                    other => Err(format!("unknown method: {other}")),
                };
                let _ = match res {
                    Ok(_) => rpc.rpc_reply(inv.call_id, b"{}", ""),
                    Err(e) => rpc.rpc_reply(inv.call_id, &[], &e),
                };
            }
            Ok(Inbound::Notification(_) | Inbound::Response(_)) => {}
            Err(scootie_bus::BusError::Idle) => {}
            Err(_) => break,
        }
    });
}

/// A real broker with fresh factory-default settings (`scooter.onboarding-completed = false`).
fn start_broker_raw(tag: &str) -> (PathBuf, Client) {
    let dir = std::env::temp_dir().join(format!("scootie-ui-edges-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sock = dir.join("bus.sock");

    let broker = Arc::new(Broker::new(Schema::load(), dir.join("settings.toml")));
    broker.seed_settings().expect("seed settings");
    let listener = broker::bind(&sock).expect("bind bus socket");
    std::thread::spawn(move || {
        let _ = broker::serve(broker, listener);
    });

    // `bind` already guarantees nothing answers, so the first client to win the
    // race is ours.
    let client = loop {
        match Client::connect(&sock) {
            Ok(c) => break c,
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    };
    (sock, client)
}

/// Boot the service to the cluster surface with the scooter parked — the state
/// in which the left-brake double-tap opens the menu (`dispatch_gestures`).
fn boot_to_cluster(svc: &mut Service, bus: &mut Client, dev: &mut NullDisplay) {
    // The cluster is the first frame: `start` is already the booted state.
    svc.start(bus, dev, 0).expect("start");
    assert_eq!(svc.screen().index(), CLUSTER, "booted to the cluster");
}

/// Park the vehicle through a second client (the vehicle service's write).
fn park(bus: &mut Client) {
    bus.state_push(
        StateKey::Vehicle,
        &[("state".to_string(), Val::Text("parked".into()))],
    )
    .expect("push vehicle.state");
}

/// The four edges of a sub-second double-tap, as `publish_input_level` emits
/// them (`"<input>:on"` / `"<input>:off"`), published back to back.
fn publish_double_tap(bus: &mut Client) {
    for wire in [
        "brake:left:on",
        "brake:left:off",
        "brake:left:on",
        "brake:left:off",
    ] {
        // `scootie-vehicle` writes the hash level *and* publishes the edge; the
        // hash write is what a sampling state poll would read.
        let on = wire.ends_with(":on");
        bus.state_push(
            StateKey::Vehicle,
            &[(
                "brake:left".to_string(),
                Val::Text(if on { "on" } else { "off" }.into()),
            )],
        )
        .expect("push brake:left level");
        bus.topic_publish(TOPIC_BUTTONS, wire.as_bytes(), 32)
            .expect("publish button edge");
    }
}

#[test]
fn a_sub_second_brake_double_tap_opens_the_menu() {
    let (_sock, mut bus) = start_broker("open");
    let mut publisher = Client::connect(&_sock).unwrap();
    let mut dev = NullDisplay;
    let mut svc = Service::new();

    boot_to_cluster(&mut svc, &mut bus, &mut dev);
    // The reader connection owns the subscription (the shipped binary pattern).
    svc.subscribe(&mut bus).expect("subscribe buttons");
    park(&mut publisher);
    svc.advance_to(2_600, &mut bus, &mut dev)
        .expect("pump state");

    publish_double_tap(&mut publisher);

    // Apply the edges the moment they arrive, exactly as the reader thread's
    // drain does — *not* waiting for the next ~600 ms pump.
    for _ in 0..4 {
        let n = bus.next_notification().expect("button edge");
        svc.handle_inbound(&mut bus, &mut dev, Inbound::Notification(n))
            .expect("handle edge");
    }

    // The UI-side trace (visible with `-- --nocapture`): the subscribe, the four
    // edges, and the menu open they caused.
    for note in svc.journal() {
        println!("ui-input trace: {note}");
    }
    assert_eq!(
        svc.screen().index(),
        MENU,
        "the sub-second brake double-tap opened the menu; journal={:?}",
        svc.journal()
    );
    assert!(
        svc.journal()
            .iter()
            .any(|s| s == "menu:open (brake:left:double-tap)"),
        "the double-tap gesture fired: {:?}",
        svc.journal()
    );
}

/// Mutation control: drop the edge subscription and the sub-second tap is lost
/// — the hash pump samples both `on` and `off` between passes and sees neither edge.
#[test]
fn dropping_the_edge_subscription_loses_the_sub_second_tap() {
    let (_sock, mut bus) = start_broker("lost");
    let mut publisher = Client::connect(&_sock).unwrap();
    let mut dev = NullDisplay;
    let mut svc = Service::new();

    boot_to_cluster(&mut svc, &mut bus, &mut dev);
    // NO subscribe: polling-only path without edge delivery.
    park(&mut publisher);
    svc.advance_to(2_600, &mut bus, &mut dev)
        .expect("pump state");

    // The same four edges go on the wire — but nothing consumes the topic.
    publish_double_tap(&mut publisher);

    // The next pump, one sampling interval later, reads only the final `off`:
    // no `on → off → on → off` transition is ever seen.
    svc.advance_to(3_200, &mut bus, &mut dev)
        .expect("pump state");

    assert_eq!(
        svc.screen().index(),
        CLUSTER,
        "without the topic the sub-second tap is lost; journal={:?}",
        svc.journal()
    );
    assert!(
        !svc.journal()
            .iter()
            .any(|s| s.starts_with("bus:topic:buttons")),
        "the topic was never consumed: {:?}",
        svc.journal()
    );
}

// --------------------------------------------------------- the boot contract

/// A display that records which panel calls the service actually made, so the
/// "the cluster is the first frame, exactly once" claim is checked against the
/// panel, not the state.
#[derive(Default)]
struct RecordingDisplay {
    frames: usize,
}

impl Display for RecordingDisplay {
    fn first_frame(&mut self) -> Result<(), DisplayError> {
        self.frames += 1;
        Ok(())
    }
    fn blackout(&mut self) -> Result<(), DisplayError> {
        Ok(())
    }
    fn backlight(&mut self, _on: bool) -> Result<(), DisplayError> {
        Ok(())
    }
}

/// Boot contract: the cluster is the first frame, `first_frame` is called
/// exactly once, and there is no splash or boot deadline. Advancing time must
/// not paint another first frame.
#[test]
fn the_cluster_is_the_first_frame_and_there_is_no_splash_phase() {
    let (_sock, mut bus) = start_broker("boot-contract");
    let mut dev = RecordingDisplay::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut dev, 0).expect("start");
    assert!(matches!(svc.phase(), scootie_ui::Phase::Running));
    assert_eq!(
        svc.screen().index(),
        CLUSTER,
        "the cluster is the first screen"
    );
    assert_eq!(dev.frames, 1, "first_frame must be called exactly once");
    svc.pump(&mut bus, &mut dev).expect("pump");
    assert_eq!(dev.frames, 1, "a pump must not paint another frame");
    svc.advance_to(3_000, &mut bus, &mut dev).expect("advance");
    assert_eq!(dev.frames, 1, "no later time may produce a splash handover");
    assert_eq!(svc.screen().index(), CLUSTER);
    assert_eq!(svc.phase(), scootie_ui::Phase::Running);
}

/// ECU notifications can be partial and stale by the time the event loop
/// handles them. The fast path must read the latest full hash without waiting
/// for the periodic service pump or losing corrected speed/regen availability.
#[test]
fn telemetry_refresh_reads_current_complete_state_without_advancing_clock() {
    let (sock, mut bus) = start_broker("telemetry");
    let mut publisher = Client::connect(&sock).unwrap();
    let mut subscriber = Client::connect(&sock).unwrap();
    subscriber.state_subscribe(StateKey::EngineEcu, "").unwrap();
    park(&mut publisher);
    publisher
        .state_push(
            StateKey::EngineEcu,
            &[
                ("corrected-speed".into(), Val::Text("0".into())),
                ("speed".into(), Val::Text("0".into())),
                ("odometer".into(), Val::Int(12_300)),
            ],
        )
        .unwrap();
    let mut svc = Service::new();
    let mut dev = NullDisplay;
    svc.start(&mut bus, &mut dev, 0).unwrap();
    svc.pump(&mut bus, &mut dev).unwrap();
    let now = svc.now_ms();
    assert!(svc.cluster().parked());
    assert_eq!(svc.cluster().drive.speed_kmh, 0);
    // Two writes occur before the earlier notification is handled.
    publisher
        .state_push(
            StateKey::EngineEcu,
            &[("corrected-speed".into(), Val::Text("21".into()))],
        )
        .unwrap();
    publisher
        .state_push(
            StateKey::EngineEcu,
            &[
                ("corrected-speed".into(), Val::Text("37".into())),
                ("power".into(), Val::Int(1_250_000)),
            ],
        )
        .unwrap();
    assert!(matches!(
        subscriber.read().unwrap(),
        Inbound::Notification(_)
    ));
    svc.refresh_engine(&mut bus).unwrap();
    assert_eq!(svc.cluster().drive.speed_kmh, 37);
    assert_eq!(svc.cluster().drive.power_w, 1250);
    assert_eq!(svc.cluster().drive.odometer_m, 12_300);
    // A raw-speed-only delta must not displace the retained corrected speed.
    publisher
        .state_push(
            StateKey::EngineEcu,
            &[
                ("speed".into(), Val::Text("99".into())),
                ("power".into(), Val::Int(-300_000)),
            ],
        )
        .unwrap();
    svc.refresh_engine(&mut bus).unwrap();
    assert_eq!(svc.cluster().drive.speed_kmh, 37);
    assert_eq!(svc.cluster().drive.power_w, -300);
    assert_eq!(svc.cluster().drive.odometer_m, 12_300);
    assert_eq!(svc.now_ms(), now, "telemetry does not await the next pump");
}

/// The reader must recover through read() alone: it never makes status RPCs
/// or constructs a replacement Client. Break only its socket, as a DBC bridge
/// outage does, while the real broker and main UI connection remain alive.
#[test]
fn persistent_reader_restores_buttons_and_telemetry_after_transport_loss() {
    use scootie_bus::client::Notification;
    use std::net::Shutdown;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::mpsc;
    use std::time::Instant;

    let (sock, mut bus) = start_broker("reader-reconnect");
    let mut publisher = Client::connect(&sock).unwrap();
    let proxy_path = sock.with_file_name("reader.sock");
    let listener = UnixListener::bind(&proxy_path).unwrap();
    let (connections, accepted) = mpsc::channel();
    let proxy = std::thread::spawn(move || {
        // Two real connections: the initial session and the recovered one.
        for _ in 0..2 {
            let (mut downstream, _) = listener.accept().unwrap();
            let mut upstream = UnixStream::connect(&sock).unwrap();
            connections
                .send((
                    downstream.try_clone().unwrap(),
                    upstream.try_clone().unwrap(),
                ))
                .unwrap();
            let mut from_broker = upstream.try_clone().unwrap();
            let mut to_reader = downstream.try_clone().unwrap();
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut downstream, &mut upstream);
                let _ = upstream.shutdown(Shutdown::Both);
            });
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut from_broker, &mut to_reader);
                let _ = to_reader.shutdown(Shutdown::Both);
            });
        }
    });
    let mut reader = Client::connect(&proxy_path).unwrap();
    reader.topic_subscribe(TOPIC_BUTTONS, 0).unwrap();
    reader.state_subscribe(StateKey::EngineEcu, "").unwrap();
    let generation = reader.generation();
    park(&mut publisher);
    let mut svc = Service::new();
    let mut dev = NullDisplay;
    boot_to_cluster(&mut svc, &mut bus, &mut dev);
    svc.advance_to(2_600, &mut bus, &mut dev).unwrap();

    let (downstream, upstream) = accepted.recv_timeout(Duration::from_secs(2)).unwrap();
    downstream.shutdown(Shutdown::Both).unwrap();
    upstream.shutdown(Shutdown::Both).unwrap();
    assert!(reader.read().is_err(), "transport loss reaches the reader");
    publisher
        .state_push(
            StateKey::EngineEcu,
            &[
                ("corrected-speed".into(), Val::Text("0".into())),
                ("power".into(), Val::Int(1_250_000)),
            ],
        )
        .unwrap();

    // No producer sends another delta during restoration. A completed idle
    // read must expose the changed generation, allowing the reader loop to
    // request a fresh snapshot even with an otherwise quiet bus.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match reader.read() {
            Err(scootie_bus::BusError::Idle) if reader.generation() != generation => break,
            Err(error) => assert!(
                Instant::now() < deadline,
                "reader failed to recover: {error}"
            ),
            Ok(message) => panic!("unexpected replay during idle recovery: {message:?}"),
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(reader.generation(), generation + 1);
    svc.refresh_engine(&mut bus).unwrap();
    assert_eq!(
        svc.cluster().drive.power_w,
        1250,
        "snapshot includes outage writes"
    );

    publisher
        .state_push(StateKey::EngineEcu, &[("power".into(), Val::Int(-300_000))])
        .unwrap();
    assert!(
        matches!(
            reader.read().unwrap(),
            Inbound::Notification(Notification::StateDelta {
                key: StateKey::EngineEcu,
                ..
            })
        ),
        "ECU subscription was restored"
    );
    svc.refresh_engine(&mut bus).unwrap();
    assert_eq!(svc.cluster().drive.power_w, -300);
    publish_double_tap(&mut publisher);
    for _ in 0..4 {
        svc.handle_inbound(&mut bus, &mut dev, reader.read().unwrap())
            .unwrap();
    }
    assert_eq!(
        svc.screen().index(),
        MENU,
        "restored button subscription opens the menu"
    );
    assert_eq!(
        reader.generation(),
        generation + 1,
        "healthy reads keep the recovered session"
    );

    let (downstream, upstream) = accepted.recv_timeout(Duration::from_secs(2)).unwrap();
    let _ = downstream.shutdown(Shutdown::Both);
    let _ = upstream.shutdown(Shutdown::Both);
    proxy.join().unwrap();
    std::fs::remove_file(proxy_path).unwrap();
}

#[cfg(feature = "desktop")]
#[test]
fn simulator_view_controls_preserve_state_and_the_normal_menu_path() {
    use scootie_bus::client::Notification;
    use scootie_ui::Screen;
    let (_sock, mut bus) = start_broker("sim-view");
    park(&mut bus);
    let mut svc = Service::new();
    let mut dev = NullDisplay;
    svc.start(&mut bus, &mut dev, 0).unwrap();
    svc.pump(&mut bus, &mut dev).unwrap();
    let select = |svc: &mut Service, bus: &mut Client, dev: &mut NullDisplay, view: &str| {
        svc.handle_inbound(
            bus,
            dev,
            Inbound::Notification(Notification::TopicEntry {
                topic: "simulator:view".into(),
                seq: 1,
                payload: view.as_bytes().to_vec(),
            }),
        )
        .unwrap();
    };
    select(&mut svc, &mut bus, &mut dev, "map");
    assert_eq!(svc.screen(), Screen::Map);
    assert!(svc.cluster().parked());
    assert!(
        svc.open_menu(),
        "normal handlebar menu remains available on map"
    );
    assert!(svc.close_menu());
    assert_eq!(svc.screen(), Screen::Map);
    select(&mut svc, &mut bus, &mut dev, "cluster");
    assert_eq!(svc.screen(), Screen::Cluster);
    // Enter a full-screen menu page (Info -> Components), then leave through the
    // simulator. Its remembered page must be cleared, or a later brake tap would reopen it.
    assert!(svc.open_menu());
    menu_choose(&mut svc, &mut bus, &mut dev, "info");
    menu_choose(&mut svc, &mut bus, &mut dev, "info_components");
    let now = svc.now_ms();
    assert_eq!(svc.menu().page(), Some(Screen::SystemInfo));
    select(&mut svc, &mut bus, &mut dev, "cluster");
    assert_eq!(svc.menu().page(), None);
    // Advance past the double-tap window from the menu navigation taps before
    // sending a single brake tap on Cluster.
    let after_window = now + scootie_ui::input::DOUBLE_TAP_MS + 1;
    svc.advance_to(after_window, &mut bus, &mut dev).unwrap();
    for edge in ["brake:left:on", "brake:left:off"] {
        svc.handle_inbound(
            &mut bus,
            &mut dev,
            Inbound::Notification(Notification::TopicEntry {
                topic: TOPIC_BUTTONS.into(),
                seq: 1,
                payload: edge.as_bytes().to_vec(),
            }),
        )
        .unwrap();
    }
    svc.advance_to(after_window + 600, &mut bus, &mut dev)
        .unwrap();
    assert_eq!(svc.screen(), Screen::Cluster);
    select(&mut svc, &mut bus, &mut dev, "shutdown");
    assert_eq!(
        svc.screen(),
        Screen::Cluster,
        "private topic accepts only two views"
    );
    svc.shutdown(&mut dev).unwrap();
    select(&mut svc, &mut bus, &mut dev, "map");
    assert_eq!(
        svc.screen(),
        Screen::Shutdown,
        "view controls cannot revive shutdown"
    );
}

fn menu_service(tag: &str) -> (Service, Client, NullDisplay) {
    let (_, mut bus) = start_broker(tag);
    park(&mut bus);
    let mut svc = Service::new();
    let mut dev = NullDisplay;
    svc.start(&mut bus, &mut dev, 0).unwrap();
    svc.pump(&mut bus, &mut dev).unwrap();
    (svc, bus, dev)
}

/// Deliver a raw edge with its matching persistent level, as the vehicle does.
fn menu_edge(svc: &mut Service, bus: &mut Client, dev: &mut NullDisplay, name: &str, on: bool) {
    let level = if on { "on" } else { "off" };
    bus.state_push(StateKey::Vehicle, &[(name.into(), Val::Text(level.into()))])
        .unwrap();
    svc.handle_inbound(
        bus,
        dev,
        Inbound::Notification(scootie_bus::client::Notification::TopicEntry {
            topic: TOPIC_BUTTONS.into(),
            seq: 1,
            payload: format!("{name}:{level}").into_bytes(),
        }),
    )
    .unwrap();
}

fn menu_tap(svc: &mut Service, bus: &mut Client, dev: &mut NullDisplay, name: &str) {
    menu_edge(svc, bus, dev, name, true);
    menu_edge(svc, bus, dev, name, false);
}

fn menu_back(svc: &mut Service, bus: &mut Client, dev: &mut NullDisplay) {
    menu_edge(svc, bus, dev, "brake:left", true);
    svc.advance_to(svc.now_ms() + scootie_ui::input::LONG_TAP_MS, bus, dev)
        .unwrap();
    menu_edge(svc, bus, dev, "brake:left", false);
}

fn menu_choose(svc: &mut Service, bus: &mut Client, dev: &mut NullDisplay, id: &str) {
    for _ in 0..svc.menu().items().len() {
        if svc.menu().items()[svc.menu().selected()].id == id {
            menu_tap(svc, bus, dev, "brake:right");
            return;
        }
        menu_tap(svc, bus, dev, "brake:left");
    }
    panic!("menu item {id} missing from {}", svc.menu().title());
}

#[test]
fn graphical_menu_rapid_taps_advance_without_delay_or_accidental_close() {
    let (mut svc, mut bus, mut dev) = menu_service("menu-rapid");
    menu_tap(&mut svc, &mut bus, &mut dev, "brake:left");
    assert_eq!(svc.screen().index(), CLUSTER);
    menu_tap(&mut svc, &mut bus, &mut dev, "brake:left");
    assert_eq!(svc.screen().index(), MENU);
    assert_eq!(svc.menu().selected(), 0);
    let count = svc.menu().items().len();
    // All edges arrive at the same injected time, inside the double-tap window.
    for i in 1..=count * 2 {
        menu_tap(&mut svc, &mut bus, &mut dev, "brake:left");
        assert_eq!(svc.screen().index(), MENU);
        assert_eq!(svc.menu().selected(), i % count);
    }
    assert_eq!(svc.now_ms(), 0);
    menu_choose(&mut svc, &mut bus, &mut dev, "settings");
    assert_eq!(svc.menu().title(), "SETTINGS");
    menu_back(&mut svc, &mut bus, &mut dev);
    assert_eq!(svc.menu().items()[svc.menu().selected()].id, "settings");
    menu_back(&mut svc, &mut bus, &mut dev);
    assert_eq!(svc.screen().index(), CLUSTER);
    assert!(!svc.menu().open());
    assert_eq!(
        svc.menu().items()[svc.menu().selected()].id,
        "settings",
        "retain closing card for fade"
    );
    assert!(svc.open_menu());
    assert_eq!(svc.menu().selected(), 0, "new opening starts at fresh root");
}

#[test]
fn graphical_menu_pages_and_exit_restore_the_map_and_its_context() {
    let (mut svc, mut bus, mut dev) = menu_service("menu-map");
    assert!(svc.open_menu());
    menu_choose(&mut svc, &mut bus, &mut dev, "switch_map");
    assert_eq!(svc.screen(), scootie_ui::Screen::Map);
    assert!(svc.open_menu());
    assert_eq!(svc.menu_background(), scootie_ui::Screen::Map);
    menu_choose(&mut svc, &mut bus, &mut dev, "info");
    menu_choose(&mut svc, &mut bus, &mut dev, "faults");
    assert_eq!(svc.screen(), scootie_ui::Screen::Faults);
    menu_tap(&mut svc, &mut bus, &mut dev, "brake:right");
    assert_eq!(svc.menu().title(), "INFO");
    menu_back(&mut svc, &mut bus, &mut dev);
    assert!(svc.menu().items().iter().any(|i| i.id == "switch_cluster"));
    assert!(!svc.menu().items().iter().any(|i| i.id == "switch_map"));
    menu_choose(&mut svc, &mut bus, &mut dev, "exit");
    assert_eq!(svc.screen(), scootie_ui::Screen::Map);
    assert!(svc.open_menu());
    menu_back(&mut svc, &mut bus, &mut dev);
    assert_eq!(svc.screen(), scootie_ui::Screen::Map);
    assert!(svc.open_menu());
    bus.state_push(
        StateKey::Vehicle,
        &[("state".into(), Val::Text("ready-to-drive".into()))],
    )
    .unwrap();
    svc.pump(&mut bus, &mut dev).unwrap();
    assert!(!svc.menu().open(), "leaving parked dismisses the menu");
    assert_eq!(
        svc.screen(),
        scootie_ui::Screen::Map,
        "departure restores the map"
    );
}

#[test]
fn graphical_menu_values_are_live_and_opening_remains_parked_only() {
    let (mut svc, mut bus, mut dev) = menu_service("menu-values");
    assert!(svc.open_menu());
    menu_choose(&mut svc, &mut bus, &mut dev, "settings");
    assert_eq!(svc.menu_value("settings_theme"), "Dark");
    menu_choose(&mut svc, &mut bus, &mut dev, "settings_theme");
    assert_eq!(svc.menu_value("settings_theme"), "Light");
    assert_eq!(svc.menu_value("settings_backlight"), "Auto");
    menu_choose(&mut svc, &mut bus, &mut dev, "settings_backlight");
    assert_eq!(svc.menu_value("settings_backlight"), "Low");
    assert_eq!(svc.menu_value("settings_alarm"), "On");
    menu_choose(&mut svc, &mut bus, &mut dev, "settings_alarm");
    assert_eq!(svc.menu_value("settings_alarm"), "Off");
    bus.state_push(
        StateKey::Vehicle,
        &[("blinker:state".into(), Val::Text("both".into()))],
    )
    .unwrap();
    svc.pump(&mut bus, &mut dev).unwrap();
    assert_eq!(svc.menu_value("hazard_lights"), "On");
    assert!(svc.menu().open());
    bus.state_push(
        StateKey::Vehicle,
        &[("state".into(), Val::Text("ready-to-drive".into()))],
    )
    .unwrap();
    svc.pump(&mut bus, &mut dev).unwrap();
    assert!(!svc.menu().open(), "leaving parked dismisses the menu");
    assert_eq!(svc.screen().index(), CLUSTER);
    menu_tap(&mut svc, &mut bus, &mut dev, "brake:left");
    menu_tap(&mut svc, &mut bus, &mut dev, "brake:left");
    assert_eq!(svc.screen().index(), CLUSTER);
    assert!(!svc.menu().open());
}

#[test]
fn graphical_menu_is_cancelled_by_lock_and_shutdown() {
    let (mut svc, mut bus, mut dev) = menu_service("menu-interrupt");
    bus.state_push(
        StateKey::Settings,
        &[(
            scootie_ui::settings::HOP_ON_COMBO.into(),
            Val::Text("LB|RB".into()),
        )],
    )
    .unwrap();
    svc.pump(&mut bus, &mut dev).unwrap();
    assert!(svc.open_menu());
    menu_choose(&mut svc, &mut bus, &mut dev, "hop_on_activate");
    assert_eq!(svc.screen(), scootie_ui::Screen::Lock);
    assert!(!svc.menu().open());
    // Leaving the at-rest family releases Hop-on; a new parked menu must open.
    bus.state_push(
        StateKey::Vehicle,
        &[("state".into(), Val::Text("ready-to-drive".into()))],
    )
    .unwrap();
    svc.pump(&mut bus, &mut dev).unwrap();
    park(&mut bus);
    svc.pump(&mut bus, &mut dev).unwrap();
    assert!(svc.open_menu());
    svc.shutdown(&mut dev).unwrap();
    assert!(!svc.menu().open());
    menu_tap(&mut svc, &mut bus, &mut dev, "brake:left");
    menu_tap(&mut svc, &mut bus, &mut dev, "brake:left");
    assert_eq!(svc.screen(), scootie_ui::Screen::Shutdown);
}

#[test]
fn graphical_menu_timestamped_hold_backs_once_without_a_state_pump() {
    let (mut svc, mut bus, mut dev) = menu_service("menu-timestamp");
    assert!(svc.open_menu());
    menu_choose(&mut svc, &mut bus, &mut dev, "settings");
    let edge = |level: &str| {
        Inbound::Notification(scootie_bus::client::Notification::TopicEntry {
            topic: TOPIC_BUTTONS.into(),
            seq: 1,
            payload: format!("brake:left:{level}").into_bytes(),
        })
    };
    // Both edges may be drained together. The release is already past the
    // long-tap threshold, but no periodic state pump ran between them.
    svc.handle_inbound_at(150, &mut bus, &mut dev, edge("on"))
        .unwrap();
    svc.handle_inbound_at(950, &mut bus, &mut dev, edge("off"))
        .unwrap();
    assert!(svc.menu().open());
    assert_eq!(
        svc.menu().items()[svc.menu().selected()].id,
        "settings",
        "hold returns to the parent without advancing its selection"
    );
    assert_eq!(svc.now_ms(), 950);
    svc.advance_to(900, &mut bus, &mut dev).unwrap();
    assert_eq!(
        svc.now_ms(),
        950,
        "a timer sampled before draining cannot rewind time"
    );
    svc.advance_to(1200, &mut bus, &mut dev).unwrap();
    assert!(
        svc.menu().open(),
        "the timed gesture is not dispatched twice"
    );
    assert_eq!(svc.menu().items()[svc.menu().selected()].id, "settings");
    svc.handle_inbound_at(1250, &mut bus, &mut dev, edge("on"))
        .unwrap();
    svc.handle_inbound_at(1290, &mut bus, &mut dev, edge("off"))
        .unwrap();
    assert_eq!(
        svc.menu().items()[svc.menu().selected()].id,
        "info",
        "a subsequent short tap advances immediately without a state pump"
    );
}

#[test]
fn shortcut_menu_reads_items_setting_cycles_and_confirms_actions() {
    use scootie_ui::consts::SHORTCUT_CYCLE_MS;
    use scootie_ui::input::LONG_TAP_MS;
    use scootie_ui::settings::{SHORTCUT_MENU_ITEMS, THEME};
    use scootie_ui::Screen;

    let (sock, mut bus) = start_broker("shortcut-confirm");
    spawn_nav_rpc_stub(&sock);
    let mut dev = NullDisplay;
    let mut svc = Service::new();
    svc.start(&mut bus, &mut dev, 0).unwrap();

    // Configure shortcut items and put the scooter into ready-to-drive.
    bus.state_push(
        StateKey::Settings,
        &[(
            SHORTCUT_MENU_ITEMS.into(),
            Val::Text(r#"["view","theme","stop-navigation"]"#.into()),
        )],
    )
    .unwrap();
    bus.state_push(
        StateKey::Vehicle,
        &[("state".into(), Val::Text("ready-to-drive".into()))],
    )
    .unwrap();
    svc.pump(&mut bus, &mut dev).unwrap();

    // Without active navigation, `stop-navigation` is filtered out.
    let kinds: Vec<_> = svc.shortcut_actions().into_iter().map(|a| a.kind).collect();
    assert_eq!(kinds, vec!["view", "theme"]);

    let seatbox = |level: &str| {
        Inbound::Notification(scootie_bus::client::Notification::TopicEntry {
            topic: TOPIC_BUTTONS.into(),
            seq: 1,
            payload: format!("seatbox:{level}").into_bytes(),
        })
    };

    // 1. Long-tap seatbox and release immediately -> confirms item 0 ("view"),
    // switching Cluster -> Map and closing the overlay.
    svc.handle_inbound_at(100, &mut bus, &mut dev, seatbox("on"))
        .unwrap();
    svc.advance_to(100 + LONG_TAP_MS, &mut bus, &mut dev)
        .unwrap();
    assert!(svc.shortcut_visible());
    assert_eq!(svc.shortcut_selected(), 0);
    svc.handle_inbound_at(100 + LONG_TAP_MS + 50, &mut bus, &mut dev, seatbox("off"))
        .unwrap();
    assert!(!svc.shortcut_visible());
    assert_eq!(svc.screen(), Screen::Map);

    // 2. Long-tap seatbox, hold through one cycle -> selects item 1 ("theme"),
    // release -> toggles theme dark -> light and persists `dashboard.theme`.
    let t = svc.now_ms() + 100;
    svc.handle_inbound_at(t, &mut bus, &mut dev, seatbox("on"))
        .unwrap();
    svc.advance_to(t + LONG_TAP_MS + SHORTCUT_CYCLE_MS, &mut bus, &mut dev)
        .unwrap();
    assert!(svc.shortcut_visible());
    assert_eq!(svc.shortcut_selected(), 1);
    assert!(svc.theme_dark());
    svc.handle_inbound_at(
        t + LONG_TAP_MS + SHORTCUT_CYCLE_MS + 50,
        &mut bus,
        &mut dev,
        seatbox("off"),
    )
    .unwrap();
    assert!(!svc.shortcut_visible());
    assert!(!svc.theme_dark());
    let settings = bus.state_get(StateKey::Settings).unwrap();
    assert_eq!(
        settings.get(THEME).map(|v| v.to_string()).as_deref(),
        Some("light")
    );

    // 3. Activate navigation on the broker -> `stop-navigation` appears at
    // index 2; cycling to it and releasing clears navigation on the broker.
    bus.rpc_call(
        "navigation.destination.set",
        br#"{"lat":52.52,"lon":13.40,"label":"Alexanderplatz"}"#,
        1_000,
    )
    .unwrap();
    svc.pump(&mut bus, &mut dev).unwrap();
    let kinds: Vec<_> = svc.shortcut_actions().into_iter().map(|a| a.kind).collect();
    assert_eq!(kinds, vec!["view", "theme", "stop-navigation"]);

    let t = svc.now_ms() + 100;
    svc.handle_inbound_at(t, &mut bus, &mut dev, seatbox("on"))
        .unwrap();
    svc.advance_to(t + LONG_TAP_MS + 2 * SHORTCUT_CYCLE_MS, &mut bus, &mut dev)
        .unwrap();
    assert!(svc.shortcut_visible());
    assert_eq!(svc.shortcut_selected(), 2);
    svc.handle_inbound_at(
        t + LONG_TAP_MS + 2 * SHORTCUT_CYCLE_MS + 50,
        &mut bus,
        &mut dev,
        seatbox("off"),
    )
    .unwrap();
    assert!(!svc.shortcut_visible());
    let nav = bus.state_get(StateKey::Navigation).unwrap();
    assert_eq!(
        nav.get("destination").map(|v| v.to_string()).as_deref(),
        Some("")
    );
    assert!(!svc.cluster().navigating());
}

#[test]
fn gps_recent_fix_expires_on_staleness_and_clears_when_inactive() {
    use scootie_ui::consts::GPS_FIX_STALE_MS;

    let (mut svc, mut bus, mut dev) = menu_service("gps-stale");
    assert!(!svc.gps_recent_fix());

    // Valid active fix with timestamp -> recent.
    bus.state_push(
        StateKey::Gps,
        &[
            ("latitude".into(), Val::Text("52.520000".into())),
            ("longitude".into(), Val::Text("13.405000".into())),
            ("active".into(), Val::Bool(true)),
            ("fix".into(), Val::Text("3d".into())),
            ("timestamp".into(), Val::Text("2026-11-30T14:00:00Z".into())),
        ],
    )
    .unwrap();
    svc.advance_to(1_000, &mut bus, &mut dev).unwrap();
    assert!(svc.gps_recent_fix());

    // Within staleness bound -> still recent.
    svc.advance_to(1_000 + GPS_FIX_STALE_MS, &mut bus, &mut dev)
        .unwrap();
    assert!(svc.gps_recent_fix());

    // Past staleness bound with unchanged timestamp -> stale!
    svc.advance_to(1_000 + GPS_FIX_STALE_MS + 1, &mut bus, &mut dev)
        .unwrap();
    assert!(!svc.gps_recent_fix());

    // Fresh timestamp arrives -> recent again.
    bus.state_push(
        StateKey::Gps,
        &[("timestamp".into(), Val::Text("2026-11-30T14:00:17Z".into()))],
    )
    .unwrap();
    svc.advance_to(18_000, &mut bus, &mut dev).unwrap();
    assert!(svc.gps_recent_fix());

    // Modem drops fix (`active=false`, `fix=none`) -> immediately not recent.
    bus.state_push(
        StateKey::Gps,
        &[
            ("active".into(), Val::Bool(false)),
            ("fix".into(), Val::Text("none".into())),
        ],
    )
    .unwrap();
    svc.advance_to(18_500, &mut bus, &mut dev).unwrap();
    assert!(!svc.gps_recent_fix());
}

#[test]
fn state_driven_overlays_maintenance_hibernation_autolock_and_ble_pin_wire_live() {
    use scootie_ui::Screen;

    let (mut svc, mut bus, mut dev) = menu_service("state-overlays");
    svc.set_wall_time_s(1_000);

    // 1. Auto-lock countdown in final 60 s of parked idle timer.
    bus.state_push(
        StateKey::Vehicle,
        &[("auto-standby-deadline".into(), Val::Text("1045".into()))],
    )
    .unwrap();
    svc.pump(&mut bus, &mut dev).unwrap();
    assert_eq!(svc.screen(), Screen::AutoLock);
    assert_eq!(svc.auto_lock_remaining_s(), 45);

    // Cancel auto-standby deadline -> returns to Cluster.
    bus.state_push(
        StateKey::Vehicle,
        &[("auto-standby-deadline".into(), Val::Absent)],
    )
    .unwrap();
    svc.pump(&mut bus, &mut dev).unwrap();
    assert_eq!(svc.screen(), Screen::Cluster);

    // 2. Live BLE pairing PIN raises BluetoothPin overlay and clears when done.
    bus.state_push(
        StateKey::Ble,
        &[("pin-code".into(), Val::Text("482910".into()))],
    )
    .unwrap();
    svc.pump(&mut bus, &mut dev).unwrap();
    assert_eq!(svc.screen(), Screen::BluetoothPin);
    assert_eq!(
        svc.cluster().connectivity.ble_pin.as_deref(),
        Some("482910")
    );
    bus.state_push(
        StateKey::Ble,
        &[("pin-code".into(), Val::Text(String::new()))],
    )
    .unwrap();
    svc.pump(&mut bus, &mut dev).unwrap();
    assert_eq!(svc.screen(), Screen::Cluster);

    // 3. Hibernation prompt / seatbox warning / confirming states.
    bus.state_push(
        StateKey::Vehicle,
        &[("state".into(), Val::Text("waiting-hibernation".into()))],
    )
    .unwrap();
    svc.pump(&mut bus, &mut dev).unwrap();
    assert_eq!(svc.screen(), Screen::Hibernation);
    assert_eq!(svc.hibernation_mode(), 0);

    bus.state_push(
        StateKey::Vehicle,
        &[(
            "state".into(),
            Val::Text("waiting-hibernation-seatbox".into()),
        )],
    )
    .unwrap();
    svc.pump(&mut bus, &mut dev).unwrap();
    assert_eq!(svc.hibernation_mode(), 1);

    bus.state_push(
        StateKey::Vehicle,
        &[(
            "state".into(),
            Val::Text("waiting-hibernation-confirm".into()),
        )],
    )
    .unwrap();
    svc.pump(&mut bus, &mut dev).unwrap();
    assert_eq!(svc.hibernation_mode(), 2);

    park(&mut bus);
    svc.pump(&mut bus, &mut dev).unwrap();
    assert_eq!(svc.screen(), Screen::Cluster);

    // 4. Maintenance screen during active OTA install.
    bus.state_push(
        StateKey::Ota,
        &[
            ("status:dbc".into(), Val::Text("installing".into())),
            ("install-progress:dbc".into(), Val::Int(62)),
        ],
    )
    .unwrap();
    svc.pump(&mut bus, &mut dev).unwrap();
    assert_eq!(svc.screen(), Screen::Maintenance);
    assert_eq!(
        svc.cluster().ota_maintenance_label().as_deref(),
        Some("Updating DBC (62%)…")
    );
    bus.state_push(
        StateKey::Ota,
        &[("status:dbc".into(), Val::Text("idle".into()))],
    )
    .unwrap();
    svc.pump(&mut bus, &mut dev).unwrap();
    assert_eq!(svc.screen(), Screen::Cluster);
}

#[test]
fn live_keycard_enroll_about_scroll_and_sysinfo_pages_work_end_to_end() {
    use scootie_ui::consts::Q_KEYCARD;
    use scootie_ui::Screen;

    let (mut svc, mut bus, mut dev) = menu_service("live-pages");
    assert!(svc.open_menu());
    menu_choose(&mut svc, &mut bus, &mut dev, "settings");
    menu_choose(&mut svc, &mut bus, &mut dev, "settings_keycards");
    assert_eq!(svc.screen(), Screen::KeycardEnroll);
    assert!(!svc.keycard_enrolling());

    // Right tap starts enrollment (sends `learn:start` on `scooter:keycard`).
    menu_tap(&mut svc, &mut bus, &mut dev, "brake:right");
    assert!(svc.keycard_enrolling());
    let cmd = bus.queue_receive(Q_KEYCARD, 100).unwrap();
    assert_eq!(cmd.as_deref(), Some(b"learn:start".as_slice()));

    // Left hold stops enrollment and returns to Settings menu.
    menu_back(&mut svc, &mut bus, &mut dev);
    assert!(!svc.keycard_enrolling());
    assert_eq!(svc.screen(), Screen::Menu);
    let stop_cmd = bus.queue_receive(Q_KEYCARD, 100).unwrap();
    assert_eq!(stop_cmd.as_deref(), Some(b"learn:stop".as_slice()));

    // Info -> About: left tap scrolls smoothly instead of dismissing!
    menu_back(&mut svc, &mut bus, &mut dev);
    menu_choose(&mut svc, &mut bus, &mut dev, "info");
    menu_choose(&mut svc, &mut bus, &mut dev, "about");
    assert_eq!(svc.screen(), Screen::About);
    assert_eq!(svc.about_scroll_px(), 0);
    menu_tap(&mut svc, &mut bus, &mut dev, "brake:left");
    assert_eq!(svc.screen(), Screen::About);
    assert!(svc.about_scroll_px() > 0);
    menu_tap(&mut svc, &mut bus, &mut dev, "brake:right");
    assert_eq!(svc.screen(), Screen::Menu);

    // Info -> Components (SystemInfo page 0), left tap cycles pages 0 -> 1 -> 2.
    menu_choose(&mut svc, &mut bus, &mut dev, "info_components");
    assert_eq!(svc.screen(), Screen::SystemInfo);
    assert_eq!(svc.menu().page_index(), 0);
    menu_tap(&mut svc, &mut bus, &mut dev, "brake:left");
    assert_eq!(svc.menu().page_index(), 1);
    menu_tap(&mut svc, &mut bus, &mut dev, "brake:left");
    assert_eq!(svc.menu().page_index(), 2);
}

#[test]
fn address_search_degrades_without_maps_and_starts_navigation_with_geocoder() {
    use scootie_ui::geocoder::{crc32_ieee, normalize, Geocoder};
    use scootie_ui::Screen;
    use std::sync::Arc;

    let (sock, mut bus) = start_broker("addr-nav");
    spawn_nav_rpc_stub(&sock);
    park(&mut bus);
    let mut svc = Service::new();
    let mut dev = NullDisplay;
    svc.start(&mut bus, &mut dev, 0).unwrap();
    svc.pump(&mut bus, &mut dev).unwrap();

    // 1. No maps installed: Menu -> Navigate opens Unavailable card and exits cleanly.
    assert!(svc.open_menu());
    menu_choose(&mut svc, &mut bus, &mut dev, "navigate");
    assert_eq!(svc.screen(), Screen::AddressSelection);
    assert_eq!(svc.address_view().mode, "unavailable");
    menu_tap(&mut svc, &mut bus, &mut dev, "brake:right");
    assert_eq!(svc.screen(), Screen::Menu);

    // 2. Load a minimal valid SMGC v1 geocoder fixture (Berlin -> Alexanderplatz 1).
    let mut strings = Vec::new();
    let mut intern = |s: &str| -> (u32, usize) {
        let off = strings.len() as u32;
        strings.extend_from_slice(s.as_bytes());
        (off, s.len())
    };
    let (p_no, p_nl) = intern("Berlin");
    let (a_no, a_nl) = intern(&normalize("Berlin"));
    let (s_no, s_nl) = intern(&normalize("Alexanderplatz"));
    let (s_do, s_dl) = intern("Alexanderplatz");
    let (s_po, s_pl) = intern("10178");
    let strings_len = strings.len() as u32;
    while strings.len() % 4 != 0 {
        strings.push(0);
    }

    let mut houses = vec![1u8, 1u8, b'1'];
    houses.extend_from_slice(&0i16.to_le_bytes());
    houses.extend_from_slice(&0i16.to_le_bytes());

    let mut places = Vec::new();
    places.extend_from_slice(&p_no.to_le_bytes());
    places.extend_from_slice(&(p_nl as u16).to_le_bytes());
    places.extend_from_slice(&[4u8, 0]);
    places.extend_from_slice(&3_700_000u32.to_le_bytes());
    places.extend_from_slice(&1u32.to_le_bytes());
    places.extend_from_slice(&52_520_008i32.to_le_bytes());
    places.extend_from_slice(&13_404_954i32.to_le_bytes());
    places.extend_from_slice(&0u32.to_le_bytes());
    places.extend_from_slice(&1u32.to_le_bytes());

    let mut aliases = Vec::new();
    aliases.extend_from_slice(&a_no.to_le_bytes());
    aliases.extend_from_slice(&(a_nl as u16).to_le_bytes());
    aliases.extend_from_slice(&(p_nl as u16).to_le_bytes());
    aliases.extend_from_slice(&p_no.to_le_bytes());
    aliases.extend_from_slice(&0u32.to_le_bytes());

    let mut streets = Vec::new();
    streets.extend_from_slice(&s_no.to_le_bytes());
    streets.extend_from_slice(&(s_nl as u16).to_le_bytes());
    streets.extend_from_slice(&(s_dl as u16).to_le_bytes());
    streets.extend_from_slice(&s_do.to_le_bytes());
    streets.extend_from_slice(&s_po.to_le_bytes());
    streets.extend_from_slice(&[s_pl as u8, 0, 0, 0]);
    streets.extend_from_slice(&52_521_900i32.to_le_bytes());
    streets.extend_from_slice(&13_413_200i32.to_le_bytes());
    streets.extend_from_slice(&0u32.to_le_bytes());
    streets.extend_from_slice(&(houses.len() as u32).to_le_bytes());

    let strings_off = 64u32;
    let places_off = strings_off + strings.len() as u32;
    let aliases_off = places_off + places.len() as u32;
    let streets_off = aliases_off + aliases.len() as u32;
    let houses_off = streets_off + streets.len() as u32;
    let mut payload = Vec::new();
    payload.extend_from_slice(&strings);
    payload.extend_from_slice(&places);
    payload.extend_from_slice(&aliases);
    payload.extend_from_slice(&streets);
    payload.extend_from_slice(&houses);
    let crc = crc32_ieee(&payload);
    let mut blob = Vec::new();
    blob.extend_from_slice(b"SMGC");
    for w in [
        1u32,
        0,
        crc,
        1,
        1,
        1,
        1,
        strings_off,
        strings_len,
        places_off,
        aliases_off,
        streets_off,
        houses_off,
        houses.len() as u32,
        0,
    ] {
        blob.extend_from_slice(&w.to_le_bytes());
    }
    blob.extend_from_slice(&payload);

    svc.set_geocoder(Some(Arc::new(Geocoder::from_bytes(blob).unwrap())));

    // Menu -> Navigate -> CityList (Berlin) -> StreetList (Alexanderplatz) -> HouseList -> "1" -> Confirm -> Map!
    menu_choose(&mut svc, &mut bus, &mut dev, "navigate");
    assert_eq!(svc.screen(), Screen::AddressSelection);
    assert_eq!(svc.address_view().mode, "list");
    menu_tap(&mut svc, &mut bus, &mut dev, "brake:right"); // Berlin
    menu_tap(&mut svc, &mut bus, &mut dev, "brake:right"); // Alexanderplatz
    menu_tap(&mut svc, &mut bus, &mut dev, "brake:left"); // House "1"
    menu_tap(&mut svc, &mut bus, &mut dev, "brake:right"); // Confirm
    assert_eq!(svc.address_view().mode, "confirm");
    assert_eq!(svc.address_view().confirm_primary, "Alexanderplatz 1");

    menu_tap(&mut svc, &mut bus, &mut dev, "brake:right"); // Start guidance!
    assert_eq!(svc.screen(), Screen::Map);
    assert!(svc.cluster().navigating());
    let nav = bus.state_get(StateKey::Navigation).unwrap();
    assert_eq!(
        nav.get("address").map(|v| v.to_string()).as_deref(),
        Some("Alexanderplatz 1, 10178 Berlin")
    );
}

#[test]
fn dashboard_message_overlay_activates_blocks_gestures_and_clears() {
    use scootie_ui::Screen;

    let (mut svc, mut bus, mut dev) = menu_service("msg-overlay");
    assert!(svc.message_overlay().is_none());

    bus.state_push(
        StateKey::Dashboard,
        &[
            (
                "overlay-title".into(),
                Val::Text("Copying Offline Maps".into()),
            ),
            ("overlay-body".into(), Val::Text("Please wait...".into())),
            (
                "overlay-caption".into(),
                Val::Text("DO NOT POWER OFF".into()),
            ),
            ("overlay-busy".into(), Val::Bool(true)),
            ("overlay-icon".into(), Val::Text("map".into())),
        ],
    )
    .unwrap();
    svc.pump(&mut bus, &mut dev).unwrap();

    let ov = svc.message_overlay().expect("overlay active");
    assert_eq!(ov.title, "Copying Offline Maps");
    assert_eq!(ov.body, "Please wait...");
    assert_eq!(ov.caption, "DO NOT POWER OFF");
    assert!(ov.busy);
    assert_eq!(ov.icon, "map");

    // Gestures do not open the menu while the full-screen overlay is up.
    assert_eq!(svc.screen(), Screen::Cluster);
    menu_tap(&mut svc, &mut bus, &mut dev, "brake:left");
    assert_eq!(svc.screen(), Screen::Cluster);

    // Clearing overlay-title dismisses the overlay.
    bus.state_push(
        StateKey::Dashboard,
        &[("overlay-title".into(), Val::Text(String::new()))],
    )
    .unwrap();
    svc.pump(&mut bus, &mut dev).unwrap();
    assert!(svc.message_overlay().is_none());
}

#[test]
fn onboarding_screen_shows_until_completed_and_allows_bluetooth_pin_overlay() {
    use scootie_ui::Screen;

    let (sock, mut peer) = start_broker_raw("onboarding-flow");
    let mut bus = Client::connect(&sock).expect("ui client");
    let mut dev = NullDisplay;
    let mut svc = Service::new();
    svc.start(&mut bus, &mut dev, 0).expect("start");
    park(&mut peer);

    // Default `scooter.onboarding-completed = false` enters OnboardingScreen.
    svc.advance_to(200, &mut bus, &mut dev).expect("pump");
    assert_eq!(svc.screen(), Screen::Onboarding);

    // Background map update overlay yields to OnboardingScreen and BluetoothPin.
    peer.state_push(
        StateKey::Dashboard,
        &[
            ("overlay-title".into(), Val::Text("Updating Maps".into())),
            ("overlay-busy".into(), Val::Bool(true)),
        ],
    )
    .expect("push map overlay");
    svc.advance_to(300, &mut bus, &mut dev).expect("pump");
    assert_eq!(svc.screen(), Screen::Onboarding);
    assert!(svc.message_overlay().is_none());

    // Live Bluetooth pairing PIN must preempt OnboardingScreen and also hide map overlay.
    peer.state_push(
        StateKey::Ble,
        &[("pin-code".into(), Val::Text("482910".into()))],
    )
    .expect("push pin");
    svc.advance_to(400, &mut bus, &mut dev).expect("pump");
    assert_eq!(svc.screen(), Screen::BluetoothPin);
    assert!(svc.message_overlay().is_none());

    // Clearing the PIN returns to OnboardingScreen while still unboarded.
    peer.state_push(
        StateKey::Ble,
        &[("pin-code".into(), Val::Text(String::new()))],
    )
    .expect("clear pin");
    svc.advance_to(600, &mut bus, &mut dev).expect("pump");
    assert_eq!(svc.screen(), Screen::Onboarding);
    assert!(svc.message_overlay().is_none());

    // Completing onboarding dismisses OnboardingScreen to Cluster; if map update
    // is still running, it becomes visible now.
    peer.state_push(
        StateKey::Settings,
        &[(
            "scooter.onboarding-completed".into(),
            Val::Text("true".into()),
        )],
    )
    .expect("complete onboarding");
    svc.advance_to(800, &mut bus, &mut dev).expect("pump");
    assert_eq!(svc.screen(), Screen::Cluster);
    assert_eq!(
        svc.message_overlay().map(|ov| ov.title.as_str()),
        Some("Updating Maps")
    );
}

#[test]
fn live_bus_state_mirror_pushes_watched_keys_and_fault_sets_without_polling() {
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Instant;

    use scootie_bus::broker::Hash;
    use scootie_bus::{
        BusError, DisconnectPolicy, MirrorMeta, MirroredClient, QueueBus, RpcBus, SetBus, StateBus,
        StopHandle, TopicBus,
    };
    use scootie_ui::backlight::Bus as BacklightBus;
    use scootie_ui::bus::{start_mirror, WATCHED_FAULT_SETS, WATCHED_STATE_KEYS};
    use scootie_ui::consts::{FAULT_BATTERY0, FAULT_BATTERY1, FAULT_ENGINE_ECU};

    // Sanity-check exact coverage: 20 watched StateKeys and 3 fault sets.
    assert_eq!(WATCHED_STATE_KEYS.len(), 20);
    assert_eq!(WATCHED_FAULT_SETS.len(), 3);

    struct CountingBus {
        inner: MirroredClient,
        state_reads: Vec<StateKey>,
        set_reads: Vec<String>,
    }

    impl StateBus for CountingBus {
        fn state_get(&mut self, key: StateKey) -> Result<Hash, BusError> {
            self.state_reads.push(key);
            StateBus::state_get(&mut self.inner, key)
        }
        fn state_push(
            &mut self,
            key: StateKey,
            fields: &[(String, Val)],
        ) -> Result<Vec<String>, BusError> {
            StateBus::state_push(&mut self.inner, key, fields)
        }
    }

    impl SetBus for CountingBus {
        fn set_add(&mut self, set: &str, member: &str) -> Result<bool, BusError> {
            SetBus::set_add(&mut self.inner, set, member)
        }
        fn set_remove(&mut self, set: &str, member: &str) -> Result<bool, BusError> {
            SetBus::set_remove(&mut self.inner, set, member)
        }
        fn set_has(&mut self, set: &str, member: &str) -> Result<bool, BusError> {
            SetBus::set_has(&mut self.inner, set, member)
        }
        fn set_all(&mut self, set: &str) -> Result<Vec<String>, BusError> {
            self.set_reads.push(set.to_string());
            SetBus::set_all(&mut self.inner, set)
        }
    }

    impl QueueBus for CountingBus {
        fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), BusError> {
            QueueBus::queue_send(&mut self.inner, queue, payload)
        }
        fn queue_receive(
            &mut self,
            queue: &str,
            deadline_ms: u64,
        ) -> Result<Option<Vec<u8>>, BusError> {
            QueueBus::queue_receive(&mut self.inner, queue, deadline_ms)
        }
        fn queue_try_receive(&mut self, queue: &str) -> Result<Option<Vec<u8>>, BusError> {
            QueueBus::queue_try_receive(&mut self.inner, queue)
        }
    }

    impl TopicBus for CountingBus {
        fn topic_publish(
            &mut self,
            topic: &str,
            payload: &[u8],
            max_len: u32,
        ) -> Result<u64, BusError> {
            TopicBus::topic_publish(&mut self.inner, topic, payload, max_len)
        }
        fn topic_subscribe(&mut self, topic: &str, from_seq: u64) -> Result<(), BusError> {
            TopicBus::topic_subscribe(&mut self.inner, topic, from_seq)
        }
    }

    impl RpcBus for CountingBus {
        fn rpc_call(
            &mut self,
            method: &str,
            payload: &[u8],
            deadline_ms: u64,
        ) -> Result<Vec<u8>, BusError> {
            RpcBus::rpc_call(&mut self.inner, method, payload, deadline_ms)
        }
    }

    impl MirrorMeta for CountingBus {
        fn take_dirty_states(&mut self) -> Option<BTreeSet<StateKey>> {
            MirrorMeta::take_dirty_states(&mut self.inner)
        }
        fn take_dirty_sets(&mut self) -> Option<BTreeSet<String>> {
            MirrorMeta::take_dirty_sets(&mut self.inner)
        }
        fn mirror_generation(&self) -> u64 {
            MirrorMeta::mirror_generation(&self.inner)
        }
    }

    let (sock, mut peer) = start_broker("live-mirror");
    park(&mut peer);
    peer.state_push(
        StateKey::Battery0,
        &[
            ("charge".into(), Val::Int(84)),
            ("state".into(), Val::Text("active".into())),
        ],
    )
    .unwrap();

    let stop = StopHandle::new().unwrap();
    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&wakes);
    let mirror = Arc::new(start_mirror(
        sock.clone(),
        stop.clone(),
        Some(Arc::new(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
        })),
    ));
    let gen0 = mirror.wait_change(0, Duration::from_secs(2));
    assert!(gen0 > 0, "StateMirror must complete initial seed");
    assert!(
        wakes.load(Ordering::SeqCst) >= 1,
        "seed must fire wake callback"
    );

    let client = Client::connect(&sock).unwrap();
    let mut bus = CountingBus {
        inner: MirroredClient::from_parts(
            client,
            Arc::clone(&mirror),
            DisconnectPolicy::ServeCached,
        ),
        state_reads: Vec::new(),
        set_reads: Vec::new(),
    };
    let mut svc = Service::new();
    let mut dev = NullDisplay;

    svc.start(&mut bus, &mut dev, 0).unwrap();
    svc.pump(&mut bus, &mut dev).unwrap();
    assert!(svc.cluster().parked());
    assert_eq!(svc.cluster().packs[0].charge_pct, Some(84));

    // Wait for both of our startup Dashboard echoes (`ready=true` and `menu-open=false`)
    // to arrive in the mirror, then drain dirty flags once.
    let mut gen_settled = gen0;
    let settle_deadline = Instant::now() + Duration::from_secs(2);
    while mirror.get_field(StateKey::Dashboard, "ready").as_deref() != Some("true")
        || mirror
            .get_field(StateKey::Dashboard, "menu-open")
            .as_deref()
            != Some("false")
    {
        assert!(
            Instant::now() < settle_deadline,
            "mirror did not observe startup dashboard fields"
        );
        gen_settled = mirror.wait_change(gen_settled, Duration::from_millis(200));
    }
    svc.pump(&mut bus, &mut dev).unwrap();

    // Quiet pump: ZERO state_get and ZERO set_all reads!
    bus.state_reads.clear();
    bus.set_reads.clear();
    svc.pump(&mut bus, &mut dev).unwrap();
    assert!(
        bus.state_reads.is_empty(),
        "quiet pump must not re-read unchanged keys: {:?}",
        bus.state_reads
    );
    assert!(
        bus.set_reads.is_empty(),
        "quiet pump must not re-read unchanged fault sets: {:?}",
        bus.set_reads
    );

    // Push a single EngineEcu delta: wake fires immediately and pump ONLY reads EngineEcu.
    let wakes_before = wakes.load(Ordering::SeqCst);
    peer.state_push(
        StateKey::EngineEcu,
        &[
            ("corrected-speed".into(), Val::Text("42".into())),
            ("power".into(), Val::Int(1_500_000)),
        ],
    )
    .unwrap();
    let gen_ecu = mirror.wait_change(gen_settled, Duration::from_secs(2));
    assert_ne!(gen_ecu, gen_settled);
    let wake_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while wakes.load(Ordering::SeqCst) <= wakes_before && std::time::Instant::now() < wake_deadline
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(wakes.load(Ordering::SeqCst) > wakes_before);

    bus.state_reads.clear();
    bus.set_reads.clear();
    svc.pump(&mut bus, &mut dev).unwrap();
    assert_eq!(bus.state_reads, vec![StateKey::EngineEcu]);
    assert!(bus.set_reads.is_empty());
    assert_eq!(svc.cluster().drive.speed_kmh, 42);
    assert_eq!(svc.cluster().drive.power_w, 1500);

    // Push faults into all 3 watched fault sets: mirror pushes them and pump reads ONLY those sets.
    let mut gen = gen_ecu;
    for (set, code) in [
        (FAULT_ENGINE_ECU, "E01"),
        (FAULT_BATTERY0, "B02"),
        (FAULT_BATTERY1, "B03"),
    ] {
        peer.set_add(set, code).unwrap();
        gen = mirror.wait_change(gen, Duration::from_secs(2));
    }
    bus.state_reads.clear();
    bus.set_reads.clear();
    svc.pump(&mut bus, &mut dev).unwrap();
    assert!(bus.state_reads.is_empty());
    assert_eq!(bus.set_reads.len(), 3);
    assert_eq!(svc.cluster().faults.ecu, vec!["E01"]);
    assert_eq!(svc.cluster().faults.battery0, vec!["B02"]);
    assert_eq!(svc.cluster().faults.battery1, vec!["B03"]);

    // Clear one fault set: only that set becomes dirty and clears.
    peer.set_remove(FAULT_BATTERY1, "B03").unwrap();
    let gen_clear = mirror.wait_change(gen, Duration::from_secs(2));
    assert_ne!(gen_clear, gen);
    bus.state_reads.clear();
    bus.set_reads.clear();
    svc.pump(&mut bus, &mut dev).unwrap();
    assert!(bus.state_reads.is_empty());
    assert_eq!(bus.set_reads, vec![FAULT_BATTERY1.to_string()]);
    assert!(svc.cluster().faults.battery1.is_empty());
    assert_eq!(svc.cluster().faults.ecu, vec!["E01"]);

    // Settings update also feeds both Service and backlight::Bus from StateMirror.
    peer.state_push(
        StateKey::Settings,
        &[
            ("dashboard.theme".into(), Val::Text("light".into())),
            ("dashboard.backlight-mode".into(), Val::Text("high".into())),
        ],
    )
    .unwrap();
    let gen_settings = mirror.wait_change(gen_clear, Duration::from_secs(2));
    assert_ne!(gen_settings, gen_clear);
    svc.pump(&mut bus, &mut dev).unwrap();
    assert!(!svc.theme_dark());
    assert_eq!(
        BacklightBus::get(
            &mut bus.inner,
            StateKey::Settings,
            "dashboard.backlight-mode"
        )
        .unwrap(),
        Some("high".into())
    );

    mirror.stop();
}
