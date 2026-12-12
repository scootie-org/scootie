//! Bosch/Votol controller frame decoding, ported from `ecu-service/bosch.go`.
//!
//! One stateful decoder for the 0x7E0-range status frames plus the 0x7E9–0x7EF
//! configuration burst. Pure apart from the commanded KERS/boost state it holds
//! and the control frames it emits through the [`CanDevice`] facade; the bus side
//! lives in `service.rs`.

use crate::can::*;

/// Per-gear current/torque scaling factors (0-100 %), from the Gear frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GearRatios {
    pub high_current: u8,
    pub mid_current: u8,
    pub low_current: u8,
    pub high_torque: u8,
    pub mid_torque: u8,
    pub low_torque: u8,
}

/// The decoded firmware identification block from Status5 (0x7E8).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SoftwareVersion {
    pub motor_rated_power_kw: u8,
    pub motor_max_speed_kmh: u8,
    pub base_version: String,
    pub app_version: String,
}

/// The ECU's operating configuration as broadcast at boot or on a status
/// request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConfigReport {
    pub over_voltage_threshold_mv: u32,
    pub under_voltage_threshold_mv: u32,
    pub speed_limit_ratio: u8,
    pub wheel_circumference_cm: u8,
    pub max_phase_current_ma: u32,
    pub startup_phase_current_ma: u32,
}

/// Fixed window moving average for the reported speed (`bosch.go:61-84`).
#[derive(Clone, Copy, Debug, Default)]
struct SpeedBuffer {
    data: [u16; SPEED_WINDOW],
    head: u8,
    count: u8,
    sum: u16,
}

impl SpeedBuffer {
    fn reset(&mut self) {
        *self = SpeedBuffer::default();
    }

    fn moving_average(&mut self, sample: u16) -> f64 {
        let evicted = if self.count as usize >= SPEED_WINDOW {
            self.data[self.head as usize]
        } else {
            self.count += 1;
            0
        };
        self.data[self.head as usize] = sample;
        self.sum = self.sum - evicted + sample;
        self.head = (self.head + 1) % SPEED_WINDOW as u8;
        self.sum as f64 / self.count as f64
    }
}

/// Latest ECU power-supply state reported by `scootie-vehicle`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PowerState {
    /// No successful `vehicle` read has landed yet. The controller may still be
    /// alive, so a fresh frame is allowed to authorise transmission.
    #[default]
    Unknown,
    /// A read said the rail is up.
    On,
    /// A read said the rail is down. Definite, and outranks any frame.
    Off,
}

/// How old the last recognised frame may be before it stops counting as
/// evidence that the controller is listening (`bosch.go:276`,
/// `ecuSilenceLogAfter`). Also the gap worth a log line.
pub const ECU_SILENCE_MS: u64 = 2_000;

/// Deferral of the first blind state assertion past the controller's boot
/// (`bosch.go:289`, `ecuAssertHoldAfterPowerOn`).
pub const ASSERT_HOLD_AFTER_POWER_ON_MS: u64 = 1_500;

/// The post-power-on grace after which a silent controller is the watchdog's
/// to report, and the blind assertion gives up (`watchdog.go:43`).
pub const POWER_ON_GRACE_MS: u64 = 8_000;

/// The decoder plus the commanded state it puts back on the wire.
#[derive(Clone, Debug)]
pub struct Ecu {
    gear_ratios_configured: Vec<u8>,
    gears_sent_on_power: bool,

    voltage: i32,
    current: i32,
    rpm: u16,
    speed: u16,
    raw_speed: u16,
    throttle_on: bool,
    brake_on: bool,
    temperature: i8,
    fault_code: u32,
    odometer: u32,
    odometer_valid: bool,

    kers_ecu: bool,
    kers_active: bool,
    boost_enabled: bool,
    boost_active: bool,
    kers_current_ma: u16,
    kers_voltage_mv: u16,
    accepted_regen_voltage_mv: i32,
    accepted_regen_current_ma: i32,
    gear: u8,
    firmware_version: u32,
    warranty_date: u32,

    ecu_status_enabled: bool,
    gear_mode_enabled: bool,
    parked: bool,

    gear_ratio_high_current: u8,
    gear_ratio_mid_current: u8,
    gear_ratio_low_current: u8,
    gear_ratio_high_torque: u8,
    gear_ratio_mid_torque: u8,
    gear_ratio_low_torque: u8,

