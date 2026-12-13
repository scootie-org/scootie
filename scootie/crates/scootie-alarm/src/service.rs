//! The alarm service: the FSM driver, the bus watchers, the alarm controller
//! (horn pattern / hazard cue) and the suspend inhibitor.
//!
//! Runs as one explicit, virtual-clock-driven state machine:
//!
//! * [`Service::pump`] performs the hash-watcher diff and drains the command
//!   queue non-blockingly;
//! * [`Service::read_once`] reads one inbound bus notification for subscribed
//!   topics;
//! * [`Service::advance_to`] fires due timers in deadline order.
//!
//! ```text
//! let mut svc = Service::new(ServiceConfig::default());
//! svc.start(&mut bus, 0, 0)?;
//! svc.subscribe(&mut bus)?;
//! svc.pump(&mut bus);
//! svc.advance_to(now_ms, &mut bus);
//! svc.read_once(&mut bus)?;
//! ```

use std::collections::BTreeMap;
use std::fmt;

use scootie_bus::broker::{Hash, Val};
#[cfg(test)]
use scootie_bus::client::Client;
use scootie_bus::client::{Inbound, Notification};
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::{field_text, inhibitor_who, BusError};

use crate::bus::*;
use crate::fsm::*;

/// Typed error returned by [`Service`] operations.
#[derive(Debug)]
pub enum AlarmError {
    Bus(BusError),
}

impl fmt::Display for AlarmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bus(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for AlarmError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Bus(err) => Some(err),
        }
    }
}

impl From<BusError> for AlarmError {
    fn from(err: BusError) -> Self {
        Self::Bus(err)
    }
}

/// Runtime configuration for the alarm service.
#[derive(Clone, Debug)]
pub struct ServiceConfig {
    pub delay_armed_ms: u64,
    pub level1_check_ms: u64,
    pub level2_check_ms: u64,
    pub handlebar_position_dwell_ms: u64,
    pub seatbox_bounce_ms: u64,
    /// `alarm.duration` before the settings capability is read, seconds.
    pub alarm_duration_s: u64,
    /// `alarm.hairtrigger-duration` before the settings capability is read, s.
    pub hair_trigger_duration_s: u64,
    /// `alarm.l1-cooldown` before the settings capability is read, seconds.
    pub l1_cooldown_s: u64,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        ServiceConfig {
            delay_armed_ms: 5_000,
            level1_check_ms: 5_000,
            level2_check_ms: 50_000,
            handlebar_position_dwell_ms: 1_000,
            seatbox_bounce_ms: 500,
            alarm_duration_s: 30,
            hair_trigger_duration_s: 3,
            l1_cooldown_s: 15,
        }
    }
}

// ------------------------------------------------------------ horn/blink cues

/// Horn pattern cycle: a cycle is one on + one off.
const HORN_CYCLE_MS: u64 = 800;
/// The pattern is trimmed so the tail is audible, not a click.
const HORN_BUFFER_MS: u64 = 200;
/// Half a cycle.
const HORN_TICK_MS: u64 = 400;

/// The hazard cue: value and the delay *from the previous*
/// step. Six pushes: both,off,both,off,both,off at 0/600/1000/1600/2000/2600 ms.
const BLINK_STEPS: [(&str, u64); 6] = [
    ("both", 0),
    ("off", 600),
    ("both", 400),
    ("off", 600),
    ("both", 400),
    ("off", 600),
];

/// The alarm service.
pub struct Service {
    cfg: ServiceConfig,
    now: u64,

    state: State,
    flags: Flags,
    events: EventQueue,
    timers: Timers,

    // watcher baselines (the hash-watcher's "already delivered" memory)
    seen_vehicle_state: Option<String>,
    seen_seatbox_lock: Option<String>,
    seen_handlebar_lock: Option<String>,
    seen_handlebar_position: Option<String>,
    seen_settings: BTreeMap<&'static str, String>,
    seen_pm_state: Option<String>,

    // seatbox watch
    authorized_seatbox_pending: bool,
    last_seatbox_close_at: Option<u64>,
    seatbox_trigger_enabled: bool,
    handlebar_trigger_enabled: bool,

    // alarm controller
    alarm_active: bool,
    horn_enabled: bool,
    horn_ticks_left: u32,
    horn_on_phase: bool,
    horn_tick_at: Option<u64>,
    blink_next: usize,
    blink_at: Option<u64>,

    // suspend inhibitor mirror
    inhibitor_held: bool,
    /// Next retry of an unconfirmed wake profile. The inhibitor remains held
    /// until preparation succeeds or is cancelled.
    suspend_hold_until: Option<u64>,

    #[cfg(test)]
    journal: Vec<String>,
}

impl Service {
    pub fn new(cfg: ServiceConfig) -> Service {
        let flags = Flags {
            alarm_duration: cfg.alarm_duration_s,
            hair_trigger_duration: cfg.hair_trigger_duration_s,
            l1_cooldown_duration: cfg.l1_cooldown_s,
            ..Flags::default()
        };
        Service {
            cfg,
            now: 0,
            state: State::Init,
            flags,
            events: EventQueue::new(EventQueue::DEFAULT_CAP),
            timers: Timers::default(),
            seen_vehicle_state: None,
            seen_seatbox_lock: None,
            seen_handlebar_lock: None,
            seen_handlebar_position: None,
            seen_settings: BTreeMap::new(),
            seen_pm_state: None,
            authorized_seatbox_pending: false,
            last_seatbox_close_at: None,
            // `alarm.seatbox-trigger` defaults `true`; `alarm.trigger.handlebar`
            // defaults `false`.
            seatbox_trigger_enabled: true,
            handlebar_trigger_enabled: false,
            alarm_active: false,
            horn_enabled: false,
            horn_ticks_left: 0,
            horn_on_phase: false,
            horn_tick_at: None,
            blink_next: BLINK_STEPS.len(),
            blink_at: None,
            inhibitor_held: false,
            suspend_hold_until: None,
            #[cfg(test)]
            journal: Vec::new(),
        }
    }

