//! The dashboard service — the effectful shell around the pure
//! [`HopOn`] machine and the [`Cluster`] view-model.
//!
//! It is a **bus client**: every read is a typed `state_get`, commands go to
//! service queues (`scooter:hop-on`, `scooter:keycard`, `scooter:update:*`,
//! `scooter:state`, `scooter:blinker`), and rider settings go through the
//! broker's settings capability.
//!
//! The machine is driven by an **injected clock**: [`Service::advance_to`] takes
//! a virtual millisecond reading and fires every deadline up to it, so timers
//! are exercised deterministically with no sleep.

use std::sync::Arc;

use scootie_bus::broker::Val;
use scootie_bus::client::{Inbound, Notification};
use scootie_bus::state_keys_capnp::StateKey;

use crate::address_search::{AddressAction, AddressSearch, AddressView};
use crate::bus::{UiBus, Q_HOP_ON};
use crate::consts::{
    AUTO_LOCK_OVERLAY_WINDOW_SECS, DEFAULT_SHORTCUT_ITEMS, FAULT_BATTERY0, FAULT_BATTERY1,
    FAULT_ENGINE_ECU, GPS_FIX_STALE_MS, MOMENTARY_INPUTS, Q_KEYCARD, Q_UPDATE_DBC, Q_UPDATE_MDB,
    SHORTCUT_CYCLE_MS, STATE_HOP_ON, STATE_HOP_ON_LEARNING, STATE_PARKED, STATE_READY_TO_DRIVE,
    STATE_SHUTTING_DOWN, STATE_WAITING_HIBERNATION, STATE_WAITING_HIBERNATION_CONFIRM,
    STATE_WAITING_HIBERNATION_SEATBOX, TOPIC_BUTTONS, VERSION_HOLD_MS,
};
use crate::device::{Display, DisplayError};
use crate::geocoder::Geocoder;
use crate::hopon::{Action, HopOn, HopOnMode, Inputs};
use crate::input::{Detector, Event, Gesture};
use crate::menu::{Ctx, Menu, Selected, Verb};
use crate::routing::LatLng;
use crate::settings::{
    ALARM_ENABLED, BACKLIGHT_MODE, HOP_ON_COMBO, MAP_VIEW_MODE, ONBOARDING_COMPLETED, ROAD_DISPLAY,
    SHORTCUT_MENU_ITEMS, THEME,
};
use crate::viewmodel::{field_bool, field_text, Cluster};

/// Where the UI is in its life.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Running,
    ShuttingDown,
}

/// Which surface is on screen. The index matches `Dashboard.screen` in `ui/main.slint`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    Cluster,
    Menu,
    Lock,
    Shutdown,
    About,
    SystemInfo,
    Map,
    Maintenance,
    Version,
    Hibernation,
    AutoLock,
    Faults,
    AddressSelection,
    KeycardEnroll,
    HopOnInfo,
    HopOnLearn,
    BluetoothPin,
    Onboarding,
}

impl Screen {
    /// The `Dashboard.screen` value (`ui/main.slint`).
    pub fn index(self) -> i32 {
        match self {
            Screen::Cluster => 1,
            Screen::Menu => 2,
            Screen::Lock => 3,
            Screen::Shutdown => 4,
            Screen::About => 5,
            Screen::SystemInfo => 6,
            Screen::Map => 8,
            Screen::Maintenance => 9,
            Screen::Version => 10,
            Screen::Hibernation => 11,
            Screen::AutoLock => 12,
            Screen::Faults => 13,
            Screen::AddressSelection => 15,
            Screen::KeycardEnroll => 18,
            Screen::HopOnInfo => 19,
            Screen::HopOnLearn => 20,
            Screen::BluetoothPin => 24,
            Screen::Onboarding => 28,
        }
    }
}

/// An attention-dock notification entry produced by the dashboard service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub title: String,
    pub body: String,
    pub priority: i32,
    pub kind: &'static str,
}

/// One resolved entry offered in `ShortcutMenuOverlay`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShortcutItem {
    pub kind: String,
    pub label: String,
    pub icon: String,
}

/// Bus-driven full-screen message overlay (`dashboard` hash fields
/// `overlay-title`, `overlay-body`, `overlay-caption`, `overlay-busy`,
/// `overlay-icon`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageOverlayState {
    pub title: String,
    pub body: String,
    pub caption: String,
    pub busy: bool,
    pub icon: String,
}

macro_rules! note {
    ($service:expr, $message:expr) => {{
        #[cfg(any(test, feature = "test-support"))]
        $service.journal.push($message.into());
    }};
}

/// The dashboard service.
pub struct Service {
    now_ms: u64,
    /// Optional wall-clock override (Unix seconds) for deterministic auto-lock tests.
    wall_time_override_s: Option<i64>,
    phase: Phase,
    screen: Screen,
    cluster: Cluster,
    hopon: HopOn,
    inputs: Inputs,
    seen_ready: bool,
    dash_ready: bool,
    dash_menu_open: Option<bool>,
    seen_combo: Option<String>,
    /// `dashboard.theme`: `false` = light skin.
    theme_dark: bool,
    /// `dashboard.backlight-mode`: `"auto"`, `"low"`, `"medium"`, `"high"`.
    backlight_mode: String,
    /// `alarm.enabled`: anti-theft motion alarm switch.
    alarm_enabled: bool,
    road_display: String,
    /// `dashboard.map.view-mode`: flat 2-D map.
    map_view_2d: bool,
    #[cfg(any(test, feature = "test-support"))]
    journal: Vec<String>,

    /// The menu + the screen it navigates.
    menu: Menu,
    /// The screen the open menu is covering, restored when it closes.
    menu_from: Screen,
    /// The per-input gesture detector fed from the `buttons` topic edges.
    gestures: Detector,
    /// The shortcut menu (seatbox long-tap), an overlay above the screen.
    shortcut_visible: bool,
    shortcut_selected: usize,
    shortcut_items: Vec<String>,
    seen_shortcut_items: Option<String>,
    route_overview: bool,
    shortcut_deadline_ms: Option<u64>,
    version_deadline_ms: Option<u64>,
    notice: Option<Notice>,

    /// GPS fix freshness tracking (`gps_recent_fix`).
    last_gps_fix_ms: Option<u64>,
    last_gps_sample: Option<(f64, f64, Option<String>)>,

    /// Enrolled keycards + phones count (derived from settings).
    keycard_enrolled_count: usize,
    /// True while UI initiated `learn:start` on `scooter:keycard`.
    keycard_enrolling: bool,
    /// Smooth vertical scroll offset (px) on `AboutScreen`.
    about_scroll_px: i32,
    /// Forced-hibernation 15 s countdown tracking while both brakes are held.
    hibernation_hold_start_ms: Option<u64>,
    /// Computed remaining seconds for `AutoLockCountdownOverlay`.
    auto_lock_remaining_s: i32,
    /// Base screen saved before a state-driven overlay took over.
    state_overlay_return: Option<Screen>,
    /// True when `Screen::BluetoothPin` was raised automatically by live `ble.pin-code`.
    bt_pin_auto_shown: bool,
    /// Whether `HopOnLearn` has seen `HopOnMode::Learning` so completion can auto-dismiss.
    hopon_learning_active: bool,
    /// Handlebar-driven offline address search state machine.
    address_search: AddressSearch,
    /// Optional bus-driven full-screen message overlay (`dashboard.overlay-*`).
    message_overlay: Option<MessageOverlayState>,
    /// Persistent onboarding flag (`scooter.onboarding-completed`). Defaults to
    /// `true` when the key is absent so minimal unit fixtures stay on Cluster;
    /// the production broker always seeds it (`false` until completed).
    onboarding_completed: bool,
}

