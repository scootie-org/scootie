//! The power-management service: FSM driver, inhibitor gate, idle timer,
//! scheduled hibernation, and bus state publishing.
//!
//! Driven as a single explicit, clock-driven state machine:
//!
//! * [`Service::pump`] polls bus inputs (non-blocking, never sleeps);
//! * [`Service::advance_to`] fires timers, resolves pending power transitions,
//!   and drains the FSM event queue;
//! * the platform (`/sys/power/state`, `/sbin/{poweroff,reboot}`, governor,
//!   sysfs) is abstracted behind [`PmDevice`].

mod actions;
mod guards;
mod issue;
mod publish;
mod pump;

use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::path::PathBuf;

#[cfg(test)]
use scootie_bus::broker::Val;
#[cfg(test)]
use scootie_bus::client::Client;
use scootie_bus::field_text;
use scootie_bus::state_keys_capnp::StateKey;

use crate::bus::*;
use crate::clock::{ClockGuard, ClockSources};
use crate::cron::TimeZone;
use crate::device::PmDevice;
#[cfg(test)]
use crate::device::PowerCmd;
use crate::fsm::*;
use crate::hibernation::{Scheduler, Timer, FIRE_COOLDOWN_MS};
use crate::inhibitor::{self, Inhibitor};

#[cfg(test)]
use actions::prep_failure_reason;
use pump::{get_field, parse_bool, parse_charge, parse_nonneg, SETTINGS_KEYS};

/// Default idle hibernation timer (3 days, matching `pm.hibernation-timer` in
/// `settings.capnp`). Used as the fallback until settings are loaded.
pub const DEFAULT_HIBERNATION_TIMER_MS: u64 = 259_200_000;

/// Runtime configuration for the power-management service.
#[derive(Clone, Debug)]
pub struct ServiceConfig {
    pub pre_suspend_ms: u64,
    pub suspend_imminent_ms: u64,
    pub inhibitor_wait_ms: u64,
    pub default_state: String,
    pub rtc_wakeup_irq: String,
    pub last_ditch_boot_grace_ms: u64,
    pub remote_access_grace_ms: u64,
    pub wake_timer_max_seconds: u32,
    pub wake_timer_ack_timeout_ms: u64,
    pub hibernation_timer_ms: u64,
    /// The root the time-sync floor files are read under (`/` on the board).
    pub clock_root: PathBuf,
    /// Overrides the plausibility floor (epoch ms) for deterministic runs;
    /// `None` loads it from `clock_root` at `start`.
    pub clock_floor_ms: Option<i64>,
    /// Timezone used to interpret `pm.scheduled-hibernate-cron` (local time in production).
    pub cron_tz: TimeZone,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        ServiceConfig {
            pre_suspend_ms: 60_000,
            suspend_imminent_ms: 5_000,
            inhibitor_wait_ms: 15_000,
            default_state: T_SUSPEND.to_string(),
            rtc_wakeup_irq: RTC_WAKEUP_IRQ.to_string(),
            last_ditch_boot_grace_ms: 300_000,
            remote_access_grace_ms: 300_000,
            wake_timer_max_seconds: 604_800,
            wake_timer_ack_timeout_ms: 10_000,
            hibernation_timer_ms: DEFAULT_HIBERNATION_TIMER_MS,
            clock_root: PathBuf::from("/"),
            clock_floor_ms: None,
            cron_tz: TimeZone::Local,
        }
    }
}

/// Reason published when vehicle preparation times out.
const PREP_TIMEOUT_REASON: &str = "vehicle preparation timed out";
/// Reason published when the vehicle rejects hibernation preparation. Kept
/// distinct from the timeout string so the two failure causes stay observable.
const PREP_REJECTED_REASON: &str = "vehicle rejected hibernation preparation";

