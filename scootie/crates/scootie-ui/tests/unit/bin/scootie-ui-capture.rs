use super::blink_level;

/// Measured 25 fps turn/hazard indicator blink envelope at 40 ms steps,
/// normalised to peak.
const MEASURED: [f32; 25] = [
    0.0, 0.087, 0.175, 0.271, 0.360, 0.450, 0.547, 0.634, 0.728, 0.818, 0.910, 1.0, 1.0, 1.0, 1.0,
    0.910, 0.818, 0.727, 0.635, 0.547, 0.450, 0.360, 0.270, 0.175, 0.087,
];

#[test]
fn envelope_matches_the_measured_25_fps_table() {
    for (i, want) in MEASURED.iter().enumerate() {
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
