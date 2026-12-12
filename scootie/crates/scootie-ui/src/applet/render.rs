//! Screen-gated and diffed Slint UI-thread snapshot application.

use std::rc::Rc;

use slint::{ComponentHandle, ModelRc, VecModel};

use crate::routing::{format_distance_m, format_duration_s};
use crate::viewmodel::Blinker;
use crate::Screen;

use super::snapshot::{
    AboutCache, DesignCache, KeycardCache, MapHudCache, MenuCache, ShortcutCache, TopBarCache,
    UiCache, UiSnapshot, VersionCache,
};
use super::system_info::refresh_system_info;
use super::{
    eta_hhmm, About, AddressItem, AutoLock, Cluster, Dashboard, DesignState, Hibernation,
    Maintenance, Map, Menu, MenuItem, MessageOverlay, SecondaryScreens, ShortcutAction,
    ShortcutMenu, Theme, VersionInfo, VersionRow,
};

fn uses_design_state(screen: Screen) -> bool {
    matches!(
        screen,
        Screen::Cluster
            | Screen::Menu
            | Screen::Map
            | Screen::Lock
            | Screen::Version
            | Screen::Hibernation
            | Screen::AutoLock
            | Screen::HopOnLearn
            | Screen::BluetoothPin
    )
}

fn uses_topbar(screen: Screen) -> bool {
    matches!(
        screen,
        Screen::AddressSelection | Screen::KeycardEnroll | Screen::HopOnInfo
    )
}

fn uses_map_hud(snap: &UiSnapshot) -> bool {
    snap.screen == Screen::Map
        || (snap.screen == Screen::Menu && snap.menu_background == Screen::Map)
}

fn compute_modem_state(c: &crate::viewmodel::Cluster) -> i32 {
    if c.connectivity.internet_status.as_deref() == Some("connected") {
        2 + (c.connectivity.signal_quality.unwrap_or(0).clamp(0, 100) * 4 / 100) as i32
    } else if c.connectivity.modem_power_state.as_deref() == Some("off") {
        0
    } else {
        1
    }
}