/// Active power-transition target, cached vehicle/battery states, modem
/// disable handshake, abort retry backoff, and explicit hibernate preparation.
struct TransitionState {
    target: String,
    vehicle: String,
    vehicle_standby: bool,
    battery0: String,
    battery1: String,
    modem_disabled: bool,
    modem_command_pending: Option<bool>,
    modem_wait_timed_out: bool,
    wakeup_seq: u64,
    abort_retry_at: Option<u64>,
    abort_retry_count: u32,
    hibernate_request_id: String,
    /// Preparation timeout includes the bounded steering-position window when a
    /// parked `prepare-hibernate:<id>` push succeeded; `None` otherwise.
    prep_deadline_ms: Option<u64>,
    request_seq: u64,
    pending_governor: Option<String>,
    pending_disarm: bool,
    rtc_wakealarm_armed: bool,
}

impl TransitionState {
    fn new(default_target: String) -> Self {
        Self {
            target: default_target,
            vehicle: String::new(),
            vehicle_standby: false,
            battery0: String::new(),
            battery1: String::new(),
            modem_disabled: false,
            modem_command_pending: None,
            modem_wait_timed_out: false,
            wakeup_seq: 0,
            abort_retry_at: None,
            abort_retry_count: 0,
            hibernate_request_id: String::new(),
            prep_deadline_ms: None,
            request_seq: 0,
            pending_governor: None,
            pending_disarm: false,
            rtc_wakealarm_armed: false,
        }
    }
}

/// Main/CB/Aux battery telemetry and automatic last-ditch hibernation guard.
struct BatteryGuardState {
    b0_present: bool,
    b1_present: bool,
    b0_charge: i32,
    b1_charge: i32,
    cb_present: bool,
    cb_charge: i32,
    aux_low_latched: bool,
    last_ditch_enabled: bool,
    last_ditch_grace_until: u64,
    /// Re-check the last-ditch trigger once the boot grace expires. Input
    /// changes call `send_last_ditch_check` themselves, but a condition that
    /// became true *inside* the grace (or a boot with no telemetry at all) has
    /// no later event to wake it, so a dedicated recheck timer handles it.
    last_ditch_recheck_at: Option<u64>,
    automatic_last_ditch: bool,
    last_ditch_fallback: String,
}

impl Default for BatteryGuardState {
    fn default() -> Self {
        Self {
            b0_present: true,
            b1_present: true,
            b0_charge: -1,
            b1_charge: -1,
            cb_present: true,
            cb_charge: -1,
            aux_low_latched: false,
            last_ditch_enabled: true,
            last_ditch_grace_until: 0,
            last_ditch_recheck_at: None,
            automatic_last_ditch: false,
            last_ditch_fallback: String::new(),
        }
    }
}

/// nRF wake-timer request, ACK tracking, and runtime setting overrides.
#[derive(Default)]
struct WakeTimerState {
    hibernate_for_wake_seconds: u32,
    max_override: u32,
    ack_timeout_override_ms: u64,
    ack_seconds: Option<u32>,
    ack_armed_flag: bool,
    armed: bool,
    awaiting: bool,
    deadline: u64,
}

impl WakeTimerState {
    fn ack_valid(&self) -> bool {
        if let Some(n) = self.ack_seconds {
            return n > 0 && n == self.hibernate_for_wake_seconds;
        }
        self.ack_armed_flag
    }
}

/// Bluetooth/nRF quiesce handshake; exclusive with the wake-timer wait.
#[derive(Default)]
struct QuiesceState {
    awaiting: bool,
    acked: bool,
    deadline: u64,
    margin_until: Option<u64>,
    expected: String,
}

impl QuiesceState {
    fn clear(&mut self) {
        self.awaiting = false;
        self.margin_until = None;
        self.expected.clear();
    }
}

/// Time-sync evidence, NTP poll cache, plausibility floor, and boottime guard.
/// The guard starts unmarked (invalid) until the first accepted time-sync evidence.
struct ClockSyncState {
    guard: ClockGuard,
    sources: ClockSources,
    floor: Option<i64>,
    time_synced: bool,
    last_synced_at: String,
    ntp_ok: bool,
    ntp_probed_at: Option<u64>,
}

