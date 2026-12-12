//! Slint UI-thread snapshot application and cluster/HUD bindings.

use std::cell::Cell;
use std::rc::Rc;

use slint::{ComponentHandle, ModelRc, VecModel};

use crate::routing::{format_distance_m, format_duration_s};
use crate::viewmodel::Blinker;
use crate::Screen;

use super::snapshot::{UiCache, UiSnapshot};
use super::system_info::refresh_system_info;
use super::{
    eta_hhmm, local_hhmm, About, AddressItem, AutoLock, Cluster, Dashboard, DesignState,
    Hibernation, Maintenance, Map, Menu, MenuItem, MessageOverlay, SecondaryScreens,
    ShortcutAction, ShortcutMenu, Theme, VersionInfo, VersionRow,
};

/// Apply one coalesced `UiSnapshot` on the Slint UI thread with zero redundant
/// `VecModel` allocations.
pub(super) fn apply_snapshot(
    ui: &Dashboard,
    snap: &UiSnapshot,
    cache: &mut UiCache,
    shown_shortcut: &Cell<bool>,
) {
    // Capture frosted backdrop only on shortcut rising edge.
    if snap.shortcut_visible && !shown_shortcut.get() {
        if let Some(image) = crate::backdrop::capture(ui.window(), crate::backdrop::SHORTCUT_SIGMA)
        {
            ui.global::<ShortcutMenu>().set_backdrop(image);
        }
    }
    shown_shortcut.set(snap.shortcut_visible);
    ui.set_screen(snap.screen.index());

    let c = &snap.cluster;
    let clock = local_hhmm();
    let modem_state = if c.connectivity.internet_status.as_deref() == Some("connected") {
        2 + (c.connectivity.signal_quality.unwrap_or(0).clamp(0, 100) * 4 / 100) as i32
    } else if c.connectivity.modem_power_state.as_deref() == Some("off") {
        0
    } else {
        1
    };

    refresh_design(ui, snap, &clock, modem_state);

    ui.global::<Theme>().set_dark(snap.theme_dark);

    // TopBar (`Cluster` global): populate every status field including clock & modem.
    let g = ui.global::<Cluster>();
    match c.packs[0].charge_pct {
        Some(pct) => {
            g.set_battery0_present(true);
            g.set_battery0_pct(pct as i32);
        }
        None => g.set_battery0_present(false),
    }
    match c.packs[1].charge_pct {
        Some(pct) => {
            g.set_battery1_present(true);
            g.set_battery1_pct(pct as i32);
        }
        None => g.set_battery1_present(false),
    }
    g.set_cb_visible(c.low_voltage.cb_present);
    g.set_cb_pct(c.low_voltage.cb_charge_pct.unwrap_or(0) as i32);
    g.set_aux_visible(c.low_voltage.aux_present && c.low_voltage.aux_charge_pct.is_some());
    g.set_aux_pct(c.low_voltage.aux_charge_pct.unwrap_or(0) as i32);
    g.set_clock_text(clock.as_str().into());
    g.set_temp_visible(c.vehicle.temp_c.is_some());
    g.set_temp_text(
        c.vehicle
            .temp_c
            .map(|t| format!("{}", t.round() as i64))
            .unwrap_or_default()
            .into(),
    );
    g.set_modem_visible(c.connectivity.internet_status.is_some());
    g.set_modem_state(modem_state);
    g.set_access_tech(
        c.connectivity
            .access_tech
            .clone()
            .unwrap_or_default()
            .into(),
    );

    // Map & Turn-by-Turn HUD (ALL builds — real Valhalla on DBC + simulator fallback on desktop).
    let map = ui.global::<Map>();
    map.set_has_recent_fix(snap.gps_recent_fix);
    map.set_eph_circle(snap.marker_circle_px);
    map.set_sonar_phase(snap.sonar_phase);
    map.set_route_overview(snap.route_overview);
    refresh_navigation_hud(&map, snap);

    // Menu tree: only rebuild VecModel when items actually changed.
    let m = ui.global::<Menu>();
    m.set_animate(true);
    m.set_background_screen(snap.menu_background.index());
    m.set_title(snap.menu_title.as_str().into());
    m.set_selected(snap.menu_selected);
    m.set_parent_title(snap.menu_parent_title.as_str().into());
    if cache.menu_items != snap.menu_items {
        cache.menu_items = snap.menu_items.clone();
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

    // Shortcut menu overlay: only rebuild VecModel when actions changed.
    ui.set_shortcut_visible(snap.shortcut_visible);
    let sm = ui.global::<ShortcutMenu>();
    if cache.shortcut_actions != snap.shortcut_actions {
        cache.shortcut_actions = snap.shortcut_actions.clone();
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
    sm.set_selected(snap.shortcut_selected);

    // Attention dock.
    match &snap.notice {
        Some(n) => {
            ui.set_notification_visible(true);
            ui.set_notification_title(n.title.as_str().into());
            ui.set_notification_body(n.body.as_str().into());
            ui.set_notification_priority(n.priority);
            ui.set_notification_kind(n.kind.into());
        }
        None => ui.set_notification_visible(false),
    }

    // State-driven overlays: Maintenance, VersionInfo, Hibernation, AutoLock, MessageOverlay.
    ui.global::<Maintenance>()
        .set_state_raw(snap.maintenance_label.as_str().into());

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
            mo.set_visible(true);
            mo.set_title(ov.title.as_str().into());
            mo.set_body(ov.body.as_str().into());
            mo.set_caption(ov.caption.as_str().into());
            mo.set_busy(ov.busy);
            mo.set_icon(glyph.into());
        }
        None => {
            mo.set_visible(false);
        }
    }

    let vi = ui.global::<VersionInfo>();
    vi.set_mdb(c.firmware.mdb.as_deref().unwrap_or("—").into());
    vi.set_dbc(c.firmware.dbc.as_deref().unwrap_or("—").into());
    vi.set_nrf(c.firmware.nrf.as_deref().unwrap_or("—").into());
    vi.set_ecu(
        c.firmware
            .ecu_fw
            .as_deref()
            .or(c.firmware.ecu_app.as_deref())
            .unwrap_or("—")
            .into(),
    );
    vi.set_aux_mv(c.low_voltage.aux_voltage_mv.unwrap_or(0) as i32);
    vi.set_aux_charge(c.low_voltage.aux_charge_pct.unwrap_or(0) as i32);
    vi.set_cb_charge(c.low_voltage.cb_charge_pct.unwrap_or(0) as i32);
    vi.set_serial_visible(c.firmware.serial_number.is_some());
    vi.set_serial(c.firmware.serial_number.as_deref().unwrap_or("").into());
    vi.set_dark(snap.theme_dark);

    let hib = ui.global::<Hibernation>();
    hib.set_mode(snap.hibernation_mode);
    hib.set_both_brakes_held(snap.hibernation_both_brakes);
    hib.set_countdown_active(snap.hibernation_countdown_active);
    hib.set_countdown(snap.hibernation_countdown);

    ui.global::<AutoLock>()
        .set_remaining(snap.auto_lock_remaining);

    // About screen (live version rows + smooth scroll offset).
    let about = ui.global::<About>();
    about.set_scroll_offset(snap.about_scroll_px as f32);
    let version_rows = vec![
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
    if cache.about_versions != version_rows {
        cache.about_versions = version_rows.clone();
        about.set_version_rows(ModelRc::from(Rc::new(VecModel::from(
            version_rows
                .into_iter()
                .map(|(label, value)| VersionRow {
                    label: label.into(),
                    value: value.into(),
                })
                .collect::<Vec<_>>(),
        ))));
    }

    // Secondary screens: Faults, Bluetooth PIN, KeycardEnroll, HopOnInfo, HopOnLearn.
    let sec = ui.global::<SecondaryScreens>();
    let fault_entries = c.active_fault_entries();
    sec.set_faults_count_text(format!("{} active", fault_entries.len()).into());
    sec.set_faults_empty_text("No active faults".into());
    if cache.fault_items != fault_entries {
        cache.fault_items = fault_entries.clone();
        sec.set_faults_items(ModelRc::from(Rc::new(VecModel::from(
            fault_entries
                .into_iter()
                .map(slint::SharedString::from)
                .collect::<Vec<_>>(),
        ))));
    }

    sec.set_bt_pin(c.connectivity.ble_pin.as_deref().unwrap_or("").into());

    sec.set_kc_title(
        if snap.keycard_enrolling {
            "Tap card or phone now"
        } else {
            "Add unlock card or phone"
        }
        .into(),
    );
    let kc_status = if snap.keycard_enrolling {
        "Enrollment active. Hold your NFC card or phone against the dashboard reader.".to_string()
    } else if let Some(ref err) = c.keycard.command_error {
        format!("Last error: {err}")
    } else if let Some(ref res) = c.keycard.command_result {
        format!(
            "{} enrolled. Last status: {res}",
            snap.keycard_enrolled_count
        )
    } else {
        format!(
            "{} card(s)/phone(s) enrolled. Press Start to enroll a new unlock credential.",
            snap.keycard_enrolled_count
        )
    };
    sec.set_kc_body(kc_status.into());
    sec.set_kc_action(
        if snap.keycard_enrolling {
            "Stop"
        } else {
            "Start"
        }
        .into(),
    );

    sec.set_hopon_title("Hop On / Hop Off".into());
    sec.set_hopon_body1(
        "Lock your scooter briefly using a secret handlebar brake sequence — no keycard needed to hop back on.".into(),
    );
    sec.set_hopon_body2(
        if snap.hopon_has_combo {
            "A combo is configured. Press Start to record a new sequence."
        } else {
            "No combo configured yet. Press Start to record your unlock sequence."
        }
        .into(),
    );
    sec.set_learn_tokens(snap.hopon_learn_tokens);
    sec.set_learn_seconds(snap.hopon_learn_seconds);

    // Offline address search screen (`AddressSelectionScreen`, screen 15).
    let addr = &snap.address;
    sec.set_addr_mode(addr.mode.into());
    sec.set_addr_eyebrow(addr.eyebrow.as_str().into());
    sec.set_addr_title(addr.title.as_str().into());
    sec.set_addr_prefix(addr.prefix.as_str().into());
    sec.set_addr_match_hint(addr.match_hint.as_str().into());
    sec.set_addr_char_index(addr.char_index as i32);
    sec.set_addr_list_index(addr.list_index as i32);
    sec.set_addr_confirm_primary(addr.confirm_primary.as_str().into());
    sec.set_addr_confirm_secondary(addr.confirm_secondary.as_str().into());
    sec.set_addr_confirm_distance(addr.confirm_distance.as_str().into());
    sec.set_addr_error(addr.error.as_str().into());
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

    // SystemInfo screen (only populate/rebuild models when SystemInfo is open).
    if snap.screen == Screen::SystemInfo {
        refresh_system_info(ui, snap, cache);
    }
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

/// Fast telemetry fields shared by event-driven and periodic refreshes.
fn refresh_driving(ui: &Dashboard, snap: &UiSnapshot) {
    let c = &snap.cluster;
    let d = ui.global::<DesignState>();
    let parked = c.parked() && c.drive.speed_kmh <= 0;
    d.set_speed_text(if parked {
        "P".into()
    } else {
        c.drive.speed_kmh.max(0).to_string().into()
    });
    d.set_energy_pct(c.energy_pct());
    d.set_speed_unit_visible(!parked);
    d.set_power_text(format!("{:.1} KW", c.power_kw().abs()).into());
    d.set_power_chevron(c.drive.power_w != 0);
    d.set_reku_active(c.regenerating());
    d.set_reku_pct(c.regen_frac() * 100.0);
    d.set_overspeed(c.overspeed());
}

fn refresh_design(ui: &Dashboard, snap: &UiSnapshot, clock: &str, modem_state: i32) {
    let c = &snap.cluster;
    let d = ui.global::<DesignState>();
    refresh_driving(ui, snap);
    d.set_ambient_halo(false);
    d.set_indicator_mode(
        match c.vehicle.blinker {
            Blinker::Off => "off",
            Blinker::Left => "left",
            Blinker::Right => "right",
            Blinker::Both => "hazard",
        }
        .into(),
    );
    let battery = c.packs[0].charge_pct.or(c.packs[1].charge_pct);
    d.set_battery_present(battery.is_some());
    d.set_battery_pct(battery.unwrap_or(0) as f32);
    d.set_battery_big_text(
        battery
            .map(|p| format!("{p}%"))
            .unwrap_or_else(|| "—".into())
            .into(),
    );
    d.set_battery_small_text(
        if c.dual_battery() {
            format!("{}%", c.packs[1].charge_pct.unwrap())
        } else {
            String::new()
        }
        .into(),
    );
    d.set_battery_dual(c.dual_battery());
    d.set_charging(c.charging());

    d.set_clock_text(clock.into());
    d.set_temperature_visible(c.vehicle.temp_c.is_some());
    d.set_temperature_text(
        c.vehicle
            .temp_c
            .map(|t| format!("{}°", t.round() as i64))
            .unwrap_or_default()
            .into(),
    );
    d.set_cold(c.vehicle.temp_c.is_some_and(|t| t <= 3.0));
    d.set_aux_visible(c.low_voltage.aux_voltage_mv.is_some_and(|mv| mv < 11700));
    d.set_cbb_visible(
        c.low_voltage.cb_present && c.low_voltage.cb_charge_pct.is_some_and(|p| p < 50),
    );
    d.set_fault_visible(c.engine_fault() || c.has_battery_fault());
    d.set_lamps_visible(false);
    d.set_engine_visible(c.engine_fault());
    d.set_hazard_visible(c.vehicle.blinker == Blinker::Both);
    d.set_turtle_visible(c.packs[0].low_soc);
    d.set_bluetooth_visible(c.connectivity.bluetooth_status.is_some());
    d.set_bluetooth_connected(c.connectivity.bluetooth_status.as_deref() == Some("connected"));
    d.set_cloud_visible(c.connectivity.cloud_status.is_some());
    d.set_cloud_connected(c.connectivity.cloud_status.as_deref() == Some("connected"));
    d.set_modem_visible(c.connectivity.internet_status.is_some());
    d.set_modem_state(modem_state);
    d.set_access_tech(
        c.connectivity
            .access_tech
            .clone()
            .unwrap_or_default()
            .into(),
    );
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
    d.set_road_name(effective_road_name.into());
    d.set_speed_limit(effective_speed_limit.into());
    d.set_road_layout(
        if snap.road_display == "street" && effective_road_name.is_empty() {
            "limit"
        } else {
            snap.road_display.as_str()
        }
        .into(),
    );
    d.set_range_text(
        c.range_km()
            .map(|km| format!("{km} KM"))
            .unwrap_or_else(|| "— KM".into())
            .into(),
    );
    d.set_trip_text(
        c.drive
            .trip_distance_m
            .map(|m| format!("{:.1}", m.max(0) as f64 / 1000.0))
            .unwrap_or_else(|| "—".into())
            .into(),
    );
    d.set_total_text(format!("{} KM", crate::viewmodel::total_text(c.drive.odometer_m)).into());
}