/// Apply one coalesced `UiSnapshot` on the Slint UI thread, skipping inactive
/// screens and unchanged fields so idle or partial updates perform minimal
/// formatting and Slint setter calls.
///
/// Returns `true` if any state differed from the previous snapshot.
pub(super) fn apply_snapshot(ui: &Dashboard, snap: &UiSnapshot, cache: &mut UiCache) -> bool {
    if cache.last_snapshot.as_ref() == Some(snap) {
        return false;
    }

    // Invalidate SystemInfo disk-backed signature whenever leaving SystemInfo so
    // reopening it picks up newly installed map/routing packs.
    if cache.screen == Some(Screen::SystemInfo) && snap.screen != Screen::SystemInfo {
        cache.sysinfo_signature = None;
    }

    if cache.theme_dark != Some(snap.theme_dark) {
        cache.theme_dark = Some(snap.theme_dark);
        ui.global::<Theme>().set_dark(snap.theme_dark);
    }

    let modem_state = compute_modem_state(&snap.cluster);

    if uses_design_state(snap.screen) {
        refresh_design(ui, snap, modem_state, &mut cache.design);
    }

    if uses_topbar(snap.screen) {
        refresh_topbar(ui, snap, modem_state, &mut cache.topbar);
    }

    if uses_map_hud(snap) {
        refresh_map_hud(ui, snap, &mut cache.map_hud);
    }

    if snap.screen == Screen::Menu {
        refresh_menu(ui, snap, &mut cache.menu);
    }

    if snap.shortcut_visible {
        refresh_shortcut_menu(ui, snap, &mut cache.shortcut);
    }

    if cache.notice.as_ref() != Some(&snap.notice) {
        cache.notice = Some(snap.notice.clone());
        match &snap.notice {
            Some(n) => {
                ui.set_notification_title(n.title.as_str().into());
                ui.set_notification_body(n.body.as_str().into());
                ui.set_notification_priority(n.priority);
                ui.set_notification_kind(n.kind.into());
                ui.set_notification_visible(true);
            }
            None => ui.set_notification_visible(false),
        }
    }

    if cache.message_overlay.as_ref() != Some(&snap.message_overlay) {
        cache.message_overlay = Some(snap.message_overlay.clone());
        let mo = ui.global::<MessageOverlay>();
        match &snap.message_overlay {
            Some(ov) => {
                let glyph = match ov.icon.to_ascii_lowercase().as_str() {
                    "map" => "\u{e55b}",
                    "sync" | "refresh" | "download" => "\u{e863}",
                    "check" | "ok" | "success" => "\u{f0be}",
                    "warning" | "warn" => "\u{f083}",
                    "info" => "\u{e88e}",
                    "lock" => "\u{e899}",
                    "power" => "\u{f8c7}",
                    "" => {
                        if ov.busy {
                            "\u{e863}"
                        } else {
                            "\u{e88e}"
                        }
                    }
                    _ => ov.icon.as_str(),
                };
                mo.set_title(ov.title.as_str().into());
                mo.set_body(ov.body.as_str().into());
                mo.set_caption(ov.caption.as_str().into());
                mo.set_busy(ov.busy);
                mo.set_icon(glyph.into());
                mo.set_visible(true);
            }
            None => mo.set_visible(false),
        }
    }

    match snap.screen {
        Screen::Maintenance => {
            if cache.maintenance.as_deref() != Some(snap.maintenance_label.as_str()) {
                cache.maintenance = Some(snap.maintenance_label.clone());
                ui.global::<Maintenance>()
                    .set_state_raw(snap.maintenance_label.as_str().into());
            }
        }
        Screen::Version => refresh_version(ui, snap, &mut cache.version),
        Screen::Hibernation => {
            let next = (
                snap.hibernation_mode,
                snap.hibernation_both_brakes,
                snap.hibernation_countdown_active,
                snap.hibernation_countdown,
            );
            if cache.hibernation != Some(next) {
                let prev = cache.hibernation;
                cache.hibernation = Some(next);
                let hib = ui.global::<Hibernation>();
                if prev.is_none_or(|p| p.0 != next.0) {
                    hib.set_mode(next.0);
                }
                if prev.is_none_or(|p| p.1 != next.1) {
                    hib.set_both_brakes_held(next.1);
                }
                if prev.is_none_or(|p| p.2 != next.2) {
                    hib.set_countdown_active(next.2);
                }
                if prev.is_none_or(|p| p.3 != next.3) {
                    hib.set_countdown(next.3);
                }
            }
        }
        Screen::AutoLock => {
            if cache.auto_lock != Some(snap.auto_lock_remaining) {
                cache.auto_lock = Some(snap.auto_lock_remaining);
                ui.global::<AutoLock>()
                    .set_remaining(snap.auto_lock_remaining);
            }
        }
        Screen::About => refresh_about(ui, snap, &mut cache.about),
        Screen::SystemInfo => refresh_system_info(ui, snap, cache),
        Screen::Faults => refresh_faults(ui, snap, &mut cache.faults),
        Screen::BluetoothPin => {
            let pin = snap.cluster.connectivity.ble_pin.as_deref().unwrap_or("");
            if cache.bt_pin.as_deref() != Some(pin) {
                cache.bt_pin = Some(pin.to_string());
                ui.global::<SecondaryScreens>().set_bt_pin(pin.into());
            }
        }
        Screen::KeycardEnroll => refresh_keycard(ui, snap, &mut cache.keycard),
        Screen::HopOnInfo => refresh_hopon_info(ui, snap, &mut cache.hopon_info),
        Screen::HopOnLearn => {
            let next = (snap.hopon_learn_tokens, snap.hopon_learn_seconds);
            if cache.hopon_learn != Some(next) {
                let prev = cache.hopon_learn;
                cache.hopon_learn = Some(next);
                let sec = ui.global::<SecondaryScreens>();
                if prev.is_none_or(|p| p.0 != next.0) {
                    sec.set_learn_tokens(next.0);
                }
                if prev.is_none_or(|p| p.1 != next.1) {
                    sec.set_learn_seconds(next.1);
                }
            }
        }
        Screen::AddressSelection => refresh_address(ui, snap, cache),
        Screen::Cluster
        | Screen::Menu
        | Screen::Lock
        | Screen::Shutdown
        | Screen::Map
        | Screen::Onboarding => {}
    }

    // Flip `screen` and `shortcut-visible` AFTER active-screen globals are
    // updated so `if`-mounted screens render fresh data on their first frame.
    if cache.screen != Some(snap.screen) {
        cache.screen = Some(snap.screen);
        ui.set_screen(snap.screen.index());
    }
    if cache.shortcut_visible != Some(snap.shortcut_visible) {
        cache.shortcut_visible = Some(snap.shortcut_visible);
        ui.set_shortcut_visible(snap.shortcut_visible);
    }

    cache.last_snapshot = Some(snap.clone());
    true
}