impl Default for Service {
    fn default() -> Self {
        Self::new()
    }
}

impl Service {
    pub fn new() -> Service {
        Service {
            now_ms: 0,
            wall_time_override_s: None,
            phase: Phase::Running,
            screen: Screen::Cluster,
            cluster: Cluster::new(),
            hopon: HopOn::new(),
            inputs: Inputs::default(),
            seen_ready: false,
            dash_ready: false,
            dash_menu_open: None,
            seen_combo: None,
            theme_dark: true,
            backlight_mode: "auto".into(),
            alarm_enabled: true,
            road_display: "street".into(),
            map_view_2d: false,
            #[cfg(any(test, feature = "test-support"))]
            journal: Vec::new(),
            menu: Menu::new(),
            menu_from: Screen::Cluster,
            gestures: Detector::new(),
            shortcut_visible: false,
            shortcut_selected: 0,
            shortcut_items: default_shortcut_items(),
            seen_shortcut_items: None,
            route_overview: false,
            shortcut_deadline_ms: None,
            version_deadline_ms: None,
            notice: None,
            last_gps_fix_ms: None,
            last_gps_sample: None,
            keycard_enrolled_count: 0,
            keycard_enrolling: false,
            about_scroll_px: 0,
            hibernation_hold_start_ms: None,
            auto_lock_remaining_s: 0,
            state_overlay_return: None,
            bt_pin_auto_shown: false,
            hopon_learning_active: false,
            address_search: AddressSearch::new(None),
            message_overlay: None,
            onboarding_completed: true,
        }
    }

    pub fn set_geocoder(&mut self, geocoder: Option<Arc<Geocoder>>) {
        self.address_search.set_geocoder(geocoder);
    }

