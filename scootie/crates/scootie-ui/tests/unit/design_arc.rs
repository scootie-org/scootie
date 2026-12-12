use super::*;

fn close(a: f32, b: f32, eps: f32) -> bool {
    (a - b).abs() <= eps
}

#[test]
fn angle_hits_every_knot() {
    for (p, a) in KNOT_PCT.iter().zip(KNOT_ANGLE.iter()) {
        assert!(close(angle(*p), *a, 1e-4), "angle({p}) = {}", angle(*p));
        assert!(close(pct(*a), *p, 1e-4), "pct({a}) = {}", pct(*a));
    }
}

#[test]
fn angle_and_pct_midpoints() {
    // Midpoints between knots are the arithmetic mean of their angles and
    // percentages: the map is piecewise linear by construction.
    for i in 1..KNOT_PCT.len() {
        let p = (KNOT_PCT[i - 1] + KNOT_PCT[i]) / 2.0;
        let a = (KNOT_ANGLE[i - 1] + KNOT_ANGLE[i]) / 2.0;
        assert!(close(angle(p), a, 1e-4), "angle({p})");
        assert!(close(pct(a), p, 1e-4), "pct({a})");
    }
    for p in [12.5, 37.5, 62.5, 87.5] {
        assert!(close(pct(angle(p)), p, 1e-4));
    }
}

#[test]
fn round_trip_is_stable() {
    for i in 0..=1000 {
        let p = i as f32 / 10.0;
        assert!(close(pct(angle(p)), p, 1e-3), "round trip at {p}");
    }
    for i in 0..=1000 {
        let a = KNOT_ANGLE[0] + i as f32 * SWEEP / 1000.0;
        assert!(close(angle(pct(a)), a, 2e-3), "round trip at {a}");
    }
}

#[test]
fn clamps_outside_the_scale() {
    assert_eq!(angle(-1.0), KNOT_ANGLE[0]);
    assert_eq!(angle(101.0), KNOT_ANGLE[6]);
    assert_eq!(pct(0.0), 0.0);
    assert_eq!(pct(360.0), 100.0);
    assert!(angle(f32::NAN).is_finite());
}

#[test]
fn measured_end_slopes() {
    // Fine at the ends (3.93°/unit, 3.99°/unit), coarse in the middle.
    // These are properties of the measured table, not magic.
    let left = (KNOT_ANGLE[1] - KNOT_ANGLE[0]) / (KNOT_PCT[1] - KNOT_PCT[0]);
    let middle = (KNOT_ANGLE[4] - KNOT_ANGLE[3]) / (KNOT_PCT[4] - KNOT_PCT[3]);
    let right = (KNOT_ANGLE[6] - KNOT_ANGLE[5]) / (KNOT_PCT[6] - KNOT_PCT[5]);
    assert!(close(left, 3.930, 0.005), "left = {left}");
    assert!(close(middle, 1.560, 0.005), "middle = {middle}");
    assert!(close(right, 3.990, 0.005), "right = {right}");
}

#[test]
fn point_uses_screen_orientation() {
    let (x, y) = point(1.0, 90.0);
    assert!(close(x, 0.0, 1e-5));
    assert!(close(y, 1.0, 1e-5));
}

#[test]
fn boot_sweep_hits_every_measured_sample() {
    assert_eq!(BOOT_SWEEP_DEG.len(), 17);
    assert_eq!(BOOT_SWEEP_MS, 1280.0);
    for (i, want) in BOOT_SWEEP_DEG.iter().enumerate() {
        let ms = i as f32 * BOOT_SWEEP_STEP_MS;
        let got = boot_angle(ms);
        assert!(
            close(got, *want, 1e-4),
            "boot_angle({ms}) = {got}, want {want}"
        );
        // The seam carries a percentage; it must put the arc back there.
        assert!(
            close(angle(sweep_pct(ms)), *want, 1e-3),
            "sweep_pct at {ms}"
        );
    }
}

#[test]
fn boot_sweep_interpolates_between_samples() {
    // Halfway between f28 (103.5) and f30 (128.0), and f30 → f32.
    assert!(close(boot_angle(40.0), 115.75, 1e-4));
    assert!(close(boot_angle(120.0), 146.0, 1e-4));
    assert_eq!(boot_angle(1120.0), 110.0); // f56, not the rest value
}

#[test]
fn boot_sweep_clamps_and_rests() {
    assert_eq!(boot_angle(0.0), 103.5);
    assert_eq!(boot_angle(-5.0), 103.5);
    assert_eq!(boot_angle(1280.0), BOOT_REST_DEG);
    assert_eq!(boot_angle(BOOT_SWEEP_MS), 100.5);
    assert_eq!(boot_angle(5000.0), 100.5);
    // The pattern repeats: the caller loops the phase, and one period
    // later must give the same endpoint.
    assert_eq!(
        boot_angle(80.0),
        boot_angle((80.0 + BOOT_SWEEP_MS) % BOOT_SWEEP_MS)
    );
    // Without the caller's modulo the sweep rests (it does not loop).
    assert_eq!(boot_angle(80.0 + BOOT_SWEEP_MS), BOOT_REST_DEG);
}

/// Measured 25 fps turn/hazard indicator blink envelope at 40 ms steps,
/// normalised to peak.
const MEASURED_BLINK: [f32; 25] = [
    0.0, 0.087, 0.175, 0.271, 0.360, 0.450, 0.547, 0.634, 0.728, 0.818, 0.910, 1.0, 1.0, 1.0, 1.0,
    0.910, 0.818, 0.727, 0.635, 0.547, 0.450, 0.360, 0.270, 0.175, 0.087,
];

#[test]
fn envelope_matches_the_measured_25_fps_table() {
    for (i, want) in MEASURED_BLINK.iter().enumerate() {
        let got = blink_level(i as u64 * 40);
        assert!(
            (got - want).abs() <= 0.01,
            "frame {i}: got {got:.3} want {want:.3}"
        );
    }
}

#[test]
fn envelope_period_is_25_frames_and_zero_at_the_boundary() {
    assert_eq!(blink_level(0), 0.0);
    assert_eq!(blink_level(1000), 0.0);
    assert_eq!(blink_level(2000), 0.0);
    assert_eq!(blink_level(440), 1.0);
    assert_eq!(blink_level(520), 1.0);
    assert_eq!(blink_level(560), 1.0);
    assert!(blink_level(600) < 1.0);
    // 25 frames later the envelope repeats exactly.
    for i in 0..25 {
        let t = i * 40;
        assert_eq!(blink_level(t), blink_level(t + 1000));
    }
}

#[test]
fn envelope_rises_and_falls_linearly() {
    assert!((blink_level(220) - 0.5).abs() < 1e-6);
    assert!((blink_level(780) - 0.5).abs() < 1e-6);
    assert!(blink_level(40) < blink_level(80));
    assert!(blink_level(960) < blink_level(920));
    assert!(blink_level(990) < 0.05);
}
