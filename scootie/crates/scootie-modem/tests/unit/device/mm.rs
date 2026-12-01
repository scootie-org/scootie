use super::*;
use dbus::channel::{MatchingReceiver, Sender};
use dbus::message::MatchRule;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

struct Bus {
    child: Child,
    address: String,
}
impl Bus {
    fn start() -> Self {
        let mut child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("private dbus-daemon");
        let mut address = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        Self {
            child,
            address: address.trim().into(),
        }
    }
}
impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
#[derive(Default)]
struct State {
    connected: bool,
    epoch: u32,
    calls: Vec<(String, String)>,
    fail_power: bool,
    fail_get: bool,
    fail_auth: bool,
    modem_state: i32,
    sms_state: u32,
    lock: u32,
    fail_path: Option<String>,
}
struct Peer {
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}
fn path(kind: &str, id: u32) -> Path<'static> {
    Path::new(format!("{ROOT}/{kind}/{id}")).unwrap()
}
fn base_objects(state: &State) -> Objects {
    let mut objects = Objects::new();
    let mut modem = PropMap::new();
    put(&mut modem, "State", state.modem_state);
    put(&mut modem, "PowerState", 3u32);
    put(&mut modem, "UnlockRequired", state.lock);
    put(&mut modem, "Sim", path("SIM", state.epoch));
    put(&mut modem, "Bearers", vec![path("Bearer", state.epoch)]);
    put(&mut modem, "SignalQuality", (61u32, true));
    put(&mut modem, "AccessTechnologies", 1u32 << 14);
    put(&mut modem, "EquipmentIdentifier", "imei".to_string());
    put(&mut modem, "UnlockRetries", HashMap::from([(2u32, 3u32)]));
    let mut gpp = PropMap::new();
    put(&mut gpp, "RegistrationState", 1u32);
    put(&mut gpp, "PacketServiceState", 2u32);
    put(&mut gpp, "EnabledFacilityLocks", 1u32);
    put(&mut gpp, "OperatorName", "carrier".to_string());
    put(&mut gpp, "OperatorCode", "26203".to_string());
    put(
        &mut gpp,
        "InitialEpsBearerSettings",
        profile_properties(&BearerProfile::default()).unwrap(),
    );
    objects.insert(
        path("Modem", state.epoch),
        HashMap::from([(MODEM.into(), modem), (GPP.into(), gpp)]),
    );
    let mut sim = PropMap::new();
    put(&mut sim, "SimIdentifier", "iccid".to_string());
    put(&mut sim, "Imsi", "imsi".to_string());
    objects.insert(path("SIM", state.epoch), HashMap::from([(SIM.into(), sim)]));
    let mut bearer = PropMap::new();
    put(&mut bearer, "Connected", state.connected);
    put(&mut bearer, "Interface", "wwan0".to_string());
    let mut ip = PropMap::new();
    put(&mut ip, "method", 2u32);
    put(&mut ip, "address", "10.174.65.170".to_string());
    put(&mut ip, "prefix", 30u32);
    put(&mut ip, "gateway", "10.174.65.169".to_string());
    put(&mut ip, "dns1", "1.1.1.1".to_string());
    put(&mut ip, "mtu", 1428u32);
    put(&mut bearer, "Ip4Config", ip);
    put(
        &mut bearer,
        "Properties",
        profile_properties(&BearerProfile::default()).unwrap(),
    );
    let mut stats = PropMap::new();
    put(&mut stats, "total-rx-bytes", 123u64);
    put(&mut stats, "total-tx-bytes", 456u64);
    put(&mut bearer, "Stats", stats);
    objects.insert(
        path("Bearer", state.epoch),
        HashMap::from([(BEARER.into(), bearer)]),
    );
    let mut sms = PropMap::new();
    put(&mut sms, "State", state.sms_state);
    put(&mut sms, "PduType", 1u32);
    put(&mut sms, "Number", "+123".to_string());
    put(&mut sms, "Text", "hello".to_string());
    put(&mut sms, "Timestamp", "2026-10-21T12:00:00Z".to_string());
    objects.insert(path("SMS", state.epoch), HashMap::from([(SMS.into(), sms)]));
    objects
}
impl Peer {
    fn start(bus: &Bus, epoch: u32) -> Self {
        let state = Arc::new(Mutex::new(State {
            epoch,
            sms_state: 3,
            modem_state: 8,
            lock: 1,
            ..State::default()
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let s = state.clone();
        let quit = stop.clone();
        let address = bus.address.clone();
        let (ready, wait) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut channel = dbus::channel::Channel::open_private(&address).unwrap();
            channel.register().unwrap();
            let connection = Connection::from(channel);
            connection.request_name(DEST, false, true, false).unwrap();
            connection.start_receive(
                MatchRule::new_method_call(),
                Box::new(move |message, connection| {
                    let member = message.member().unwrap().to_string();
                    let object = message.path().unwrap().to_string();
                    let mut state = s.lock().unwrap();
                    state.calls.push((object.clone(), member.clone()));
                    let error = |name: &str| {
                        message.error(
                            &dbus::strings::ErrorName::new(name).unwrap(),
                            &std::ffi::CString::new("credential secret must not be logged")
                                .unwrap(),
                        )
                    };
                    let reply = match member.as_str() {
                        "GetManagedObjects" => {
                            // MM only exports modem objects through ObjectManager;
                            // SIM, bearer and SMS interfaces are exported separately.
                            let mut managed = base_objects(&state);
                            managed.retain(|_, interfaces| interfaces.contains_key(MODEM));
                            message.method_return().append1(managed)
                        }
                        "GetAll" => {
                            if state.fail_get || state.fail_path.as_deref() == Some(object.as_str())
                            {
                                error("org.freedesktop.DBus.Error.Failed")
                            } else {
                                let (interface,): (String,) =
                                    message.read1().map(|x| (x,)).unwrap();
                                let mut objects = base_objects(&state);
                                match objects
                                    .remove(&Path::new(object.clone()).unwrap())
                                    .and_then(|mut i| i.remove(&interface))
                                {
                                    Some(properties) => message.method_return().append1(properties),
                                    None => error("org.freedesktop.DBus.Error.UnknownObject"),
                                }
                            }
                        }
                        "Connect" => {
                            let (properties,): (PropMap,) = message.read1().map(|x| (x,)).unwrap();
                            assert_eq!(number(&properties, "ip-type"), Some(1));
                            state.connected = true;
                            message.method_return().append1(path("Bearer", state.epoch))
                        }
                        "Disconnect" => {
                            state.connected = false;
                            message.method_return()
                        }
                        "Command" => {
                            let (command, _timeout): (String, u32) = message.read2().unwrap();
                            let fail = state.fail_auth && command.starts_with("AT+CGAUTH=");
                            state.calls.push((object, command));
                            if fail {
                                error("org.freedesktop.ModemManager1.Error.Core.Failed")
                            } else {
                                message.method_return().append1("OK")
                            }
                        }
                        "SetPowerState" if state.fail_power => {
                            error("org.freedesktop.ModemManager1.Error.Core.Failed")
                        }
                        "SendPin" => error(
                            "org.freedesktop.ModemManager1.Error.MobileEquipment.IncorrectPassword",
                        ),
                        "List" => message
                            .method_return()
                            .append1(vec![path("SMS", state.epoch)]),
                        "Create" => message.method_return().append1(path("SMS", state.epoch)),
                        "Delete"
                        | "Send"
                        | "EnablePin"
                        | "Enable"
                        | "SetPowerState"
                        | "SetInitialEpsBearerSettings"
                        | "Reset" => message.method_return(),
                        _ => error("org.freedesktop.DBus.Error.UnknownMethod"),
                    };
                    connection.send(reply).unwrap();
                    true
                }),
            );
            ready.send(()).unwrap();
            while !quit.load(Ordering::Relaxed) {
                connection.process(Duration::from_millis(5)).unwrap();
            }
        });
        wait.recv().unwrap();
        Self {
            state,
            stop,
            worker: Some(worker),
        }
    }
}
impl Drop for Peer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.worker.take().unwrap().join().unwrap();
    }
}