    motor_rated_power_kw: u8,
    motor_max_speed_kmh: u8,
    sw_base_version: u8,
    sw_app_version: u8,

    ov_threshold_mv: u32,
    uv_threshold_mv: u32,
    speed_limit_ratio: u8,
    wheel_circumference_cm: u8,
    max_phase_current_ma: u32,
    startup_phase_current_ma: u32,

    energy_consumed_mwh: u64,
    energy_recovered_mwh: u64,
    energy_consumed_frac: f64,
    energy_recovered_frac: f64,
    last_power_ms: Option<u64>,

    /// Controller liveness: set only by a recognised, well-formed frame
    /// (`bosch.go:291-316`). Short or unknown frames never touch it.
    saw_frame: bool,
    last_frame_ms: Option<u64>,
    power: PowerState,
    /// When the current `On` episode began; `None` while the gate is not `On`.
    power_on_ms: Option<u64>,
    /// The controller has answered since the last power cycle, so the commanded
    /// state needs no further assertion (`bosch.go:756-799`).
    state_acked: bool,

    speed_buf: SpeedBuffer,
}

impl Default for Ecu {
    fn default() -> Self {
        Ecu::new(Vec::new())
    }
}

impl Ecu {
    pub fn new(gear_ratios_configured: Vec<u8>) -> Ecu {
        Ecu {
            gear_ratios_configured,
            gears_sent_on_power: false,
            voltage: 0,
            current: 0,
            rpm: 0,
            speed: 0,
            raw_speed: 0,
            throttle_on: false,
            brake_on: false,
            temperature: 0,
            fault_code: 0,
            odometer: 0,
            odometer_valid: false,
            kers_ecu: false,
            kers_active: false,
            boost_enabled: false,
            boost_active: false,
            kers_current_ma: DEFAULT_KERS_CURRENT_MA,
            kers_voltage_mv: DEFAULT_KERS_VOLTAGE_MV,
            accepted_regen_voltage_mv: 0,
            accepted_regen_current_ma: 0,
            gear: 0,
            firmware_version: 0,
            warranty_date: 0,
            ecu_status_enabled: false,
            gear_mode_enabled: false,
            parked: false,
            gear_ratio_high_current: 0,
            gear_ratio_mid_current: 0,
            gear_ratio_low_current: 0,
            gear_ratio_high_torque: 0,
            gear_ratio_mid_torque: 0,
            gear_ratio_low_torque: 0,
            motor_rated_power_kw: 0,
            motor_max_speed_kmh: 0,
            sw_base_version: 0,
            sw_app_version: 0,
            ov_threshold_mv: 0,
            uv_threshold_mv: 0,
            speed_limit_ratio: 0,
            wheel_circumference_cm: 0,
            max_phase_current_ma: 0,
            startup_phase_current_ma: 0,
            energy_consumed_mwh: 0,
            energy_recovered_mwh: 0,
            energy_consumed_frac: 0.0,
            energy_recovered_frac: 0.0,
            last_power_ms: None,
            saw_frame: false,
            last_frame_ms: None,
            power: PowerState::Unknown,
            power_on_ms: None,
            state_acked: false,
            speed_buf: SpeedBuffer::default(),
        }
    }

    /// Decode one frame. Returns true for a recognised, well-formed frame —
    /// the signal the caller treats as controller liveness.
    pub fn handle_frame(&mut self, frame: &Frame, now: u64, dev: &mut dyn CanDevice) -> bool {
        let Some(spec) = FRAME_SPECS.iter().find(|spec| spec.id == frame.id) else {
            return false;
        };
        if frame.len < spec.min_len {
            // A malformed known frame is not liveness and not an
            // acknowledgement, and carries nothing to decode.
            return false;
        }
        // Clear the transport's unavailable latch BEFORE sending the power-on
        // control/gear frames (`0x4E2`/`0x4E0`/`0x4E1`), otherwise
        // `ReconnectingCanDevice::send` silently drops them while `state_acked`
        // and `gears_sent_on_power` latch true for the rest of the power cycle.
        dev.note_frame_accepted();
        self.saw_frame = true;
        self.last_frame_ms = Some(now);
        // Frame arrival is the one thing that proves the controller is
        // listening, so it acknowledges and re-asserts (`bosch.go:299-302`).
        self.apply_commanded_state(true, now, dev);
        (spec.decode)(self, frame, now, dev);
        true
    }

