//! Non-linear energy-output dial scale.
//!
//! The ring displays **energy output %**, not speed. Its dial is non-linear:
//! finer angular movement at the ends and a slower middle band:
//!
//! ```text
//! p      0      10     25     50     75     90    100
//! angle  91.13  130.43 169.35 208.16 247.16 286.57 326.47
//! ```
//!
//! Screen angles: 0° is +x (right), increasing clockwise because y points down.
//! The mapping is piecewise linear between the knots; [`angle`] and [`pct`] are
//! exact inverses. Slint cannot call Rust functions directly, so
//! `ui/design/cluster.slint` (`global Arc`) mirrors the same knot table and
//! `tools/design/refs.py` verifies both stay in sync.
//!
//! Used by the live cluster animation and offscreen reference captures.

/// Energy-output percentages at the scale knots.
pub const KNOT_PCT: [f32; 7] = [0.0, 10.0, 25.0, 50.0, 75.0, 90.0, 100.0];
/// Screen angles (degrees) at the knots, measured from `Final_*.png` (§2.2).
///
/// Method: the seven white tick dashes are isolated at r 115–138 (480 px
/// units) with a ≥ 185/255 brightness threshold, and each dash's angular
/// centroid is taken about the fitted hairline centre (238.79, 244.50).
/// Both finals agree to ≤ 0.02°; the 480 px video frame 60 agrees to ≤ 0.6°.
/// This supersedes the planner's first pass, which clustered at 0.5°
/// resolution and reported the sweep endpoints 2.9–5.4° too far out.
pub const KNOT_ANGLE: [f32; 7] = [91.13, 130.43, 169.35, 208.16, 247.16, 286.57, 326.47];
/// Total sweep of the labelled ring (`KNOT_ANGLE[6] - KNOT_ANGLE[0]`).
pub const SWEEP: f32 = 235.34;

/// Screen angle in degrees for an energy-output percentage.
///
/// Values outside `0..=100` clamp to the end knots. NaN yields the 0 % angle so
/// a missing bus value draws the rest position rather than a torn path.
pub fn angle(p: f32) -> f32 {
    if p.is_nan() || p <= KNOT_PCT[0] {
        return KNOT_ANGLE[0];
    }
    for i in 1..KNOT_PCT.len() {
        if p <= KNOT_PCT[i] {
            let t = (p - KNOT_PCT[i - 1]) / (KNOT_PCT[i] - KNOT_PCT[i - 1]);
            return KNOT_ANGLE[i - 1] + t * (KNOT_ANGLE[i] - KNOT_ANGLE[i - 1]);
        }
    }
    KNOT_ANGLE[KNOT_ANGLE.len() - 1]
}

/// Energy-output percentage for a screen angle in degrees — the inverse of
/// [`angle`]. Angles outside the sweep clamp to `0`/`100`.
pub fn pct(a: f32) -> f32 {
    if a.is_nan() || a <= KNOT_ANGLE[0] {
        return KNOT_PCT[0];
    }
    for i in 1..KNOT_ANGLE.len() {
        if a <= KNOT_ANGLE[i] {
            let t = (a - KNOT_ANGLE[i - 1]) / (KNOT_ANGLE[i] - KNOT_ANGLE[i - 1]);
            return KNOT_PCT[i - 1] + t * (KNOT_PCT[i] - KNOT_PCT[i - 1]);
        }
    }
    KNOT_PCT[KNOT_PCT.len() - 1]
}

/// Point on a circle of `radius` at screen angle `a` (degrees).
pub fn point(radius: f32, a: f32) -> (f32, f32) {
    let r = a.to_radians();
    (radius * r.cos(), radius * r.sin())
}

// ------------------------------------------------------- boot self-test -----
// Boot self-test sweep: the blue arc sweeps 0 → 317° → rest, and the charging
// state repeats the same pattern while charging.
// The endpoints below are the measured blue-arc angles at every second
// video frame from f28 to f60 (`trace.csv` at 25 fps): up in 14 frames, down in
// 18, rest at 100.5° (the round cap at the 0 tick). Frames between two samples
// interpolate linearly. The table is degrees, not percent, because that is how
// the oracle was measured; [`sweep_pct`] feeds the value seam.

/// Measured arc endpoints, one per 2-frame sample (`f28, f30, … f60`).
pub const BOOT_SWEEP_DEG: [f32; 17] = [
    103.5, 128.0, 164.0, 206.5, 248.0, 282.5, 307.0, 317.0, 286.0, 222.0, 179.0,
    151.5, 132.5, 119.0, 110.0, 104.5, 100.5,
];
/// Time between two samples at the measured 25 fps (2 frames).
pub const BOOT_SWEEP_STEP_MS: f32 = 80.0;
/// One full sweep (`f28` → `f60`, 32 frames = 1.28 s).
pub const BOOT_SWEEP_MS: f32 = BOOT_SWEEP_STEP_MS * (BOOT_SWEEP_DEG.len() - 1) as f32;
/// Rest endpoint after the sweep: the round cap at the 0 tick.
pub const BOOT_REST_DEG: f32 = BOOT_SWEEP_DEG[BOOT_SWEEP_DEG.len() - 1];

/// Arc endpoint (screen degrees) `ms` after the cluster is first shown.
///
/// Linear between the 2-frame samples, clamped to the first/last sample
/// outside `0..=BOOT_SWEEP_MS`. Cycle it with `% BOOT_SWEEP_MS` for the
/// charging repeat.
pub fn boot_angle(ms: f32) -> f32 {
    if ms.is_nan() || ms <= 0.0 {
        return BOOT_SWEEP_DEG[0];
    }
    let last = BOOT_SWEEP_DEG.len() - 1;
    let f = ms / BOOT_SWEEP_STEP_MS;
    if f >= last as f32 {
        return BOOT_SWEEP_DEG[last];
    }
    let i = f.floor() as usize;
    let t = f - i as f32;
    BOOT_SWEEP_DEG[i] + t * (BOOT_SWEEP_DEG[i + 1] - BOOT_SWEEP_DEG[i])
}

/// Energy-output percentage that puts the arc at [`boot_angle`] — the value the
/// `DesignState.energy-pct` seam carries during the sweep.
pub fn sweep_pct(ms: f32) -> f32 {
    pct(boot_angle(ms))
}

/// Turn indicator envelope measured from the supplied 25 fps video: 440 ms
/// fade in, 120 ms hold, 440 ms fade out. Shared by runtime and capture.
pub fn blink_level(ms: u64) -> f32 {
    let t = (ms % 1000) as f32;
    if t < 440.0 {
        t / 440.0
    } else if t < 560.0 {
        1.0
    } else {
        (1000.0 - t) / 440.0
    }
}

#[cfg(test)]
#[path = "../tests/unit/design_arc.rs"]
mod tests;
