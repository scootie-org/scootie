//! Host-side tests for the parts of the dashboard that can be asserted without
//! a GPU: the pure hop-on machine, the cluster view-model mapping, and the
//! pruning record. The Slint scene itself is checked by `build.rs` (it must
//! compile) and, at runtime, only on hardware.

use scootie_bus::broker::{Hash, Val};
use scootie_bus::state_keys_capnp::StateKey;
use scootie_ui::hopon::{combo_wire, parse_combo};
use scootie_ui::settings::{self, HOP_ON_COMBO};
use scootie_ui::viewmodel::{self, Blinker};
use scootie_ui::{Action, Cluster, HopOn, HopOnMode, HopOnResult, Inputs, Token};

fn parked() -> Inputs {
    Inputs {
        parked: true,
        ..Inputs::default()
    }
}

fn locked_active() -> Inputs {
    Inputs {
        parked: true,
        hop_on_active: true,
        ..Inputs::default()
    }
}

// --------------------------------------------------------------- combo grammar
#[test]
fn combo_round_trips_and_drops_unknown_tokens() {
    assert_eq!(
        parse_combo("LB|RB"),
        vec![Token::LeftBrake, Token::RightBrake]
    );
    assert_eq!(parse_combo(""), Vec::<Token>::new());
    // Empty parts and unknown tokens are ignored.
    assert_eq!(
        parse_combo("LB||XX|HORN"),
        vec![Token::LeftBrake, Token::Horn]
    );
    assert_eq!(combo_wire(&parse_combo("LB|RB|SBOX")), "LB|RB|SBOX");
}

// ------------------------------------------------------------- bottom-bar units

#[test]
fn total_is_metres_over_a_thousand_floored_to_100m() {
    // Odometer is reported in metres by the ECU and displayed in kilometres
    // floored to the nearest 100 m (`107_000 m = 107.0 km`, not `10700.0`).
    assert_eq!(viewmodel::total_text(107_000), "107.0");
    assert_eq!(viewmodel::total_text(0), "0.0");
    // Flooring to 100 m: 199 m reads 0.1, not 0.2.
    assert_eq!(viewmodel::total_text(199), "0.1");
    // The simulator's 1234.5 km default.
    assert_eq!(viewmodel::total_text(1_234_500), "1234.5");
}

// --------------------------------------------------------------------- learning

#[test]
fn learning_commits_a_combo_after_idle() {
    let mut h = HopOn::new();
    assert_eq!(
        h.start_learning(0, true),
        vec![Action::HopOn("engage-learning")]
    );
    assert_eq!(h.mode(), HopOnMode::Learning);

    let mut cur = parked();
    cur.brake_left = true;
    assert!(h.tick(100, cur).is_empty());
    assert_eq!(h.captured(), &[Token::LeftBrake]);

    cur.brake_left = false;
    h.tick(200, cur);
    cur.brake_right = true;
    h.tick(300, cur);
    assert_eq!(h.captured(), &[Token::LeftBrake, Token::RightBrake]);

    // 300 + 5 000 is the idle deadline.
    let a = h.tick(5_300, cur);
    assert!(
        a.contains(&Action::PersistCombo("LB|RB".to_string())),
        "{a:?}"
    );
    assert!(a.contains(&Action::HopOn("release")), "{a:?}");
    assert_eq!(h.mode(), HopOnMode::Idle);
    assert_eq!(h.last_result(), HopOnResult::Saved);
    assert_eq!(h.combo(), &[Token::LeftBrake, Token::RightBrake]);
}

#[test]
fn learning_aborts_below_two_tokens() {
    let mut h = HopOn::new();
    h.start_learning(0, true);
    let mut cur = parked();
    cur.horn = true;
    h.tick(100, cur);

    let a = h.tick(5_200, cur);
    assert!(a.contains(&Action::HopOn("release")), "{a:?}");
    assert!(
        !a.iter().any(|x| matches!(x, Action::PersistCombo(_))),
        "{a:?}"
    );
    assert_eq!(h.last_result(), HopOnResult::Aborted);
    assert!(!h.has_combo());
    assert_eq!(h.mode(), HopOnMode::Idle);
}