    // ------------------------------------------------------------ power gate

    /// The last thing vehicle-service said about the ECU's supply.
    pub fn power_state(&self) -> PowerState {
        self.power
    }

    /// `SetPowered`: the only writer of the power command. `Unknown` is the
    /// pre-observation state only — once a read has landed it is unreachable, so
    /// a caller passing it back is ignored rather than reopening the frame
    /// window (`bosch.go:722-754`).
    pub fn set_powered(&mut self, state: PowerState, now: u64) {
        if state == PowerState::Unknown || state == self.power {
            return;
        }
        self.power = state;
        if state == PowerState::Off {
            // Whatever we sent is void once the rail drops: the controller comes
            // back with none of it, so the next reachable edge re-applies — the
            // gear ratios too, which are sent once per power-up.
            self.state_acked = false;
            self.gears_sent_on_power = false;
            self.power_on_ms = None;
        } else {
            // The power edge itself asserts nothing: the controller needs a beat
            // to boot and the watchdog tick comes back to make the attempt once
            // the hold has passed (`bosch.go:754`).
            self.power_on_ms = Some(now);
        }
    }

    /// Whether it is safe to put a frame on the bus (`bosch.go:689-697`): a
    /// commanded-off rail is never transmitted to, whatever arrives on the wire;
    /// an unknown command defers to a fresh frame.
    fn may_transmit(&self, now: u64) -> bool {
        match self.power {
            PowerState::On => true,
            PowerState::Off => false,
            PowerState::Unknown => {
                self.saw_frame
                    && matches!(self.last_frame_ms, Some(last) if now.saturating_sub(last) < ECU_SILENCE_MS)
            }
        }
    }

    /// The one transmit funnel: every control frame passes the gate here
    /// (`bosch.go:699-707`). An unacknowledged frame to an unpowered controller
    /// can walk the TX error counter into ERROR-PASSIVE.
    fn transmit(&mut self, frame: &Frame, now: u64, dev: &mut dyn CanDevice) {
        if !self.may_transmit(now) {
            return;
        }
        dev.send(frame);
    }

    /// `RequestStatus`: send `0x4EF`, which asks the controller to emit all
    /// status frames (`bosch.go:910-920`). It goes through the same gate as
    /// every other transmit; a dropped probe is still an attempt to the caller.
    pub fn request_status(&mut self, now: u64, dev: &mut dyn CanDevice) {
        self.transmit(&Frame::new(TX_STATUS_REQUEST, &[]), now, dev);
    }

    fn handle_status1(&mut self, frame: &Frame, now: u64, dev: &mut dyn CanDevice) {
        self.voltage = frame.u16_be(0) as i32 * 10;
        self.current = (frame.u16_be(2) as i16) as i32 * 10;
        self.rpm = frame.u16_be(4);
        self.raw_speed = frame.data[6] as u16;
        self.speed = self.calibrated_speed(self.raw_speed);
        self.throttle_on = frame.data[7] & 0x01 != 0;
        self.brake_on = frame.data[7] & 0x02 != 0;

        self.update_power(now);

        // Send the configured gear ratios once per power-up, detected by the
        // first Status1 frame (`bosch.go:382-397`). The configured list is kept:
        // a later power cycle re-sends it.
        if !self.gears_sent_on_power && !self.gear_ratios_configured.is_empty() {
            self.gears_sent_on_power = true;
            for i in 0..self.gear_ratios_configured.len() {
                let ratio = self.gear_ratios_configured[i];
                self.transmit(&Frame::new(TX_GEAR_CONTROL, &[ratio]), now, dev);
            }
        }
    }

    fn handle_status2(&mut self, frame: &Frame, _now: u64, _dev: &mut dyn CanDevice) {
        self.temperature = frame.data[0] as i8;
        let mut code = frame.u32_be(2);
        // Code 15 is the controller reporting the engine-brake line asserted;
        // the vehicle asserts it itself while parked, so it is not a defect and
        // must not reach fault:code (`bosch.go:409-426`).
        if code == FAULT_CODE_BRAKE_APPLIED {
            code = 0;
        }
        self.fault_code = code;
    }

