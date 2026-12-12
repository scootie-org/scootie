//! Coalesced UI snapshots and per-global diff cache between the background bus
//! worker and the Slint UI thread.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;

use crate::address_search::{AddressListItem, AddressView};
use crate::routing::NavState;
use crate::service::MessageOverlayState;
use crate::viewmodel::Blinker;
use crate::{Notice, Phase, Screen, Service, ShortcutItem};

use super::Dashboard;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct MenuItemSnap {
    pub(super) id: String,
    pub(super) title: String,
    pub(super) subtitle: String,
    pub(super) kind: String,
    pub(super) value_label: String,
    pub(super) leading_icon: String,
    pub(super) caution: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct UiSnapshot {
    pub(super) screen: Screen,
    #[allow(dead_code)]
    pub(super) phase: Phase,
    pub(super) quit: bool,
    pub(super) clock_hhmm: String,
    pub(super) cluster: crate::viewmodel::Cluster,
    pub(super) theme_dark: bool,
    pub(super) road_display: String,
    pub(super) map_view_2d: bool,
    pub(super) route_overview: bool,
    pub(super) gps_recent_fix: bool,
    pub(super) marker_circle_px: f32,
    pub(super) sonar_phase: f32,
    #[cfg(feature = "map")]
    pub(super) map_position: (f64, f64),
    pub(super) menu_background: Screen,
    pub(super) menu_title: String,
    pub(super) menu_selected: i32,
    pub(super) menu_parent_title: String,
    pub(super) menu_items: Vec<MenuItemSnap>,
    pub(super) shortcut_visible: bool,
    pub(super) shortcut_selected: i32,
    pub(super) shortcut_actions: Vec<ShortcutItem>,
    pub(super) notice: Option<Notice>,
    pub(super) system_info_page: i32,
    pub(super) about_scroll_px: i32,
    pub(super) maintenance_label: String,
    pub(super) hibernation_mode: i32,
    pub(super) hibernation_both_brakes: bool,
    pub(super) hibernation_countdown_active: bool,
    pub(super) hibernation_countdown: i32,
    pub(super) auto_lock_remaining: i32,
    pub(super) keycard_enrolled_count: usize,
    pub(super) keycard_enrolling: bool,
    pub(super) hopon_has_combo: bool,
    pub(super) hopon_learn_tokens: i32,
    pub(super) hopon_learn_seconds: i32,
    pub(super) address: AddressView,
    pub(super) nav: NavState,
    pub(super) message_overlay: Option<MessageOverlayState>,
}

impl UiSnapshot {
    pub(super) fn from_service(
        svc: &Service,
        nav: NavState,
        clock_hhmm: String,
        quit: bool,
    ) -> Self {
        let menu_items = svc
            .menu()
            .items()
            .iter()
            .map(|it| {
                let (title, subtitle, icon) = it.presentation();
                MenuItemSnap {
                    id: it.id.to_string(),
                    title: title.to_string(),
                    subtitle: subtitle.to_string(),
                    kind: it.kind.to_string(),
                    value_label: svc.menu_value(it.id),
                    leading_icon: icon.to_string(),
                    caution: false,
                }
            })
            .collect();
        let (hib_cd_active, hib_cd) = svc.hibernation_countdown();
        let gps_recent_fix = svc.gps_recent_fix();
        let route_overview = svc.route_overview();
        let sonar_active = svc.screen() == Screen::Map && !gps_recent_fix && !route_overview;
        UiSnapshot {
            screen: svc.screen(),
            phase: svc.phase(),
            quit,
            clock_hhmm,
            cluster: svc.cluster().clone(),
            theme_dark: svc.theme_dark(),
            road_display: svc.road_display().to_string(),
            map_view_2d: svc.map_view_2d(),
            route_overview,
            gps_recent_fix,
            marker_circle_px: svc.marker_circle_px(),
            sonar_phase: if sonar_active { svc.sonar_phase() } else { 0.0 },
            #[cfg(feature = "map")]
            map_position: svc.map_position(),
            menu_background: svc.menu_background(),
            menu_title: svc.menu().title().to_string(),
            menu_selected: svc.menu().selected() as i32,
            menu_parent_title: svc.menu().parent_title().to_string(),
            menu_items,
            shortcut_visible: svc.shortcut_visible(),
            shortcut_selected: svc.shortcut_selected() as i32,
            shortcut_actions: svc.shortcut_actions(),
            notice: svc.notice().cloned(),
            system_info_page: svc.menu().page_index(),
            about_scroll_px: svc.about_scroll_px(),
            maintenance_label: svc.cluster().ota_maintenance_label().unwrap_or_default(),
            hibernation_mode: svc.hibernation_mode(),
            hibernation_both_brakes: svc.both_brakes_held(),
            hibernation_countdown_active: hib_cd_active,
            hibernation_countdown: hib_cd,
            auto_lock_remaining: svc.auto_lock_remaining_s(),
            keycard_enrolled_count: svc.keycard_enrolled_count(),
            keycard_enrolling: svc.keycard_enrolling(),
            hopon_has_combo: svc.hop_on().has_combo(),
            hopon_learn_tokens: svc.hop_on().captured().len() as i32,
            hopon_learn_seconds: svc.hopon_learn_seconds(),
            address: svc.address_view(),
            nav,
            message_overlay: svc.message_overlay().cloned(),
        }
    }
}

/// Last values pushed to `DesignState` so unchanged fields skip formatting and setters.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct DesignCache {
    pub(super) parked: bool,
    pub(super) speed_kmh: i64,
    pub(super) energy_pct: f32,
    pub(super) power_w: i64,
    pub(super) reku_active: bool,
    pub(super) reku_pct: f32,
    pub(super) overspeed: bool,
    pub(super) blinker: Blinker,
    pub(super) battery_primary: Option<i64>,
    pub(super) battery_secondary: Option<i64>,
    pub(super) battery_dual: bool,
    pub(super) charging: bool,
    pub(super) clock_hhmm: String,
    pub(super) temp_rounded: Option<i64>,
    pub(super) cold: bool,
    pub(super) aux_visible: bool,
    pub(super) cbb_visible: bool,
    pub(super) fault_visible: bool,
    pub(super) engine_visible: bool,
    pub(super) hazard_visible: bool,
    pub(super) turtle_visible: bool,
    pub(super) bluetooth_visible: bool,
    pub(super) bluetooth_connected: bool,
    pub(super) cloud_visible: bool,
    pub(super) cloud_connected: bool,
    pub(super) modem_visible: bool,
    pub(super) modem_state: i32,
    pub(super) access_tech: String,
    pub(super) road_name: String,
    pub(super) speed_limit: String,
    pub(super) road_layout: String,
    pub(super) range_km: Option<i64>,
    pub(super) trip_distance_m: Option<i64>,
    pub(super) odometer_m: i64,
}

