//! Reference-state seeding for the offscreen capture harness.
//!
//! The read-only screens (About, System Info, Debug, the shortcut menu) render
//! bus-derived state in the live app. The capture harness seeds a deterministic
//! parked preset so offscreen captures are reproducible.
//!
//! Included by `src/bin/scootie-ui-capture.rs` with `#[path]`; it needs the Slint
//! types the bin generates with `slint::include_modules!()`, so it lives next to
//! the bins rather than in the library.

use std::rc::Rc;

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::{
    About, AutoLock, Dashboard, DebugInfo, DebugLine, DbgLine, Hibernation, InfoRow, Maintenance,
    Menu, MenuItem, ShortcutAction, ShortcutMenu, SystemInfo, VersionInfo, VersionRow, S4,
};

fn s(v: &str) -> SharedString {
    SharedString::from(v)
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::from(Rc::new(VecModel::from(items)))
}

/// A plain `label: value` row (label carries its own colon).
fn row(label: &str, value: &str) -> InfoRow {
    InfoRow {
        label: s(label),
        value: s(value),
        has_icon: false,
        before: SharedString::default(),
        after: SharedString::default(),
        icon_code: 0,
    }
}

/// A segmented row: `before` + a Material Symbols glyph (chosen in Slint from
/// `icon_code`) + `after`. 1 = `autorenew`, 2 = `battery_alert`.
fn seg(label: &str, before: &str, icon_code: i32, after: &str) -> InfoRow {
    InfoRow {
        label: s(label),
        value: SharedString::default(),
        has_icon: true,
        before: s(before),
        after: s(after),
        icon_code,
    }
}

/// `InfoRow.icon-code` for `MaterialIcon.iconAutorenew`.
const GLYPH_AUTORENEW: i32 = 1;

/// System Info, seeded for the parked preset. `page` selects which page shows.
pub fn seed_system_info(ui: &Dashboard, page: i32) {
    let g = ui.global::<SystemInfo>();
    g.set_page(page);

    // --- page 0: Components ------------------------------------------------
    g.set_mdb(model(vec![
        row("Firmware:", "1.14.0"),
        row("Serial:", "3a1d59d4d1e145d2"),
    ]));
    g.set_dbc(model(vec![
        row("Firmware:", "1.14.0"),
        row("Serial:", "0e0421d4ee6ba0ab"),
    ]));
    g.set_nrf(model(vec![
        row("Firmware:", "v2.3.0-ls"),
        row("Link baud:", "1 Mbit/s"),
        row("Link caps:", "OTA tunnel"),
        row("Update status:", "idle"),
    ]));
    g.set_ecu(model(vec![
        row("Firmware:", "2.1.0-sim"),
        row("Base version:", "1.0"),
        row("App version:", "2.1"),
        row("Rated power:", "2.5 kW"),
        row("Max speed:", "45 km/h"),
    ]));

    // --- page 1: Connectivity ---------------------------------------------
    g.set_bluetooth(model(vec![
        row("MAC:", "f6:7e:c2:32:b3:bf"),
        row("Status:", "Connected"),
    ]));
    g.set_identity(model(vec![
        row("IMEI:", "359800030914123"),
        row("ICCID:", "8949000000000000001"),
        row("IMSI:", "262010123456789"),
    ]));
    g.set_network(model(vec![
        row("SIM:", "present"),
        row("Registration:", "home"),
        row("Operator:", "Vodafone.de (26202)"),
        row("Access tech:", "LTE"),
        row("Signal:", "75%"),
        row("Connectivity:", "connected"),
        row("IP address:", "10.132.44.17"),
    ]));

    // --- page 2: Batteries -------------------------------------------------
    g.set_battery0(model(vec![
        row("Capacity:", "37.6 Ah / 47.0 Ah (80%)"),
        row("Voltage:", "48.46 V"),
        seg("Health:", "94", GLYPH_AUTORENEW, " / 98%"),
        row("Serial:", "T-SIM2200000042"),
        row("Manufactured:", "2020-09-17"),
        row("Firmware:", "2.28"),
    ]));
    g.set_battery1(model(vec![
        row("Capacity:", "35.3 Ah / 47.0 Ah (75%)"),
        row("Voltage:", "48.46 V"),
        seg("Health:", "94", GLYPH_AUTORENEW, " / 98%"),
        row("Serial:", "T-SIM2200000142"),
        row("Manufactured:", "2020-09-17"),
        row("Firmware:", "2.28"),
    ]));
    // The CBB/AUX packs report nothing worth a section in the parked preset.
    g.set_cbb(model(vec![]));
    g.set_aux(model(vec![]));
}