    fn handle_status3(&mut self, frame: &Frame, _now: u64, _dev: &mut dyn CanDevice) {
        let raw = frame.u32_be(0);
        // ECU odometer units are 0.1 km; publish calibrated meters.
        self.odometer = (raw as f64 * ODOMETER_CALIBRATION * 100.0) as u32;
        self.odometer_valid = true;
    }

    fn handle_status4(&mut self, frame: &Frame, _now: u64, _dev: &mut dyn CanDevice) {
        // Paired enable/disable flags: the disable bit is authoritative.
        let b = frame.data[0];
        if b & 0x02 != 0 {
            self.ecu_status_enabled = false;
        } else if b & 0x01 != 0 {
            self.ecu_status_enabled = true;
        }
        if b & 0x08 != 0 {
            self.boost_active = false;
        } else if b & 0x04 != 0 {
            self.boost_active = true;
        }
        if b & 0x20 != 0 {
            self.gear_mode_enabled = false;
        } else if b & 0x10 != 0 {
            self.gear_mode_enabled = true;
        }
        if b & 0x80 != 0 {
            self.kers_ecu = false;
        } else if b & 0x40 != 0 {
            self.kers_ecu = true;
        }
    }

    fn handle_gear(&mut self, frame: &Frame, _now: u64, _dev: &mut dyn CanDevice) {
        self.gear = frame.data[0];
        // The ratios are an optional tail on the same frame.
        if frame.len >= 7 {
            self.gear_ratio_high_current = frame.data[1];
            self.gear_ratio_mid_current = frame.data[2];
            self.gear_ratio_low_current = frame.data[3];
            self.gear_ratio_high_torque = frame.data[4];
            self.gear_ratio_mid_torque = frame.data[5];
            self.gear_ratio_low_torque = frame.data[6];
        }
    }

    fn handle_ebs_status(&mut self, frame: &Frame, _now: u64, _dev: &mut dyn CanDevice) {
        // The echo uses the same 10 mV / 10 mA per-LSB steps as the EBS Set frame.
        self.accepted_regen_voltage_mv = frame.u16_be(0) as i32 * 10;
        self.accepted_regen_current_ma = frame.u16_be(2) as i32 * 10;
    }

    fn handle_status5(&mut self, frame: &Frame, _now: u64, _dev: &mut dyn CanDevice) {
        self.warranty_date = frame.u32_be(0);
        self.firmware_version = frame.u32_be(4);
        self.motor_rated_power_kw = bcd_byte_to_decimal(frame.data[4]);
        self.motor_max_speed_kmh = bcd_byte_to_decimal(frame.data[5]);
        self.sw_base_version = frame.data[6];
        self.sw_app_version = frame.data[7];
    }

    // The configuration burst: each field is one big-endian word or byte.

    fn handle_max_voltage(&mut self, frame: &Frame, _now: u64, _dev: &mut dyn CanDevice) {
        self.ov_threshold_mv = frame.u16_be(0) as u32 * 10;
    }

    fn handle_min_voltage(&mut self, frame: &Frame, _now: u64, _dev: &mut dyn CanDevice) {
        self.uv_threshold_mv = frame.u16_be(0) as u32 * 10;
    }

    fn handle_speed_limit(&mut self, frame: &Frame, _now: u64, _dev: &mut dyn CanDevice) {
        self.speed_limit_ratio = frame.data[0];
    }

    fn handle_wheel_circumference(&mut self, frame: &Frame, _now: u64, _dev: &mut dyn CanDevice) {
        self.wheel_circumference_cm = frame.data[0];
    }

    fn handle_max_phase_current(&mut self, frame: &Frame, _now: u64, _dev: &mut dyn CanDevice) {
        self.max_phase_current_ma = frame.u16_be(0) as u32 * 10;
    }

    fn handle_startup_phase_current(&mut self, frame: &Frame, _now: u64, _dev: &mut dyn CanDevice) {
        self.startup_phase_current_ma = frame.u16_be(0) as u32 * 10;
    }

    fn calibrated_speed(&mut self, raw: u16) -> u16 {
        if raw == 0 {
            self.speed_buf.reset();
            return 0;
        }
        corrected_speed(self.speed_buf.moving_average(raw))
    }

