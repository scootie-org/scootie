//! The motion service: the reactive chip-profile derivation, the interrupt
//! path and the sensor/heading telemetry, driven by an explicit clock.
//!
//! State watching, periodic polling, and evdev input handling are driven
//! through explicit `pump` / `advance_to` steps: callers update bus state and
//! call `pump`, which diffs the watched keys and dispatches change events,
//! while `advance_to` runs the pollers and settle deadlines deterministically
//! on a virtual clock.

use scootie_bus::broker::{field_text, Val};
use scootie_bus::client::Invoke;
use scootie_bus::state_keys_capnp::StateKey;

use crate::bus::Bus;
use crate::config::ServiceConfig;
use crate::consts::{
    ACCEL_SCALE_G, GYRO_CAL_SAMPLES, GYRO_SCALE_DPS, HEADING_INTERVAL_MS, TOPIC_MAXLEN, T_HEADING,
    T_INTERRUPT, T_INTERRUPT_POLL_MS, T_SENSORS,
};
use crate::controller::{Apply, Controller};
use crate::device::{Imu, ImuError};
use crate::heading::{
    self, apply_orientation, estimate_accuracy_deg, magnitude, tilt_compensated, Calibration,
    HeadingFilter,
};
use crate::profile::{derive, Profile};
use crate::rpc;

/// What `serve_rpc_once` handled.
#[derive(Debug)]
pub struct RpcHandled {
    pub method: String,
    /// True when the handler answered inside the call. False when the apply
    /// settle is still pending: the reply is sent from `advance_to` once the
    /// profile is actually in the registers (the 100 ms window is load-bearing,
    /// so the RPC path must not collapse it).
    pub replied: bool,
}

pub struct Service {
    pub cfg: ServiceConfig,
    pub cal: Calibration,
    controller: Controller,
    filter: HeadingFilter,
    now: u64,
    /// Wall clock (Unix epoch ms on hardware via `set_wall_ms`; starts at 0 and
    /// tracks `now` deltas in virtual-clock scenarios when unseeded).
    wall_ms: u64,
    seen_alarm: Option<String>,
    seen_pm: Option<String>,
    seen_wakeup_seq: u64,
    /// Set only once `Imu::init` succeeded; the RPC answers `programmed:false`
    /// (never a deadline) when the chip is not there.
    initialized: bool,
    retry_init_at: u64,
    unbind_deadline_ms: Option<u64>,
    next_sensor_ms: u64,
    next_heading_ms: u64,
    next_interrupt_ms: u64,
    wake_from_hibernation: bool,
    error_count: u64,
    last_error: String,
    /// Concurrent prepare callers share one bounded hardware settle.
    pending_rpcs: Vec<u64>,
    /// Explicit PM preparation survives alarm changes until PM returns running.
    wake_profile_requested: bool,
    /// True while gyro (BMG160 deep suspend) and mag (BMM150 suspend) are asleep
    /// for suspend/hibernation.
    aux_suspended: bool,
}

impl Service {
    pub fn new(cfg: ServiceConfig) -> Service {
        let sensor_interval = (1_000u64 / cfg.polling_rate_hz.max(1) as u64).max(1);
        Service {
            cfg,
            cal: Calibration::default(),
            controller: Controller::new(),
            filter: HeadingFilter::default(),
            now: 0,
            wall_ms: 0,
            seen_alarm: None,
            seen_pm: None,
            seen_wakeup_seq: 0,
            initialized: false,
            retry_init_at: 0,
            unbind_deadline_ms: None,
            next_sensor_ms: sensor_interval,
            next_heading_ms: HEADING_INTERVAL_MS,
            next_interrupt_ms: 0,
            wake_from_hibernation: false,
            error_count: 0,
            last_error: String::new(),
            pending_rpcs: Vec::new(),
            wake_profile_requested: false,
            aux_suspended: false,
        }
    }

    pub fn wall_ms(&self) -> u64 {
        self.wall_ms
    }

    pub fn set_wall_ms(&mut self, ms: u64) {
        self.wall_ms = ms;
    }

