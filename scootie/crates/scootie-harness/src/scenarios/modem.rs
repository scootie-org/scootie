//! MDM-01…05, 08, 09, 11, 12 — the modem service (QMI/MBIM modem path).
//!
//! The unit under test is `scootie_modem::Service`, driven in-process against
//! the real `scootie-broker` process (with its own bus client), the harness
//! `Devices` facade standing in for the QMI/MBIM
//! control path, the `wwan0` netdev and the remote probe, and the harness virtual
//! clock standing in for time — so the 30 s monitor tick, the 2-tick remedy
//! confirmation and the probe backoff are exercised without a single wall-clock
//! sleep. Nothing about the system under test is mocked: the modem service is its
//! own code, the bus is a real process, and every hardware action it claims is
//! read back out of the device record.
//!
//! **The control+data path stubbed here is QMI/MBIM.** Vendor AT is retained
//! only for the SIMCom SIM7100E functions QMI/MBIM cannot do — MDM-06/07 — and
//! those rows are **provisional pending the modem hardware probe**, which is
//! BLOCKED (no board/modem reachable during construction). No AT behaviour is
//! exercised, because no interface was observed. MDM-10 is `uplink-service`'s
//! row, a separate unit (the single cloud bridge), and is not registered here.
//!
//! The physical half — the real QMI/MBIM node, the module's power GPIO, the
//! carrier's data session — is the H3 row set in `HARDWARE-CHECKLIST.md`,
//! deferred.

use std::cell::RefCell;
use std::rc::Rc;

use scootie_bus::broker::Val;
use scootie_bus::client::{Client, Notification};
use scootie_bus::state_keys_capnp::StateKey;

use scootie_modem::device::{
    BearerProfile, BearerUsage, LinkDevice, ModemDevice, ModemError, NetProbe, ProbeOutcome,
    SmsProps, Snapshot,
};
use scootie_modem::gps::at::AtChannel;
use scootie_modem::gps::clock::ClockSetter;
use scootie_modem::gps::gpsd::{GpsdSession, Report, Tpv};
use scootie_modem::gps::{Config as GpsConfig, GpsService, ServiceRestarter};
use scootie_modem::recovery::{RecoveryDevice, UsbRebind};
use scootie_modem::{Service, ServiceConfig};

use crate::check;
use crate::devices::Devices;
use crate::scenario::{Ctx, Fail, Hw, Layer, Scenario};
use crate::trace::TraceEvent;


// ------------------------------------------------------------------ scripted hw

/// The QMI/MBIM control path over the harness `Devices` stub. The scenario
/// injects the module's observable state (`modem:*`); every action the service
/// takes is recorded (`modem:*`, `sms:*`).
struct ScriptedModem<'a> {
    dev: &'a Devices,
    /// The bearer profile the service wrote, so a read-back can diff against it.
    profile: RefCell<BearerProfile>,
}

