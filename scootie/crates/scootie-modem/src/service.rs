//! The modem service: monitor loop, enable/disable commands, SMS queues, GPS
//! coordination, recovery ladder, and bus publishing.
//!
//! Runs as one explicit, virtual-clock-driven state machine:
//!
//! * [`Service::pump`] reads watched state hashes and drains command queues
//!   non-blockingly;
//! * [`Service::tick`] performs one status, SIM/APN, data-session, and probe
//!   pass;
//! * [`Service::advance_to`] fires scheduled monitor ticks;
//! * [`Service::disable_modem`] handles the `scooter:modem disable` command.
//!
//! ModemManager owns modem protocols through [`ModemDevice`]. This service
//! owns scooter policy, host addressing through [`LinkDevice`], and remote
//! reachability through [`NetProbe`]; NetworkManager is not required.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use scootie_bus::broker::{field_text, Val};
use scootie_bus::state_keys_capnp::StateKey;

use crate::apn::{
    desired_config, ApnManager, Config as ApnConfig, Input as ApnInput, Outcome as ApnOutcome,
    ProviderDb, PROVIDERS_XML,
};
use crate::bus::faults;
use crate::bus::*;
use crate::connectivity::{Classifier, ConnState, Inputs as ConnInputs};
use crate::datausage::{Counter, Sample, Totals};
use crate::device::{
    DataSession, LinkDevice, ModemDevice, ModemError, NetProbe, ProbeOutcome, Snapshot,
};
use crate::gps::at::AtChannel;
use crate::gps::clock::ClockSetter;
use crate::gps::gpsd::GpsdSession;
use crate::gps::model::State as GpsState;
use crate::gps::{GpsService, ServiceRestarter};
use crate::health::{Health, MAX_RECOVERY_ATTEMPTS};
use crate::link::{Assessment, Assessor, Layer, Remedy, Snapshot as LinkSnapshot};
use crate::recovery::{Outcome as RecoveryOutcome, RecoveryDevice, RecoveryLadder};
use crate::sim::{Input as SimInput, Outcome as SimOutcome, SimManager};
use crate::sms::{self, Outcome as SmsOutcome, Pending, SendRequest, SmsManager};

/// Runtime configuration for the modem service.
#[derive(Clone, Debug)]
pub struct ServiceConfig {
    /// The uplink interface ("wwan0").
    pub iface: String,
    /// Monitor tick interval.
    pub monitor_ms: u64,
    /// Base remote-probe interval.
    pub internet_check_ms: u64,
    /// Upper bound for probe backoff.
    pub internet_check_max_ms: u64,
    pub remedy_confirmations: u32,
    pub reattach_cooldown_ms: u64,
    pub bearer_bounce_cooldown_ms: u64,
    pub modem_reset_cooldown_ms: u64,
    /// Where the byte totals persist ("" keeps them in memory only).
    pub usage_path: PathBuf,
    /// Resolvers handed to the probe and the uplink.
    pub resolvers: Vec<String>,
    /// The provider database used when settings carry no APN; `None` disables
    /// the lookup (tests use this so a host file cannot change their result).
    pub providers_path: Option<PathBuf>,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        ServiceConfig {
            iface: "wwan0".to_string(),
            monitor_ms: 30_000,
            internet_check_ms: 30_000,
            internet_check_max_ms: 5 * 60_000,
            remedy_confirmations: 2,
            reattach_cooldown_ms: 5 * 60_000,
            bearer_bounce_cooldown_ms: 5 * 60_000,
            modem_reset_cooldown_ms: 30 * 60_000,
            usage_path: PathBuf::from("/data/internet-usage.txt"),
            resolvers: Vec::new(),
            providers_path: Some(PathBuf::from(PROVIDERS_XML)),
        }
    }
}

/// The `cellular.*` settings the service reads.
#[derive(Clone, Debug, Default)]
struct Settings {
    apn: ApnConfig,
    sim_pin: String,
}

/// The GPS state machine plus the four hardware seams it drives. The service
/// calls `tick`/`publish` once per monitor interval; the seams are boxed so the
/// binary and the harness attach their own transport without touching the
/// service logic.
pub struct GpsRuntime {
    pub service: Rc<RefCell<GpsService>>,
    pub gpsd: Box<dyn GpsdSession>,
    pub at: Box<dyn AtChannel>,
    pub clock: Box<dyn ClockSetter>,
    pub restarter: Box<dyn ServiceRestarter>,
}

pub struct Service {
    cfg: ServiceConfig,
    now: u64,

    modem_enabled: bool,
    disable_pending: bool,
    link_iface: String,
    classifier: Classifier,
    health: Health,
    assessor: Assessor,
    sim: SimManager,
    apn: ApnManager,
    /// PLMN → APN database (mobile-broadband-provider-info); `None` if absent.
    providers: Option<ProviderDb>,
    sms: SmsManager,
    usage: Counter,

    settings: Settings,
    /// Input fields already observed (settings/vehicle) — change detection.
    seen: BTreeMap<String, String>,
    /// Bus fields already published — a value that did not move does not wake
    /// subscribers on every tick.
    published: BTreeMap<String, String>,
    last_conn: ConnState,

    /// GPS subsystem attached with its four hardware seams.
    gps: Option<GpsRuntime>,
    gps_fault: bool,
    /// Set by the ladder's recovery callback; consumed on the same tick.
    gps_reset: Rc<Cell<bool>>,
    modem_fault: bool,
    /// The resolver could not be installed; raised as its own fault so a
    /// healthy modem does not mask a DNS-only outage.
    dns_fault: bool,

    /// The recovery ladder. The device seam is attached by the caller; without
    /// one the service cannot recover and logs that fact.
    recovery: RecoveryLadder,
    recovery_dev: Option<Box<dyn RecoveryDevice>>,

    /// Inbound messages delivered since start (`sms:unread-count`).
    unread: u64,

    pending_layer: Option<Layer>,
    pending_repeat: u32,
    remedy_cooldown: BTreeMap<&'static str, u64>,

    next_probe_at: u64,
    probe_interval: u64,
    last_probe: ProbeOutcome,
    last_assessment: Option<Assessment>,

    next_tick_at: Option<u64>,
    logged_bearer_up: bool,
    logged_link_up: Option<bool>,
    cancel: Option<Arc<AtomicBool>>,
    external_modem_commands: bool,
    sms_initial_drained: bool,

    /// Ordered, human-readable record of what the service did, so ordering
    /// claims are observable without a second clock.
    #[cfg(test)]
    journal: Vec<String>,
}

macro_rules! note {
    ($self:expr, $($arg:tt)*) => {{
        #[cfg(test)]
        $self.note(format!($($arg)*));
        #[cfg(not(test))]
        let _ = (|| format!($($arg)*), &$self);
    }};
}

fn wall_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