#[test]
fn learning_is_refused_unless_at_rest() {
    let mut h = HopOn::new();
    assert!(h.start_learning(0, false).is_empty());
    assert_eq!(h.mode(), HopOnMode::Idle);
}

// ------------------------------------------------------------------------- lock

#[test]
fn lock_restores_when_the_vehicle_already_holds_hop_on() {
    let mut h = HopOn::new();
    h.set_combo(0, "LB|RB", false, false);
    let a = h.tick(0, locked_active());
    assert!(a.contains(&Action::EnterLock), "{a:?}");
    assert!(a.contains(&Action::Backlight(true)), "{a:?}");
    assert_eq!(h.mode(), HopOnMode::Locked);
}

#[test]
fn a_wrong_prefix_never_unlocks_and_the_buffer_clears_on_idle() {
    let mut h = HopOn::new();
    h.set_combo(0, "LB|RB", false, false);
    h.tick(0, locked_active());

    let mut cur = locked_active();
    cur.horn = true;
    assert!(h.tick(100, cur).is_empty());

    cur.horn = false;
    assert!(h.tick(5_200, cur).is_empty());
    assert_eq!(h.mode(), HopOnMode::Locked, "a wrong press must not unlock");
    assert!(h.captured().is_empty(), "idle clears the locked buffer");
}

#[test]
fn the_stored_sequence_unlocks() {
    let mut h = HopOn::new();
    h.set_combo(0, "LB|RB", false, false);
    h.tick(0, locked_active());

    let mut cur = locked_active();
    cur.brake_left = true;
    h.tick(6_000, cur);
    cur.brake_left = false;
    cur.brake_right = true;
    let a = h.tick(6_100, cur);

    assert!(a.contains(&Action::HopOn("release")), "{a:?}");
    assert!(a.contains(&Action::ExitLock), "{a:?}");
    assert_eq!(h.mode(), HopOnMode::Idle);
    assert_eq!(h.last_result(), HopOnResult::Unlocked);
}

#[test]
fn the_lock_backlight_turns_off_after_thirty_seconds() {
    let mut h = HopOn::new();
    h.set_combo(0, "HORN", false, false);
    h.tick(0, locked_active());
    let a = h.tick(30_000, locked_active());
    assert!(a.contains(&Action::Backlight(false)), "{a:?}");
}

#[test]
fn leaving_the_at_rest_family_releases_the_lock() {
    let mut h = HopOn::new();
    h.set_combo(0, "HORN", false, false);
    h.tick(0, locked_active());
    let a = h.tick(100, Inputs::default());
    assert!(a.contains(&Action::HopOn("release")), "{a:?}");
    assert!(a.contains(&Action::ExitLock), "{a:?}");
    assert_eq!(h.mode(), HopOnMode::Idle);
}

#[test]
fn activate_is_refused_without_a_combo_or_at_rest() {
    let mut h = HopOn::new();
    h.set_combo(0, "HORN", false, false);
    assert!(h.activate(0, false).is_empty(), "not at rest");
    assert!(!h.activate(0, true).is_empty());
}

// ------------------------------------------------------------- cluster mapping

#[test]
fn the_cluster_maps_the_bus_fields() {
    let mut c = Cluster::new();
    assert_eq!(c.packs[0].charge_pct, None, "a missing battery is not 0 %");

    let mut v = Hash::new();
    v.insert("state".into(), Val::Text("ready-to-drive".into()));
    v.insert("blinker:state".into(), Val::Text("left".into()));
    assert!(c.apply(StateKey::Vehicle, &v));
    assert_eq!(c.vehicle.state, "ready-to-drive");
    assert_eq!(c.vehicle.blinker, Blinker::Left);

    // Wheel-corrected speed wins over raw speed.
    let mut e = Hash::new();
    e.insert("speed".into(), Val::Int(37));
    e.insert("corrected-speed".into(), Val::Int(41));
    e.insert("power".into(), Val::Int(1_500_000)); // mW
    e.insert("odometer".into(), Val::Int(1_234_000)); // metres
    assert!(c.apply(StateKey::EngineEcu, &e));
    assert_eq!(c.drive.speed_kmh, 41);
    assert_eq!(c.drive.power_w, 1500);
    assert_eq!(c.drive.odometer_m, 1_234_000);

    let mut b = Hash::new();
    b.insert("charge".into(), Val::Int(72));
    b.insert("low-soc".into(), Val::Bool(true));
    assert!(c.apply(StateKey::Battery0, &b));
    assert_eq!(c.packs[0].charge_pct, Some(72));
    assert!(c.packs[0].low_soc);

    assert!(!c.apply(StateKey::Battery0, &b), "no change → no repaint");
}