fn refresh_topbar(
    ui: &Dashboard,
    snap: &UiSnapshot,
    modem_state: i32,
    slot: &mut Option<TopBarCache>,
) {
    let c = &snap.cluster;
    let next = TopBarCache {
        battery0: c.packs[0].charge_pct,
        battery1: c.packs[1].charge_pct,
        cb_visible: c.low_voltage.cb_present,
        cb_pct: c.low_voltage.cb_charge_pct.unwrap_or(0),
        aux_visible: c.low_voltage.aux_present && c.low_voltage.aux_charge_pct.is_some(),
        aux_pct: c.low_voltage.aux_charge_pct.unwrap_or(0),
        clock_hhmm: snap.clock_hhmm.clone(),
        temp_rounded: c.vehicle.temp_c.map(|t| t.round() as i64),
        modem_visible: c.connectivity.internet_status.is_some(),
        modem_state,
        access_tech: c.connectivity.access_tech.clone().unwrap_or_default(),
    };
    if slot.as_ref() == Some(&next) {
        return;
    }
    let prev = slot.as_ref();
    let g = ui.global::<Cluster>();

    if prev.is_none_or(|p| p.battery0 != next.battery0) {
        match next.battery0 {
            Some(pct) => {
                g.set_battery0_present(true);
                g.set_battery0_pct(pct as i32);
            }
            None => g.set_battery0_present(false),
        }
    }
    if prev.is_none_or(|p| p.battery1 != next.battery1) {
        match next.battery1 {
            Some(pct) => {
                g.set_battery1_present(true);
                g.set_battery1_pct(pct as i32);
            }
            None => g.set_battery1_present(false),
        }
    }
    if prev.is_none_or(|p| p.cb_visible != next.cb_visible) {
        g.set_cb_visible(next.cb_visible);
    }
    if prev.is_none_or(|p| p.cb_pct != next.cb_pct) {
        g.set_cb_pct(next.cb_pct as i32);
    }
    if prev.is_none_or(|p| p.aux_visible != next.aux_visible) {
        g.set_aux_visible(next.aux_visible);
    }
    if prev.is_none_or(|p| p.aux_pct != next.aux_pct) {
        g.set_aux_pct(next.aux_pct as i32);
    }
    if prev.is_none_or(|p| p.clock_hhmm != next.clock_hhmm) {
        g.set_clock_text(next.clock_hhmm.as_str().into());
    }
    if prev.is_none_or(|p| p.temp_rounded != next.temp_rounded) {
        g.set_temp_visible(next.temp_rounded.is_some());
        g.set_temp_text(
            next.temp_rounded
                .map(|t| t.to_string())
                .unwrap_or_default()
                .into(),
        );
    }
    if prev.is_none_or(|p| p.modem_visible != next.modem_visible) {
        g.set_modem_visible(next.modem_visible);
    }
    if prev.is_none_or(|p| p.modem_state != next.modem_state) {
        g.set_modem_state(next.modem_state);
    }
    if prev.is_none_or(|p| p.access_tech != next.access_tech) {
        g.set_access_tech(next.access_tech.as_str().into());
    }

    *slot = Some(next);
}

fn refresh_map_hud(ui: &Dashboard, snap: &UiSnapshot, slot: &mut Option<MapHudCache>) {
    let next = MapHudCache {
        gps_recent_fix: snap.gps_recent_fix,
        marker_circle_px: snap.marker_circle_px,
        sonar_phase: snap.sonar_phase,
        route_overview: snap.route_overview,
        clock_hhmm: snap.clock_hhmm.clone(),
        nav: snap.nav.clone(),
        #[cfg(feature = "desktop")]
        sim_nav: snap.cluster.nav.simulator.clone(),
    };
    if slot.as_ref() == Some(&next) {
        return;
    }
    let prev = slot.as_ref();
    let map = ui.global::<Map>();

    if prev.is_none_or(|p| p.gps_recent_fix != next.gps_recent_fix) {
        map.set_has_recent_fix(next.gps_recent_fix);
    }
    if prev.is_none_or(|p| p.marker_circle_px != next.marker_circle_px) {
        map.set_eph_circle(next.marker_circle_px);
    }
    if prev.is_none_or(|p| p.sonar_phase != next.sonar_phase) {
        map.set_sonar_phase(next.sonar_phase);
    }
    if prev.is_none_or(|p| p.route_overview != next.route_overview) {
        map.set_route_overview(next.route_overview);
    }

    let nav_changed = prev.is_none_or(|p| {
        #[cfg(feature = "desktop")]
        let sim_diff = p.sim_nav != next.sim_nav;
        #[cfg(not(feature = "desktop"))]
        let sim_diff = false;
        sim_diff || p.nav != next.nav || (next.nav.active && p.clock_hhmm != next.clock_hhmm)
    });
    if nav_changed {
        refresh_navigation_hud(&map, snap);
    }

    *slot = Some(next);
}