#[test]
fn real_dbus_round_trip_preserves_snapshot_session_and_sms_mappings() {
    let bus = Bus::start();
    let peer = Peer::start(&bus, 7);
    let mut control = MmControl::with_bus_address(&bus.address);
    let snapshot = control.snapshot().unwrap();
    assert_eq!(snapshot.sim, "present");
    assert_eq!(snapshot.sim_lock, "");
    assert!(snapshot.sim_lock_known);
    assert_eq!(snapshot.signal_quality, 61);
    assert_eq!(snapshot.access_tech, "4G");
    assert_eq!(snapshot.registration, "home");
    assert!(snapshot.pin_lock_enabled);
    assert!(!snapshot.bearer_up);
    let session = control.connect().unwrap().unwrap();
    assert_eq!(session.method, IpMethod::Static);
    assert_eq!(session.addr, "10.174.65.170");
    assert_eq!(session.prefix, 30);
    assert_eq!(session.gateway, "10.174.65.169");
    assert_eq!(session.dns, ["1.1.1.1"]);
    assert_eq!(session.mtu, Some(1428));
    assert_eq!(session.iface, "wwan0");
    assert!(control.snapshot().unwrap().bearer_up);
    let usage = control.bearer_usage().unwrap().unwrap();
    assert_eq!((usage.rx_bytes, usage.tx_bytes), (123, 456));
    let id = control.list_sms().unwrap().remove(0);
    assert_eq!(control.sms_props(&id).unwrap().kind, "received");
    peer.state.lock().unwrap().sms_state = 2;
    assert_eq!(control.sms_props(&id).unwrap().kind, "receiving");
    peer.state.lock().unwrap().sms_state = 1;
    assert_eq!(control.sms_props(&id).unwrap().kind, "stored");
    let id = control.create_sms("+123", "reply").unwrap();
    control.send_sms(&id).unwrap();
    control.delete_sms(&id).unwrap();
    assert_eq!(control.send_pin("secret"), Err(ModemError::WrongPin));
    control.disconnect().unwrap();
    assert!(!peer.state.lock().unwrap().connected);
}