/// The device path (not just the capture preset) must source every field the
/// cluster shows: `scooter.temperature`, the CBB pack, the second main pack, the
/// road HUD and the trip stats.
#[test]
fn the_cluster_maps_the_status_hud_and_trip_fields() {
    let mut c = Cluster::new();
    assert_eq!(c.vehicle.temp_c, None);
    assert!(!c.low_voltage.cb_present);

    let mut s = Hash::new();
    s.insert("temperature".into(), Val::Text("18.5".into()));
    assert!(c.apply(StateKey::Scooter, &s));
    assert_eq!(c.vehicle.temp_c, Some(18.5));
    // A dropped ambient sensor clears the reading (the glyph hides).
    s.insert("temperature".into(), Val::Text(String::new()));
    assert!(c.apply(StateKey::Scooter, &s));
    assert_eq!(c.vehicle.temp_c, None);

    let mut b1 = Hash::new();
    b1.insert("charge".into(), Val::Text("75".into()));
    assert!(c.apply(StateKey::Battery1, &b1));
    assert_eq!(c.packs[1].charge_pct, Some(75));

    let mut cb = Hash::new();
    cb.insert("charge".into(), Val::Int(95));
    cb.insert("present".into(), Val::Text("true".into()));
    assert!(c.apply(StateKey::CbBattery, &cb));
    assert_eq!(c.low_voltage.cb_charge_pct, Some(95));
    assert!(c.low_voltage.cb_present);

    let mut nav = Hash::new();
    nav.insert("road-name".into(), Val::Text("Alexanderplatz".into()));
    nav.insert("speed-limit".into(), Val::Text("30".into()));
    assert!(c.apply(StateKey::Navigation, &nav));
    assert_eq!(c.nav.road_name.as_deref(), Some("Alexanderplatz"));
    assert_eq!(c.nav.speed_limit.as_deref(), Some("30"));
    // No match → the HUD row vanishes, it does not render an empty pill.
    nav.insert("road-name".into(), Val::Text(String::new()));
    assert!(c.apply(StateKey::Navigation, &nav));
    assert_eq!(c.nav.road_name, None);

    let mut t = Hash::new();
    t.insert("distance-m".into(), Val::Int(12_300));
    assert!(c.apply(StateKey::Trip, &t));
    assert_eq!(c.drive.trip_distance_m, Some(12_300));
}

/// The cluster's telltales: the parked brake light, the engine-warning light
/// from the `<source>:fault` sets (the ECU-fault branch), the `unable-to-drive`
/// toggle, and the main-power-lost branch.
#[test]
fn the_cluster_maps_the_telltale_inputs() {
    let mut c = Cluster::new();
    assert!(!c.parked());
    assert!(!c.engine_fault());

    let mut v = Hash::new();
    v.insert("state".into(), Val::Text("parked".into()));
    assert!(c.apply(StateKey::Vehicle, &v));
    assert!(c.parked());

    // Main power cut with the seatbox closed while parked → engine warning.
    v.insert("main-power".into(), Val::Int(1));
    v.insert("seatbox:lock".into(), Val::Text("closed".into()));
    assert!(c.apply(StateKey::Vehicle, &v));
    assert!(c.engine_fault());

    // The seatbox open suppresses the branch (48 V bus cut is expected then).
    v.insert("seatbox:lock".into(), Val::Text("open".into()));
    assert!(c.apply(StateKey::Vehicle, &v));
    assert!(!c.engine_fault());

    // The ECU-fault branch is the active fault *set*, not the hash field: one
    // member on `engine-ecu:fault` lights the warning on its own.
    assert!(!c.has_ecu_fault());
    c.set_faults(&["35".to_string()], &[], &[]);
    assert!(c.has_ecu_fault());
    assert_eq!(c.ecu_fault_count(), 1);
    assert!(c.engine_fault());

    // `unable-to-drive=on` also lights the engine fault indicator.
    c.set_faults(&[], &[], &[]);
    v.insert("unable-to-drive".into(), Val::Text("on".into()));
    assert!(c.apply(StateKey::Vehicle, &v));
    assert!(c.engine_fault());

    // A battery fault set is the other telltale's input (pack 1 needs no
    // `active` gate; pack 0 only counts while it is in play).
    assert!(!c.has_battery_fault());
    c.set_faults(&[], &[], &["7".to_string()]);
    assert!(c.has_battery_fault());
    assert_eq!(c.battery_fault_count(), 1);
    // Pack 0's faults only count while that pack is active (`batteryFault`).
    c.set_faults(&[], &["9".to_string()], &[]);
    assert!(!c.has_battery_fault());
    assert_eq!(c.battery_fault_count(), 1);
}