impl<'a> ScriptedModem<'a> {
    fn new(dev: &'a Devices) -> ScriptedModem<'a> {
        ScriptedModem { dev, profile: RefCell::new(BearerProfile::default()) }
    }

    fn inp(&self, k: &str) -> Option<String> {
        self.dev.input(k)
    }

    fn flag(&self, k: &str, default: bool) -> bool {
        match self.inp(k).as_deref() {
            Some("0") | Some("false") => false,
            Some(_) => true,
            None => default,
        }
    }
}

impl ModemDevice for ScriptedModem<'_> {
    fn snapshot(&mut self) -> Result<Snapshot, ModemError> {
        let power = self.inp("modem:power").unwrap_or_else(|| "on".to_string());
        let present = self.flag("modem:present", true);
        Ok(Snapshot {
            present,
            power,
            sim: self.inp("modem:sim").unwrap_or_else(|| "present".to_string()),
            sim_lock: self.inp("modem:sim-lock").unwrap_or_default(),
            sim_lock_known: true,
            pin_lock_enabled: self.flag("modem:pin-lock-enabled", false),
            pin_lock_known: true,
            unlock_retries: self
                .inp("modem:unlock-retries")
                .and_then(|v| v.parse().ok())
                .unwrap_or(3),
            iccid: self.inp("modem:iccid").unwrap_or_default(),
            imsi: self.inp("modem:imsi").unwrap_or_default(),
            imei: self.inp("modem:imei").unwrap_or_default(),
            registration: self
                .inp("modem:registration")
                .unwrap_or_else(|| "home".to_string()),
            registration_fail: self.inp("modem:registration-fail").unwrap_or_default(),
            operator: self.inp("modem:operator").unwrap_or_default(),
            operator_code: self.inp("modem:operator-code").unwrap_or_default(),
            packet_service: self
                .inp("modem:packet-service")
                .unwrap_or_else(|| "attached".to_string()),
            access_tech: self.inp("modem:access-tech").unwrap_or_else(|| "lte".to_string()),
            signal_quality: self
                .inp("modem:signal")
                .and_then(|v| v.parse().ok())
                .unwrap_or(20),
            bearer_up: self.flag("modem:bearer-up", true),
            bearer_ip: self
                .inp("modem:bearer-ip")
                .unwrap_or_else(|| "10.20.30.40".to_string()),
            bearer_prefix: self.inp("modem:bearer-prefix").and_then(|v| v.parse().ok()).unwrap_or(32),
            bearer_gateway: self.inp("modem:bearer-gateway").unwrap_or_default(),
            bearer_if: "wwan0".to_string(),
            bearer_method: scootie_modem::device::IpMethod::Static,
            bearer_mtu: None,
            dns_servers: self
                .inp("modem:dns")
                .map(|s| {
                    s.split(',')
                        .map(|t| t.trim().to_string())
                        .filter(|t| !t.is_empty())
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    fn probe_ready(&mut self) -> Result<(), ModemError> {
        if self.flag("modem:probe-ok", true) {
            Ok(())
        } else {
            Err(ModemError::Unavailable)
        }
    }

    fn power(&mut self, on: bool) -> Result<(), ModemError> {
        self.dev.record("modem:power", if on { "on" } else { "off" });
        Ok(())
    }

    fn reset(&mut self) -> Result<(), ModemError> {
        self.dev.record("modem:reset", "");
        Ok(())
    }

    fn set_bearer_profile(&mut self, p: &BearerProfile) -> Result<(), ModemError> {
        self.dev
            .record("modem:bearer-profile", &format!("{}|{}|{}|{}", p.apn, p.username, p.password, p.auth));
        *self.profile.borrow_mut() = p.clone();
        Ok(())
    }

    fn get_bearer_profile(&mut self) -> Result<BearerProfile, ModemError> {
        Ok(self.profile.borrow().clone())
    }

    fn reattach(&mut self) -> Result<(), ModemError> {
        self.dev.record("modem:reattach", "");
        Ok(())
    }

    fn bearer_usage(&mut self) -> Result<Option<BearerUsage>, ModemError> {
        let Some(session) = self.inp("modem:session") else {
            return Ok(None);
        };
        if session.is_empty() {
            return Ok(None);
        }
        Ok(Some(BearerUsage {
            session,
            rx_bytes: self.inp("modem:usage-rx").and_then(|v| v.parse().ok()).unwrap_or(0),
            tx_bytes: self.inp("modem:usage-tx").and_then(|v| v.parse().ok()).unwrap_or(0),
            roaming: self.flag("modem:roaming", false),
        }))
    }

    fn send_pin(&mut self, _pin: &str) -> Result<(), ModemError> {
        self.dev.record("modem:send-pin", "");
        match self.inp("modem:pin-result").as_deref() {
            Some("wrong") => Err(ModemError::WrongPin),
            Some("puk") => Err(ModemError::Puk),
            _ => Ok(()),
        }
    }

    fn enable_pin_lock(&mut self, _pin: &str) -> Result<(), ModemError> {
        self.dev.record("modem:enable-pin-lock", "");
        Ok(())
    }

    fn list_sms(&mut self) -> Result<Vec<String>, ModemError> {
        Ok(self
            .inp("sms:inbox")
            .map(|s| s.split(',').map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect())
            .unwrap_or_default())
    }

    fn sms_props(&mut self, id: &str) -> Result<SmsProps, ModemError> {
        let raw = self.inp(&format!("sms:{id}:props")).unwrap_or_default();
        let f: Vec<&str> = raw.splitn(4, '|').collect();
        if f.len() < 4 {
            return Err(ModemError::Io("bad props".into()));
        }
        Ok(SmsProps {
            kind: f[0].to_string(),
            number: f[1].to_string(),
            text: f[2].to_string(),
            timestamp: f[3].to_string(),
        })
    }

    fn delete_sms(&mut self, id: &str) -> Result<(), ModemError> {
        self.dev.record("sms:delete", id);
        Ok(())
    }

    fn create_sms(&mut self, to: &str, text: &str) -> Result<String, ModemError> {
        self.dev.record("sms:create", &format!("{to}|{text}"));
        Ok("out1".to_string())
    }

    fn send_sms(&mut self, id: &str) -> Result<(), ModemError> {
        self.dev.record("sms:send", id);
        if self.inp("sms:send-result").as_deref() == Some("error") {
            Err(ModemError::Io("send rejected".into()))
        } else {
            Ok(())
        }
    }
}

/// The `wwan0` netdev/route/DNS half (the NetworkManager surface the removal took over).
struct ScriptedLink<'a> {
    dev: &'a Devices,
    up: RefCell<bool>,
}

impl<'a> ScriptedLink<'a> {
    fn new(dev: &'a Devices) -> ScriptedLink<'a> {
        ScriptedLink { dev, up: RefCell::new(false) }
    }
}

impl LinkDevice for ScriptedLink<'_> {
    fn is_up(&mut self, _iface: &str) -> bool {
        *self.up.borrow()
    }
    fn bring_up_session(
        &mut self,
        iface: &str,
        session: &scootie_modem::device::DataSession,
    ) -> Result<(), ModemError> {
        self.dev.record(
            "link:session",
            &format!(
                "{iface}|{}/{}|{}|{}",
                session.addr,
                session.prefix,
                session.gateway,
                session.dns.join(",")
            ),
        );
        self.dev.record("link:route", iface);
        *self.up.borrow_mut() = true;
        Ok(())
    }
    fn teardown(&mut self, iface: &str) -> Result<(), ModemError> {
        self.dev.record("link:down", iface);
        *self.up.borrow_mut() = false;
        Ok(())
    }
    fn set_dns(&mut self, iface: &str, servers: &[String]) -> Result<(), ModemError> {
        self.dev.record("link:dns", &format!("{iface}:{}", servers.join(",")));
        Ok(())
    }
}

/// The remote reachability probe. Reads a scripted sequence; absent ⇒ ok.
struct ScriptedProbe<'a> {
    dev: &'a Devices,
    cursor: RefCell<usize>,
}

impl<'a> ScriptedProbe<'a> {
    fn new(dev: &'a Devices) -> ScriptedProbe<'a> {
        ScriptedProbe { dev, cursor: RefCell::new(0) }
    }
}

impl NetProbe for ScriptedProbe<'_> {
    fn probe(&mut self, _resolvers: &[String]) -> ProbeOutcome {
        let seq = self.dev.input("net:probe:seq").unwrap_or_else(|| "ok".to_string());
        let toks: Vec<&str> = seq.split(',').map(|s| s.trim()).collect();
        let mut cur = self.cursor.borrow_mut();
        let tok = toks[(*cur).min(toks.len() - 1)];
        *cur += 1;
        if tok == "ok" {
            ProbeOutcome::ok()
        } else {
            ProbeOutcome::unreachable(format!("probe {tok}"))
        }
    }
}

// ------------------------------------------------------------------ scaffolding

/// The recovery ladder's hardware seam, scripted. `ready` is what the first
/// stabilization wait reports; `!ready` drives the reset → USB → power rungs so
/// the harness can assert the ladder actually ran them.
struct ScriptedRecovery {
    ready: bool,
    log: Rc<RefCell<Vec<String>>>,
}

impl RecoveryDevice for ScriptedRecovery {
    fn find(&mut self) -> bool {
        self.log.borrow_mut().push("find".into());
        true
    }
    fn wait_ready(&mut self, _timeout_ms: u64) -> bool {
        self.log.borrow_mut().push("wait_ready".into());
        self.ready
    }
    fn reset(&mut self) -> Result<(), ModemError> {
        self.log.borrow_mut().push("reset".into());
        Ok(())
    }
    fn usb_rebind(&mut self) -> UsbRebind {
        self.log.borrow_mut().push("usb_rebind".into());
        UsbRebind::NotPresent
    }
    fn power_cycle(&mut self) -> Result<(), ModemError> {
        self.log.borrow_mut().push("power_cycle".into());
        Ok(())
    }
}

/// Attach the scripted ladder; returns its call log.
fn attach_recovery(svc: &mut Service, ready: bool) -> Rc<RefCell<Vec<String>>> {
    let log = Rc::new(RefCell::new(Vec::new()));
    svc.attach_recovery(Box::new(ScriptedRecovery {
        ready,
        log: Rc::clone(&log),
    }));
    log
}

/// Scripted gpsd: reports are consumed one tick at a time.
struct HarnessGpsd {
    reports: Rc<RefCell<Vec<Report>>>,
    connected: bool,
}
impl GpsdSession for HarnessGpsd {
    fn connect(&mut self) -> Result<(), String> {
        self.connected = true;
        Ok(())
    }
    fn close(&mut self) {
        self.connected = false;
    }
    fn poll(&mut self) -> Result<Vec<Report>, String> {
        if !self.connected {
            return Err("gpsd not connected".into());
        }
        Ok(std::mem::take(&mut *self.reports.borrow_mut()))
    }
}

/// Scripted vendor AT channel (provisional MDM-06/07 path).
struct HarnessAt {
    fail: bool,
    stopped: bool,
    commands: Rc<RefCell<Vec<String>>>,
}
impl AtChannel for HarnessAt {
    fn command(&mut self, command: &str) -> Result<String, String> {
        self.commands.borrow_mut().push(command.to_string());
        if self.fail {
            return Err("AT port unavailable".into());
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
struct HarnessClock {
    set: Rc<RefCell<Vec<i64>>>,
}
impl ClockSetter for HarnessClock {
    fn set_system_time(&mut self, unix_ms: i64) -> Result<(), String> {
        self.set.borrow_mut().push(unix_ms);
        Ok(())
    }
}

#[derive(Default)]
struct HarnessRestarter {
    restarts: Rc<RefCell<usize>>,
}
impl ServiceRestarter for HarnessRestarter {
    fn restart_gpsd(&mut self) -> Result<(), String> {
        *self.restarts.borrow_mut() += 1;
        Ok(())
    }
}

fn connect(socket: &std::path::Path) -> Result<Client, Fail> {
    Client::connect(socket).map_err(|e| Fail::new(format!("service bus connect: {e}")))
}

/// The scenario config: a 1 s monitor tick so the virtual clock stays legible.
fn cfg(usage_path: std::path::PathBuf) -> ServiceConfig {
    ServiceConfig {
        monitor_ms: 1_000,
        internet_check_ms: 1_000,
        internet_check_max_ms: 8_000,
        resolvers: vec!["10.20.30.1".to_string()],
        usage_path,
        providers_path: None,
        ..ServiceConfig::default()
    }
}

fn field(client: &mut Client, key: StateKey, f: &str) -> Result<Option<String>, Fail> {
    let h = client
        .state_get(key)
        .map_err(|e| Fail::new(format!("state_get {key:?}: {e}")))?;
    Ok(h.get(f).map(|v| v.to_string()))
}

fn push(client: &mut Client, key: StateKey, f: &str, v: &str) -> Result<(), Fail> {
    client
        .state_push(key, &[(f.to_string(), Val::Text(v.to_string()))])
        .map_err(|e| Fail::new(format!("state_push {f}={v}: {e}")))?;
    Ok(())
}

fn send(client: &mut Client, queue: &str, payload: &str) -> Result<(), Fail> {
    client
        .queue_send(queue, payload.as_bytes())
        .map_err(|e| Fail::new(format!("queue_send {queue}: {e}")))
}

fn actions(dev: &Devices, line: &str) -> Vec<String> {
    dev.recorded()
        .into_iter()
        .filter(|a| a.line == line)
        .map(|a| a.value)
        .collect()
}

fn count_line(dev: &Devices, line: &str) -> usize {
    actions(dev, line).len()
}

fn drive(
    svc: &mut Service,
    bus: &mut Client,
    modem: &mut ScriptedModem,
    link: &mut ScriptedLink,
    probe: &mut ScriptedProbe,
    clock: &crate::Clock,
    ms: u64,
) {
    clock.advance(ms);
    svc.pump(bus, modem, link, probe);
    svc.advance_to(clock.now_ms(), bus, modem, link, probe);
}

/// A default, healthy, connected module.
fn healthy(dev: &Devices) {
    dev.inject("modem:present", "1");
    dev.inject("modem:power", "on");
    dev.inject("modem:ready", "1");
    dev.inject("modem:sim", "present");
    dev.inject("modem:registration", "home");
    dev.inject("modem:packet-service", "attached");
    dev.inject("modem:bearer-up", "1");
}

fn next_topic(client: &mut Client, topic: &str) -> Result<String, Fail> {
    for _ in 0..8 {
        match client
            .next_notification()
            .map_err(|e| Fail::new(format!("next_notification: {e}")))?
        {
            Notification::TopicEntry { topic: t, payload, .. } => {
                if t == topic {
                    return Ok(String::from_utf8_lossy(&payload).into_owned());
                }
            }
            _ => continue,
        }
    }
    Err(Fail::new(format!("no {topic} entry arrived")))
}

fn record_state(trace: &mut crate::Trace, key: &str, field: &str, value: &str) {
    trace.push(TraceEvent::StateSet {
        key: key.to_string(),
        field: field.to_string(),
        value: value.to_string(),
    });
}

// -------------------------------------------------------------------- scenarios

/// MDM-01 — modem present, connected: `internet:modem-state=connected`;
/// `internet:status=connected` **only** if the ping succeeds.
fn mdm_01(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, trace, dir, .. } = ctx;
    healthy(devices);
    devices.inject("modem:iccid", "8949000000000000001");
    devices.inject("modem:imei", "356938035643809");
    devices.inject("modem:imsi", "262011234567890");
    devices.inject("modem:operator", "Telekom.de");
    devices.inject("modem:operator-code", "26201");
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg(dir.join("usage.txt")));
    attach_recovery(&mut svc, true);
    let mut modem = ScriptedModem::new(dev);
    let mut link = ScriptedLink::new(dev);
    let mut probe = ScriptedProbe::new(dev);

    steps.push("cold start; the monitor tick reads a connected module".into());
    svc.start(&mut bus, &mut modem)
        .map_err(|e| Fail::new(format!("start refused: {e}")))?;
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 1_000);

    let modem_state = field(client, StateKey::Internet, "modem-state")?;
    check!(modem_state.as_deref() == Some("connected"), "internet:modem-state={modem_state:?}");
    let status = field(client, StateKey::Internet, "status")?;
    check!(status.as_deref() == Some("connected"), "internet:status={status:?} (ping succeeded)");
    let conn = field(client, StateKey::Internet, "connectivity")?;
    check!(conn.as_deref() == Some("connected"), "internet:connectivity={conn:?}");
    let power = field(client, StateKey::Modem, "power-state")?;
    check!(power.as_deref() == Some("on"), "modem:power-state={power:?}");
    let reg = field(client, StateKey::Modem, "registration")?;
    check!(reg.as_deref() == Some("home"), "modem:registration={reg:?}");
    let imei = field(client, StateKey::Internet, "sim-imei")?;
    check!(imei.as_deref() == Some("356938035643809"), "internet:sim-imei={imei:?}");
    let imsi = field(client, StateKey::Internet, "sim-imsi")?;
    check!(imsi.as_deref() == Some("262011234567890"), "internet:sim-imsi={imsi:?}");
    let op = field(client, StateKey::Modem, "operator-name")?;
    check!(op.as_deref() == Some("Telekom.de"), "modem:operator-name={op:?}");
    let code = field(client, StateKey::Modem, "operator-code")?;
    check!(code.as_deref() == Some("26201"), "modem:operator-code={code:?}");
    let roaming = field(client, StateKey::Modem, "is-roaming")?;
    check!(roaming.as_deref() == Some("false"), "modem:is-roaming={roaming:?}");
    let fail = field(client, StateKey::Modem, "registration-fail")?;
    check!(fail.as_deref() == Some(""), "modem:registration-fail={fail:?}");
    let err = field(client, StateKey::Modem, "error-state")?;
    check!(err.as_deref() == Some("ok"), "modem:error-state={err:?}");
    let ip = field(client, StateKey::Internet, "ip-address")?;
    check!(ip.as_deref() == Some("10.20.30.40"), "internet:ip-address={ip:?}");
    let sms_state = field(client, StateKey::Sms, "state")?;
    check!(sms_state.as_deref() == Some("idle"), "sms:state={sms_state:?}");
    let unread = field(client, StateKey::Sms, "unread-count")?;
    check!(unread.as_deref() == Some("0"), "sms:unread-count={unread:?}");
    record_state(trace, "internet", "connectivity", "connected");

    steps.push("the ping stops succeeding: status drops, the modem stays connected".into());
    devices.inject("net:probe:seq", "ok,timeout");
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 8_000);
    let status = field(client, StateKey::Internet, "status")?;
    check!(status.as_deref() == Some("disconnected"), "internet:status={status:?} after ping failure");
    let modem_state = field(client, StateKey::Internet, "modem-state")?;
    check!(
        modem_state.as_deref() == Some("connected"),
        "internet:modem-state={modem_state:?}, want connected (remote silence is not a modem fault)"
    );
    let reach = field(client, StateKey::Internet, "reachability")?;
    check!(reach.as_deref() == Some("unreachable"), "internet:reachability={reach:?}");
    Ok(())
}

/// MDM-02 — the modem reports connected but its local health probe fails:
/// recovery is triggered and `modem-health` moves off `normal`.
fn mdm_02(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, trace, dir, .. } = ctx;
    healthy(devices);
    devices.inject("modem:iccid", "8949000000000000001");
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg(dir.join("usage.txt")));
    let recovery = attach_recovery(&mut svc, false);
    let mut modem = ScriptedModem::new(dev);
    let mut link = ScriptedLink::new(dev);
    let mut probe = ScriptedProbe::new(dev);