    fn update_power(&mut self, now: u64) {
        let Some(last) = self.last_power_ms else {
            self.last_power_ms = Some(now);
            return;
        };
        self.last_power_ms = Some(now);
        let dt = (now.saturating_sub(last)) as f64 / 1000.0;
        if dt > MAX_POWER_DELTA_SECONDS {
            return;
        }
        // mV × mA / 1000 gives mW.
        let power_mw = self.voltage as i64 * self.current as i64 / 1000;
        let delta = power_mw as f64 * dt / 3600.0;
        if delta > 0.0 {
            self.energy_consumed_frac += delta;
            let whole = self.energy_consumed_frac as u64;
            self.energy_consumed_mwh += whole;
            self.energy_consumed_frac -= whole as f64;
        } else {
            self.energy_recovered_frac += -delta;
            let whole = self.energy_recovered_frac as u64;
            self.energy_recovered_mwh += whole;
            self.energy_recovered_frac -= whole as f64;
        }
    }

    // ------------------------------------------------------------ commanded state

    /// `SetParked`: changes only the effective KERS bit sent to the ECU.
    pub fn set_parked(&mut self, parked: bool) {
        self.parked = parked;
    }

    /// `SetKersEnabled`: remembers the policy and asserts it on the wire.
    pub fn set_kers_enabled(&mut self, enabled: bool, now: u64, dev: &mut dyn CanDevice) {
        self.kers_active = enabled;
        self.send_kers_state(now, dev);
    }

    pub fn set_boost_enabled(&mut self, enabled: bool, now: u64, dev: &mut dyn CanDevice) {
        self.boost_enabled = enabled;
        self.send_kers_state(now, dev);
    }

    /// `SetKersCurrent`: used in the EBS Set frame on the next assertion.
    pub fn set_kers_current(&mut self, ma: u16) {
        self.kers_current_ma = ma;
    }

    /// `SetKersVoltage`: clamped to the safe range.
    pub fn set_kers_voltage(&mut self, mv: u16) {
        if !(MIN_KERS_VOLTAGE_MV..=MAX_KERS_VOLTAGE_MV).contains(&mv) {
            return;
        }
        self.kers_voltage_mv = mv;
    }

    /// `ApplyCommandedState`: puts the commanded KERS and boost state back on
    /// the wire if the controller has not acknowledged it (`bosch.go:756-799`).
    ///
    /// `heard` says the caller knows the controller is listening because it just
    /// sent a frame. Without it the assertion is a blind probe: it waits out the
    /// boot hold and then repeats on every watchdog tick until the controller
    /// speaks, giving up at the power-on grace.
    pub fn apply_commanded_state(&mut self, heard: bool, now: u64, dev: &mut dyn CanDevice) {
        if self.state_acked || !self.may_transmit(now) {
            return;
        }
        if !heard {
            // `may_transmit` only passes while `On`, and `On` always records the
            // edge; the fallback keeps a broken invariant from asserting blind.
            let since = now.saturating_sub(self.power_on_ms.unwrap_or(now));
            if !(ASSERT_HOLD_AFTER_POWER_ON_MS..=POWER_ON_GRACE_MS).contains(&since) {
                return;
            }
        }
        self.state_acked = heard;
        self.send_kers_state(now, dev);
    }

    /// The EBS Set frame goes out unconditionally (it carries configuration),
    /// then the Control frame with the gear-mode/boost/KERS bits.
    fn send_kers_state(&mut self, now: u64, dev: &mut dyn CanDevice) {
        let volts = (self.kers_voltage_mv / 10).to_be_bytes();
        let amps = (self.kers_current_ma / 10).to_be_bytes();
        let ebs = Frame::new(TX_EBS_SET, &[volts[0], volts[1], amps[0], amps[1]]);
        self.transmit(&ebs, now, dev);
        let effective_kers = self.kers_active && !self.parked;
        let ctrl = 0x01 | bool_bit(self.boost_enabled, 1) | bool_bit(effective_kers, 2);
        self.transmit(&Frame::new(TX_CONTROL, &[ctrl]), now, dev);
    }

    // ------------------------------------------------------------------ accessors