    pub fn current_profile(&self) -> Option<Profile> {
        self.controller.current()
    }

    pub fn interrupt_enabled(&self) -> bool {
        self.controller.interrupt_enabled()
    }

    pub fn aux_suspended(&self) -> bool {
        self.aux_suspended
    }

    fn streaming_active(&self) -> bool {
        self.cfg.streaming_enabled
            && !self.aux_suspended
            && self.controller.current() != Some(Profile::Idle)
    }

    fn sensor_interval_ms(&self) -> u64 {
        (1_000u64 / self.cfg.polling_rate_hz.max(1) as u64).max(1)
    }

    fn rebase_streaming_deadlines(&mut self) {
        let sensor_interval = self.sensor_interval_ms();
        self.next_sensor_ms = self.now.saturating_add(sensor_interval);
        self.next_heading_ms = self.now.saturating_add(HEADING_INTERVAL_MS);
    }

    /// Earliest armed work (interrupt poll, apply settle, or optional streaming).
    pub fn next_deadline(&self) -> Option<u64> {
        if !self.initialized {
            return Some(self.retry_init_at);
        }
        let streaming = self.streaming_active();
        [
            streaming.then_some(self.next_sensor_ms),
            streaming.then_some(self.next_heading_ms),
            self.controller
                .interrupt_enabled()
                .then_some(self.next_interrupt_ms.max(self.now)),
            self.controller.next_deadline(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// `service.Start()` (motion.md "Startup Invariants"): unbind, initialise,
    /// read `INT_STATUS_0` **before** the first apply, publish the initial
    /// status, apply `Idle`, register the RPC method.
    pub fn start(&mut self, bus: &mut dyn Bus, dev: &mut dyn Imu) {
        if let Err(e) = bus.rpc_register(rpc::METHOD_PREPARE_HIBERNATION) {
            self.record_error(bus, &format!("rpc register: {e}"));
        }
        if let Ok(pm) = bus.state_get(StateKey::PowerManager) {
            if let Some(seq) =
                field_text(&pm, "wakeup-seq").and_then(|v| v.trim().parse::<u64>().ok())
            {
                self.seen_wakeup_seq = seq;
            }
        }
        self.initialize(bus, dev);
    }

    fn initialize(&mut self, bus: &mut dyn Bus, dev: &mut dyn Imu) {
        match dev.poll_unbind_kernel_driver() {
            Ok(false) => {
                let deadline = *self
                    .unbind_deadline_ms
                    .get_or_insert_with(|| self.now.saturating_add(2_000));
                if self.now < deadline {
                    self.retry_init_at = self.now.saturating_add(50);
                    return;
                }
                self.unbind_deadline_ms = None;
            }
            Ok(true) | Err(_) => {
                self.unbind_deadline_ms = None;
            }
        }
        self.retry_init_at = self.now.saturating_add(2_000);
        if let Err(e) = dev.init() {
            self.record_error(bus, &format!("sensor init: {e}"));
            let _ = bus.state_push(
                StateKey::Motion,
                &[("initialized".into(), Val::Text("false".into()))],
            );
            return;
        }
        self.initialized = true;
        self.aux_suspended = false;
        self.rebase_streaming_deadlines();
        log::info!("BMX055 initialized; calibrating gyro");
        if let Err(e) = dev.calibrate_gyro(GYRO_CAL_SAMPLES) {
            self.record_error(bus, &format!("gyro calibration: {e}"));
        }

        // Step 5: read the latch BEFORE the first apply, whose soft reset and
        // clears would erase it.
        self.wake_from_hibernation = dev
            .read_int_status_0()
            .map(crate::consts::status_latched)
            .unwrap_or(false);

        self.publish_initial(bus);

        // Step 6: always apply Idle — defends against a half-state from a
        // previous owner.
        let now = self.now;
        if let Err(e) = self.controller.begin_apply(Profile::Idle, dev, now) {
            self.record_error(bus, &format!("apply idle: {e}"));
        }
    }

    /// The bus "subscription" step: diff the watched keys, re-derive the chip
    /// profile from `(alarm.status, power-manager.state)` and apply it.
    pub fn pump(&mut self, bus: &mut dyn Bus, dev: &mut dyn Imu) {
        if !self.initialized {
            return;
        }
        let Ok(alarm) = bus.state_get(StateKey::Alarm) else {
            return;
        };
        let status = field_text(&alarm, "status");
        let Ok(pm) = bus.state_get(StateKey::PowerManager) else {
            return;
        };
        let state = field_text(&pm, "state");
        let wakeup_seq = field_text(&pm, "wakeup-seq")
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let woke = wakeup_seq > self.seen_wakeup_seq;
        if woke {
            self.seen_wakeup_seq = wakeup_seq;
        }

        let released = self.wake_profile_requested && (state.as_deref() == Some("running") || woke);
        if released {
            self.wake_profile_requested = false;
        }
        let changed = released || status != self.seen_alarm || state != self.seen_pm;
        self.seen_alarm = status.clone();
        self.seen_pm = state.clone();
        if !changed {
            self.tick_control(bus, dev);
            return;
        }

        log::debug!("motion inputs changed: alarm={status:?} power={state:?}");
        let p = if self.wake_profile_requested {
            // A positive prepare reply is a hardware promise to PM. Alarm
            // transitions or missing PM state cannot revoke it before sleep.
            Profile::ArmedHibernation
        } else {
            derive(
                status.as_deref().unwrap_or(""),
                state.as_deref().unwrap_or(""),
            )
        };
        if p != Profile::ArmedHibernation {
            self.reply_pending(bus, false);
        }
        let now = self.now;
        let want_suspended = self.wake_profile_requested
            || crate::profile::is_hibernation_imminent(state.as_deref().unwrap_or(""));
        match self.controller.begin_apply(p, dev, now) {
            Err(e) => {
                self.record_error(bus, &format!("apply {}: {e}", p.as_str()));
                self.reply_pending(bus, false);
            }
            Ok(Apply::Started) => {
                if p == Profile::ArmedHibernation {
                    // `begin_apply` already put gyro + mag into suspend after soft_reset.
                    self.aux_suspended = true;
                } else if want_suspended {
                    // `begin_apply` soft-reset the gyro back to normal mode; force
                    // re-suspend below.
                    self.aux_suspended = false;
                }
            }
            Ok(Apply::Unchanged) => {}
        }
        self.reconcile_aux_sensors(bus, dev, want_suspended);
        self.tick_control(bus, dev);
    }

    /// Advance the clock to `target`: close any due apply settle, emit the
    /// wake sentinel, run the interrupt path and the telemetry pollers.
    pub fn advance_to(&mut self, target: u64, bus: &mut dyn Bus, dev: &mut dyn Imu) {
        let delta = target.saturating_sub(self.now);
        self.now = target;
        self.wall_ms = self.wall_ms.saturating_add(delta);
        if !self.initialized {
            if target >= self.retry_init_at {
                self.initialize(bus, dev);
            }
            return;
        }
        self.tick_control(bus, dev);
        self.emit_pending_wake(bus);
        self.tick_interrupt(bus, dev);
        self.tick_streaming(bus, dev);
    }

    /// Blocking read of the next routed RPC invoke (motion.md RPC table) and its
    /// dispatch. A handler whose apply needs the 100 ms settle parks the call
    /// (`RpcHandled::replied == false`) and answers from `advance_to` when the
    /// sequence completes; an idempotent re-apply answers inline.
    pub fn serve_rpc_once(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn Imu,
    ) -> Result<RpcHandled, String> {
        let invoke = bus.next_invoke()?;
        self.handle_invoke(invoke, bus, dev)
    }

    /// Non-blocking drain of every routed RPC invoke currently queued or
    /// readable on `bus`, replying on the same connection.
    pub fn drain_rpcs(&mut self, bus: &mut dyn Bus, dev: &mut dyn Imu) {
        loop {
            match bus.try_next_invoke() {
                Ok(Some(invoke)) => {
                    if let Err(e) = self.handle_invoke(invoke, bus, dev) {
                        log::warn!("scootie-motion: rpc: {e}");
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    log::debug!("scootie-motion: try_next_invoke: {e}");
                    break;
                }
            }
        }
    }

    /// Dispatch a single routed RPC invoke on `bus`.
    pub fn handle_invoke(
        &mut self,
        invoke: Invoke,
        bus: &mut dyn Bus,
        dev: &mut dyn Imu,
    ) -> Result<RpcHandled, String> {
        let Invoke {
            call_id,
            method,
            payload,
        } = invoke;
        if method != rpc::METHOD_PREPARE_HIBERNATION {
            let _ = bus.rpc_reply(call_id, b"", &format!("no handler for {method}"));
            return Err(format!("unknown rpc method {method}"));
        }

        let want = rpc::parse_profile(&payload);
        let want = if want.is_empty() {
            rpc::ARMED_HIBERNATION.to_string()
        } else {
            want
        };
        if want != rpc::ARMED_HIBERNATION {
            let err = format!("unsupported profile for hibernation: {want:?}");
            let _ = bus.rpc_reply(call_id, b"", &err);
            return Err(err);
        }

        // The chip is not yet initialized (or hardware init failed): a
        // well-formed `programmed:false` is the honest answer, so the alarm
        // classifies a refusal instead of waiting out its deadline.
        if !self.initialized || self.pending_rpcs.len() >= 16 {
            let reply = rpc::prepare_hibernation_reply(rpc::ARMED_HIBERNATION, false);
            bus.rpc_reply(call_id, reply.as_bytes(), "")?;
            return Ok(RpcHandled {
                method,
                replied: true,
            });
        }

        // Program the profile, then answer — but only once the sequence has
        // actually completed. `begin_apply` parks the apply at the 100 ms
        // settle; the reply is flushed by `advance_to` when the pin map lands,
        // through the same gate the reactive path uses, so the load-bearing
        // settle is never collapsed on the RPC path.
        let now = self.now;
        match self
            .controller
            .begin_apply(Profile::ArmedHibernation, dev, now)
        {
            Err(e) => {
                self.record_error(bus, &format!("rpc apply armed-hibernation: {e}"));
                let reply = rpc::prepare_hibernation_reply(rpc::ARMED_HIBERNATION, false);
                bus.rpc_reply(call_id, reply.as_bytes(), "")?;
                Ok(RpcHandled {
                    method,
                    replied: true,
                })
            }
            Ok(Apply::Unchanged) => {
                self.wake_profile_requested = true;
                self.reconcile_aux_sensors(bus, dev, true);
                let reply = rpc::prepare_hibernation_reply(rpc::ARMED_HIBERNATION, true);
                bus.rpc_reply(call_id, reply.as_bytes(), "")?;
                Ok(RpcHandled {
                    method,
                    replied: true,
                })
            }
            Ok(Apply::Started) => {
                self.wake_profile_requested = true;
                self.aux_suspended = true;
                self.pending_rpcs.push(call_id);
                Ok(RpcHandled {
                    method,
                    replied: false,
                })
            }
        }
    }

    // ----------------------------------------------------------------- internals

    fn tick_control(&mut self, bus: &mut dyn Bus, dev: &mut dyn Imu) {
        let before = self.controller.interrupt_enabled();
        let now = self.now;
        let succeeded = match self.controller.advance(bus, dev, now) {
            Ok(()) => true,
            Err(e) => {
                self.record_error(bus, &format!("profile apply: {e}"));
                false
            }
        };
        // An empty pending slot can mean failure or cancellation, not success.
        if !succeeded || self.controller.pending_profile().is_none() {
            let programmed = succeeded
                && self.controller.current() == Some(Profile::ArmedHibernation)
                && self.controller.interrupt_enabled();
            self.reply_pending(bus, programmed);
        }
        if self.controller.interrupt_enabled() && !before {
            self.next_interrupt_ms = self.now.saturating_add(T_INTERRUPT_POLL_MS);
            self.rebase_streaming_deadlines();
        }
    }

    fn reply_pending(&mut self, bus: &mut dyn Bus, programmed: bool) {
        if !self.pending_rpcs.is_empty() {
            if programmed {
                log::info!("motion wake profile confirmed after hardware settle");
            } else {
                log::warn!("motion wake profile preparation refused or failed");
            }
        }
        let reply = rpc::prepare_hibernation_reply(rpc::ARMED_HIBERNATION, programmed);
        for call_id in self.pending_rpcs.drain(..) {
            let _ = bus.rpc_reply(call_id, reply.as_bytes(), "");
        }
    }

    fn emit_pending_wake(&mut self, bus: &mut dyn Bus) {
        if !self.wake_from_hibernation || self.controller.current().is_none() {
            return;
        }
        // Publish the live sentinel, then the durable hash backstop
        // (motion.md "Startup Invariants" step 7).
        let ts = self.wall_ms;
        let payload = interrupt_json("wake-hibernation", ts, None);
        let _ = bus.topic_publish(T_INTERRUPT, payload.as_bytes(), TOPIC_MAXLEN);
        let mut fields = vec![("wake-cause".to_string(), Val::Text(ts.to_string()))];
        if let Some(boot_ms) = scootie_bus::sys::try_boottime_ms() {
            fields.push((
                "wake-cause-boottime-ms".to_string(),
                Val::Text(boot_ms.to_string()),
            ));
        }
        let _ = bus.state_push(StateKey::Motion, &fields);
        log::info!("motion wake latch consumed; alarm wake event emitted");
        self.wake_from_hibernation = false;
    }

    fn tick_interrupt(&mut self, bus: &mut dyn Bus, dev: &mut dyn Imu) {
        if !self.controller.interrupt_enabled() {
            // Drain stray evdev events so the IRQ fd cannot stay readable while idle.
            if self.cfg.evdev_device.is_some() {
                let _ = dev.int_edge_pending();
            }
            return;
        }
        // Fast path: the gpio-keys edge (ms latency). Watchdog path: the I²C
        // poller. Both publish the same envelope and clear the same latch.
        if self.cfg.evdev_device.is_some() && dev.int_edge_pending() {
            self.check_interrupt(bus, dev);
        }
        if self.next_interrupt_ms == 0 {
            self.next_interrupt_ms = self.now.saturating_add(T_INTERRUPT_POLL_MS);
        }
        if self.now >= self.next_interrupt_ms {
            self.next_interrupt_ms = self.now.saturating_add(T_INTERRUPT_POLL_MS);
            self.check_interrupt(bus, dev);
        }
    }

    /// Decide the engine from the latched status *before* clearing the latch.
    fn check_interrupt(&mut self, bus: &mut dyn Bus, dev: &mut dyn Imu) {
        let status = match dev.read_int_status_0() {
            Ok(s) => s,
            Err(e) => {
                self.record_error(bus, &format!("read INT_STATUS_0: {e}"));
                return;
            }
        };
        let Some(engine) = crate::consts::engine_for_status(status) else {
            return;
        };

        let ts = self.now;
        log::debug!("motion interrupt engine={engine}");
        let payload = interrupt_json("edge", ts, Some(engine));
        let _ = bus.topic_publish(T_INTERRUPT, payload.as_bytes(), TOPIC_MAXLEN);
        let _ = bus.state_push(
            StateKey::Motion,
            &[(
                "last-interrupt-timestamp".to_string(),
                Val::Text(ts.to_string()),
            )],
        );

        if let Err(e) = dev.clear_latched_interrupt() {
            self.record_error(bus, &format!("clear latched interrupt: {e}"));
        }
    }

    fn reconcile_aux_sensors(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn Imu,
        want_suspended: bool,
    ) {
        if want_suspended == self.aux_suspended {
            return;
        }
        let res = if want_suspended {
            dev.suspend_aux_sensors()
        } else {
            dev.resume_aux_sensors()
        };
        match res {
            Ok(()) => {
                self.aux_suspended = want_suspended;
                if !want_suspended {
                    self.rebase_streaming_deadlines();
                }
                log::info!(
                    "motion aux sensors (gyro+mag) {}",
                    if want_suspended {
                        "suspended"
                    } else {
                        "resumed"
                    }
                );
            }
            Err(e) => {
                self.record_error(
                    bus,
                    &format!(
                        "{} aux sensors: {e}",
                        if want_suspended { "suspend" } else { "resume" }
                    ),
                );
            }
        }
    }

    fn tick_streaming(&mut self, bus: &mut dyn Bus, dev: &mut dyn Imu) {
        if !self.streaming_active() {
            return;
        }
        let need_sensors = self.now >= self.next_sensor_ms;
        let need_heading = self.now >= self.next_heading_ms;
        if !need_sensors && !need_heading {
            return;
        }
        if need_sensors {
            self.next_sensor_ms = self.now.saturating_add(self.sensor_interval_ms());
        }
        if need_heading {
            self.next_heading_ms = self.now.saturating_add(HEADING_INTERVAL_MS);
        }
        // Single I2C sample pass shared between sensors and heading on aligned ticks.
        let accel = match self.vehicle_accel(dev) {
            Ok(v) => v,
            Err(e) => {
                self.record_error(bus, &format!("read accel: {e}"));
                return;
            }
        };
        let gyro = self.vehicle_gyro(dev).unwrap_or([0.0, 0.0, 0.0]);
        let mag_res = self.vehicle_mag(dev);
        if need_sensors {
            let payload = sensor_json(self.now, accel, gyro, mag_res.as_ref().ok().copied());
            let _ = bus.topic_publish(T_SENSORS, payload.as_bytes(), TOPIC_MAXLEN);
        }
        if need_heading {
            match mag_res {
                Ok(mag) => self.publish_heading_sample(bus, accel, mag, magnitude(gyro)),
                Err(e) => self.record_error(bus, &format!("read mag: {e}")),
            }
        }
    }

    fn publish_heading_sample(
        &mut self,
        bus: &mut dyn Bus,
        accel: [f64; 3],
        mag: [f64; 3],
        yaw_rate: f64,
    ) {
        let accel_mag = magnitude(accel);
        let excess_g = (accel_mag - 1.0).abs();
        let tilt_ok = tilt_compensated(accel_mag);
        let (roll, pitch) = if tilt_ok {
            heading::tilt_from_specific_force(accel[0], accel[1], accel[2])
        } else {
            (f64::NAN, f64::NAN)
        };
        let raw = heading::heading_from_vector(&self.cal, mag, roll, pitch);
        let (fast, med, slow) = self.filter.smooth(raw);
        let tilt = heading::tilt_deg(accel);
        let accuracy = estimate_accuracy_deg(tilt, excess_g, yaw_rate, tilt_ok);

        let ts = self.now;
        let payload = heading_json(
            ts,
            raw,
            med,
            fast,
            slow,
            accuracy,
            tilt_ok,
            tilt,
            magnitude(mag),
            excess_g,
            yaw_rate,
        );
        let _ = bus.topic_publish(T_HEADING, payload.as_bytes(), TOPIC_MAXLEN);
    }

    fn vehicle_accel(&self, dev: &mut dyn Imu) -> Result<[f64; 3], ImuError> {
        let raw = dev.read_accel()?;
        let s = [
            raw[0] as f64 / ACCEL_SCALE_G,
            raw[1] as f64 / ACCEL_SCALE_G,
            raw[2] as f64 / ACCEL_SCALE_G,
        ];
        Ok(apply_orientation(&self.cal, s))
    }

    fn vehicle_gyro(&self, dev: &mut dyn Imu) -> Result<[f64; 3], ImuError> {
        let raw = dev.read_gyro()?;
        let s = [
            raw[0] as f64 / GYRO_SCALE_DPS,
            raw[1] as f64 / GYRO_SCALE_DPS,
            raw[2] as f64 / GYRO_SCALE_DPS,
        ];
        Ok(apply_orientation(&self.cal, s))
    }

    fn vehicle_mag(&self, dev: &mut dyn Imu) -> Result<[f64; 3], ImuError> {
        Ok(heading::to_microtesla(&self.cal, dev.read_mag()?))
    }

    fn publish_initial(&mut self, bus: &mut dyn Bus) {
        let fields = vec![
            ("initialized".to_string(), Val::Text("true".to_string())),
            (
                "polling-rate-hz".to_string(),
                Val::Text(self.cfg.polling_rate_hz.to_string()),
            ),
            ("streaming".to_string(), Val::Text("enabled".to_string())),
            (
                "last-interrupt-timestamp".to_string(),
                Val::Text("0".to_string()),
            ),
            ("error-count".to_string(), Val::Text("0".to_string())),
            ("last-error".to_string(), Val::Text(String::new())),
        ];
        let _ = bus.state_push(StateKey::Motion, &fields);
    }

    fn record_error(&mut self, bus: &mut dyn Bus, msg: &str) {
        if self.last_error != msg {
            log::warn!("motion hardware operation failed: {msg}");
        }
        self.error_count += 1;
        self.last_error = msg.to_string();
        let _ = bus.state_push(
            StateKey::Motion,
            &[
                (
                    "error-count".to_string(),
                    Val::Text(self.error_count.to_string()),
                ),
                ("last-error".to_string(), Val::Text(self.last_error.clone())),
            ],
        );
    }
}

fn round3(x: f64) -> f64 {
    if x.is_finite() {
        let r = (x * 1000.0).round() / 1000.0;
        if r == 0.0 {
            0.0
        } else {
            r
        }
    } else {
        0.0
    }
}

/// `MotionEvent` (`motion.md` "Interrupt Path").
fn interrupt_json(kind: &str, ts: u64, engine: Option<&str>) -> String {
    match engine {
        Some(e) => serde_json::json!({
            "type": kind,
            "timestamp": ts,
            "engine": e,
        }),
        None => serde_json::json!({
            "type": kind,
            "timestamp": ts,
        }),
    }
    .to_string()
}

/// `SensorReading` (`motion.md` "Pub/Sub Channels").
fn sensor_json(ts: u64, accel: [f64; 3], gyro: [f64; 3], mag: Option<[f64; 3]>) -> String {
    let axis = |v: [f64; 3], unit: &str| {
        serde_json::json!({
            "x": round3(v[0]),
            "y": round3(v[1]),
            "z": round3(v[2]),
            "magnitude": round3(magnitude(v)),
            "unit": unit,
        })
    };
    let mut obj = serde_json::Map::new();
    obj.insert("timestamp".into(), serde_json::json!(ts));
    obj.insert("accel".into(), axis(accel, "g"));
    obj.insert("gyro".into(), axis(gyro, "deg/s"));
    if let Some(m) = mag {
        obj.insert("mag".into(), axis(m, "uT"));
    }
    serde_json::Value::Object(obj).to_string()
}

/// `HeadingReading` (`motion.md` "Pub/Sub Channels").
#[allow(clippy::too_many_arguments)]
fn heading_json(
    ts: u64,
    raw: f64,
    med: f64,
    fast: f64,
    slow: f64,
    accuracy: f64,
    tilt_compensated: bool,
    tilt: f64,
    mag_strength_ut: f64,
    excess_g: f64,
    yaw_rate_dps: f64,
) -> String {
    serde_json::json!({
        "timestamp": ts,
        "heading_deg": round3(med),
        "heading_raw_deg": round3(raw),
        "heading_fast_deg": round3(fast),
        "heading_slow_deg": round3(slow),
        "accuracy_deg": round3(accuracy),
        "tilt_compensated": tilt_compensated,
        "tilt_deg": round3(tilt),
        "mag_strength_ut": round3(mag_strength_ut),
        "excess_g": round3(excess_g),
        "yaw_rate_dps": round3(yaw_rate_dps),
    })
    .to_string()
}
