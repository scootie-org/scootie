use super::*;

fn ctx() -> Ctx {
    Ctx {
        has_combo: true,
        parked: true,
        on_map: false,
        navigating: false,
    }
}

#[test]
fn the_root_matches_the_clean_rider_rows() {
    let mut m = Menu::new();
    m.show(ctx());
    let titles: Vec<_> = m.items().iter().map(|i| i.title).collect();
    assert_eq!(
        titles,
        vec![
            "Activate Hop-on",
            "Navigate",
            "Switch to Map View",
            "Lock Scooter",
            "Toggle Hazard Lights",
            "Settings",
            "Info",
            "Exit",
        ]
    );
}

#[test]
fn stop_navigation_appears_only_while_navigating() {
    let mut m = Menu::new();
    let c = Ctx {
        navigating: true,
        ..ctx()
    };
    m.show(c);
    let ids: Vec<_> = m.items().iter().map(|i| i.id).collect();
    assert!(ids.contains(&"stop_navigation"));

    m.show(ctx());
    let ids: Vec<_> = m.items().iter().map(|i| i.id).collect();
    assert!(!ids.contains(&"stop_navigation"));
}

#[test]
fn selection_wraps() {
    let mut m = Menu::new();
    m.show(ctx());
    for _ in 0..m.items().len() {
        m.down();
    }
    assert_eq!(m.selected(), 0);
}

#[test]
fn info_reaches_about_and_sets_system_info_page_indices() {
    let mut m = Menu::new();
    let c = ctx();
    m.show(c);
    while m.items()[m.selected()].id != "info" {
        m.down();
    }
    assert_eq!(m.select(c), Selected::Descend);
    assert_eq!(m.title(), "INFO");

    // Batteries is page 2.
    while m.items()[m.selected()].id != "info_batteries" {
        m.down();
    }
    assert_eq!(m.select(c), Selected::Screen(Screen::SystemInfo));
    assert_eq!(m.page_index(), 2);
    assert_eq!(m.dismiss_page(c), Screen::Menu);

    while m.items()[m.selected()].id != "about" {
        m.down();
    }
    assert_eq!(m.select(c), Selected::Screen(Screen::About));
    assert!(!m.open());
    assert_eq!(m.dismiss_page(c), Screen::Menu);
    assert!(m.open(), "the menu reopens where it stood");
}

#[test]
fn settings_exposes_only_real_rider_controls_and_zero_dev_clutter() {
    let mut m = Menu::new();
    let c = ctx();
    m.show(c);
    while m.items()[m.selected()].id != "settings" {
        m.down();
    }
    assert_eq!(m.select(c), Selected::Descend);
    let ids: Vec<_> = m.items().iter().map(|i| i.id).collect();
    assert_eq!(
        ids,
        vec![
            "settings_theme",
            "settings_backlight",
            "settings_alarm",
            "settings_hop_on",
            "settings_keycards",
            "settings_bluetooth_pin",
            "settings_updates",
        ]
    );
    // Zero developer/stub entries.
    for forbidden in [
        "settings_debug_overlay",
        "settings_motion_debug",
        "settings_service_mode",
        "channel_nightly",
    ] {
        assert!(!ids.contains(&forbidden));
    }

    // Hop-on submenu reaches combo learning.
    while m.items()[m.selected()].id != "settings_hop_on" {
        m.down();
    }
    assert_eq!(m.select(c), Selected::Descend);
    assert_eq!(m.items()[0].target, Target::Screen(Screen::HopOnLearn));
}

#[test]
fn back_climbs_out_and_the_root_back_closes() {
    let mut m = Menu::new();
    let c = ctx();
    m.show(c);
    while m.items()[m.selected()].id != "settings" {
        m.down();
    }
    m.select(c);
    assert_eq!(m.title(), "SETTINGS");
    assert_eq!(m.parent_title(), "MENU");
    assert_eq!(m.back(c), Selected::Back);
    assert_eq!(m.title(), "MENU");
    assert_eq!(m.back(c), Selected::Close);
    assert!(!m.open());
}

#[test]
fn exit_closes_and_switch_map_is_a_verb() {
    let mut m = Menu::new();
    let c = ctx();
    m.show(c);
    while m.items()[m.selected()].id != "exit" {
        m.down();
    }
    assert_eq!(m.select(c), Selected::Close);
    assert!(!m.open());

    m.show(c);
    while m.items()[m.selected()].id != "switch_map" {
        m.down();
    }
    assert_eq!(m.select(c), Selected::Verb(Verb::SwitchToMap));
}

#[test]
fn the_activate_row_only_exists_with_a_combo_and_lock_only_when_parked() {
    let mut m = Menu::new();
    let c = Ctx {
        has_combo: false,
        parked: false,
        on_map: true,
        navigating: false,
    };
    m.show(c);
    let ids: Vec<_> = m.items().iter().map(|i| i.id).collect();
    assert!(!ids.contains(&"hop_on_activate"));
    assert!(!ids.contains(&"lock_scooter"));
    assert!(ids.contains(&"switch_cluster"));
}
