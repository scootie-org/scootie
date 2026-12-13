//! The ECU service: the controller decode wired to the bus, the KERS policy, the
//! fault debounce and the CAN link watcher.
//!
//! Bus state changes are polled explicitly via [`Service::pump`], which drains
//! received CAN frames, diffs the watched keys, and dispatches change events.
//! Timers (the KERS engine-on delay, the fault debounce, the 1 Hz link sample)
//! fire from [`Service::advance_to`] on the injected clock so the core stays
//! deterministic and testable without sleeping.

use scootie_bus::state_keys_capnp::StateKey;
use std::collections::BTreeMap;

use scootie_bus::broker::{field_text, Val};
use scootie_bus::sys::boottime_ms;
use scootie_bus::BusError;

use crate::bus::{Bus, FAULT_GROUP};
use crate::can::{CanDevice, Frame, LinkEvent, LinkWatcher, ID_STATUS1, ID_STATUS3};
use crate::decode::{ConfigReport, Ecu, GearRatios, PowerState, SoftwareVersion};
use crate::faults::{map_fault, DiagEvent, Diagnostics, Fault, FAULT_ECU_COMM_LOST, FAULT_NONE};
use crate::kers::{
    apply_observed_regen, compute_regen, parse_temp_state, BatteryTracker, KersActions,
    KersController, KersReason, RegenState, TempState,
};
use crate::odometer::Store;
use crate::watchdog::{CommLostWatcher, WatchdogEvent, COMM_LOST_TICK_MS};

/// Runtime configuration: only what varies between the shipped invocation and a
/// test (there is no config for things that do not vary).
#[derive(Clone, Debug)]
pub struct ServiceConfig {
    pub can_device: String,
    pub gear_ratios: Vec<u8>,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        ServiceConfig {
            can_device: "can0".to_string(),
            gear_ratios: Vec::new(),
        }
    }
}

/// The subset of the ECU configuration sent on change.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct EcuConfigStatus {
    over_voltage_threshold_mv: u32,
    under_voltage_threshold_mv: u32,
    speed_limit_ratio: u8,
    wheel_circumference_cm: u8,
    max_phase_current_ma: u32,
    startup_phase_current_ma: u32,
}

impl From<ConfigReport> for EcuConfigStatus {
    fn from(c: ConfigReport) -> Self {
        EcuConfigStatus {
            over_voltage_threshold_mv: c.over_voltage_threshold_mv,
            under_voltage_threshold_mv: c.under_voltage_threshold_mv,
            speed_limit_ratio: c.speed_limit_ratio,
            wheel_circumference_cm: c.wheel_circumference_cm,
            max_phase_current_ma: c.max_phase_current_ma,
            startup_phase_current_ma: c.startup_phase_current_ma,
        }
    }
}

/// Everything published about the controller.
#[derive(Clone, Debug, Default)]
struct Status {
    voltage: i32,
    current: i32,
    rpm: u16,
    speed: u16,
    raw_speed: u16,
    corrected_speed: u16,
    throttle_on: bool,
    brake_on: bool,
    power_mw: i64,
    energy_consumed_mwh: u64,
    energy_recovered_mwh: u64,
    temperature: i8,
    fault_code: u32,
    fault_desc: String,
    odometer: u32,
    odometer_valid: bool,
    kers_active: bool,
    boost_enabled: bool,
    accepted_regen_voltage: i32,
    accepted_regen_current: i32,
    regen_available: bool,
    regen_reason: &'static str,
    regen_expected_ma: i64,
    gear: u8,
    firmware_version: u32,
    warranty_date: u32,
    ecu_status_enabled: bool,
    boost_active: bool,
    gear_mode_enabled: bool,
    gear_ratios: GearRatios,
    software_version: SoftwareVersion,
}

/// The settings keys the service hot-reloads.
const S_BOOST: &str = "engine-ecu.boost";
const S_KERS: &str = "engine-ecu.kers";
const S_KERS_POWER: &str = "engine-ecu.kers-power";
const S_KERS_POWER_DUAL: &str = "engine-ecu.kers-power-dual";

/// The `CommLostWatcher` tick interval, which also owns the `vehicle` power
/// read so the transmit gate refreshes on this grid rather than per frame.
const POWER_READ_TICK_MS: u64 = COMM_LOST_TICK_MS;

/// The per-ID CAN frame summary log interval.
const FRAME_SUMMARY_INTERVAL_MS: u64 = 60_000;

pub struct Service {
    pub cfg: ServiceConfig,
    ecu: Ecu,
    battery: BatteryTracker,
    kers: KersController,
    diag: Diagnostics,
    link: LinkWatcher,
    watchdog: CommLostWatcher,
    store: Box<dyn Store>,

    // Change tracking for publish-on-change fields.
    tx_last: Status,
    tx_has_last: bool,
    last_fault: Fault,

    odometer: u32,
    odometer_valid: bool,
    persisted_odometer: u32,
    persisted_valid: bool,
    last_live_odometer: u32,
    last_live_ok: bool,

    last_ecu_config: Option<EcuConfigStatus>,

    kers_power_single: u16,
    kers_power_dual: u16,
    has_dual_power: bool,