impl ClockSyncState {
    fn new(sources: ClockSources) -> Self {
        Self {
            guard: ClockGuard::new(),
            sources,
            floor: None,
            time_synced: false,
            last_synced_at: String::new(),
            ntp_ok: false,
            ntp_probed_at: None,
        }
    }
}

/// Online-suspend gate (`pm.suspend-when-online`) and remote-access grace window.
struct RemoteAccessState {
    suspend_when_online: bool,
    providers: Vec<(String, String)>,
    grace_until: u64,
    grace_recheck_at: Option<u64>,
}

impl Default for RemoteAccessState {
    fn default() -> Self {
        Self {
            suspend_when_online: true,
            providers: Vec::new(),
            grace_until: 0,
            grace_recheck_at: None,
        }
    }
}

impl RemoteAccessState {
    fn is_connected(&self) -> bool {
        self.providers
            .iter()
            .any(|(k, v)| k != "status" && v == "connected")
    }
}

pub struct Service {
    cfg: ServiceConfig,

    now_ms: u64,
    wall_ms: i64,

    // FSM
    state: StateId,
    queue: VecDeque<Event>,
    timeout: Option<(u64, EventId)>,

    inhibitors: Vec<Inhibitor>,
    inhibitor_members: Vec<String>,

    timer: Timer,
    sched: Scheduler,
    seen: BTreeMap<String, String>,
    last_mirror_gen: Option<u64>,

    transition: TransitionState,
    battery_guard: BatteryGuardState,
    wake_timer: WakeTimerState,
    quiesce: QuiesceState,
    clock_sync: ClockSyncState,
    remote_access: RemoteAccessState,

    published_state: Option<String>,
    published_busy: Vec<String>,
    #[cfg(test)]
    journal: Vec<String>,
    /// Ordered record of every `power-manager:state` label actually published to
    /// the broker — the observable transition sequence a scenario asserts on.
    #[cfg(test)]
    published_states: Vec<String>,
}

impl Service {
    pub fn new(cfg: ServiceConfig) -> Service {
        let timer = Timer::new(cfg.hibernation_timer_ms);
        let sched = Scheduler::new_in(cfg.wake_timer_max_seconds, cfg.cron_tz);
        let clock_sources = ClockSources::production(cfg.clock_root.clone());
        let target = cfg.default_state.clone();
        Service {
            cfg,
            now_ms: 0,
            wall_ms: 0,
            state: S_RUNNING,
            queue: VecDeque::new(),
            timeout: None,
            inhibitors: Vec::new(),
            inhibitor_members: Vec::new(),
            timer,
            sched,
            seen: BTreeMap::new(),
            last_mirror_gen: None,
            transition: TransitionState::new(target),
            battery_guard: BatteryGuardState::default(),
            wake_timer: WakeTimerState::default(),
            quiesce: QuiesceState::default(),
            clock_sync: ClockSyncState::new(clock_sources),
            remote_access: RemoteAccessState::default(),
            published_state: None,
            published_busy: Vec::new(),
            #[cfg(test)]
            journal: Vec::new(),
            #[cfg(test)]
            published_states: Vec::new(),
        }
    }

    // --------------------------------------------------------------- accessors

    pub fn state(&self) -> StateId {
        self.state
    }

    pub fn target(&self) -> &str {
        &self.transition.target
    }

    pub fn wakeup_seq(&self) -> u64 {
        self.transition.wakeup_seq
    }

    #[cfg(test)]
    pub fn journal(&self) -> &[String] {
        &self.journal
    }

    /// The ordered `power-manager:state` labels published to the broker.
    #[cfg(test)]
    pub fn published_states(&self) -> &[String] {
        &self.published_states
    }

