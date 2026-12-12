//! Reference-state seeding for the offscreen capture harness.
//!
//! The read-only screens (About, System Info, the shortcut menu) render
//! bus-derived state in the live app. The capture harness seeds a deterministic
//! parked preset so offscreen captures are reproducible.
//!
//! Included by `src/bin/scootie-ui-capture.rs` with `#[path]`; it needs the Slint
//! types the bin generates with `slint::include_modules!()`, so it lives next to
//! the bins rather than in the library.

use std::rc::Rc;

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::{
    About, AutoLock, Dashboard, Hibernation, InfoRow, Maintenance, Menu, MenuItem, ShortcutAction,
    ShortcutMenu, SystemInfo, VersionInfo, VersionRow, S4,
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

/// `InfoRow.icon-code` for the `autorenew` Material Symbols glyph.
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

/// About: the firmware version rows.
pub fn seed_about(ui: &Dashboard) {
    let g = ui.global::<About>();
    g.set_version_rows(model(vec![
        VersionRow {
            label: s("MDB:"),
            value: s("1.14.0"),
        },
        VersionRow {
            label: s("DBC:"),
            value: s("1.14.0"),
        },
        VersionRow {
            label: s("nRF:"),
            value: s("v2.3.0-ls"),
        },
        VersionRow {
            label: s("ECU:"),
            value: s("2.1.0-sim"),
        },
    ]));
}

/// The shortcut menu's default actions for the parked state (view + theme).
pub fn seed_shortcut(ui: &Dashboard, selected: i32) {
    let g = ui.global::<ShortcutMenu>();
    g.set_actions(model(vec![
        // kind "view" in the cluster selects the map icon and switches to Map View.
        ShortcutAction {
            kind: s("view"),
            label: s("Map View"),
            icon: s(""),
        },
        // kind "theme" while dark offers switching to Light Theme.
        ShortcutAction {
            kind: s("theme"),
            label: s("Light Theme"),
            icon: s(""),
        },
    ]));
    g.set_selected(selected);
}

/// The menu root for the parked state: the hop-on action, then Navigation /
/// Settings / Info submenus and the three top-level actions.
pub fn seed_menu(ui: &Dashboard) {
    let g = ui.global::<Menu>();
    let mut menu = scootie_ui::Menu::new();
    menu.show(scootie_ui::Ctx {
        has_combo: true,
        parked: true,
        on_map: false,
        navigating: false,
    });
    g.set_title(s(menu.title()));
    g.set_items(model(
        menu.items()
            .iter()
            .map(|it| {
                let (title, subtitle, icon) = it.presentation();
                MenuItem {
                    id: s(it.id),
                    title: s(title),
                    subtitle: s(subtitle),
                    kind: s(it.kind),
                    value_label: s(if it.id == "hazard_lights" { "Off" } else { "" }),
                    leading_icon: s(icon),
                    caution: false,
                }
            })
            .collect(),
    ));
    g.set_selected(menu.selected() as i32);
    g.set_background_screen(1);
}

/// Version overlay in the parked state (the build versions match the About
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

/// Hibernation overlay in prompt mode (`waiting-hibernation`).
/// Both brakes were already held when the state changed, so the forced-hold
/// countdown never started — the reference shows no countdown line.
pub fn seed_hibernation(ui: &Dashboard) {
    let g = ui.global::<Hibernation>();
    g.set_mode(0);
    g.set_both_brakes_held(true);
    g.set_countdown_active(false);
    g.set_countdown(15);
}

/// Auto-lock countdown overlay: parked, 58 s left of the idle timer.
pub fn seed_autolock(ui: &Dashboard) {
    ui.global::<AutoLock>().set_remaining(58);
}

/// Maintenance screen in loading mode with the vehicle's raw state label.
pub fn seed_maintenance(ui: &Dashboard) {
    ui.global::<Maintenance>().set_state_raw(s("stand-by"));
}

/// Secondary screens and overlays (`screens4.slint`), seeded with the parked
/// preset copy and values for offscreen capture.
pub fn seed_s4(ui: &Dashboard) {
    let g = ui.global::<S4>();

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
}