#[test]
fn daemon_restart_rediscovers_paths_and_invalidates_applied_profile() {
    let bus = Bus::start();
    let peer = Peer::start(&bus, 1);
    let mut control = MmControl::with_bus_address(&bus.address);
    let configured = BearerProfile {
        apn: "internet.example".into(),
        auth: "none".into(),
        ..BearerProfile::default()
    };
    control.set_bearer_profile(&configured).unwrap();
    assert_eq!(
        control.get_bearer_profile().unwrap().apn,
        "internet.example"
    );
    control.connect().unwrap();
    drop(peer);
    let peer = Peer::start(&bus, 19);
    assert_eq!(
        control.command("AT+CGPS?", Duration::from_secs(1)).unwrap(),
        "OK"
    );
    assert_eq!(control.get_bearer_profile().unwrap().apn, "");
    assert!(peer
        .state
        .lock()
        .unwrap()
        .calls
        .iter()
        .filter(|(_, method)| method == "Command")
        .all(|(p, _)| p.ends_with("/19")));
    control.connect().unwrap();
    assert!(control.bearer.as_ref().unwrap().ends_with("/19"));
}

#[test]
fn failed_reads_and_failed_poweroff_do_not_fabricate_success_or_leak_payloads() {
    let bus = Bus::start();
    let peer = Peer::start(&bus, 3);
    let mut control = MmControl::with_bus_address(&bus.address);
    control.connect().unwrap();
    peer.state.lock().unwrap().fail_get = true;
    let error = control.snapshot().unwrap_err().to_string();
    assert!(!error.contains("secret"));
    assert!(error.contains("Failed"));
    {
        let mut state = peer.state.lock().unwrap();
        state.fail_get = false;
        state.fail_power = true;
        state.calls.clear();
    }
    assert!(control.power(false).is_err());
    let calls = &peer.state.lock().unwrap().calls;
    let positions: Vec<_> = calls
        .iter()
        .enumerate()
        .filter(|(_, (_, m))| matches!(m.as_str(), "Disconnect" | "Enable" | "SetPowerState"))
        .map(|(i, (_, m))| (i, m.as_str()))
        .collect();
    assert_eq!(
        positions.iter().map(|(_, m)| *m).collect::<Vec<_>>(),
        ["Disconnect", "Enable", "SetPowerState"]
    );
}