    pub fn kers_voltage_mv(&self) -> u16 {
        self.kers_voltage_mv
    }
    pub fn voltage(&self) -> i32 {
        self.voltage
    }
    pub fn current(&self) -> i32 {
        self.current
    }
    pub fn rpm(&self) -> u16 {
        self.rpm
    }
    pub fn speed(&self) -> u16 {
        self.speed
    }
    pub fn raw_speed(&self) -> u16 {
        self.raw_speed
    }
    pub fn corrected_speed(&self) -> u16 {
        corrected_speed(self.raw_speed as f64)
    }
    pub fn throttle_on(&self) -> bool {
        self.throttle_on
    }
    pub fn brake_on(&self) -> bool {
        self.brake_on
    }
    pub fn temperature(&self) -> i8 {
        self.temperature
    }
    pub fn fault_code(&self) -> u32 {
        self.fault_code
    }
    /// `InvalidateFault`: forget the last CAN-reported code, so a later clear
    /// cannot republish a value from before an episode (`bosch.go:1003-1007`).
    pub fn invalidate_fault(&mut self) {
        self.fault_code = 0;
    }
    /// Whether any recognised, well-formed frame has ever arrived.
    pub fn saw_frame(&self) -> bool {
        self.saw_frame
    }
    /// When the last recognised, well-formed frame arrived.
    pub fn last_frame_ms(&self) -> Option<u64> {
        self.last_frame_ms
    }
    /// When the current `On` episode began; `None` while the gate is not `On`.
    pub fn power_on_ms(&self) -> Option<u64> {
        self.power_on_ms
    }
    pub fn odometer(&self) -> u32 {
        self.odometer
    }
    pub fn odometer_valid(&self) -> bool {
        self.odometer_valid
    }
    pub fn kers_ecu_enabled(&self) -> bool {
        self.kers_ecu
    }
    pub fn kers_policy_enabled(&self) -> bool {
        self.kers_active
    }
    pub fn boost_enabled(&self) -> bool {
        self.boost_enabled
    }
    pub fn boost_active(&self) -> bool {
        self.boost_active
    }
    pub fn ecu_status_enabled(&self) -> bool {
        self.ecu_status_enabled
    }
    pub fn gear_mode_enabled(&self) -> bool {
        self.gear_mode_enabled
    }
    pub fn gear(&self) -> u8 {
        self.gear
    }
    pub fn firmware_version(&self) -> u32 {
        self.firmware_version
    }
    pub fn warranty_date(&self) -> u32 {
        self.warranty_date
    }
    pub fn accepted_regen_voltage(&self) -> i32 {
        self.accepted_regen_voltage_mv
    }
    pub fn accepted_regen_current(&self) -> i32 {
        self.accepted_regen_current_ma
    }
    pub fn power_mw(&self) -> i64 {
        self.voltage as i64 * self.current as i64 / 1000
    }
    pub fn energy_consumed_mwh(&self) -> u64 {
        self.energy_consumed_mwh
    }
    pub fn energy_recovered_mwh(&self) -> u64 {
        self.energy_recovered_mwh
    }

    pub fn gear_ratios(&self) -> GearRatios {
        GearRatios {
            high_current: self.gear_ratio_high_current,
            mid_current: self.gear_ratio_mid_current,
            low_current: self.gear_ratio_low_current,
            high_torque: self.gear_ratio_high_torque,
            mid_torque: self.gear_ratio_mid_torque,
            low_torque: self.gear_ratio_low_torque,
        }
    }

    pub fn software_version(&self) -> SoftwareVersion {
        SoftwareVersion {
            motor_rated_power_kw: self.motor_rated_power_kw,
            motor_max_speed_kmh: self.motor_max_speed_kmh,
            base_version: format_bcd_version(self.sw_base_version),
            app_version: format_app_version(self.sw_app_version),
        }
    }

    pub fn config_report(&self) -> ConfigReport {
        ConfigReport {
            over_voltage_threshold_mv: self.ov_threshold_mv,
            under_voltage_threshold_mv: self.uv_threshold_mv,
            speed_limit_ratio: self.speed_limit_ratio,
            wheel_circumference_cm: self.wheel_circumference_cm,
            max_phase_current_ma: self.max_phase_current_ma,
            startup_phase_current_ma: self.startup_phase_current_ma,
        }
    }
}

/// The controller's code for the engine-brake line being asserted.
pub const FAULT_CODE_BRAKE_APPLIED: u32 = 15;