fn hdr(title: &str) -> DebugLine {
    DebugLine {
        header: true,
        label: s(title),
        value: SharedString::default(),
        alt: false,
    }
}

fn drow(label: &str, value: &str, alt: bool) -> DebugLine {
    DebugLine {
        header: false,
        label: s(label),
        value: s(value),
        alt,
    }
}

/// A section: its header, then its rows with even rows flagged `alt`.
fn section(title: &str, rows: &[(&str, &str)]) -> Vec<DebugLine> {
    let mut out = vec![hdr(title)];
    for (i, (label, value)) in rows.iter().enumerate() {
        out.push(drow(label, value, i % 2 == 0));
    }
    out
}

/// The Debug screen, seeded for the parked preset.
pub fn seed_debug(ui: &Dashboard) {
    let mut lines = Vec::new();
    lines.extend(section("VEHICLE", &[("State", "parked")]));
    lines.extend(section(
        "ENGINE",
        &[
            ("Speed", "0.0 km/h"),
            ("RPM", "0 RPM"),
            ("Odometer", "0.0 km"),
        ],
    ));
    lines.extend(section(
        "SWITCHES",
        &[
            ("Kickstand", "down"),
            ("Seatbox Lock", "closed"),
            ("Brake L", "off"),
            ("Brake R", "off"),
            ("Blinker", "off"),
        ],
    ));
    lines.extend(section(
        "GPS",
        &[
            ("Latitude", "52.520008"),
            ("Longitude", "13.404954"),
            ("Altitude", "0.0 m"),
        ],
    ));
    lines.extend(section(
        "BATTERY 0",
        &[
            ("Present", "true"),
            ("State", "active"),
            ("Charge", "80%"),
            ("Voltage", "48464 mV"),
        ],
    ));
    lines.extend(section(
        "BATTERY 1",
        &[
            ("Present", "true"),
            ("State", "idle"),
            ("Charge", "75%"),
            ("Voltage", "48464 mV"),
        ],
    ));
    lines.extend(section(
        "INTERNET",
        &[
            ("Modem", "connected"),
            ("Connectivity", "connected"),
            ("Status", "Connected"),
            ("Cloud", "Connected"),
            ("IP", "10.132.44.17"),
            ("Access Tech", "LTE"),
            ("Signal", "75%"),
            ("Health", "normal"),
        ],
    ));
    lines.extend(section(
        "SIM / MODEM IDENTITY",
        &[
            ("IMEI", "359800030914123"),
            ("ICCID", "8949000000000000001"),
            ("IMSI", "262010123456789"),
        ],
    ));
    lines.extend(section(
        "MODEM",
        &[
            ("Operator", "Vodafone.de"),
            ("Operator Code", "26202"),
            ("Registration", "home"),
            ("Roaming", "false"),
            ("Power", "on"),
            ("SIM State", "present"),
            ("SIM Lock", ""),
            ("PIN Action", "ok"),
            ("APN Action", "ok"),
            ("Reg Fail", ""),
            ("Error", "ok"),
        ],
    ));
    lines.extend(section(
        "OTA",
        &[("DBC Status", "idle"), ("DBC Download", "0%")],
    ));

    ui.global::<DebugInfo>().set_lines(model(lines));
}

/// About: the firmware version rows (`systemInfoService.versionRows`).
pub fn seed_about(ui: &Dashboard) {
    let g = ui.global::<About>();
    g.set_version_rows(model(vec![
        VersionRow { label: s("MDB:"), value: s("1.14.0") },
        VersionRow { label: s("DBC:"), value: s("1.14.0") },
        VersionRow { label: s("nRF:"), value: s("v2.3.0-ls") },
        VersionRow { label: s("ECU:"), value: s("2.1.0-sim") },
    ]));
}

/// The shortcut menu's default actions (`ShortcutMenuItems::defaultItems()`
/// filtered by what is available for the parked state: view + theme).
pub fn seed_shortcut(ui: &Dashboard, selected: i32) {
    let g = ui.global::<ShortcutMenu>();
    g.set_actions(model(vec![
        // kind "view" in the cluster → `MaterialIcon.iconMap`; the label is
        // `shortcutViewMap` (the cluster is the other screen).
        ShortcutAction { kind: s("view"), label: s("Map View"), icon: s("") },
        // kind "theme", currently dark → `MaterialIcon.iconLightMode`.
        ShortcutAction { kind: s("theme"), label: s("Light Theme"), icon: s("") },
    ]));
    g.set_selected(selected);
}