    // ---------------------------------------------------------------- accessors

    /// The FSM state (`init` before `start`).
    #[cfg(test)]
    pub fn state(&self) -> State {
        self.state
    }

    /// The `alarm.status` string currently published.
    #[cfg(test)]
    pub fn status(&self) -> &'static str {
        self.state.status()
    }

    #[cfg(test)]
    pub fn flags(&self) -> &Flags {
        &self.flags
    }

    #[cfg(test)]
    pub fn alarm_active(&self) -> bool {
        self.alarm_active
    }

    #[cfg(test)]
    pub fn inhibitor_held(&self) -> bool {
        self.inhibitor_held
    }

    #[cfg(test)]
    pub fn journal(&self) -> &[String] {
        &self.journal
    }

    pub fn next_deadline(&self) -> Option<u64> {
        [
            self.timers.next_deadline(),
            self.horn_tick_at,
            self.blink_at,
            self.suspend_hold_until,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    #[cfg(test)]
    fn record_journal(&mut self, entry: impl Into<String>) {
        const MAX: usize = 256;
        if self.journal.len() == MAX {
            self.journal.remove(0);
        }
        self.journal.push(entry.into());
    }

    #[cfg(not(test))]
    #[inline]
    fn record_journal(&mut self, _entry: &str) {}

    #[cfg(test)]
    fn record_journal_fmt(&mut self, build: impl FnOnce() -> String) {
        self.record_journal(build());
    }

    #[cfg(not(test))]
    #[inline]
    fn record_journal_fmt(&mut self, _build: impl FnOnce() -> String) {}

    // ------------------------------------------------------------------ startup

    /// Bring the service up: consume a durable wake cause, sync every watched
    /// hash, then deliver `InitComplete`.
    ///
    /// `now_ms` is the service clock; `wall_now_ms` is the delta-free reference
    /// the wake-cause freshness window is measured against (the stamp is
    /// written by motion-service in wall time).
    pub fn start(
        &mut self,
        bus: &mut dyn Bus,
        now_ms: u64,
        wall_now_ms: u64,
    ) -> Result<(), AlarmError> {
        self.now = now_ms;
        clear_stale_inhibitors(bus);

        if self.consume_wake_cause(bus, wall_now_ms) {
            log::info!("wake:wake-cause consumed");
            self.record_journal("wake:wake-cause consumed");
            self.events.push(Event::MotionInterrupt {
                kind: "wake-hibernation".to_string(),
            });
        }

        self.read_watched(bus);
        self.events.push(Event::InitComplete);
        self.drain_events(bus);
        Ok(())
    }

    /// Subscribe to the topics the alarm consumes. On the harness's single SUT
    /// connection this is called right after [`Service::start`]; the shipped
    /// binary calls it on the connection its reader thread owns.
    pub fn subscribe(&mut self, bus: &mut dyn Bus) -> Result<(), AlarmError> {
        bus.topic_subscribe(T_INTERRUPT, u64::MAX)?;
        bus.topic_subscribe(T_VEHICLE, u64::MAX)?;
        Ok(())
    }

    /// One blocking bus read, dispatched to handle a published topic entry.
    /// Uses `next_notification` so an entry already buffered by an in-flight
    /// request is not missed.
    #[cfg(test)]
    pub fn read_once(&mut self, bus: &mut dyn Bus) -> Result<(), AlarmError> {
        let n = bus.next_notification()?;
        self.handle_notification(bus, n);
        Ok(())
    }

    /// Dispatch one inbound bus message. Notifications on a subscribed topic
    /// become FSM events; anything else is not this service's traffic.
    pub fn handle_inbound(&mut self, bus: &mut dyn Bus, inbound: Inbound) {
        if let Inbound::Notification(n) = inbound {
            self.handle_notification(bus, n);
        }
    }

    fn handle_notification(&mut self, bus: &mut dyn Bus, n: Notification) {
        self.drain_events(bus);
        if let Notification::TopicEntry { topic, payload, .. } = n {
            let text = String::from_utf8_lossy(&payload).into_owned();
            match topic.as_str() {
                T_INTERRUPT => match parse_motion_interrupt(&text) {
                    Some(kind) => {
                        let label = match kind.as_str() {
                            "edge" => "edge",
                            "wake-hibernation" => "wake-hibernation",
                            _ => "unknown",
                        };
                        log::info!("alarm motion input kind={label}");
                        self.record_journal_fmt(|| format!("bus:motion:interrupt={kind}"));
                        self.send_event(Event::MotionInterrupt { kind }, bus);
                    }
                    None => {
                        log::warn!("invalid alarm input rejected");
                        self.record_journal_fmt(|| {
                            format!("bus:motion:interrupt malformed={text}")
                        });
                    }
                },
                T_VEHICLE if text == MSG_SEATBOX_OPENED => {
                    log::info!("bus:vehicle seatbox:opened (authorized)");
                    self.record_journal("bus:vehicle seatbox:opened (authorized)");
                    self.authorized_seatbox_pending = true;
                    self.send_event(Event::SeatboxOpened, bus);
                }
                _ => {}
            }
        }
    }

    /// Consume the durable wake cause; `true` when it is fresh enough
    /// to mean "we just woke from hibernation" (≤ 30 s old).
    fn consume_wake_cause(&mut self, bus: &mut dyn Bus, wall_now_ms: u64) -> bool {
        let h = bus.state_get(StateKey::Motion).unwrap_or_default();
        let boot_raw = field_text(&h, F_WAKE_CAUSE_BOOTTIME_MS);
        let wall_raw = field_text(&h, F_WAKE_CAUSE);
        if boot_raw.is_none() && wall_raw.is_none() {
            return false;
        }
        // Consume even a malformed or stale value: it must not replay.
        let mut clear = Vec::with_capacity(2);
        if boot_raw.is_some() {
            clear.push((F_WAKE_CAUSE_BOOTTIME_MS.to_string(), Val::Absent));
        }
        if wall_raw.is_some() {
            clear.push((F_WAKE_CAUSE.to_string(), Val::Absent));
        }
        let _ = bus.state_push(StateKey::Motion, &clear);
        if let (Some(raw), Some(boot_now_ms)) = (boot_raw, scootie_bus::sys::try_boottime_ms()) {
            let Ok(ts) = raw.parse::<u64>() else {
                return false;
            };
            return boot_now_ms.saturating_sub(ts) <= 30_000;
        }
        let Some(raw) = wall_raw else {
            return false;
        };
        let Ok(ts) = raw.parse::<i64>() else {
            return false;
        };
        let age = wall_now_ms as i64 - ts;
        age <= 30_000
    }

    // ------------------------------------------------------------------- inputs

    /// The hash-watcher diff: read every watched hash and dispatch the fields
    /// that changed since the last pass.
    fn read_watched(&mut self, bus: &mut dyn Bus) {
        // `vehicle` first: the settings handler relies on current vehicle state
        // before applying an enable.
        let Ok(veh) = bus.state_get(StateKey::Vehicle) else {
            return;
        };
        let vehicle_state = field_text(&veh, F_VEHICLE_STATE);
        if vehicle_state.is_some() && vehicle_state != self.seen_vehicle_state {
            self.seen_vehicle_state = vehicle_state.clone();
            if let Some(s) = &vehicle_state {
                let st = VehicleState::parse(s);
                log::info!("vehicle:state={s}");
                self.record_journal_fmt(|| format!("vehicle:state={s}"));
                self.send_event(Event::VehicleStateChanged { state: st }, bus);
            }
        }

        let seatbox = field_text(&veh, F_SEATBOX_LOCK);
        if seatbox.is_some() && seatbox != self.seen_seatbox_lock {
            self.seen_seatbox_lock = seatbox.clone();
            if let Some(v) = seatbox {
                self.on_seatbox_lock(&v, bus);
            }
        }

        let hlock = field_text(&veh, F_HANDLEBAR_LOCK);
        if hlock.is_some() && hlock != self.seen_handlebar_lock {
            let prev = self.seen_handlebar_lock.clone();
            self.seen_handlebar_lock = hlock.clone();
            if let Some(v) = hlock {
                self.on_handlebar_lock(prev.as_deref(), &v, bus);
            }
        }

        let hpos = field_text(&veh, F_HANDLEBAR_POSITION);
        if hpos.is_some() && hpos != self.seen_handlebar_position {
            let prev = self.seen_handlebar_position.clone();
            self.seen_handlebar_position = hpos.clone();
            if let Some(v) = hpos {
                self.on_handlebar_position(prev.as_deref(), &v);
            }
        }

        if let Ok(set) = bus.state_get(StateKey::Settings) {
            self.on_settings(&set, &vehicle_state, bus);
        }

        let Ok(pm) = bus.state_get(StateKey::PowerManager) else {
            return;
        };
        let pm_state = field_text(&pm, F_PM_STATE);
        if pm_state.is_some() && pm_state != self.seen_pm_state {
            self.seen_pm_state = pm_state.clone();
            if let Some(s) = pm_state {
                log::info!("power-manager:state={s}");
                self.record_journal_fmt(|| format!("power-manager:state={s}"));
                let imminent = is_hibernating_imminent(&s);
                self.send_event(Event::HibernationImminent { imminent }, bus);
            }
        }
    }

    fn on_settings(&mut self, set: &Hash, vehicle_state: &Option<String>, bus: &mut dyn Bus) {
        for key in [
            S_ENABLED,
            S_HONK,
            S_DURATION,
            S_SEATBOX_TRIGGER,
            S_HAIRTRIGGER,
            S_HAIRTRIGGER_DURATION,
            S_L1_COOLDOWN,
            S_TRIGGER_MOTION,
            S_TRIGGER_HANDLEBAR,
        ] {
            let Some(v) = field_text(set, key) else {
                continue;
            };
            if self.seen_settings.get(key) == Some(&v) {
                continue;
            }
            self.seen_settings.insert(key, v.clone());

            let event = match key {
                S_ENABLED => {
                    let enabled = v == "true";
                    if enabled {
                        // Re-assert the current vehicle state before the mode
                        // change, so an enable while parked arms from the truth.
                        if let Some(s) = vehicle_state {
                            self.send_event(
                                Event::VehicleStateChanged {
                                    state: VehicleState::parse(s),
                                },
                                bus,
                            );
                        }
                    }
                    Event::AlarmModeChanged { enabled }
                }
                S_HONK => Event::HornSettingChanged {
                    enabled: v == "true",
                },
                S_DURATION => match v.parse::<u64>() {
                    Ok(seconds) => Event::AlarmDurationChanged { seconds },
                    Err(_) => continue,
                },
                S_SEATBOX_TRIGGER => {
                    self.seatbox_trigger_enabled = v == "true";
                    log::debug!("settings:alarm.seatbox-trigger={v}");
                    self.record_journal_fmt(|| format!("settings:alarm.seatbox-trigger={v}"));
                    continue;
                }
                S_HAIRTRIGGER => Event::HairTriggerSettingChanged {
                    enabled: v == "true",
                },
                S_HAIRTRIGGER_DURATION => match v.parse::<u64>() {
                    Ok(seconds) => Event::HairTriggerDurationChanged { seconds },
                    Err(_) => continue,
                },
                S_L1_COOLDOWN => match v.parse::<u64>() {
                    Ok(seconds) => Event::L1CooldownDurationChanged { seconds },
                    Err(_) => continue,
                },
                S_TRIGGER_MOTION => Event::MotionTriggerSettingChanged {
                    enabled: v == "true",
                },
                S_TRIGGER_HANDLEBAR => {
                    self.handlebar_trigger_enabled = v == "true";
                    log::debug!("settings:alarm.trigger.handlebar={v}");
                    self.record_journal_fmt(|| format!("settings:alarm.trigger.handlebar={v}"));
                    continue;
                }
                _ => continue,
            };
            self.send_event(event, bus);
        }
    }

    fn on_seatbox_lock(&mut self, lock_state: &str, bus: &mut dyn Bus) {
        match lock_state {
            "closed" => {
                self.authorized_seatbox_pending = false;
                self.last_seatbox_close_at = Some(self.now);
                self.send_event(Event::SeatboxClosed, bus);
            }
            "open" => {
                if self.authorized_seatbox_pending {
                    return;
                }
                if self.state == State::SeatboxAccess {
                    return;
                }
                if let Some(at) = self.last_seatbox_close_at {
                    if self.now.saturating_sub(at) < self.cfg.seatbox_bounce_ms {
                        log::info!("seatbox:open ignored as sensor bounce");
                        self.record_journal("seatbox:open ignored as sensor bounce");
                        return;
                    }
                }
                if !self.seatbox_trigger_enabled {
                    log::info!("seatbox:open treated as authorized (trigger disabled)");
                    self.record_journal("seatbox:open treated as authorized (trigger disabled)");
                    self.send_event(Event::SeatboxOpened, bus);
                } else {
                    log::warn!("seatbox:open unauthorized");
                    self.record_journal("seatbox:open unauthorized");
                    self.send_event(Event::UnauthorizedSeatbox, bus);
                }
            }
            _ => {}
        }
    }

    /// Only a post-baseline locked→unlocked transition is tampering.
    fn on_handlebar_lock(&mut self, prev: Option<&str>, lock_state: &str, bus: &mut dyn Bus) {
        if prev.is_none() {
            log::debug!("handlebar:lock-sensor baseline={lock_state}");
            self.record_journal_fmt(|| format!("handlebar:lock-sensor baseline={lock_state}"));
            return;
        }
        if lock_state != "unlocked" || prev == Some("unlocked") {
            return;
        }
        if !self.handlebar_trigger_enabled {
            return;
        }
        log::info!("handlebar:lock-sensor locked→unlocked");
        self.record_journal("handlebar:lock-sensor locked→unlocked");
        self.send_event(
            Event::InputTrigger {
                source: TriggerSource::HandlebarLock,
            },
            bus,
        );
    }

    /// A held off-place excursion past the dwell window is a trigger; the timer
    /// restarts on each edge so chattering cannot accumulate a full dwell.
    fn on_handlebar_position(&mut self, prev: Option<&str>, position: &str) {
        if prev.is_none() {
            log::debug!("handlebar:position baseline={position}");
            self.record_journal_fmt(|| format!("handlebar:position baseline={position}"));
            return;
        }
        if position != "off-place" {
            if self.timers.deadline(Timer::HandlebarDwell).is_some() {
                self.timers.stop(Timer::HandlebarDwell);
                log::info!("handlebar:position off-place returned within dwell");
                self.record_journal("handlebar:position off-place returned within dwell");
            }
            return;
        }
        if prev == Some("off-place") {
            return;
        }
        if !self.handlebar_trigger_enabled {
            return;
        }
        let at = self.now + self.cfg.handlebar_position_dwell_ms;
        self.timers.start(Timer::HandlebarDwell, at);
        log::info!("handlebar:position on-place→off-place, dwell armed");
        self.record_journal("handlebar:position on-place→off-place, dwell armed");
    }

    // ------------------------------------------------------------ commands

    /// Drain the `scooter:alarm` command queue non-blockingly.
    fn drain_commands(&mut self, bus: &mut dyn Bus) {
        if let Some(dirty) = bus.take_dirty_queues() {
            if !dirty.contains(Q_ALARM) {
                return;
            }
        }
        while let Ok(Some(payload)) = bus.queue_try_receive(Q_ALARM) {
            let text = String::from_utf8_lossy(&payload).into_owned();
            log::info!("alarm command received");
            self.record_journal_fmt(|| format!("command:{text}"));
            self.handle_command(&text, bus);
        }
    }

    fn handle_command(&mut self, cmd: &str, bus: &mut dyn Bus) {
        match cmd {
            "stop" => {
                self.alarm_stop(bus);
                self.send_event(Event::RuntimeStop, bus);
            }
            "disarm" => {
                self.alarm_stop(bus);
                self.send_event(Event::RuntimeDisarm, bus);
            }
            "disable" => {
                self.alarm_stop(bus);
                // Persist the intent; the settings watcher then turns it into
                // the mode change, so there is one path out of `enabled`.
                let _ = bus.state_push(
                    StateKey::Settings,
                    &[(S_ENABLED.to_string(), Val::Text("false".to_string()))],
                );
                log::info!("alarm disabled via command");
                self.record_journal("alarm disabled via command");
            }
            other => {
                if let Some(rest) = other.strip_prefix("start:") {
                    match rest.parse::<u64>() {
                        Ok(seconds) => {
                            self.alarm_start(seconds * 1_000, bus);
                        }
                        Err(_) => {
                            log::warn!("invalid alarm input rejected");
                            self.record_journal_fmt(|| format!("invalid alarm command {other:?}"));
                        }
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------ driver loop

    /// One non-blocking pass: watched-hash diff, command queue, event queue.
    pub fn pump(&mut self, bus: &mut dyn Bus) {
        self.read_watched(bus);
        self.drain_commands(bus);
        self.drain_events(bus);
    }

    /// Fire every timer due at or before `now`, in deadline order, advancing the
    /// service clock to each deadline as it fires.
    pub fn advance_to(&mut self, now: u64, bus: &mut dyn Bus) {
        loop {
            self.drain_events(bus);
            // Retry wake preparation before later FSM deadlines.
            self.retry_unverified_profile(bus);
            let Some(d) = self.next_deadline() else { break };
            if d > now {
                break;
            }
            self.now = self.now.max(d);
            self.fire_due(d, bus);
        }
        self.now = now;
        self.retry_unverified_profile(bus);
        self.drain_events(bus);
    }

    fn fire_due(&mut self, d: u64, bus: &mut dyn Bus) {
        let due = self.timers.due(d);
        for (_, t) in due {
            self.timers.stop(t);
            log::debug!("timer:{}", t.as_str());
            self.record_journal_fmt(|| format!("timer:{}", t.as_str()));
            let ev = Timers::event_of(t);
            self.handle_event(ev, bus);
        }
        if self.horn_tick_at == Some(d) {
            self.horn_tick_at = None;
            self.horn_tick(bus);
        }
        if self.blink_at == Some(d) {
            self.blink_at = None;
            self.blink_step(bus);
        }
    }

    fn send_event(&mut self, ev: Event, bus: &mut dyn Bus) {
        self.events.push(ev);
        self.drain_events(bus);
    }

    fn drain_events(&mut self, bus: &mut dyn Bus) {
        while let Some(ev) = self.events.pop() {
            self.handle_event(ev, bus);
        }
    }

    // ------------------------------------------------------------ the machine

    fn handle_event(&mut self, ev: Event, bus: &mut dyn Bus) {
        // Track the raw vehicle state so a transient non-stand-by state can be
        // told from the rider actually using the scooter.
        if let Event::VehicleStateChanged { state } = &ev {
            self.flags.last_vehicle_state = *state;
            if self.flags.runtime_disarmed && state.in_use() {
                self.flags.runtime_disarm_saw_in_use = true;
            }
        }

        if ev == Event::RuntimeDisarm && self.flags.alarm_enabled {
            self.flags.runtime_disarmed = true;
            self.flags.runtime_disarm_saw_in_use = self.flags.last_vehicle_state.in_use();
            self.timers.stop(Timer::PostAlarmCooldown);
            self.timers
                .start(Timer::RuntimeDisarm, self.now + RUNTIME_DISARM_MS);
            log::info!("runtime disarm started");
            self.record_journal("runtime disarm started");
        }

        if let Event::AlarmModeChanged { enabled: false } = &ev {
            clear_runtime_disarm(&mut self.flags);
            self.timers.stop(Timer::RuntimeDisarm);
        }

        if ev == Event::RuntimeDisarmTimer {
            if !self.flags.runtime_disarmed {
                return;
            }
            clear_runtime_disarm(&mut self.flags);
            if self.state != State::Disarmed
                || !self.flags.alarm_enabled
                || !self.flags.vehicle_standby
            {
                return;
            }
        }

        if let Event::HornSettingChanged { enabled } = &ev {
            self.set_horn_enabled(*enabled, bus);
            return;
        }
        if let Event::AlarmDurationChanged { seconds } = &ev {
            self.flags.alarm_duration = *seconds;
            return;
        }
        if let Event::HairTriggerSettingChanged { enabled } = &ev {
            self.flags.hair_trigger_enabled = *enabled;
            return;
        }
        if let Event::HairTriggerDurationChanged { seconds } = &ev {
            self.flags.hair_trigger_duration = *seconds;
            return;
        }
        if let Event::L1CooldownDurationChanged { seconds } = &ev {
            self.flags.l1_cooldown_duration = *seconds;
            return;
        }
        if let Event::MotionTriggerSettingChanged { enabled } = &ev {
            self.flags.motion_trigger_enabled = *enabled;
            return;
        }
        if ev == Event::HandlebarSettle {
            self.flags.handlebar_settled = true;
            return;
        }

        // The dwell elapsed with the handlebar still off-place: that is the
        // input trigger. The setting is a live kill switch, checked at fire.
        if ev == Event::HandlebarDwell {
            if self.handlebar_trigger_enabled {
                self.send_event(
                    Event::InputTrigger {
                        source: TriggerSource::HandlebarPosition,
                    },
                    bus,
                );
            }
            return;
        }

        if let Event::HibernationImminent { imminent } = &ev {
            let changed = self.flags.hibernation_imminent != *imminent;
            self.flags.hibernation_imminent = *imminent;
            if !imminent
                && self.suspend_hold_until.is_some()
                && bus
                    .set_remove(SET_POWER_INHIBITS, INHIBIT_ALARM_PROFILE)
                    .is_ok()
            {
                self.suspend_hold_until = None;
            }
            if *imminent && self.flags.runtime_disarmed {
                clear_runtime_disarm(&mut self.flags);
                self.timers.stop(Timer::RuntimeDisarm);
                if self.state != State::Disarmed
                    || !self.flags.alarm_enabled
                    || !self.flags.vehicle_standby
                {
                    return;
                }
                // else fall through: arming before suspend is the point.
            } else {
                if *imminent && self.state == State::Armed && changed {
                    self.confirm_hibernation_profile(bus);
                }
                return;
            }
        }

        if ev == Event::HibernateAfterWake {
            if self.state == State::Armed
                && self.flags.wake_from_hibernation
                && self.flags.vehicle_standby
            {
                self.flags.wake_from_hibernation = false;
                self.request_hibernate(bus);
            }
            return;
        }

        if ev == Event::PostAlarmCooldown {
            if self.state != State::Disarmed
                || !self.flags.alarm_enabled
                || !self.flags.vehicle_standby
                || self.flags.runtime_disarmed
            {
                return;
            }
            if self.flags.wake_from_hibernation {
                // Enter Armed first so motion hardware is ready for the next wake.
                self.flags.wake_from_hibernation = false;
                self.exit_state(State::Disarmed, bus);
                self.state = State::Armed;
                self.enter_state(State::Armed, bus);
                self.publish_status(bus);
                self.request_hibernate(bus);
                return;
            }
        }

        if ev == Event::Level1TriggerDelay {
            if self.state == State::TriggerLevel1Wait {
                self.trigger_level1_cue(bus);
            }
            return;
        }

        // Disabled motion must not alarm, but a hibernation wake still needs its
        // cooldown bookkeeping.
        if let Event::MotionInterrupt { kind } = &ev {
            if !self.flags.motion_trigger_enabled {
                if kind == "wake-hibernation" {
                    self.flags.wake_from_hibernation = true;
                }
                return;
            }
        }

        // Drop, rather than defer, stale edges from the vehicle's own lock cycle.
        if let Event::InputTrigger { source } = &ev {
            if source.is_handlebar() && !self.flags.handlebar_settled {
                log::info!("input trigger dropped (handlebar settling window)");
                self.record_journal("input trigger dropped (handlebar settling window)");
                return;
            }
        }

        let old = self.state;
        let new = transition(self.state, &ev, &mut self.flags);
        if new == old {
            return;
        }

        // `enter_state(TriggerLevel2)` immediately calls `alarm_start`, which
        // emits `Q_BLINKER = "both"`. Emitting `blink_hazards` right before it
        // only double-queues `"both"` and races the blinker fade.
        if old == State::TriggerLevel1 && new == State::TriggerLevel2 && is_tamper(&ev) {
            log::info!("tampering during L1, escalating to L2 hazards");
            self.record_journal("tampering during L1, escalating to L2 hazards");
        }

        self.exit_state(old, bus);
        self.state = new;
        log::info!("state {}→{} ({})", old.as_str(), new.as_str(), ev.name());
        self.record_journal_fmt(|| {
            format!("state {}→{} ({})", old.as_str(), new.as_str(), ev.name())
        });
        self.enter_state(new, bus);

        // Publish provenance before status so observers see a matching source.
        if let Some(src) = trigger_source(&ev) {
            self.publish_trigger(src, bus);
        }
        self.publish_status(bus);
    }

    fn enter_state(&mut self, state: State, bus: &mut dyn Bus) {
        if state.holds_inhibitor() {
            if !self.inhibitor_held {
                self.inhibit_acquire(state.as_str(), bus);
            }
        } else {
            self.inhibit_release(bus);
        }
        match state {
            State::WaitingEnabled => {
                self.flags.level2_cycles = 0;
                self.flags.wake_from_hibernation = false;
            }
            State::Disarmed => {
                self.flags.level2_cycles = 0;
                if self.flags.vehicle_standby
                    && self.flags.alarm_enabled
                    && !self.flags.runtime_disarmed
                {
                    self.timers
                        .start(Timer::PostAlarmCooldown, self.now + POST_ALARM_COOLDOWN_MS);
                } else if self.flags.last_vehicle_state.in_use() {
                    self.flags.wake_from_hibernation = false;
                }
            }
            State::DelayArmed => {
                self.timers
                    .start(Timer::DelayArmed, self.now + self.cfg.delay_armed_ms);
                self.flags.level2_cycles = 0;
            }
            State::Armed => {
                self.flags.handlebar_settled = false;
                self.timers
                    .start(Timer::HandlebarSettle, self.now + HANDLEBAR_SETTLE_MS);
                if self.flags.hibernation_imminent {
                    self.confirm_hibernation_profile(bus);
                }
                if self.flags.wake_from_hibernation && self.flags.vehicle_standby {
                    self.timers.start(
                        Timer::HibernateAfterWake,
                        self.now + HIBERNATE_AFTER_WAKE_MS,
                    );
                }
            }
            State::TriggerLevel1Wait => {
                self.timers.start(
                    Timer::Level1TriggerDelay,
                    self.now + LEVEL1_TRIGGER_DELAY_MS,
                );
                self.timers.start(
                    Timer::Level1Cooldown,
                    self.now + self.flags.l1_cooldown_duration * 1_000,
                );
            }
            State::TriggerLevel1 => {
                self.timers
                    .start(Timer::Level1Check, self.now + self.cfg.level1_check_ms);
            }
            State::TriggerLevel2 => {
                self.alarm_start(self.flags.alarm_duration * 1_000, bus);
                self.timers
                    .start(Timer::Level2Check, self.now + self.cfg.level2_check_ms);
            }
            State::WaitingMovement => {
                self.alarm_start(self.flags.alarm_duration * 1_000, bus);
                self.timers
                    .start(Timer::Level2Check, self.now + self.cfg.level2_check_ms);
            }
            State::SeatboxAccess | State::Init => {}
        }
    }

    fn exit_state(&mut self, state: State, bus: &mut dyn Bus) {
        match state {
            State::Disarmed => self.timers.stop(Timer::PostAlarmCooldown),
            State::DelayArmed => self.timers.stop(Timer::DelayArmed),
            State::Armed => self.timers.stop(Timer::HibernateAfterWake),
            State::TriggerLevel1Wait => {
                self.timers.stop(Timer::Level1TriggerDelay);
                self.timers.stop(Timer::Level1Cooldown);
                self.alarm_stop(bus);
            }
            State::TriggerLevel1 => self.timers.stop(Timer::Level1Check),
            State::TriggerLevel2 => {
                self.timers.stop(Timer::Level2Check);
                self.alarm_stop(bus);
            }
            State::WaitingMovement => {
                self.timers.stop(Timer::Level2Check);
                self.alarm_stop(bus);
            }
            State::SeatboxAccess | State::Init | State::WaitingEnabled => {}
        }
    }

    /// Start the hair-trigger short alarm (which already engages hazards), or
    /// blink hazards when hair-trigger is inactive or suppressed on a
    /// hibernation-wake edge.
    fn trigger_level1_cue(&mut self, bus: &mut dyn Bus) {
        if self.flags.wake_from_hibernation {
            self.blink_hazards(bus);
            log::info!("hair trigger skipped on hibernation-wake edge");
            self.record_journal("hair trigger skipped on hibernation-wake edge");
        } else if self.flags.hair_trigger_enabled {
            self.alarm_start(self.flags.hair_trigger_duration * 1_000, bus);
        } else {
            self.blink_hazards(bus);
        }
    }

    /// The synchronous suspend-gating handshake.
    fn confirm_hibernation_profile(&mut self, bus: &mut dyn Bus) {
        // The chip may take longer than PM's final ACK margin. Establish the
        // hold before waiting for the RPC, not just after a failed response.
        self.hold_unverified_profile(bus);
        log::debug!("rpc:motion.prepare-hibernation");
        self.record_journal("rpc:motion.prepare-hibernation");
        let req = format!("{{\"profile\":\"{PROFILE_ARMED_HIBERNATION}\"}}");
        let ok = match bus.rpc_call(
            RPC_PREPARE_HIBERNATION,
            req.as_bytes(),
            RPC_PREPARE_HIBERNATION_DEADLINE_MS,
        ) {
            Ok(reply) => wake_profile_confirmed(&reply),
            Err(e) => {
                log::warn!("alarm operation failed: rpc prepare-hibernation failed");
                self.record_journal_fmt(|| format!("rpc prepare-hibernation failed: {e}"));
                false
            }
        };
        if ok {
            log::info!("motion-service confirmed armed-hibernation profile");
            self.record_journal("motion-service confirmed armed-hibernation profile");
            if self.suspend_hold_until.is_some() {
                if bus
                    .set_remove(SET_POWER_INHIBITS, INHIBIT_ALARM_PROFILE)
                    .is_ok()
                {
                    self.suspend_hold_until = None;
                } else {
                    self.suspend_hold_until = Some(self.now + PREPARE_HIBERNATION_RETRY_MS);
                }
            }
        } else {
            self.hold_unverified_profile(bus);
        }
    }

    fn request_hibernate(&mut self, bus: &mut dyn Bus) {
        let _ = bus.queue_send(Q_POWER, b"hibernate-manual");
        log::info!("queue:scooter:power=hibernate-manual");
        self.record_journal("queue:scooter:power=hibernate-manual");
    }

    // -------------------------------------------------------------- publishing

    fn publish_status(&mut self, bus: &mut dyn Bus) {
        let status = self.state.status();
        let _ = bus.state_push(
            StateKey::Alarm,
            &[(F_STATUS.to_string(), Val::Text(status.to_string()))],
        );
        log::debug!("status:{status}");
        self.record_journal_fmt(|| format!("status:{status}"));
    }

    fn publish_trigger(&mut self, source: &str, bus: &mut dyn Bus) {
        let _ = bus.state_push(
            StateKey::Alarm,
            &[
                (F_TRIGGER_SOURCE.to_string(), Val::Text(source.to_string())),
                (F_TRIGGER_TIMESTAMP.to_string(), Val::Int(self.now as i64)),
            ],
        );
        log::info!("trigger:{source}");
        self.record_journal_fmt(|| format!("trigger:{source}"));
    }

    // -------------------------------------------------------------- inhibitor

    fn inhibit_acquire(&mut self, reason: &str, bus: &mut dyn Bus) {
        match bus.set_add(SET_POWER_INHIBITS, INHIBIT_ALARM) {
            Ok(_) => {
                self.inhibitor_held = true;
                log::info!("inhibit:held ({reason})");
                self.record_journal_fmt(|| format!("inhibit:held ({reason})"));
            }
            Err(e) => {
                log::warn!("alarm operation failed: inhibit acquire failed");
                self.record_journal_fmt(|| format!("inhibit acquire failed: {e}"));
            }
        }
    }

    fn inhibit_release(&mut self, bus: &mut dyn Bus) {
        if !self.inhibitor_held {
            return;
        }
        match bus.set_remove(SET_POWER_INHIBITS, INHIBIT_ALARM) {
            Ok(_) => {
                self.inhibitor_held = false;
                log::info!("inhibit:released");
                self.record_journal("inhibit:released");
            }
            Err(e) => {
                log::warn!("alarm operation failed: inhibit release failed");
                self.record_journal_fmt(|| format!("inhibit release failed: {e}"));
            }
        }
    }

    /// Hold until the chip actually confirms preparation, and retry later.
    fn hold_unverified_profile(&mut self, bus: &mut dyn Bus) {
        self.suspend_hold_until = Some(self.now + PREPARE_HIBERNATION_RETRY_MS);
        if let Err(e) = bus.set_add(SET_POWER_INHIBITS, INHIBIT_ALARM_PROFILE) {
            log::warn!("alarm operation failed: inhibit acquire failed");
            self.record_journal_fmt(|| format!("inhibit acquire failed: {e}"));
        }
        log::debug!("inhibit:held (motion wake profile unverified)");
        self.record_journal("inhibit:held (motion wake profile unverified)");
    }

    fn retry_unverified_profile(&mut self, bus: &mut dyn Bus) {
        if hold_expired(self.suspend_hold_until, self.now) {
            if !self.flags.hibernation_imminent || !self.flags.alarm_enabled {
                if bus
                    .set_remove(SET_POWER_INHIBITS, INHIBIT_ALARM_PROFILE)
                    .is_ok()
                {
                    self.suspend_hold_until = None;
                } else {
                    self.suspend_hold_until = Some(self.now + PREPARE_HIBERNATION_RETRY_MS);
                }
            } else {
                self.confirm_hibernation_profile(bus);
            }
        }
    }

    // -------------------------------------------------------------- the cues

    fn set_horn_enabled(&mut self, enabled: bool, bus: &mut dyn Bus) {
        self.horn_enabled = enabled;
        if !enabled {
            // Silence an energized horn immediately; its pattern stops issuing offs.
            let _ = bus.queue_send(Q_HORN, b"off");
        }
    }

    fn alarm_start(&mut self, duration_ms: u64, bus: &mut dyn Bus) {
        if self.alarm_active {
            self.alarm_stop(bus);
        }
        self.cancel_blink();
        let _ = bus.queue_send(Q_BLINKER, b"both");
        let _ = bus.state_push(
            StateKey::Alarm,
            &[(F_ALARM_ACTIVE.to_string(), Val::Text("true".to_string()))],
        );
        self.alarm_active = true;

        let cycles = duration_ms.saturating_sub(HORN_BUFFER_MS) / HORN_CYCLE_MS;
        let cycles = cycles.max(1);
        self.horn_ticks_left = (cycles * 2) as u32;
        self.horn_on_phase = false;
        self.horn_tick_at = Some(self.now + HORN_TICK_MS);
        log::info!("alarm:start {duration_ms}ms ({cycles} cycles)");
        self.record_journal_fmt(|| format!("alarm:start {duration_ms}ms ({cycles} cycles)"));
    }

    fn alarm_stop(&mut self, bus: &mut dyn Bus) {
        self.cancel_blink();
        if !self.alarm_active {
            return;
        }
        self.horn_tick_at = None;
        let _ = bus.queue_send(Q_HORN, b"off");
        let _ = bus.queue_send(Q_BLINKER, b"off");
        let _ = bus.state_push(
            StateKey::Alarm,
            &[(F_ALARM_ACTIVE.to_string(), Val::Text("false".to_string()))],
        );
        self.alarm_active = false;
        self.horn_ticks_left = 0;
        log::info!("alarm:stop");
        self.record_journal("alarm:stop");
    }

    /// Graceful stop on SIGTERM: silence the horn, stop the hazard cue, retract
    /// `alarm-active`, and release both inhibitor members. A stopped alarm must
    /// not leave the horn energized or the vehicle held awake.
    pub fn stop(&mut self, bus: &mut dyn Bus) {
        log::info!("service:stop");
        self.record_journal("service:stop");
        // The horn and hazard cues are queues the vehicle drains; a stopped
        // alarm is the last writer, so send the explicit off even when no
        // pattern is active (a crashed predecessor may have left one on).
        self.cancel_blink();
        self.timers.clear();
        self.horn_tick_at = None;
        self.horn_ticks_left = 0;
        self.horn_on_phase = false;
        let _ = bus.queue_send(Q_HORN, b"off");
        let _ = bus.queue_send(Q_BLINKER, b"off");
        if self.alarm_active {
            let _ = bus.state_push(
                StateKey::Alarm,
                &[(F_ALARM_ACTIVE.to_string(), Val::Text("false".to_string()))],
            );
            self.alarm_active = false;
        }
        self.inhibit_release(bus);
        if self.suspend_hold_until.take().is_some() {
            if let Err(e) = bus.set_remove(SET_POWER_INHIBITS, INHIBIT_ALARM_PROFILE) {
                log::warn!("alarm operation failed: inhibit release failed at stop");
                self.record_journal_fmt(|| format!("inhibit release failed at stop: {e}"));
            } else {
                log::info!("inhibit:released (wake-profile hold at stop)");
                self.record_journal("inhibit:released (wake-profile hold at stop)");
            }
        }
    }

    fn horn_tick(&mut self, bus: &mut dyn Bus) {
        if self.horn_enabled {
            let v: &[u8] = if self.horn_on_phase { b"off" } else { b"on" };
            let _ = bus.queue_send(Q_HORN, v);
        }
        self.horn_on_phase = !self.horn_on_phase;
        self.horn_ticks_left = self.horn_ticks_left.saturating_sub(1);
        if self.horn_ticks_left == 0 {
            self.alarm_stop(bus);
        } else {
            self.horn_tick_at = Some(self.now + HORN_TICK_MS);
        }
    }

    /// Asynchronous, latest-wins; never overlays an active alarm's hazards.
    fn blink_hazards(&mut self, bus: &mut dyn Bus) {
        if self.alarm_active {
            log::info!("blink hazards skipped: alarm already active");
            self.record_journal("blink hazards skipped: alarm already active");
            return;
        }
        self.cancel_blink();
        let _ = bus.queue_send(Q_BLINKER, BLINK_STEPS[0].0.as_bytes());
        self.blink_next = 1;
        if BLINK_STEPS.len() > 1 {
            self.blink_at = Some(self.now + BLINK_STEPS[1].1);
        }
    }

    fn blink_step(&mut self, bus: &mut dyn Bus) {
        if self.blink_next >= BLINK_STEPS.len() {
            return;
        }
        let (value, _delta) = BLINK_STEPS[self.blink_next];
        let _ = bus.queue_send(Q_BLINKER, value.as_bytes());
        self.blink_next += 1;
        if self.blink_next < BLINK_STEPS.len() {
            self.blink_at = Some(self.now + BLINK_STEPS[self.blink_next].1);
        }
    }

    fn cancel_blink(&mut self) {
        self.blink_at = None;
        self.blink_next = BLINK_STEPS.len();
    }
}

/// The `power-manager.state` strings that mean a low-power transition is
/// imminent.
pub fn is_hibernating_imminent(state: &str) -> bool {
    matches!(
        state,
        "hibernating-imminent"
            | "hibernating-manual-imminent"
            | "hibernating-timer-imminent"
            | "hibernating"
            | "hibernating-manual"
            | "hibernating-timer"
            | "hibernating-for"
            | "hibernating-for-imminent"
            | "suspending"
            | "suspending-imminent"
    )
}

fn wake_profile_confirmed(reply: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(reply).is_ok_and(|value| {
        value.get("programmed").and_then(|v| v.as_bool()) == Some(true)
            && value.get("profile").and_then(|v| v.as_str()) == Some(PROFILE_ARMED_HIBERNATION)
    })
}

/// Is the next wake-profile verification attempt due?
fn hold_expired(until: Option<u64>, now: u64) -> bool {
    until.is_some_and(|u| now >= u)
}

/// Remove crash-orphaned alarm inhibitors (`scootie-alarm`,
/// `scootie-alarm-motion`, and any typed variants) on startup before the FSM
/// acquires any new holds.
fn clear_stale_inhibitors(bus: &mut dyn Bus) {
    match bus.set_all(SET_POWER_INHIBITS) {
        Ok(members) => {
            for member in &members {
                let who = inhibitor_who(member);
                if who == INHIBIT_ALARM || who == INHIBIT_ALARM_PROFILE_WHO {
                    let _ = bus.set_remove(SET_POWER_INHIBITS, member);
                }
            }
        }
        Err(_) => {
            let _ = bus.set_remove(SET_POWER_INHIBITS, INHIBIT_ALARM);
            let _ = bus.set_remove(SET_POWER_INHIBITS, INHIBIT_ALARM_PROFILE);
            let _ = bus.set_remove(SET_POWER_INHIBITS, INHIBIT_ALARM_PROFILE_WHO);
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/service.rs"]
mod tests;