fn refresh_menu(ui: &Dashboard, snap: &UiSnapshot, slot: &mut Option<MenuCache>) {
    let prev = slot.as_ref();
    let m = ui.global::<Menu>();

    if prev.is_none_or(|p| p.background != snap.menu_background) {
        m.set_background_screen(snap.menu_background.index());
    }
    if prev.is_none_or(|p| p.title != snap.menu_title) {
        m.set_title(snap.menu_title.as_str().into());
    }
    if prev.is_none_or(|p| p.selected != snap.menu_selected) {
        m.set_selected(snap.menu_selected);
    }
    if prev.is_none_or(|p| p.parent_title != snap.menu_parent_title) {
        m.set_parent_title(snap.menu_parent_title.as_str().into());
    }
    if prev.is_none_or(|p| p.items != snap.menu_items) {
        m.set_items(ModelRc::from(Rc::new(VecModel::from(
            snap.menu_items
                .iter()
                .map(|it| MenuItem {
                    id: it.id.as_str().into(),
                    title: it.title.as_str().into(),
                    subtitle: it.subtitle.as_str().into(),
                    kind: it.kind.as_str().into(),
                    value_label: it.value_label.as_str().into(),
                    leading_icon: it.leading_icon.as_str().into(),
                    caution: it.caution,
                })
                .collect::<Vec<_>>(),
        ))));
    }

    *slot = Some(MenuCache {
        background: snap.menu_background,
        title: snap.menu_title.clone(),
        selected: snap.menu_selected,
        parent_title: snap.menu_parent_title.clone(),
        items: snap.menu_items.clone(),
    });
}

fn refresh_shortcut_menu(ui: &Dashboard, snap: &UiSnapshot, slot: &mut Option<ShortcutCache>) {
    let prev = slot.as_ref();
    let sm = ui.global::<ShortcutMenu>();
    if prev.is_none_or(|p| p.actions != snap.shortcut_actions) {
        sm.set_actions(ModelRc::from(Rc::new(VecModel::from(
            snap.shortcut_actions
                .iter()
                .map(|a| ShortcutAction {
                    kind: a.kind.as_str().into(),
                    label: a.label.as_str().into(),
                    icon: a.icon.as_str().into(),
                })
                .collect::<Vec<_>>(),
        ))));
    }
    if prev.is_none_or(|p| p.selected != snap.shortcut_selected) {
        sm.set_selected(snap.shortcut_selected);
    }
    *slot = Some(ShortcutCache {
        selected: snap.shortcut_selected,
        actions: snap.shortcut_actions.clone(),
    });
}

fn refresh_version(ui: &Dashboard, snap: &UiSnapshot, slot: &mut Option<VersionCache>) {
    let c = &snap.cluster;
    let next = VersionCache {
        mdb: c.firmware.mdb.clone(),
        dbc: c.firmware.dbc.clone(),
        nrf: c.firmware.nrf.clone(),
        ecu: c
            .firmware
            .ecu_fw
            .clone()
            .or_else(|| c.firmware.ecu_app.clone()),
        aux_mv: c.low_voltage.aux_voltage_mv.unwrap_or(0) as i32,
        aux_charge: c.low_voltage.aux_charge_pct.unwrap_or(0) as i32,
        cb_charge: c.low_voltage.cb_charge_pct.unwrap_or(0) as i32,
        serial: c.firmware.serial_number.clone(),
        dark: snap.theme_dark,
    };
    if slot.as_ref() == Some(&next) {
        return;
    }
    let prev = slot.as_ref();
    let vi = ui.global::<VersionInfo>();

    if prev.is_none_or(|p| p.mdb != next.mdb) {
        vi.set_mdb(next.mdb.as_deref().unwrap_or("—").into());
    }
    if prev.is_none_or(|p| p.dbc != next.dbc) {
        vi.set_dbc(next.dbc.as_deref().unwrap_or("—").into());
    }
    if prev.is_none_or(|p| p.nrf != next.nrf) {
        vi.set_nrf(next.nrf.as_deref().unwrap_or("—").into());
    }
    if prev.is_none_or(|p| p.ecu != next.ecu) {
        vi.set_ecu(next.ecu.as_deref().unwrap_or("—").into());
    }
    if prev.is_none_or(|p| p.aux_mv != next.aux_mv) {
        vi.set_aux_mv(next.aux_mv);
    }
    if prev.is_none_or(|p| p.aux_charge != next.aux_charge) {
        vi.set_aux_charge(next.aux_charge);
    }
    if prev.is_none_or(|p| p.cb_charge != next.cb_charge) {
        vi.set_cb_charge(next.cb_charge);
    }
    if prev.is_none_or(|p| p.serial != next.serial) {
        vi.set_serial_visible(next.serial.is_some());
        vi.set_serial(next.serial.as_deref().unwrap_or("").into());
    }
    if prev.is_none_or(|p| p.dark != next.dark) {
        vi.set_dark(next.dark);
    }

    *slot = Some(next);
}

