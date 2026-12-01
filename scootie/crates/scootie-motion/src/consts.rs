//! Hardware register, calibration, and bus wire constants for `scootie-motion`.

/// BMA253 `INT_STATUS_0` (0x09) bit masks.
pub const ACCEL_INT_STATUS_SLOW_NO_MOT: u8 = 0x08;
pub const ACCEL_INT_STATUS_SLOPE: u8 = 0x04;

/// BMA253 bandwidth register (`PMU_BW`, 0x10) values used by the profile table.
pub const ACCEL_BW_7_81HZ: u8 = 0x08;
pub const ACCEL_BW_15_63HZ: u8 = 0x09;
pub const ACCEL_BW_31_25HZ: u8 = 0x0A;

/// Bandwidth/filter settle window between the two interrupt latch clears.
pub const T_SETTLE_MS: u64 = 100;

/// Watchdog poll cadence of the I²C interrupt poller.
pub const T_INTERRUPT_POLL_MS: u64 = 100;

/// `motion:heading` publish period — 5 Hz.
pub const HEADING_INTERVAL_MS: u64 = 200;

/// Gyroscope calibration sample count.
pub const GYRO_CAL_SAMPLES: u32 = 100;

// ------------------------------------------------------ sensor scaling (raw → unit)

/// BMA253 12-bit acceleration, 1024 LSB/g.
pub const ACCEL_SCALE_G: f64 = 1024.0;
/// BMG160 ±2000 °/s, 65.6 LSB/(°/s).
pub const GYRO_SCALE_DPS: f64 = 65.6;
/// BMM150 compensated LSB, 1/16 µT.
pub const MAG_SCALE_UT: f64 = 16.0;

// ------------------------------------------ magnetometer calibration (`motion.md`)

/// Hard-iron offset from the bench sphere fit.
pub const HARD_IRON_OFFSET: [f64; 3] = [13.0, 339.0, 989.0];
/// Chip → vehicle NED axis order (chip Y → vehicle X, …).
pub const AXIS_ORDER: [usize; 3] = [1, 0, 2];
/// Chip → vehicle NED axis signs.
pub const AXIS_SIGN: [f64; 3] = [-1.0, 1.0, 1.0];
/// Yaw offset added after `atan2`, from the same bench fit.
pub const YAW_OFFSET_DEG: f64 = 107.0;

/// Tilt compensation is only trusted while the specific force is near 1 g.
pub const TILT_COMP_MAX_EXCESS_G: f64 = 0.05;
/// The 2.5° data-sheet accuracy figure assumes a calibrated system.
pub const BASE_ACCURACY_DEG: f64 = 15.0;
/// Heading EMA coefficients (fast τ≈0.3 s, slow τ≈3.9 s at 5 Hz).
pub const HEADING_EMA_FAST: f64 = 0.50;
pub const HEADING_EMA_MED: f64 = 0.15;
pub const HEADING_EMA_SLOW: f64 = 0.05;

// ------------------------------------------------------------------- bus names

/// Bus pub/sub topic names.
pub const T_INTERRUPT: &str = "motion:interrupt";
pub const T_HEADING: &str = "motion:heading";
pub const T_SENSORS: &str = "motion:sensors";

/// Retention bound for the append-only topic ring buffers.
pub const TOPIC_MAXLEN: u32 = 1024;

/// The engine a latched `INT_STATUS_0` names, read *before* the latch is
/// cleared. Slope wins when both bits are set.
pub fn engine_for_status(status: u8) -> Option<&'static str> {
    if status & ACCEL_INT_STATUS_SLOPE != 0 {
        Some("any-motion")
    } else if status & ACCEL_INT_STATUS_SLOW_NO_MOT != 0 {
        Some("slow-motion")
    } else {
        None
    }
}

/// True when the latched status means "a motion engine fired" — the
/// wake-from-hibernation sentinel's condition (`motion.md` "Startup Invariants"
/// step 5).
pub fn status_latched(status: u8) -> bool {
    status & (ACCEL_INT_STATUS_SLOPE | ACCEL_INT_STATUS_SLOW_NO_MOT) != 0
}