    svc.start(&mut bus, &mut modem).map_err(Fail::new)?;

    steps.push("the module stops answering QMI while still reporting connected".into());
    devices.inject("modem:probe-ok", "0");
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 1_000);

    let health = field(client, StateKey::Internet, "modem-health")?;
    check!(
        health.as_deref() != Some("normal"),
        "internet:modem-health={health:?}, want off normal after a failed health probe"
    );
    check!(
        recovery.borrow().contains(&"reset".to_string()),
        "recovery ladder did not reach the QMI reset rung: {:?}",
        recovery.borrow()
    );
    record_state(trace, "internet", "modem-health", &health.unwrap_or_default());

    steps.push("the module answers again: health returns to normal".into());
    devices.inject("modem:probe-ok", "1");
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 1_000);
    let health = field(client, StateKey::Internet, "modem-health")?;
    check!(health.as_deref() == Some("normal"), "internet:modem-health={health:?} after recovery");
    Ok(())
}

/// MDM-03 — `cellular.apn` changed: the service applies it **directly** over the
/// QMI/MBIM bearer profile (no NM gsm profile); `apn-action=applied`.
fn mdm_03(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, trace, dir, .. } = ctx;
    healthy(devices);
    devices.inject("modem:iccid", "8949000000000000001");
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg(dir.join("usage.txt")));
    attach_recovery(&mut svc, true);
    let mut modem = ScriptedModem::new(dev);
    let mut link = ScriptedLink::new(dev);
    let mut probe = ScriptedProbe::new(dev);

    svc.start(&mut bus, &mut modem).map_err(Fail::new)?;
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 1_000);
    let before = field(client, StateKey::Modem, "apn-action")?;
    check!(before.as_deref() == Some("unconfigured"), "initial apn-action={before:?}");

    steps.push("the rider sets cellular.apn; the settings publish reaches the service".into());
    client
        .state_push(
            StateKey::Settings,
            &[
                ("cellular.apn".to_string(), Val::Text("internet.telekom".to_string())),
                ("cellular.auth".to_string(), Val::Text("pap".to_string())),
                ("cellular.username".to_string(), Val::Text("telekom".to_string())),
            ],
        )
        .map_err(|e| Fail::new(format!("settings write: {e}")))?;
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 1_000);

    let apn_action = field(client, StateKey::Modem, "apn-action")?;
    check!(apn_action.as_deref() == Some("applied"), "modem:apn-action={apn_action:?}, want applied");
    let profiles = actions(dev, "modem:bearer-profile");
    check!(
        profiles.iter().any(|p| p.starts_with("internet.telekom|telekom||pap")),
        "bearer profile not written over QMI/MBIM: {profiles:?}"
    );
    check!(
        count_line(dev, "modem:reattach") >= 1,
        "no reattach after the bearer profile changed"
    );
    record_state(trace, "modem", "apn-action", "applied");
    Ok(())
}

