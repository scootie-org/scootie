use super::*;
use std::path::PathBuf;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("scootie-led-curves-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn fade_parses_le_samples_and_metadata() {
    let dir = temp_dir("fade");
    let path = dir.join("fade10_blink_left.bin");
    let mut bytes = Vec::new();
    for sample in [0u16, 3000, 12_000, 6000] {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    std::fs::write(&path, &bytes).unwrap();
    let fade = Fade::load(&path).unwrap();
    assert_eq!(fade.index, 10);
    assert_eq!(fade.name, "blink_left");
    assert_eq!(fade.samples, vec![0, 3000, 12_000, 6000]);
    assert_eq!(fade.duration_ms(), 16);
    assert_eq!(fade.duty_at(0), 0.0);
    assert_eq!(fade.duty_at(4), 0.25);
    assert_eq!(fade.duty_at(8), 1.0);
    // Clamped past the end.
    assert_eq!(fade.duty_at(10_000), 0.5);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn fade_rejects_odd_length_and_reports_empty_duty() {
    let dir = temp_dir("odd");
    let path = dir.join("fade1.bin");
    std::fs::write(&path, [1u8, 2, 3]).unwrap();
    assert!(Fade::load(&path).unwrap_err().contains("odd"));
    let empty = Fade::default();
    assert_eq!(empty.duty_at(0), 0.0);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cue_parses_actions_and_first_fade() {
    let dir = temp_dir("cue");
    let path = dir.join("cue10_blink_left.bin");
    let mut bytes = Vec::new();
    // LED 2 duty 6000, LED 0 fade 10.
    for (led, kind, value) in [(2u8, 1u8, 6000u16), (0, 0, 10)] {
        bytes.extend_from_slice(&[led, kind]);
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    std::fs::write(&path, &bytes).unwrap();
    let cue = Cue::load(&path).unwrap();
    assert_eq!(cue.index, 10);
    assert_eq!(cue.name, "blink_left");
    assert_eq!(cue.actions[0].led_index, 2);
    assert_eq!(cue.actions[0].duty_cycle, 0.5);
    assert_eq!(cue.first_fade_index(), Some(10));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cue_rejects_bad_size_index_and_action() {
    let dir = temp_dir("cuebad");
    let short = dir.join("cue1.bin");
    std::fs::write(&short, [0u8; 3]).unwrap();
    assert!(Cue::load(&short).unwrap_err().contains("multiple of 4"));

    let bad_led = dir.join("cue2.bin");
    std::fs::write(&bad_led, [9u8, 0, 0, 0]).unwrap();
    assert!(Cue::load(&bad_led).unwrap_err().contains("LED index"));

    let bad_action = dir.join("cue3.bin");
    std::fs::write(&bad_action, [0u8, 7, 0, 0]).unwrap();
    assert!(Cue::load(&bad_action).unwrap_err().contains("action type"));

    let no_fade = Cue::default();
    assert_eq!(no_fade.first_fade_index(), None);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn library_loads_dirs_and_resolves_the_cue_fade() {
    let dir = temp_dir("lib");
    let fades = dir.join("fades");
    let cues = dir.join("cues");
    std::fs::create_dir_all(&fades).unwrap();
    std::fs::create_dir_all(&cues).unwrap();
    std::fs::write(fades.join("fade10.bin"), 3000u16.to_le_bytes()).unwrap();
    std::fs::write(
        cues.join("cue10_blink_left.bin"),
        [0u8, 0, 10, 0, 1u8, 1, 100, 0],
    )
    .unwrap();

    let lib = CurveLibrary::load_from_dirs(&fades, &cues);
    assert_eq!(lib.get_fade(10).unwrap().samples, vec![3000]);
    assert_eq!(lib.get_cue(10).unwrap().name, "blink_left");
    assert_eq!(lib.first_fade_for_cue(10).unwrap().index, 10);
    assert!(lib.first_fade_for_cue(11).is_none());
    assert!(lib.first_fade_for_cue(10).is_some());

    // A cue whose first fade action points at a missing fade resolves to
    // None rather than panicking.
    std::fs::write(cues.join("cue11.bin"), [0u8, 0, 99, 0]).unwrap();
    let lib = CurveLibrary::load_from_dirs(&fades, &cues);
    assert!(lib.first_fade_for_cue(11).is_none());

    // Missing dirs load empty (the host case).
    let empty = CurveLibrary::load_from_dirs(&dir.join("none"), &dir.join("none"));
    assert!(empty.fades.is_empty() && empty.cues.is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn packaged_curve_data_loads_completely() {
    // The shipped recipe's data, parsed exactly as the vehicle binary does
    // at startup. This is the real 26-file set, not a hand-built fixture.
    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../meta-scootie/recipes-core/led-curves/files");
    assert!(
        base.is_dir(),
        "curve recipe data missing at {}",
        base.display()
    );
    let lib = CurveLibrary::load_from_dirs(&base.join("fades"), &base.join("cues"));
    assert_eq!(lib.fades.len(), 13, "fades: {:?}", lib.fades.keys());
    assert_eq!(lib.cues.len(), 13, "cues: {:?}", lib.cues.keys());
    for index in 0..=12 {
        assert!(lib.get_fade(index).is_some(), "fade {index} missing");
        assert!(
            lib.get_fade(index).unwrap().duration_ms() > 0,
            "fade {index} is empty"
        );
        let cue = lib
            .get_cue(index)
            .unwrap_or_else(|| panic!("cue {index} missing"));
        assert!(!cue.actions.is_empty(), "cue {index} has no actions");
    }
    // The blinker cues (10/11/12) are fade-driven and share fade10, which
    // is what the DBC mirror samples. Cues 0/9 are duty-only.
    for index in [10, 11, 12] {
        assert!(
            lib.first_fade_for_cue(index).is_some(),
            "cue {index} references no loaded fade"
        );
    }
    for index in [0, 9] {
        assert!(
            lib.first_fade_for_cue(index).is_none(),
            "cue {index} must stay duty-only"
        );
    }
    // The blinker cues share fade10, which is what the DBC mirror samples.
    // Filenames use `cue10-blink_left`, so splitting on `_` yields the suffix.
    assert_eq!(lib.get_cue(10).unwrap().name, "left");
    assert_eq!(lib.get_cue(12).unwrap().name, "both");
    assert_eq!(lib.first_fade_for_cue(10).unwrap().index, 10);
}

#[test]
fn gamma_squares_the_duty() {
    assert_eq!(gamma_brightness(0.0), 0);
    assert_eq!(gamma_brightness(0.5), 63);
    assert_eq!(gamma_brightness(1.0), 255);
    // Out-of-range input clamps.
    assert_eq!(gamma_brightness(-1.0), 0);
    assert_eq!(gamma_brightness(2.0), 255);
}

#[test]
fn filename_helpers_parse_expected_shapes() {
    assert_eq!(extract_index("fade", "fade7_blink"), 7);
    assert_eq!(extract_index("fade", "notafade"), -1);
    assert_eq!(extract_index("fade", "fadex"), -1);
    assert_eq!(extract_name("cue", "cue10_blink_left"), "blink_left");
    assert_eq!(extract_name("cue", "cue10"), "cue10");
    assert_eq!(extract_name("cue", "other"), "other");
}
