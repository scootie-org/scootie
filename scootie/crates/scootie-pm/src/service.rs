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

use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::path::PathBuf;

use scootie_bus::broker::Val;
#[cfg(test)]
use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;

use crate::bus::*;
use crate::clock::{self, ClockGuard, ClockSources};
use crate::device::{PmDevice, PowerCmd};
use crate::fsm::*;
use crate::hibernation::{Scheduler, Timer, FIRE_COOLDOWN_MS};
use crate::inhibitor::{self, Inhibitor};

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
        }
    }
}

/// How long PM waits for `scootie-bluetooth` to confirm the nRF was told to
/// quiesce.
const QUIESCE_TIMEOUT_MS: u64 = 3_000;
/// Short settle time after quiesce confirmation before issuing suspend.
const QUIESCE_MARGIN_MS: u64 = 200;
/// Base retry backoff after a transient low-power abort (`-EBUSY`, quiesce
/// timeout, wake profile failure) so autosuspend retries while parked without
/// hot-looping `/sys/power/state`.
const ABORT_RETRY_BASE_MS: u64 = 10_000;
const ABORT_RETRY_MAX_MS: u64 = 300_000;
/// How long a parked vehicle may take to reach stand-by for an explicit
/// hibernate request.
// Vehicle can retain ECU power through its 60 s steering-position window.
// Include the normal 5 s shutdown dwell and 5 s scheduling/transport margin.
const HIBERNATE_PREP_TIMEOUT_MS: u64 = 70_000;
/// Reason published when vehicle preparation times out.
const PREP_TIMEOUT_REASON: &str = "vehicle preparation timed out";
/// Reason published when the vehicle rejects hibernation preparation. Kept
/// distinct from the timeout string so the two failure causes stay observable.
const PREP_REJECTED_REASON: &str = "vehicle rejected hibernation preparation";

/// Minimum interval between `chronyc tracking` NTP polls.
const NTP_POLL_INTERVAL_MS: u64 = 30_000;

const LAST_DITCH_CBB_THRESHOLD: i32 = 50;
const LAST_DITCH_AUX_ENTER_MV: i32 = 11_500;
const LAST_DITCH_AUX_EXIT_MV: i32 = 11_700;

const SETTINGS_KEYS: &[&str] = &[
    S_HIBERNATION_TIMER,
    S_DEFAULT_STATE,
    S_SUSPEND_WHEN_ONLINE,
    S_LAST_DITCH_ENABLED,
    S_WAKE_TIMER_MAX_SECONDS,
    S_WAKE_TIMER_ACK_TIMEOUT,
    S_SCHEDULED_ENABLED,
    S_SCHEDULED_CRON,
    S_SCHEDULED_DURATION,
];

pub struct Service {
    cfg: ServiceConfig,

    now_ms: u64,
    wall_ms: i64,

    // FSM
    state: StateId,
    queue: VecDeque<Event>,
    timeout: Option<(u64, EventId)>,

    // FSM data
    target: String,
    vehicle: String,
    battery0: String,
    battery1: String,
    modem_disabled: bool,
    modem_command_pending: Option<bool>,
    modem_wait_timed_out: bool,
    wakeup_seq: u64,
    abort_retry_at: Option<u64>,
    abort_retry_count: u32,
    hibernate_for_wake_seconds: u32,
    automatic_last_ditch: bool,
    last_ditch_fallback: String,
    hibernate_request_id: String,
    /// Preparation timeout includes the bounded steering-position window when a
    /// parked `prepare-hibernate:<id>` push succeeded; `None` otherwise.
    prep_deadline_ms: Option<u64>,
    request_seq: u64,

    inhibitors: Vec<Inhibitor>,
    inhibitor_members: Vec<String>,

    timer: Timer,
    sched: Scheduler,

    // Time-sync evidence and the boottime clock guard. The guard starts
    // unmarked (invalid) until the first accepted time-sync evidence.
    clock: ClockGuard,
    clock_sources: ClockSources,
    clock_floor: Option<i64>,
    time_synced: bool,
    ntp_ok: bool,
    ntp_probed_at: Option<u64>,

    seen: BTreeMap<String, String>,
    suspend_when_online: bool,
    wake_timer_max_override: u32,
    wake_timer_ack_timeout_override_ms: u64,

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
    vehicle_standby: bool,

    ack_seconds: Option<u32>,
    ack_armed_flag: bool,
    wake_timer_armed: bool,
    awaiting_wake_timer: bool,
    wake_timer_deadline: u64,

    // Bluetooth/nRF quiesce handshake; exclusive with the wake-timer wait above.
    awaiting_quiesce: bool,
    quiesce_acked: bool,
    quiesce_deadline: u64,
    quiesce_margin_until: Option<u64>,
    quiesce_expected: String,
    rtc_wakealarm_armed: bool,

    pending_governor: Option<String>,
    pending_disarm: bool,
    remote_providers: Vec<(String, String)>,
    remote_grace_until: u64,
    remote_grace_recheck_at: Option<u64>,

    published_state: Option<String>,
    published_busy: Vec<String>,
    #[cfg(test)]
    journal: Vec<String>,
    /// Ordered record of every `power-manager:state` label actually published to
    /// the broker — the observable transition sequence a scenario asserts on.
    #[cfg(test)]
    published_states: Vec<String>,
}

fn get_field(bus: &mut dyn Bus, key: StateKey, f: &str) -> Option<String> {
    bus.state_get(key)
        .ok()
        .and_then(|h| h.get(f).map(|v| v.to_string()))
}

fn parse_bool(v: &str) -> bool {
    matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes")
}

fn parse_charge(v: &str) -> i32 {
    match v.trim().parse::<i32>() {
        Ok(n) => n.clamp(0, 100),
        Err(_) => -1,
    }
}

fn parse_nonneg(v: &str) -> i32 {
    match v.trim().parse::<i32>() {
        Ok(n) if n >= 0 => n,
        _ => -1,
    }
}

/// Parse a duration setting. The schema kinds for `pm.wake-timer-ack-timeout`
/// and `pm.scheduled-hibernate-duration` are `integer`, so a bare integer is
/// **seconds** (matching `pm.hibernation-timer`); a unit suffix (`10s`, `8h`)
/// is also accepted, and `ms` is milliseconds.
fn parse_duration_ms(v: &str) -> Option<i64> {
    let s = v.trim();
    if let Some(rest) = s.strip_suffix("ms") {
        return rest.trim().parse::<i64>().ok();
    }
    if let Some(rest) = s.strip_suffix('s') {
        return rest.trim().parse::<i64>().ok().map(|n| n * 1000);
    }
    if let Some(rest) = s.strip_suffix('m') {
        return rest.trim().parse::<i64>().ok().map(|n| n * 60_000);
    }
    if let Some(rest) = s.strip_suffix('h') {
        return rest.trim().parse::<i64>().ok().map(|n| n * 3_600_000);
    }
    s.parse::<i64>().ok().map(|n| n * 1000)
}

fn is_valid_default_state(s: &str) -> bool {
    matches!(
        s,
        "run" | "suspend" | "hibernate" | "hibernate-manual" | "hibernate-timer" | "reboot"
    )
}

fn is_hibernate_target(target: &str) -> bool {
    matches!(
        target,
        T_HIBERNATE | T_HIBERNATE_MANUAL | T_HIBERNATE_TIMER | T_HIBERNATE_FOR
    )
}

/// The reason published for a failed preparation: the payload carries the
/// producer's string verbatim, and the 70 s timeout and the vehicle rejection
/// are distinct strings. An empty payload falls back to the default rejection
/// reason rather than publishing nothing.
fn prep_failure_reason(error: &str) -> &str {
    if error.is_empty() {
        PREP_REJECTED_REASON
    } else {
        error
    }
}