/// MDM-04 — SIM swapped (new ICCID): the modem APN is cleared and the user must
/// re-set it; `apn-action=iccid-changed-cleared`.
fn mdm_04(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, trace, dir, .. } = ctx;
    healthy(devices);
    devices.inject("modem:iccid", "8949000000000000001");
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg(dir.join("usage.txt")));
    attach_recovery(&mut svc, true);
    let mut modem = ScriptedModem::new(dev);
    let mut link = ScriptedLink::new(dev);
    let mut probe = ScriptedProbe::new(dev);

    svc.start(&mut bus, &mut modem).map_err(Fail::new)?;
    push(client, StateKey::Settings, "cellular.apn", "internet.telekom")?;
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 1_000);
    let applied = field(client, StateKey::Modem, "apn-action")?;
    check!(applied.as_deref() == Some("applied"), "precondition: apn-action={applied:?}");

    steps.push("the SIM is swapped for one with a different ICCID".into());
    devices.inject("modem:iccid", "8949000000000000009");
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 1_000);

    let action = field(client, StateKey::Modem, "apn-action")?;
    check!(
        action.as_deref() == Some("iccid-changed-cleared"),
        "modem:apn-action={action:?}, want iccid-changed-cleared"
    );
    let iccid = field(client, StateKey::Internet, "sim-iccid")?;
    check!(iccid.as_deref() == Some("8949000000000000009"), "internet:sim-iccid={iccid:?}");
    let last = actions(dev, "modem:bearer-profile").pop().unwrap_or_default();
    check!(
        last.starts_with("|||") || last.starts_with("|"),
        "the previous SIM's APN was not cleared: last profile={last:?}"
    );
    record_state(trace, "modem", "apn-action", "iccid-changed-cleared");
    Ok(())
}