fn refresh_about(ui: &Dashboard, snap: &UiSnapshot, slot: &mut Option<AboutCache>) {
    let c = &snap.cluster;
    let versions = vec![
        (
            "MDB:".to_string(),
            c.firmware.mdb.clone().unwrap_or_else(|| "—".into()),
        ),
        (
            "DBC:".to_string(),
            c.firmware.dbc.clone().unwrap_or_else(|| "—".into()),
        ),
        (
            "nRF:".to_string(),
            c.firmware.nrf.clone().unwrap_or_else(|| "—".into()),
        ),
        (
            "ECU:".to_string(),
            c.firmware
                .ecu_fw
                .clone()
                .or_else(|| c.firmware.ecu_app.clone())
                .unwrap_or_else(|| "—".into()),
        ),
    ];
    let prev = slot.as_ref();
    let about = ui.global::<About>();
    if prev.is_none_or(|p| p.scroll_px != snap.about_scroll_px) {
        about.set_scroll_offset(snap.about_scroll_px as f32);
    }
    if prev.is_none_or(|p| p.versions != versions) {
        about.set_version_rows(ModelRc::from(Rc::new(VecModel::from(
            versions
                .iter()
                .map(|(label, value)| VersionRow {
                    label: label.as_str().into(),
                    value: value.as_str().into(),
                })
                .collect::<Vec<_>>(),
        ))));
    }
    *slot = Some(AboutCache {
        scroll_px: snap.about_scroll_px,
        versions,
    });
}

fn refresh_faults(ui: &Dashboard, snap: &UiSnapshot, slot: &mut Option<Vec<String>>) {
    let fault_entries = snap.cluster.active_fault_entries();
    if slot.as_ref() == Some(&fault_entries) {
        return;
    }
    let first = slot.is_none();
    let sec = ui.global::<SecondaryScreens>();
    sec.set_faults_count_text(format!("{} active", fault_entries.len()).into());
    if first {
        sec.set_faults_empty_text("No active faults".into());
    }
    sec.set_faults_items(ModelRc::from(Rc::new(VecModel::from(
        fault_entries
            .iter()
            .map(|s| slint::SharedString::from(s.as_str()))
            .collect::<Vec<_>>(),
    ))));
    *slot = Some(fault_entries);
}

fn refresh_keycard(ui: &Dashboard, snap: &UiSnapshot, slot: &mut Option<KeycardCache>) {
    let c = &snap.cluster;
    let next = KeycardCache {
        enrolling: snap.keycard_enrolling,
        enrolled_count: snap.keycard_enrolled_count,
        command_error: c.keycard.command_error.clone(),
        command_result: c.keycard.command_result.clone(),
    };
    if slot.as_ref() == Some(&next) {
        return;
    }
    let prev = slot.as_ref();
    let sec = ui.global::<SecondaryScreens>();
    if prev.is_none_or(|p| p.enrolling != next.enrolling) {
        sec.set_kc_title(
            if next.enrolling {
                "Tap card or phone now"
            } else {
                "Add unlock card or phone"
            }
            .into(),
        );
        sec.set_kc_action(if next.enrolling { "Stop" } else { "Start" }.into());
    }
    let kc_status = if next.enrolling {
        "Enrollment active. Hold your NFC card or phone against the dashboard reader.".to_string()
    } else if let Some(ref err) = next.command_error {
        format!("Last error: {err}")
    } else if let Some(ref res) = next.command_result {
        format!("{} enrolled. Last status: {res}", next.enrolled_count)
    } else {
        format!(
            "{} card(s)/phone(s) enrolled. Press Start to enroll a new unlock credential.",
            next.enrolled_count
        )
    };
    sec.set_kc_body(kc_status.into());
    *slot = Some(next);
}

fn refresh_hopon_info(ui: &Dashboard, snap: &UiSnapshot, slot: &mut Option<bool>) {
    if *slot == Some(snap.hopon_has_combo) {
        return;
    }
    let first = slot.is_none();
    let sec = ui.global::<SecondaryScreens>();
    if first {
        sec.set_hopon_title("Hop On / Hop Off".into());
        sec.set_hopon_body1(
            "Lock your scooter briefly using a secret handlebar brake sequence — no keycard needed to hop back on.".into(),
        );
    }
    sec.set_hopon_body2(
        if snap.hopon_has_combo {
            "A combo is configured. Press Start to record a new sequence."
        } else {
            "No combo configured yet. Press Start to record your unlock sequence."
        }
        .into(),
    );
    *slot = Some(snap.hopon_has_combo);
}

