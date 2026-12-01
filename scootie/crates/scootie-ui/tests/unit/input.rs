use super::*;

#[test]
fn a_short_tap_emits_press_release_tap() {
    let mut d = Detector::new();
    let mut out = d.on_change("brake:left", true, 0);
    out.extend(d.on_change("brake:left", false, 50));
    let w: Vec<_> = out.iter().map(|e| e.wire()).collect();
    assert_eq!(
        w,
        vec!["brake:left:press", "brake:left:release", "brake:left:tap"]
    );
}

#[test]
fn two_taps_inside_the_window_make_a_double_tap() {
    let mut d = Detector::new();
    let mut out = Vec::new();
    for (i, pressed) in [true, false, true, false].iter().enumerate() {
        out.extend(d.on_change("brake:left", *pressed, i as u64 * 200));
    }
    let w: Vec<_> = out.iter().map(|e| e.wire()).collect();
    assert!(w.contains(&"brake:left:double-tap".to_string()), "{w:?}");
}

#[test]
fn two_taps_beyond_the_window_do_not() {
    let mut d = Detector::new();
    let mut out = Vec::new();
    for (pressed, t) in [(true, 0u64), (false, 40), (true, 2000), (false, 2040)] {
        out.extend(d.on_change("brake:left", pressed, t));
    }
    let w: Vec<_> = out.iter().map(|e| e.wire()).collect();
    assert_eq!(w.iter().filter(|s| s.ends_with("tap")).count(), 2, "{w:?}");
    assert!(!w.iter().any(|s| s.ends_with("double-tap")), "{w:?}");
}

#[test]
fn a_held_button_fires_long_tap_then_hold_and_no_tap() {
    let mut d = Detector::new();
    let mut out = d.on_change("brake:left", true, 0);
    assert_eq!(d.next_deadline(), Some(800));
    out.extend(d.tick(800));
    out.extend(d.tick(3000));
    let w: Vec<_> = out.iter().map(|e| e.wire()).collect();
    assert_eq!(
        w,
        vec!["brake:left:press", "brake:left:long-tap", "brake:left:hold"]
    );
    // The release after a hold is not a tap (the Go `!longTapFired && !holdFired`).
    let rel = d.on_change("brake:left", false, 3100);
    let rw: Vec<_> = rel.iter().map(|e| e.wire()).collect();
    assert_eq!(rw, vec!["brake:left:release"]);
}

#[test]
fn a_long_press_between_taps_breaks_the_double_tap_window() {
    let mut d = Detector::new();
    let mut out = d.on_change("brake:left", true, 0);
    out.extend(d.on_change("brake:left", false, 40)); // tap 1
    out.extend(d.on_change("brake:left", true, 100));
    out.extend(d.tick(900)); // long-tap
    out.extend(d.on_change("brake:left", false, 950));
    out.extend(d.on_change("brake:left", true, 1000));
    out.extend(d.on_change("brake:left", false, 1040)); // tap 2
    let w: Vec<_> = out.iter().map(|e| e.wire()).collect();
    assert!(!w.iter().any(|s| s.ends_with("double-tap")), "{w:?}");
}
