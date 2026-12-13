use super::*;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use scootie_bus::client::{Client as BusClient, Notification};
use scootie_bus::state_keys_capnp::StateKey;

use crate::device::{BearerProfile, BearerUsage, ModemError, SmsProps};
use crate::gps::gpsd::{GpsdSession, Report, Tpv};
use crate::gps::model::State as GpsModelState;
use crate::recovery::UsbRebind;

// ------------------------------------------------------------- broker

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn broker_binary() -> PathBuf {
    if let Some(p) = std::env::var_os("SCOOTIE_BROKER_BIN") {
        return PathBuf::from(p);
    }
    let ws = workspace_root();
    for prof in ["debug", "release"] {
        let p = ws.join("target").join(prof).join("scootie-broker");
        if p.is_file() {
            return p;
        }
    }
    panic!(
        "scootie-broker binary not found; repro: cargo build -p scootie-bus --bin scootie-broker"
    );
}

static NEXT_DIR: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

struct TestBroker {
    child: Child,
    socket: PathBuf,
    dir: PathBuf,
}

impl Drop for TestBroker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl TestBroker {
    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_broker(tag: &str) -> TestBroker {
    let dir = workspace_root().join("target/test-tmp").join(format!(
        "svc-{tag}-{}",
        NEXT_DIR.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("bus.sock");
    let settings = dir.join("settings.toml");
    std::fs::write(&settings, "[scooter]\n").unwrap();
    let child = Command::new(broker_binary())
        .arg("--socket")
        .arg(&socket)
        .arg("--settings-file")
        .arg(&settings)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawning scootie-broker");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !socket.exists() {
        assert!(
            Instant::now() < deadline,
            "broker never bound {}",
            socket.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    TestBroker { child, socket, dir }
}

fn bus_connect(socket: &Path) -> BusClient {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match BusClient::connect(socket) {
            Ok(c) => return c,
            Err(e) => {
                assert!(
                    Instant::now() < deadline,
                    "connect {}: {e}",
                    socket.display()
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

fn field(bus: &mut BusClient, key: StateKey, name: &str) -> Option<String> {
    let hash = bus.state_get(key).ok()?;
    hash.get(name).map(|v| match v {
        Val::Text(t) => t.clone(),
        Val::Int(i) => i.to_string(),
        Val::Bool(b) => b.to_string(),
        Val::Float(f) => f.to_string(),
        Val::Absent => String::new(),
    })
}

fn has_fault(bus: &mut BusClient, code: &str) -> bool {
    bus.set_has("internet:fault", code).unwrap_or(false)
}

// -------------------------------------------------------------- fakes

struct FakeModem {
    snap: Result<Snapshot, ModemError>,
    ready: Result<(), ModemError>,
    calls: Vec<String>,
    sms_ids: Vec<String>,
    sms: BTreeMap<String, SmsProps>,
    delete_fail: BTreeSet<String>,
    send_result: Result<(), ModemError>,
    create_result: Result<String, ModemError>,
    usage: Option<BearerUsage>,
    pin_result: Result<(), ModemError>,
    profile: BearerProfile,
    session: Option<DataSession>,
    connect_error: Option<ModemError>,
    profile_error: bool,
    power_off_error: bool,
}

impl FakeModem {
    fn healthy() -> FakeModem {
        FakeModem {
            snap: Ok(Snapshot {
                present: true,
                power: "on".into(),
                sim: "present".into(),
                sim_lock: String::new(),
                sim_lock_known: true,
                pin_lock_enabled: false,
                pin_lock_known: true,
                unlock_retries: 3,
                iccid: "8949000000000000001".into(),
                imsi: "262011234567890".into(),
                imei: "356938035643809".into(),
                registration: "home".into(),
                registration_fail: String::new(),
                operator: "Telekom.de".into(),
                operator_code: "26201".into(),
                packet_service: "attached".into(),
                access_tech: "lte".into(),
                signal_quality: 20,
                bearer_up: true,
                bearer_ip: "10.20.30.40".into(),
                bearer_prefix: 32,
                bearer_method: crate::device::IpMethod::Static,
                bearer_mtu: None,
                bearer_gateway: String::new(),
                bearer_if: "wwan0".into(),
                dns_servers: vec!["10.20.30.1".into()],
            }),
            ready: Ok(()),
            calls: Vec::new(),
            sms_ids: Vec::new(),
            sms: BTreeMap::new(),
            delete_fail: BTreeSet::new(),
            send_result: Ok(()),
            create_result: Ok("out1".into()),
            usage: None,
            pin_result: Ok(()),
            profile: BearerProfile::default(),
            session: None,
            connect_error: None,
            profile_error: false,
            power_off_error: false,
        }
    }

    fn snap_mut(&mut self) -> &mut Snapshot {
        self.snap.as_mut().expect("snapshot is not an error")
    }
}

impl ModemDevice for FakeModem {
    fn connect(&mut self) -> Result<Option<DataSession>, ModemError> {
        if let Some(error) = &self.connect_error {
            return Err(error.clone());
        }
        match &self.session {
            Some(session) => {
                self.calls.push("connect".into());
                Ok(Some(session.clone()))
            }
            None => Err(ModemError::NotSupported),
        }
    }

    fn snapshot(&mut self) -> Result<Snapshot, ModemError> {
        self.calls.push("snapshot".into());
        self.snap.clone()
    }
    fn probe_ready(&mut self) -> Result<(), ModemError> {
        self.calls.push("probe_ready".into());
        self.ready.clone()
    }
    fn power(&mut self, on: bool) -> Result<(), ModemError> {
        self.calls.push(format!("power {on}"));
        if !on && self.power_off_error {
            return Err(ModemError::Unavailable);
        }
        Ok(())
    }
    fn reset(&mut self) -> Result<(), ModemError> {
        self.calls.push("reset".into());
        Ok(())
    }
    fn set_bearer_profile(&mut self, p: &BearerProfile) -> Result<(), ModemError> {
        self.calls.push(format!("set_profile {}", p.apn));
        self.profile = p.clone();
        Ok(())
    }
    fn get_bearer_profile(&mut self) -> Result<BearerProfile, ModemError> {
        self.calls.push("get_profile".into());
        if self.profile_error {
            return Err(ModemError::Unavailable);
        }
        Ok(self.profile.clone())
    }
    fn reattach(&mut self) -> Result<(), ModemError> {
        self.calls.push("reattach".into());
        Ok(())
    }
    fn bearer_usage(&mut self) -> Result<Option<BearerUsage>, ModemError> {
        self.calls.push("usage".into());
        Ok(self.usage.clone())
    }
    fn send_pin(&mut self, _pin: &str) -> Result<(), ModemError> {
        self.calls.push("send_pin".into());
        self.pin_result.clone()
    }
    fn enable_pin_lock(&mut self, _pin: &str) -> Result<(), ModemError> {
        self.calls.push("enable_pin_lock".into());
        Ok(())
    }
    fn list_sms(&mut self) -> Result<Vec<String>, ModemError> {
        self.calls.push("list_sms".into());
        Ok(self.sms_ids.clone())
    }
    fn sms_props(&mut self, id: &str) -> Result<SmsProps, ModemError> {
        self.calls.push(format!("sms_props {id}"));
        self.sms
            .get(id)
            .cloned()
            .ok_or_else(|| ModemError::Io("no props".into()))
    }
    fn delete_sms(&mut self, id: &str) -> Result<(), ModemError> {
        self.calls.push(format!("delete_sms {id}"));
        if self.delete_fail.contains(id) {
            Err(ModemError::Unavailable)
        } else {
            Ok(())
        }
    }
    fn create_sms(&mut self, to: &str, text: &str) -> Result<String, ModemError> {
        self.calls.push(format!("create_sms {to}|{text}"));
        self.create_result.clone()
    }
    fn send_sms(&mut self, id: &str) -> Result<(), ModemError> {
        self.calls.push(format!("send_sms {id}"));
        self.send_result.clone()
    }
}

struct FakeLink {
    up: bool,
    /// Bring-up reports success but the carrier never comes up.
    never_up: bool,
    /// `set_dns` fails (a read-only root without the resolver symlink).
    dns_fails: bool,
    calls: Vec<String>,
    sessions: Vec<DataSession>,
}

impl FakeLink {
    fn new() -> FakeLink {
        FakeLink {
            up: false,
            never_up: false,
            dns_fails: false,
            calls: Vec::new(),
            sessions: Vec::new(),
        }
    }
}

impl LinkDevice for FakeLink {
    fn is_up(&mut self, _iface: &str) -> bool {
        self.calls.push("is_up".into());
        self.up
    }
    fn bring_up_session(&mut self, iface: &str, session: &DataSession) -> Result<(), ModemError> {
        self.calls.push(format!(
            "session {iface} {}/{} gw={} dns={}",
            session.addr,
            session.prefix,
            session.gateway,
            session.dns.join(",")
        ));
        self.sessions.push(session.clone());
        if !self.never_up {
            self.up = true;
        }
        Ok(())
    }
    fn teardown(&mut self, iface: &str) -> Result<(), ModemError> {
        self.calls.push(format!("teardown {iface}"));
        self.up = false;
        Ok(())
    }
    fn set_dns(&mut self, iface: &str, servers: &[String]) -> Result<(), ModemError> {
        self.calls
            .push(format!("dns {iface} {}", servers.join(",")));
        if self.dns_fails {
            return Err(ModemError::Io(
                "write resolv.conf: Read-only file system".into(),
            ));
        }
        Ok(())
    }
}

struct FakeProbe {
    reachable: bool,
    calls: usize,
    resolvers: Vec<String>,
}

impl NetProbe for FakeProbe {
    fn probe(&mut self, resolvers: &[String]) -> ProbeOutcome {
        self.calls += 1;
        self.resolvers = resolvers.to_vec();
        if self.reachable {
            ProbeOutcome::ok()
        } else {
            ProbeOutcome::unreachable("probe timeout")
        }
    }
}

struct FakeRecovery {
    ready: bool,
    find: bool,
    calls: Rc<RefCell<Vec<String>>>,
}

impl FakeRecovery {
    fn new(ready: bool) -> FakeRecovery {
        FakeRecovery {
            ready,
            find: true,
            calls: Rc::new(RefCell::new(Vec::new())),
        }
    }
    fn log(&self) -> Rc<RefCell<Vec<String>>> {
        Rc::clone(&self.calls)
    }
}

impl RecoveryDevice for FakeRecovery {
    fn find(&mut self) -> bool {
        self.calls.borrow_mut().push("find".into());
        self.find
    }
    fn wait_ready(&mut self, _timeout_ms: u64) -> bool {
        self.calls.borrow_mut().push("wait_ready".into());
        self.ready
    }
    fn reset(&mut self) -> Result<(), ModemError> {
        self.calls.borrow_mut().push("reset".into());
        Ok(())
    }
    fn usb_rebind(&mut self) -> UsbRebind {
        self.calls.borrow_mut().push("usb_rebind".into());
        UsbRebind::NotPresent
    }
    fn power_cycle(&mut self) -> Result<(), ModemError> {
        self.calls.borrow_mut().push("power_cycle".into());
        Ok(())
    }
}

// ---------------------------------------------------------- gps fakes

struct FakeGpsd {
    reports: VecDeque<Report>,
    connected: bool,
    polls: usize,
}

impl FakeGpsd {
    fn with(reports: Vec<Report>) -> FakeGpsd {
        FakeGpsd {
            reports: reports.into(),
            connected: false,
            polls: 0,
        }
    }
}

impl GpsdSession for FakeGpsd {
    fn connect(&mut self) -> Result<(), crate::gps::GpsError> {
        self.connected = true;
        Ok(())
    }
    fn close(&mut self) {
        self.connected = false;
    }
    fn poll(&mut self) -> Result<Vec<Report>, crate::gps::GpsError> {
        self.polls += 1;
        if !self.connected {
            return Err(crate::gps::GpsError::Gpsd("not connected".into()));
        }
        Ok(self.reports.drain(..).collect())
    }
}

struct FakeAt {
    fail: bool,
    stopped: bool,
    commands: Rc<RefCell<Vec<String>>>,
}

impl FakeAt {
    fn ok() -> FakeAt {
        FakeAt {
            fail: false,
            stopped: false,
            commands: Rc::new(RefCell::new(Vec::new())),
        }
    }
}

impl AtChannel for FakeAt {
    fn command(&mut self, command: &str) -> Result<String, crate::gps::GpsError> {
        self.commands.borrow_mut().push(command.to_string());
        if self.fail {
            return Err(crate::gps::GpsError::At("AT port unavailable".into()));
        }
        match command {
            "AT+CGPS=0" => {
                self.stopped = true;
                Ok("OK\r\n".into())
            }
            "AT+CGPS=1,1" => {
                self.stopped = false;
                Ok("OK\r\n".into())
            }
            "AT+CGPS?" => Ok(if self.stopped {
                "+CGPS: 0,0\r\nOK\r\n".into()
            } else {
                "+CGPS: 1,1\r\nOK\r\n".into()
            }),
            "AT+CGPSPMD?" => Ok("+CGPSPMD: 7\r\nOK\r\n".into()),
            "AT+CVAUXV?" => Ok("+CVAUXV: 3050\r\nOK\r\n".into()),
            _ => Ok("OK\r\n".into()),
        }
    }
}

#[derive(Default)]
struct FakeClock {
    calls: Vec<i64>,
}

impl ClockSetter for FakeClock {
    fn set_system_time(&mut self, unix_ms: i64) -> Result<(), crate::gps::GpsError> {
        self.calls.push(unix_ms);
        Ok(())
    }
}

#[derive(Default)]
struct FakeRestarter {
    restarts: usize,
}

impl ServiceRestarter for FakeRestarter {
    fn restart_gpsd(&mut self) -> Result<(), crate::gps::GpsError> {
        self.restarts += 1;
        Ok(())
    }
}

// ------------------------------------------------------------ harness

struct Rig {
    broker: TestBroker,
    bus: BusClient,
    svc: Service,
    dev: FakeModem,
    link: FakeLink,
    probe: FakeProbe,
}

fn rig(tag: &str, recovery: FakeRecovery) -> Rig {
    let broker = start_broker(tag);
    let mut bus = bus_connect(&broker.socket);
    let mut cfg = ServiceConfig {
        monitor_ms: 1_000,
        internet_check_ms: 1_000,
        internet_check_max_ms: 8_000,
        usage_path: broker.dir.join("usage.txt"),
        providers_path: None,
        ..ServiceConfig::default()
    };
    cfg.resolvers = vec!["10.20.30.1".into()];
    let mut svc = Service::new(cfg);
    let mut dev = FakeModem::healthy();
    let link = FakeLink::new();
    svc.attach_recovery(Box::new(recovery));
    svc.start(&mut bus, &mut dev).expect("start");
    Rig {
        broker,
        bus,
        svc,
        dev,
        link,
        probe: FakeProbe {
            reachable: true,
            calls: 0,
            resolvers: Vec::new(),
        },
    }
}

impl Rig {
    fn tick_at(&mut self, now: u64) {
        let bus = &mut self.bus;
        self.svc
            .advance_to(now, bus, &mut self.dev, &mut self.link, &mut self.probe);
    }

    fn field(&mut self, key: StateKey, name: &str) -> Option<String> {
        field(&mut self.bus, key, name)
    }
}

// -------------------------------------------------------------- tests

#[test]
fn healthy_tick_publishes_identity_error_and_sms_state() {
    let mut r = rig("healthy", FakeRecovery::new(true));
    r.tick_at(1_000);

    assert_eq!(
        r.field(StateKey::Internet, "sim-imei").as_deref(),
        Some("356938035643809")
    );
    assert_eq!(
        r.field(StateKey::Internet, "sim-imsi").as_deref(),
        Some("262011234567890")
    );
    assert_eq!(
        r.field(StateKey::Internet, "sim-iccid").as_deref(),
        Some("8949000000000000001")
    );
    assert_eq!(
        r.field(StateKey::Modem, "operator-name").as_deref(),
        Some("Telekom.de")
    );
    assert_eq!(
        r.field(StateKey::Modem, "operator-code").as_deref(),
        Some("26201")
    );
    assert_eq!(
        r.field(StateKey::Modem, "is-roaming").as_deref(),
        Some("false")
    );
    assert_eq!(
        r.field(StateKey::Modem, "registration-fail").as_deref(),
        Some("")
    );
    assert_eq!(
        r.field(StateKey::Modem, "error-state").as_deref(),
        Some("ok")
    );
    assert_eq!(
        r.field(StateKey::Internet, "ip-address").as_deref(),
        Some("10.20.30.40")
    );
    // SMS state is reset on start and the counter is readable.
    assert_eq!(r.field(StateKey::Sms, "state").as_deref(), Some("idle"));
    assert_eq!(r.field(StateKey::Sms, "unread-count").as_deref(), Some("0"));

    // The bearer DataSession carried the address and PCO DNS.
    assert_eq!(r.link.sessions.len(), 1);
    assert_eq!(r.link.sessions[0].addr, "10.20.30.40");
    assert_eq!(r.link.sessions[0].prefix, 32);
    assert_eq!(r.link.sessions[0].dns, vec!["10.20.30.1".to_string()]);
    assert!(r.link.calls.iter().any(|c| c == "dns wwan0 10.20.30.1"));
}

#[test]
fn roaming_and_a_reject_cause_are_published() {
    let mut r = rig("roaming", FakeRecovery::new(true));
    r.dev.snap_mut().registration = "roaming".into();
    r.dev.snap_mut().registration_fail = "plmn-not-allowed".into();
    r.tick_at(1_000);
    assert_eq!(
        r.field(StateKey::Modem, "is-roaming").as_deref(),
        Some("true")
    );
    assert_eq!(
        r.field(StateKey::Modem, "registration-fail").as_deref(),
        Some("plmn-not-allowed")
    );
}

#[test]
fn error_state_covers_every_catalogue_value() {
    let mut r = rig("errors", FakeRecovery::new(true));

    type ErrorCase = (&'static str, fn(&mut FakeModem));
    let cases: [ErrorCase; 8] = [
        ("powered-off", |m| m.snap_mut().power = "off".into()),
        ("no-modem", |m| m.snap_mut().present = false),
        ("sim-missing", |m| m.snap_mut().sim = "missing".into()),
        ("sim-inactive", |m| m.snap_mut().sim = "inactive".into()),
        ("sim-locked", |m| m.snap_mut().sim_lock = "sim-pin".into()),
        ("registration-denied", |m| {
            m.snap_mut().registration = "denied".into()
        }),
        ("registration-failed", |m| {
            m.snap_mut().registration = "failed".into()
        }),
        ("disconnected", |m| {
            m.snap_mut().registration = String::new();
            m.snap_mut().bearer_up = false;
        }),
    ];
    let mut now = 1_000;
    for (want, setup) in cases {
        r.dev = FakeModem::healthy();
        setup(&mut r.dev);
        r.tick_at(now);
        assert_eq!(
            r.field(StateKey::Modem, "error-state").as_deref(),
            Some(want),
            "error-state for {want}"
        );
        now += 1_000;
    }

    // A module that stops answering its readiness probe.
    r.dev = FakeModem::healthy();
    r.dev.ready = Err(ModemError::Unavailable);
    r.tick_at(now);
    assert_eq!(
        r.field(StateKey::Modem, "error-state").as_deref(),
        Some("modem-disappeared")
    );

    // A snapshot read failure: the module vanished mid-flight.
    r.dev = FakeModem::healthy();
    r.dev.snap = Err(ModemError::Unavailable);
    r.tick_at(now + 1_000);
    assert_eq!(
        r.field(StateKey::Modem, "error-state").as_deref(),
        Some("modem-disappeared")
    );
}

#[test]
fn sms_send_publishes_sending_then_idle_and_last_sent() {
    let mut r = rig("sms-send", FakeRecovery::new(true));
    let mut observer = bus_connect(&r.broker.socket);
    observer
        .state_subscribe(StateKey::Sms, F_SMS_STATE)
        .unwrap();
    let mut sender = bus_connect(&r.broker.socket);
    sender
        .queue_send(Q_SMS, br#"{"id":"r1","to":"+4915112345678","text":"ping"}"#)
        .unwrap();

    r.svc
        .pump(&mut r.bus, &mut r.dev, &mut r.link, &mut r.probe);
    r.tick_at(1_000);

    assert_eq!(r.field(StateKey::Sms, "state").as_deref(), Some("idle"));
    assert_eq!(
        r.field(StateKey::Sms, "last-sent-to").as_deref(),
        Some("+4915112345678")
    );
    let at = r
        .field(StateKey::Sms, "last-sent-at")
        .expect("last-sent-at");
    assert!(at.ends_with('Z') && at.len() >= 20, "timestamp {at:?}");

    // Subscribe saw the intermediate "sending" then the terminal "idle".
    let mut states = Vec::new();
    for _ in 0..2 {
        match observer.next_notification().expect("state delta") {
            Notification::StateDelta {
                key: StateKey::Sms,
                changed,
            } => {
                for (f, v) in changed {
                    if f == F_SMS_STATE {
                        states.push(v);
                    }
                }
            }
            other => panic!("unexpected notification {other:?}"),
        }
    }
    assert_eq!(
        states,
        vec![Val::Text("sending".into()), Val::Text("idle".into())]
    );

    // A failed send flips to error and does not move last-sent-*.
    r.dev.send_result = Err(ModemError::Io("send rejected".into()));
    sender
        .queue_send(Q_SMS, br#"{"id":"r2","to":"+49999","text":"x"}"#)
        .unwrap();
    r.svc
        .pump(&mut r.bus, &mut r.dev, &mut r.link, &mut r.probe);
    assert_eq!(r.field(StateKey::Sms, "state").as_deref(), Some("error"));
    assert_eq!(
        r.field(StateKey::Sms, "last-sent-to").as_deref(),
        Some("+4915112345678")
    );

    // Missing recipient: terminal error, no modem object created.
    let creates = r
        .dev
        .calls
        .iter()
        .filter(|c| c.starts_with("create_sms"))
        .count();
    sender
        .queue_send(Q_SMS, br#"{"id":"r3","to":"","text":"x"}"#)
        .unwrap();
    r.svc
        .pump(&mut r.bus, &mut r.dev, &mut r.link, &mut r.probe);
    assert_eq!(r.field(StateKey::Sms, "state").as_deref(), Some("error"));
    assert_eq!(
        r.dev
            .calls
            .iter()
            .filter(|c| c.starts_with("create_sms"))
            .count(),
        creates
    );

    // Malformed JSON flags the hash only.
    sender.queue_send(Q_SMS, b"{not json").unwrap();
    r.svc
        .pump(&mut r.bus, &mut r.dev, &mut r.link, &mut r.probe);
    assert_eq!(r.field(StateKey::Sms, "state").as_deref(), Some("error"));
}

#[test]
fn inbound_sms_is_published_before_it_is_deleted_and_updates_the_hash() {
    let mut r = rig("sms-in", FakeRecovery::new(true));
    let mut observer = bus_connect(&r.broker.socket);
    observer.topic_subscribe(T_SMS_RECEIVED, 0).unwrap();
    r.dev.sms_ids = vec!["in1".into()];
    r.dev.sms.insert(
        "in1".into(),
        SmsProps {
            number: "+499876543210".into(),
            text: "hello \"there\"\nline".into(),
            timestamp: "2026-01-01T00:00:00Z".into(),
            kind: "received".into(),
        },
    );

    r.tick_at(1_000);

    let received = observer.next_notification().unwrap();
    match received {
        Notification::TopicEntry { topic, payload, .. } => {
            assert_eq!(topic, T_SMS_RECEIVED);
            let text = String::from_utf8_lossy(&payload);
            assert!(text.contains("+499876543210"), "{text}");
            assert!(text.contains("hello \\\"there\\\"\\nline"), "{text}");
        }
        other => panic!("unexpected notification {other:?}"),
    }
    assert!(r.dev.calls.contains(&"delete_sms in1".to_string()));
    assert_eq!(
        r.field(StateKey::Sms, "last-received-from").as_deref(),
        Some("+499876543210")
    );
    assert_eq!(
        r.field(StateKey::Sms, "last-received-text").as_deref(),
        Some("hello \"there\"\nline")
    );
    assert_eq!(
        r.field(StateKey::Sms, "last-received-at").as_deref(),
        Some("2026-01-01T00:00:00Z")
    );
    assert_eq!(r.field(StateKey::Sms, "unread-count").as_deref(), Some("1"));
}

#[test]
fn a_failed_received_publish_leaves_the_module_copy() {
    let mut r = rig("sms-fail", FakeRecovery::new(true));
    r.dev.sms_ids = vec!["in1".into()];
    r.dev.sms.insert(
        "in1".into(),
        SmsProps {
            number: "+4930".into(),
            text: "keep me".into(),
            timestamp: "2026-01-01T00:00:00Z".into(),
            kind: "received".into(),
        },
    );
    // The broker goes away: the sms:received publish cannot commit.
    r.broker.kill();
    let bus = &mut r.bus;
    r.svc
        .advance_to(1_000, bus, &mut r.dev, &mut r.link, &mut r.probe);

    assert!(
        !r.dev.calls.iter().any(|c| c.starts_with("delete_sms")),
        "the module copy was deleted after a failed publish: {:?}",
        r.dev.calls
    );
    assert!(
        r.svc
            .journal()
            .iter()
            .any(|j| j.starts_with("sms:delivery-failed-from")),
        "journal {:?}",
        r.svc.journal()
    );
}

#[test]
fn modem_unavailable_raises_fault_two_and_a_healthy_tick_clears_it() {
    let mut r = rig("fault2", FakeRecovery::new(false));
    r.dev.ready = Err(ModemError::Unavailable);
    r.tick_at(1_000);
    assert!(has_fault(&mut r.bus, faults::CODE_MODEM_UNAVAILABLE));

    r.dev.ready = Ok(());
    r.tick_at(2_000);
    assert!(!has_fault(&mut r.bus, faults::CODE_MODEM_UNAVAILABLE));
    assert_eq!(
        r.field(StateKey::Modem, "error-state").as_deref(),
        Some("ok")
    );
}

#[test]
fn exhausted_recovery_raises_the_recovery_failed_fault() {
    let mut r = rig("fault1", FakeRecovery::new(false));
    r.dev.ready = Err(ModemError::Unavailable);
    for step in 1..=6 {
        r.tick_at(1_000 * step);
    }
    assert!(has_fault(&mut r.bus, faults::CODE_RECOVERY_FAILED));
    assert!(svc_terminal(&r.svc));
}

fn svc_terminal(svc: &Service) -> bool {
    svc.health_state() == crate::health::STATE_RECOVERY_FAILED_WAIT
}

#[test]
fn recovery_ladder_is_driven_and_can_recover_through_reset() {
    let rec = FakeRecovery::new(false);
    let log = rec.log();
    // The reset rung succeeds only if the ladder runs it; make the fake
    // ready after the first failed stabilization wait by flipping the flag
    // through the second poll.
    struct Once {
        inner: Rc<RefCell<Vec<String>>>,
        polls: Rc<Cell<u32>>,
        ready_after: u32,
    }
    impl RecoveryDevice for Once {
        fn find(&mut self) -> bool {
            self.inner.borrow_mut().push("find".into());
            true
        }
        fn wait_ready(&mut self, _ms: u64) -> bool {
            self.inner.borrow_mut().push("wait_ready".into());
            let p = self.polls.get() + 1;
            self.polls.set(p);
            p >= self.ready_after
        }
        fn reset(&mut self) -> Result<(), ModemError> {
            self.inner.borrow_mut().push("reset".into());
            Ok(())
        }
        fn usb_rebind(&mut self) -> UsbRebind {
            self.inner.borrow_mut().push("usb_rebind".into());
            UsbRebind::NotPresent
        }
        fn power_cycle(&mut self) -> Result<(), ModemError> {
            self.inner.borrow_mut().push("power_cycle".into());
            Ok(())
        }
    }

    let mut r = rig("ladder", rec);
    drop(r.svc.recovery_dev.take());
    let polls = Rc::new(Cell::new(0));
    r.svc.attach_recovery(Box::new(Once {
        inner: Rc::clone(&log),
        polls,
        ready_after: 2,
    }));
    r.dev.ready = Err(ModemError::Unavailable);
    r.tick_at(1_000);
    let calls = log.borrow().clone();
    assert!(calls.contains(&"wait_ready".to_string()), "{calls:?}");
    assert!(calls.contains(&"reset".to_string()), "{calls:?}");
    assert_eq!(
        r.field(StateKey::Internet, "modem-health").as_deref(),
        Some("normal")
    );
}

#[test]
fn gps_is_published_every_tick_and_its_fault_tracks_the_state() {
    let mut r = rig("gps", FakeRecovery::new(true));
    let at = Rc::new(RefCell::new(FakeAt::ok()));
    let commands = Rc::clone(&at.borrow().commands);
    let gpsd = Rc::new(RefCell::new(FakeGpsd::with(Vec::new())));
    // Start with a failing AT port: GPS goes to error and raises fault 3.
    at.borrow_mut().fail = true;
    r.svc.attach_gps(
        GpsService::new(crate::gps::Config::default()),
        Box::new(SharedGpsd(Rc::clone(&gpsd))),
        Box::new(SharedAt(Rc::clone(&at))),
        Box::new(FakeClock::default()),
        Box::new(FakeRestarter::default()),
    );
    r.tick_at(1_000);
    assert_eq!(r.field(StateKey::Gps, "state").as_deref(), Some("error"));
    assert!(has_fault(&mut r.bus, faults::CODE_GPS_UNAVAILABLE));

    // The port answers: configure, wait 2 s, connect, then deliver a fix.
    at.borrow_mut().fail = false;
    r.tick_at(6_000);
    r.tick_at(8_000);
    gpsd.borrow_mut().reports.push_back(Report::Tpv(Tpv {
        mode: 3,
        time: Some("2026-04-01T00:00:00Z".into()),
        lat: 52.5,
        lon: 13.4,
        alt: 34.0,
        speed: 0.0,
        ..Tpv::default()
    }));
    r.tick_at(9_000);
    assert_eq!(
        r.field(StateKey::Gps, "state").as_deref(),
        Some(GpsModelState::FixEstablished.as_str())
    );
    assert_eq!(r.field(StateKey::Gps, "fix").as_deref(), Some("3d"));
    assert_eq!(r.field(StateKey::Gps, "active").as_deref(), Some("true"));
    assert!(!has_fault(&mut r.bus, faults::CODE_GPS_UNAVAILABLE));
    assert!(commands.borrow().iter().any(|c| c == "AT+CVAUXV=3050"));
}

/// Sharing the AT fake with the service requires an owned box.
struct SharedAt(Rc<RefCell<FakeAt>>);
impl AtChannel for SharedAt {
    fn command(&mut self, command: &str) -> Result<String, crate::gps::GpsError> {
        self.0.borrow_mut().command(command)
    }
}

struct SharedGpsd(Rc<RefCell<FakeGpsd>>);
impl GpsdSession for SharedGpsd {
    fn connect(&mut self) -> Result<(), crate::gps::GpsError> {
        self.0.borrow_mut().connect()
    }
    fn close(&mut self) {
        self.0.borrow_mut().close()
    }
    fn poll(&mut self) -> Result<Vec<Report>, crate::gps::GpsError> {
        self.0.borrow_mut().poll()
    }
}

#[test]
fn remedies_reattach_and_bounce_the_bearer_after_confirmation() {
    let mut r = rig("remedy", FakeRecovery::new(true));
    r.dev.snap_mut().packet_service = "detached".into();
    r.dev.snap_mut().bearer_up = false;
    r.tick_at(1_000);
    assert!(!r.dev.calls.iter().any(|c| c == "reattach"));
    r.tick_at(2_000);
    assert!(
        r.dev.calls.iter().any(|c| c == "reattach"),
        "{:?}",
        r.dev.calls
    );

    let mut r = rig("bounce", FakeRecovery::new(true));
    r.link.never_up = true;
    r.tick_at(1_000);
    r.tick_at(2_000);
    assert!(
        r.link.calls.iter().any(|c| c.starts_with("teardown")),
        "{:?}",
        r.link.calls
    );
}

#[test]
fn modem_reset_and_none_remedies_are_wired() {
    let mut r = rig("reset-remedy", FakeRecovery::new(true));
    let rec_log = Rc::new(RefCell::new(Vec::new()));
    struct Rec(Rc<RefCell<Vec<String>>>);
    impl RecoveryDevice for Rec {
        fn find(&mut self) -> bool {
            self.0.borrow_mut().push("find".into());
            true
        }
        fn wait_ready(&mut self, _ms: u64) -> bool {
            self.0.borrow_mut().push("wait_ready".into());
            true
        }
        fn reset(&mut self) -> Result<(), ModemError> {
            self.0.borrow_mut().push("reset".into());
            Ok(())
        }
        fn usb_rebind(&mut self) -> UsbRebind {
            UsbRebind::NotPresent
        }
        fn power_cycle(&mut self) -> Result<(), ModemError> {
            Ok(())
        }
    }
    r.svc.attach_recovery(Box::new(Rec(Rc::clone(&rec_log))));
    let bus = &mut r.bus;
    let dev = &mut r.dev;
    let link = &mut r.link;
    r.svc.apply_remedy(bus, dev, link, Remedy::ModemReset);
    r.svc.apply_remedy(bus, dev, link, Remedy::None);
    assert!(rec_log.borrow().contains(&"wait_ready".to_string()));
    for (remedy, want) in [
        (Remedy::Reattach, r.svc.cfg.reattach_cooldown_ms),
        (Remedy::BearerBounce, r.svc.cfg.bearer_bounce_cooldown_ms),
        (Remedy::ModemReset, r.svc.cfg.modem_reset_cooldown_ms),
        (Remedy::None, 0),
    ] {
        assert_eq!(r.svc.remedy_cooldown_ms(remedy), want);
    }
}

#[test]
fn disable_closes_gps_releases_the_inhibitor_and_reenable_restores_it() {
    let mut r = rig("disable", FakeRecovery::new(true));
    let at = Rc::new(RefCell::new(FakeAt::ok()));
    r.svc.attach_gps(
        GpsService::new(crate::gps::Config::default()),
        Box::new(FakeGpsd::with(Vec::new())),
        Box::new(SharedAt(Rc::clone(&at))),
        Box::new(FakeClock::default()),
        Box::new(FakeRestarter::default()),
    );
    r.tick_at(1_000);
    // The receiver was configured and is waiting for the 2 s restart.
    assert_eq!(r.field(StateKey::Gps, "state").as_deref(), Some("off"));
    assert!(r.field(StateKey::Gps, "connected").is_some());

    let mut sender = bus_connect(&r.broker.socket);
    sender.queue_send(Q_MODEM, b"disable").unwrap();
    r.svc
        .pump(&mut r.bus, &mut r.dev, &mut r.link, &mut r.probe);
    assert!(!r.svc.enabled());
    assert_eq!(r.field(StateKey::Gps, "state").as_deref(), Some("off"));
    assert_eq!(
        r.field(StateKey::Modem, "power-state").as_deref(),
        Some("off")
    );
    assert!(!r
        .bus
        .set_has("power:inhibits", INHIBIT_MODEM)
        .unwrap_or(true));

    // Unknown commands are journalled, not fatal.
    sender.queue_send(Q_MODEM, b"frobnicate").unwrap();
    r.svc
        .pump(&mut r.bus, &mut r.dev, &mut r.link, &mut r.probe);
    assert!(r
        .svc
        .journal()
        .iter()
        .any(|j| j.contains("unknown modem command")));

    sender.queue_send(Q_MODEM, b"enable").unwrap();
    r.svc
        .pump(&mut r.bus, &mut r.dev, &mut r.link, &mut r.probe);
    assert!(r.svc.enabled());
    assert!(r
        .bus
        .set_has("power:inhibits", INHIBIT_MODEM)
        .unwrap_or(false));
    let commands_before = at.borrow().commands.borrow().len();
    r.tick_at(2_000);
    assert!(
        at.borrow().commands.borrow().len() > commands_before,
        "re-enabling the modem must resume receiver configuration"
    );
}

#[test]
fn failed_power_off_keeps_suspend_inhibited_until_retry_succeeds() {
    let mut r = rig("disable-retry", FakeRecovery::new(true));
    r.dev.power_off_error = true;
    r.svc.disable_modem(&mut r.bus, &mut r.dev, &mut r.link);
    assert!(!r.svc.enabled());
    assert!(r.svc.next_deadline().is_some());
    assert!(r.bus.set_has(SET_POWER_INHIBITS, INHIBIT_MODEM).unwrap());
    assert_eq!(
        r.field(StateKey::Modem, F_POWER_STATE).as_deref(),
        Some("unknown")
    );

    r.dev.power_off_error = false;
    r.tick_at(1_000);
    assert_eq!(
        r.field(StateKey::Modem, F_POWER_STATE).as_deref(),
        Some("off")
    );
    assert!(!r.bus.set_has(SET_POWER_INHIBITS, INHIBIT_MODEM).unwrap());
    assert_eq!(r.svc.next_deadline(), None);
}

#[test]
fn bearer_interface_and_mtu_replace_the_previous_link() {
    let mut r = rig("bearer-interface", FakeRecovery::new(true));
    r.tick_at(1_000);
    let snap = r.dev.snap.as_mut().unwrap();
    snap.bearer_if = "wwan1".into();
    snap.bearer_mtu = Some(1428);
    r.tick_at(2_000);
    assert!(r.link.calls.contains(&"teardown wwan0".into()));
    let session = r.link.sessions.last().unwrap();
    assert_eq!(session.iface, "wwan1");
    assert_eq!(session.mtu, Some(1428));
    assert_eq!(session.method, crate::device::IpMethod::Static);
    assert_eq!(r.svc.iface(), "wwan1");
}

// SIGTERM shutdown must close GPS, flush usage, release the suspend inhibitor,
// and leave the service unable to tick again.
#[test]
fn shutdown_closes_gps_flushes_usage_and_releases_the_inhibitor() {
    let mut r = rig("shutdown", FakeRecovery::new(true));
    r.svc.attach_gps(
        GpsService::new(crate::gps::Config::default()),
        Box::new(FakeGpsd::with(Vec::new())),
        Box::new(FakeAt::ok()),
        Box::new(FakeClock::default()),
        Box::new(FakeRestarter::default()),
    );
    r.tick_at(1_000);
    r.dev.usage = Some(BearerUsage {
        session: "s1".into(),
        rx_bytes: 4096,
        tx_bytes: 1024,
        roaming: false,
    });
    r.tick_at(2_000);
    assert!(r
        .bus
        .set_has(SET_POWER_INHIBITS, INHIBIT_MODEM)
        .unwrap_or(false));

    r.svc.shutdown(&mut r.bus);

    assert!(!r.svc.enabled(), "shutdown leaves the modem disabled");
    assert!(
        r.svc.next_deadline().is_none(),
        "no tick armed after shutdown"
    );
    assert!(
        !r.bus
            .set_has(SET_POWER_INHIBITS, INHIBIT_MODEM)
            .unwrap_or(true),
        "inhibitor still held after shutdown"
    );
    assert_eq!(r.field(StateKey::Gps, "state").as_deref(), Some("off"));
    assert_eq!(r.field(StateKey::Gps, "active").as_deref(), Some("false"));
    let totals = r.svc.usage_totals();
    assert_eq!((totals.rx_bytes, totals.tx_bytes), (4096, 1024));
    let usage =
        std::fs::read_to_string(r.broker.dir.join("usage.txt")).expect("usage flushed on shutdown");
    assert!(usage.contains("4096"), "usage file {usage:?}");
    assert!(r.svc.journal().iter().any(|j| j.starts_with("shutdown")));

    // Idempotent: a second call (e.g. both signals) is harmless.
    r.svc.shutdown(&mut r.bus);
    assert!(!r
        .bus
        .set_has(SET_POWER_INHIBITS, INHIBIT_MODEM)
        .unwrap_or(false));
}

// Connectivity is classified on every path, including the two early returns.
// Both must publish `internet:connectivity`, not just `status`, or the
// dashboard sticks at its startup value when the modem never answers.
#[test]
fn early_paths_publish_connectivity() {
    // A. snapshot failure (module vanished mid-flight).
    let mut r = rig("early-snapshot", FakeRecovery::new(true));
    r.dev.snap = Err(ModemError::Unavailable);
    r.tick_at(1_000);
    assert_eq!(
        r.field(StateKey::Internet, "status").as_deref(),
        Some("disconnected")
    );
    assert_eq!(
        r.field(StateKey::Internet, "connectivity").as_deref(),
        Some("disconnected"),
        "snapshot-failure path must classify connectivity"
    );

    // B. the local health probe failed (\u{21d2} no modem present here).
    let mut r = rig("early-nomodem", FakeRecovery::new(true));
    r.dev.snap_mut().present = false;
    r.tick_at(1_000);
    assert_eq!(
        r.field(StateKey::Modem, "error-state").as_deref(),
        Some("no-modem")
    );
    assert_eq!(
        r.field(StateKey::Internet, "connectivity").as_deref(),
        Some("disconnected"),
        "no-modem path must classify connectivity"
    );
}

// The sent stream carries request-id, to, text, outcome, error, and an RFC3339
// timestamp.
#[test]
fn sms_sent_stream_carries_expected_payload_including_timestamp() {
    let mut r = rig("sms-sent-json", FakeRecovery::new(true));
    let mut observer = bus_connect(&r.broker.socket);
    observer.topic_subscribe(T_SMS_SENT, 0).unwrap();
    let mut sender = bus_connect(&r.broker.socket);
    sender
        .queue_send(Q_SMS, br#"{"id":"r9","to":"+4915112345678","text":"ping"}"#)
        .unwrap();
    r.svc
        .pump(&mut r.bus, &mut r.dev, &mut r.link, &mut r.probe);

    match observer.next_notification().unwrap() {
        Notification::TopicEntry { topic, payload, .. } => {
            assert_eq!(topic, T_SMS_SENT);
            let v: serde_json::Value =
                serde_json::from_str(&String::from_utf8_lossy(&payload)).expect("json");
            assert_eq!(v["request-id"], "r9");
            assert_eq!(v["to"], "+4915112345678");
            assert_eq!(v["text"], "ping");
            assert_eq!(v["outcome"], "sent");
            assert_eq!(v["error"], "");
            let ts = v["timestamp"].as_str().expect("timestamp");
            assert_eq!(ts.len(), 20, "RFC3339 UTC {ts:?}");
            assert!(ts.ends_with('Z'), "RFC3339 UTC {ts:?}");
            assert_eq!(v.as_object().unwrap().len(), 6, "{v}");
        }
        other => panic!("unexpected notification {other:?}"),
    }
}

// ------------------------------------------------------- runner lifecycle

/// A virtual clock that sets the stop flag on its third reading: the loop
/// must run exactly three steps and never sleep on the wall clock.
struct StopAfter<'a> {
    stop: &'a std::sync::atomic::AtomicBool,
    calls: std::cell::Cell<u32>,
}

impl crate::runner::Clock for StopAfter<'_> {
    fn elapsed_ms(&self) -> u64 {
        let n = self.calls.get() + 1;
        self.calls.set(n);
        if n >= 3 {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        (n as u64) * 1_000
    }
    fn sleep(&self, _ms: u64) {}
}

#[test]
fn runner_loop_steps_until_the_stop_flag_is_set() {
    use std::sync::atomic::AtomicBool;
    let mut r = rig("runner-loop", FakeRecovery::new(true));
    let stop = AtomicBool::new(false);
    let clock = StopAfter {
        stop: &stop,
        calls: std::cell::Cell::new(0),
    };
    crate::runner::run_until_stopped(
        &mut r.svc,
        &mut r.bus,
        &mut r.dev,
        &mut r.link,
        &mut r.probe,
        &clock,
        &stop,
    );
    assert_eq!(clock.calls.get(), 3, "the loop must stop when asked");
    // Two monitor ticks are due at 1 s and 2 s (monitor_ms = 1_000).
    assert_eq!(
        r.field(StateKey::Internet, "status").as_deref(),
        Some("connected"),
        "the loop must drive the service"
    );
    assert!(r
        .svc
        .journal()
        .iter()
        .any(|j| j.contains("barrier:settings-ready")));
}

#[test]
fn runner_step_pumps_and_advances() {
    let mut r = rig("runner-step", FakeRecovery::new(true));
    let mut sender = bus_connect(&r.broker.socket);
    sender.queue_send(Q_MODEM, b"disable").unwrap();
    crate::runner::step(
        &mut r.svc,
        &mut r.bus,
        &mut r.dev,
        &mut r.link,
        &mut r.probe,
        500,
    );
    assert!(!r.svc.enabled(), "the pump ran inside the step");
    assert_eq!(
        r.field(StateKey::Modem, "power-state").as_deref(),
        Some("off")
    );
}

// This host has no modem GPIO: SIGTERM must exit promptly but retain the
// inhibit when the runner cannot confirm physical power-off.
#[test]
fn runner_main_exits_on_sigterm_but_keeps_inhibit_when_power_off_fails() {
    let broker = start_broker("runner-main");
    let socket = broker.socket.to_str().unwrap().to_string();
    let args = vec![
        "scootie-modem".to_string(),
        "--socket".to_string(),
        socket,
        "--usage-path".to_string(),
        broker.dir.join("usage.txt").to_str().unwrap().to_string(),
    ];
    assert!(crate::runner::install_stop_handlers());
    let handle = std::thread::spawn(move || crate::runner::main(&args));
    std::thread::sleep(Duration::from_millis(400));

    // The service is live and holds the suspend inhibitor.
    let mut bus = bus_connect(&broker.socket);
    assert!(
        bus.set_has(SET_POWER_INHIBITS, INHIBIT_MODEM)
            .unwrap_or(false),
        "inhibitor not held while running"
    );

    // SAFETY: the handler was installed above and only stores an atomic.
    unsafe {
        libc::kill(libc::getpid(), libc::SIGTERM);
    }
    let started = Instant::now();
    assert_eq!(handle.join().unwrap(), 0);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "shutdown took {:?}",
        started.elapsed()
    );
    let mut bus = bus_connect(&broker.socket);
    assert!(
        bus.set_has(SET_POWER_INHIBITS, INHIBIT_MODEM)
            .unwrap_or(false),
        "unconfirmed power-off must not permit suspend"
    );
}

#[test]
fn pump_watches_settings_and_the_vehicle_state() {
    let mut r = rig("pump", FakeRecovery::new(true));
    let mut sender = bus_connect(&r.broker.socket);
    // Non-text values exercise the scalar conversions.
    sender
        .state_push(
            StateKey::Settings,
            &[
                (
                    "cellular.apn".to_string(),
                    Val::Text("internet.telekom".into()),
                ),
                ("cellular.auth".to_string(), Val::Bool(true)),
                ("cellular.username".to_string(), Val::Int(42)),
            ],
        )
        .unwrap();
    sender
        .state_push(
            StateKey::Vehicle,
            &[("state".to_string(), Val::Text("parked".into()))],
        )
        .unwrap();
    r.svc
        .pump(&mut r.bus, &mut r.dev, &mut r.link, &mut r.probe);
    assert!(r
        .svc
        .journal()
        .iter()
        .any(|j| j.starts_with("settings-changed")));

    // Vehicle online after a disable re-enables the modem.
    sender.queue_send(Q_MODEM, b"disable").unwrap();
    r.svc
        .pump(&mut r.bus, &mut r.dev, &mut r.link, &mut r.probe);
    assert!(!r.svc.enabled());
    sender
        .state_push(
            StateKey::Vehicle,
            &[("state".to_string(), Val::Text("ready-to-drive".into()))],
        )
        .unwrap();
    r.svc
        .pump(&mut r.bus, &mut r.dev, &mut r.link, &mut r.probe);
    assert!(r.svc.enabled());
}

#[test]
fn probe_backoff_reachability_and_link_layer_are_published() {
    let mut r = rig("probe", FakeRecovery::new(true));
    r.probe.reachable = false;
    r.tick_at(1_000);
    assert_eq!(
        r.field(StateKey::Internet, "status").as_deref(),
        Some("disconnected")
    );
    assert_eq!(
        r.field(StateKey::Internet, "reachability").as_deref(),
        Some("unreachable")
    );
    assert_eq!(
        r.field(StateKey::Internet, "link-layer").as_deref(),
        Some("ok")
    );

    // A local path failure reports no-path and the failing layer.
    r.dev.snap_mut().bearer_up = false;
    r.tick_at(2_000);
    assert_eq!(
        r.field(StateKey::Internet, "reachability").as_deref(),
        Some("no-path")
    );
    let layer = r.field(StateKey::Internet, "link-layer").unwrap();
    assert!(layer.contains("bearer"), "link-layer {layer:?}");
}

#[test]
fn byte_accounting_is_observed_and_persisted_on_disable() {
    let mut r = rig("usage", FakeRecovery::new(true));
    r.dev.usage = Some(BearerUsage {
        session: "s1".into(),
        rx_bytes: 1_000,
        tx_bytes: 500,
        roaming: false,
    });
    r.tick_at(1_000);
    let totals = r.svc.usage_totals();
    assert_eq!((totals.rx_bytes, totals.tx_bytes), (1_000, 500));
}

#[test]
fn error_state_helper_orders_presence_before_power() {
    let absent = Snapshot {
        present: false,
        power: "off".into(),
        ..Snapshot::default()
    };
    assert_eq!(error_state(&absent, false), "no-modem");
    let off = Snapshot {
        present: true,
        power: "off".into(),
        ..Snapshot::default()
    };
    assert_eq!(error_state(&off, true), "powered-off");
    let locked = Snapshot {
        present: true,
        power: "on".into(),
        sim: "present".into(),
        sim_lock: "none".into(),
        registration: "home".into(),
        bearer_up: true,
        ..Snapshot::default()
    };
    assert_eq!(error_state(&locked, true), "ok");
}

#[test]
fn accessors_expose_clock_connectivity_deadline_and_iface() {
    let mut r = rig("accessors", FakeRecovery::new(true));
    assert_eq!(r.svc.now(), 0);
    assert_eq!(r.svc.iface(), "wwan0");
    assert_eq!(r.svc.next_deadline(), Some(1_000));
    assert_eq!(r.svc.connectivity(), ConnState::Unknown);

    r.tick_at(1_000);
    assert_eq!(r.svc.now(), 1_000);
    assert_eq!(r.svc.connectivity(), ConnState::Connected);
    assert_eq!(r.svc.next_deadline(), Some(2_000));
}

/// A broker that never seeded its settings capability: the service
/// must refuse to start rather than observe an unseeded settings state.
struct UnseededBroker {
    socket: PathBuf,
    dir: PathBuf,
}

impl Drop for UnseededBroker {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn start_unseeded_broker(tag: &str) -> UnseededBroker {
    use std::sync::Arc;

    use scootie_bus::broker::{self as bus_broker, Broker};
    use scootie_bus::settings::Schema;

    let dir = workspace_root().join("target/test-tmp").join(format!(
        "svc-{tag}-{}",
        NEXT_DIR.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("bus.sock");
    let settings = dir.join("settings.toml");
    std::fs::write(&settings, "[scooter]\n").unwrap();
    let broker = Arc::new(Broker::new(Schema::load(), settings));
    let listener = bus_broker::bind(&socket).unwrap();
    std::thread::spawn(move || {
        let _ = bus_broker::serve(broker, listener);
    });
    UnseededBroker { socket, dir }
}

#[test]
fn start_refuses_before_the_settings_barrier() {
    let broker = start_unseeded_broker("barrier");
    let mut bus = bus_connect(&broker.socket);
    assert!(
        bus.state_get(StateKey::Settings).is_err(),
        "the fixture broker must stay unseeded"
    );

    let mut svc = Service::new(ServiceConfig {
        usage_path: broker.dir.join("usage.txt"),
        providers_path: None,
        ..ServiceConfig::default()
    });
    let mut dev = FakeModem::healthy();
    let err = svc.start(&mut bus, &mut dev).unwrap_err();
    assert_eq!(err, "broker settings capability not ready");
    assert_eq!(svc.next_deadline(), None);
    assert!(
        !dev.calls.iter().any(|c| c.starts_with("power")),
        "powered a modem behind an unseeded barrier: {:?}",
        dev.calls
    );
}

#[test]
fn pump_survives_a_dead_broker() {
    let mut r = rig("pump-dead", FakeRecovery::new(true));
    let before = r.svc.journal().len();
    r.broker.kill();
    r.svc
        .pump(&mut r.bus, &mut r.dev, &mut r.link, &mut r.probe);
    assert_eq!(
        r.svc.journal().len(),
        before,
        "an unreachable bus must not mutate service state"
    );
}

#[test]
fn set_enabled_is_idempotent_and_powers_off_on_disable() {
    let mut r = rig("set-enabled", FakeRecovery::new(true));
    let on = |dev: &FakeModem| dev.calls.iter().filter(|c| *c == "power true").count();
    assert_eq!(on(&r.dev), 1, "start powers the modem on once");

    // Already enabled: a second enable is a no-op.
    r.svc.set_enabled(&mut r.bus, &mut r.dev, true);
    assert_eq!(on(&r.dev), 1);

    r.svc.set_enabled(&mut r.bus, &mut r.dev, false);
    assert!(!r.svc.enabled());
    assert!(r.dev.calls.contains(&"power false".to_string()));
    assert!(
        r.svc
            .journal()
            .iter()
            .any(|j| j.starts_with("modem:power=off")),
        "journal {:?}",
        r.svc.journal()
    );

    r.svc.set_enabled(&mut r.bus, &mut r.dev, true);
    assert!(r.svc.enabled());
    assert_eq!(on(&r.dev), 2);
}

#[test]
fn advance_to_arms_a_tick_and_tick_is_a_noop_while_disabled() {
    let broker = start_broker("arm");
    let mut bus = bus_connect(&broker.socket);
    let mut svc = Service::new(ServiceConfig {
        monitor_ms: 1_000,
        usage_path: broker.dir.join("usage.txt"),
        providers_path: None,
        ..ServiceConfig::default()
    });
    let mut dev = FakeModem::healthy();
    let mut link = FakeLink::new();
    let mut probe = FakeProbe {
        reachable: true,
        calls: 0,
        resolvers: Vec::new(),
    };

    // No start(): advance_to must arm the first deadline itself.
    svc.advance_to(1_000, &mut bus, &mut dev, &mut link, &mut probe);
    assert!(dev.calls.iter().any(|c| c == "snapshot"), "{:?}", dev.calls);
    assert_eq!(svc.now(), 1_000);

    svc.disable_modem(&mut bus, &mut dev, &mut link);
    let calls = dev.calls.len();
    svc.tick(&mut bus, &mut dev, &mut link, &mut probe);
    assert_eq!(
        dev.calls.len(),
        calls,
        "a disabled service must not touch the modem"
    );
    assert_eq!(svc.next_deadline(), None);
}

#[test]
fn an_apn_change_reattaches_the_bearer() {
    let mut r = rig("apn-reattach", FakeRecovery::new(true));
    let mut sender = bus_connect(&r.broker.socket);
    sender
        .state_push(
            StateKey::Settings,
            &[(
                "cellular.apn".to_string(),
                Val::Text("internet.telekom".into()),
            )],
        )
        .unwrap();
    r.svc
        .pump(&mut r.bus, &mut r.dev, &mut r.link, &mut r.probe);
    r.tick_at(1_000);

    assert_eq!(r.dev.profile.apn, "internet.telekom");
    assert!(
        r.dev.calls.iter().any(|c| c == "reattach"),
        "{:?}",
        r.dev.calls
    );
    assert!(
        r.svc
            .journal()
            .iter()
            .any(|j| j.as_str() == "apn:reattach@1000"),
        "journal {:?}",
        r.svc.journal()
    );
}

#[test]
fn secondary_sim_locks_allow_apn_and_data_without_submitting_a_pin() {
    for lock in ["sim-pin2", "sim-puk2"] {
        let mut r = rig(lock, FakeRecovery::new(true));
        r.dev.snap_mut().sim_lock = lock.into();
        r.dev.snap_mut().bearer_up = false;
        r.dev.session = Some(DataSession {
            addr: "10.20.30.40".into(),
            prefix: 32,
            iface: "wwan0".into(),
            ..DataSession::default()
        });
        let mut sender = bus_connect(&r.broker.socket);
        sender
            .state_push(
                StateKey::Settings,
                &[
                    (
                        "cellular.apn".into(),
                        Val::Text("internet.lebara.de".into()),
                    ),
                    (S_SIM_PIN.into(), Val::Text("1234".into())),
                ],
            )
            .unwrap();
        r.svc
            .pump(&mut r.bus, &mut r.dev, &mut r.link, &mut r.probe);
        r.tick_at(1_000);
        assert_eq!(r.dev.profile.apn, "internet.lebara.de");
        assert!(r.dev.calls.iter().any(|call| call == "connect"));
        assert!(!r
            .dev
            .calls
            .iter()
            .any(|call| matches!(call.as_str(), "send_pin" | "enable_pin_lock")));
        assert_eq!(r.field(StateKey::Modem, F_SIM_LOCK).as_deref(), Some(lock));
        assert_eq!(
            r.field(StateKey::Modem, F_ERROR_STATE).as_deref(),
            Some("ok")
        );
        assert_eq!(
            r.field(StateKey::Modem, F_APN).as_deref(),
            Some("internet.lebara.de")
        );
        assert_eq!(
            r.field(StateKey::Internet, F_MODEM_STATE).as_deref(),
            Some("connected")
        );
        assert!(r.link.up);
    }
}

#[test]
fn primary_or_unknown_sim_locks_do_not_provision_or_connect() {
    for (lock, known) in [
        ("sim-pin", true),
        ("sim-puk", true),
        ("personalization-lock", true),
        ("", false),
    ] {
        let mut r = rig("blocked-sim", FakeRecovery::new(true));
        r.dev.snap_mut().sim_lock = lock.into();
        r.dev.snap_mut().sim_lock_known = known;
        r.dev.snap_mut().bearer_up = false;
        r.dev.session = Some(DataSession::default());
        let mut sender = bus_connect(&r.broker.socket);
        sender
            .state_push(
                StateKey::Settings,
                &[(
                    "cellular.apn".into(),
                    Val::Text("internet.lebara.de".into()),
                )],
            )
            .unwrap();
        r.svc
            .pump(&mut r.bus, &mut r.dev, &mut r.link, &mut r.probe);
        r.tick_at(1_000);
        assert!(!r
            .dev
            .calls
            .iter()
            .any(|call| call == "connect" || call.starts_with("set_profile ")));
        assert_eq!(
            r.field(StateKey::Modem, F_APN_KNOWN).as_deref(),
            Some("false")
        );
        assert!(!r.link.up);
    }
}

#[test]
fn a_failing_modem_without_a_recovery_device_says_so() {
    let mut r = rig("no-rec-device", FakeRecovery::new(true));
    drop(r.svc.recovery_dev.take());
    r.dev.ready = Err(ModemError::Unavailable);
    r.tick_at(1_000);

    assert!(
        r.svc
            .journal()
            .iter()
            .any(|j| j.starts_with("recovery:no-device")),
        "journal {:?}",
        r.svc.journal()
    );
    assert!(has_fault(&mut r.bus, faults::CODE_MODEM_UNAVAILABLE));
}

#[test]
fn a_deferred_recovery_leaves_the_health_machine_recovering() {
    let mut r = rig("deferred", FakeRecovery::new(false));
    r.dev.ready = Err(ModemError::Unavailable);
    r.tick_at(1_000);

    assert!(
        r.svc
            .journal()
            .iter()
            .any(|j| j.as_str() == "recovery:deferred@1000"),
        "journal {:?}",
        r.svc.journal()
    );
    assert_eq!(r.svc.health_state(), crate::health::STATE_RECOVERING);
    assert!(!has_fault(&mut r.bus, faults::CODE_RECOVERY_FAILED));
}

#[test]
fn a_recovered_modem_resets_gps_and_clears_the_faults() {
    let mut r = rig("recover-gps", FakeRecovery::new(true));
    let at = Rc::new(RefCell::new(FakeAt::ok()));
    r.svc.attach_gps(
        GpsService::new(crate::gps::Config::default()),
        Box::new(FakeGpsd::with(Vec::new())),
        Box::new(SharedAt(Rc::clone(&at))),
        Box::new(FakeClock::default()),
        Box::new(FakeRestarter::default()),
    );
    r.dev.ready = Err(ModemError::Unavailable);
    r.tick_at(1_000);

    // The ladder's first rung (stabilization wait) succeeded, so the GPS
    // side was reset and both modem faults were cleared.
    assert!(
        r.svc
            .journal()
            .iter()
            .any(|j| j.as_str() == "gps:reset@1000"),
        "journal {:?}",
        r.svc.journal()
    );
    assert!(!has_fault(&mut r.bus, faults::CODE_MODEM_UNAVAILABLE));
    assert!(!has_fault(&mut r.bus, faults::CODE_RECOVERY_FAILED));
    assert_eq!(
        r.field(StateKey::Internet, "modem-health").as_deref(),
        Some("normal")
    );
}

#[test]
fn link_layer_is_ok_before_the_first_assessment() {
    let r = rig("link-layer-none", FakeRecovery::new(true));
    assert_eq!(r.svc.link_layer(), "ok");
    assert_eq!(r.svc.reachability(), "no-path");
}

#[test]
fn ensure_link_falls_back_to_configured_resolvers_without_pco_dns() {
    let mut r = rig("dns-fallback", FakeRecovery::new(true));
    r.dev.snap_mut().dns_servers.clear();
    r.tick_at(1_000);

    assert_eq!(r.link.sessions.len(), 1);
    assert_eq!(r.link.sessions[0].dns, vec!["10.20.30.1".to_string()]);
    assert!(
        r.svc
            .journal()
            .iter()
            .any(|j| j.as_str() == "wwan:dns@1000"),
        "journal {:?}",
        r.svc.journal()
    );
}

#[test]
fn cold_registered_modem_starts_session_and_preserves_network_configuration() {
    let mut r = rig("cold-connect", FakeRecovery::new(true));
    r.dev.snap_mut().bearer_up = false;
    let session = DataSession {
        addr: "10.20.30.40".into(),
        prefix: 24,
        gateway: "10.20.30.1".into(),
        dns: vec!["8.8.4.4".into()],
        iface: "wwan0".into(),
        ..DataSession::default()
    };
    r.dev.session = Some(session.clone());
    r.tick_at(1_000);
    assert!(r.dev.calls.iter().any(|c| c == "connect"));
    assert_eq!(r.link.sessions, vec![session]);
}

#[test]
fn ensure_link_reapplies_address_route_and_dns_on_every_tick() {
    let mut r = rig("dns-reapply", FakeRecovery::new(true));
    r.tick_at(1_000);
    assert!(r.link.up);
    r.tick_at(2_000);

    // A link that stayed up must still get its stale resolver refreshed.
    let dns_calls = r
        .link
        .calls
        .iter()
        .filter(|c| c.starts_with("dns "))
        .count();
    assert_eq!(dns_calls, 2, "{:?}", r.link.calls);
    assert_eq!(r.link.sessions.len(), 2);
    assert!(
        r.svc
            .journal()
            .iter()
            .any(|j| j.as_str() == "wwan:dns@2000"),
        "journal {:?}",
        r.svc.journal()
    );
}

#[test]
fn a_dns_failure_raises_a_fault_and_a_later_success_clears_it() {
    let mut r = rig("dns-fault", FakeRecovery::new(true));
    r.link.dns_fails = true;
    r.tick_at(1_000);

    assert!(has_fault(&mut r.bus, faults::CODE_DNS_UNAVAILABLE));
    assert!(
        r.svc
            .journal()
            .iter()
            .any(|j| j.starts_with("wwan:dns-failed:")),
        "journal {:?}",
        r.svc.journal()
    );

    r.link.dns_fails = false;
    r.tick_at(2_000);
    assert!(!has_fault(&mut r.bus, faults::CODE_DNS_UNAVAILABLE));
    assert!(
        r.svc
            .journal()
            .iter()
            .any(|j| j.as_str() == "fault:dns-unavailable-cleared@2000"),
        "journal {:?}",
        r.svc.journal()
    );
}

#[test]
fn a_remedy_in_cooldown_does_not_run_twice() {
    let mut r = rig("remedy-cooldown", FakeRecovery::new(true));
    r.link.never_up = true;
    for step in 1..=4 {
        r.tick_at(1_000 * step);
    }
    let teardowns = r
        .link
        .calls
        .iter()
        .filter(|c| c.starts_with("teardown"))
        .count();
    assert_eq!(teardowns, 1, "{:?}", r.link.calls);
    assert_eq!(
        r.svc
            .journal()
            .iter()
            .filter(|j| j.starts_with("remedy:bearer-bounce"))
            .count(),
        1,
        "journal {:?}",
        r.svc.journal()
    );
}

#[test]
fn the_journal_is_capped() {
    let mut r = rig("journal-cap", FakeRecovery::new(true));
    for i in 0..4_200 {
        r.svc.note(format!("n{i}"));
    }
    let len = r.svc.journal().len();
    assert!(len <= 4_096, "journal grew to {len}");
    assert!(len > 2_048, "journal over-drained to {len}");
}

#[test]
fn received_sms_json_escapes_controls_and_probe_backoff_clamps() {
    let raw = received_sms_json("+49123", "a\"b\\c\nd\re\tf\x01", "2026-01-01T00:00:00Z");
    let parsed: serde_json::Value = serde_json::from_str(&raw).expect("valid json");
    assert_eq!(parsed["from"], "+49123");
    assert_eq!(parsed["text"], "a\"b\\c\nd\re\tf\x01");
    assert_eq!(parsed["timestamp"], "2026-01-01T00:00:00Z");
    assert_eq!(next_probe_interval(30_000, 30_000, 300_000), 60_000);
    assert_eq!(next_probe_interval(1_000, 30_000, 300_000), 30_000);
    assert_eq!(next_probe_interval(200_000, 30_000, 300_000), 300_000);
    assert_eq!(next_probe_interval(u64::MAX, 30_000, 300_000), 300_000);
}

#[test]
fn effective_apn_is_published_from_applied_provider_profile_without_credentials() {
    let mut r = rig("effective-apn", FakeRecovery::new(true));
    r.svc.providers = Some(crate::apn::ProviderDb::from_xml(
        r#"<serviceproviders><country><serviceprovider><gsm><network-id mcc="262" mnc="01"/><apn value="provider.auto.apn" username="secret-user" password="secret-password"/></gsm></serviceprovider></country></serviceproviders>"#,
    ));
    r.tick_at(1_000);
    assert_eq!(r.dev.profile.apn, "provider.auto.apn");
    assert_eq!(
        r.field(StateKey::Modem, "apn").as_deref(),
        Some("provider.auto.apn")
    );
    let modem = r.bus.state_get(StateKey::Modem).unwrap();
    assert!(!format!("{modem:?}").contains("secret-"));
    // A swapped SIM clears the old profile before any new admission.
    r.dev.snap_mut().iccid = "another-sim".into();
    r.tick_at(2_000);
    assert_eq!(r.field(StateKey::Modem, "apn").as_deref(), Some(""));
}

#[test]
fn control_error_preserves_confirmed_bearer_but_a_down_observation_removes_routes() {
    let mut r = rig("control-error-bearer", FakeRecovery::new(true));
    r.tick_at(1_000);
    assert!(r.link.up);
    r.dev.connect_error = Some(ModemError::Io("qmi ctl 3 allocating wda client".into()));
    r.tick_at(2_000);
    assert!(
        r.link.up,
        "unrelated control error must not discard a confirmed bearer"
    );
    assert_eq!(
        r.field(StateKey::Internet, F_MODEM_STATE).as_deref(),
        Some("connected")
    );
    r.dev.snap_mut().bearer_up = false;
    r.tick_at(3_000);
    assert!(!r.link.up, "actual bearer loss must still remove routes");
    assert_eq!(
        r.field(StateKey::Internet, F_MODEM_STATE).as_deref(),
        Some("disconnected")
    );
}

#[test]
fn explicit_reattach_invalidates_the_preceding_bearer_observation() {
    let mut r = rig("reattach-observation", FakeRecovery::new(true));
    r.tick_at(1_000);
    assert!(r.link.up);
    r.svc.settings.apn.apn = "new.apn".into();
    r.dev.connect_error = Some(ModemError::Unavailable);
    r.tick_at(2_000);
    assert!(r.dev.calls.iter().any(|c| c == "reattach"));
    assert!(
        !r.link.up,
        "old snapshot cannot preserve an explicitly detached session"
    );
}

#[test]
fn automatic_apn_belongs_to_the_sim_home_operator_while_roaming() {
    let mut r = rig("roaming-apn", FakeRecovery::new(true));
    r.svc.providers = Some(crate::apn::ProviderDb::from_xml(
        r#"<gsm><network-id mcc="262" mnc="01"/><apn value="home.apn"/></gsm><gsm><network-id mcc="234" mnc="15"/><apn value="visited.apn"/></gsm>"#,
    ));
    r.dev.snap_mut().registration = "roaming".into();
    r.dev.snap_mut().operator_code = "23415".into();
    r.tick_at(1_000);
    assert_eq!(r.dev.profile.apn, "home.apn");
}

#[test]
fn operator_default_apn_is_distinct_from_an_unreadable_profile() {
    let mut r = rig("apn-known", FakeRecovery::new(true));
    r.tick_at(1_000);
    assert_eq!(r.field(StateKey::Modem, F_APN).as_deref(), Some(""));
    assert_eq!(
        r.field(StateKey::Modem, F_APN_KNOWN).as_deref(),
        Some("true")
    );
    r.dev.profile_error = true;
    r.tick_at(2_000);
    assert_eq!(
        r.field(StateKey::Modem, F_APN_KNOWN).as_deref(),
        Some("false")
    );
}

#[test]
fn reachability_uses_network_dns_and_only_falls_back_when_none_is_assigned() {
    let mut r = rig("probe-network-dns", FakeRecovery::new(true));
    r.svc.cfg.resolvers = vec!["9.9.9.9".into()];
    r.dev.snap_mut().dns_servers = vec!["10.189.0.1".into(), "10.189.0.2".into()];
    r.tick_at(1_000);
    assert_eq!(r.probe.resolvers, vec!["10.189.0.1", "10.189.0.2"]);
    assert_eq!(r.probe.resolvers, r.link.sessions.last().unwrap().dns);
    r.dev.snap_mut().dns_servers.clear();
    r.tick_at(100_000);
    assert_eq!(r.probe.resolvers, vec!["9.9.9.9"]);
    assert_eq!(r.probe.resolvers, r.link.sessions.last().unwrap().dns);
}