/// Last values pushed to `Cluster` (`TopBar`) global.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TopBarCache {
    pub(super) battery0: Option<i64>,
    pub(super) battery1: Option<i64>,
    pub(super) cb_visible: bool,
    pub(super) cb_pct: i64,
    pub(super) aux_visible: bool,
    pub(super) aux_pct: i64,
    pub(super) clock_hhmm: String,
    pub(super) temp_rounded: Option<i64>,
    pub(super) modem_visible: bool,
    pub(super) modem_state: i32,
    pub(super) access_tech: String,
}

/// Last values pushed to `Map` HUD global.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct MapHudCache {
    pub(super) gps_recent_fix: bool,
    pub(super) marker_circle_px: f32,
    pub(super) sonar_phase: f32,
    pub(super) route_overview: bool,
    pub(super) clock_hhmm: String,
    pub(super) nav: NavState,
    #[cfg(feature = "desktop")]
    pub(super) sim_nav: crate::viewmodel::SimulatorNavigation,
}

/// Last values pushed to `Menu` global.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct MenuCache {
    pub(super) background: Screen,
    pub(super) title: String,
    pub(super) selected: i32,
    pub(super) parent_title: String,
    pub(super) items: Vec<MenuItemSnap>,
}

/// Last values pushed to `ShortcutMenu` global.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ShortcutCache {
    pub(super) selected: i32,
    pub(super) actions: Vec<ShortcutItem>,
}

/// Last values pushed to `VersionInfo` global.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct VersionCache {
    pub(super) mdb: Option<String>,
    pub(super) dbc: Option<String>,
    pub(super) nrf: Option<String>,
    pub(super) ecu: Option<String>,
    pub(super) aux_mv: i32,
    pub(super) aux_charge: i32,
    pub(super) cb_charge: i32,
    pub(super) serial: Option<String>,
    pub(super) dark: bool,
}

/// Last values pushed to `About` global.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AboutCache {
    pub(super) scroll_px: i32,
    pub(super) versions: Vec<(String, String)>,
}

/// Last values pushed to `SecondaryScreens` keycard fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct KeycardCache {
    pub(super) enrolling: bool,
    pub(super) enrolled_count: usize,
    pub(super) command_error: Option<String>,
    pub(super) command_result: Option<String>,
}

/// UI-thread cache preventing redundant Slint setter calls, string formatting,
/// and `VecModel` allocations across snapshots.
#[derive(Default)]
pub(super) struct UiCache {
    pub(super) last_snapshot: Option<UiSnapshot>,
    pub(super) screen: Option<Screen>,
    pub(super) theme_dark: Option<bool>,
    pub(super) shortcut_visible: Option<bool>,
    pub(super) design: Option<DesignCache>,
    pub(super) topbar: Option<TopBarCache>,
    pub(super) map_hud: Option<MapHudCache>,
    pub(super) menu: Option<MenuCache>,
    pub(super) shortcut: Option<ShortcutCache>,
    pub(super) notice: Option<Option<Notice>>,
    pub(super) maintenance: Option<String>,
    pub(super) message_overlay: Option<Option<MessageOverlayState>>,
    pub(super) version: Option<VersionCache>,
    pub(super) hibernation: Option<(i32, bool, bool, i32)>,
    pub(super) auto_lock: Option<i32>,
    pub(super) about: Option<AboutCache>,
    pub(super) faults: Option<Vec<String>>,
    pub(super) bt_pin: Option<String>,
    pub(super) keycard: Option<KeycardCache>,
    pub(super) hopon_info: Option<bool>,
    pub(super) hopon_learn: Option<(i32, i32)>,
    pub(super) address: Option<AddressView>,
    pub(super) addr_chars: Vec<String>,
    pub(super) addr_items: Vec<AddressListItem>,
    pub(super) sysinfo_page: Option<i32>,
    pub(super) sysinfo_signature: Option<Vec<(String, String)>>,
}

/// Coalescing bridge from background threads to the Slint UI event loop.
pub(super) struct UiBridge {
    pub(super) ui: slint::Weak<Dashboard>,
    pub(super) slot: Arc<Mutex<Option<UiSnapshot>>>,
    pub(super) pending: Arc<AtomicBool>,
}

impl UiBridge {
    pub(super) fn publish(&self, snap: UiSnapshot) {
        *self.slot.lock() = Some(snap);
        if self.pending.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = self.ui.upgrade_in_event_loop(|ui| {
            ui.invoke_input_ready();
        });
    }
}