    seen_vehicle_state: Option<String>,
    /// When the `vehicle` power pair was last read; `None` until the first tick.
    last_power_read_ms: Option<u64>,
    /// Set by `pump` when observed `vehicle` power rails differ from `ecu.power_state()`.
    power_pending: bool,
    /// Every frame `dev.recv` returned since the last summary, by ID.
    frame_counts: BTreeMap<u32, u64>,
    /// Deadline of the next 60 s frame summary.
    next_frame_summary_ms: u64,
    /// Summary lines queued for the log sink.
    frame_summaries: Vec<String>,
    seen_battery: [Option<(bool, TempState)>; 2],
    seen_settings: BTreeMap<String, String>,
    motion_source: String,
    motion_sequence: u64,
    realtime_motion: bool,
    last_pump_ms: Option<u64>,
    motion_batch_fresh: bool,
    motion_cleared_published: bool,
    last_motion_poll_ms: Option<u64>,
    motion_batch_sample_ms: u64,
}

impl Service {
    pub fn new(cfg: ServiceConfig, store: Box<dyn Store>) -> Service {
        let link = LinkWatcher::with_interface(cfg.can_device.clone());
        let ecu = Ecu::new(cfg.gear_ratios.clone());
        Service {
            cfg,
            ecu,
            battery: BatteryTracker::default(),
            kers: KersController::new(),
            diag: Diagnostics::new(),
            link,
            watchdog: CommLostWatcher::new(),
            store,
            tx_last: Status::default(),
            tx_has_last: false,
            last_fault: FAULT_NONE,
            odometer: 0,
            odometer_valid: false,
            persisted_odometer: 0,
            persisted_valid: false,
            last_live_odometer: 0,
            last_live_ok: false,
            last_ecu_config: None,
            kers_power_single: crate::can::DEFAULT_KERS_CURRENT_MA,
            kers_power_dual: crate::can::DEFAULT_KERS_CURRENT_MA,
            has_dual_power: false,
            seen_vehicle_state: None,
            last_power_read_ms: None,
            power_pending: false,
            frame_counts: BTreeMap::new(),
            next_frame_summary_ms: FRAME_SUMMARY_INTERVAL_MS,
            frame_summaries: Vec::new(),
            seen_battery: [None, None],
            seen_settings: BTreeMap::new(),
            motion_source: format!("{}-{}", std::process::id(), boottime_ms()),
            motion_sequence: 0,
            realtime_motion: false,
            last_pump_ms: None,
            motion_batch_fresh: false,
            motion_cleared_published: false,
            last_motion_poll_ms: None,
            motion_batch_sample_ms: 0,
        }
    }

    // ---------------------------------------------------------------- accessors

    pub fn ecu_mut(&mut self) -> &mut Ecu {
        &mut self.ecu
    }

    pub fn kers(&self) -> &KersController {
        &self.kers
    }

    /// Every CAN link edge observed so far.
    pub fn link_events(&self) -> &[LinkEvent] {
        self.link.events()
    }

    /// Take the CAN link edges observed so far.
    pub fn drain_link_events(&mut self) -> Vec<LinkEvent> {
        self.link.drain()
    }

    /// Take the periodic per-ID frame summaries produced so far.
    pub fn drain_frame_summaries(&mut self) -> Vec<String> {
        std::mem::take(&mut self.frame_summaries)
    }

    /// Whether synthetic fault E20 is active for the current episode.
    pub fn comm_lost_active(&self) -> bool {
        self.watchdog.active()
    }

    /// Take the comm-lost log lines produced so far (the caller is the sink).
    pub fn drain_watchdog_events(&mut self) -> Vec<WatchdogEvent> {
        self.watchdog.drain_events()
    }

    pub fn odometer_state(&self) -> (u32, bool, bool) {
        (self.odometer, self.odometer_valid, self.persisted_valid)
    }

    /// Whether the controller's power rails are observed on. A powered ECU is
    /// streaming CAN frames, so the idle loop must poll at the frame cadence;
    /// an unpowered one only needs the 500 ms power/watchdog tick.
    pub fn powered(&self) -> bool {
        self.ecu.power_state() == PowerState::On
    }