fn refresh_address(ui: &Dashboard, snap: &UiSnapshot, cache: &mut UiCache) {
    let addr = &snap.address;
    if cache.address.as_ref() == Some(addr) {
        return;
    }
    let prev = cache.address.as_ref();
    let sec = ui.global::<SecondaryScreens>();

    if prev.is_none_or(|p| p.mode != addr.mode) {
        sec.set_addr_mode(addr.mode.into());
    }
    if prev.is_none_or(|p| p.eyebrow != addr.eyebrow) {
        sec.set_addr_eyebrow(addr.eyebrow.as_str().into());
    }
    if prev.is_none_or(|p| p.title != addr.title) {
        sec.set_addr_title(addr.title.as_str().into());
    }
    if prev.is_none_or(|p| p.prefix != addr.prefix) {
        sec.set_addr_prefix(addr.prefix.as_str().into());
    }
    if prev.is_none_or(|p| p.match_hint != addr.match_hint) {
        sec.set_addr_match_hint(addr.match_hint.as_str().into());
    }
    if prev.is_none_or(|p| p.char_index != addr.char_index) {
        sec.set_addr_char_index(addr.char_index as i32);
    }
    if prev.is_none_or(|p| p.list_index != addr.list_index) {
        sec.set_addr_list_index(addr.list_index as i32);
    }
    if prev.is_none_or(|p| p.confirm_primary != addr.confirm_primary) {
        sec.set_addr_confirm_primary(addr.confirm_primary.as_str().into());
    }
    if prev.is_none_or(|p| p.confirm_secondary != addr.confirm_secondary) {
        sec.set_addr_confirm_secondary(addr.confirm_secondary.as_str().into());
    }
    if prev.is_none_or(|p| p.confirm_distance != addr.confirm_distance) {
        sec.set_addr_confirm_distance(addr.confirm_distance.as_str().into());
    }
    if prev.is_none_or(|p| p.error != addr.error) {
        sec.set_addr_error(addr.error.as_str().into());
    }
    if cache.addr_chars != addr.chars {
        cache.addr_chars = addr.chars.clone();
        sec.set_addr_chars(ModelRc::from(Rc::new(VecModel::from(
            addr.chars
                .iter()
                .map(|s| slint::SharedString::from(s.as_str()))
                .collect::<Vec<_>>(),
        ))));
    }
    if cache.addr_items != addr.items {
        cache.addr_items = addr.items.clone();
        sec.set_addr_items(ModelRc::from(Rc::new(VecModel::from(
            addr.items
                .iter()
                .map(|it| AddressItem {
                    label: it.label.as_str().into(),
                    subtitle: it.subtitle.as_str().into(),
                })
                .collect::<Vec<_>>(),
        ))));
    }
    cache.address = Some(addr.clone());
}

fn refresh_navigation_hud(map: &Map<'_>, snap: &UiSnapshot) {
    #[cfg(feature = "desktop")]
    if snap.cluster.nav.simulator.route.is_some() {
        let nav = &snap.cluster.nav.simulator;
        map.set_navigating(true);
        map.set_nav_maneuver(nav.maneuver.as_str().into());
        map.set_nav_distance(if nav.arrived {
            "Arrived".into()
        } else {
            format_distance_m(nav.maneuver_m).into()
        });
        map.set_nav_instruction(if nav.next_street.is_empty() {
            nav.instruction.as_str().into()
        } else {
            nav.next_street.as_str().into()
        });
        map.set_nav_dest_distance(format_distance_m(nav.remaining_m).into());
        map.set_nav_dest_time("".into());
        map.set_nav_dest_eta("".into());
        return;
    }

    let nav = &snap.nav;
    map.set_navigating(nav.active);
    if !nav.active {
        map.set_nav_maneuver("straight".into());
        map.set_nav_distance("".into());
        map.set_nav_instruction("".into());
        map.set_nav_dest_distance("".into());
        map.set_nav_dest_time("".into());
        map.set_nav_dest_eta("".into());
        return;
    }

    map.set_nav_maneuver(nav.maneuver.as_str().into());
    map.set_nav_distance(if nav.arrived {
        "Arrived".into()
    } else if nav.route_geojson.is_some() || nav.routing_unavailable {
        format_distance_m(nav.maneuver_m).into()
    } else {
        "…".into()
    });
    map.set_nav_instruction(nav.instruction.as_str().into());
    map.set_nav_dest_distance(if nav.remaining_m > 0 || nav.arrived {
        format_distance_m(nav.remaining_m).into()
    } else {
        "".into()
    });
    map.set_nav_dest_time(format_duration_s(nav.remaining_s).into());
    map.set_nav_dest_eta(eta_hhmm(nav.remaining_s).into());
}