    pub fn wall_ms(&self) -> i64 {
        self.wall_ms
    }

    pub fn set_wall(&mut self, ms: i64) {
        self.wall_ms = ms;
    }

    /// Apply a wall-clock step (e.g. GPS time sync) with monotonic time unchanged.
    pub fn jump_wall(&mut self, delta_ms: i64) {
        self.wall_ms += delta_ms;
    }

    /// Replace the time-sync probes (tests/harness); call before `start`.
    pub fn set_clock_sources(&mut self, sources: ClockSources) {
        self.clock_sync.sources = sources;
    }

    pub(super) fn log_debug(&mut self, what: impl Into<String>) {
        let what = what.into();
        log::debug!("{what}");
        #[cfg(test)]
        self.journal.push(what);
    }

    pub(super) fn log_info(&mut self, what: impl Into<String>) {
        let what = what.into();
        log::info!("{what}");
        #[cfg(test)]
        self.journal.push(what);
    }

    pub(super) fn log_warn(&mut self, what: impl Into<String>) {
        let what = what.into();
        log::warn!("{what}");
        #[cfg(test)]
        self.journal.push(what);
    }

    fn enqueue(&mut self, ev: Event) {
        self.queue.push_back(ev);
    }

    // ------------------------------------------------------------------- start

    /// Stop the service on SIGTERM/SIGINT: release the modem unless the system
    /// is actively powering off or rebooting.
    pub fn stop(&mut self, bus: &mut dyn Bus) {
        if self.state == S_ISSUING_LOW_POWER
            && matches!(
                self.transition.target.as_str(),
                T_HIBERNATE | T_HIBERNATE_MANUAL | T_HIBERNATE_TIMER | T_HIBERNATE_FOR | T_REBOOT
            )
        {
            return;
        }
        self.enable_modem(bus);
    }

    pub fn start(&mut self, bus: &mut dyn Bus, dev: &mut dyn PmDevice) -> Result<(), String> {
        self.battery_guard.last_ditch_grace_until = self.now_ms + self.cfg.last_ditch_boot_grace_ms;
        self.battery_guard.last_ditch_recheck_at =
            Some(self.battery_guard.last_ditch_grace_until + 1_000);
        self.remote_access.grace_until = self.now_ms + self.cfg.remote_access_grace_ms;
        self.remote_access.grace_recheck_at = Some(self.remote_access.grace_until);
        self.seed(bus);
        self.load_settings(bus);
        // Apply persisted `pm.default-state` immediately on boot.
        self.transition.target = self.cfg.default_state.clone();
        self.load_clock_floor();
        if let Some(irq) = dev.rtc_wakeup_irq() {
            log::info!("resolved {RTC_IRQ_NAME} wakeup IRQ={irq}");
            self.cfg.rtc_wakeup_irq = irq;
        }
        // Reconcile any stale `power-manager:busy-services` entries left by a
        // previous crashed instance against the live `power:inhibits` set.
        if let Ok(members) = bus.set_all(SET_POWER_INHIBITS) {
            let mut sorted = members.clone();
            sorted.sort();
            sorted.dedup();
            self.inhibitor_members = sorted;
            self.inhibitors = inhibitor::decode(&members);
            if !self.published_busy.is_empty() || !self.inhibitors.is_empty() {
                self.publish_inhibitors(bus);
            }
        }

        for tty in WAKEUP_SOURCES {
            if let Err(e) = dev.enable_wakeup(tty) {
                self.log_warn(format!("enable wakeup {tty} failed: {e}"));
            }
        }
        self.sched.start(self.wall_ms, self.now_ms);
        self.sched
            .set_vehicle_standby(self.transition.vehicle_standby);
        self.sched.set_max_seconds(self.wake_timer_max_seconds());
        if let Ok(true) = dev.take_marker(SCHEDULED_MARKER) {
            self.sched
                .suppress_for(FIRE_COOLDOWN_MS as u64, self.now_ms);
        }

        if self.transition.vehicle != VEHICLE_READY {
            self.timer.reset(true, self.now_ms);
        }

        // Clear any leftover preparation state from a previous PM session.
        self.publish(
            bus,
            StateKey::PowerManager,
            &[
                (F_HIBERNATE_REQUEST_ID, ""),
                (F_HIBERNATE_STATUS, "idle"),
                (F_HIBERNATE_ERROR, ""),
            ],
        );
        self.set_state("running", true, bus);
        if self.cfg.default_state != T_RUN {
            let v = self.transition.vehicle.clone();
            self.enqueue(Event::vehicle(v));
            self.drain(bus, dev);
        }
        Ok(())
    }

