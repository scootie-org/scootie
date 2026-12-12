//! Coalesced UI snapshots and cache between the background bus worker and the
//! Slint UI thread.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;

use crate::address_search::AddressView;
use crate::routing::NavState;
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
    pub(super) message_overlay: Option<crate::service::MessageOverlayState>,
}

impl UiSnapshot {
    pub(super) fn from_service(svc: &Service, nav: NavState, quit: bool) -> Self {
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
        UiSnapshot {
            screen: svc.screen(),
            phase: svc.phase(),
            quit,
            cluster: svc.cluster().clone(),
            theme_dark: svc.theme_dark(),
            road_display: svc.road_display().to_string(),
            map_view_2d: svc.map_view_2d(),
            route_overview: svc.route_overview(),
            gps_recent_fix: svc.gps_recent_fix(),
            marker_circle_px: svc.marker_circle_px(),
            sonar_phase: svc.sonar_phase(),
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

/// UI-thread cache preventing redundant `VecModel` allocations on every pump.
#[derive(Default)]
pub(super) struct UiCache {
    pub(super) menu_items: Vec<MenuItemSnap>,
    pub(super) shortcut_actions: Vec<ShortcutItem>,
    pub(super) fault_items: Vec<String>,
    pub(super) about_versions: Vec<(String, String)>,
    pub(super) addr_chars: Vec<String>,
    pub(super) addr_items: Vec<crate::address_search::AddressListItem>,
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