#[test]
fn absent_optional_properties_stay_unknown_and_data_method_is_explicit() {
    let snapshot = parse_snapshot(&PropMap::new(), &PropMap::new(), None);
    assert_eq!(snapshot.sim, "unknown");
    assert!(!snapshot.sim_lock_known);
    assert!(!snapshot.pin_lock_known);
    assert_eq!(snapshot.signal_quality, 255);
    let mut modem = PropMap::new();
    put(&mut modem, "StateFailedReason", 2u32);
    assert_eq!(parse_snapshot(&modem, &PropMap::new(), None).sim, "missing");
    let mut bearer = PropMap::new();
    put(&mut bearer, "Interface", "wwan0".to_string());
    assert_eq!(parse_session(&bearer).unwrap().method, IpMethod::Unknown);
    let mut ip = PropMap::new();
    put(&mut ip, "method", 3u32);
    put(&mut bearer, "Ip4Config", ip);
    assert_eq!(parse_session(&bearer).unwrap().method, IpMethod::Dhcp);
    put(&mut bearer, "Interface", "wwan0;bad".to_string());
    assert!(parse_session(&bearer).is_err());
}

#[test]
fn no_stats_is_unknown_and_per_attempt_counters_have_distinct_sessions() {
    assert!(parse_usage("/bearer/1", &PropMap::new(), false).is_none());
    let mut stats = PropMap::new();
    put(&mut stats, "rx-bytes", 8u64);
    put(&mut stats, "tx-bytes", 9u64);
    put(&mut stats, "attempts", 1u32);
    let first = parse_usage("/bearer/1", &stats, false).unwrap();
    put(&mut stats, "attempts", 2u32);
    assert_ne!(
        first.session,
        parse_usage("/bearer/1", &stats, false).unwrap().session
    );
}

#[test]
fn invalid_credentials_are_rejected_before_any_dbus_call() {
    let mut control = MmControl::with_bus_address("unix:path=/nonexistent/modem-test");
    let profile = BearerProfile {
        apn: "x\";AT".into(),
        ..BearerProfile::default()
    };
    assert!(matches!(
        control.set_bearer_profile(&profile),
        Err(ModemError::Io(_))
    ));
    assert!(control.command("AT\rAT", Duration::from_secs(1)).is_err());
}

#[test]
fn cold_start_enable_intent_survives_modemmanager_discovery_delay() {
    let bus = Bus::start();
    let mut control = MmControl::with_bus_address(&bus.address);
    assert_eq!(control.power(true), Err(ModemError::Unavailable));
    let peer = Peer::start(&bus, 6);
    peer.state.lock().unwrap().modem_state = 3;
    control.snapshot().unwrap();
    assert!(peer
        .state
        .lock()
        .unwrap()
        .calls
        .iter()
        .any(|(_, method)| method == "Enable"));
}