/// The menu root for the parked state: the hop-on action, then Navigation /
/// Settings / Info submenus and the three top-level actions.
pub fn seed_menu(ui: &Dashboard) {
    let g = ui.global::<Menu>();
    let mut menu = scootie_ui::Menu::new();
    menu.show(scootie_ui::Ctx { has_combo: true, parked: true, on_map: false, navigating: false });
    g.set_title(s(menu.title()));
    g.set_items(model(menu.items().iter().map(|it| {
        let (title, subtitle, icon) = it.presentation();
        MenuItem {
            id: s(it.id), title: s(title), subtitle: s(subtitle), kind: s(it.kind),
            value_label: s(if it.id == "hazard_lights" { "Off" } else { "" }),
            leading_icon: s(icon), caution: false,
        }
    }).collect()));
    g.set_selected(menu.selected() as i32);
    g.set_background_screen(1);
}

/// `VersionOverlay.qml` in the parked state (the build versions match the About
/// screen seed; AUX/CBB from the parked preset).
pub fn seed_version(ui: &Dashboard) {
    let g = ui.global::<VersionInfo>();
    g.set_mdb(s("1.14.0"));
    g.set_dbc(s("1.14.0"));
    g.set_nrf(s("v2.3.0-ls"));
    g.set_ecu(s("2.1.0-sim"));
    g.set_aux_mv(12500);
    g.set_aux_charge(100);
    g.set_cb_charge(95);
    g.set_serial_visible(false);
}

/// `ManualHibernationOverlay.qml` prompt mode (`waiting-hibernation`, state 13).
/// Both brakes were already held when the state changed, so the forced-hold
/// countdown never started — the reference shows no countdown line.
pub fn seed_hibernation(ui: &Dashboard) {
    let g = ui.global::<Hibernation>();
    g.set_mode(0);
    g.set_both_brakes_held(true);
    g.set_countdown_active(false);
    g.set_countdown(15);
}

/// `AutoLockCountdownOverlay.qml`: parked, 58 s left of the idle timer.
pub fn seed_autolock(ui: &Dashboard) {
    ui.global::<AutoLock>().set_remaining(58);
}

/// `MaintenanceScreen.qml` loading mode with the vehicle's raw state label.
pub fn seed_maintenance(ui: &Dashboard) {
    ui.global::<Maintenance>().set_state_raw(s("stand-by"));
}

/// Secondary screens and overlays (`screens4.slint`), seeded with the parked
/// preset copy and values for offscreen capture.
pub fn seed_s4(ui: &Dashboard) {
    let g = ui.global::<S4>();

    // nav-setup: display maps missing, routing present, one region resolved.
    g.set_nav_body(s(
        "Offline map tiles render the map without internet. \
         Download the map pack for your region.",
    ));

    // keycard enroll.
    g.set_kc_body(s(
        "Start enrollment, then tap a card or a phone key set up in the app \
         against the scooter reader.",
    ));

    // hop-on info.
    g.set_hopon_body1(s(
        "Lock and unlock the scooter with a custom combo on the brakes, horn, \
         blinker switch, and seatbox button.",
    ));
    g.set_hopon_body2(s(
        "Tap Start, then press your sequence. It saves 5 seconds after the \
         last press. Press nothing to back out.",
    ));

    // Overlay states.
    g.set_learn_seconds(3);
    g.set_learn_tokens(0);
    g.set_bt_pin(s("123456"));
    // `vehicleStore.blinkOpacity` at the captured blink phase, pre-scaled by
    // the `* 0.8` the overlay applies. The reference `ref/blinker.png` caught
    // the blink clock at its floor: fitting the arrow's compositing
    // (`alpha = P/S` on the pixels the black dial sits behind) gives the
    // reference an arrow alpha of 0.105, i.e. the overlay's 0.12 minimum, so
    // the seeded phase is 0 — the same calibration the earlier 0.2 was, against
    // that frame.
    g.set_blink_opacity(0.0);

    seed_debug_overlay(&g);
}