impl Service {
    pub fn new(cfg: ServiceConfig) -> Service {
        let usage_path = cfg.usage_path.clone();
        let probe_interval = cfg.internet_check_ms;
        let providers = cfg
            .providers_path
            .as_deref()
            .and_then(|p| ProviderDb::load(p.to_string_lossy().as_ref()));
        Service {
            link_iface: cfg.iface.clone(),
            cfg,
            now: 0,
            modem_enabled: true,
            disable_pending: false,
            classifier: Classifier::new(),
            health: Health::new(),
            assessor: Assessor::new(),
            sim: SimManager::new(),
            apn: ApnManager::new(),
            providers,
            sms: SmsManager::new(),
            usage: Counter::new(usage_path, 0),
            settings: Settings::default(),
            seen: BTreeMap::new(),
            published: BTreeMap::new(),
            last_conn: ConnState::Unknown,
            gps: None,
            gps_fault: false,
            gps_reset: Rc::new(Cell::new(false)),
            modem_fault: false,
            dns_fault: false,
            recovery: RecoveryLadder::new(),
            recovery_dev: None,
            unread: 0,
            pending_layer: None,
            pending_repeat: 0,
            remedy_cooldown: BTreeMap::new(),
            next_probe_at: 0,
            probe_interval,
            last_probe: ProbeOutcome::unreachable("never probed"),
            last_assessment: None,
            next_tick_at: None,
            logged_bearer_up: false,
            logged_link_up: None,
            cancel: None,
            external_modem_commands: false,
            sms_initial_drained: false,
            #[cfg(test)]
            journal: Vec::new(),
        }
    }

    // ---------------------------------------------------------------- accessors

    /// Attach an external cancellation flag set by the runtime's command
    /// watcher thread on `disable` / `SIGTERM` so in-flight ticks exit early
    /// without raising spurious faults or escalating recovery.
    pub fn set_cancel(&mut self, cancel: Option<Arc<AtomicBool>>) {
        self.cancel = cancel;
    }

    /// When true, `pump` skips `Q_MODEM` because a dedicated watcher thread
    /// owns that queue and delivers commands via [`Self::handle_modem_command`].
    pub fn set_external_modem_commands(&mut self, external: bool) {
        self.external_modem_commands = external;
    }

    fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
    }

    /// Attach GPS. The ladder signals a GPS reset after a recovered modem this
    /// way; the service consumes it on the same tick.
    pub fn attach_gps(
        &mut self,
        gps: GpsService,
        gpsd: Box<dyn GpsdSession>,
        at: Box<dyn AtChannel>,
        clock: Box<dyn ClockSetter>,
        restarter: Box<dyn ServiceRestarter>,
    ) {
        let service = Rc::new(RefCell::new(gps));
        let flag = Rc::clone(&self.gps_reset);
        self.recovery.on_gps_reset(move || flag.set(true));
        self.gps = Some(GpsRuntime {
            service,
            gpsd,
            at,
            clock,
            restarter,
        });
    }

    /// Attach the recovery-ladder hardware seam. Without one the service cannot
    /// recover; a tick on a failing modem notes that in the journal.
    pub fn attach_recovery(&mut self, dev: Box<dyn RecoveryDevice>) {
        self.recovery_dev = Some(dev);
    }

    pub fn now(&self) -> u64 {
        self.now
    }
    pub fn enabled(&self) -> bool {
        self.modem_enabled
    }
    pub fn health_state(&self) -> &str {
        &self.health.state
    }
    pub fn connectivity(&self) -> ConnState {
        self.classifier.committed()
    }
    pub fn usage_totals(&self) -> Totals {
        self.usage.totals()
    }
    #[cfg(test)]
    pub fn journal(&self) -> &[String] {
        &self.journal
    }
    pub fn next_deadline(&self) -> Option<u64> {
        [self.next_tick_at, self.recovery.next_deadline()]
            .into_iter()
            .flatten()
            .min()
    }
    pub fn iface(&self) -> &str {
        &self.link_iface
    }

    #[cfg(test)]
    fn note(&mut self, what: impl Into<String>) {
        const CAP: usize = 4096;
        if self.journal.len() >= CAP {
            self.journal.drain(..CAP / 2);
        }
        self.journal.push(format!("{}@{}", what.into(), self.now));
    }

    // -------------------------------------------------------------------- start

    /// Cold start. Reads settings through the broker's state-ready barrier
    /// the first `State.get(settings)` is only attempted once the broker
    /// reports the settings capability seeded, so the service can never observe
    /// an unseeded settings state. Returns the seeded-field count.
    pub fn start(&mut self, bus: &mut dyn Bus, dev: &mut dyn ModemDevice) -> Result<u32, String> {
        log::info!("modem service starting");
        let (ready, seeded) = bus.status()?;
        if !ready {
            return Err("broker settings capability not ready".to_string());
        }
        note!(self, "barrier:settings-ready seeded={seeded}");
        self.load_settings(bus);
        // Reset stale SMS operational state from a previous run.
        self.publish_if_changed(bus, StateKey::Sms, F_SMS_STATE, "idle");
        self.publish_if_changed(bus, StateKey::Sms, F_SMS_UNREAD_COUNT, "0");

        // Start enabled and register the power inhibitor immediately so
        // power-manager does not suspend before the modem is up.
        if self.modem_enabled {
            self.hold_inhibitor(bus);
            if dev.power(true).is_ok() {
                note!(self, "modem:power=on");
            }
            self.arm_tick();
        }
        Ok(seeded)
    }

    fn arm_tick(&mut self) {
        self.next_tick_at = Some(self.now + self.cfg.monitor_ms);
    }

    fn load_settings(&mut self, bus: &mut dyn Bus) {
        let Ok(s) = bus.state_get(StateKey::Settings) else {
            return;
        };
        for (field, slot) in WATCHED_SETTINGS {
            if let Some(v) = field_text(&s, field) {
                self.seen.insert(field.to_string(), v.clone());
                self.apply_setting(slot, v);
            }
        }
    }

    fn apply_setting(&mut self, slot: SettingSlot, v: String) {
        match slot {
            SettingSlot::Apn => self.settings.apn.apn = v,
            SettingSlot::Username => self.settings.apn.username = v,
            SettingSlot::Password => self.settings.apn.password = v,
            SettingSlot::Auth => self.settings.apn.auth = v,
            SettingSlot::SimPin => self.settings.sim_pin = v,
        }
    }

    // --------------------------------------------------------------------- pump

    /// The hash-watcher + queue reader. Non-blocking: never sleeps.
    pub fn pump(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn ModemDevice,
        link: &mut dyn LinkDevice,
        _probe: &mut dyn NetProbe,
    ) {
        // vehicle.state — the service enables the modem in the online states.
        if let Ok(h) = bus.state_get(StateKey::Vehicle) {
            if let Some(state) = field_text(&h, "state") {
                if self.seen.get("vehicle:state") != Some(&state) {
                    self.seen.insert("vehicle:state".into(), state.clone());
                    if MODEM_ONLINE_STATES.contains(&state.as_str()) && !self.modem_enabled {
                        note!(self, "vehicle:{state} -> enabling modem");
                        self.set_enabled(bus, dev, true);
                    }
                }
            }
        }

        // settings — only changed keys act.
        if let Ok(s) = bus.state_get(StateKey::Settings) {
            let mut changed: Vec<(SettingSlot, String)> = Vec::new();
            for (field, slot) in WATCHED_SETTINGS {
                if let Some(v) = field_text(&s, field) {
                    if self.seen.get(field) != Some(&v) {
                        self.seen.insert(field.to_string(), v.clone());
                        changed.push((slot, v));
                    }
                }
            }
            for (slot, v) in changed {
                // The SIM PIN value is deliberately never logged.
                note!(self, "settings-changed:{:?}", slot);
                self.apply_setting(slot, v);
            }
        }

        self.drain_commands(bus, dev, link);
    }

    /// Handle one command from `scooter:modem` (`enable` or `disable`).
    pub fn handle_modem_command(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn ModemDevice,
        link: &mut dyn LinkDevice,
        cmd: &str,
    ) {
        let cmd = cmd.trim();
        log::debug!("modem command received");
        note!(self, "command:{Q_MODEM}={cmd}");
        match cmd {
            "enable" => self.set_enabled(bus, dev, true),
            "disable" => self.disable_modem(bus, dev, link),
            _ => note!(self, "unknown modem command {cmd:?}"),
        }
    }

    fn drain_commands(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn ModemDevice,
        link: &mut dyn LinkDevice,
    ) {
        if !self.external_modem_commands {
            while let Ok(Some(payload)) = bus.queue_try_receive(Q_MODEM) {
                let cmd = String::from_utf8_lossy(&payload).into_owned();
                self.handle_modem_command(bus, dev, link, &cmd);
            }
        }
        let drain_sms = match bus.take_dirty_queues() {
            None => {
                self.sms_initial_drained = false;
                true
            }
            Some(dirty) => {
                let first = !self.sms_initial_drained;
                self.sms_initial_drained = true;
                first || dirty.contains(Q_SMS)
            }
        };
        if drain_sms {
            while let Ok(Some(payload)) = bus.queue_try_receive(Q_SMS) {
                let text = String::from_utf8_lossy(&payload).into_owned();
                note!(self, "command:sms-send");
                self.handle_sms_command(bus, dev, &text);
            }
        }
    }

    /// Acquire the power inhibitor in the `power:inhibits` set so power-manager
    /// does not suspend while the modem is active.
    fn hold_inhibitor(&mut self, bus: &mut dyn Bus) {
        if bus.set_add(SET_POWER_INHIBITS, INHIBIT_MODEM).is_ok() {
            note!(self, "inhibit:modem-held");
        }
    }

    fn release_inhibitor(&mut self, bus: &mut dyn Bus) {
        if bus.set_remove(SET_POWER_INHIBITS, INHIBIT_MODEM).is_ok() {
            note!(self, "inhibit:modem-released");
        }
    }

    /// `enable` / the vehicle-online path / `scooter:modem enable`.
    pub fn set_enabled(&mut self, bus: &mut dyn Bus, dev: &mut dyn ModemDevice, on: bool) {
        if self.modem_enabled == on {
            return;
        }
        self.modem_enabled = on;
        log::info!("modem {}", if on { "enabled" } else { "disabled" });
        if on {
            self.disable_pending = false;
            if let Some(gps) = &mut self.gps {
                gps.service.borrow_mut().set_enabled(true);
            }
            self.hold_inhibitor(bus);
            if dev.power(true).is_ok() {
                note!(self, "modem:power=on");
            }
            self.arm_tick();
        } else {
            self.close_gps(bus);
            match dev.power(false) {
                Ok(()) => note!(self, "modem:power=off"),
                Err(e) => {
                    log::warn!("modem power-off failed; scheduling disable retry: {e}");
                    self.disable_pending = true;
                    self.hold_inhibitor(bus);
                    self.arm_tick();
                }
            }
        }
    }

    /// `scooter:modem disable` — power the modem off and release the suspend
    /// inhibitor.
    pub fn disable_modem(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn ModemDevice,
        link: &mut dyn LinkDevice,
    ) {
        note!(self, "disable");
        self.recovery.abort(&mut self.health);
        self.modem_enabled = false;
        self.disable_pending = true;

        // Close GPS first: published off, last position preserved but marked
        // inactive.
        self.close_gps(bus);

        // Stop the owned bearer and remove host routes before dropping power.
        match dev.disconnect() {
            Ok(()) => log::info!("data session stopped"),
            Err(e) => log::warn!("data-session stop failed: {e}"),
        }
        self.logged_bearer_up = false;
        self.logged_link_up = None;
        if let Err(e) = link.teardown(&self.link_iface) {
            log::warn!("interface {} teardown failed: {e}", self.link_iface);
        }
        match dev.power(false) {
            Ok(()) => log::info!("modem powered off"),
            Err(e) => {
                log::warn!("modem power-off failed; retaining suspend inhibitor: {e}");
                self.hold_inhibitor(bus);
                self.publish_if_changed(bus, StateKey::Modem, F_POWER_STATE, "unknown");
                self.publish_if_changed(bus, StateKey::Modem, F_ERROR_STATE, "power-off-failed");
                self.publish_if_changed(bus, StateKey::Internet, F_STATUS, "disconnected");
                self.publish_if_changed(bus, StateKey::Internet, F_MODEM_STATE, "unknown");
                self.arm_tick();
                return;
            }
        }
        self.disable_pending = false;
        note!(self, "modem:power=off");
        push(
            bus,
            StateKey::Internet,
            &[(F_STATUS, "disconnected"), (F_MODEM_STATE, "off")],
        );
        push(bus, StateKey::Modem, &[(F_POWER_STATE, "off")]);
        self.publish_if_changed(bus, StateKey::Modem, F_APN, "");
        self.publish_if_changed(bus, StateKey::Modem, F_APN_KNOWN, "false");

        // The monitor loop skips status checks while disabled, so the classifier
        // won't observe the power-off: publish "disabled" and force it.
        self.classifier.force(ConnState::Disabled, self.now);
        push(
            bus,
            StateKey::Internet,
            &[(F_CONNECTIVITY, ConnState::Disabled.wire())],
        );
        self.last_conn = ConnState::Disabled;

        // Match the publication cache so resume changes are not suppressed.
        self.published
            .insert(F_STATUS.into(), "disconnected".into());
        self.published.insert(F_MODEM_STATE.into(), "off".into());
        self.published.insert(F_POWER_STATE.into(), "off".into());

        // Persist before releasing the inhibitor that permits suspend.
        let _ = self.usage.flush(self.now);

        // Release only after power-off so suspend cannot race the modem.
        self.release_inhibitor(bus);
        self.next_tick_at = None;
        note!(self, "disabled");
    }

    /// Graceful shutdown on SIGTERM/SIGINT.
    /// Close GPS (published off, last position kept but inactive), flush the
    /// usage totals while the monitor can no longer race them, then release the
    /// suspend inhibitor last so power-manager cannot suspend before the flush.
    /// The runner calls this only after its physical power-off sequence
    /// succeeds. Idempotent; the process exits afterwards.
    pub fn shutdown(&mut self, bus: &mut dyn Bus) {
        note!(self, "shutdown");
        self.prepare_shutdown(bus);
        self.release_inhibitor(bus);
        note!(self, "shutdown:done");
    }

    /// Stop optional work before the runner disables MM and pulses GPIO off.
    /// The suspend inhibitor remains held until that hardware work completes.
    pub(crate) fn prepare_shutdown(&mut self, bus: &mut dyn Bus) {
        self.recovery.abort(&mut self.health);
        self.close_gps(bus);
        let _ = self.usage.flush(self.now);
        self.modem_enabled = false;
        self.next_tick_at = None;
    }

    // --------------------------------------------------------------------- SMS

    fn handle_sms_command(&mut self, bus: &mut dyn Bus, dev: &mut dyn ModemDevice, payload: &str) {
        let Some(req) = sms::parse_send_request(payload) else {
            note!(self, "sms:invalid-command");
            // Nothing to correlate a stream entry with; flag it on the hash.
            self.publish_if_changed(bus, StateKey::Sms, F_SMS_STATE, "error");
            return;
        };
        if req.to.is_empty() {
            note!(self, "sms:missing-recipient");
            self.publish_sms_sent(bus, &req, SmsOutcome::Error, "missing recipient");
            return;
        }
        self.publish_if_changed(bus, StateKey::Sms, F_SMS_STATE, "sending");
        let (outcome, err) = self.sms.send(dev, &req);
        if outcome == SmsOutcome::Ok {
            note!(self, "sms:sent-to={}", req.to);
        } else {
            note!(self, "sms:send-failed");
        }
        self.publish_sms_sent(bus, &req, outcome, &err);
    }

    fn publish_sms_sent(
        &mut self,
        bus: &mut dyn Bus,
        req: &SendRequest,
        outcome: SmsOutcome,
        err: &str,
    ) {
        let at = timestamp();
        let payload = req.sent_payload(outcome, err, &at);
        let _ = bus.topic_publish(T_SMS_SENT, payload.as_bytes(), SMS_STREAM_MAX_LEN);
        // The hash update happens even when the stream append failed, so
        // `sms.state` can never stick at "sending".
        self.publish_if_changed(bus, StateKey::Sms, F_SMS_STATE, outcome.state());
        if outcome == SmsOutcome::Ok {
            self.publish_if_changed(bus, StateKey::Sms, F_SMS_LAST_SENT_TO, &req.to);
            self.publish_if_changed(bus, StateKey::Sms, F_SMS_LAST_SENT_AT, &at);
        }
    }

    /// Publish one inbound message and only then commit it: a failed publish
    /// leaves the module copy as the retry buffer.
    fn deliver_pending(&mut self, bus: &mut dyn Bus, dev: &mut dyn ModemDevice, p: &Pending) {
        let m = &p.message;
        let payload = received_sms_json(&m.number, &m.text, &m.timestamp);
        let committed = bus
            .topic_publish(T_SMS_RECEIVED, payload.as_bytes(), SMS_STREAM_MAX_LEN)
            .is_ok();
        if committed {
            note!(self, "sms:received-from={}", m.number);
            self.unread += 1;
            let unread = self.unread.to_string();
            self.publish_if_changed(bus, StateKey::Sms, F_SMS_LAST_RECEIVED_FROM, &m.number);
            self.publish_if_changed(bus, StateKey::Sms, F_SMS_LAST_RECEIVED_TEXT, &m.text);
            self.publish_if_changed(bus, StateKey::Sms, F_SMS_LAST_RECEIVED_AT, &m.timestamp);
            self.publish_if_changed(bus, StateKey::Sms, F_SMS_UNREAD_COUNT, &unread);
        } else {
            note!(self, "sms:delivery-failed-from={}", m.number);
        }
        self.sms.commit_delivered(dev, p, committed);
    }

    // ------------------------------------------------------------- advance/tick

    /// Fire every due monitor tick, in deadline order.
    pub fn advance_to(
        &mut self,
        now: u64,
        bus: &mut dyn Bus,
        dev: &mut dyn ModemDevice,
        link: &mut dyn LinkDevice,
        probe: &mut dyn NetProbe,
    ) {
        if self.next_tick_at.is_none() && (self.modem_enabled || self.disable_pending) {
            self.arm_tick();
        }
        loop {
            if self.recovery.is_active() {
                let Some(due) = self.recovery.next_deadline() else {
                    break;
                };
                if due > now {
                    break;
                }
                self.now = due;
                self.step_recovery(bus);
                continue;
            }
            let Some(due) = self.next_tick_at else {
                break;
            };
            if due > now {
                break;
            }
            self.now = due;
            self.tick(bus, dev, link, probe);
            if self.modem_enabled || self.disable_pending {
                self.arm_tick();
            } else {
                self.next_tick_at = None;
            }
        }
        self.now = self.now.max(now);
    }

    /// Production coalesces missed monitor periods. A slow network exchange
    /// must not trigger a burst of historical modem/GPS/recovery operations.
    pub fn advance_runtime_to(
        &mut self,
        now: u64,
        bus: &mut dyn Bus,
        dev: &mut dyn ModemDevice,
        link: &mut dyn LinkDevice,
        probe: &mut dyn NetProbe,
    ) {
        self.now = self.now.max(now);
        if self.recovery.is_active() {
            if self
                .recovery
                .next_deadline()
                .is_some_and(|due| due <= self.now)
            {
                self.step_recovery(bus);
            }
            if self.recovery.is_active() {
                return;
            }
        }
        if self.next_tick_at.is_none() && (self.modem_enabled || self.disable_pending) {
            self.arm_tick();
        }
        if self.next_tick_at.is_some_and(|due| due <= self.now) {
            self.tick(bus, dev, link, probe);
            if self.modem_enabled || self.disable_pending {
                self.arm_tick();
            } else {
                self.next_tick_at = None;
            }
        }
    }

    /// One modem status evaluation and publish pass.
    pub fn tick(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn ModemDevice,
        link: &mut dyn LinkDevice,
        probe: &mut dyn NetProbe,
    ) {
        if self.disable_pending {
            self.disable_modem(bus, dev, link);
            return;
        }
        if !self.modem_enabled || self.is_cancelled() {
            return;
        }
        self.tick_gps(bus);
        if self.is_cancelled() {
            return;
        }
        self.check_and_publish(bus, dev, link, probe);
    }

    /// Drive GPS and publish its view every tick. Absent an attachment there is
    /// no GPS transport, so nothing is published.
    fn tick_gps(&mut self, bus: &mut dyn Bus) {
        let now = self.now;
        let Some(g) = self.gps.as_mut() else { return };
        let GpsRuntime {
            service,
            gpsd,
            at,
            clock,
            restarter,
        } = g;
        {
            let mut s = service.borrow_mut();
            s.tick(
                now,
                gpsd.as_mut(),
                at.as_mut(),
                clock.as_mut(),
                restarter.as_mut(),
            );
            s.set_wall_now_ms(wall_now_ms());
            s.publish(bus);
        }
        let error = service.borrow().state() == GpsState::Error;
        if error && !self.gps_fault {
            if faults::raise(
                bus,
                faults::CODE_GPS_UNAVAILABLE,
                &faults::gps_unavailable("gps state error"),
            ) {
                note!(self, "fault:gps-unavailable");
            }
            self.gps_fault = true;
        } else if !error && self.gps_fault {
            faults::clear(bus, faults::CODE_GPS_UNAVAILABLE);
            self.gps_fault = false;
        }
    }

    fn check_and_publish(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn ModemDevice,
        link: &mut dyn LinkDevice,
        probe: &mut dyn NetProbe,
    ) {
        // 1. The snapshot: a read failure means the module vanished mid-flight.
        let mut snap = match dev.snapshot() {
            Ok(s) => s,
            Err(e) => {
                if self.is_cancelled() {
                    return;
                }
                log::warn!("snapshot failed: {e}");
                note!(self, "snapshot-failed:{e}");
                push(bus, StateKey::Internet, &[(F_STATUS, "disconnected")]);
                let vanished = Snapshot {
                    present: true,
                    power: "on".to_string(),
                    ..Snapshot::default()
                };
                self.publish_modem_fields(bus, &vanished, "modem-disappeared");
                self.publish_connectivity(bus, &vanished);
                self.raise_modem_fault(bus, &e.to_string());
                self.recover(bus);
                self.publish_health(bus);
                return;
            }
        };
        if self.is_cancelled() {
            return;
        }

        // 2. The local health probe (the recovery trigger).
        let ready = snap.present && snap.power == "on" && dev.probe_ready().is_ok();
        if self.is_cancelled() {
            return;
        }
        if !ready {
            let reason = if !snap.present {
                "modem not present".to_string()
            } else if snap.power != "on" {
                format!("power state {:?}", snap.power)
            } else {
                "modem not answering".to_string()
            };
            log::warn!("health probe failed: {reason}");
            note!(self, "health-probe-failed:{reason}");
            push(bus, StateKey::Internet, &[(F_STATUS, "disconnected")]);
            let err = error_state(&snap, false);
            self.publish_modem_fields(bus, &snap, err);
            self.publish_connectivity(bus, &snap);
            self.raise_modem_fault(bus, &reason);
            self.recover(bus);
            self.publish_health(bus);
            return;
        }
        self.health.mark_normal();
        self.clear_modem_fault(bus);

        // 3. SMS: drain the module store (the Added-signal fallback). Delivery
        //    is publish-first; the commit deletes only after a successful
        //    publish, so a failed publish leaves the module copy as the buffer.
        if let Ok(pending) = self.sms.drain_pending(dev) {
            for p in &pending {
                self.deliver_pending(bus, dev, p);
            }
        }

        // 4. SIM PIN reconcile — the manager owns retry gating.
        let pin = self.settings.sim_pin.clone();
        let sim_out = self.sim.reconcile(
            dev,
            &SimInput {
                lock_status: snap.sim_lock.clone(),
                lock_status_known: snap.sim_lock_known,
                pin_lock_enabled: snap.pin_lock_enabled,
                pin_lock_known: snap.pin_lock_known,
                unlock_retries: snap.unlock_retries,
                configured_pin: pin,
            },
        );

        // 5. APN reconcile through ModemManager.
        // Explicit settings win; otherwise the operator's database entry is
        // applied so a fresh SIM needs no manual APN.
        // Provision for the SIM's home operator, including while roaming.
        // The visited network's APN does not belong to this subscription.
        let plmn = if snap.imsi.is_empty() {
            snap.operator_code.clone()
        } else {
            snap.imsi.clone()
        };
        let desired = desired_config(&self.settings.apn, self.providers.as_ref(), &plmn);
        if self.settings.apn.is_empty() && !desired.is_empty() {
            note!(self, "apn:auto-selected={}", desired.apn);
        }
        let apn_out = if !snap.iccid.is_empty() && snap.sim_allows_data() {
            self.apn.reconcile(
                dev,
                &ApnInput {
                    iccid: snap.iccid.clone(),
                    desired,
                },
            )
        } else {
            ApnOutcome::NoSim
        };
        if matches!(apn_out, ApnOutcome::Applied | ApnOutcome::IccidChangedClear)
            && dev.reattach().is_ok()
        {
            // A new bearer profile only takes effect on the next attach.
            note!(self, "apn:reattach");
            // The snapshot preceded the explicit detach; it cannot prove the
            // previous session is still usable if reconnect now fails.
            snap.bearer_up = false;
            snap.bearer_ip.clear();
        }
        note!(self, "apn-action={}", apn_out.wire());
        let effective_apn = if !snap.iccid.is_empty() && snap.sim_allows_data() {
            self.apn.effective_apn().map(str::to_string)
        } else {
            None
        };
        self.publish_if_changed(
            bus,
            StateKey::Modem,
            F_APN_KNOWN,
            if effective_apn.is_some() {
                "true"
            } else {
                "false"
            },
        );
        self.publish_if_changed(
            bus,
            StateKey::Modem,
            F_APN,
            effective_apn.as_deref().unwrap_or(""),
        );

        // Registration/profile changes alone do not establish a data bearer.
        // Keep one owned session; reconnect after link loss and after wake.
        if !self.is_cancelled()
            && self.modem_enabled
            && snap.sim_allows_data()
            && matches!(snap.registration.as_str(), "home" | "roaming")
            && !matches!(apn_out, ApnOutcome::Error | ApnOutcome::NoSim)
        {
            match dev.connect() {
                Ok(Some(session)) => {
                    snap.bearer_up = true;
                    snap.bearer_ip = session.addr;
                    snap.bearer_prefix = session.prefix;
                    snap.bearer_gateway = session.gateway;
                    snap.bearer_method = session.method;
                    snap.bearer_mtu = session.mtu;
                    if !session.iface.is_empty() {
                        snap.bearer_if = session.iface;
                    }
                    snap.dns_servers = session.dns;
                }
                Ok(None) => snap.bearer_up = false,
                Err(ModemError::NotSupported) => {} // scripted adapter without data-session support
                Err(e) => {
                    if self.is_cancelled() {
                        return;
                    }
                    // An unrelated control failure is not a bearer disconnect.
                    // Retain the current snapshot's confirmed bearer/address;
                    // an actual down observation still tears the interface down.
                    snap.bearer_up = snap.bearer_up && !snap.bearer_ip.is_empty();
                    log::warn!("data-session connection failed: {e}");
                    note!(self, "bearer:connect-failed:{e}");
                }
            }
        }
        if self.is_cancelled() {
            return;
        }

        if snap.bearer_up != self.logged_bearer_up {
            log::info!(
                "data session {}",
                if snap.bearer_up {
                    "established"
                } else {
                    "down"
                }
            );
            self.logged_bearer_up = snap.bearer_up;
        }

        // 6. Bring up / restore the uplink, then assess the local layers
        //    against the data path that now exists.
        let configured = self.ensure_link(bus, &snap, link);
        let has_default_route = configured && link.is_up(&self.link_iface);
        let ls = self.link_snapshot(&snap, has_default_route);
        let assessment = self.assessor.assess(ls);

        // 7. Byte accounting rides along on the session read.
        if let Ok(Some(u)) = dev.bearer_usage() {
            self.usage.observe(&Sample::from_usage(&u));
        }
        self.usage.backstop(self.now);

        // 8. The remote probe. Remote silence never justifies modem action.
        let assessment_changed = self.last_assessment.as_ref() != Some(&assessment);
        if !assessment.healthy {
            self.last_probe = ProbeOutcome::unreachable("not probed: local path down");
        }
        if !self.is_cancelled()
            && assessment.healthy
            && (self.now >= self.next_probe_at || assessment_changed)
        {
            // Probe the same network-assigned resolvers installed on the
            // interface. Public TCP/53 targets are only the prober's fallback.
            let resolvers = if snap.dns_servers.is_empty() {
                &self.cfg.resolvers
            } else {
                &snap.dns_servers
            };
            let outcome = probe.probe(resolvers);
            if self.is_cancelled() {
                return;
            }
            if outcome != self.last_probe {
                log::info!(
                    "internet probe {}: {}",
                    if outcome.reachable {
                        "reachable"
                    } else {
                        "unreachable"
                    },
                    outcome.detail
                );
            }
            self.last_probe = outcome;
            self.probe_interval = next_probe_interval(
                self.probe_interval,
                self.cfg.internet_check_ms,
                self.cfg.internet_check_max_ms,
            );
            self.next_probe_at = self.now + self.probe_interval;
        }
        if assessment_changed {
            self.probe_interval = self.cfg.internet_check_ms;
        }
        self.last_assessment = Some(assessment.clone());

        let internet_status = if self.last_probe.reachable {
            "connected"
        } else {
            "disconnected"
        };

        // 9. Publish.
        self.publish_state(bus, &snap, internet_status, sim_out, apn_out);
        let reachability = self.reachability();
        self.publish_if_changed(bus, StateKey::Internet, F_REACHABILITY, &reachability);
        let link_layer = self.link_layer();
        self.publish_if_changed(bus, StateKey::Internet, F_LINK_LAYER, &link_layer);

        // 10. Health.
        self.publish_health(bus);

        // 11. Remedies (a publish failure must not suppress recovery).
        self.handle_assessment(bus, dev, link, &assessment);
    }

    /// Drive one recovery-ladder attempt and map its verdict to the fault set:
    /// a recovered modem clears `internet/1` and `internet/2` (and signals the
    /// GPS side through the ladder callback), exhaustion raises `internet/1`,
    /// and a deferred round leaves both to the next tick.
    fn recover(&mut self, bus: &mut dyn Bus) {
        if !self.modem_enabled || self.health.is_terminal() || self.is_cancelled() {
            return;
        }
        // Between completed attempts the machine reports `recovering`; clear it
        // only when no non-blocking attempt is already in flight.
        if !self.recovery.is_active() && self.health.is_recovering() {
            self.health.finish_recovery_attempt();
        }
        self.step_recovery(bus);
    }

    fn step_recovery(&mut self, bus: &mut dyn Bus) {
        if !self.modem_enabled || self.is_cancelled() {
            self.recovery.abort(&mut self.health);
            return;
        }
        let Some(mut dev) = self.recovery_dev.take() else {
            log::error!("recovery requested without an attached RecoveryDevice");
            note!(self, "recovery:no-device");
            return;
        };
        let step = self.recovery.step(self.now, dev.as_mut(), &mut self.health);
        self.recovery_dev = Some(dev);
        if self.is_cancelled() {
            self.recovery.abort(&mut self.health);
            log::info!("recovery preempted by disable/stop");
            return;
        }
        let outcome = match step {
            crate::recovery::StepOutcome::InProgress => {
                self.publish_health(bus);
                return;
            }
            crate::recovery::StepOutcome::Done(outcome) => outcome,
        };
        log::info!("recovery outcome {}", outcome.wire());
        note!(self, "recovery:{}", outcome.wire());
        if let Some(rung) = self.recovery.rung_taken() {
            log::warn!("recovery step {}", rung.wire());
            note!(self, "recovery:rung={}", rung.wire());
        }
        match outcome {
            RecoveryOutcome::Recovered => {
                faults::clear(bus, faults::CODE_MODEM_UNAVAILABLE);
                faults::clear(bus, faults::CODE_RECOVERY_FAILED);
                self.modem_fault = false;
                note!(self, "recovery:succeeded");
                if self.gps_reset.replace(false) {
                    self.reset_gps();
                }
            }
            RecoveryOutcome::Exhausted => {
                if faults::raise(
                    bus,
                    faults::CODE_RECOVERY_FAILED,
                    faults::DESC_RECOVERY_FAILED,
                ) {
                    note!(self, "fault:recovery-failed");
                }
                log::warn!("recovery terminal after {MAX_RECOVERY_ATTEMPTS} attempts");
            }
            RecoveryOutcome::Deferred => {
                // Off-normal until the next attempt: the modem is not healthy.
                self.health.state = crate::health::STATE_RECOVERING.to_string();
            }
        }
        self.publish_health(bus);
    }

    /// GPS-side reset after a recovered modem: close the gpsd session and let
    /// the next tick reconfigure the receiver from scratch.
    fn reset_gps(&mut self) {
        let now = self.now;
        let Some(g) = self.gps.as_mut() else { return };
        {
            let mut s = g.service.borrow_mut();
            s.set_enabled(false);
            s.tick(
                now,
                g.gpsd.as_mut(),
                g.at.as_mut(),
                g.clock.as_mut(),
                g.restarter.as_mut(),
            );
            s.set_enabled(true);
        }
        note!(self, "gps:reset");
    }

    /// Disable GPS and publish the closed view.
    fn close_gps(&mut self, bus: &mut dyn Bus) {
        let now = self.now;
        let Some(g) = self.gps.as_mut() else { return };
        {
            let mut s = g.service.borrow_mut();
            s.set_enabled(false);
            s.tick(
                now,
                g.gpsd.as_mut(),
                g.at.as_mut(),
                g.clock.as_mut(),
                g.restarter.as_mut(),
            );
            s.publish(bus);
        }
        note!(self, "gps:closed");
    }

    fn raise_modem_fault(&mut self, bus: &mut dyn Bus, reason: &str) {
        if self.modem_fault {
            return;
        }
        faults::raise(
            bus,
            faults::CODE_MODEM_UNAVAILABLE,
            &faults::modem_unavailable(reason),
        );
        self.modem_fault = true;
        note!(self, "fault:modem-unavailable");
    }

    fn clear_modem_fault(&mut self, bus: &mut dyn Bus) {
        if !self.modem_fault {
            return;
        }
        faults::clear(bus, faults::CODE_MODEM_UNAVAILABLE);
        self.modem_fault = false;
        note!(self, "fault:modem-unavailable-cleared");
    }

    fn publish_health(&mut self, bus: &mut dyn Bus) {
        let state = self.health.state.clone();
        self.publish_if_changed(bus, StateKey::Internet, F_MODEM_HEALTH, &state);
    }

    fn reachability(&self) -> String {
        if self.last_probe.reachable {
            "ok".to_string()
        } else if self
            .last_assessment
            .as_ref()
            .map(|a| a.healthy)
            .unwrap_or(false)
        {
            "unreachable".to_string()
        } else {
            "no-path".to_string()
        }
    }

    fn link_layer(&self) -> String {
        match &self.last_assessment {
            Some(a) if a.healthy => "ok".to_string(),
            Some(a) if a.reason.is_empty() => a.failed_layer.wire().to_string(),
            Some(a) => format!("{}: {}", a.failed_layer.wire(), a.reason),
            None => "ok".to_string(),
        }
    }

    fn link_snapshot(&self, snap: &Snapshot, netdev_up: bool) -> LinkSnapshot {
        LinkSnapshot {
            modem_present: snap.present,
            power_state: snap.power.clone(),
            sim_lock: snap.sim_lock.clone(),
            registration: snap.registration.clone(),
            packet_service: snap.packet_service.clone(),
            bearer_known: true,
            bearer_connected: snap.bearer_up,
            bearer_connected_known: true,
            bearer_ip: snap.bearer_ip.clone(),
            bearer_if: self.link_iface.clone(),
            bearer_session_known: false,
            bearer_attempts: 0,
            bearer_duration_s: 0,
            carrier_known: true,
            carrier: netdev_up,
            netdev_ip: snap.bearer_ip.clone(),
            default_route_known: true,
            has_default_route: netdev_up,
        }
    }

    /// Bring the uplink up with the bearer's `DataSession` (address, route and
    /// DNS) — the NetworkManager half the removal took off it.
    ///
    /// Every step is applied on every tick, not only when the interface first
    /// comes up: `addr/route replace` and the resolver tmp+rename are
    /// idempotent, and skipping them while `is_up()` left a stale address,
    /// route or resolver behind (the MDB's read-only root lost DNS this way).
    ///
    fn ensure_link(
        &mut self,
        bus: &mut dyn Bus,
        snap: &Snapshot,
        link: &mut dyn LinkDevice,
    ) -> bool {
        if !self.modem_enabled || !snap.present || snap.power != "on" || !snap.bearer_up {
            if link.is_up(&self.link_iface) {
                match link.teardown(&self.link_iface) {
                    Ok(()) => log::info!("interface {} torn down", self.link_iface),
                    Err(e) => log::warn!("interface {} teardown failed: {e}", self.link_iface),
                }
            }
            self.logged_link_up = None;
            return false;
        }
        if !snap.bearer_if.is_empty() && snap.bearer_if != self.link_iface {
            if link.is_up(&self.link_iface) {
                if let Err(error) = link.teardown(&self.link_iface) {
                    log::warn!("old interface {} teardown failed: {error}", self.link_iface);
                    return false;
                }
            }
            self.link_iface = snap.bearer_if.clone();
            self.logged_link_up = None;
        }
        let dns = if snap.dns_servers.is_empty() {
            self.cfg.resolvers.clone()
        } else {
            snap.dns_servers.clone()
        };
        let session = DataSession {
            addr: snap.bearer_ip.clone(),
            prefix: snap.bearer_prefix,
            gateway: snap.bearer_gateway.clone(),
            dns: dns.clone(),
            method: snap.bearer_method,
            mtu: snap.bearer_mtu,
            iface: self.link_iface.clone(),
        };
        match link.bring_up_session(&self.link_iface, &session) {
            Ok(()) => {
                if self.logged_link_up != Some(true) {
                    log::info!("interface {} address and route configured", self.link_iface);
                }
                self.logged_link_up = Some(true);
                note!(self, "wwan:up");
            }
            Err(e) => {
                if self.logged_link_up != Some(false) {
                    log::warn!("interface {} setup failed: {e}", self.link_iface);
                }
                self.logged_link_up = Some(false);
                return false;
            }
        }
        match link.set_dns(&self.link_iface, &dns) {
            Ok(()) => {
                note!(self, "wwan:dns");
                if self.dns_fault {
                    faults::clear(bus, faults::CODE_DNS_UNAVAILABLE);
                    self.dns_fault = false;
                    note!(self, "fault:dns-unavailable-cleared");
                }
                true
            }
            Err(e) => {
                log::warn!("wwan dns setup failed: {e}");
                note!(self, "wwan:dns-failed:{e}");
                if !self.dns_fault {
                    faults::raise(
                        bus,
                        faults::CODE_DNS_UNAVAILABLE,
                        &faults::dns_unavailable(&e.to_string()),
                    );
                    self.dns_fault = true;
                    note!(self, "fault:dns-unavailable");
                }
                // Address and route are still configured. A resolver write
                // failure must not masquerade as a down carrier and trigger
                // modem recovery; the DNS fault records this separately.
                true
            }
        }
    }

    fn handle_assessment(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn ModemDevice,
        link: &mut dyn LinkDevice,
        a: &Assessment,
    ) {
        if a.healthy || a.remedy == Remedy::None {
            self.pending_repeat = 0;
            return;
        }
        // Require repeated evidence through handoffs and bring-up.
        if self.pending_layer != Some(a.failed_layer) {
            self.pending_layer = Some(a.failed_layer);
            self.pending_repeat = 1;
        } else {
            self.pending_repeat += 1;
        }
        if self.pending_repeat < self.cfg.remedy_confirmations {
            return;
        }

        if let Some(until) = self.remedy_cooldown.get(a.remedy.wire()) {
            if self.now < *until {
                return;
            }
        }
        let cooldown = self.remedy_cooldown_ms(a.remedy);
        self.remedy_cooldown
            .insert(a.remedy.wire(), self.now + cooldown);
        self.apply_remedy(bus, dev, link, a.remedy);
        self.assessor.note_remedy_applied(a.failed_layer, a.remedy);
    }

    fn remedy_cooldown_ms(&self, r: Remedy) -> u64 {
        match r {
            Remedy::Reattach => self.cfg.reattach_cooldown_ms,
            Remedy::BearerBounce => self.cfg.bearer_bounce_cooldown_ms,
            Remedy::ModemReset => self.cfg.modem_reset_cooldown_ms,
            Remedy::None => 0,
        }
    }

    fn apply_remedy(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn ModemDevice,
        link: &mut dyn LinkDevice,
        r: Remedy,
    ) {
        match r {
            Remedy::Reattach => {
                if dev.reattach().is_ok() {
                    note!(self, "remedy:reattach");
                }
            }
            Remedy::BearerBounce => {
                // Tear the data session down; the next tick brings `wwan0` back.
                if link.teardown(&self.link_iface).is_ok() {
                    note!(self, "remedy:bearer-bounce");
                }
            }
            Remedy::ModemReset => self.recover(bus),
            Remedy::None => {}
        }
    }

    // ----------------------------------------------------------------- publish

    /// The identity/modem fields common to the healthy and unavailable paths.
    fn publish_modem_fields(&mut self, bus: &mut dyn Bus, snap: &Snapshot, err: &str) {
        if !snap.present || snap.power != "on" || snap.iccid.is_empty() {
            self.publish_if_changed(bus, StateKey::Modem, F_APN, "");
            self.publish_if_changed(bus, StateKey::Modem, F_APN_KNOWN, "false");
        }
        let modem_state = snap.status().to_string();
        let ip = if snap.bearer_up {
            snap.bearer_ip.clone()
        } else {
            String::new()
        };
        let tech = snap.access_tech.clone();
        let signal = snap.signal_quality.to_string();
        let iccid = snap.iccid.clone();
        let imei = snap.imei.clone();
        let imsi = snap.imsi.clone();
        let power = snap.power.clone();
        let sim = snap.sim.clone();
        let lock = snap.sim_lock.clone();
        let registration = snap.registration.clone();
        let operator = snap.operator.clone();
        let operator_code = snap.operator_code.clone();
        let roaming = if snap.is_roaming() { "true" } else { "false" };
        let registration_fail = snap.registration_fail.clone();

        self.publish_if_changed(bus, StateKey::Internet, F_MODEM_STATE, &modem_state);
        self.publish_if_changed(bus, StateKey::Internet, "ip-address", &ip);
        self.publish_if_changed(bus, StateKey::Internet, "access-tech", &tech);
        self.publish_if_changed(bus, StateKey::Internet, "signal-quality", &signal);
        self.publish_if_changed(bus, StateKey::Internet, "sim-iccid", &iccid);
        self.publish_if_changed(bus, StateKey::Internet, "sim-imei", &imei);
        self.publish_if_changed(bus, StateKey::Internet, "sim-imsi", &imsi);

        self.publish_if_changed(bus, StateKey::Modem, F_POWER_STATE, &power);
        self.publish_if_changed(bus, StateKey::Modem, F_SIM_STATE, &sim);
        self.publish_if_changed(bus, StateKey::Modem, F_SIM_LOCK, &lock);
        self.publish_if_changed(bus, StateKey::Modem, F_REGISTRATION, &registration);
        self.publish_if_changed(bus, StateKey::Modem, "operator-name", &operator);
        self.publish_if_changed(bus, StateKey::Modem, "operator-code", &operator_code);
        self.publish_if_changed(bus, StateKey::Modem, "is-roaming", roaming);
        self.publish_if_changed(
            bus,
            StateKey::Modem,
            "registration-fail",
            &registration_fail,
        );
        self.publish_if_changed(bus, StateKey::Modem, F_ERROR_STATE, err);
    }

    fn publish_state(
        &mut self,
        bus: &mut dyn Bus,
        snap: &Snapshot,
        internet_status: &str,
        sim_out: SimOutcome,
        apn_out: ApnOutcome,
    ) {
        let err = error_state(snap, true);
        self.publish_if_changed(bus, StateKey::Internet, F_STATUS, internet_status);
        self.publish_modem_fields(bus, snap, err);
        self.publish_if_changed(bus, StateKey::Modem, F_PIN_ACTION, sim_out.wire());
        self.publish_if_changed(bus, StateKey::Modem, F_APN_ACTION, apn_out.wire());

        self.publish_connectivity(bus, snap);
    }

    /// Classify and publish `internet:connectivity` on every path — including
    /// early returns — so a modem that never answers still moves the dashboard
    /// icon off its startup value. The `last_conn` gate suppresses a write when
    /// the value did not move.
    fn publish_connectivity(&mut self, bus: &mut dyn Bus, snap: &Snapshot) {
        let conn = self.classifier.classify(
            &ConnInputs {
                modem_status: snap.status().to_string(),
                sim_state: snap.sim.clone(),
                registration: snap.registration.clone(),
                enabled: self.modem_enabled,
                hard_failed: self.health.is_terminal(),
            },
            self.now,
        );
        if conn != self.last_conn {
            log::info!("connectivity {} -> {}", self.last_conn.wire(), conn.wire());
            push(bus, StateKey::Internet, &[(F_CONNECTIVITY, conn.wire())]);
            self.last_conn = conn;
        }
    }

    /// Change-gated write: a value that did not move does not wake subscribers.
    fn publish_if_changed(&mut self, bus: &mut dyn Bus, key: StateKey, field: &str, value: &str) {
        if self.published.get(field).map(String::as_str) == Some(value) {
            return;
        }
        if push(bus, key, &[(field, value)]) {
            // Deliberately exclude APN credentials and SIM identity values.
            if matches!(
                field,
                F_POWER_STATE
                    | F_SIM_STATE
                    | F_SIM_LOCK
                    | F_REGISTRATION
                    | F_ERROR_STATE
                    | F_MODEM_STATE
                    | F_STATUS
                    | F_PIN_ACTION
                    | F_APN_ACTION
            ) {
                log::info!(
                    "{} {field}: {} -> {value}",
                    scootie_bus::state_key_wire(key),
                    self.published
                        .get(field)
                        .map(String::as_str)
                        .unwrap_or("unknown")
                );
            }
            self.published.insert(field.to_string(), value.to_string());
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum SettingSlot {
    Apn,
    Username,
    Password,
    Auth,
    SimPin,
}

const WATCHED_SETTINGS: [(&str, SettingSlot); 5] = [
    (S_APN, SettingSlot::Apn),
    (S_USERNAME, SettingSlot::Username),
    (S_PASSWORD, SettingSlot::Password),
    (S_AUTH, SettingSlot::Auth),
    (S_SIM_PIN, SettingSlot::SimPin),
];

fn push(bus: &mut dyn Bus, key: StateKey, fields: &[(&str, &str)]) -> bool {
    let owned: Vec<(String, Val)> = fields
        .iter()
        .map(|(k, v)| (k.to_string(), Val::Text(v.to_string())))
        .collect();
    bus.state_push(key, &owned).is_ok()
}

/// Classify `modem.error-state` in precedence order: presence, power,
/// readiness, SIM, lock, registration, connectivity.
fn error_state(snap: &Snapshot, probe_ok: bool) -> &'static str {
    if !snap.present {
        return "no-modem";
    }
    if snap.power != "on" {
        return "powered-off";
    }
    if !probe_ok {
        return "modem-disappeared";
    }
    match snap.sim.as_str() {
        "missing" => "sim-missing",
        "inactive" => "sim-inactive",
        _ => {
            if snap.sim_lock_known && !crate::device::sim_lock_allows_data(&snap.sim_lock) {
                "sim-locked"
            } else if snap.registration == "denied" {
                "registration-denied"
            } else if snap.registration == "failed" {
                "registration-failed"
            } else if snap.status() == "disconnected"
                && snap.registration != "home"
                && snap.registration != "roaming"
            {
                "disconnected"
            } else {
                "ok"
            }
        }
    }
}

/// RFC3339 UTC timestamp at second precision for `sms:last-sent-at` and
/// `sms:sent.timestamp`.
fn timestamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    crate::gps::clock::rfc3339((secs as i64) * 1000).replace(".000Z", "Z")
}

/// Serialize an inbound SMS payload for `sms:received` using `serde_json`.
fn received_sms_json(from: &str, text: &str, timestamp: &str) -> String {
    serde_json::json!({
        "from": from,
        "text": text,
        "timestamp": timestamp,
    })
    .to_string()
}

/// Double up to `max`, never below `base`, regardless of whether the probe
/// succeeded: silence is valid on restricted APNs.
pub fn next_probe_interval(cur: u64, base: u64, max: u64) -> u64 {
    let next = cur.saturating_mul(2);
    if next > max {
        return max;
    }
    if next < base {
        return base;
    }
    next
}

#[cfg(test)]
#[path = "../tests/unit/service.rs"]
mod tests;