    fn seed(&mut self, bus: &mut dyn Bus) {
        if let Ok(h) = bus.state_get(StateKey::Vehicle) {
            if let Some(v) = field_text(&h, F_STATE) {
                self.transition.vehicle = v.clone();
                self.transition.vehicle_standby = v == VEHICLE_STANDBY;
                self.seen.insert("vehicle:state".into(), v);
            }
        }
        for (slot, key, prefix) in [
            (0u8, StateKey::Battery0, "battery0"),
            (1u8, StateKey::Battery1, "battery1"),
        ] {
            if let Ok(h) = bus.state_get(key) {
                if let Some(v) = field_text(&h, F_STATE) {
                    if slot == 0 {
                        self.transition.battery0 = v.clone();
                    } else {
                        self.transition.battery1 = v.clone();
                    }
                    self.seen.insert(format!("{prefix}:state"), v);
                }
                if let Some(v) = field_text(&h, F_PRESENT) {
                    let present = parse_bool(&v);
                    if slot == 0 {
                        self.battery_guard.b0_present = present;
                    } else {
                        self.battery_guard.b1_present = present;
                    }
                    self.seen.insert(format!("{prefix}:present"), v);
                }
                if let Some(v) = field_text(&h, F_POWER_CONFIRMED_OFF) {
                    self.seen.insert(format!("{prefix}:power-confirmed-off"), v);
                }
                if let Some(v) = field_text(&h, F_CHARGE) {
                    let charge = parse_charge(&v);
                    if slot == 0 {
                        self.battery_guard.b0_charge = charge;
                    } else {
                        self.battery_guard.b1_charge = charge;
                    }
                    self.seen.insert(format!("{prefix}:charge"), v);
                }
            }
        }
        if let Ok(h) = bus.state_get(StateKey::CbBattery) {
            if let Some(v) = field_text(&h, F_PRESENT) {
                self.battery_guard.cb_present = parse_bool(&v);
                self.seen.insert("cb:present".into(), v);
            }
            if let Some(v) = field_text(&h, F_CHARGE) {
                self.battery_guard.cb_charge = parse_charge(&v);
                self.seen.insert("cb:charge".into(), v);
            }
        }
        if let Some(v) = get_field(bus, StateKey::AuxBattery, F_VOLTAGE) {
            self.set_aux(parse_nonneg(&v));
            self.seen.insert("aux:voltage".into(), v);
        }
        if let Ok(h) = bus.state_get(StateKey::RemoteAccess) {
            self.remote_access.providers =
                h.iter().map(|(k, v)| (k.clone(), v.to_string())).collect();
        }
        if let Some(v) = get_field(bus, StateKey::PowerManager, F_WAKEUP_SEQ) {
            if let Ok(n) = v.trim().parse::<u64>() {
                self.transition.wakeup_seq = n;
            }
        }
        if let Ok(h) = bus.state_get(StateKey::PowerManagerBusy) {
            self.published_busy = h.keys().cloned().collect();
            self.published_busy.sort();
        }
    }