/// MDM-05 — SIM missing: `modem:sim-state`/`internet:connectivity` set, and no
/// recovery loop for a missing SIM.
fn mdm_05(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, trace, dir, .. } = ctx;
    healthy(devices);
    devices.inject("modem:sim", "missing");
    devices.inject("modem:bearer-up", "0");
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg(dir.join("usage.txt")));
    attach_recovery(&mut svc, true);
    let mut modem = ScriptedModem::new(dev);
    let mut link = ScriptedLink::new(dev);
    let mut probe = ScriptedProbe::new(dev);

    svc.start(&mut bus, &mut modem).map_err(Fail::new)?;
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 5_000);

    let sim = field(client, StateKey::Modem, "sim-state")?;
    check!(sim.as_deref() == Some("missing"), "modem:sim-state={sim:?}");
    let err = field(client, StateKey::Modem, "error-state")?;
    check!(err.as_deref() == Some("sim-missing"), "modem:error-state={err:?}");
    let conn = field(client, StateKey::Internet, "connectivity")?;
    check!(conn.as_deref() == Some("no-sim"), "internet:connectivity={conn:?}, want no-sim");
    let health = field(client, StateKey::Internet, "modem-health")?;
    check!(
        health.as_deref() == Some("normal"),
        "internet:modem-health={health:?}, want normal (a missing SIM is not a modem failure)"
    );
    check!(
        count_line(dev, "modem:reset") == 0,
        "a missing SIM triggered the recovery ladder"
    );
    record_state(trace, "internet", "connectivity", "no-sim");
    Ok(())
}