/// `aux-battery` — the 12 V auxiliary pack has no `present` field on the wire,
/// so any published value indicates it is present.
#[test]
fn the_cluster_maps_the_aux_battery() {
    let mut c = Cluster::new();
    assert_eq!(c.low_voltage.aux_charge_pct, None);
    assert!(!c.low_voltage.aux_present);

    let mut a = Hash::new();
    a.insert("charge".into(), Val::Int(100));
    a.insert("voltage".into(), Val::Int(12_500));
    assert!(c.apply(StateKey::AuxBattery, &a));
    assert_eq!(c.low_voltage.aux_charge_pct, Some(100));
    assert!(c.low_voltage.aux_present);
}

// ------------------------------------------------------------- settings pruning

#[test]
fn only_supported_settings_are_consumed() {
    assert_eq!(
        settings::CONSUMED,
        &[
            HOP_ON_COMBO,
            settings::THEME,
            settings::SHORTCUT_MENU_ITEMS,
            settings::MAP_VIEW_MODE,
            settings::ROAD_DISPLAY,
            settings::BACKLIGHT_MODE,
            settings::ALARM_ENABLED,
            settings::ONBOARDING_COMPLETED,
        ]
    );
    assert!(settings::consumes(HOP_ON_COMBO));
    assert!(settings::consumes(settings::THEME));
    assert!(settings::consumes(settings::SHORTCUT_MENU_ITEMS));
    assert!(settings::consumes(settings::MAP_VIEW_MODE));
    assert!(settings::consumes(settings::ROAD_DISPLAY));
    assert!(settings::consumes(settings::BACKLIGHT_MODE));
    assert!(settings::consumes(settings::ALARM_ENABLED));
    assert!(settings::consumes(settings::ONBOARDING_COMPLETED));
}

#[test]
fn nothing_removed_is_consumed() {
    assert!(!settings::REMOVED.is_empty());
    for (key, reason) in settings::REMOVED {
        assert!(
            !settings::consumes(key),
            "{key} is removed ({reason}) but consumed"
        );
    }
}

/// Guard against accidental reintroduction of gamification settings keys;
/// `theme` and the shortcut menu remain consumed product features.
#[test]
fn the_anti_goals_are_gone_and_nothing_reintroduces_them() {
    for key in settings::CONSUMED {
        let k = key.to_ascii_lowercase();
        for needle in ["milestone", "confetti", "streak", "achievement"] {
            assert!(
                !k.contains(needle),
                "{key} re-introduces the anti-goal {needle}"
            );
        }
    }
    // The removed families (saved destinations / route plans) are recorded too.
    assert!(settings::REMOVED_FAMILIES.contains(&"dashboard.saved-locations."));
}

// ----------------------------------------------------------- runtime glyphs