impl Service {
    pub fn new(cfg: ServiceConfig) -> Service {
        let timer = Timer::new(cfg.hibernation_timer_ms);
        let sched = Scheduler::new(cfg.wake_timer_max_seconds);
        let clock_sources = ClockSources::production(cfg.clock_root.clone());
        let target = cfg.default_state.clone();
        Service {
            cfg,
            now_ms: 0,
            wall_ms: 0,
            state: S_RUNNING,
            queue: VecDeque::new(),
            timeout: None,
            target,
            vehicle: String::new(),
            battery0: String::new(),
            battery1: String::new(),
            modem_disabled: false,
            modem_command_pending: None,
            modem_wait_timed_out: false,
            wakeup_seq: 0,
            abort_retry_at: None,
            abort_retry_count: 0,
            hibernate_for_wake_seconds: 0,
            automatic_last_ditch: false,
            last_ditch_fallback: String::new(),
            hibernate_request_id: String::new(),
            prep_deadline_ms: None,
            request_seq: 0,
            inhibitors: Vec::new(),
            inhibitor_members: Vec::new(),
            timer,
            sched,
            clock: ClockGuard::new(),
            clock_sources,
            clock_floor: None,
            time_synced: false,
            ntp_ok: false,
            ntp_probed_at: None,
            seen: BTreeMap::new(),
            suspend_when_online: true,
            wake_timer_max_override: 0,
            wake_timer_ack_timeout_override_ms: 0,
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
            vehicle_standby: false,
            ack_seconds: None,
            ack_armed_flag: false,
            wake_timer_armed: false,
            awaiting_wake_timer: false,
            wake_timer_deadline: 0,
            awaiting_quiesce: false,
            quiesce_acked: false,
            quiesce_deadline: 0,
            quiesce_margin_until: None,
            quiesce_expected: String::new(),
            rtc_wakealarm_armed: false,
            pending_governor: None,
            pending_disarm: false,
            remote_providers: Vec::new(),
            remote_grace_until: 0,
            remote_grace_recheck_at: None,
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
        &self.target
    }

    pub fn wakeup_seq(&self) -> u64 {
        self.wakeup_seq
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
        self.clock_sources = sources;
    }

    fn log(&mut self, what: impl Into<String>) {
        let what = what.into();
        if what.starts_with("no transition ") {
            log::debug!("{what}");
        } else if what.contains("failed")
            || what.contains("rejected")
            || what.contains("abort")
            || what.contains("Aborting")
            || what.contains("timeout")
            || what.contains("budget exhausted")
        {
            log::warn!("{what}");
        } else {
            log::info!("{what}");
        }
        #[cfg(test)]
        self.journal.push(what);
    }

    fn enqueue(&mut self, ev: Event) {
        self.queue.push_back(ev);
    }

    /// Dispatch a **scheduled** hibernation. The persistent
    /// `/data/pm-scheduled-hibernate` marker is written *before* the power
    /// event, so a boot after the poweroff suppresses the first scheduled-fire
    /// window. A write failure is logged and the fire proceeds. Explicit
    /// `hibernate-for` never comes here.
    fn dispatch_scheduled_hibernate(&mut self, secs: u32, dev: &mut dyn PmDevice) {
        if let Err(e) = dev.write_marker(SCHEDULED_MARKER) {
            self.log(format!("scheduled-hibernate marker: {e}"));
        }
        self.enqueue(Event::power(
            EV_POWER_HIBERNATE_FOR,
            T_HIBERNATE_FOR,
            false,
            secs,
        ));
    }

    // ------------------------------------------------------------------- start

    /// Resolve the plausibility floor: the configured override wins, else the
    /// newest of `/etc/build-timestamp` and `/data/scootie/hwclock` under `clock_root`.
    fn load_clock_floor(&mut self) {
        self.clock_floor = self
            .cfg
            .clock_floor_ms
            .or_else(|| clock::load_floor(&self.cfg.clock_root));
    }

    /// Stop the service on SIGTERM/SIGINT: release the modem if this process was
    /// the one that disabled it (otherwise the queued `disable` outlives the
    /// restart and the uplink never comes back).
    pub fn stop(&mut self, bus: &mut dyn Bus) {
        self.enable_modem(bus);
    }

    pub fn start(&mut self, bus: &mut dyn Bus, dev: &mut dyn PmDevice) -> Result<(), String> {
        self.last_ditch_grace_until = self.now_ms + self.cfg.last_ditch_boot_grace_ms;
        self.last_ditch_recheck_at = Some(self.last_ditch_grace_until + 1_000);
        self.remote_grace_until = self.now_ms + self.cfg.remote_access_grace_ms;
        self.remote_grace_recheck_at = Some(self.remote_grace_until);
        self.seed(bus);
        self.load_settings(bus);
        // Apply persisted `pm.default-state` immediately on boot.
        self.target = self.cfg.default_state.clone();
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
                self.log(format!("enable wakeup {tty} failed: {e}"));
            }
        }
        self.sched.start(self.wall_ms, self.now_ms);
        self.sched.set_max_seconds(self.wake_timer_max_seconds());
        if let Ok(true) = dev.take_marker(SCHEDULED_MARKER) {
            self.sched
                .suppress_for(FIRE_COOLDOWN_MS as u64, self.now_ms);
        }