/// MDM-08 — SMS in/out: bounded stream entries on `sms:received` / `sms:sent`.
fn mdm_08(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, trace, dir, .. } = ctx;
    healthy(devices);
    devices.inject("modem:iccid", "8949000000000000001");
    let dev: &Devices = devices;
    client
        .topic_subscribe("sms:sent", 0)
        .map_err(|e| Fail::new(format!("topic_subscribe sms:sent: {e}")))?;
    client
        .topic_subscribe("sms:received", 0)
        .map_err(|e| Fail::new(format!("topic_subscribe sms:received: {e}")))?;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg(dir.join("usage.txt")));
    attach_recovery(&mut svc, true);
    let mut modem = ScriptedModem::new(dev);
    let mut link = ScriptedLink::new(dev);
    let mut probe = ScriptedProbe::new(dev);

    svc.start(&mut bus, &mut modem).map_err(Fail::new)?;
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 1_000);

    steps.push("an outbound request lands on the scooter:sms queue".into());
    send(client, "scooter:sms", r#"{"id":"r1","to":"+4915112345678","text":"ping"}"#)?;
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 1_000);
    let sent = next_topic(client, "sms:sent")?;
    check!(
        sent.contains("\"outcome\":\"sent\"") && sent.contains("\"request-id\":\"r1\""),
        "sms:sent entry={sent:?}"
    );
    check!(
        actions(dev, "sms:create").iter().any(|v| v.starts_with("+4915112345678|ping")),
        "the outbound message was not created on the module"
    );
    check!(
        count_line(dev, "sms:delete") >= 1,
        "the sent message was not deleted from the module store"
    );
    let sms_state = field(client, StateKey::Sms, "state")?;
    check!(sms_state.as_deref() == Some("idle"), "sms:state={sms_state:?}");
    let last_to = field(client, StateKey::Sms, "last-sent-to")?;
    check!(last_to.as_deref() == Some("+4915112345678"), "sms:last-sent-to={last_to:?}");
    let last_at = field(client, StateKey::Sms, "last-sent-at")?;
    check!(last_at.as_deref().is_some_and(|v| v.ends_with('Z')), "sms:last-sent-at={last_at:?}");
    record_state(trace, "sms", "sent", "sent");

    steps.push("an inbound message sits in the module store".into());
    devices.inject("sms:inbox", "in1");
    devices.inject("sms:in1:props", "received|+499876543210|hello there|2026-01-01T00:00:00Z");
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 1_000);
    let received = next_topic(client, "sms:received")?;
    check!(
        received.contains("\"from\":\"+499876543210\"") && received.contains("hello there"),
        "sms:received entry={received:?}"
    );
    check!(
        actions(dev, "sms:delete").iter().any(|v| v == "in1"),
        "the delivered inbound message was not deleted from the module store"
    );
    let from = field(client, StateKey::Sms, "last-received-from")?;
    check!(from.as_deref() == Some("+499876543210"), "sms:last-received-from={from:?}");
    let text = field(client, StateKey::Sms, "last-received-text")?;
    check!(text.as_deref() == Some("hello there"), "sms:last-received-text={text:?}");
    let at = field(client, StateKey::Sms, "last-received-at")?;
    check!(at.as_deref() == Some("2026-01-01T00:00:00Z"), "sms:last-received-at={at:?}");
    let unread = field(client, StateKey::Sms, "unread-count")?;
    check!(unread.as_deref() == Some("1"), "sms:unread-count={unread:?}");
    Ok(())
}

/// MDM-09 — hibernation pending with the modem the only blocker:
/// `scooter:modem disable` shuts the modem down and releases the inhibitor.
fn mdm_09(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, trace, dir, .. } = ctx;
    healthy(devices);
    devices.inject("modem:iccid", "8949000000000000001");
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg(dir.join("usage.txt")));
    attach_recovery(&mut svc, true);
    let mut modem = ScriptedModem::new(dev);
    let mut link = ScriptedLink::new(dev);
    let mut probe = ScriptedProbe::new(dev);

    svc.start(&mut bus, &mut modem).map_err(Fail::new)?;
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 1_000);
    let held = client
        .set_has("power:inhibits", "scootie-modem")
        .map_err(|e| Fail::new(format!("set_has: {e}")))?;
    check!(held, "the modem inhibitor was not held while the modem is powered");

    steps.push("pm-service pushes scooter:modem disable".into());
    send(client, "scooter:modem", "disable")?;
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 1_000);

    check!(!svc.enabled(), "the modem is still enabled after disable");
    let held = client
        .set_has("power:inhibits", "scootie-modem")
        .map_err(|e| Fail::new(format!("set_has: {e}")))?;
    check!(!held, "the modem power inhibitor was not released");
    let power = field(client, StateKey::Modem, "power-state")?;
    check!(power.as_deref() == Some("off"), "modem:power-state={power:?}");
    let state = field(client, StateKey::Internet, "modem-state")?;
    check!(state.as_deref() == Some("off"), "internet:modem-state={state:?}");
    let conn = field(client, StateKey::Internet, "connectivity")?;
    check!(conn.as_deref() == Some("disabled"), "internet:connectivity={conn:?}");
    check!(
        actions(dev, "modem:power").iter().filter(|v| *v == "off").count() >= 1,
        "the modem was not powered off on the device"
    );
    record_state(trace, "internet", "connectivity", "disabled");

    steps.push("enable returns the modem and re-asserts the inhibitor".into());
    send(client, "scooter:modem", "enable")?;
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 1_000);
    check!(svc.enabled(), "the modem did not come back on enable");
    let held = client
        .set_has("power:inhibits", "scootie-modem")
        .map_err(|e| Fail::new(format!("set_has: {e}")))?;
    check!(held, "the modem inhibitor was not re-asserted on enable");
    Ok(())
}

/// MDM-11 — MDB boot: the service brings `wwan0` up itself over QMI/MBIM,
/// obtains the data session + DNS, and auto-reconnects after a forced drop.
fn mdm_11(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, trace, dir, .. } = ctx;
    healthy(devices);
    devices.inject("modem:iccid", "8949000000000000001");
    devices.inject("modem:bearer-ip", "10.20.30.40");
    devices.inject("modem:dns", "10.20.30.53,10.20.30.54");
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg(dir.join("usage.txt")));
    attach_recovery(&mut svc, true);
    let mut modem = ScriptedModem::new(dev);
    let mut link = ScriptedLink::new(dev);
    let mut probe = ScriptedProbe::new(dev);

    svc.start(&mut bus, &mut modem).map_err(Fail::new)?;
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 1_000);

    let sessions = actions(dev, "link:session");
    check!(
        sessions.iter().any(|v| v.starts_with("wwan0|10.20.30.40/32|")),
        "the bearer DataSession address was not applied: {sessions:?}"
    );
    check!(
        sessions.iter().any(|v| v.ends_with("10.20.30.53,10.20.30.54")),
        "the PCO DNS servers were not passed with the session: {sessions:?}"
    );
    check!(
        actions(dev, "link:dns").iter().any(|v| v.contains("10.20.30.53")),
        "the data session's DNS servers were not applied"
    );
    check!(count_line(dev, "link:route") >= 1, "the default route was not installed");
    let ip = field(client, StateKey::Internet, "ip-address")?;
    check!(ip.as_deref() == Some("10.20.30.40"), "internet:ip-address={ip:?}");
    steps.push("wwan0 up with the data session's address, DNS and default route".into());
    record_state(trace, "internet", "ip-address", "10.20.30.40");

    steps.push("the data session is forcibly dropped".into());
    devices.inject("modem:bearer-up", "0");
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 2_000);
    check!(count_line(dev, "link:down") >= 1, "the drop did not bounce the uplink");

    steps.push("the session returns: the service reconnects on its own".into());
    devices.inject("modem:bearer-up", "1");
    devices.inject("net:probe:seq", "timeout,ok");
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 3_000);
    check!(
        count_line(dev, "link:session") >= 2,
        "wwan0 was not re-brought-up after the drop (link:session count={})",
        count_line(dev, "link:session")
    );
    check!(
        actions(dev, "link:route").len() >= 2,
        "the default route was not reinstalled after the reconnect"
    );
    Ok(())
}