/// Runtime text (street names, manoeuvres, notifications) arrives from the bus
/// as a `String` and is not a `.slint` literal. Since `build.rs` embeds the
/// fonts as **files** (`EmbedFiles`), every glyph in a bundled face is
/// available with no per-character subsetting. What must hold is (a) the
/// generated module registers the font files from memory, and (b) the embedded
/// faces really cover the repertoire the dashboard draws.
#[test]
fn embedded_fonts_cover_the_runtime_repertoire() {
    let generated =
        std::fs::read_to_string(env!("SLINT_INCLUDE_GENERATED")).expect("generated Slint module");
    assert!(
        generated.matches("register_font_from_memory").count() >= 5,
        "the generated module must embed the font files (EmbedFiles), not bitmap-font glyphs"
    );
    let fonts: [&[u8]; 7] = [
        include_bytes!("../assets/fonts/Roboto-Regular.ttf"),
        include_bytes!("../assets/fonts/Roboto-Light.ttf"),
        include_bytes!("../assets/fonts/Roboto-Thin.ttf"),
        include_bytes!("../assets/fonts/Roboto-Medium.ttf"),
        include_bytes!("../assets/fonts/Roboto-Bold.ttf"),
        include_bytes!("../assets/fonts/Roboto-Italic.ttf"),
        include_bytes!("../assets/fonts/MaterialSymbolsOutlined-Filled.ttf"),
    ];
    let faces: Vec<ttf_parser::Face<'_>> = fonts
        .iter()
        .map(|f| ttf_parser::Face::parse(f, 0).expect("embedded font parses"))
        .collect();
    for ch in "+üßéäöÄÖÜ°—Ø±àçñŁž–…‘’“”·×".chars() {
        assert!(
            faces.iter().any(|f| f.glyph_index(ch).is_some()),
            "U+{:04X} {ch:?} is in no embedded font",
            ch as u32
        );
    }
}

// ------------------------------------------------------- overlay backdrop blur

use scootie_ui::backdrop::{self, SHORTCUT_SIGMA};
use slint::{Rgba8Pixel, SharedPixelBuffer};

/// A `w`x`h` field of one colour.
fn field(w: u32, h: u32, v: u8) -> SharedPixelBuffer<Rgba8Pixel> {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
    for px in buf.make_mut_slice() {
        *px = Rgba8Pixel {
            r: v,
            g: v,
            b: v,
            a: 255,
        };
    }
    buf
}

/// `w`x`h`, dark left half / bright right half — a vertical step edge at x = w/2.
fn step(w: u32, h: u32) -> SharedPixelBuffer<Rgba8Pixel> {
    let mut buf = field(w, h, 0);
    for y in 0..h as usize {
        for x in w as usize / 2..w as usize {
            buf.make_mut_slice()[y * w as usize + x].r = 255;
        }
    }
    buf
}

/// The red channel, row-major.
fn red(buf: &SharedPixelBuffer<Rgba8Pixel>) -> Vec<u8> {
    buf.as_slice().iter().map(|p| p.r).collect()
}

/// The standard normal CDF (Abramowitz & Stegun 26.2.19), |error| < 1e-7: the
/// blur is checked against the Gaussian it stands in for.
fn phi(x: f32) -> f32 {
    let t = 1.0 / (1.0 + 0.231_641_9 * x.abs());
    let poly = t
        * (0.319_381_53
            + t * (-0.356_563_78 + t * (1.781_477_9 + t * (-1.821_255_9 + t * 1.330_274_4))));
    let cdf = 1.0 - 0.398_942_3 * (-x * x / 2.0).exp() * poly;
    if x >= 0.0 {
        cdf
    } else {
        1.0 - cdf
    }
}

/// A flat field is a fixed point: the rounding must not drift the level (three
/// passes of truncation would darken every overlay by 1-3).
#[test]
fn blur_keeps_a_flat_field_exact() {
    for v in [0u8, 1, 128, 254, 255] {
        let out = backdrop::blur(&field(64, 48, v), SHORTCUT_SIGMA);
        assert!(red(&out).iter().all(|&p| p == v), "flat {v} drifted");
    }
}

/// A 1x1 and an empty buffer are not a panic (the capture harness can hand
/// either over).
#[test]
fn blur_survives_degenerate_buffers() {
    assert_eq!(backdrop::blur(&field(1, 1, 200), SHORTCUT_SIGMA).width(), 1);
    assert_eq!(backdrop::blur(&field(0, 0, 0), SHORTCUT_SIGMA).width(), 0);
}

