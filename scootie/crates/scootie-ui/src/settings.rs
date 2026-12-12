//! Dashboard settings keys consumed by `scootie-ui`.
//!
//! Only the keys listed in [`CONSUMED`] are read or written by the UI; keys
//! intentionally not exposed by the dashboard are documented in [`REMOVED`].

/// The hop-on unlock combo: pipe-delimited input tokens (`LB|RB|HORN|BL|BR|SBOX`).
pub const HOP_ON_COMBO: &str = "dashboard.hop-on-combo";

/// Light/dark theme switch. `"light"` selects the light palette; anything else
/// (including `"auto"`, resolved elsewhere) uses dark.
pub const THEME: &str = "dashboard.theme";

/// The shortcut menu's ordered action list: a JSON array of fixed action ids
/// and `destination:<uuid>:<icon>` tokens in display order.
pub const SHORTCUT_MENU_ITEMS: &str = "dashboard.shortcut-menu.items";

/// Map view mode: `"2d"` (or `"1"`) selects the flat, north-up view; anything
/// else selects the 3-D dashboard view (controlling both camera tilt and
/// bearing).
pub const MAP_VIEW_MODE: &str = "dashboard.map.view-mode";

/// Road row display mode: street+limit, limit only, only when overspeed, or hidden.
pub const ROAD_DISPLAY: &str = "dashboard.road-display";

/// Panel backlight mode (`auto`/`low`/`medium`/`high`), consumed by the
/// in-process [`crate::backlight`] controller.
pub const BACKLIGHT_MODE: &str = crate::backlight::bus::S_BACKLIGHT_MODE;

/// Anti-theft alarm master switch (`alarm.enabled`, userVisible in settings.capnp).
pub const ALARM_ENABLED: &str = "alarm.enabled";

/// Persistent first-setup completion flag (`scooter.onboarding-completed`).
pub const ONBOARDING_COMPLETED: &str = "scooter.onboarding-completed";

/// Every settings key `scootie-ui` consumes (reads or writes). Asserted in
/// `tests/unit.rs` to guard against accidental additions.
pub const CONSUMED: &[&str] = &[
    HOP_ON_COMBO,
    THEME,
    SHORTCUT_MENU_ITEMS,
    MAP_VIEW_MODE,
    ROAD_DISPLAY,
    BACKLIGHT_MODE,
    ALARM_ENABLED,
    ONBOARDING_COMPLETED,
];

/// Settings keys intentionally omitted from the UI, with rationale.
pub const REMOVED: &[(&str, &str)] = &[
    // --- single default cluster view ---
    (
        "dashboard.mode",
        "default-screen choice; the dashboard is the dashboard",
    ),
    // --- offline map: single vector style over map.mbtiles, 2-D/3-D via view-mode ---
    (
        "dashboard.maps-available",
        "no on-demand map assets: tiles ship in the image",
    ),
    (
        "dashboard.valhalla-url",
        "valhalla endpoint is a build constant, not an option",
    ),
    // --- screens without UI controls ---
    ("dashboard.service-mode-active", "service mode not reached"),
    (
        "dashboard.language",
        "i18n not reached in this subset (Slint @tr is the path)",
    ),
];

/// Dotted-array key families for saved/recent destinations
/// (`dashboard.saved-locations.N.*`, etc.), intentionally not used by the UI
/// because the dashboard keeps no destination list.
pub const REMOVED_FAMILIES: &[&str] = &[
    "dashboard.recent-destinations.",
    "dashboard.saved-locations.",
];

/// Does `scootie-ui` read or write `key`?
pub fn consumes(key: &str) -> bool {
    CONSUMED.contains(&key)
}