    /// Earliest armed timer the bin must wake for.
    pub fn next_deadline(&self) -> Option<u64> {
        let active = self.powered()
            || self.watchdog.active()
            || self.ecu.power_state() == PowerState::Unknown
            || self.power_pending;
        let power_tick = active.then(|| {
            self.last_power_read_ms
                .map_or(0, |last| last.saturating_add(POWER_READ_TICK_MS))
        });
        let link_tick = active.then(|| self.link.next_deadline());
        let summary = (!self.frame_counts.is_empty()).then_some(self.next_frame_summary_ms);
        [
            power_tick,
            link_tick,
            summary,
            self.diag.next_deadline(),
            self.kers.next_deadline(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    // ------------------------------------------------------------------ lifecycle

    /// Start-up initialization: restore the cached odometer, clear stale config
    /// fields, load settings, and record the initial KERS reason.
    pub fn start(&mut self, bus: &mut impl Bus, dev: &mut dyn CanDevice, now: u64) {
        if bus
            .state_push(
                StateKey::EngineEcu,
                &[
                    (
                        "motion:source".into(),
                        Val::Text(self.motion_source.clone()),
                    ),
                    ("motion:sequence".into(), Val::Int(0)),
                    ("motion:stopped".into(), Val::Bool(false)),
                    ("motion:sample-boottime-ms".into(), Val::Absent),
                ],
            )
            .is_ok()
        {
            self.motion_cleared_published = true;
        }
        self.load_cached_odometer(bus);
        // Publishing a zero config clears any stale fields left by a previous
        // instance; real values reappear as soon as the ECU broadcasts them.
        let _ = self.send_ecu_config(bus, EcuConfigStatus::default());
        self.load_settings(bus, dev, now);
        let _ = self.set_kers_reason_off(self.kers.reason(), bus);
    }

    /// Graceful stop: close the CAN socket and disarm the process-owned
    /// timers. No bus state is removed — the last published values (and any
    /// active E20 fault) remain in place.
    pub fn stop(&mut self, _bus: &mut impl Bus, dev: &mut dyn CanDevice) {
        // `sample_frame_summary` fires every 60 s; u64::MAX is the empty
        // schedule (`now >= deadline` never holds again).
        self.next_frame_summary_ms = u64::MAX;
        self.frame_counts.clear();
        self.frame_summaries.clear();
        self.last_power_read_ms = None;
        self.watchdog.stop();
        dev.shutdown();
    }

    /// Fire the timers whose deadline has elapsed by `now`, and sample the link.
    pub fn advance_to(&mut self, bus: &mut impl Bus, dev: &mut dyn CanDevice, now: u64) {
        // The 500 ms power tick, before anything that may transmit. It owns the
        // watchdog evaluation too so both act on the same `vehicle` read.
        if self.refresh_power(bus, now) {
            self.watchdog_tick(bus, dev, now);
        }
        let actions = self.kers.tick(now);
        self.apply_kers_actions(actions, bus, dev, now);
        if let Some(ev) = self.diag.tick(now) {
            match ev {
                DiagEvent::Committed(f) => self.report_fault(f, bus),
                DiagEvent::Cleared => self.report_fault(FAULT_NONE, bus),
            }
        }
        if self.powered() || self.watchdog.active() || self.ecu.power_state() == PowerState::Unknown
        {
            self.link.poll(dev, now);
        }
        self.sample_frame_summary(now);
    }

    /// Use the real monotonic boot clock for motion freshness timestamps.
    pub fn use_realtime_motion_clock(&mut self) {
        self.realtime_motion = true;
    }

    /// Drain received CAN frames, then diff watched bus keys and dispatch any
    /// resulting state changes.
    pub fn pump(&mut self, bus: &mut impl Bus, dev: &mut dyn CanDevice, now: u64) {
        // If this task was stalled, discard this batch as motion evidence.
        // CAN's queued frames may predate the stall; only the next promptly
        // serviced batch can prove standstill again.
        let poll_time = if self.realtime_motion {
            boottime_ms()
        } else {
            now
        };
        self.motion_batch_fresh = self
            .last_pump_ms
            .is_some_and(|last| now >= last && now - last <= 700)
            && self
                .last_motion_poll_ms
                .is_some_and(|last| poll_time >= last && poll_time - last <= 700);
        // A queued frame arrived no earlier than the previous complete drain.
        // Use that conservative lower bound, never the time after a slow bus
        // publish, so draining backlog cannot make old motion appear fresh.
        self.motion_batch_sample_ms = self.last_motion_poll_ms.unwrap_or(poll_time);
        self.last_motion_poll_ms = Some(poll_time);
        self.last_pump_ms = Some(now);
        // Bound receive work even under a continuously busy/malicious CAN link.
        // An incomplete drain cannot establish a new arrival-time lower bound.
        let mut frames = Vec::with_capacity(256);
        for _ in 0..256 {
            let Some(frame) = dev.recv() else {
                break;
            };
            frames.push(frame);
        }
        if frames.len() == 256 {
            self.motion_batch_fresh = false;
            self.last_motion_poll_ms = None;
        }
        if !self.motion_batch_fresh
            && !self.motion_cleared_published
            && bus
                .state_push(
                    StateKey::EngineEcu,
                    &[
                        ("motion:stopped".into(), Val::Bool(false)),
                        ("motion:sample-boottime-ms".into(), Val::Absent),
                    ],
                )
                .is_ok()
        {
            self.motion_cleared_published = true;
        }
        for frame in frames {
            // Raw traffic, including IDs the decoder does not consume: the
            // summary describes what the controller sent, not what was useful.
            *self.frame_counts.entry(frame.id).or_insert(0) += 1;
            self.on_frame(frame, bus, dev, now);
        }
        self.sync_vehicle(bus, dev, now);
        self.sync_batteries(bus, dev, now);
        self.sync_settings(bus, dev, now);
    }

    /// Emit one summary per elapsed 60 s period and reset the counts. A period
    /// with no frames logs nothing.
    fn sample_frame_summary(&mut self, now: u64) {
        if now >= self.next_frame_summary_ms {
            self.next_frame_summary_ms = now.saturating_add(FRAME_SUMMARY_INTERVAL_MS);
            if self.frame_counts.is_empty() {
                return;
            }
            let counts = std::mem::take(&mut self.frame_counts);
            let total: u64 = counts.values().sum();
            let ids = counts.len();
            // BTreeMap iterates in ascending ID order.
            let per_id: Vec<String> = counts
                .iter()
                .map(|(id, n)| format!("{id:03X} x{n}"))
                .collect();
            self.frame_summaries.push(format!(
                "CAN {}s: {total} frames from {ids} IDs: {}",
                FRAME_SUMMARY_INTERVAL_MS / 1_000,
                per_id.join(" ")
            ));
        }
    }

    // --------------------------------------------------------------------- frames

    fn on_frame(&mut self, frame: Frame, bus: &mut impl Bus, dev: &mut dyn CanDevice, now: u64) {
        if !self.ecu.handle_frame(&frame, now, dev) {
            return;
        }
        // A recognised, well-formed frame proves the transport works; the
        // reconnect backend uses this to clear its failure latch.
        dev.note_frame_accepted();
        // Only status1 actually contains wheel RPM and raw speed. A voltage,
        // odometer or unrelated frame must never refresh cached motion proof.
        if frame.id == ID_STATUS1 && frame.len >= 8 && self.motion_batch_fresh {
            self.motion_sequence = self.motion_sequence.saturating_add(1);
            let sample = self.motion_batch_sample_ms;
            self.motion_cleared_published = false;
            let _ = bus.state_push(
                StateKey::EngineEcu,
                &[
                    (
                        "motion:source".into(),
                        Val::Text(self.motion_source.clone()),
                    ),
                    (
                        "motion:sequence".into(),
                        Val::Int(self.motion_sequence as i64),
                    ),
                    ("motion:sample-boottime-ms".into(), Val::Int(sample as i64)),
                    (
                        "motion:stopped".into(),
                        Val::Bool(self.ecu.raw_speed() == 0 && self.ecu.rpm() == 0),
                    ),
                ],
            );
        }
        let genuine_status3 = frame.id == ID_STATUS3;
        let notify_odometer = genuine_status3 && self.accept_status3_odometer();

        let status = self.build_status();
        let published = self.send_status(bus, &status).is_ok();

        let ecu_config: EcuConfigStatus = self.ecu.config_report().into();
        if Some(ecu_config) != self.last_ecu_config && self.send_ecu_config(bus, ecu_config).is_ok()
        {
            self.last_ecu_config = Some(ecu_config);
        }

        if notify_odometer && published {
            self.last_live_odometer = status.odometer;
            self.last_live_ok = true;
        }

        if !self.watchdog.active() {
            self.diag.update(status.fault_code, now);
        }

        let actions = self.kers.update_vehicle_stopped(status.speed == 0);
        self.apply_kers_actions(actions, bus, dev, now);
        let actions = self.kers.update_ecu_kers(self.ecu.kers_ecu_enabled());
        self.apply_kers_actions(actions, bus, dev, now);
    }

    fn build_status(&self) -> Status {
        let reason = self.kers.reason();
        let regen: RegenState = apply_observed_regen(
            compute_regen(
                self.ecu.kers_policy_enabled(),
                reason,
                self.ecu.rpm() as i64,
                self.ecu.voltage() as i64,
                self.ecu.accepted_regen_voltage() as i64,
                self.ecu.accepted_regen_current() as i64,
            ),
            self.ecu.current() as i64,
        );
        // While E20 is active the watchdog owns the fault surface: the status
        // carries the synthetic code even if a frame slipped in before the next
        // tick confirmed recovery.
        let (fault_code, fault_desc) = if self.watchdog.active() {
            (
                FAULT_ECU_COMM_LOST,
                map_fault(FAULT_ECU_COMM_LOST).1.description.into_owned(),
            )
        } else {
            let code = self.ecu.fault_code();
            let desc = if code != 0 {
                map_fault(code).1.description.into_owned()
            } else {
                String::new()
            };
            (code, desc)
        };
        Status {
            voltage: self.ecu.voltage(),
            current: self.ecu.current(),
            rpm: self.ecu.rpm(),
            speed: self.ecu.speed(),
            raw_speed: self.ecu.raw_speed(),
            corrected_speed: self.ecu.corrected_speed(),
            throttle_on: self.ecu.throttle_on(),
            brake_on: self.ecu.brake_on(),
            power_mw: self.ecu.power_mw(),
            energy_consumed_mwh: self.ecu.energy_consumed_mwh(),
            energy_recovered_mwh: self.ecu.energy_recovered_mwh(),
            temperature: self.ecu.temperature(),
            fault_code,
            fault_desc,
            odometer: self.odometer,
            odometer_valid: self.odometer_valid,
            kers_active: self.ecu.kers_ecu_enabled(),
            boost_enabled: self.ecu.boost_enabled(),
            accepted_regen_voltage: self.ecu.accepted_regen_voltage(),
            accepted_regen_current: self.ecu.accepted_regen_current(),
            regen_available: regen.available,
            regen_reason: regen.reason,
            regen_expected_ma: regen.expected_ma,
            gear: self.ecu.gear(),
            firmware_version: self.ecu.firmware_version(),
            warranty_date: self.ecu.warranty_date(),
            ecu_status_enabled: self.ecu.ecu_status_enabled(),
            boost_active: self.ecu.boost_active(),
            gear_mode_enabled: self.ecu.gear_mode_enabled(),
            gear_ratios: self.ecu.gear_ratios(),
            software_version: self.ecu.software_version(),
        }
    }

    // ------------------------------------------------------------------- publish

    /// Publish changed `engine-ecu` state fields; the first call writes all fields.
    fn send_status(&mut self, bus: &mut impl Bus, s: &Status) -> Result<(), BusError> {
        let first = !self.tx_has_last;
        let l = &self.tx_last;
        let mut fields: Vec<(String, Val)> = Vec::new();

        let add = |fields: &mut Vec<(String, Val)>, key: &str, val: Val, changed: bool| {
            if first || changed {
                fields.push((key.to_string(), val));
            }
        };

        add(
            &mut fields,
            "motor:voltage",
            Val::Int(s.voltage as i64),
            s.voltage != l.voltage,
        );
        add(
            &mut fields,
            "motor:current",
            Val::Int(s.current as i64),
            s.current != l.current,
        );
        add(&mut fields, "rpm", Val::Int(s.rpm as i64), s.rpm != l.rpm);
        add(
            &mut fields,
            "speed",
            Val::Int(s.speed as i64),
            s.speed != l.speed,
        );
        add(
            &mut fields,
            "raw-speed",
            Val::Int(s.raw_speed as i64),
            s.raw_speed != l.raw_speed,
        );
        add(
            &mut fields,
            "corrected-speed",
            Val::Int(s.corrected_speed as i64),
            s.corrected_speed != l.corrected_speed,
        );
        add(
            &mut fields,
            "throttle",
            text(on_off(s.throttle_on)),
            s.throttle_on != l.throttle_on,
        );
        add(
            &mut fields,
            "brake",
            text(on_off(s.brake_on)),
            s.brake_on != l.brake_on,
        );
        add(
            &mut fields,
            "power",
            Val::Int(s.power_mw),
            s.power_mw != l.power_mw,
        );
        add(
            &mut fields,
            "energy:consumed",
            Val::Int(s.energy_consumed_mwh as i64),
            s.energy_consumed_mwh != l.energy_consumed_mwh,
        );
        add(
            &mut fields,
            "energy:recovered",
            Val::Int(s.energy_recovered_mwh as i64),
            s.energy_recovered_mwh != l.energy_recovered_mwh,
        );
        add(
            &mut fields,
            "temperature",
            Val::Int(s.temperature as i64),
            s.temperature != l.temperature,
        );
        add(
            &mut fields,
            "fault:code",
            Val::Int(s.fault_code as i64),
            s.fault_code != l.fault_code,
        );
        add(
            &mut fields,
            "fault:description",
            text(&s.fault_desc),
            s.fault_desc != l.fault_desc,
        );
        if s.odometer_valid && (first || !l.odometer_valid || s.odometer != l.odometer) {
            fields.push(("odometer".to_string(), Val::Int(s.odometer as i64)));
        }
        add(
            &mut fields,
            "kers",
            text(on_off(s.kers_active)),
            s.kers_active != l.kers_active,
        );
        add(
            &mut fields,
            "boost",
            text(on_off(s.boost_enabled)),
            s.boost_enabled != l.boost_enabled,
        );
        add(
            &mut fields,
            "kers-accepted-voltage",
            Val::Int(s.accepted_regen_voltage as i64),
            s.accepted_regen_voltage != l.accepted_regen_voltage,
        );
        add(
            &mut fields,
            "kers-accepted-current",
            Val::Int(s.accepted_regen_current as i64),
            s.accepted_regen_current != l.accepted_regen_current,
        );
        add(
            &mut fields,
            "regen-available",
            text(on_off(s.regen_available)),
            s.regen_available != l.regen_available,
        );
        add(
            &mut fields,
            "regen-reason",
            text(s.regen_reason),
            s.regen_reason != l.regen_reason,
        );
        add(
            &mut fields,
            "regen-expected",
            Val::Int(s.regen_expected_ma),
            s.regen_expected_ma != l.regen_expected_ma,
        );
        add(
            &mut fields,
            "gear",
            Val::Int(s.gear as i64),
            s.gear != l.gear,
        );
        add(
            &mut fields,
            "ecu-status",
            text(enabled_disabled(s.ecu_status_enabled)),
            s.ecu_status_enabled != l.ecu_status_enabled,
        );
        add(
            &mut fields,
            "boost-status",
            text(enabled_disabled(s.boost_active)),
            s.boost_active != l.boost_active,
        );
        add(
            &mut fields,
            "gear-mode",
            text(enabled_disabled(s.gear_mode_enabled)),
            s.gear_mode_enabled != l.gear_mode_enabled,
        );
        // firmware / motor spec block, only once the ECU has reported it.
        if s.firmware_version != 0 && (first || s.firmware_version != l.firmware_version) {
            fields.push((
                "fw-version".to_string(),
                text(&format!("{:08X}", s.firmware_version)),
            ));
            fields.push((
                "motor:rated-power-kw".to_string(),
                Val::Int(s.software_version.motor_rated_power_kw as i64),
            ));
            fields.push((
                "motor:max-speed-kmh".to_string(),
                Val::Int(s.software_version.motor_max_speed_kmh as i64),
            ));
            fields.push((
                "fw:base-version".to_string(),
                text(&s.software_version.base_version),
            ));
            fields.push((
                "fw:app-version".to_string(),
                text(&s.software_version.app_version),
            ));
        }
        if s.warranty_date != 0 && (first || s.warranty_date != l.warranty_date) {
            fields.push((
                "warranty-date".to_string(),
                text(&format!("{:08X}", s.warranty_date)),
            ));
        }
        let r = s.gear_ratios;
        if (r.high_current != 0
            || r.mid_current != 0
            || r.low_current != 0
            || r.high_torque != 0
            || r.mid_torque != 0
            || r.low_torque != 0)
            && (first || r != l.gear_ratios)
        {
            fields.push((
                "gear:high-current-ratio".to_string(),
                Val::Int(r.high_current as i64),
            ));
            fields.push((
                "gear:mid-current-ratio".to_string(),
                Val::Int(r.mid_current as i64),
            ));
            fields.push((
                "gear:low-current-ratio".to_string(),
                Val::Int(r.low_current as i64),
            ));
            fields.push((
                "gear:high-torque-ratio".to_string(),
                Val::Int(r.high_torque as i64),
            ));
            fields.push((
                "gear:mid-torque-ratio".to_string(),
                Val::Int(r.mid_torque as i64),
            ));
            fields.push((
                "gear:low-torque-ratio".to_string(),
                Val::Int(r.low_torque as i64),
            ));
        }

        if !fields.is_empty() {
            bus.state_push(StateKey::EngineEcu, &fields)?;
        }

        // Only suppress unchanged fields after the bus has confirmed the update.
        let mut stored = s.clone();
        if !stored.odometer_valid && self.tx_last.odometer_valid {
            stored.odometer = self.tx_last.odometer;
            stored.odometer_valid = true;
        }
        self.tx_last = stored;
        self.tx_has_last = true;
        Ok(())
    }

    /// Publish ECU config fields: any group whose canonical value is zero is
    /// published as `Absent`, so callers can distinguish "not reported" from a
    /// real zero.
    fn send_ecu_config(&mut self, bus: &mut impl Bus, c: EcuConfigStatus) -> Result<(), BusError> {
        let mut fields: Vec<(String, Val)> = Vec::new();
        let absent = Val::Absent;
        if c.over_voltage_threshold_mv != 0 {
            fields.push((
                "config:ov-threshold-mv".to_string(),
                Val::Int(c.over_voltage_threshold_mv as i64),
            ));
            fields.push((
                "config:uv-threshold-mv".to_string(),
                Val::Int(c.under_voltage_threshold_mv as i64),
            ));
        } else {
            fields.push(("config:ov-threshold-mv".to_string(), absent.clone()));
            fields.push(("config:uv-threshold-mv".to_string(), absent.clone()));
        }
        if c.speed_limit_ratio != 0 {
            fields.push((
                "config:speed-limit-ratio".to_string(),
                Val::Int(c.speed_limit_ratio as i64),
            ));
        } else {
            fields.push(("config:speed-limit-ratio".to_string(), absent.clone()));
        }
        if c.wheel_circumference_cm != 0 {
            fields.push((
                "config:wheel-circumference-cm".to_string(),
                Val::Int(c.wheel_circumference_cm as i64),
            ));
        } else {
            fields.push(("config:wheel-circumference-cm".to_string(), absent.clone()));
        }
        if c.max_phase_current_ma != 0 {
            fields.push((
                "config:max-phase-current-ma".to_string(),
                Val::Int(c.max_phase_current_ma as i64),
            ));
            fields.push((
                "config:startup-phase-current-ma".to_string(),
                Val::Int(c.startup_phase_current_ma as i64),
            ));
        } else {
            fields.push(("config:max-phase-current-ma".to_string(), absent.clone()));
            fields.push((
                "config:startup-phase-current-ma".to_string(),
                absent.clone(),
            ));
        }
        bus.state_push(StateKey::EngineEcu, &fields)?;
        Ok(())
    }

    /// Store the KERS inhibit reason; `Unknown` reports as `none` on the wire.
    fn set_kers_reason_off(&self, reason: KersReason, bus: &mut impl Bus) -> Result<(), BusError> {
        let wire = reason.wire();
        bus.state_push(
            StateKey::EngineEcu,
            &[("kers-reason-off".to_string(), text(wire))],
        )?;
        Ok(())
    }

    // ------------------------------------------------------------------ odometer

    /// Persist a Status3 odometer reading and return whether the live value
    /// changed and should be notified.
    pub fn accept_status3_odometer(&mut self) -> bool {
        if !self.ecu.odometer_valid() {
            return false;
        }
        let odometer = self.ecu.odometer();
        self.odometer = odometer;
        self.odometer_valid = true;
        if !self.persisted_valid || odometer != self.persisted_odometer {
            // A failed save is retried on the next Status3; nothing else
            // remembers it.
            if self.store.save(odometer).is_ok() {
                self.persisted_odometer = odometer;
                self.persisted_valid = true;
            }
        }
        !self.last_live_ok || odometer != self.last_live_odometer
    }

    fn load_cached_odometer(&mut self, bus: &mut impl Bus) {
        match self.store.load() {
            Ok(Some(odometer)) => {
                self.odometer = odometer;
                self.odometer_valid = true;
                self.persisted_odometer = odometer;
                self.persisted_valid = true;
                // The bus push is the notification: it emits the changed field.
                let _ = bus.state_push(
                    StateKey::EngineEcu,
                    &[("odometer".to_string(), Val::Int(odometer as i64))],
                );
            }
            Ok(None) | Err(_) => {
                // No valid cache: clear whatever a previous process left, so
                // consumers do not trust a stale odometer.
                self.odometer = 0;
                self.odometer_valid = false;
                let _ = bus.state_push(
                    StateKey::EngineEcu,
                    &[("odometer".to_string(), Val::Absent)],
                );
            }
        }
    }

    // -------------------------------------------------------------------- faults

    /// Update the broker's fault state: a clear names the code being cleared, so
    /// both an A → B transition and an A → none clear retire A.
    fn report_fault(&mut self, fault: Fault, bus: &mut impl Bus) {
        let prev = self.last_fault;
        self.last_fault = fault;
        let cleared = prev != FAULT_NONE && prev != fault;
        if cleared {
            log::info!("ECU fault {} cleared", prev);
        }
        if fault == FAULT_NONE {
            if prev != FAULT_NONE {
                let _ = bus.fault_clear(FAULT_GROUP, &prev.to_string());
            }
            return;
        }
        if cleared {
            let _ = bus.fault_clear(FAULT_GROUP, &prev.to_string());
        }
        let (_, cfg) = map_fault(fault);
        if prev != fault {
            if cfg.unknown {
                log::warn!("unrecognised ECU fault code {fault} raised (not in fault table)");
            } else {
                log::warn!("ECU fault {} raised: {}", fault, cfg.description);
            }
        }
        let _ = bus.fault_raise(FAULT_GROUP, &fault.to_string());
    }

    // --------------------------------------------------------------------- kers

    fn apply_kers_actions(
        &mut self,
        actions: KersActions,
        bus: &mut impl Bus,
        dev: &mut dyn CanDevice,
        now: u64,
    ) {
        if let Some(reason) = actions.reason {
            let _ = self.set_kers_reason_off(reason, bus);
        }
        if let Some(enabled) = actions.enable {
            log::debug!(
                "KERS command: {}",
                if enabled { "enabled" } else { "disabled" }
            );
            self.ecu.set_kers_enabled(enabled, now, dev);
        }
    }

    // ----------------------------------------------------------------- bus state

    /// The watchdog tick's `vehicle` read: one read per 500 ms grid refreshes
    /// the transmit gate, the parked flag and the commanded-state probe. A
    /// failed read is not an observation — the previous power state stands —
    /// but it still consumes the tick. Returns true when a read landed, which
    /// is when the watchdog evaluates (a read error skips evaluation).
    fn refresh_power(&mut self, bus: &mut impl Bus, now: u64) -> bool {
        if let Some(last) = self.last_power_read_ms {
            if now.saturating_sub(last) < POWER_READ_TICK_MS {
                return false;
            }
        }
        self.last_power_read_ms = Some(now);
        let Ok(vehicle) = bus.state_get(StateKey::Vehicle) else {
            return false;
        };
        // Expected to talk iff `scootie-vehicle` commanded engine-power ON and
        // the battery supplies the 48 V rail. Both must hold; an absent key is
        // the empty string and compares false.
        let on = field_text(&vehicle, "engine-power").as_deref() == Some("on")
            && field_text(&vehicle, "main-power").as_deref() == Some("on");
        let state = if on { PowerState::On } else { PowerState::Off };
        self.ecu.set_powered(state, now);
        self.power_pending = false;
        self.ecu
            .set_parked(field_text(&vehicle, "state").as_deref() == Some("parked"));
        true
    }

    /// One comm-lost evaluation on the power tick. The watcher decides; the
    /// service sends its probe through the gated transmit path and owns the E20
    /// fault surface, so nothing here fabricates liveness.
    fn watchdog_tick(&mut self, bus: &mut impl Bus, dev: &mut dyn CanDevice, now: u64) {
        self.watchdog.observe(
            self.ecu.last_frame_ms(),
            self.ecu.power_on_ms(),
            self.ecu.speed(),
        );
        // Link attribution first: a stale or failed link sample cannot latch a
        // fault, and the backend's own cause covers a missing receive socket.
        let cause = self
            .link
            .failure(now)
            .or_else(|| dev.unavailable().map(str::to_string));
        self.watchdog.set_transport_cause(cause.as_deref());

        let was = self.watchdog.active();
        let powered = self.ecu.power_state() == PowerState::On;
        let active = self.watchdog.evaluate_at(now, powered);
        if self.watchdog.take_probe_request() {
            self.ecu.request_status(now, dev);
        }
        if active != was {
            if active {
                self.raise_comm_lost(bus);
            } else {
                self.clear_comm_lost(bus, now);
            }
        }
    }

    /// Handle comm-lost activation: invalidate the cached ECU fault, drop any
    /// pending debounce, and raise E20 once on the fault surface.
    fn raise_comm_lost(&mut self, bus: &mut impl Bus) {
        self.ecu.invalidate_fault();
        self.diag.reset();
        self.write_fault_fields(bus, FAULT_ECU_COMM_LOST);
        self.report_fault(FAULT_ECU_COMM_LOST, bus);
    }

    /// Handle comm-lost clear: republish whatever the ECU last reported (0
    /// clears) and hand the code back to the debounce.
    fn clear_comm_lost(&mut self, bus: &mut impl Bus, now: u64) {
        let code = self.ecu.fault_code();
        self.write_fault_fields(bus, code);
        self.report_fault(FAULT_NONE, bus);
        self.diag.update(code, now);
    }

    /// Overwrite the `engine-ecu` fault fields while no frames are arriving, and
    /// keep the publish-on-change baseline consistent so the next status does
    /// not repeat them.
    fn write_fault_fields(&mut self, bus: &mut impl Bus, code: u32) {
        let desc = map_fault(code).1.description.into_owned();
        self.tx_last.fault_code = code;
        self.tx_last.fault_desc = desc.clone();
        let _ = bus.state_push(
            StateKey::EngineEcu,
            &[
                ("fault:code".to_string(), Val::Int(code as i64)),
                ("fault:description".to_string(), text(&desc)),
            ],
        );
    }

    fn sync_vehicle(&mut self, bus: &mut impl Bus, dev: &mut dyn CanDevice, now: u64) {
        let Ok(vehicle) = bus.state_get(StateKey::Vehicle) else {
            return;
        };
        let on = field_text(&vehicle, "engine-power").as_deref() == Some("on")
            && field_text(&vehicle, "main-power").as_deref() == Some("on");
        let desired = if on { PowerState::On } else { PowerState::Off };
        self.power_pending = desired != self.ecu.power_state();
        let state = field_text(&vehicle, "state");
        if state == self.seen_vehicle_state {
            return;
        }
        self.seen_vehicle_state = state.clone();
        let state = state.as_deref().unwrap_or("");
        log::info!(
            "vehicle state: {}",
            if state.is_empty() { "unknown" } else { state }
        );
        self.ecu.set_parked(state == "parked");
        let actions = self.kers.set_ready_to_drive(state == "ready-to-drive", now);
        self.apply_kers_actions(actions, bus, dev, now);
    }

    fn sync_batteries(&mut self, bus: &mut impl Bus, dev: &mut dyn CanDevice, now: u64) {
        for (idx, key) in [StateKey::Battery0, StateKey::Battery1]
            .into_iter()
            .enumerate()
        {
            let Ok(h) = bus.state_get(key) else {
                continue;
            };
            let active = field_text(&h, "state").as_deref() == Some("active");
            let temp = parse_temp_state(&field_text(&h, "temperature-state").unwrap_or_default());
            if self.seen_battery[idx] == Some((active, temp)) {
                continue;
            }
            self.seen_battery[idx] = Some((active, temp));
            self.battery.set_state(idx, active, temp);
            let actions = self.kers.set_temp_state(self.battery.active_temp_state());
            self.apply_kers_actions(actions, bus, dev, now);
            self.apply_kers_power();
        }
    }

    fn load_settings(&mut self, bus: &mut impl Bus, dev: &mut dyn CanDevice, now: u64) {
        for key in [S_BOOST, S_KERS, S_KERS_POWER, S_KERS_POWER_DUAL] {
            let v = bus.get_field(StateKey::Settings, key).ok().flatten();
            if let Some(ref val) = v {
                self.seen_settings.insert(key.to_string(), val.clone());
            }
            self.apply_setting(key, v, bus, dev, now);
        }
    }

    fn sync_settings(&mut self, bus: &mut impl Bus, dev: &mut dyn CanDevice, now: u64) {
        let watched = [S_BOOST, S_KERS, S_KERS_POWER, S_KERS_POWER_DUAL];
        let mut changed: Vec<(&str, Option<String>)> = Vec::new();
        for key in watched {
            let Ok(v) = bus.get_field(StateKey::Settings, key) else {
                return;
            };
            if v != self.seen_settings.get(key).cloned() {
                match &v {
                    Some(val) => {
                        self.seen_settings.insert(key.to_string(), val.clone());
                    }
                    None => {
                        self.seen_settings.remove(key);
                    }
                }
                changed.push((key, v));
            }
        }
        for (key, value) in changed {
            self.apply_setting(key, value, bus, dev, now);
        }
    }

    fn apply_setting(
        &mut self,
        key: &str,
        value: Option<String>,
        bus: &mut impl Bus,
        dev: &mut dyn CanDevice,
        now: u64,
    ) {
        match key {
            S_BOOST => {
                if value.is_some() {
                    log::info!(
                        "boost setting: enabled={}",
                        value.as_deref() == Some("true")
                    );
                }
                self.ecu
                    .set_boost_enabled(value.as_deref() == Some("true"), now, dev);
            }
            S_KERS => {
                let enabled = kers_setting_enabled(value.as_deref().unwrap_or(""));
                if value.is_some() {
                    log::info!("KERS setting: enabled={enabled}");
                }
                let actions = self.kers.set_settings_enabled(enabled);
                self.apply_kers_actions(actions, bus, dev, now);
            }
            S_KERS_POWER => {
                self.kers_power_single =
                    parse_u16(value.as_deref()).unwrap_or(crate::can::DEFAULT_KERS_CURRENT_MA);
                self.apply_kers_power();
            }
            S_KERS_POWER_DUAL => match parse_u16(value.as_deref()) {
                Some(ma) => {
                    self.kers_power_dual = ma;
                    self.has_dual_power = true;
                }
                None => {
                    self.kers_power_dual = crate::can::DEFAULT_KERS_CURRENT_MA;
                    self.has_dual_power = false;
                }
            },
            _ => {}
        }
    }

    /// Select the KERS current cap: the dual value is only used once explicitly
    /// configured and two batteries are active.
    fn apply_kers_power(&mut self) {
        let current = if self.has_dual_power && self.battery.dual_active() {
            self.kers_power_dual
        } else {
            self.kers_power_single
        };
        self.ecu.set_kers_current(current);
    }
}

/// Interpret the `engine-ecu.kers` setting: `disabled` and `false` mean off;
/// anything else (including unset) means enabled.
pub fn kers_setting_enabled(val: &str) -> bool {
    val != "disabled" && val != "false"
}

fn parse_u16(v: Option<&str>) -> Option<u16> {
    v.and_then(|s| s.parse::<u16>().ok())
}

fn text(s: &str) -> Val {
    Val::Text(s.to_string())
}

fn on_off(b: bool) -> &'static str {
    if b {
        "on"
    } else {
        "off"
    }
}

fn enabled_disabled(b: bool) -> &'static str {
    if b {
        "enabled"
    } else {
        "disabled"
    }
}