fn refresh_design(
    ui: &Dashboard,
    snap: &UiSnapshot,
    modem_state: i32,
    slot: &mut Option<DesignCache>,
) {
    let c = &snap.cluster;
    let parked = c.parked() && c.drive.speed_kmh <= 0;
    let battery_primary = c.packs[0].charge_pct.or(c.packs[1].charge_pct);
    let battery_dual = c.dual_battery();
    let battery_secondary = if battery_dual {
        c.packs[1].charge_pct
    } else {
        None
    };
    let effective_road_name = c
        .nav
        .road_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .or(snap.nav.current_road_name.as_deref())
        .unwrap_or("");
    let effective_speed_limit = c
        .nav
        .speed_limit
        .as_deref()
        .filter(|s| s.parse::<u32>().is_ok_and(|n| n > 0))
        .or_else(|| {
            snap.nav
                .current_speed_limit
                .as_deref()
                .filter(|s| s.parse::<u32>().is_ok_and(|n| n > 0))
        })
        .unwrap_or("");
    let effective_road_layout = if snap.road_display == "street" && effective_road_name.is_empty() {
        "limit"
    } else {
        snap.road_display.as_str()
    };

    let next = DesignCache {
        parked,
        speed_kmh: c.drive.speed_kmh.max(0),
        energy_pct: c.energy_pct(),
        power_w: c.drive.power_w,
        reku_active: c.regenerating(),
        reku_pct: c.regen_frac() * 100.0,
        overspeed: c.overspeed(),
        blinker: c.vehicle.blinker,
        battery_primary,
        battery_secondary,
        battery_dual,
        charging: c.charging(),
        clock_hhmm: snap.clock_hhmm.clone(),
        temp_rounded: c.vehicle.temp_c.map(|t| t.round() as i64),
        cold: c.vehicle.temp_c.is_some_and(|t| t <= 3.0),
        aux_visible: c.low_voltage.aux_voltage_mv.is_some_and(|mv| mv < 11700),
        cbb_visible: c.low_voltage.cb_present
            && c.low_voltage.cb_charge_pct.is_some_and(|p| p < 50),
        fault_visible: c.engine_fault() || c.has_battery_fault(),
        engine_visible: c.engine_fault(),
        hazard_visible: c.vehicle.blinker == Blinker::Both,
        turtle_visible: c.packs[0].low_soc,
        bluetooth_visible: c.connectivity.bluetooth_status.is_some(),
        bluetooth_connected: c.connectivity.bluetooth_status.as_deref() == Some("connected"),
        cloud_visible: c.connectivity.cloud_status.is_some(),
        cloud_connected: c.connectivity.cloud_status.as_deref() == Some("connected"),
        modem_visible: c.connectivity.internet_status.is_some(),
        modem_state,
        access_tech: c.connectivity.access_tech.clone().unwrap_or_default(),
        road_name: effective_road_name.to_string(),
        speed_limit: effective_speed_limit.to_string(),
        road_layout: effective_road_layout.to_string(),
        range_km: c.range_km(),
        trip_distance_m: c.drive.trip_distance_m,
        odometer_m: c.drive.odometer_m,
    };

    if slot.as_ref() == Some(&next) {
        return;
    }
    let prev = slot.as_ref();
    let d = ui.global::<DesignState>();

    if prev.is_none_or(|p| p.parked != next.parked || p.speed_kmh != next.speed_kmh) {
        d.set_speed_text(if next.parked {
            "P".into()
        } else {
            next.speed_kmh.to_string().into()
        });
    }
    if prev.is_none_or(|p| p.parked != next.parked) {
        d.set_speed_unit_visible(!next.parked);
    }
    if prev.is_none_or(|p| p.energy_pct != next.energy_pct) {
        d.set_energy_pct(next.energy_pct);
    }
    if prev.is_none_or(|p| p.power_w != next.power_w) {
        d.set_power_text(format!("{:.1} KW", (next.power_w as f64 / 1000.0).abs()).into());
        d.set_power_chevron(next.power_w != 0);
    }
    if prev.is_none_or(|p| p.reku_active != next.reku_active) {
        d.set_reku_active(next.reku_active);
    }
    if prev.is_none_or(|p| p.reku_pct != next.reku_pct) {
        d.set_reku_pct(next.reku_pct);
    }
    if prev.is_none_or(|p| p.overspeed != next.overspeed) {
        d.set_overspeed(next.overspeed);
    }
    if prev.is_none_or(|p| p.blinker != next.blinker) {
        d.set_indicator_mode(
            match next.blinker {
                Blinker::Off => "off",
                Blinker::Left => "left",
                Blinker::Right => "right",
                Blinker::Both => "hazard",
            }
            .into(),
        );
    }
    if prev.is_none_or(|p| p.battery_primary != next.battery_primary) {
        d.set_battery_present(next.battery_primary.is_some());
        d.set_battery_pct(next.battery_primary.unwrap_or(0) as f32);
        d.set_battery_big_text(
            next.battery_primary
                .map(|p| format!("{p}%"))
                .unwrap_or_else(|| "—".into())
                .into(),
        );
    }
    if prev.is_none_or(|p| p.battery_secondary != next.battery_secondary) {
        d.set_battery_small_text(
            next.battery_secondary
                .map(|p| format!("{p}%"))
                .unwrap_or_default()
                .into(),
        );
    }
    if prev.is_none_or(|p| p.battery_dual != next.battery_dual) {
        d.set_battery_dual(next.battery_dual);
    }
    if prev.is_none_or(|p| p.charging != next.charging) {
        d.set_charging(next.charging);
    }
    if prev.is_none_or(|p| p.clock_hhmm != next.clock_hhmm) {
        d.set_clock_text(next.clock_hhmm.as_str().into());
    }
    if prev.is_none_or(|p| p.temp_rounded != next.temp_rounded) {
        d.set_temperature_visible(next.temp_rounded.is_some());
        d.set_temperature_text(
            next.temp_rounded
                .map(|t| format!("{t}°"))
                .unwrap_or_default()
                .into(),
        );
    }
    if prev.is_none_or(|p| p.cold != next.cold) {
        d.set_cold(next.cold);
    }
    if prev.is_none_or(|p| p.aux_visible != next.aux_visible) {
        d.set_aux_visible(next.aux_visible);
    }
    if prev.is_none_or(|p| p.cbb_visible != next.cbb_visible) {
        d.set_cbb_visible(next.cbb_visible);
    }
    if prev.is_none_or(|p| p.fault_visible != next.fault_visible) {
        d.set_fault_visible(next.fault_visible);
    }
    if prev.is_none_or(|p| p.engine_visible != next.engine_visible) {
        d.set_engine_visible(next.engine_visible);
    }
    if prev.is_none_or(|p| p.hazard_visible != next.hazard_visible) {
        d.set_hazard_visible(next.hazard_visible);
    }
    if prev.is_none_or(|p| p.turtle_visible != next.turtle_visible) {
        d.set_turtle_visible(next.turtle_visible);
    }
    if prev.is_none_or(|p| p.bluetooth_visible != next.bluetooth_visible) {
        d.set_bluetooth_visible(next.bluetooth_visible);
    }
    if prev.is_none_or(|p| p.bluetooth_connected != next.bluetooth_connected) {
        d.set_bluetooth_connected(next.bluetooth_connected);
    }
    if prev.is_none_or(|p| p.cloud_visible != next.cloud_visible) {
        d.set_cloud_visible(next.cloud_visible);
    }
    if prev.is_none_or(|p| p.cloud_connected != next.cloud_connected) {
        d.set_cloud_connected(next.cloud_connected);
    }
    if prev.is_none_or(|p| p.modem_visible != next.modem_visible) {
        d.set_modem_visible(next.modem_visible);
    }
    if prev.is_none_or(|p| p.modem_state != next.modem_state) {
        d.set_modem_state(next.modem_state);
    }
    if prev.is_none_or(|p| p.access_tech != next.access_tech) {
        d.set_access_tech(next.access_tech.as_str().into());
    }
    if prev.is_none_or(|p| p.road_name != next.road_name) {
        d.set_road_name(next.road_name.as_str().into());
    }
    if prev.is_none_or(|p| p.speed_limit != next.speed_limit) {
        d.set_speed_limit(next.speed_limit.as_str().into());
    }
    if prev.is_none_or(|p| p.road_layout != next.road_layout) {
        d.set_road_layout(next.road_layout.as_str().into());
    }
    if prev.is_none_or(|p| p.range_km != next.range_km) {
        d.set_range_text(
            next.range_km
                .map(|km| format!("{km} KM"))
                .unwrap_or_else(|| "— KM".into())
                .into(),
        );
    }
    if prev.is_none_or(|p| p.trip_distance_m != next.trip_distance_m) {
        d.set_trip_text(
            next.trip_distance_m
                .map(|m| format!("{:.1}", m.max(0) as f64 / 1000.0))
                .unwrap_or_else(|| "—".into())
                .into(),
        );
    }
    if prev.is_none_or(|p| p.odometer_m != next.odometer_m) {
        d.set_total_text(format!("{} KM", crate::viewmodel::total_text(next.odometer_m)).into());
    }

    *slot = Some(next);
}