    fn load_settings(&mut self, bus: &mut dyn Bus) {
        let Ok(h) = bus.state_get(StateKey::Settings) else {
            return;
        };
        for k in SETTINGS_KEYS {
            if let Some(v) = h.get(*k).map(|v| v.to_string()) {
                self.seen.insert(format!("settings:{k}"), v.clone());
                self.apply_setting(k, &v, None, false);
            }
        }
    }

    // ----------------------------------------------------------------- advance

    /// Earliest armed deadline the bin must wake for (idle-loop). Settings,
    /// inhibitors and the `remote-access` snapshot are polled by the bin's
    /// idle cap; scheduled hibernation fires minutes away are cap-bounded.
    pub fn next_deadline(&self) -> Option<u64> {
        let sched_due = (self.wall_ms > 0)
            .then(|| self.sched.next_fire_wall_ms())
            .flatten()
            .and_then(|fire_wall_ms| u64::try_from(fire_wall_ms.checked_sub(self.wall_ms)?).ok())
            .map(|rem_ms| self.now_ms.saturating_add(rem_ms));
        [
            self.timeout.map(|(due, _)| due),
            self.timer.due(),
            sched_due,
            self.battery_guard.last_ditch_recheck_at,
            (!self.remote_access.suspend_when_online)
                .then_some(self.remote_access.grace_recheck_at)
                .flatten(),
            self.transition.abort_retry_at,
            self.transition.prep_deadline_ms,
            self.wake_timer.awaiting.then_some(self.wake_timer.deadline),
            self.quiesce
                .awaiting
                .then_some(self.quiesce.margin_until.unwrap_or(self.quiesce.deadline)),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub fn advance_to(&mut self, now_ms: u64, bus: &mut dyn Bus, dev: &mut dyn PmDevice) {
        let delta = now_ms.saturating_sub(self.now_ms);
        let wall_ms = self.wall_ms + delta as i64;
        self.advance_to_at(now_ms, wall_ms, bus, dev);
    }

    /// Advance with an explicit `CLOCK_REALTIME` wall reading (used by the
    /// shipped binary driven by `CLOCK_BOOTTIME` so suspend duration is never
    /// double-added onto `wall_ms`).
    pub fn advance_to_wall(
        &mut self,
        now_ms: u64,
        wall_ms: i64,
        bus: &mut dyn Bus,
        dev: &mut dyn PmDevice,
    ) {
        self.advance_to_at(now_ms, wall_ms, bus, dev);
    }

    fn advance_to_at(
        &mut self,
        now_ms: u64,
        wall_ms: i64,
        bus: &mut dyn Bus,
        dev: &mut dyn PmDevice,
    ) {
        self.now_ms = now_ms;
        self.wall_ms = wall_ms;
        // The boottime clock guard gates every scheduled fire: a wall clock
        // that lags CLOCK_BOOTTIME (a resume on which time froze) or an
        // unreadable probe suppresses dispatch. Unmarked means invalid.
        let boot = self.clock_sync.sources.boot_elapsed_ms();
        let valid = boot
            .map(|boot_ms| self.clock_sync.guard.valid(self.wall_ms, boot_ms))
            .unwrap_or(false);
        self.sched.set_clock_valid(valid);

        if self.transition.pending_disarm {
            self.transition.pending_disarm = false;
            self.publish(bus, StateKey::PowerManager, &[(F_WAKE_TIMER_SECONDS, "0")]);
        }
        if let Some(gov) = self.transition.pending_governor.take() {
            if dev.set_governor(&gov).is_ok() {
                self.publish(bus, StateKey::System, &[(F_CPU_GOVERNOR, &gov)]);
                self.log_info(format!("governor:{gov}"));
            }
        }

        if self.timer.poll(now_ms) {
            self.enqueue(Event::power(
                EV_HIBERNATION_TIMER_EXPIRED,
                T_HIBERNATE_TIMER,
                false,
                0,
            ));
        }
        if let Some(secs) = self.sched.tick(self.wall_ms, self.now_ms) {
            self.dispatch_scheduled_hibernate(secs, dev);
        }
        if let Some((due, ev)) = self.timeout {
            if now_ms >= due {
                self.timeout = None;
                self.enqueue(Event::new(ev));
            }
        }
        // Re-check the last-ditch condition once the boot grace expires,
        // refreshing live battery/voltage inputs first.
        if self
            .battery_guard
            .last_ditch_recheck_at
            .map(|due| now_ms >= due)
            == Some(true)
        {
            self.battery_guard.last_ditch_recheck_at = None;
            self.refresh_last_ditch(bus);
            self.send_last_ditch_check();
        }
        if self.remote_access.grace_recheck_at.map(|due| now_ms >= due) == Some(true) {
            self.remote_access.grace_recheck_at = None;
            if !self.remote_access.suspend_when_online && self.state == S_RUNNING {
                self.enqueue(Event::new(EV_REEVALUATE));
            }
        }
        if self.transition.abort_retry_at.map(|due| now_ms >= due) == Some(true) {
            self.transition.abort_retry_at = None;
            if self.state == S_RUNNING && self.transition.target != T_RUN {
                self.enqueue(Event::new(EV_REEVALUATE));
            }
        }
        // A parked explicit request whose vehicle never reached stand-by fails
        // as a preparation timeout.
        if self.transition.prep_deadline_ms.map(|due| now_ms >= due) == Some(true) {
            self.transition.prep_deadline_ms = None;
            self.enqueue(Event::with(
                EV_HIBERNATE_PREPARATION_FAILED,
                Payload::HibernatePrep {
                    request_id: self.transition.hibernate_request_id.clone(),
                    error: PREP_TIMEOUT_REASON.to_string(),
                },
            ));
        }

        self.drain(bus, dev);
        self.resolve_pending_issue(bus, dev);
        self.drain(bus, dev);
    }

    fn drain(&mut self, bus: &mut dyn Bus, dev: &mut dyn PmDevice) {
        let mut budget = 512usize;
        while let Some(ev) = self.queue.pop_front() {
            if budget == 0 {
                self.log_warn("event queue budget exhausted");
                break;
            }
            budget -= 1;
            self.step(ev, bus, dev);
        }
    }

    fn step(&mut self, ev: Event, bus: &mut dyn Bus, dev: &mut dyn PmDevice) {
        let found = TRANSITIONS
            .iter()
            .find(|t| {
                t.from == self.state
                    && t.event == ev.id
                    && t.guards.iter().all(|g| self.guard(*g, &ev, bus))
            })
            .copied();
        let Some(tr) = found else {
            self.log_debug(format!("no transition {}/{}", self.state, ev.id));
            return;
        };
        if on_exit(self.state) {
            self.transition.modem_wait_timed_out = false;
        }
        log::info!(
            "power transition {} -> {} event={} target={}",
            self.state,
            tr.to,
            ev.id,
            self.transition.target
        );
        self.action(tr.action, &ev, bus);
        self.state = tr.to;
        self.arm_timeout(tr.to);
        self.enter(tr.to, bus, dev);
        self.notify_state(tr.to, bus);
    }

    fn arm_timeout(&mut self, state: StateId) {
        let def = state_def(state);
        let Some(ev) = def.timeout_event else {
            self.timeout = None;
            return;
        };
        let dur = match def.timeout_kind {
            TimeoutKind::None => {
                self.timeout = None;
                return;
            }
            TimeoutKind::PreSuspend => self.cfg.pre_suspend_ms,
            TimeoutKind::SuspendImminent => self.cfg.suspend_imminent_ms,
            TimeoutKind::InhibitorWait => self.cfg.inhibitor_wait_ms,
        };
        self.timeout = Some((self.now_ms + dur, ev));
    }
}

#[cfg(test)]
#[path = "../../tests/unit/service.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/unit/service_power_boundary_tests.rs"]
mod power_boundary_tests;