/// A step edge comes out monotone, symmetric about the transition and
/// mean-preserving (Gaussian-like response). The step flips
/// between pixel 31 (dark) and pixel 32 (bright), so the transition sits at
/// x = 32 and pixel 31-d pairs with pixel 32+d.
#[test]
fn blur_turns_a_step_into_a_symmetric_edge() {
    let (w, h) = (64u32, 8u32);
    let out = red(&backdrop::blur(&step(w, h), SHORTCUT_SIGMA));
    let row = &out[4 * w as usize..5 * w as usize];
    for x in 1..w as usize {
        assert!(row[x] >= row[x - 1], "edge is not monotone at {x}");
    }
    for d in 0..12 {
        let (l, r) = (row[31 - d] as i32, row[32 + d] as i32);
        assert!(
            (l + r - 255).abs() <= 1,
            "edge is asymmetric at +-{d}: {l}/{r}"
        );
    }
    let before: i64 = 255 * (w as i64 / 2) * h as i64;
    let after: i64 = out.iter().map(|&p| p as i64).sum();
    assert!(
        (after - before).abs() * 100 < before,
        "blur moved the energy: {after} vs {before}"
    );
}

/// The pixel `d` past the transition sits at Phi((d+0.5)/sigma) of the step.
/// Check both the shortcut's fitted blur and wider kernels. The +/-5 tolerance
/// covers the box cascade's departure from an ideal Gaussian.
#[test]
fn the_edge_profile_has_the_gaussian_width() {
    let (w, h) = (48u32, 4u32);
    for sigma in [SHORTCUT_SIGMA, 3.75, 8.0] {
        let out = red(&backdrop::blur(&step(w, h), sigma));
        let mid = w as usize / 2;
        let row = &out[2 * w as usize..3 * w as usize];
        for d in 0..=4u32 {
            let want = |sign: f32| (255.0 * phi(sign * (d as f32 + 0.5) / sigma)).round() as i32;
            let (light, dark) = (
                row[mid + d as usize] as i32,
                row[mid - 1 - d as usize] as i32,
            );
            assert!(
                (light - want(1.0)).abs() <= 5,
                "sigma {sigma}, d {d}: bright side reads {light}, want {}",
                want(1.0)
            );
            assert!(
                (dark - want(-1.0)).abs() <= 5,
                "sigma {sigma}, d {d}: dark side reads {dark}, want {}",
                want(-1.0)
            );
        }
    }
}

// --------------------------------------------------- power & recuperation (#2)

/// Power, energy percentage and recuperation fraction derive from `engine-ecu`.
#[test]
fn the_power_and_regen_helpers_track_ecu_power() {
    let mut c = Cluster::new();
    assert_eq!(c.energy_pct(), 0.0);
    assert!(!c.regenerating());
    assert_eq!(c.regen_frac(), 0.0);

    let mut e = Hash::new();
    e.insert("speed".into(), Val::Int(30));
    e.insert("power".into(), Val::Int(3_000_000)); // mW = 3.0 kW
    c.apply(StateKey::EngineEcu, &e);
    assert_eq!(c.drive.speed_kmh, 30);
    assert!((c.power_kw() - 3.0).abs() < 1e-6);
    assert!((c.energy_pct() - 100.0).abs() < 1e-6);
    assert!(!c.regenerating());

    let mut e = Hash::new();
    e.insert("power".into(), Val::Int(-270_000)); // mW = -0.27 kW = half the 0.54 regen max
    c.apply(StateKey::EngineEcu, &e);
    assert!(c.regenerating());
    assert!((c.regen_frac() - 0.5).abs() < 1e-6);
    assert_eq!(c.energy_pct(), 0.0);
}