        if self.vehicle != VEHICLE_READY {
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
            let v = self.vehicle.clone();
            self.enqueue(Event::vehicle(v));
            self.drain(bus, dev);
        }
        Ok(())
    }

    fn seed(&mut self, bus: &mut dyn Bus) {
        if let Some(v) = get_field(bus, StateKey::Vehicle, F_STATE) {
            self.vehicle = v.clone();
            self.vehicle_standby = v == VEHICLE_STANDBY;
            self.seen.insert("vehicle:state".into(), v);
        }
        if let Some(v) = get_field(bus, StateKey::Battery0, F_STATE) {
            self.battery0 = v.clone();
            self.seen.insert("battery0:state".into(), v);
        }
        if let Some(v) = get_field(bus, StateKey::Battery1, F_STATE) {
            self.battery1 = v.clone();
            self.seen.insert("battery1:state".into(), v);
        }
        for (key, seen_key) in [
            (StateKey::Battery0, "battery0:present"),
            (StateKey::Battery1, "battery1:present"),
        ] {
            if let Some(v) = get_field(bus, key, F_PRESENT) {
                if seen_key == "battery0:present" {
                    self.b0_present = parse_bool(&v);
                } else {
                    self.b1_present = parse_bool(&v);
                }
                self.seen.insert(seen_key.into(), v);
            }
        }
        for (key, seen_key) in [
            (StateKey::Battery0, "battery0:power-confirmed-off"),
            (StateKey::Battery1, "battery1:power-confirmed-off"),
        ] {
            if let Some(v) = get_field(bus, key, F_POWER_CONFIRMED_OFF) {
                self.seen.insert(seen_key.into(), v);
            }
        }
        for (key, seen_key) in [
            (StateKey::Battery0, "battery0:charge"),
            (StateKey::Battery1, "battery1:charge"),
        ] {
            if let Some(v) = get_field(bus, key, F_CHARGE) {
                if seen_key == "battery0:charge" {
                    self.b0_charge = parse_charge(&v);
                } else {
                    self.b1_charge = parse_charge(&v);
                }
                self.seen.insert(seen_key.into(), v);
            }
        }
        if let Some(v) = get_field(bus, StateKey::CbBattery, F_PRESENT) {
            self.cb_present = parse_bool(&v);
            self.seen.insert("cb:present".into(), v);
        }
        if let Some(v) = get_field(bus, StateKey::CbBattery, F_CHARGE) {
            self.cb_charge = parse_charge(&v);
            self.seen.insert("cb:charge".into(), v);
        }
        if let Some(v) = get_field(bus, StateKey::AuxBattery, F_VOLTAGE) {
            self.set_aux(parse_nonneg(&v));
            self.seen.insert("aux:voltage".into(), v);
        }
        if let Ok(h) = bus.state_get(StateKey::RemoteAccess) {
            self.remote_providers = h.iter().map(|(k, v)| (k.clone(), v.to_string())).collect();
        }
        if let Some(v) = get_field(bus, StateKey::PowerManager, F_WAKEUP_SEQ) {
            if let Ok(n) = v.trim().parse::<u64>() {
                self.wakeup_seq = n;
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
                self.apply_setting(k, &v, bus, false);
            }
        }
    }

    // -------------------------------------------------------------------- pump

    /// Earliest armed deadline the bin must wake for (idle-loop). Settings,
    /// inhibitors and the `remote-access` snapshot are polled by the bin's
    /// idle cap; scheduled hibernation fires minutes away are cap-bounded.
    pub fn next_deadline(&self) -> Option<u64> {
        [
            self.timeout.map(|(due, _)| due),
            self.timer.due(),
            self.last_ditch_recheck_at,
            (!self.suspend_when_online)
                .then_some(self.remote_grace_recheck_at)
                .flatten(),
            self.abort_retry_at,
            self.prep_deadline_ms,
            self.awaiting_wake_timer.then_some(self.wake_timer_deadline),
            self.awaiting_quiesce
                .then_some(self.quiesce_margin_until.unwrap_or(self.quiesce_deadline)),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub fn pump(&mut self, bus: &mut dyn Bus, dev: &mut dyn PmDevice) {
        self.flush_modem_command(bus);
        // Settings are read first, so a target change is in effect before any
        // telemetry event it should gate.
        if let Ok(h) = bus.state_get(StateKey::Settings) {
            let mut changed: Vec<(String, String)> = Vec::new();
            for k in SETTINGS_KEYS {
                if let Some(v) = h.get(*k).map(|v| v.to_string()) {
                    if self.changed(&format!("settings:{k}"), &v) {
                        changed.push((k.to_string(), v));
                    }
                }
            }
            for (k, v) in changed {
                self.apply_setting(&k, &v, bus, true);
            }
        }
        if let Some(v) = get_field(bus, StateKey::Vehicle, F_STATE) {
            if self.changed("vehicle:state", &v) {
                self.on_vehicle_input(&v, dev);
            }
        }
        self.pump_battery(bus, 0, StateKey::Battery0);
        self.pump_battery(bus, 1, StateKey::Battery1);
        if let Some(v) = get_field(bus, StateKey::CbBattery, F_PRESENT) {
            if self.changed("cb:present", &v) {
                self.cb_present = parse_bool(&v);
                self.send_last_ditch_check();
            }
        }
        if let Some(v) = get_field(bus, StateKey::CbBattery, F_CHARGE) {
            if self.changed("cb:charge", &v) {
                self.cb_charge = parse_charge(&v);
                self.send_last_ditch_check();
            }
        }
        if let Some(v) = get_field(bus, StateKey::AuxBattery, F_VOLTAGE) {
            if self.changed("aux:voltage", &v) {
                self.set_aux(parse_nonneg(&v));
                self.send_last_ditch_check();
            }
        }
        // Time-sync evidence: accept a confirmed GPS clock set (`gps.synced-at`
        // or `gps.active`), a trusted `clock` bus publication (`source` in
        // `gps`/`ble`/`nrf-rtc`/`ntp` with non-empty `synced-at`), or NTP
        // (`chronyc tracking`). A bare GPS fix without a confirmed clock set
        // sets none of these.
        let gps_synced = get_field(bus, StateKey::Gps, F_SYNCED_AT)
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
            || get_field(bus, StateKey::Gps, F_ACTIVE)
                .map(|v| parse_bool(&v))
                .unwrap_or(false);
        let bus_clock_source: Option<&'static str> = if gps_synced {
            Some("gps")
        } else {
            let synced_at = get_field(bus, StateKey::Clock, F_SYNCED_AT)
                .map(|v| !v.trim().is_empty())
                .unwrap_or(false);
            if synced_at {
                match get_field(bus, StateKey::Clock, F_SOURCE)
                    .as_deref()
                    .map(str::trim)
                {
                    Some("gps") => Some("gps"),
                    Some("ble") => Some("ble"),
                    Some("nrf-rtc") => Some("nrf-rtc"),
                    Some("ntp") => Some("ntp"),
                    _ => None,
                }
            } else {
                None
            }
        };
        if let Some(secs) = self.accept_time_sync_from(bus_clock_source) {
            self.dispatch_scheduled_hibernate(secs, dev);
        }
        if let Some(v) = get_field(bus, StateKey::PowerManager, F_WAKE_TIMER_ACK_SECONDS) {
            let trimmed = v.trim();
            if trimmed.is_empty() {
                self.ack_seconds = None;
            } else if let Ok(n) = trimmed.parse::<u32>() {
                if n > 0 {
                    self.ack_seconds = Some(n);
                }
            }
        }
        if let Some(v) = get_field(bus, StateKey::PowerManager, F_WAKE_TIMER_ARMED) {
            self.ack_armed_flag = parse_bool(&v);
        }
        // Read the nRF quiesce ack as live state rather than a delta:
        // `begin_issue` / `start_hibernate_quiesce` clears the field before
        // announcing, so every round is a fresh transition and a repeat ack is
        // visible without the `changed` tracker.
        if self.awaiting_quiesce && !self.quiesce_expected.is_empty() {
            if let Some(v) = get_field(bus, StateKey::PowerManager, F_POWER_STATE_SENT) {
                if v.trim() == self.quiesce_expected {
                    self.quiesce_acked = true;
                }
            }
        }
        if let Ok(h) = bus.state_get(StateKey::RemoteAccess) {
            let was_connected = self.remote_connected();
            self.remote_providers = h.iter().map(|(k, v)| (k.clone(), v.to_string())).collect();
            let now_connected = self.remote_connected();
            if was_connected && !now_connected && !self.suspend_when_online {
                self.enqueue(Event::new(EV_REEVALUATE));
            }
        }

        // An unavailable snapshot is itself a blocking inhibitor. Never turn
        // broker loss into permission to cut power or suspend an active pack.
        let had_modem = self.inhibitors.iter().any(|i| i.who == INHIBIT_MODEM);
        let members = bus
            .set_all(SET_POWER_INHIBITS)
            .unwrap_or_else(|_| vec!["scootie-pm:inhibitor-state-unknown".into()]);
        let mut sorted = members.clone();
        sorted.sort();
        sorted.dedup();
        if sorted != self.inhibitor_members {
            self.inhibitor_members = sorted;
            self.inhibitors = inhibitor::decode(&members);
            self.publish_inhibitors(bus);
            let has_modem = self.inhibitors.iter().any(|i| i.who == INHIBIT_MODEM);
            if has_modem && !had_modem && self.modem_disabled {
                // scootie-modem restarted and re-acquired its inhibitor while
                // PM still wants it disabled: re-send `disable`.
                self.resend_disable_modem(bus);
            }
            self.enqueue(Event::new(EV_INHIBITORS_CHANGED));
        }

        self.drain_commands(bus);
    }

    /// Evaluate time-sync evidence: on the first acceptance anchor the guard,
    /// publish its validity to the scheduler, then open the time-sync latch
    /// and return any catch-up wake seconds.
    ///
    /// The order is load-bearing: a catch-up is never dispatched from an
    /// unmarked guard, because `set_time_synced` re-evaluates the missed
    /// occurrence only after `set_clock_valid` has seen the anchor.
    #[cfg(test)]
    fn accept_time_sync(&mut self, gps: bool) -> Option<u32> {
        self.accept_time_sync_from(gps.then_some("gps"))
    }

    fn accept_time_sync_from(&mut self, bus_source: Option<&'static str>) -> Option<u32> {
        if self.time_synced {
            return None;
        }
        let bus_synced = bus_source.is_some();
        let ntp = if bus_synced {
            false
        } else {
            self.ntp_evidence(self.now_ms)
        };
        if !clock::time_sync_evidence(self.wall_ms, self.clock_floor, bus_synced, ntp) {
            return None;
        }
        let boot = self.clock_sources.boot_elapsed_ms();
        if let Some(boot_ms) = boot {
            self.clock.mark(self.wall_ms, boot_ms);
        }
        let valid = boot
            .map(|boot_ms| self.clock.valid(self.wall_ms, boot_ms))
            .unwrap_or(false);
        self.sched.set_clock_valid(valid);
        self.time_synced = true;
        self.log(match bus_source {
            Some("gps") => "clock:validated-gps",
            Some("ble") => "clock:validated-ble",
            Some("nrf-rtc") => "clock:validated-nrf-rtc",
            Some("ntp") | None => "clock:validated-ntp",
            Some(_) => "clock:validated-gps",
        });
        if !valid {
            self.log("clock guard not anchored; scheduled hibernation suppressed");
        }
        self.sched.set_time_synced(true, self.wall_ms, self.now_ms)
    }

    /// The NTP half of the evidence, cached across watcher passes: `chronyc`
    /// must not be executed every pump. A new result is taken only when the
    /// previous probe is older than the poll interval.
    fn ntp_evidence(&mut self, now: u64) -> bool {
        if let Some(at) = self.ntp_probed_at {
            if now < at.saturating_add(NTP_POLL_INTERVAL_MS) {
                return self.ntp_ok;
            }
        }
        self.ntp_probed_at = Some(now);
        self.ntp_ok = self
            .clock_sources
            .chrony_tracking()
            .map(|out| clock::ntp_synced(&out))
            .unwrap_or(false);
        self.ntp_ok
    }

    fn pump_battery(&mut self, bus: &mut dyn Bus, slot: u8, key: StateKey) {
        let prefix = if slot == 0 { "battery0" } else { "battery1" };
        let mut emitted_inactive = false;
        if let Some(v) = get_field(bus, key, F_STATE) {
            if self.changed(&format!("{prefix}:state"), &v) {
                if slot == 0 {
                    self.battery0 = v.clone();
                } else {
                    self.battery1 = v.clone();
                }
                let id = if v == "active" {
                    EV_BATTERY_BECAME_ACTIVE
                } else {
                    emitted_inactive = true;
                    EV_BATTERY_BECAME_INACTIVE
                };
                self.enqueue(Event::with(
                    id,
                    Payload::Battery {
                        slot: slot.to_string(),
                        state: v,
                    },
                ));
            }
        }
        if let Some(v) = get_field(bus, key, F_PRESENT) {
            if self.changed(&format!("{prefix}:present"), &v) {
                let b = parse_bool(&v);
                if slot == 0 {
                    self.b0_present = b;
                } else {
                    self.b1_present = b;
                }
                self.send_last_ditch_check();
                let slot_state = if slot == 0 {
                    &self.battery0
                } else {
                    &self.battery1
                };
                if !b && !emitted_inactive && slot_state != "active" {
                    emitted_inactive = true;
                    self.enqueue(Event::new(EV_BATTERY_BECAME_INACTIVE));
                }
            }
        }
        if let Some(v) = get_field(bus, key, F_POWER_CONFIRMED_OFF) {
            if self.changed(&format!("{prefix}:power-confirmed-off"), &v) {
                let slot_state = if slot == 0 {
                    &self.battery0
                } else {
                    &self.battery1
                };
                if v == "true" && !emitted_inactive && slot_state != "active" {
                    self.enqueue(Event::new(EV_BATTERY_BECAME_INACTIVE));
                }
            }
        }
        if let Some(v) = get_field(bus, key, F_CHARGE) {
            if self.changed(&format!("{prefix}:charge"), &v) {
                let c = parse_charge(&v);
                if slot == 0 {
                    self.b0_charge = c;
                } else {
                    self.b1_charge = c;
                }
                self.send_last_ditch_check();
            }
        }
    }

    fn changed(&mut self, key: &str, val: &str) -> bool {
        match self.seen.get(key) {
            Some(prev) if prev == val => false,
            _ => {
                self.seen.insert(key.to_string(), val.to_string());
                true
            }
        }
    }

    fn on_vehicle_input(&mut self, state: &str, dev: &mut dyn PmDevice) {
        // `vehicle_standby` mirrors the live state for the last-ditch
        // pre-filter, while `self.vehicle` is only advanced by the FSM action —
        // so the action still sees the previous state when it manages the idle
        // timer (and the guards read the payload, not the cache).
        self.vehicle_standby = state == VEHICLE_STANDBY;
        self.enqueue(Event::vehicle(state));
        if let Some(secs) = self.sched.on_vehicle_state(state, self.wall_ms) {
            self.dispatch_scheduled_hibernate(secs, dev);
        }
        self.send_last_ditch_check();
    }

    fn set_aux(&mut self, mv: i32) {
        if mv >= 0 {
            if self.aux_low_latched {
                if mv >= LAST_DITCH_AUX_EXIT_MV {
                    self.aux_low_latched = false;
                }
            } else if mv < LAST_DITCH_AUX_ENTER_MV {
                self.aux_low_latched = true;
            }
        }
    }

    fn apply_setting(&mut self, key: &str, value: &str, bus: &mut dyn Bus, runtime: bool) {
        match key {
            S_HIBERNATION_TIMER => {
                if let Ok(secs) = value.trim().parse::<i64>() {
                    self.timer.set_value(secs, self.now_ms);
                }
            }
            S_DEFAULT_STATE => {
                if is_valid_default_state(value) && self.cfg.default_state != value {
                    self.cfg.default_state = value.to_string();
                    if runtime {
                        if value == T_RUN {
                            self.enqueue(Event::power(EV_POWER_RUN, T_RUN, false, 0));
                        } else {
                            self.enqueue(Event::power(EV_DEFAULT_STATE_CHANGED, value, false, 0));
                            let v = get_field(bus, StateKey::Vehicle, F_STATE).unwrap_or_default();
                            self.enqueue(Event::vehicle(v));
                        }
                    }
                }
            }
            S_SUSPEND_WHEN_ONLINE => {
                let was = self.suspend_when_online;
                self.suspend_when_online = parse_bool(value);
                if runtime && !was && self.suspend_when_online && self.state == S_RUNNING {
                    self.enqueue(Event::new(EV_REEVALUATE));
                }
            }
            S_LAST_DITCH_ENABLED => {
                let enabled = value != "false";
                let changed = self.last_ditch_enabled != enabled;
                self.last_ditch_enabled = enabled;
                if runtime && changed {
                    if enabled {
                        self.send_last_ditch_check();
                    } else {
                        self.enqueue(Event::new(EV_LAST_DITCH_DISABLED));
                    }
                }
            }
            S_WAKE_TIMER_MAX_SECONDS => {
                if let Ok(v) = value.trim().parse::<u32>() {
                    if v >= 60 {
                        self.wake_timer_max_override = v;
                        self.sched.set_max_seconds(v);
                    }
                }
            }
            S_WAKE_TIMER_ACK_TIMEOUT => {
                if let Some(ms) = parse_duration_ms(value) {
                    if ms >= 1000 {
                        self.wake_timer_ack_timeout_override_ms = ms as u64;
                    }
                }
            }
            S_SCHEDULED_ENABLED => self.sched.set_enabled(value == "true", self.wall_ms),
            S_SCHEDULED_CRON => self.sched.set_cron(value, self.wall_ms),
            S_SCHEDULED_DURATION => {
                if value.is_empty() {
                    self.sched.set_duration_ms(0);
                } else if let Some(ms) = parse_duration_ms(value) {
                    if ms == 0 || ms >= 1000 {
                        self.sched.set_duration_ms(ms);
                    }
                }
            }
            _ => {}
        }
    }

    fn drain_commands(&mut self, bus: &mut dyn Bus) {
        while let Ok(Some(payload)) = bus.queue_receive(Q_POWER, 1) {
            let cmd = String::from_utf8_lossy(&payload).trim().to_string();
            self.on_power_command(&cmd);
        }
        while let Ok(Some(payload)) = bus.queue_receive(Q_GOVERNOR, 1) {
            let gov = String::from_utf8_lossy(&payload).trim().to_string();
            if matches!(gov.as_str(), "ondemand" | "powersave" | "performance") {
                self.pending_governor = Some(gov);
            }
        }
    }

    fn on_power_command(&mut self, command: &str) {
        let kind = match command.split(':').next().unwrap_or("") {
            "run" => "run",
            "suspend" => "suspend",
            "hibernate" => "hibernate",
            "hibernate-manual" => "hibernate-manual",
            "hibernate-auto" => "hibernate-auto",
            "hibernate-timer" => "hibernate-timer",
            "hibernate-for" => "hibernate-for",
            "hibernate-cancel" => "hibernate-cancel",
            "reboot" => "reboot",
            "hibernate-preparation-failed" => "hibernate-preparation-failed",
            _ => "unknown",
        };
        if kind == "unknown" {
            log::warn!("unknown power command ignored");
        } else {
            log::info!("power command={kind}");
        }
        // The vehicle service reports a rejected preparation as
        // `hibernate-preparation-failed:<id>`. Checked before `hibernate-for:`;
        // an empty id or a missing colon is ignored.
        if let Some(raw) = command.strip_prefix("hibernate-preparation-failed:") {
            let id = raw.trim();
            if id.is_empty() {
                return;
            }
            self.enqueue(Event::with(
                EV_HIBERNATE_PREPARATION_FAILED,
                Payload::HibernatePrep {
                    request_id: id.to_string(),
                    error: PREP_REJECTED_REASON.to_string(),
                },
            ));
            return;
        }
        if let Some(raw) = command.strip_prefix("hibernate-for:") {
            let Ok(secs) = raw.trim().parse::<u32>() else {
                return;
            };
            if secs == 0 {
                return;
            }
            let secs = secs.min(self.wake_timer_max_seconds());
            self.enqueue(Event::power(
                EV_EXPLICIT_HIBERNATE,
                T_HIBERNATE_FOR,
                true,
                secs,
            ));
            return;
        }
        if command == "hibernate-cancel" {
            self.pending_disarm = true;
            self.enqueue(Event::power(EV_POWER_RUN, T_RUN, false, 0));
            return;
        }
        let (id, target, explicit) = match command {
            "run" => (EV_POWER_RUN, T_RUN, false),
            "suspend" => (EV_POWER_SUSPEND, T_SUSPEND, false),
            "hibernate" | "hibernate-manual" => (EV_EXPLICIT_HIBERNATE, T_HIBERNATE_MANUAL, true),
            "hibernate-auto" => (EV_POWER_HIBERNATE, T_HIBERNATE, false),
            "hibernate-timer" => (EV_POWER_HIBERNATE_TIMER, T_HIBERNATE_TIMER, false),
            "reboot" => (EV_POWER_REBOOT, T_REBOOT, false),
            _ => return,
        };
        self.enqueue(Event::power(id, target, explicit, 0));
    }

    // ----------------------------------------------------------------- advance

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
        let boot = self.clock_sources.boot_elapsed_ms();
        let valid = boot
            .map(|boot_ms| self.clock.valid(self.wall_ms, boot_ms))
            .unwrap_or(false);
        self.sched.set_clock_valid(valid);

        if self.pending_disarm {
            self.pending_disarm = false;
            self.publish(bus, StateKey::PowerManager, &[(F_WAKE_TIMER_SECONDS, "0")]);
        }
        if let Some(gov) = self.pending_governor.take() {
            if dev.set_governor(&gov).is_ok() {
                self.publish(bus, StateKey::System, &[(F_CPU_GOVERNOR, &gov)]);
                self.log(format!("governor:{gov}"));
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
        if self.last_ditch_recheck_at.map(|due| now_ms >= due) == Some(true) {
            self.last_ditch_recheck_at = None;
            self.refresh_last_ditch(bus);
            self.send_last_ditch_check();
        }
        if self.remote_grace_recheck_at.map(|due| now_ms >= due) == Some(true) {
            self.remote_grace_recheck_at = None;
            if !self.suspend_when_online && self.state == S_RUNNING {
                self.enqueue(Event::new(EV_REEVALUATE));
            }
        }
        if self.abort_retry_at.map(|due| now_ms >= due) == Some(true) {
            self.abort_retry_at = None;
            if self.state == S_RUNNING && self.target != T_RUN {
                self.enqueue(Event::new(EV_REEVALUATE));
            }
        }
        // A parked explicit request whose vehicle never reached stand-by fails
        // as a preparation timeout.
        if self.prep_deadline_ms.map(|due| now_ms >= due) == Some(true) {
            self.prep_deadline_ms = None;
            self.enqueue(Event::with(
                EV_HIBERNATE_PREPARATION_FAILED,
                Payload::HibernatePrep {
                    request_id: self.hibernate_request_id.clone(),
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
                self.log("event queue budget exhausted");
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
            self.log(format!("no transition {}/{}", self.state, ev.id));
            return;
        };
        if on_exit(self.state) {
            self.modem_wait_timed_out = false;
        }
        log::info!(
            "power transition {} -> {} event={} target={}",
            self.state,
            tr.to,
            ev.id,
            self.target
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

    // ------------------------------------------------------------------ guards

    fn target_from_ctx(&self, ev: &Event) -> String {
        match &ev.payload {
            Payload::Power { target, .. } => target.clone(),
            _ => self.target.clone(),
        }
    }

    fn vehicle_from_ctx(&self, ev: &Event) -> String {
        match &ev.payload {
            Payload::Vehicle(s) => s.clone(),
            _ => self.vehicle.clone(),
        }
    }

    fn guard(&mut self, g: Guard, ev: &Event, bus: &mut dyn Bus) -> bool {
        match g {
            Guard::IsPowerCommandHigherPriority => self.higher_priority(&self.target_from_ctx(ev)),
            Guard::CanEnterLowPowerState => self.can_enter_low_power(ev, bus),
            Guard::CanAcceptExplicitHibernate => {
                match self.explicit_hibernate_state(&self.target_from_ctx(ev), bus) {
                    Ok(_) => true,
                    Err(reason) => {
                        // Guard side effect: publish the rejection while
                        // leaving the request id and target untouched because
                        // the transition action never runs.
                        self.log(format!("Hibernation request rejected: {reason}"));
                        self.publish(
                            bus,
                            StateKey::PowerManager,
                            &[
                                (F_HIBERNATE_STATUS, "rejected"),
                                (F_HIBERNATE_ERROR, &reason),
                            ],
                        );
                        false
                    }
                }
            }
            Guard::HasNoBlockingInhibitors => {
                !inhibitor::has_blocking(&self.inhibitors, &self.target)
            }
            Guard::HasOnlyModemInhibitors => {
                inhibitor::only_modem_blocking(&self.inhibitors, &self.target)
                    && (!self.modem_disabled || self.timeout.is_none())
            }
            Guard::CanProceedPastModemWait => {
                !inhibitor::has_blocking(&self.inhibitors, &self.target)
                    || inhibitor::only_modem_blocking(&self.inhibitors, &self.target)
            }
            Guard::IsVehicleNotInStandby => self.vehicle_from_ctx(ev) != VEHICLE_STANDBY,
            Guard::IsTargetSuspend => self.target_from_ctx(ev) == T_SUSPEND,
            Guard::IsTargetHibernate => matches!(
                self.target_from_ctx(ev).as_str(),
                "hibernate" | "hibernate-manual" | "hibernate-timer" | "hibernate-for" | "reboot"
            ),
            Guard::IsLastDitchTriggered => {
                self.refresh_last_ditch(bus);
                self.last_ditch_triggered()
            }
            Guard::IsLastDitchApplicableTarget => matches!(self.target.as_str(), "run" | "suspend"),
            Guard::IsAutomaticLastDitch => self.automatic_last_ditch,
        }
    }

    fn higher_priority(&self, new_state: &str) -> bool {
        if new_state == T_RUN {
            return true;
        }
        match self.target.as_str() {
            "hibernate-manual" | "hibernate-for" => !matches!(
                new_state,
                "hibernate" | "hibernate-timer" | "suspend" | "reboot"
            ),
            "hibernate" => !matches!(new_state, "hibernate-timer" | "suspend" | "reboot"),
            "reboot" => !matches!(new_state, "hibernate-timer" | "suspend"),
            "hibernate-timer" => !matches!(new_state, "suspend"),
            _ => true,
        }
    }

    fn can_enter_low_power(&mut self, ev: &Event, bus: &mut dyn Bus) -> bool {
        let target = self.target_from_ctx(ev);
        let vehicle = self.vehicle_from_ctx(ev);
        if target == T_RUN {
            return false;
        }
        if target == T_REBOOT {
            return vehicle == VEHICLE_STANDBY || vehicle == VEHICLE_SHUTTING_DOWN;
        }
        if vehicle != VEHICLE_STANDBY {
            return false;
        }
        if target == T_SUSPEND {
            if self.live_battery_present(bus) || self.live_battery_active(bus) {
                return false;
            }
            if self.suspend_blocked_while_online() {
                return false;
            }
        }
        true
    }

    fn live_vehicle(&mut self, bus: &mut dyn Bus) -> String {
        get_field(bus, StateKey::Vehicle, F_STATE).unwrap_or_else(|| "unknown".into())
    }

    fn live_battery_active(&mut self, bus: &mut dyn Bus) -> bool {
        [StateKey::Battery0, StateKey::Battery1].iter().any(|key| {
            let Ok(hash) = bus.state_get(*key) else {
                return true;
            };
            let state = hash.get(F_STATE).map(|v| v.to_string()).unwrap_or_default();
            if state == "active" {
                return true;
            }
            // NFC absence or a cached BMS word is not proof that a supply
            // stopped. Only the battery coordinator may publish this proof.
            !hash
                .get(F_POWER_CONFIRMED_OFF)
                .map(|v| v.to_string())
                .is_some_and(|v| v == "true")
        })
    }

    fn live_battery_present(&mut self, bus: &mut dyn Bus) -> bool {
        let p0 = get_field(bus, StateKey::Battery0, F_PRESENT)
            .map(|v| parse_bool(&v))
            .unwrap_or(self.b0_present);
        let p1 = get_field(bus, StateKey::Battery1, F_PRESENT)
            .map(|v| parse_bool(&v))
            .unwrap_or(self.b1_present);
        p0 || p1
    }

    fn remote_connected(&self) -> bool {
        self.remote_providers
            .iter()
            .any(|(k, v)| k != "status" && v == "connected")
    }

    fn suspend_blocked_while_online(&self) -> bool {
        if self.suspend_when_online {
            return false;
        }
        if self.now_ms < self.remote_grace_until {
            return true;
        }
        self.remote_connected()
    }

    // --------------------------------------------------------------- last ditch

    fn last_ditch_triggered(&mut self) -> bool {
        if !self.last_ditch_enabled {
            return false;
        }
        let slot0_missing = !self.b0_present || self.b0_charge == 0;
        let slot1_missing = !self.b1_present || self.b1_charge == 0;
        let both_missing = slot0_missing && slot1_missing;
        let cbb_low =
            self.cb_present && self.cb_charge >= 0 && self.cb_charge < LAST_DITCH_CBB_THRESHOLD;
        if !(both_missing && (cbb_low || self.aux_low_latched)) {
            return false;
        }
        if self.now_ms < self.last_ditch_grace_until {
            return false;
        }
        true
    }

    fn refresh_last_ditch(&mut self, bus: &mut dyn Bus) {
        if let Some(v) = get_field(bus, StateKey::Battery0, F_PRESENT) {
            self.b0_present = parse_bool(&v);
        }
        if let Some(v) = get_field(bus, StateKey::Battery1, F_PRESENT) {
            self.b1_present = parse_bool(&v);
        }
        if let Some(v) = get_field(bus, StateKey::Battery0, F_CHARGE) {
            self.b0_charge = parse_charge(&v);
        }
        if let Some(v) = get_field(bus, StateKey::Battery1, F_CHARGE) {
            self.b1_charge = parse_charge(&v);
        }
        if let Some(v) = get_field(bus, StateKey::CbBattery, F_PRESENT) {
            self.cb_present = parse_bool(&v);
        }
        if let Some(v) = get_field(bus, StateKey::CbBattery, F_CHARGE) {
            self.cb_charge = parse_charge(&v);
        }
        if let Some(v) = get_field(bus, StateKey::AuxBattery, F_VOLTAGE) {
            self.set_aux(parse_nonneg(&v));
        }
    }

    fn send_last_ditch_check(&mut self) {
        if self.last_ditch_triggered() && self.vehicle_standby {
            self.enqueue(Event::power(EV_LAST_DITCH_CHECK, T_HIBERNATE, false, 0));
        }
    }

    // ---------------------------------------------------------------- actions

    fn action(&mut self, action: Action, ev: &Event, bus: &mut dyn Bus) {
        match action {
            Action::None => {}
            Action::OnPowerCommand => self.on_power_command_action(ev, bus),
            Action::OnVehicleStateChanged => self.on_vehicle_state_action(ev, bus),
            Action::OnVehicleLeftLowPowerState => self.on_vehicle_left_low_power(ev, bus),
            Action::OnBatteryStateChanged => self.on_battery_state(ev),
            Action::OnWakeup => self.on_wakeup(ev, bus),
            Action::OnHibernatePreparationFailed => self.on_hibernate_prep_failed(ev, bus),
            Action::OnLastDitchTriggered => self.begin_automatic_last_ditch(),
            Action::OnLastDitchWakeup => {
                self.on_wakeup(ev, bus);
                self.begin_automatic_last_ditch();
            }
            Action::OnLastDitchDisabled => self.on_last_ditch_disabled(bus),
            Action::OnLastDitchDefaultStateChanged => {
                if let Payload::Power { target, .. } = &ev.payload {
                    self.last_ditch_fallback = target.clone();
                }
            }
            Action::OnDefaultStateChanged => {
                if let Payload::Power { target, .. } = &ev.payload {
                    self.target = target.clone();
                    self.clear_automatic_last_ditch();
                    self.hibernate_for_wake_seconds = 0;
                    self.wake_timer_armed = false;
                }
            }
            Action::OnDisableModem => self.disable_modem(bus),
            Action::OnLowPowerAborted => self.on_low_power_aborted(bus),
            Action::OnProceedPastModemWait => {
                self.modem_wait_timed_out = true;
                self.log("modem inhibitor wait timed out; proceeding without waiting for modem");
            }
        }
    }

    fn on_power_command_action(&mut self, ev: &Event, bus: &mut dyn Bus) {
        let Payload::Power {
            target,
            explicit,
            wake_seconds,
        } = &ev.payload
        else {
            return;
        };
        self.abort_retry_at = None;
        self.abort_retry_count = 0;
        if *explicit {
            let state = match self.explicit_hibernate_state(target, bus) {
                Ok(s) => s,
                Err(_) => {
                    // `CanAcceptExplicitHibernate` already published `rejected`
                    // and blocked the transition, so this arm is normally
                    // unreachable; if it is reached it must not publish a
                    // second, contradictory status.
                    self.clear_hibernate_request("cancelled", "request replaced", bus);
                    self.target = T_RUN.to_string();
                    return;
                }
            };
            self.clear_hibernate_request("cancelled", "request replaced", bus);
            self.target = target.clone();
            self.clear_automatic_last_ditch();
            self.hibernate_for_wake_seconds = if target == T_HIBERNATE_FOR {
                *wake_seconds
            } else {
                0
            };
            self.wake_timer_armed = false;
            self.vehicle = state.clone();
            self.prepare_explicit_hibernate(&state, bus);
            if state == VEHICLE_STANDBY {
                self.enqueue(Event::vehicle(state));
            }
            return;
        }
        self.clear_hibernate_request("cancelled", "request replaced", bus);
        self.target = target.clone();
        self.clear_automatic_last_ditch();
        if target == T_RUN {
            self.enable_modem(bus);
        }
        self.hibernate_for_wake_seconds = if target == T_HIBERNATE_FOR {
            *wake_seconds
        } else {
            0
        };
        self.wake_timer_armed = false;
    }

    fn on_vehicle_state_action(&mut self, ev: &Event, bus: &mut dyn Bus) {
        let Payload::Vehicle(state) = &ev.payload else {
            return;
        };
        let old = self.vehicle.clone();
        let new = state.clone();
        self.vehicle = new.clone();
        self.vehicle_standby = new == VEHICLE_STANDBY;
        if old != new {
            self.abort_retry_at = None;
            self.abort_retry_count = 0;
        }

        if new == VEHICLE_STANDBY {
            // The vehicle accepted the preparation; stop the 70 s timeout.
            self.prep_deadline_ms = None;
            if !self.hibernate_request_id.is_empty() {
                self.publish(
                    bus,
                    StateKey::PowerManager,
                    &[
                        (F_HIBERNATE_STATUS, "preparing-power"),
                        (F_HIBERNATE_ERROR, ""),
                    ],
                );
            }
        } else if !self.hibernate_request_id.is_empty()
            && (new == VEHICLE_READY
                || old == VEHICLE_STANDBY
                || (old == VEHICLE_SHUTTING_DOWN && new != VEHICLE_SHUTTING_DOWN))
        {
            self.clear_hibernate_request("cancelled", "vehicle shutdown interrupted", bus);
            self.target = T_RUN.to_string();
        }
        let is_active = new == VEHICLE_READY;
        let was_active = old == VEHICLE_READY;
        if was_active && !is_active {
            self.timer.reset(true, self.now_ms);
        } else if is_active && !was_active {
            self.timer.reset(false, self.now_ms);
        }
        if (old == VEHICLE_STANDBY && new != VEHICLE_STANDBY) || new == VEHICLE_READY {
            self.target = self.cfg.default_state.clone();
            self.clear_automatic_last_ditch();
            self.enable_modem(bus);
        }
    }

    fn on_vehicle_left_low_power(&mut self, ev: &Event, bus: &mut dyn Bus) {
        self.clear_hibernate_request("cancelled", "vehicle left stand-by", bus);
        if let Payload::Vehicle(state) = &ev.payload {
            let old = self.vehicle.clone();
            self.vehicle = state.clone();
            self.vehicle_standby = state == VEHICLE_STANDBY;
            let is_active = state == VEHICLE_READY;
            let was_active = old == VEHICLE_READY;
            if was_active && !is_active {
                self.timer.reset(true, self.now_ms);
            } else if is_active && !was_active {
                self.timer.reset(false, self.now_ms);
            }
        }
        self.target = self.cfg.default_state.clone();
        self.clear_automatic_last_ditch();
        self.enable_modem(bus);
        self.abort_retry_at = None;
        self.abort_retry_count = 0;
    }

    fn on_battery_state(&mut self, ev: &Event) {
        if let Payload::Battery { slot, state } = &ev.payload {
            match slot.as_str() {
                "0" => self.battery0 = state.clone(),
                "1" => self.battery1 = state.clone(),
                _ => {}
            }
        }
    }

    fn on_wakeup(&mut self, ev: &Event, bus: &mut dyn Bus) {
        self.abort_retry_at = None;
        self.abort_retry_count = 0;
        self.wakeup_seq = self.wakeup_seq.saturating_add(1);
        let seq = self.wakeup_seq.to_string();
        let reason = match &ev.payload {
            Payload::Wakeup { reason } => reason.clone(),
            _ => String::new(),
        };
        self.publish(
            bus,
            StateKey::PowerManager,
            &[(F_WAKEUP_SOURCE, &reason), (F_WAKEUP_SEQ, &seq)],
        );
        self.set_state("running", true, bus);
    }

    fn on_low_power_aborted(&mut self, bus: &mut dyn Bus) {
        self.awaiting_quiesce = false;
        self.quiesce_margin_until = None;
        self.quiesce_expected.clear();
        self.awaiting_wake_timer = false;
        self.modem_wait_timed_out = false;
        self.clear_hibernate_request("cancelled", "low power aborted", bus);
        self.target = self.cfg.default_state.clone();
        self.clear_automatic_last_ditch();
        self.enable_modem(bus);
        if self.cfg.default_state != T_RUN {
            let shift = self.abort_retry_count.min(5);
            let delay = ABORT_RETRY_BASE_MS
                .saturating_mul(1u64 << shift)
                .min(ABORT_RETRY_MAX_MS);
            self.abort_retry_count = self.abort_retry_count.saturating_add(1);
            self.abort_retry_at = Some(self.now_ms + delay);
        } else {
            self.abort_retry_at = None;
            self.abort_retry_count = 0;
        }
    }

    fn on_hibernate_prep_failed(&mut self, ev: &Event, bus: &mut dyn Bus) {
        if let Payload::HibernatePrep { request_id, error } = &ev.payload {
            if request_id.is_empty() || *request_id != self.hibernate_request_id {
                return;
            }
            // The producer's error is published verbatim (the timeout and the
            // vehicle rejection are different strings); only an empty one falls
            // back to the default rejection reason.
            let reason = prep_failure_reason(error);
            self.clear_hibernate_request("failed", reason, bus);
            self.target = T_RUN.to_string();
        }
    }

    fn begin_automatic_last_ditch(&mut self) {
        if !self.automatic_last_ditch {
            self.last_ditch_fallback = self.target.clone();
        }
        self.automatic_last_ditch = true;
        self.target = T_HIBERNATE.to_string();
        self.hibernate_for_wake_seconds = 0;
        self.wake_timer_armed = false;
    }

    fn clear_automatic_last_ditch(&mut self) {
        self.automatic_last_ditch = false;
        self.last_ditch_fallback.clear();
    }

    fn on_last_ditch_disabled(&mut self, bus: &mut dyn Bus) {
        let fallback = if self.last_ditch_fallback.is_empty() {
            self.cfg.default_state.clone()
        } else {
            self.last_ditch_fallback.clone()
        };
        self.target = fallback.clone();
        self.hibernate_for_wake_seconds = 0;
        self.wake_timer_armed = false;
        self.clear_automatic_last_ditch();
        if fallback == T_RUN {
            self.enable_modem(bus);
        }
        let v = self.live_vehicle(bus);
        self.enqueue(Event::vehicle(v));
    }

    // ------------------------------------------------------------- enter/exit

    fn enter(&mut self, state: StateId, bus: &mut dyn Bus, dev: &mut dyn PmDevice) {
        match on_enter(state) {
            Enter::None => {}
            Enter::LowPowerImminent => {
                if !self.hibernate_request_id.is_empty() {
                    self.publish(
                        bus,
                        StateKey::PowerManager,
                        &[
                            (F_HIBERNATE_STATUS, "preparing-power"),
                            (F_HIBERNATE_ERROR, ""),
                        ],
                    );
                }
                if self.target == T_HIBERNATE_FOR && self.hibernate_for_wake_seconds > 0 {
                    self.wake_timer_armed = false;
                    self.ack_seconds = None;
                    self.ack_armed_flag = false;
                    let val = self.hibernate_for_wake_seconds.to_string();
                    // Clear stale ACK fields on the bus before announcing the
                    // new duration so a previous cycle's "true" cannot falsely
                    // ACK this hibernate-for round (H2).
                    self.publish(
                        bus,
                        StateKey::PowerManager,
                        &[
                            (F_WAKE_TIMER_ARMED, ""),
                            (F_WAKE_TIMER_ACK_SECONDS, ""),
                            (F_WAKE_TIMER_SECONDS, &val),
                        ],
                    );
                    self.log(format!("wake-timer-seconds={val}"));
                }
            }
            Enter::WaitingInhibitors => {
                self.modem_wait_timed_out = false;
                self.log("waiting-inhibitors");
                if !self.hibernate_request_id.is_empty() {
                    self.publish(
                        bus,
                        StateKey::PowerManager,
                        &[
                            (F_HIBERNATE_STATUS, "waiting-inhibitors"),
                            (F_HIBERNATE_ERROR, ""),
                        ],
                    );
                }
                if !inhibitor::has_blocking(&self.inhibitors, &self.target) {
                    self.enqueue(Event::new(EV_INHIBITORS_CHANGED));
                } else if inhibitor::only_modem_blocking(&self.inhibitors, &self.target) {
                    self.resend_disable_modem(bus);
                }
            }
            Enter::IssuingLowPower => {
                self.log("issuing-low-power");
                self.begin_issue(bus, dev);
            }
        }
    }

    fn begin_issue(&mut self, bus: &mut dyn Bus, dev: &mut dyn PmDevice) {
        if self.automatic_last_ditch_disabled() {
            self.enqueue(Event::new(EV_LAST_DITCH_DISABLED));
            return;
        }
        if self.target == T_SUSPEND {
            // The event loop may have been blocked, so the cached vehicle state
            // can be stale: re-read ground truth before announcing anything.
            if self.live_vehicle(bus) != VEHICLE_STANDBY {
                self.log("Aborting suspend before announce: vehicle no longer in stand-by");
                // `notify_state` runs after `enter` returns and would publish the
                // `suspending` label this state maps to. Announce only after
                // passing this gate by pre-marking the label as published (the
                // abort's transition to `running` resets it).
                self.published_state = Some(map_power_state(&self.target));
                self.abort_low_power(bus, "vehicle left stand-by");
                return;
            }
            // Make the ack a fresh transition: the producer never clears the
            // field and the broker only publishes value changes, so a second
            // round would otherwise observe the previous round's ack.
            let label = map_power_state(&self.target);
            let _ = bus.state_push(
                StateKey::PowerManager,
                &[(F_POWER_STATE_SENT.to_string(), Val::Text(String::new()))],
            );
            self.quiesce_expected = label.clone();
            self.quiesce_acked = false;
            self.set_state(&label, false, bus);
            self.awaiting_quiesce = true;
            self.quiesce_deadline = self.now_ms + QUIESCE_TIMEOUT_MS;
            self.quiesce_margin_until = None;
            return;
        }
        if self.target == T_HIBERNATE_FOR
            && self.hibernate_for_wake_seconds > 0
            && !self.wake_timer_armed
        {
            if self.wake_timer_ack_valid() {
                self.wake_timer_armed = true;
            } else {
                self.publish(
                    bus,
                    StateKey::PowerManager,
                    &[
                        (F_HIBERNATE_STATUS, "waiting-wake-timer"),
                        (F_HIBERNATE_ERROR, ""),
                    ],
                );
                self.awaiting_wake_timer = true;
                self.wake_timer_deadline = self.now_ms + self.wake_timer_ack_timeout();
                return;
            }
        }
        if is_hibernate_target(&self.target) {
            self.start_hibernate_quiesce(bus);
            return;
        }
        self.commit_issue(bus, dev);
    }

    /// Publish `power-manager:state = "<hibernating*>"` and wait up to
    /// `QUIESCE_TIMEOUT_MS` for `scootie-bluetooth` to acknowledge
    /// `power-state-sent = "<hibernating*>"` before invoking `/sbin/poweroff`.
    fn start_hibernate_quiesce(&mut self, bus: &mut dyn Bus) {
        if self.automatic_last_ditch_disabled() {
            self.enqueue(Event::new(EV_LAST_DITCH_DISABLED));
            return;
        }
        if self.live_vehicle(bus) != VEHICLE_STANDBY {
            self.log("Aborting hibernate before announce: vehicle no longer in stand-by");
            self.published_state = Some(map_power_state(&self.target));
            self.abort_low_power(bus, "vehicle left stand-by");
            return;
        }
        let label = map_power_state(&self.target);
        let _ = bus.state_push(
            StateKey::PowerManager,
            &[(F_POWER_STATE_SENT.to_string(), Val::Text(String::new()))],
        );
        self.quiesce_expected = label.clone();
        self.quiesce_acked = false;
        self.set_state(&label, false, bus);
        self.awaiting_quiesce = true;
        self.quiesce_deadline = self.now_ms + QUIESCE_TIMEOUT_MS;
        self.quiesce_margin_until = None;
    }

    fn wake_timer_ack_valid(&self) -> bool {
        if let Some(n) = self.ack_seconds {
            return n > 0 && n == self.hibernate_for_wake_seconds;
        }
        self.ack_armed_flag
    }

    fn resolve_pending_issue(&mut self, bus: &mut dyn Bus, dev: &mut dyn PmDevice) {
        if self.awaiting_quiesce {
            if self.state != S_ISSUING_LOW_POWER {
                // An event (e.g. `run`) took the FSM out of the issue state.
                self.awaiting_quiesce = false;
                self.quiesce_margin_until = None;
                self.quiesce_expected.clear();
                return;
            }
            if is_hibernate_target(&self.target) {
                if self.quiesce_acked {
                    self.awaiting_quiesce = false;
                    self.quiesce_expected.clear();
                    self.commit_issue(bus, dev);
                } else if self.now_ms >= self.quiesce_deadline {
                    self.awaiting_quiesce = false;
                    let expected = std::mem::take(&mut self.quiesce_expected);
                    self.log(format!(
                        "hibernate quiesce ACK timeout ({expected}); proceeding with poweroff"
                    ));
                    self.commit_issue(bus, dev);
                }
                return;
            }
            if let Some(margin) = self.quiesce_margin_until {
                if self.now_ms >= margin {
                    self.awaiting_quiesce = false;
                    self.quiesce_margin_until = None;
                    self.quiesce_expected.clear();
                    // Re-check live vehicle and battery ground truth after the
                    // quiesce settle margin before suspending.
                    if self.live_vehicle(bus) != VEHICLE_STANDBY {
                        self.abort_low_power(bus, "vehicle left stand-by");
                    } else if self.live_battery_active(bus) {
                        self.abort_low_power(bus, "a battery is active");
                    } else {
                        self.commit_issue(bus, dev);
                    }
                }
                return;
            }
            if self.quiesce_acked {
                self.quiesce_margin_until = Some(self.now_ms + QUIESCE_MARGIN_MS);
                return;
            }
            if self.now_ms >= self.quiesce_deadline {
                self.awaiting_quiesce = false;
                self.quiesce_expected.clear();
                self.log("no confirmation that the nRF was told; aborting suspend to avoid the wake loop");
                self.enable_modem(bus);
                self.enqueue(Event::new(EV_LOW_POWER_ABORTED));
            }
            return;
        }
        if self.state != S_ISSUING_LOW_POWER || !self.awaiting_wake_timer {
            return;
        }
        if self.wake_timer_ack_valid() {
            self.awaiting_wake_timer = false;
            self.wake_timer_armed = true;
            self.start_hibernate_quiesce(bus);
        } else if self.now_ms >= self.wake_timer_deadline {
            self.awaiting_wake_timer = false;
            self.log("wake-timer ACK timeout; aborting");
            self.clear_hibernate_request("failed", "wake timer acknowledgement timed out", bus);
            self.enqueue(Event::new(EV_LOW_POWER_ABORTED));
        }
    }

    /// A positive RPC proves the wake profile is in the hardware for this
    /// attempt. Merely finding no alarm inhibitor is insufficient: alarm's
    /// watcher may not have observed the imminent state yet.
    fn confirm_wake_profile(&mut self, bus: &mut dyn Bus) -> Result<(), String> {
        if self.target == T_REBOOT {
            return Ok(());
        }
        let settings = bus.state_get(StateKey::Settings)?;
        let enabled = |key: &str| -> Result<bool, String> {
            match settings.get(key).map(|v| v.to_string()).as_deref() {
                Some("true") => Ok(true),
                Some("false") => Ok(false),
                _ => Err(format!("cannot confirm {key}")),
            }
        };
        if !enabled("alarm.enabled")? || !enabled("alarm.trigger.motion")? {
            return Ok(());
        }
        let reply = bus.rpc_call(
            "motion.prepare-hibernation",
            br#"{"profile":"armed-hibernation"}"#,
            1_500,
        )?;
        let reply: serde_json::Value = serde_json::from_slice(&reply)
            .map_err(|e| format!("invalid wake profile reply: {e}"))?;
        if reply.get("programmed").and_then(|v| v.as_bool()) == Some(true)
            && reply.get("profile").and_then(|v| v.as_str()) == Some("armed-hibernation")
        {
            Ok(())
        } else {
            Err("motion wake profile was not confirmed".into())
        }
    }

    fn commit_issue(&mut self, bus: &mut dyn Bus, dev: &mut dyn PmDevice) {
        self.awaiting_wake_timer = false;
        if let Err(error) = self.confirm_wake_profile(bus) {
            self.abort_low_power(bus, &format!("wake profile not ready: {error}"));
            return;
        }
        // Recheck at the actual syscall boundary; cached state may precede a
        // broker failure or a newly acquired battery/update inhibitor.
        self.inhibitors = match bus.set_all(SET_POWER_INHIBITS) {
            Ok(members) => inhibitor::decode(&members),
            Err(_) => {
                self.abort_low_power(bus, "cannot confirm power inhibitors");
                return;
            }
        };
        let blocked = if self.modem_wait_timed_out {
            inhibitor::has_non_modem_blocking(&self.inhibitors, &self.target)
        } else {
            inhibitor::has_blocking(&self.inhibitors, &self.target)
        };
        if blocked {
            self.log("late blocking inhibitor; back to waiting-inhibitors");
            self.enqueue(Event::new(EV_LATE_BLOCKING_INHIBITOR));
            return;
        }
        if !self.hibernate_request_id.is_empty() {
            self.publish(
                bus,
                StateKey::PowerManager,
                &[(F_HIBERNATE_STATUS, "powering-off")],
            );
        }
        // Every target rechecks vehicle ground truth after preparation, ACKs
        // and inhibitor waits. A cached parked/stand-by state must never allow
        // a later poweroff or reboot during a ride. Reboot allows an orderly
        // `shutting-down` state; hibernate and suspend require `stand-by`.
        let vehicle = self.live_vehicle(bus);
        let safe_vehicle = if self.target == T_REBOOT {
            vehicle == VEHICLE_STANDBY || vehicle == VEHICLE_SHUTTING_DOWN
        } else {
            vehicle == VEHICLE_STANDBY
        };
        if !safe_vehicle {
            self.abort_low_power(bus, "vehicle no longer in a safe power-transition state");
            return;
        }
        match self.target.as_str() {
            T_SUSPEND => {
                if self.live_battery_active(bus) {
                    self.abort_low_power(bus, "a battery is active");
                    return;
                }
                self.program_rtc_wakealarm_for_suspend(dev);
                log::info!(
                    "suspend requested; wake profile, inhibitors and battery OFF proof verified"
                );
                match dev.power(PowerCmd::Suspend) {
                    Ok(Some(irq)) => self.handle_wakeup_after_suspend(&irq, bus),
                    Ok(None) => self.abort_low_power(bus, "suspend returned without a wake source"),
                    Err(e) => self.abort_low_power(bus, &format!("suspend failed: {e}")),
                }
            }
            T_HIBERNATE | T_HIBERNATE_MANUAL | T_HIBERNATE_TIMER | T_HIBERNATE_FOR => {
                if self.automatic_last_ditch_disabled() {
                    self.enqueue(Event::new(EV_LAST_DITCH_DISABLED));
                    return;
                }
                // An orderly poweroff intentionally stops hardware owners;
                // unlike suspend it may proceed with an inserted active pack.
                // The vehicle must already be safely in stand-by and blocking
                // inhibitors must have been positively checked above.
                self.log("issue:poweroff");
                if let Err(e) = dev.power(PowerCmd::PowerOff) {
                    // Never leave the FSM claiming "powering-off" when the
                    // platform poweroff call failed: publish the failure,
                    // restore the modem and return to running so the next
                    // idle/scheduled trigger can retry.
                    self.log(format!("poweroff failed: {e}"));
                    self.clear_hibernate_request(
                        "failed",
                        "the platform poweroff call failed",
                        bus,
                    );
                    self.abort_low_power(bus, "the platform poweroff call failed");
                }
            }
            T_REBOOT => {
                self.log("issue:reboot");
                if let Err(e) = dev.power(PowerCmd::Reboot) {
                    self.log(format!("reboot failed: {e}"));
                    self.abort_low_power(bus, "the platform reboot call failed");
                }
            }
            _ => {}
        }
    }

    fn next_rtc_wakealarm_epoch_secs(&self) -> Option<u64> {
        if self.wall_ms <= 0 {
            return None;
        }
        let now_wall = self.wall_ms;
        let timer_wall = self.timer.due().map(|due| {
            let rem_ms = due.saturating_sub(self.now_ms);
            now_wall.saturating_add(i64::try_from(rem_ms).unwrap_or(i64::MAX))
        });
        let cron_wall = self.sched.next_fire_wall_ms().filter(|&t| t > now_wall);
        let earliest_ms = match (timer_wall, cron_wall) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }?;
        let now_secs = (now_wall / 1_000) as u64;
        let target_secs = ((earliest_ms.saturating_add(999)) / 1_000) as u64;
        Some(target_secs.max(now_secs.saturating_add(1)))
    }

    fn program_rtc_wakealarm_for_suspend(&mut self, dev: &mut dyn PmDevice) {
        if let Some(epoch_secs) = self.next_rtc_wakealarm_epoch_secs() {
            match dev.set_rtc_wakealarm(Some(epoch_secs)) {
                Ok(()) => {
                    self.rtc_wakealarm_armed = true;
                    log::info!("rtc wakealarm armed for epoch={epoch_secs}");
                }
                Err(e) => self.log(format!("rtc wakealarm failed: {e}")),
            }
        } else if self.rtc_wakealarm_armed {
            if let Err(e) = dev.set_rtc_wakealarm(None) {
                self.log(format!("rtc wakealarm clear failed: {e}"));
            } else {
                self.rtc_wakealarm_armed = false;
            }
        }
    }

    fn abort_low_power(&mut self, bus: &mut dyn Bus, why: &str) {
        self.log(format!("abort low power: {why}"));
        self.enable_modem(bus);
        self.enqueue(Event::new(EV_LOW_POWER_ABORTED));
    }

    fn handle_wakeup_after_suspend(&mut self, irq: &str, bus: &mut dyn Bus) {
        log::info!("resumed from suspend; wake IRQ={irq}");
        self.remote_grace_until = self.now_ms + self.cfg.remote_access_grace_ms;
        self.remote_grace_recheck_at = Some(self.remote_grace_until);
        // The wake must restore the modem the suspend disabled. Clearing the
        // flag without telling scootie-modem left it off until the next vehicle
        // state change or a service restart (a silent no-connectivity board
        // after every early wake). `enable_modem` queues the command and only
        // acts when it actually disabled the module.
        self.enable_modem(bus);
        self.refresh_battery_after_wake(bus);
        let ev = if irq == self.cfg.rtc_wakeup_irq {
            EV_WAKEUP_RTC
        } else {
            EV_WAKEUP
        };
        self.enqueue(Event::with(
            ev,
            Payload::Wakeup {
                reason: irq.to_string(),
            },
        ));
    }

    fn refresh_battery_after_wake(&mut self, bus: &mut dyn Bus) {
        if let Some(v) = get_field(bus, StateKey::Battery0, F_STATE) {
            self.battery0 = v;
        }
        if let Some(v) = get_field(bus, StateKey::Battery1, F_STATE) {
            self.battery1 = v;
        }
    }

    fn automatic_last_ditch_disabled(&self) -> bool {
        self.automatic_last_ditch && !self.last_ditch_enabled
    }

    fn explicit_hibernate_state(
        &mut self,
        target: &str,
        bus: &mut dyn Bus,
    ) -> Result<String, String> {
        let state = match get_field(bus, StateKey::Vehicle, F_STATE) {
            Some(s) => s,
            None => return Err("cannot read vehicle state".into()),
        };
        if state != VEHICLE_STANDBY && state != VEHICLE_PARKED {
            return Err(format!(
                "vehicle must be parked or in stand-by (is {state})"
            ));
        }
        if state == VEHICLE_PARKED
            && inhibitor::has_blocking(&self.inhibitors, target)
            && !inhibitor::only_modem_blocking(&self.inhibitors, target)
        {
            return Err("vehicle preparation blocked by power inhibitor".into());
        }
        Ok(state)
    }

    fn prepare_explicit_hibernate(&mut self, state: &str, bus: &mut dyn Bus) {
        self.request_seq += 1;
        let id = format!("{}-{}", self.now_ms, self.request_seq);
        self.hibernate_request_id = id.clone();
        let status = if state == VEHICLE_PARKED {
            "preparing-vehicle"
        } else {
            "preparing-power"
        };
        self.publish(
            bus,
            StateKey::PowerManager,
            &[
                (F_HIBERNATE_REQUEST_ID, id.as_str()),
                (F_HIBERNATE_STATUS, status),
                (F_HIBERNATE_ERROR, ""),
            ],
        );
        if state == VEHICLE_STANDBY {
            return;
        }
        if bus
            .queue_send(
                Q_SCOOTER_STATE,
                format!("prepare-hibernate:{id}").as_bytes(),
            )
            .is_ok()
        {
            // Arm the preparation timeout only after the queue send succeeds;
            // a failed send leaves the request outstanding with no deadline.
            self.prep_deadline_ms = Some(self.now_ms + HIBERNATE_PREP_TIMEOUT_MS);
        }
    }

    fn clear_hibernate_request(&mut self, status: &str, reason: &str, bus: &mut dyn Bus) {
        self.prep_deadline_ms = None;
        if !self.hibernate_request_id.is_empty() {
            self.hibernate_request_id.clear();
            self.publish(bus, StateKey::PowerManager, &[(F_HIBERNATE_REQUEST_ID, "")]);
            self.publish(
                bus,
                StateKey::PowerManager,
                &[(F_HIBERNATE_STATUS, status), (F_HIBERNATE_ERROR, reason)],
            );
        }
        if self.hibernate_for_wake_seconds > 0 || self.wake_timer_armed {
            self.publish(bus, StateKey::PowerManager, &[(F_WAKE_TIMER_SECONDS, "0")]);
        }
        self.hibernate_for_wake_seconds = 0;
        self.wake_timer_armed = false;
        self.awaiting_wake_timer = false;
    }

    fn disable_modem(&mut self, bus: &mut dyn Bus) {
        if self.modem_disabled {
            return;
        }
        self.modem_disabled = true;
        self.modem_command_pending = Some(false);
        self.flush_modem_command(bus);
    }

    fn resend_disable_modem(&mut self, bus: &mut dyn Bus) {
        self.modem_disabled = true;
        self.modem_command_pending = Some(false);
        self.flush_modem_command(bus);
    }

    fn enable_modem(&mut self, bus: &mut dyn Bus) {
        if !self.modem_disabled {
            return;
        }
        self.modem_disabled = false;
        self.modem_command_pending = Some(true);
        self.flush_modem_command(bus);
    }

    /// The command may have reached the broker even if its response was lost.
    /// Retrying the latest desired state is safe: enable/disable are idempotent.
    fn flush_modem_command(&mut self, bus: &mut dyn Bus) {
        let Some(enabled) = self.modem_command_pending else {
            return;
        };
        let command = if enabled { "enable" } else { "disable" };
        if bus.queue_send(Q_MODEM, command.as_bytes()).is_ok() {
            self.log(format!("modem:{command}"));
            self.modem_command_pending = None;
        }
    }

    // -------------------------------------------------------------- publishing

    fn wake_timer_max_seconds(&self) -> u32 {
        if self.wake_timer_max_override == 0 {
            self.cfg.wake_timer_max_seconds
        } else {
            self.wake_timer_max_override
        }
    }

    fn wake_timer_ack_timeout(&self) -> u64 {
        if self.wake_timer_ack_timeout_override_ms == 0 {
            self.cfg.wake_timer_ack_timeout_ms
        } else {
            self.wake_timer_ack_timeout_override_ms
        }
    }

    fn publish(&mut self, bus: &mut dyn Bus, key: StateKey, fields: &[(&str, &str)]) {
        let owned: Vec<(String, Val)> = fields
            .iter()
            .map(|(k, v)| ((*k).to_string(), Val::Text((*v).to_string())))
            .collect();
        let _ = bus.state_push(key, &owned);
    }

    fn set_state(&mut self, label: &str, force: bool, bus: &mut dyn Bus) {
        if !force && self.published_state.as_deref() == Some(label) {
            return;
        }
        self.published_state = Some(label.to_string());
        #[cfg(test)]
        self.published_states.push(label.to_string());
        self.publish(bus, StateKey::PowerManager, &[(F_STATE, label)]);
    }

    fn notify_state(&mut self, state: StateId, bus: &mut dyn Bus) {
        let label = match state {
            S_RUNNING => "running".to_string(),
            S_PRE_SUSPEND => format!("{}-pending", map_power_state(&self.target)),
            S_SUSPEND_IMMINENT | S_LOW_POWER_IMMINENT | S_WAITING_INHIBITORS => {
                map_power_state(&format!("{}-imminent", self.target))
            }
            S_ISSUING_LOW_POWER => {
                if self.awaiting_wake_timer {
                    map_power_state(&format!("{}-imminent", self.target))
                } else {
                    map_power_state(&self.target)
                }
            }
            _ => return,
        };
        self.set_state(&label, false, bus);
    }

    /// The `power-manager:busy-services` snapshot: one field per inhibitor,
    /// keyed by the `power:inhibits` member verbatim, value = type. A removed
    /// member's field is deleted via `Val::Absent` so the hash stays in sync
    /// atomically. The producer's own member is also its acknowledgement key.
    fn publish_inhibitors(&mut self, bus: &mut dyn Bus) {
        log::info!(
            "power inhibitors changed count={} blocking={}",
            self.inhibitors.len(),
            inhibitor::has_blocking(&self.inhibitors, &self.target)
        );
        let current: Vec<String> = self.inhibitors.iter().map(|i| i.member.clone()).collect();
        let mut fields: Vec<(String, Val)> = self
            .inhibitors
            .iter()
            .map(|i| (i.member.clone(), Val::Text(i.kind.wire().to_string())))
            .collect();
        for gone in &self.published_busy {
            if !current.contains(gone) {
                fields.push((gone.clone(), Val::Absent));
            }
        }
        self.published_busy = current;
        let _ = bus.state_push(StateKey::PowerManagerBusy, &fields);
    }
}

#[cfg(test)]
#[path = "../tests/unit/service.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/unit/service_power_boundary_tests.rs"]
mod power_boundary_tests;