/// MDM-12 — per-connection usage accounting continues across a bearer change:
/// the counters key on connection identity, not on the bearer's read value.
fn mdm_12(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, trace, dir, .. } = ctx;
    healthy(devices);
    devices.inject("modem:iccid", "8949000000000000001");
    devices.inject("modem:session", "s1");
    devices.inject("modem:usage-rx", "1000");
    devices.inject("modem:usage-tx", "500");
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let usage_path = dir.join("internet-usage.txt");
    let mut svc = Service::new(cfg(usage_path.clone()));
    attach_recovery(&mut svc, true);
    let mut modem = ScriptedModem::new(dev);
    let mut link = ScriptedLink::new(dev);
    let mut probe = ScriptedProbe::new(dev);

    svc.start(&mut bus, &mut modem).map_err(Fail::new)?;
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 1_000);
    let t = svc.usage_totals();
    check!(t.rx_bytes == 1000 && t.tx_bytes == 500, "after s1: rx={} tx={}", t.rx_bytes, t.tx_bytes);

    steps.push("the data session resets: a new session with lower counters".into());
    devices.inject("modem:session", "s2");
    devices.inject("modem:usage-rx", "200");
    devices.inject("modem:usage-tx", "100");
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 1_000);
    let t = svc.usage_totals();
    check!(
        t.rx_bytes == 1200 && t.tx_bytes == 600,
        "after the bearer change the counters did not count the new session in full: rx={} tx={}",
        t.rx_bytes,
        t.tx_bytes
    );
    record_state(trace, "internet", "rx-bytes", "1200");

    steps.push("a further reading on the same session counts only the delta".into());
    devices.inject("modem:usage-rx", "300");
    devices.inject("modem:usage-tx", "150");
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 1_000);
    let t = svc.usage_totals();
    check!(
        t.rx_bytes == 1300 && t.tx_bytes == 650,
        "same-session delta miscounted: rx={} tx={}",
        t.rx_bytes,
        t.tx_bytes
    );

    steps.push("power-off persists the totals".into());
    send(client, "scooter:modem", "disable")?;
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 1_000);
    let persisted = std::fs::read_to_string(&usage_path)
        .map_err(|e| Fail::new(format!("usage file {}: {e}", usage_path.display())))?;
    check!(
        persisted.contains("rx-bytes 1300") && persisted.contains("tx-bytes 650"),
        "persisted totals={persisted:?}"
    );
    Ok(())
}

/// MDM-06 — GPS enabled, gpsd fix acquired (provisional, `hw: Y`): `gps:state`
/// runs `off → searching → fix-established`, the first fix sets the clock
/// through the `ClockSetter` seam and `gps.active` becomes true. The transport
/// (gpsd + vendor AT for the SIM7100E) is the provisional QMI/MBIM path; replies and
/// fix acquisition are hardware-unverifiable on the target.
fn mdm_06(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps, trace, dir, .. } = ctx;
    healthy(devices);
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg(dir.join("usage.txt")));
    attach_recovery(&mut svc, true);

    let reports = Rc::new(RefCell::new(Vec::new()));
    let commands = Rc::new(RefCell::new(Vec::new()));
    let set = Rc::new(RefCell::new(Vec::new()));
    let restarts = Rc::new(RefCell::new(0usize));
    svc.attach_gps(
        GpsService::new(GpsConfig::default()),
        Box::new(HarnessGpsd {
            reports: Rc::clone(&reports),
            connected: false,
        }),
        Box::new(HarnessAt {
            fail: false,
            stopped: false,
            commands: Rc::clone(&commands),
        }),
        Box::new(HarnessClock { set: Rc::clone(&set) }),
        Box::new(HarnessRestarter {
            restarts: Rc::clone(&restarts),
        }),
    );

    let mut modem = ScriptedModem::new(dev);
    let mut link = ScriptedLink::new(dev);
    let mut probe = ScriptedProbe::new(dev);
    svc.start(&mut bus, &mut modem).map_err(Fail::new)?;

    steps.push("first tick: the receiver is configured and gpsd waits 2 s".into());
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 1_000);
    let state = field(client, StateKey::Gps, "state")?;
    check!(state.as_deref() == Some("off"), "gps:state={state:?} while configuring");

    steps.push("the second tick is still inside the 2 s restart interval".into());
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 1_000);
    let state = field(client, StateKey::Gps, "state")?;
    check!(state.as_deref() == Some("off"), "gps:state={state:?} before the restart");

    steps.push("after the restart interval gpsd connects and the search starts".into());
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 1_000);
    let state = field(client, StateKey::Gps, "state")?;
    check!(state.as_deref() == Some("searching"), "gps:state={state:?}");
    check!(*restarts.borrow() >= 1, "gpsd was not restarted after configuration");

    steps.push("the first 3D fix is applied and sets the system clock".into());
    reports.borrow_mut().push(Report::Tpv(Tpv {
        mode: 3,
        time: Some("2026-04-01T00:00:00Z".into()),
        lat: 52.5,
        lon: 13.4,
        alt: 34.0,
        eph: 3.0,
        eps: 0.5,
        ept: 0.1,
        speed: 4.0,
        track: 90.0,
    }));
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 1_000);
    let state = field(client, StateKey::Gps, "state")?;
    check!(state.as_deref() == Some("fix-established"), "gps:state={state:?}");
    let fix = field(client, StateKey::Gps, "fix")?;
    check!(fix.as_deref() == Some("3d"), "gps:fix={fix:?}");
    let active = field(client, StateKey::Gps, "active")?;
    check!(active.as_deref() == Some("true"), "gps:active={active:?}");
    let lat = field(client, StateKey::Gps, "latitude")?;
    check!(lat.as_deref() == Some("52.500000"), "gps:latitude={lat:?}");
    check!(!set.borrow().is_empty(), "no chronyc settime was issued");
    record_state(trace, "gps", "state", "fix-established");
    Ok(())
}