#[test]
fn designer_pack_removal_clears_stale_charge_and_dual_mode() {
    let mut c = Cluster::new();
    let pack = |present, charge| {
        Hash::from([
            ("present".into(), Val::Bool(present)),
            ("charge".into(), Val::Int(charge)),
            ("charging".into(), Val::Bool(true)),
        ])
    };
    c.apply(StateKey::Battery0, &pack(true, 80));
    c.apply(StateKey::Battery1, &pack(true, 60));
    assert!(c.dual_battery());
    assert_eq!(c.range_km(), Some(63));
    c.apply(StateKey::Battery0, &pack(false, 80));
    assert_eq!(c.packs[0].charge_pct, None);
    assert!(!c.packs[0].charging);
    assert!(!c.dual_battery());
    assert_eq!(c.range_km(), Some(27));
    c.apply(StateKey::Battery1, &Hash::new());
    assert_eq!(c.range_km(), None);
    assert!(!c.charging());
}

#[test]
fn designer_energy_uses_power_not_speed_and_regen_is_separate() {
    let mut c = Cluster::new();
    c.drive.speed_kmh = 45;
    assert_eq!(c.energy_pct(), 0.0);
    c.drive.power_w = 1500;
    assert_eq!(c.energy_pct(), 50.0);
    c.drive.power_w = -270;
    assert_eq!(c.energy_pct(), 0.0);
    assert_eq!(c.regen_frac(), 0.5);
    c.packs[0].charge_pct = Some(80);
    c.packs[1].charge_pct = Some(80);
    assert_eq!(c.regen_frac(), 0.25);
    c.drive.power_w = 1500;
    assert_eq!(c.energy_pct(), 50.0); // second pack does not change the dial scale
    c.drive.power_w = 9000;
    assert_eq!(c.energy_pct(), 100.0);
}

#[test]
fn designer_range_uses_pack_health_and_overspeed_requires_valid_limit() {
    let mut c = Cluster::new();
    c.packs[0].charge_pct = Some(100);
    c.packs[0].health_pct = Some(80);
    assert_eq!(c.range_km(), Some(36));
    c.drive.speed_kmh = 31;
    for limit in [None, Some("none"), Some("0")] {
        c.nav.speed_limit = limit.map(str::to_owned);
        assert!(!c.overspeed());
    }
    c.nav.speed_limit = Some("30".into());
    assert!(c.overspeed());
    c.drive.speed_kmh = 30;
    assert!(!c.overspeed());
}

#[test]
fn designer_status_fields_follow_disconnects_and_invalid_temperature() {
    let mut c = Cluster::new();
    c.apply(
        StateKey::Ble,
        &Hash::from([("status".into(), Val::Text("connected".into()))]),
    );
    assert_eq!(
        c.connectivity.bluetooth_status.as_deref(),
        Some("connected")
    );
    c.apply(StateKey::Ble, &Hash::new());
    assert_eq!(c.connectivity.bluetooth_status, None);
    for value in ["NaN", "inf", ""] {
        c.apply(
            StateKey::Scooter,
            &Hash::from([("temperature".into(), Val::Text(value.into()))]),
        );
        assert_eq!(c.vehicle.temp_c, None);
    }
}

// --------------------------------------------------- shortcut items parser

#[test]
fn shortcut_items_parser_handles_valid_dedup_and_rejects_malformed_json() {
    use scootie_ui::service::parse_shortcut_items;

    assert_eq!(
        parse_shortcut_items(r#"["view","theme","stop-navigation"]"#),
        Some(vec![
            "view".to_string(),
            "theme".to_string(),
            "stop-navigation".to_string(),
        ])
    );
    assert_eq!(
        parse_shortcut_items("  [ \"view\" , \"view\" , \"theme\" ]  "),
        Some(vec!["view".to_string(), "theme".to_string()])
    );
    assert_eq!(parse_shortcut_items("[]"), Some(Vec::new()));
    assert_eq!(
        parse_shortcut_items(r#"["destination:550e8400-e29b-41d4-a716-446655440000:home"]"#),
        Some(vec![
            "destination:550e8400-e29b-41d4-a716-446655440000:home".to_string()
        ])
    );
    for bad in [
        "",
        "null",
        "not json",
        r#"["view",]"#,
        r#"[123]"#,
        r#"["unterminated"#,
        r#"["view"] trailing"#,
    ] {
        assert_eq!(parse_shortcut_items(bad), None, "must reject {bad:?}");
    }
}