/// One recognised receive frame: its id, the shortest frame that carries its
/// payload, and the decode that applies it.
struct FrameSpec {
    id: u32,
    min_len: u8,
    decode: fn(&mut Ecu, &Frame, u64, &mut dyn CanDevice),
}

/// Every frame this service consumes (`bosch.go:15-27`). Walking this one table
/// is the whole dispatch; a frame shorter than its `min_len` is dropped before
/// the decode runs.
static FRAME_SPECS: [FrameSpec; 13] = [
    FrameSpec { id: ID_STATUS1, min_len: 8, decode: Ecu::handle_status1 },
    FrameSpec { id: ID_STATUS2, min_len: 6, decode: Ecu::handle_status2 },
    FrameSpec { id: ID_STATUS3, min_len: 4, decode: Ecu::handle_status3 },
    FrameSpec { id: ID_STATUS4, min_len: 1, decode: Ecu::handle_status4 },
    FrameSpec { id: ID_GEAR, min_len: 1, decode: Ecu::handle_gear },
    FrameSpec { id: ID_EBS_STATUS, min_len: 4, decode: Ecu::handle_ebs_status },
    FrameSpec { id: ID_STATUS5, min_len: 8, decode: Ecu::handle_status5 },
    FrameSpec { id: ID_MAX_VOLTAGE, min_len: 2, decode: Ecu::handle_max_voltage },
    FrameSpec { id: ID_MIN_VOLTAGE, min_len: 2, decode: Ecu::handle_min_voltage },
    FrameSpec { id: ID_SPEED_LIMIT, min_len: 1, decode: Ecu::handle_speed_limit },
    FrameSpec { id: ID_WHEEL_CIRCUMFERENCE, min_len: 1, decode: Ecu::handle_wheel_circumference },
    FrameSpec { id: ID_MAX_PHASE_CURRENT, min_len: 2, decode: Ecu::handle_max_phase_current },
    FrameSpec {
        id: ID_STARTUP_PHASE_CURRENT,
        min_len: 2,
        decode: Ecu::handle_startup_phase_current,
    },
];

/// `raw * CalibrationFactor * SpeedToleranceFactor`, rounded to nearest.
pub fn corrected_speed(raw: f64) -> u16 {
    (raw * CALIBRATION_FACTOR * SPEED_TOLERANCE_FACTOR).round() as u16
}

fn bool_bit(v: bool, shift: u32) -> u8 {
    if v {
        1 << shift
    } else {
        0
    }
}

/// A two-digit BCD byte to its decimal value; passthrough if a nibble is
/// out of BCD range.
pub fn bcd_byte_to_decimal(v: u8) -> u8 {
    let high = v >> 4;
    let low = v & 0x0F;
    if high > 9 || low > 9 {
        return v;
    }
    high * 10 + low
}

/// Render a BCD-style version byte as `<hi>.<lo>` in hex.
pub fn format_bcd_version(v: u8) -> String {
    format!("{:X}.{:X}", v >> 4, v & 0x0F)
}

/// Render the application SW version byte as its decimal value.
pub fn format_app_version(v: u8) -> String {
    format!("{v}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The dispatch surface before the table existed: the arms of the removed
    /// `match frame.id` and the lengths the removed `frame_minimum_length`
    /// returned for them. Spelled out so a dropped or re-lengthed table entry
    /// fails here instead of silently ignoring a frame on the bus.
    const DISPATCHED: [(u32, u8); 13] = [
        (0x7E0, 8), // Status1
        (0x7E1, 6), // Status2
        (0x7E2, 4), // Status3
        (0x7E3, 1), // Status4
        (0x7E4, 1), // Gear
        (0x7E5, 4), // EBS Status
        (0x7E8, 8), // Status5
        (0x7E9, 2), // Max voltage
        (0x7EA, 2), // Min voltage
        (0x7EB, 1), // Speed limit
        (0x7EC, 1), // Wheel circumference
        (0x7EE, 2), // Max phase current
        (0x7EF, 2), // Startup phase current
    ];

    #[test]
    fn table_covers_exactly_the_previously_dispatched_frames() {
        let mut actual: Vec<(u32, u8)> = FRAME_SPECS.iter().map(|s| (s.id, s.min_len)).collect();
        actual.sort_unstable();
        assert_eq!(actual, DISPATCHED.to_vec());
    }
}