#[test]
fn no_auth_attach_quirk_is_tolerated_but_required_auth_failure_is_not_applied() {
    let bus = Bus::start();
    let peer = Peer::start(&bus, 3);
    peer.state.lock().unwrap().fail_auth = true;
    let mut control = MmControl::with_bus_address(&bus.address);
    let profile = BearerProfile {
        apn: "internet.example".into(),
        auth: "none".into(),
        ..BearerProfile::default()
    };
    control.set_bearer_profile(&profile).unwrap();
    let required = BearerProfile {
        auth: "pap".into(),
        username: "user".into(),
        password: "secret".into(),
        ..profile.clone()
    };
    assert!(control.set_bearer_profile(&required).is_err());
    assert!(control.get_bearer_profile().unwrap().eq_profile(&profile));
}

#[test]
fn pin2_and_puk2_allow_enable_and_data_with_separately_exported_sim() {
    for (lock, name) in [(3, "sim-pin2"), (5, "sim-puk2")] {
        let bus = Bus::start();
        let peer = Peer::start(&bus, 7);
        {
            let mut state = peer.state.lock().unwrap();
            state.lock = lock;
            state.modem_state = 3;
        }
        let mut control = MmControl::with_bus_address(&bus.address);
        control.power(true).unwrap();
        let snapshot = control.snapshot().unwrap();
        assert_eq!(snapshot.sim, "present");
        assert_eq!(snapshot.sim_lock, name);
        assert!(snapshot.sim_lock_known);
        assert_eq!(snapshot.iccid, "iccid");
        assert_eq!(snapshot.imsi, "imsi");
        assert!(peer
            .state
            .lock()
            .unwrap()
            .calls
            .iter()
            .any(|(_, m)| m == "Enable"));
        let session = control.connect().unwrap().unwrap();
        assert_eq!(session.addr, "10.174.65.170");
        // An active bearer is separately exported too. Reconciliation adopts
        // its actual path rather than issuing Connect on every monitor pass.
        control.connect().unwrap();
        assert!(control.snapshot().unwrap().bearer_up);
        assert_eq!(
            peer.state
                .lock()
                .unwrap()
                .calls
                .iter()
                .filter(|(_, m)| m == "Connect")
                .count(),
            1
        );
    }
}

#[test]
fn delayed_discovery_enables_secondary_locks_but_never_primary_locks() {
    for (lock, allowed) in [(1, true), (3, true), (5, true), (2, false), (4, false)] {
        let bus = Bus::start();
        let mut control = MmControl::with_bus_address(&bus.address);
        assert_eq!(control.power(true), Err(ModemError::Unavailable));
        let peer = Peer::start(&bus, 0);
        {
            let mut state = peer.state.lock().unwrap();
            state.lock = lock;
            state.modem_state = 3;
        }
        let snapshot = control.snapshot().unwrap();
        assert_eq!(snapshot.sim, if allowed { "present" } else { "locked" });
        assert_eq!(
            peer.state
                .lock()
                .unwrap()
                .calls
                .iter()
                .any(|(_, m)| m == "Enable"),
            allowed
        );
        peer.state.lock().unwrap().calls.clear();
        control.power(true).unwrap();
        assert_eq!(
            peer.state
                .lock()
                .unwrap()
                .calls
                .iter()
                .any(|(_, m)| m == "Enable"),
            allowed
        );
    }
}

#[test]
fn failed_separate_sim_or_bearer_read_never_fabricates_absence_or_disconnect() {
    let bus = Bus::start();
    let peer = Peer::start(&bus, 2);
    let mut control = MmControl::with_bus_address(&bus.address);
    control.connect().unwrap();
    for kind in ["SIM", "Bearer"] {
        peer.state.lock().unwrap().fail_path = Some(path(kind, 2).to_string());
        assert!(
            control.snapshot().is_err(),
            "{kind} read failure became an absent/down observation"
        );
        assert_eq!(
            control.bearer.as_deref(),
            Some("/org/freedesktop/ModemManager1/Bearer/2")
        );
        peer.state.lock().unwrap().fail_path = None;
        assert!(control.snapshot().unwrap().bearer_up);
    }
}
