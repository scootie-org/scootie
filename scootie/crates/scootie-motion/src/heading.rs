//! The magnetometer calibration, the tilt-compensated heading and the heading
//! EMAs (`motion.md` "Magnetometer Calibration"; `poller/mag_poller.go`).
//!
//! Pure arithmetic on the calibrated µT vector, so a unit test pins the heading
//! a scenario asserts — the raw i²c framing is the H3 seam.

use crate::consts::{
    AXIS_ORDER, AXIS_SIGN, BASE_ACCURACY_DEG, HARD_IRON_OFFSET, HEADING_EMA_FAST, HEADING_EMA_MED,
    HEADING_EMA_SLOW, MAG_SCALE_UT, TILT_COMP_MAX_EXCESS_G, YAW_OFFSET_DEG,
};

/// The calibration applied to the heading pipeline: the mechanical
/// sensor-to-vehicle mapping and the bench-fitted hard-iron offset.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Calibration {
    pub hard_iron: [f64; 3],
    pub axis_order: [usize; 3],
    pub axis_sign: [f64; 3],
    pub yaw_offset_deg: f64,
}

impl Default for Calibration {
    fn default() -> Calibration {
        Calibration {
            hard_iron: HARD_IRON_OFFSET,
            axis_order: AXIS_ORDER,
            axis_sign: AXIS_SIGN,
            yaw_offset_deg: YAW_OFFSET_DEG,
        }
    }
}

/// `Orientation.Apply`: chip frame → vehicle NED, the axis remap by order+sign.
pub fn apply_orientation(o: &Calibration, v: [f64; 3]) -> [f64; 3] {
    [
        o.axis_sign[0] * v[o.axis_order[0]],
        o.axis_sign[1] * v[o.axis_order[1]],
        o.axis_sign[2] * v[o.axis_order[2]],
    ]
}

/// Compensated counts → vehicle-frame µT, with hard-iron removal first.
pub fn to_microtesla(o: &Calibration, comp: [i16; 3]) -> [f64; 3] {
    let s = [
        comp[0] as f64 - o.hard_iron[0],
        comp[1] as f64 - o.hard_iron[1],
        comp[2] as f64 - o.hard_iron[2],
    ];
    let v = apply_orientation(o, s);
    [v[0] / MAG_SCALE_UT, v[1] / MAG_SCALE_UT, v[2] / MAG_SCALE_UT]
}

pub fn magnitude(v: [f64; 3]) -> f64 {
    (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
}

/// Acceleration is specific force: level in vehicle NED is (0, 0, -1 g).
pub fn tilt_from_specific_force(ax: f64, ay: f64, az: f64) -> (f64, f64) {
    (
        (-ay).atan2(-az),
        ax.atan2((ay * ay + az * az).sqrt()),
    )
}

/// `LeveledHorizontal`: rotate the field into the horizontal plane; NaN
/// roll/pitch (no trustworthy accelerometer) leaves the vector alone.
pub fn leveled_horizontal(mag: [f64; 3], roll: f64, pitch: f64) -> (f64, f64) {
    if roll.is_nan() || pitch.is_nan() {
        return (mag[0], mag[1]);
    }
    let (sr, cr) = roll.sin_cos();
    let (sp, cp) = pitch.sin_cos();
    (
        mag[0] * cp + mag[1] * sp * sr + mag[2] * sp * cr,
        mag[1] * cr - mag[2] * sr,
    )
}

/// `HeadingFromVector` — `atan2(-by, bx)` + the yaw offset, normalised to 0..360.
pub fn heading_from_vector(o: &Calibration, mag: [f64; 3], roll: f64, pitch: f64) -> f64 {
    let (bx, by) = leveled_horizontal(mag, roll, pitch);
    let mut deg = (-by).atan2(bx) * 180.0 / std::f64::consts::PI;
    deg += o.yaw_offset_deg;
    (deg + 360.0).rem_euclid(360.0)
}

/// `estimateAccuracyDeg` — the heuristic 1-σ, in degrees.
pub fn estimate_accuracy_deg(tilt_deg: f64, excess_g: f64, yaw_rate_dps: f64, tilt_compensated: bool) -> f64 {
    let mut a = BASE_ACCURACY_DEG;
    if !tilt_compensated {
        a += (tilt_deg * 0.5).min(45.0);
    } else {
        a += tilt_deg * 0.05;
    }
    a += excess_g * 50.0;
    a += yaw_rate_dps * 0.1;
    a.max(BASE_ACCURACY_DEG)
}

/// True while the specific force is close enough to 1 g to trust tilt
/// compensation.
pub fn tilt_compensated(accel_magnitude_g: f64) -> bool {
    (accel_magnitude_g - 1.0).abs() <= TILT_COMP_MAX_EXCESS_G
}

/// The sin/cos EMAs `smoothHeadings` keeps (fast/medium/slow). Smoothing in the
/// sin/cos domain avoids the 359°→0° wraparound artefact.
#[derive(Clone, Copy, Debug)]
pub struct HeadingFilter {
    fast: (f64, f64),
    med: (f64, f64),
    slow: (f64, f64),
    init: bool,
}

impl Default for HeadingFilter {
    fn default() -> HeadingFilter {
        HeadingFilter {
            fast: (0.0, 0.0),
            med: (0.0, 0.0),
            slow: (0.0, 0.0),
            init: false,
        }
    }
}

impl HeadingFilter {
    /// Feed one raw heading (degrees); returns `(fast, med, slow)` smoothed.
    pub fn smooth(&mut self, new_heading: f64) -> (f64, f64, f64) {
        let rad = new_heading * std::f64::consts::PI / 180.0;
        let (s, c) = rad.sin_cos();
        if !self.init {
            self.fast = (s, c);
            self.med = (s, c);
            self.slow = (s, c);
            self.init = true;
        } else {
            self.fast = mix(HEADING_EMA_FAST, s, c, self.fast);
            self.med = mix(HEADING_EMA_MED, s, c, self.med);
            self.slow = mix(HEADING_EMA_SLOW, s, c, self.slow);
        }
        (
            to_deg(self.fast, new_heading),
            to_deg(self.med, new_heading),
            to_deg(self.slow, new_heading),
        )
    }
}

fn mix(alpha: f64, s: f64, c: f64, prev: (f64, f64)) -> (f64, f64) {
    (
        alpha * s + (1.0 - alpha) * prev.0,
        alpha * c + (1.0 - alpha) * prev.1,
    )
}

fn to_deg(sc: (f64, f64), fallback: f64) -> f64 {
    if sc.0 == 0.0 && sc.1 == 0.0 {
        return fallback;
    }
    (sc.0.atan2(sc.1) * 180.0 / std::f64::consts::PI + 360.0).rem_euclid(360.0)
}

/// `tiltDeg` — the angle from level, for the accuracy estimate.
pub fn tilt_deg(accel: [f64; 3]) -> f64 {
    let horiz = (accel[0] * accel[0] + accel[1] * accel[1]).sqrt();
    horiz.atan2(-accel[2]) * 180.0 / std::f64::consts::PI
}