/// The developer HUD in the parked preset. A `label` is drawn grey and a
/// `value` bold in `value-color`; GPS lines carry their whole text in `value`
/// so they render in white.
fn seed_debug_overlay(g: &S4) {
    use slint::Color;
    let white = Color::from_rgb_u8(0xff, 0xff, 0xff);
    let grey = Color::from_rgb_u8(0x9e, 0x9e, 0x9e);
    let green = Color::from_rgb_u8(0x4c, 0xaf, 0x50);

    // Slint neither measures nor paints a trailing space in a `Text`, so
    // `"THR: "` would lose the gap in front of its value. A non-breaking space
    // survives layout and renders with the gap preserved.
    let keep_gap = |label: &str| match label.strip_suffix(' ') {
        Some(head) => format!("{head}\u{a0}"),
        None => label.to_string(),
    };
    let lv = |label: &str, value: &str| DbgLine {
        label: s(&keep_gap(label)),
        value: s(value),
        value_color: white,
        small: false,
    };
    let lvc = |label: &str, value: &str, c: Color| DbgLine {
        label: s(&keep_gap(label)),
        value: s(value),
        value_color: c,
        small: false,
    };

    g.set_dbg_state(s("parked"));

    g.set_dbg_blink(model(vec![lv("BLINK: ", "off/off"), lv("BRAKE: ", "off")]));

    g.set_dbg_gps(model(vec![
        lv("", "GPS: fix-established  FIX: —  MODE: —"),
        lv("", "LAT: 52.52001  LON: 13.40495"),
        lv("", "ALT: 0.0m  CRS: 0°  SPD: 0.0 km/h"),
        lv("", "SATS: 0/0  SNR: 0.0 dB"),
        lv("", "HDOP: 0.0  VDOP: 0.0  PDOP: 0.0"),
        lv("", "EPH: 0.0m  EPT: 0.000s  EPS: 0.0"),
        lv("", "TTFF: 0.0s (—)"),
        DbgLine { label: s("TS:\u{a0}"), value: s("2026-10-14T00:12:19Z"), value_color: white, small: true },
        DbgLine { label: s("UPD:\u{a0}"), value: s("2026-10-14T00:12:19Z"), value_color: white, small: true },
        lv("", "flags: valid:Y recent:Y act:N conn:N"),
    ]));

    g.set_dbg_modem(model(vec![
        lv("MODEM: ", "connected"),
        lv("CLOUD: ", "connected"),
        lv("SIGNAL: ", "75%"),
        lv("TECH: ", "LTE"),
    ]));

    g.set_dbg_switch(model(vec![
        lv("KICK: ", "down"),
        lv("SEAT: ", "closed"),
        lv("HBAR: ", "unlocked/unlocked"),
        lv("POS: ", "off-place"),
    ]));

    g.set_dbg_dash(model(vec![
        lv("BRI: ", "20.0 lx"),
        lv("BLT: ", "N/A"),
        lv("THM: ", "dark"),
    ]));

    g.set_dbg_engine(model(vec![
        lv("THR: ", "off"),
        lv("RPM: ", "0"),
        lv("SPD: ", "ECU —  CORR —  FILT 0 km/h"),
        lv("PWR: ", "0 W"),
        lv("EBS: ", "on  0.0 V / 0.0 A"),
        lv("REGEN: ", "yes (none)  0.0 A"),
    ]));

    g.set_dbg_motor(model(vec![
        lv("MOTOR V: ", "48.0 V"),
        lv("MOTOR I: ", "0.0 A"),
        lv("TEMP: ", "25.0°C"),
    ]));

    g.set_dbg_b0(model(vec![
        lvc("B0: ", "80% 48.5V 0.0A", green),
        lv("", "active - 94 cyc - fw 2.28"),
        lvc("", "T1:25 T2:25 T3:26 T4:26°C", grey),
    ]));
    g.set_dbg_b1(model(vec![
        lvc("B1: ", "75% 48.5V 0.0A", green),
        lv("", "idle - 94 cyc - fw 2.28"),
        lvc("", "T1:24 T2:24 T3:25 T4:25°C", grey),
    ]));
    g.set_dbg_cb(model(vec![
        lv("", "CBB 95% 0.00V 0.00mA"),
        lvc("", "Unknown / SoH 94% / 23°C", grey),
    ]));
    g.set_dbg_aux(model(vec![
        lv("", "AUX 100% 12.5V"),
        lvc("", "float-charge", grey),
    ]));
}