/// MDM-07 — GPS configuration after reboot (provisional, `hw: Y`): the vendor
/// AT sequence is re-applied in order — stop, confirm stopped, power mode,
/// verification query, NMEA set, antenna rail 3050 mV and the gpsd restart.
/// The firmware's acceptance of these settings is hardware-unverifiable.
fn mdm_07(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx { client, devices, steps: _, trace, dir, .. } = ctx;
    healthy(devices);
    let dev: &Devices = devices;
    let mut bus = connect(&socket)?;
    let mut svc = Service::new(cfg(dir.join("usage.txt")));
    attach_recovery(&mut svc, true);

    let commands = Rc::new(RefCell::new(Vec::new()));
    let restarts = Rc::new(RefCell::new(0usize));
    svc.attach_gps(
        GpsService::new(GpsConfig::default()),
        Box::new(HarnessGpsd {
            reports: Rc::new(RefCell::new(Vec::new())),
            connected: false,
        }),
        Box::new(HarnessAt {
            fail: false,
            stopped: false,
            commands: Rc::clone(&commands),
        }),
        Box::new(HarnessClock::default()),
        Box::new(HarnessRestarter {
            restarts: Rc::clone(&restarts),
        }),
    );

    let mut modem = ScriptedModem::new(dev);
    let mut link = ScriptedLink::new(dev);
    let mut probe = ScriptedProbe::new(dev);
    svc.start(&mut bus, &mut modem).map_err(Fail::new)?;
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 1_000);
    // Tick 1 configures the receiver; the restart is due 2 s later, so two
    // more ticks are needed before gpsd is restarted.
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 1_000);
    drive(&mut svc, &mut bus, &mut modem, &mut link, &mut probe, &clock, 1_000);

    let cmds = commands.borrow().clone();
    let at = |needle: &str| cmds.iter().position(|c| c == needle);
    let stop = at("AT+CGPS=0").ok_or_else(|| Fail::new(format!("AT+CGPS=0 missing: {cmds:?}")))?;
    let confirm = at("AT+CGPS?").ok_or_else(|| Fail::new(format!("stop poll missing: {cmds:?}")))?;
    let mode = at("AT+CGPSPMD=7").ok_or_else(|| Fail::new(format!("CGPSPMD missing: {cmds:?}")))?;
    let verify = at("AT+CGPSPMD?")
        .ok_or_else(|| Fail::new(format!("CGPSPMD verify missing: {cmds:?}")))?;
    let nmea = at("AT+CGPSNMEA=511")
        .ok_or_else(|| Fail::new(format!("CGPSNMEA missing: {cmds:?}")))?;
    let antenna = at("AT+CVAUXV=3050")
        .ok_or_else(|| Fail::new(format!("antenna voltage missing: {cmds:?}")))?;
    let aux = at("AT+CVAUXS=1")
        .ok_or_else(|| Fail::new(format!("antenna power missing: {cmds:?}")))?;
    check!(
        stop < confirm && confirm < mode && mode < verify && verify < nmea && nmea < antenna,
        "AT configuration order: {cmds:?}"
    );
    check!(antenna < aux, "antenna power must follow the voltage: {cmds:?}");
    check!(*restarts.borrow() >= 1, "gpsd was not restarted after configuration");
    let state = field(client, StateKey::Gps, "state")?;
    check!(state.is_some(), "gps:state not published");
    record_state(trace, "gps", "configured", "provisional-at");
    Ok(())
}

// ------------------------------------------------------------------ registration

pub static SCENARIOS: &[Scenario] = &[
    Scenario {
        id: "MDM-01",
        title: "modem present and connected: modem-state=connected; status only if the ping succeeds",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: mdm_01,
    },
    Scenario {
        id: "MDM-02",
        title: "connected modem fails its health probe: recovery triggered, modem-health off normal",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: mdm_02,
    },
    Scenario {
        id: "MDM-03",
        title: "cellular.apn changed: applied over the QMI/MBIM bearer profile, apn-action=applied",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: mdm_03,
    },
    Scenario {
        id: "MDM-04",
        title: "SIM swapped: APN cleared, apn-action=iccid-changed-cleared",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: mdm_04,
    },
    Scenario {
        id: "MDM-05",
        title: "SIM missing: sim-state/connectivity set, no recovery loop",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: mdm_05,
    },
    Scenario {
        id: "MDM-06",
        title: "GPS enabled: off->searching->fix-established, settime, gps.active (provisional AT/gpsd)",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: mdm_06,
    },
    Scenario {
        id: "MDM-07",
        title: "GPS config after reboot: AT sequence order and gpsd restart (provisional, vendor AT)",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: mdm_07,
    },
    Scenario {
        id: "MDM-08",
        title: "SMS in/out: bounded sms:received / sms:sent stream entries",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: mdm_08,
    },
    Scenario {
        id: "MDM-09",
        title: "hibernation pending, modem the only blocker: scooter:modem disable shuts it down, inhibitor released",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: || String::new(),
        run: mdm_09,
    },
    Scenario {
        id: "MDM-11",
        title: "MDB boot: the service brings wwan0 up over QMI/MBIM and reconnects after a forced drop",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: mdm_11,
    },
    Scenario {
        id: "MDM-12",
        title: "usage accounting survives a bearer change: counters key on connection identity",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: mdm_12,
    },
];