    pub fn address_view(&self) -> AddressView {
        let gps = match (self.cluster.gps.lat, self.cluster.gps.lon) {
            (Some(lat), Some(lon)) if self.gps_recent_fix() => Some(LatLng::new(lat, lon)),
            _ => None,
        };
        self.address_search.view(gps)
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn screen(&self) -> Screen {
        self.screen
    }

    pub fn now_ms(&self) -> u64 {
        self.now_ms
    }

    /// Inject wall-clock Unix seconds for deterministic tests of `auto-standby-deadline`.
    pub fn set_wall_time_s(&mut self, wall_s: i64) {
        self.wall_time_override_s = Some(wall_s);
    }

    fn wall_time_s(&self) -> i64 {
        self.wall_time_override_s
            .unwrap_or_else(|| unsafe { libc::time(std::ptr::null_mut()) as i64 })
    }

    pub fn cluster(&self) -> &Cluster {
        &self.cluster
    }

    /// Read the complete ECU snapshot on a telemetry notification.
    pub fn refresh_engine(&mut self, bus: &mut (impl UiBus + ?Sized)) -> Result<(), String> {
        let snapshot = bus.state_get(StateKey::EngineEcu)?;
        self.cluster.apply(StateKey::EngineEcu, &snapshot);
        Ok(())
    }

    pub fn map_view_2d(&self) -> bool {
        self.map_view_2d
    }

    pub fn route_overview(&self) -> bool {
        self.route_overview
    }

    pub fn backlight_mode(&self) -> &str {
        &self.backlight_mode
    }

    pub fn alarm_enabled(&self) -> bool {
        self.alarm_enabled
    }

    pub fn keycard_enrolled_count(&self) -> usize {
        self.keycard_enrolled_count
    }

    pub fn keycard_enrolling(&self) -> bool {
        self.keycard_enrolling
    }

    pub fn about_scroll_px(&self) -> i32 {
        self.about_scroll_px
    }

    pub fn auto_lock_remaining_s(&self) -> i32 {
        self.auto_lock_remaining_s
    }

    pub fn both_brakes_held(&self) -> bool {
        self.inputs.brake_left && self.inputs.brake_right
    }

    /// Hibernation overlay mode: 0 = prompt, 1 = seatbox warning, 2 = confirming.
    pub fn hibernation_mode(&self) -> i32 {
        match self.cluster.vehicle.state.as_str() {
            STATE_WAITING_HIBERNATION_SEATBOX => 1,
            STATE_WAITING_HIBERNATION_CONFIRM => 2,
            _ => 0,
        }
    }

    /// Forced-hibernation countdown `(active, remaining_secs)`.
    pub fn hibernation_countdown(&self) -> (bool, i32) {
        match self.hibernation_hold_start_ms {
            Some(start) => {
                let elapsed_s = (self.now_ms.saturating_sub(start) / 1_000) as i32;
                let remaining = (15 - elapsed_s).max(0);
                (remaining > 0, remaining)
            }
            None => (false, 15),
        }
    }

    /// Remaining seconds until Hop-on learning idle commit/abort (0..=5).
    pub fn hopon_learn_seconds(&self) -> i32 {
        match self.hopon.next_deadline() {
            Some(deadline) if self.hopon.mode() == HopOnMode::Learning => {
                let rem_ms = deadline.saturating_sub(self.now_ms);
                rem_ms.div_ceil(1_000).min(5) as i32
            }
            _ => 5,
        }
    }

    /// The map camera's position: the GPS fix, or Berlin when there is none.
    #[cfg(feature = "map")]
    pub fn map_position(&self) -> (f64, f64) {
        match (self.cluster.gps.lat, self.cluster.gps.lon) {
            (Some(lat), Some(lon)) => (lat, lon),
            _ => crate::mapstate::FALLBACK,
        }
    }

    /// Whether the GPS fix is active and recent (within [`GPS_FIX_STALE_MS`]).
    pub fn gps_recent_fix(&self) -> bool {
        if self.cluster.gps.lat.is_none() || self.cluster.gps.lon.is_none() {
            return false;
        }
        if self.cluster.gps.active == Some(false) || self.cluster.gps.fix.as_deref() == Some("none")
        {
            return false;
        }
        self.last_gps_fix_ms
            .is_some_and(|at| self.now_ms.saturating_sub(at) <= GPS_FIX_STALE_MS)
    }

    /// The marker's accuracy circle in px: `20 + eph * 0.8` clamped to 30–60
    /// with a recent fix, 70 px while dead-reckoning.
    pub fn marker_circle_px(&self) -> f32 {
        if !self.gps_recent_fix() {
            return 70.0;
        }
        let eph = self.cluster.gps.eph.unwrap_or(10.0);
        (20.0 + eph * 0.8).clamp(30.0, 60.0) as f32
    }

    /// Sonar-ring phase (0..1 over 2 s, then a 0.5 s pause) for no-fix animation.
    pub fn sonar_phase(&self) -> f32 {
        let t = self.now_ms % 2_500;
        if t >= 2_000 {
            1.0
        } else {
            t as f32 / 2_000.0
        }
    }

    pub fn theme_dark(&self) -> bool {
        self.theme_dark
    }

    pub fn road_display(&self) -> &str {
        &self.road_display
    }

    pub fn hop_on(&self) -> &HopOn {
        &self.hopon
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn journal(&self) -> &[String] {
        &self.journal
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn journal_pos(&self, what: &str) -> Option<usize> {
        self.journal.iter().position(|s| s == what)
    }

    pub fn menu(&self) -> &Menu {
        &self.menu
    }

    pub fn menu_background(&self) -> Screen {
        self.menu_from
    }

    /// Live trailing value labels backed by real bus/settings state.
    pub fn menu_value(&self, id: &str) -> String {
        match id {
            "settings_theme" => if self.theme_dark { "Dark" } else { "Light" }.into(),
            "settings_backlight" => match self.backlight_mode.as_str() {
                "low" => "Low",
                "medium" => "Medium",
                "high" => "High",
                _ => "Auto",
            }
            .into(),
            "settings_alarm" => if self.alarm_enabled { "On" } else { "Off" }.into(),
            "settings_keycards" => {
                if self.keycard_enrolling {
                    "Learning".into()
                } else if self.keycard_enrolled_count > 0 {
                    format!("{}", self.keycard_enrolled_count)
                } else {
                    "None".into()
                }
            }
            "settings_bluetooth_pin" => self
                .cluster
                .connectivity
                .ble_pin
                .clone()
                .unwrap_or_default(),
            "settings_updates" => self.cluster.ota_summary_label(),
            "hazard_lights" => if self.cluster.vehicle.blinker == crate::viewmodel::Blinker::Both {
                "On"
            } else {
                "Off"
            }
            .into(),
            "faults" => {
                let n = self.cluster.total_fault_count();
                if n > 0 {
                    format!("{n} active")
                } else {
                    "None".into()
                }
            }
            _ => String::new(),
        }
    }

    /// Open the menu — exactly the action `brake:left` double-tap performs.
    pub fn open_menu(&mut self) -> bool {
        if self.menu.open()
            || self.phase != Phase::Running
            || !matches!(self.screen, Screen::Cluster | Screen::Map)
            || !self.inputs.parked
        {
            return false;
        }
        self.menu.show(self.menu_ctx());
        self.menu_from = self.screen;
        self.screen = Screen::Menu;
        note!(self, "menu:open (brake:left:double-tap)");
        true
    }

    /// Close the menu and return to the view beneath it.
    pub fn close_menu(&mut self) -> bool {
        if !self.menu.open() {
            return false;
        }
        self.menu.close(self.menu_ctx());
        self.screen = self.menu_from;
        note!(self, "menu:close");
        true
    }

    pub fn shortcut_visible(&self) -> bool {
        self.shortcut_visible
    }

    pub fn shortcut_selected(&self) -> usize {
        self.shortcut_selected
    }

    /// The resolved shortcut items currently offered by `ShortcutMenuOverlay`.
    pub fn shortcut_actions(&self) -> Vec<ShortcutItem> {
        let navigating = self.cluster.navigating();
        let mut out = Vec::new();
        for raw in &self.shortcut_items {
            let item = match raw.as_str() {
                "view" => ShortcutItem {
                    kind: "view".into(),
                    label: if self.screen == Screen::Map {
                        "Cluster View".into()
                    } else {
                        "Map View".into()
                    },
                    icon: String::new(),
                },
                "theme" => ShortcutItem {
                    kind: "theme".into(),
                    label: if self.theme_dark {
                        "Light Theme".into()
                    } else {
                        "Dark Theme".into()
                    },
                    icon: String::new(),
                },
                "route-overview" if navigating => ShortcutItem {
                    kind: "route-overview".into(),
                    label: "Route Overview".into(),
                    icon: String::new(),
                },
                "stop-navigation" if navigating => ShortcutItem {
                    kind: "stop-navigation".into(),
                    label: "Stop Navigation".into(),
                    icon: String::new(),
                },
                _ => continue,
            };
            out.push(item);
        }
        out
    }

    pub fn notice(&self) -> Option<&Notice> {
        self.notice.as_ref()
    }

    pub fn message_overlay(&self) -> Option<&MessageOverlayState> {
        if matches!(
            self.screen,
            Screen::Shutdown | Screen::BluetoothPin | Screen::Onboarding
        ) {
            return None;
        }
        self.message_overlay.as_ref()
    }

    /// Boot the UI: paint cluster as the first frame, then publish `dashboard.ready=true`.
    pub fn start(
        &mut self,
        bus: &mut (impl UiBus + ?Sized),
        dev: &mut dyn Display,
        now_ms: u64,
    ) -> Result<(), DisplayError> {
        self.now_ms = now_ms;
        note!(self, "boot:cluster-is-first-frame (no UI splash)");
        dev.first_frame()?;
        note!(self, "boot:first-frame");
        self.phase = Phase::Running;
        self.screen = Screen::Cluster;
        self.publish_ready(bus);
        Ok(())
    }

    pub fn subscribe(&mut self, bus: &mut (impl UiBus + ?Sized)) -> Result<(), String> {
        bus.topic_subscribe(TOPIC_BUTTONS, 0)?;
        note!(self, "bus:subscribe=buttons");
        Ok(())
    }

    pub fn handle_inbound_at(
        &mut self,
        at_ms: u64,
        bus: &mut (impl UiBus + ?Sized),
        dev: &mut dyn Display,
        inbound: Inbound,
    ) -> Result<(), DisplayError> {
        // Use the edge's own arrival timestamp `at_ms` for gesture timing so a
        // slow cross-board `pump()` cannot stretch a fast double-tap past
        // `DOUBLE_TAP_MS` or prematurely fire `LongTap`.
        self.now_ms = self.now_ms.max(at_ms);
        let timed = self.gestures.tick(at_ms);
        self.dispatch_gestures(timed, bus, dev)?;
        self.handle_inbound_with_ts(at_ms, bus, dev, inbound)
    }

    pub fn handle_inbound(
        &mut self,
        bus: &mut (impl UiBus + ?Sized),
        dev: &mut dyn Display,
        inbound: Inbound,
    ) -> Result<(), DisplayError> {
        self.handle_inbound_with_ts(self.now_ms, bus, dev, inbound)
    }

    fn handle_inbound_with_ts(
        &mut self,
        at_ms: u64,
        bus: &mut (impl UiBus + ?Sized),
        dev: &mut dyn Display,
        inbound: Inbound,
    ) -> Result<(), DisplayError> {
        if let Inbound::Notification(Notification::TopicEntry { topic, payload, .. }) = inbound {
            #[cfg(feature = "desktop")]
            if topic == "simulator:view" && self.phase == Phase::Running {
                let verb = match payload.as_slice() {
                    b"map" => Some(Verb::SwitchToMap),
                    b"cluster" => Some(Verb::SwitchToCluster),
                    _ => None,
                };
                if let Some(verb) = verb {
                    self.menu.close(self.menu_ctx());
                    self.verb(verb, bus, dev)?;
                }
            }
            if topic == TOPIC_BUTTONS {
                if let Some((input, pressed)) = parse_button_edge(&payload) {
                    note!(
                        self,
                        format!(
                            "bus:topic:buttons={input}:{}",
                            if pressed { "on" } else { "off" }
                        )
                    );
                    let evs = self.gestures.on_change(&input, pressed, at_ms);
                    self.dispatch_gestures(evs, bus, dev)?;
                }
            }
        }
        Ok(())
    }

    /// Exact `now_ms` timestamp when `gps_recent_fix()` will flip from `true`
    /// to `false`, or `None` when no expiring fix is active.
    pub fn gps_stale_deadline(&self) -> Option<u64> {
        if !self.gps_recent_fix() {
            return None;
        }
        // Fixtures that report `active=true` without a timestamp refresh
        // `last_gps_fix_ms` on every pump and never expire.
        if self.cluster.gps.timestamp.is_none() && self.cluster.gps.active == Some(true) {
            return None;
        }
        self.last_gps_fix_ms
            .map(|at| at.saturating_add(GPS_FIX_STALE_MS).saturating_add(1))
    }

    /// Next 1 s display-countdown tick in `now_ms` monotonic coordinates for
    /// forced hibernation hold or Hop-on combo learning.
    pub fn countdown_deadline_ms(&self) -> Option<u64> {
        let mut next: Option<u64> = None;
        let mut push = |t: u64| {
            next = Some(match next {
                Some(cur) => cur.min(t),
                None => t,
            });
        };
        if let Some(start) = self.hibernation_hold_start_ms {
            let elapsed_s = self.now_ms.saturating_sub(start) / 1_000;
            if elapsed_s < 15 {
                push(start.saturating_add((elapsed_s + 1) * 1_000));
            }
        }
        if self.screen == Screen::HopOnLearn && self.hopon.mode() == HopOnMode::Learning {
            if let Some(deadline) = self.hopon.next_deadline() {
                let rem_ms = deadline.saturating_sub(self.now_ms);
                let displayed = rem_ms.div_ceil(1_000);
                if displayed > 1 {
                    push(deadline.saturating_sub((displayed - 1) * 1_000));
                }
            }
        }
        next
    }

    /// Milliseconds until the next auto-lock overlay transition or 1 s
    /// countdown tick, given current Unix epoch time `wall_ms`.
    pub fn auto_lock_next_wakeup_ms(&self, wall_ms: u64) -> Option<u64> {
        if self.cluster.vehicle.state != STATE_PARKED {
            return None;
        }
        let dl_s = self.cluster.vehicle.auto_standby_deadline_s?;
        let wall_s = (wall_ms / 1_000) as i64;
        let rem_s = dl_s - wall_s;
        if rem_s <= 0 {
            return None;
        }
        if rem_s > AUTO_LOCK_OVERLAY_WINDOW_SECS {
            let enter_ms = (dl_s - AUTO_LOCK_OVERLAY_WINDOW_SECS).max(0) as u64 * 1_000;
            Some(enter_ms.saturating_sub(wall_ms).saturating_add(20))
        } else {
            let next_sec_ms = (wall_ms / 1_000 + 1) * 1_000;
            Some(next_sec_ms.saturating_sub(wall_ms).saturating_add(20))
        }
    }

    pub fn next_deadline(&self) -> Option<u64> {
        [
            self.hopon.next_deadline(),
            self.gestures.next_deadline(),
            self.shortcut_deadline_ms,
            self.version_deadline_ms,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub fn advance_to(
        &mut self,
        target: u64,
        bus: &mut (impl UiBus + ?Sized),
        dev: &mut dyn Display,
    ) -> Result<(), DisplayError> {
        loop {
            match self.next_deadline() {
                Some(d) if d <= target => {
                    self.now_ms = self.now_ms.max(d);
                    self.pump(bus, dev)?;
                    if self.next_deadline() == Some(d) {
                        break;
                    }
                }
                _ => break,
            }
        }
        self.now_ms = self.now_ms.max(target);
        self.pump(bus, dev)
    }

    /// One step at the current virtual time: bus state in, state machines & overlays out.
    pub fn pump(
        &mut self,
        bus: &mut (impl UiBus + ?Sized),
        dev: &mut dyn Display,
    ) -> Result<(), DisplayError> {
        let dirty_states = bus.take_dirty_states();
        let dirty_sets = bus.take_dirty_sets();
        let key_dirty = |key: StateKey| -> bool {
            match &dirty_states {
                None => true,
                Some(keys) => keys.contains(&key),
            }
        };
        let set_dirty = |set: &str| -> bool {
            match &dirty_sets {
                None => true,
                Some(sets) => sets.contains(set),
            }
        };

        if key_dirty(StateKey::Dashboard) {
            let dash = bus.state_get(StateKey::Dashboard).unwrap_or_default();
            self.dash_ready = field_text(&dash, "ready").as_deref() == Some("true");
            self.dash_menu_open = match field_text(&dash, "menu-open").as_deref() {
                Some("true") => Some(true),
                Some("false") => Some(false),
                _ => None,
            };
            let overlay_title = field_text(&dash, "overlay-title")
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            self.message_overlay = if overlay_title.is_empty() {
                None
            } else {
                let busy = field_bool(&dash, "overlay-busy").unwrap_or(false);
                let body = field_text(&dash, "overlay-body")
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
                let caption = field_text(&dash, "overlay-caption")
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
                let icon = field_text(&dash, "overlay-icon")
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
                Some(MessageOverlayState {
                    title: overlay_title,
                    body,
                    caption,
                    busy,
                    icon,
                })
            };
        }
        if !self.dash_ready {
            self.publish_ready(bus);
        }
        let want_menu_open = self.menu.open();
        if self.dash_menu_open != Some(want_menu_open) {
            let wire = if want_menu_open { "true" } else { "false" };
            if bus
                .state_push(
                    StateKey::Dashboard,
                    &[("menu-open".to_string(), Val::Text(wire.into()))],
                )
                .is_ok()
            {
                self.dash_menu_open = Some(want_menu_open);
            }
        }

        if key_dirty(StateKey::Vehicle) {
            if let Ok(h) = bus.state_get(StateKey::Vehicle) {
                self.cluster.apply(StateKey::Vehicle, &h);
                self.inputs = inputs_from(&h);
                if self.menu.open() && !self.inputs.parked {
                    self.close_menu();
                }
            }
        }
        if key_dirty(StateKey::EngineEcu) {
            let _ = self.refresh_engine(bus);
        }
        for key in [
            StateKey::Battery0,
            StateKey::Battery1,
            StateKey::CbBattery,
            StateKey::AuxBattery,
            StateKey::Scooter,
            StateKey::Navigation,
            StateKey::Trip,
            StateKey::Ble,
            StateKey::Internet,
            StateKey::Modem,
            StateKey::VersionMdb,
            StateKey::VersionDbc,
            StateKey::System,
            StateKey::Ota,
            StateKey::Keycard,
        ] {
            if key_dirty(key) {
                if let Ok(h) = bus.state_get(key) {
                    self.cluster.apply(key, &h);
                }
            }
        }
        if !self.cluster.navigating() {
            self.route_overview = false;
        }

        if key_dirty(StateKey::Gps) {
            if let Ok(h) = bus.state_get(StateKey::Gps) {
                self.cluster.apply(StateKey::Gps, &h);
            }
        }
        self.update_gps_freshness();

        let ecu_dirty = set_dirty(FAULT_ENGINE_ECU);
        let bat0_dirty = set_dirty(FAULT_BATTERY0);
        let bat1_dirty = set_dirty(FAULT_BATTERY1);
        if ecu_dirty && bat0_dirty && bat1_dirty {
            self.cluster.set_faults(
                &read_set(bus, FAULT_ENGINE_ECU),
                &read_set(bus, FAULT_BATTERY0),
                &read_set(bus, FAULT_BATTERY1),
            );
        } else {
            if ecu_dirty {
                self.cluster.faults.ecu = read_set(bus, FAULT_ENGINE_ECU);
            }
            if bat0_dirty {
                self.cluster.faults.battery0 = read_set(bus, FAULT_BATTERY0);
            }
            if bat1_dirty {
                self.cluster.faults.battery1 = read_set(bus, FAULT_BATTERY1);
            }
        }

        // Vehicle shutting down -> black display out.
        if self.cluster.vehicle.state == STATE_SHUTTING_DOWN && self.phase != Phase::ShuttingDown {
            self.shutdown(dev)?;
            return Ok(());
        }

        if self.phase == Phase::ShuttingDown {
            return Ok(());
        }

        if key_dirty(StateKey::Settings) {
            if let Ok(settings) = bus.state_get(StateKey::Settings) {
                if let Some(theme) = field_text(&settings, THEME) {
                    self.theme_dark = theme != "light";
                }
                if let Some(mode) = field_text(&settings, BACKLIGHT_MODE) {
                    let m = mode.trim().to_ascii_lowercase();
                    if matches!(m.as_str(), "auto" | "low" | "medium" | "high") {
                        self.backlight_mode = m;
                    }
                }
                if let Some(enabled) = field_bool(&settings, ALARM_ENABLED) {
                    self.alarm_enabled = enabled;
                }
                if let Some(done) = field_bool(&settings, ONBOARDING_COMPLETED) {
                    self.onboarding_completed = done;
                }
                if let Some(mode) = field_text(&settings, MAP_VIEW_MODE) {
                    let m = mode.trim().to_ascii_lowercase();
                    self.map_view_2d = m == "2d" || m == "1";
                }
                if let Some(mode) = field_text(&settings, ROAD_DISPLAY) {
                    if matches!(mode.as_str(), "street" | "limit" | "overspeed" | "none") {
                        self.road_display = mode;
                    }
                }
                // Count enrolled NFC cards + enrolled phone keys for Settings & KeycardEnroll.
                let cards = field_text(&settings, "keycard.authorized")
                    .map(|s| s.split(',').filter(|p| !p.trim().is_empty()).count())
                    .unwrap_or(0);
                let phones = field_text(&settings, "keycard.phone-keys")
                    .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
                    .unwrap_or(0);
                self.keycard_enrolled_count = cards + phones;

                if let Some(raw) = field_text(&settings, SHORTCUT_MENU_ITEMS) {
                    if self.seen_shortcut_items.as_deref() != Some(raw.as_str()) {
                        self.seen_shortcut_items = Some(raw.clone());
                        self.shortcut_items =
                            parse_shortcut_items(&raw).unwrap_or_else(default_shortcut_items);
                        let count = self.shortcut_actions().len();
                        if count == 0 {
                            self.shortcut_visible = false;
                            self.shortcut_deadline_ms = None;
                            self.shortcut_selected = 0;
                        } else if self.shortcut_selected >= count {
                            self.shortcut_selected = 0;
                        }
                    }
                }
                let combo = field_text(&settings, HOP_ON_COMBO).unwrap_or_default();
                if self.seen_combo.as_deref() != Some(combo.as_str()) {
                    self.seen_combo = Some(combo.clone());
                    let actions = self.hopon.set_combo(
                        self.now_ms,
                        &combo,
                        self.inputs.hop_on_active,
                        self.inputs.parked,
                    );
                    self.apply(actions, bus, dev)?;
                }
            }
        }

        let actions = self.hopon.tick(self.now_ms, self.inputs);
        self.apply(actions, bus, dev)?;

        // When Hop-on learning finishes (saved or aborted), dismiss the overlay back to menu.
        if self.screen == Screen::HopOnLearn {
            if self.hopon.mode() == HopOnMode::Learning {
                self.hopon_learning_active = true;
            } else if self.hopon_learning_active {
                self.hopon_learning_active = false;
                self.dismiss_page();
            }
        } else {
            self.hopon_learning_active = false;
        }

        let timed = self.gestures.tick(self.now_ms);
        self.dispatch_gestures(timed, bus, dev)?;

        self.shortcut_tick()?;
        self.version_tick(bus, dev)?;
        self.sync_state_overlays();
        self.update_notice();
        Ok(())
    }

    fn update_gps_freshness(&mut self) {
        let valid = self.cluster.gps.lat.is_some()
            && self.cluster.gps.lon.is_some()
            && self.cluster.gps.active != Some(false)
            && self.cluster.gps.fix.as_deref() != Some("none");
        if !valid {
            self.last_gps_fix_ms = None;
            self.last_gps_sample = None;
            return;
        }
        let sample = (
            self.cluster.gps.lat.unwrap(),
            self.cluster.gps.lon.unwrap(),
            self.cluster.gps.timestamp.clone(),
        );
        if self.last_gps_sample.as_ref() != Some(&sample)
            || (self.cluster.gps.timestamp.is_none() && self.cluster.gps.active == Some(true))
        {
            self.last_gps_sample = Some(sample);
            self.last_gps_fix_ms = Some(self.now_ms);
        }
    }

    /// Arbitrate state-driven overlays (`Maintenance`, `Hibernation`, `BluetoothPin`, `AutoLock`).
    fn sync_state_overlays(&mut self) {
        // Track forced-hibernation countdown while in `waiting-hibernation` with both brakes held.
        if self.cluster.vehicle.state == STATE_WAITING_HIBERNATION && self.both_brakes_held() {
            if self.hibernation_hold_start_ms.is_none() {
                self.hibernation_hold_start_ms = Some(self.now_ms);
            }
        } else {
            self.hibernation_hold_start_ms = None;
        }

        // Compute remaining auto-lock seconds from `vehicle.auto-standby-deadline`.
        self.auto_lock_remaining_s = if self.cluster.vehicle.state == STATE_PARKED {
            self.cluster
                .vehicle
                .auto_standby_deadline_s
                .map(|dl| (dl - self.wall_time_s()).max(0) as i32)
                .unwrap_or(0)
        } else {
            0
        };

        let in_hibernation = matches!(
            self.cluster.vehicle.state.as_str(),
            STATE_WAITING_HIBERNATION
                | STATE_WAITING_HIBERNATION_SEATBOX
                | STATE_WAITING_HIBERNATION_CONFIRM
        );
        let auto_lock_active = self.cluster.vehicle.state == STATE_PARKED
            && self.auto_lock_remaining_s > 0
            && i64::from(self.auto_lock_remaining_s) <= AUTO_LOCK_OVERLAY_WINDOW_SECS;

        // Priority: Maintenance > Hibernation > Lock (managed by HopOn) > live BLE PIN > Onboarding > AutoLock.
        let desired = if self.cluster.ota_maintenance_label().is_some() {
            Some(Screen::Maintenance)
        } else if in_hibernation {
            Some(Screen::Hibernation)
        } else if self.screen == Screen::Lock {
            return;
        } else if self.cluster.connectivity.ble_pin.is_some() {
            self.bt_pin_auto_shown = true;
            Some(Screen::BluetoothPin)
        } else if !self.onboarding_completed {
            Some(Screen::Onboarding)
        } else if auto_lock_active {
            Some(Screen::AutoLock)
        } else {
            None
        };

        if let Some(overlay) = desired {
            let currently_state_overlay = matches!(
                self.screen,
                Screen::Maintenance | Screen::Hibernation | Screen::Onboarding | Screen::AutoLock
            ) || (self.screen == Screen::BluetoothPin
                && self.bt_pin_auto_shown);
            if !currently_state_overlay {
                if self.menu.open() {
                    let back = self.menu_from;
                    self.menu.close(self.menu_ctx());
                    self.state_overlay_return = Some(back);
                } else {
                    self.state_overlay_return = Some(self.screen);
                }
            }
            if self.screen != overlay {
                self.screen = overlay;
                note!(self, format!("overlay:enter:{}", overlay.index()));
            }
        } else {
            let should_restore = matches!(
                self.screen,
                Screen::Maintenance | Screen::Hibernation | Screen::Onboarding | Screen::AutoLock
            ) || (self.screen == Screen::BluetoothPin
                && self.bt_pin_auto_shown);
            if should_restore {
                self.bt_pin_auto_shown = false;
                self.screen = self.state_overlay_return.take().unwrap_or(Screen::Cluster);
                note!(self, format!("overlay:exit -> {}", self.screen.index()));
            }
        }
    }

    fn menu_ctx(&self) -> Ctx {
        Ctx {
            has_combo: self.hopon.has_combo(),
            parked: self.inputs.parked,
            on_map: self.screen == Screen::Map
                || ((self.menu.open() || self.menu.page().is_some())
                    && self.menu_from == Screen::Map),
            navigating: self.cluster.navigating(),
        }
    }

    fn dispatch_gestures(
        &mut self,
        events: Vec<Event>,
        bus: &mut (impl UiBus + ?Sized),
        dev: &mut dyn Display,
    ) -> Result<(), DisplayError> {
        if self.message_overlay.is_some() || self.screen == Screen::Onboarding {
            return Ok(());
        }
        for e in events {
            match (e.input.as_str(), e.gesture) {
                ("brake:left", Gesture::DoubleTap) => {
                    self.open_menu();
                }
                ("brake:left", Gesture::Tap) => {
                    if self.menu.open() {
                        if self.menu.down() == Selected::Moved {
                            note!(self, "menu:down");
                        }
                    } else if self.screen == Screen::About {
                        // Scroll down smoothly through AboutScreen, wrapping to top.
                        self.about_scroll_px = if self.about_scroll_px >= 420 {
                            0
                        } else {
                            self.about_scroll_px + 140
                        };
                        note!(self, format!("about:scroll={}", self.about_scroll_px));
                    } else if self.screen == Screen::AddressSelection {
                        self.address_search.on_left_tap();
                        note!(self, "addr:next");
                    } else if self.screen == Screen::SystemInfo {
                        self.menu.cycle_page_index(4);
                        note!(self, format!("sysinfo:page={}", self.menu.page_index()));
                    } else if self.screen == Screen::HopOnLearn
                        && self.hopon.mode() == HopOnMode::Learning
                    {
                        // Do not dismiss while the rider is pressing their combo.
                    } else if self.screen == Screen::KeycardEnroll {
                        // Left tap does not accidentally cancel active enrollment; use left hold.
                    } else if self.menu.page().is_some() {
                        self.dismiss_page();
                    }
                }
                ("brake:left", Gesture::LongTap) => {
                    if self.menu.open() {
                        self.menu.back(self.menu_ctx());
                        self.screen = if self.menu.open() {
                            Screen::Menu
                        } else {
                            self.menu_from
                        };
                        note!(self, "menu:back");
                    } else if self.screen == Screen::AddressSelection {
                        if matches!(self.address_search.on_left_long_tap(), AddressAction::Close) {
                            self.dismiss_page();
                        } else {
                            note!(self, "addr:back");
                        }
                    } else if self.screen == Screen::KeycardEnroll {
                        if self.keycard_enrolling {
                            let _ = bus.queue_send(Q_KEYCARD, b"learn:stop");
                            self.keycard_enrolling = false;
                            note!(self, "queue:scooter:keycard=learn:stop");
                        }
                        self.dismiss_page();
                    } else if self.screen == Screen::HopOnLearn
                        && self.hopon.mode() == HopOnMode::Learning
                    {
                        // Ignore hold while learning; idle timeout aborts cleanly.
                    } else if self.menu.page().is_some() {
                        self.dismiss_page();
                    }
                }
                ("brake:right", Gesture::Tap) => {
                    if self.menu.open() {
                        self.menu_select(bus, dev)?;
                    } else if self.screen == Screen::AddressSelection {
                        match self.address_search.on_right_tap() {
                            AddressAction::None => note!(self, "addr:select"),
                            AddressAction::Close => self.dismiss_page(),
                            AddressAction::StartNavigation { lat, lon, label } => {
                                self.start_navigation(bus, lat, lon, &label);
                            }
                        }
                    } else if self.screen == Screen::KeycardEnroll {
                        if self.keycard_enrolling {
                            let _ = bus.queue_send(Q_KEYCARD, b"learn:stop");
                            self.keycard_enrolling = false;
                            note!(self, "queue:scooter:keycard=learn:stop");
                        } else {
                            let _ = bus.queue_send(Q_KEYCARD, b"learn:start");
                            self.keycard_enrolling = true;
                            note!(self, "queue:scooter:keycard=learn:start");
                        }
                    } else if self.screen == Screen::HopOnInfo {
                        // "Start" begins real Hop-on combo learning.
                        self.menu.replace_page(Screen::HopOnLearn);
                        self.screen = Screen::HopOnLearn;
                        self.hop_on_learn(bus, dev)?;
                        note!(self, "hopon:start-learn-from-info");
                    } else if self.screen == Screen::HopOnLearn
                        && self.hopon.mode() == HopOnMode::Learning
                    {
                        // Let the Hop-on learner capture the right-brake token.
                    } else if self.menu.page().is_some() {
                        self.dismiss_page();
                    }
                }
                ("seatbox", Gesture::LongTap) => {
                    if self.cluster.vehicle.state == STATE_READY_TO_DRIVE
                        && !self.shortcut_visible
                        && !self.shortcut_actions().is_empty()
                    {
                        self.shortcut_visible = true;
                        self.shortcut_selected = 0;
                        self.shortcut_deadline_ms = Some(self.now_ms + SHORTCUT_CYCLE_MS);
                        note!(self, "shortcut:show (seatbox:long-tap)");
                    }
                }
                ("seatbox", Gesture::Release) if self.shortcut_visible => {
                    self.shortcut_confirm(bus)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn dismiss_page(&mut self) {
        self.bt_pin_auto_shown = false;
        self.about_scroll_px = 0;
        let ctx = self.menu_ctx();
        let s = self.menu.dismiss_page(ctx);
        self.screen = s;
        note!(
            self,
            if s == Screen::Menu {
                "page:dismiss -> menu"
            } else {
                "page:dismiss -> cluster"
            }
        );
    }

    fn menu_select(
        &mut self,
        bus: &mut (impl UiBus + ?Sized),
        dev: &mut dyn Display,
    ) -> Result<(), DisplayError> {
        let ctx = self.menu_ctx();
        match self.menu.select(ctx) {
            Selected::Screen(s) => {
                self.screen = s;
                if s == Screen::About {
                    self.about_scroll_px = 0;
                } else if s == Screen::AddressSelection {
                    self.address_search.reset();
                } else if s == Screen::HopOnLearn {
                    self.hop_on_learn(bus, dev)?;
                }
                note!(self, format!("screen:{}", s.index()));
            }
            Selected::Verb(v) => self.verb(v, bus, dev)?,
            Selected::Descend => note!(self, "menu:descend"),
            Selected::Close => {
                self.screen = self.menu_from;
                note!(self, "menu:close");
            }
            _ => {}
        }
        Ok(())
    }

    fn verb(
        &mut self,
        v: Verb,
        bus: &mut (impl UiBus + ?Sized),
        dev: &mut dyn Display,
    ) -> Result<(), DisplayError> {
        match v {
            Verb::ActivateHopOn => {
                self.hop_on_activate(bus, dev)?;
            }
            Verb::StopNavigation => {
                self.stop_navigation(bus);
                self.screen = self.menu_from;
            }
            Verb::LockScooter => {
                let _ = bus.queue_send("scooter:state", b"lock");
                note!(self, "queue:scooter:state=lock");
            }
            Verb::ToggleHazards => {
                let both = self.cluster.vehicle.blinker == crate::viewmodel::Blinker::Both;
                let cmd = if both { "off" } else { "both" };
                let _ = bus.queue_send("scooter:blinker", cmd.as_bytes());
                note!(self, format!("queue:scooter:blinker={cmd}"));
            }
            Verb::SwitchToMap => {
                self.screen = Screen::Map;
                note!(self, "screen:map");
            }
            Verb::SwitchToCluster => {
                self.screen = Screen::Cluster;
                note!(self, "screen:cluster");
            }
            Verb::ToggleTheme => {
                self.toggle_theme(bus);
            }
            Verb::CycleBacklight => {
                self.cycle_backlight(bus);
            }
            Verb::ToggleAlarm => {
                self.toggle_alarm(bus);
            }
            Verb::CheckUpdates => {
                let _ = bus.queue_send(Q_UPDATE_MDB, b"check-now");
                let _ = bus.queue_send(Q_UPDATE_DBC, b"check-now");
                note!(self, "queue:scooter:update=check-now");
            }
            Verb::Exit => {
                self.screen = self.menu_from;
                note!(self, "menu:exit");
            }
        }
        Ok(())
    }

    fn toggle_theme(&mut self, bus: &mut (impl UiBus + ?Sized)) {
        self.theme_dark = !self.theme_dark;
        let val = if self.theme_dark { "dark" } else { "light" };
        let _ = bus.state_push(
            StateKey::Settings,
            &[(THEME.to_string(), Val::Text(val.into()))],
        );
        note!(self, format!("settings:{THEME}={val}"));
    }

    fn cycle_backlight(&mut self, bus: &mut (impl UiBus + ?Sized)) {
        let next = match self.backlight_mode.as_str() {
            "auto" => "low",
            "low" => "medium",
            "medium" => "high",
            _ => "auto",
        };
        self.backlight_mode = next.to_string();
        let _ = bus.state_push(
            StateKey::Settings,
            &[(BACKLIGHT_MODE.to_string(), Val::Text(next.into()))],
        );
        note!(self, format!("settings:{BACKLIGHT_MODE}={next}"));
    }

    fn toggle_alarm(&mut self, bus: &mut (impl UiBus + ?Sized)) {
        self.alarm_enabled = !self.alarm_enabled;
        let val = if self.alarm_enabled { "true" } else { "false" };
        let _ = bus.state_push(
            StateKey::Settings,
            &[(ALARM_ENABLED.to_string(), Val::Text(val.into()))],
        );
        note!(self, format!("settings:{ALARM_ENABLED}={val}"));
    }

    fn start_navigation(
        &mut self,
        bus: &mut (impl UiBus + ?Sized),
        lat: f64,
        lon: f64,
        label: &str,
    ) {
        let payload = serde_json::json!({
            "lat": lat,
            "lon": lon,
            "label": label,
        })
        .to_string();
        let _ = bus.rpc_call("navigation.destination.set", payload.as_bytes(), 1_000);
        self.cluster.nav.active = true;
        self.cluster.nav.dest_lat = Some(lat);
        self.cluster.nav.dest_lon = Some(lon);
        self.cluster.nav.dest_address = Some(label.to_string());
        self.route_overview = false;
        let ctx = self.menu_ctx();
        self.menu.close(ctx);
        self.screen = Screen::Map;
        note!(self, format!("nav:start={label}"));
    }

    fn stop_navigation(&mut self, bus: &mut (impl UiBus + ?Sized)) {
        let _ = bus.rpc_call("navigation.destination.clear", b"{}", 1_000);
        self.cluster.nav.active = false;
        self.cluster.nav.dest_lat = None;
        self.cluster.nav.dest_lon = None;
        self.cluster.nav.dest_address = None;
        self.route_overview = false;
        #[cfg(feature = "desktop")]
        if self.cluster.nav.simulator.route.is_some() {
            self.cluster.nav.simulator.route = None;
            let _ = bus.state_push(
                StateKey::Navigation,
                &[("simulator-route".to_string(), Val::Text(String::new()))],
            );
        }
        note!(self, "nav:stop");
    }

    fn shortcut_tick(&mut self) -> Result<(), DisplayError> {
        if !self.shortcut_visible {
            self.shortcut_deadline_ms = None;
            return Ok(());
        }
        let count = self.shortcut_actions().len();
        if count == 0 {
            self.shortcut_visible = false;
            self.shortcut_deadline_ms = None;
            self.shortcut_selected = 0;
            return Ok(());
        }
        if self.shortcut_selected >= count {
            self.shortcut_selected = 0;
        }
        if let Some(d) = self.shortcut_deadline_ms {
            if self.now_ms >= d {
                self.shortcut_selected = (self.shortcut_selected + 1) % count;
                self.shortcut_deadline_ms = Some(self.now_ms + SHORTCUT_CYCLE_MS);
            }
        }
        Ok(())
    }

    pub fn shortcut_confirm(
        &mut self,
        bus: &mut (impl UiBus + ?Sized),
    ) -> Result<(), DisplayError> {
        let action = self.shortcut_actions().get(self.shortcut_selected).cloned();
        self.shortcut_visible = false;
        self.shortcut_deadline_ms = None;
        if let Some(item) = action {
            match item.kind.as_str() {
                "view" => {
                    if self.screen == Screen::Map {
                        self.screen = Screen::Cluster;
                        self.route_overview = false;
                        note!(self, "screen:cluster");
                    } else {
                        self.screen = Screen::Map;
                        note!(self, "screen:map");
                    }
                }
                "theme" => {
                    self.toggle_theme(bus);
                }
                "route-overview" => {
                    self.route_overview = !self.route_overview;
                    self.screen = Screen::Map;
                    note!(self, format!("nav:route-overview={}", self.route_overview));
                }
                "stop-navigation" => {
                    self.stop_navigation(bus);
                }
                _ => {}
            }
            note!(self, format!("shortcut:confirm={}", item.kind));
        } else {
            note!(self, "shortcut:confirm");
        }
        Ok(())
    }

    /// Both brakes held 3 s while parked raises `VersionOverlay`; releasing drops it.
    fn version_tick(
        &mut self,
        _bus: &mut (impl UiBus + ?Sized),
        _dev: &mut dyn Display,
    ) -> Result<(), DisplayError> {
        let both = self.inputs.brake_left && self.inputs.brake_right;
        if both && self.inputs.parked {
            if self.version_deadline_ms.is_none() && self.screen != Screen::Version {
                self.version_deadline_ms = Some(self.now_ms + VERSION_HOLD_MS);
            }
            if let Some(d) = self.version_deadline_ms {
                if self.now_ms >= d {
                    self.version_deadline_ms = None;
                    self.screen = Screen::Version;
                    note!(self, "screen:version (both brakes held)");
                }
            }
        } else {
            self.version_deadline_ms = None;
            if self.screen == Screen::Version {
                self.screen = Screen::Cluster;
                note!(self, "screen:cluster (brakes released)");
            }
        }
        Ok(())
    }

    fn update_notice(&mut self) {
        let notice = if self.cluster.has_ecu_fault() {
            Some(Notice {
                title: "Engine: ECU fault".to_string(),
                body: format!("{} active fault(s)", self.cluster.ecu_fault_count()),
                priority: 2,
                kind: "warning",
            })
        } else if self.cluster.has_battery_fault() {
            Some(Notice {
                title: "Battery: fault".to_string(),
                body: format!("{} active fault(s)", self.cluster.battery_fault_count()),
                priority: 2,
                kind: "warning",
            })
        } else {
            None
        };
        self.notice = notice;
    }

    /// Shutdown blackout (triggered by vehicle shutdown state or SIGTERM).
    pub fn shutdown(&mut self, dev: &mut dyn Display) -> Result<(), DisplayError> {
        if self.phase == Phase::ShuttingDown {
            return Ok(());
        }
        dev.blackout()?;
        note!(self, "display:blackout (forceBlackout)");
        self.phase = Phase::ShuttingDown;
        self.menu.close(self.menu_ctx());
        self.screen = Screen::Shutdown;
        Ok(())
    }

    pub fn hop_on_learn(
        &mut self,
        bus: &mut (impl UiBus + ?Sized),
        dev: &mut dyn Display,
    ) -> Result<(), DisplayError> {
        let actions = self.hopon.start_learning(self.now_ms, self.inputs.parked);
        self.apply(actions, bus, dev)
    }

    pub fn hop_on_activate(
        &mut self,
        bus: &mut (impl UiBus + ?Sized),
        dev: &mut dyn Display,
    ) -> Result<(), DisplayError> {
        let actions = self.hopon.activate(self.now_ms, self.inputs.parked);
        self.apply(actions, bus, dev)
    }

    fn publish_ready(&mut self, bus: &mut (impl UiBus + ?Sized)) {
        match bus.state_push(
            StateKey::Dashboard,
            &[("ready".to_string(), Val::Text("true".into()))],
        ) {
            Ok(_) => {
                self.dash_ready = true;
                if !self.seen_ready {
                    self.seen_ready = true;
                    note!(self, "bus:dashboard.ready=true");
                }
            }
            Err(_e) => {
                note!(self, format!("bus:dashboard.ready failed: {_e}"));
            }
        }
    }

    fn apply(
        &mut self,
        actions: Vec<Action>,
        bus: &mut (impl UiBus + ?Sized),
        dev: &mut dyn Display,
    ) -> Result<(), DisplayError> {
        for a in actions {
            match a {
                Action::HopOn(payload) => {
                    if let Err(_e) = bus.queue_send(Q_HOP_ON, payload.as_bytes()) {
                        note!(self, format!("queue:{Q_HOP_ON}={payload} failed: {_e}"));
                    } else {
                        note!(self, format!("queue:{Q_HOP_ON}={payload}"));
                    }
                }
                Action::PersistCombo(value) => {
                    self.seen_combo = Some(value.clone());
                    match bus.state_push(
                        StateKey::Settings,
                        &[(HOP_ON_COMBO.to_string(), Val::Text(value.clone()))],
                    ) {
                        Ok(_) => note!(self, format!("settings:{HOP_ON_COMBO}={value}")),
                        Err(_e) => note!(self, format!("settings:{HOP_ON_COMBO} failed: {_e}")),
                    }
                }
                Action::Backlight(on) => {
                    dev.backlight(on)?;
                    note!(
                        self,
                        if on {
                            "display:backlight=1"
                        } else {
                            "display:backlight=0"
                        }
                    );
                    let _ = bus.state_push(
                        StateKey::Dashboard,
                        &[(
                            "backlight-enabled".to_string(),
                            Val::Text(if on { "true" } else { "false" }.into()),
                        )],
                    );
                }
                Action::EnterLock => {
                    self.menu.close(self.menu_ctx());
                    self.screen = Screen::Lock;
                    note!(self, "screen:lock");
                }
                Action::ExitLock => {
                    if self.screen == Screen::Lock {
                        self.screen = Screen::Cluster;
                        note!(self, "screen:cluster");
                    }
                }
            }
        }
        Ok(())
    }
}

fn default_shortcut_items() -> Vec<String> {
    DEFAULT_SHORTCUT_ITEMS
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

/// Parse `dashboard.shortcut-menu.items` (a JSON array of strings). Deduplicates
/// repeated entries while preserving order. Returns `None` on malformed JSON.
pub fn parse_shortcut_items(raw: &str) -> Option<Vec<String>> {
    let mut s = raw.trim();
    s = s.strip_prefix('[')?.trim_start();
    let mut out = Vec::new();
    if let Some(rest) = s.strip_prefix(']') {
        return rest.trim().is_empty().then_some(out);
    }
    loop {
        let (item, rest) = parse_json_string(s)?;
        if !item.is_empty() && !out.contains(&item) {
            out.push(item);
        }
        s = rest.trim_start();
        if let Some(rest) = s.strip_prefix(',') {
            s = rest.trim_start();
        } else {
            let rest = s.strip_prefix(']')?;
            return rest.trim().is_empty().then_some(out);
        }
    }
}

fn parse_json_string(input: &str) -> Option<(String, &str)> {
    let rest = input.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.char_indices();
    while let Some((idx, ch)) = chars.next() {
        match ch {
            '"' => return Some((out, &rest[idx + 1..])),
            '\\' => {
                let (_, esc) = chars.next()?;
                match esc {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'b' => out.push('\u{0008}'),
                    'f' => out.push('\u{000C}'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let mut code = 0u32;
                        for _ in 0..4 {
                            let (_, h) = chars.next()?;
                            code = (code << 4) | h.to_digit(16)?;
                        }
                        out.push(char::from_u32(code)?);
                    }
                    _ => return None,
                }
            }
            c if (c as u32) < 0x20 => return None,
            c => out.push(c),
        }
    }
    None
}

fn read_set(bus: &mut (impl UiBus + ?Sized), set: &str) -> Vec<String> {
    bus.set_all(set).unwrap_or_default()
}

fn parse_button_edge(payload: &[u8]) -> Option<(String, bool)> {
    let text = std::str::from_utf8(payload).ok()?;
    let (input, wire) = text.rsplit_once(':')?;
    let pressed = match wire {
        "on" => true,
        "off" => false,
        _ => return None,
    };
    MOMENTARY_INPUTS
        .contains(&input)
        .then(|| (input.to_string(), pressed))
}

fn inputs_from(h: &scootie_bus::broker::Hash) -> Inputs {
    let state = field_text(h, "state").unwrap_or_default();
    let on = |k: &str| field_text(h, k).as_deref() == Some("on");
    Inputs {
        brake_left: on("brake:left"),
        brake_right: on("brake:right"),
        horn: on("horn:button"),
        blinker_left: field_text(h, "blinker:switch").as_deref() == Some("left"),
        blinker_right: field_text(h, "blinker:switch").as_deref() == Some("right"),
        seatbox_button: on("seatbox:button"),
        parked: matches!(
            state.as_str(),
            STATE_PARKED | STATE_HOP_ON | STATE_HOP_ON_LEARNING
        ),
        hop_on_active: state == STATE_HOP_ON,
    }
}
