//! Dev-only offscreen capture for visual regression checks.
//!
//! Renders one `Dashboard` screen with the Slint **software renderer** into an
//! RGB8 buffer and writes a binary PPM. This is how the parity harness gets a
//! pixel-exact port-side frame without a windowing system, a GPU or a DRM node:
//! the renderer draws the same scene the DBC build draws, into memory.
//!
//! Not part of the device binary — the DBC build selects `linuxkms`, and this
//! bin is gated behind the host-only `desktop` feature in `Cargo.toml`.
//!
//! ```text
//! scootie-ui-capture --screen N --out FILE [--dark 0|1] [--driving 0|1]
//!                  [--road-name S] [--odometer-m N] [--blinker-state N]
//!                  [--sysinfo-page N] [--shortcut-visible 0|1]
//!                  [--shortcut-selected N]
//!                  [--notification-severity warning|error|critical|info|success|debug]
//!                  [--notification-title S] [--notification-body S]
//!                  [--notification-priority N] [--notification-kind S]
//!                  [--design-state ID] [--at-ms N]
//!                  [--map-state loading|missing|error]
//!                  [--speed-text S] [--energy-pct P] [--boot-sweep 0|1]
//!                  [--trace CSV --outdir DIR --fps N]
//! ```
//!
//! `--screen` uses the same index `main.slint` documents: 1 cluster,
//! 2 menu, 3 lock, 4 shutdown, 5 about, 6 system-info, 7 debug, 8 map, and the
//! state-driven surfaces 9 maintenance, 10 version, 11 hibernation,
//! 12 auto-lock (the harness reaches an overlay by id because the app shows it
//! from vehicle state, not navigation).
//!
//! On `--screen 1` the cluster singleton is seeded with the state the reference
//! side renders: the simulator's boot default, which is its `parked` preset
//! (`SimulatorService::loadPreset("parked")` plus `applyDefaults()`). Without
//! that seed the port would render an empty dashboard and the pair would not be
//! comparable.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use scootie_ui::notification::Severity;
use scootie_ui::design_arc::blink_level;

use slint::platform::software_renderer::{
    MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType, TargetPixel,
};
use slint::platform::{Platform, PlatformError, WindowAdapter};

slint::include_modules!();
#[path = "../navigation_preview.rs"]
mod navigation_preview;

// Reference-state seeding for the read-only screens (About / System Info /
// Debug / the shortcut menu). Kept out of this file so it stays small; see its
// module docs for where the values come from.
#[path = "../capture_seed.rs"]
mod seed;

/// Panel geometry (`main.slint`'s Window size).
const WIDTH: u32 = 480;
const HEIGHT: u32 = 480;

/// Straight (non-premultiplied) RGB8 target pixel for PPM output.
/// `slint::platform::software_renderer` exports no straight RGB8 pixel type;
/// the `blend` arithmetic matches its `Rgb8Pixel`.
#[derive(Clone, Copy, Default)]
struct Rgb8 {
    r: u8,
    g: u8,
    b: u8,
}

impl TargetPixel for Rgb8 {
    fn blend(&mut self, color: PremultipliedRgbaColor) {
        let a = (u8::MAX - color.alpha) as u16;
        self.r = (self.r as u16 * a / 255) as u8 + color.red;
        self.g = (self.g as u16 * a / 255) as u8 + color.green;
        self.b = (self.b as u16 * a / 255) as u8 + color.blue;
    }

    fn from_rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }
}

/// A platform with one offscreen window and no event loop: the harness renders
/// exactly one frame and exits.
struct CapturePlatform {
    window: Rc<MinimalSoftwareWindow>,
    /// Simulated clock, in ms since start. `--at-ms` pins it; `--trace` advances
    /// it per row. Slint animations read this through the platform trait, so a
    /// frame is rendered at an exact design time without wall-clock dependence.
    /// `None` keeps the default wall clock, so every pre-existing capture recipe
    /// behaves exactly as before.
    at_ms: Option<Rc<Cell<u64>>>,
    start: std::time::Instant,
}

impl Platform for CapturePlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.window.clone())
    }

    fn duration_since_start(&self) -> Duration {
        match &self.at_ms {
            Some(clock) => Duration::from_millis(clock.get()),
            None => self.start.elapsed(),
        }
    }
}

fn usage() -> ! {
    eprintln!(
        "usage: scootie-ui-capture --screen N --out FILE [--dark 0|1] [--driving 0|1] \
         [--design-state ID] [--at-ms N] [--speed-text S] \
         [--energy-pct P] [--boot-sweep 0|1] \
         [--map-state loading|missing|error] \
         [--trace CSV --outdir DIR --fps N] \
         [--sysinfo-page N] [--shortcut-visible 0|1] [--shortcut-selected N] \
         [--odometer-m N] [--blinker-state N]"
    );
    std::process::exit(2)
}

/// Local `HH:MM`, the same thing `ClockDisplay.qml` shows (it reads the host
/// clock). `libc` is already a dependency of this crate.
fn local_hhmm() -> String {
    // SAFETY: `time`/`localtime_r` are reentrant and the `tm` out-param is a
    // valid, fully-owned local.
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
    }
}

/// The simulator's boot default state for the shared `TopBar` status strip.
fn seed_parked_cluster(c: &Cluster) {
    c.set_battery0_pct(80);
    c.set_battery0_present(true);
    c.set_battery1_pct(75);
    c.set_battery1_present(true);
    c.set_cb_visible(true);
    c.set_cb_pct(95);
    c.set_clock_text(local_hhmm().into());
    c.set_temp_visible(true);
    // `scooter.temperature` 18.5 → Math.round → 19 (`SimulatorService` parked
    // default); the " °" suffix is composed by the Slint Text.
    c.set_temp_text("19".into());
    c.set_modem_visible(true);
    // signalQuality 75 -> floor(75/20) = 3 bars -> connected-3 -> state 5.
    c.set_modem_state(5);
    c.set_access_tech("4G".into());
}

/// Everything the map screen (8) needs for one frame.
#[cfg(feature = "map")]
struct MapSeed {
    route_index: i32,
    view2d: bool,
    zoom: f64,
    lat: f64,
    lon: f64,
    bearing: f64,
    nav: bool,
}

#[cfg(feature = "map")]
impl MapSeed {
    /// The free-driving position (`--map-lat` / `--map-lon`).
    fn lat_lon(&self) -> (f64, f64) {
        (self.lat, self.lon)
    }
}

/// route1's distance to its first maneuver: Valhalla
/// `trip.legs[0].maneuvers[0].length` = 0.107 km on Schillerstraße.
#[cfg(feature = "map")]
const ROUTE1_NEXT_MANEUVER_M: f64 = 107.0;
/// A close second maneuver widens the frame (`MultiTurnLookAheadMeters`).
#[cfg(feature = "map")]
const MULTI_TURN_LOOK_AHEAD_M: f64 = 150.0;

/// Render the map and fill the `Map` global. The C++ backend renders one
/// settled frame offline from the local mbtiles; the Slint scene draws the
/// chrome on top of it.
///
/// `--route N` loads a bundled route fixture (`assets/routes/routeN`). With
/// `--nav` it renders the navigating 3-D follow camera with dynamic zoom and
/// maneuver card; without `--nav` it renders the top-down route overview.
#[cfg(feature = "map")]
fn seed_map(ui: &Dashboard, dark: bool, s: MapSeed) {
    // The status bar shows the same fields as the cluster.
    let cluster = ui.global::<Cluster>();
    seed_parked_cluster(&cluster);

    let mbtiles = std::env::var("SCOOTIE_MAP_MBTILES")
        .unwrap_or_else(|_| "/data/maps/map.mbtiles".into());

    // The route fixture, when a route is active (`--route N`).
    let route_geojson = if s.route_index > 0 {
        let path = format!(
            "{}/../scootie-map/assets/routes/route{}.geojson",
            env!("CARGO_MANIFEST_DIR"),
            s.route_index
        );
        Some(std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path}: {e}")))
    } else {
        None
    };

    let navigating = s.nav && route_geojson.is_some();
    let route_overview = !s.nav && route_geojson.is_some();

    // Navigating follows the vehicle — parked on the route's first waypoint
    // (`SimulatorService::loadTestRoute`). The heading is held north-up while the
    // rider is stationary (`MapService::updateBearing` returns below
    // `HeadingFreezeSpeed`), and the zoom rides the distance to the next turn.
    let (v_lat, v_lon) = if navigating {
        scootie_ui::mapstate::route_start(route_geojson.as_deref().unwrap()).unwrap_or(s.lat_lon())
    } else {
        s.lat_lon()
    };

    let camera = if route_overview {
        let bbox = scootie_ui::mapstate::geojson_bbox(route_geojson.as_deref().unwrap())
            .expect("route geometry");
        scootie_ui::mapstate::overview_camera(bbox)
    } else if navigating {
        let zoom = scootie_ui::mapstate::nav_zoom(scootie_ui::mapstate::maneuver_focus_distance(
            ROUTE1_NEXT_MANEUVER_M,
            -1.0,
            MULTI_TURN_LOOK_AHEAD_M,
        ));
        scootie_ui::mapstate::dash_camera(v_lat, v_lon, zoom, 0.0, s.view2d)
    } else {
        scootie_ui::mapstate::dash_camera(s.lat, s.lon, s.zoom, s.bearing, s.view2d)
    };

    let (_style_path, url) =
        scootie_ui::mapstate::style_url(dark, s.view2d || route_overview, &mbtiles, route_geojson.as_deref());

    let (mw, mh) = scootie_ui::mapstate::VIEWPORT_PX;
    let frame = match scootie_map::render(&url, camera, mw, mh, 6000) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("scootie-ui-capture: map render failed: {e}");
            std::process::exit(5);
        }
    };

    let map = ui.global::<Map>();
    let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
        &frame.rgba,
        frame.width,
        frame.height,
    );
    map.set_map_image(slint::Image::from_rgba8(buffer));
    map.set_map_ready(true);
    map.set_vehicle_offset_y(camera.offset_y as f32);
    map.set_vehicle_pitch(camera.pitch as f32);
    map.set_route_overview(route_overview);
    map.set_view_2d(camera.pitch == 0.0);
    map.set_navigating(navigating);
    map.set_chevron_path(
        scootie_ui::mapstate::chevron_path((s.bearing - camera.bearing) as f32).into(),
    );
    map.set_has_recent_fix(true);
    map.set_eph_circle(30.0);

    if navigating {
        // The maneuver card's reference state: the attention dock's `nav` entry
        // for route1 at its start (`TurnByTurnWidget.qml`). The trip metrics are
        // the padded remaining figures the `NavigationService` publishes.
        ui.global::<DesignState>().set_road_name("Schillerstraße".into());
        map.set_speed_limit("".into());
        map.set_nav_dest_distance("6.3 km".into());
        map.set_nav_dest_time("17 min".into());
        map.set_nav_dest_eta(eta_after(16).into());
        map.set_nav_maneuver("turn-right".into());
        map.set_nav_distance("100 m".into());
        map.set_nav_instruction("Turn right onto Rückertstraße.".into());
    } else if route_overview {
        // Route overview: the chevron is hidden, the row shows the street name
        // only, and the card collapses to the destination summary.
        ui.global::<DesignState>().set_road_name("Schillerstraße".into());
        map.set_speed_limit("".into());
        map.set_nav_dest_distance("6.3 km".into());
        map.set_nav_dest_time("17 min".into());
        map.set_nav_dest_eta(eta_after(16).into());
    } else {
        map.set_speed_limit("30".into());
    }
}

/// `HH:MM` `minutes` ahead of the host clock — the banner's ETA
/// (`ClockDisplay`/`NavigationStatusBar` show wall-clock time).
#[cfg(feature = "map")]
fn eta_after(minutes: u32) -> String {
    unsafe {
        let t = libc::time(std::ptr::null_mut()) + (minutes as libc::time_t) * 60;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
    }
}

#[cfg(not(feature = "map"))]
fn seed_map() {
    eprintln!("scootie-ui-capture: the map feature is off");
    std::process::exit(5);
}


/// Seed the live dashboard from the same parked/driving data as the shared
/// status widgets. Designer reference states below remain explicitly opt-in.
fn seed_live_design(ui: &Dashboard, driving: bool) {
    let c = ui.global::<Cluster>();
    let d = ui.global::<DesignState>();
    d.set_speed_text(if driving { "15" } else { "P" }.into());
    d.set_speed_unit_visible(driving);
    d.set_energy_pct(if driving { 0.1 / 3.0 * 100.0 } else { 0.0 });
    d.set_indicator_mode("off".into());
    d.set_indicator_level(0.0);
    d.set_ambient_halo(false);
    d.set_battery_present(c.get_battery0_present());
    d.set_battery_pct(c.get_battery0_pct() as f32);
    d.set_battery_big_text(format!("{}%", c.get_battery0_pct()).into());
    d.set_battery_small_text(format!("{}%", c.get_battery1_pct()).into());
    d.set_battery_dual(c.get_battery0_present() && c.get_battery1_present());
    d.set_charging(false);
    d.set_power_text(if driving { "0.1 KW" } else { "0.0 KW" }.into());
    d.set_power_chevron(driving);
    d.set_reku_pct(0.0);
    d.set_reku_active(false);
    d.set_clock_text(c.get_clock_text());
    d.set_temperature_text(format!("{}°", c.get_temp_text()).into());
    d.set_temperature_visible(c.get_temp_visible());
    d.set_cold(false);
    d.set_bluetooth_visible(false);
    d.set_cloud_visible(false);
    d.set_modem_visible(c.get_modem_visible());
    d.set_modem_state(c.get_modem_state());
    d.set_access_tech(c.get_access_tech());
    d.set_aux_visible(false);
    d.set_cbb_visible(false);
    d.set_fault_visible(false);
    d.set_lamps_visible(false);
    d.set_engine_visible(!driving);
    d.set_hazard_visible(false);
    d.set_turtle_visible(false);
    d.set_road_layout("street".into());
    d.set_road_name("Alexanderplatz".into());
    d.set_speed_limit("30".into());
    d.set_range_text(format!("{:.0} KM", 45.0 * (c.get_battery0_pct() + c.get_battery1_pct()) as f32 / 100.0).into());
    d.set_trip_text("0.0".into());
    d.set_total_text("0.0 KM".into());
}

/// One `--design-state` seed for the cluster view-model.
struct DesignSeed {
    energy_pct: f32,
    speed_text: &'static str,
    speed_unit: bool,
    road_name: &'static str,
    speed_limit: &'static str,
    // Turn indicators: static state ("off"|"left"|"right"|"hazard"), the
    // envelope level the arrows and turn/hazard halo share, and whether the
    // static ambient spill is drawn.
    indicator_mode: &'static str,
    indicator_level: f32,
    ambient_halo: bool,
    // Battery cluster: `battery_pct` drives the ring and its state-of-charge
    // colour; `dual` draws the `²`; the small run is the second pack.
    battery_pct: f32,
    battery_big: &'static str,
    battery_small: &'static str,
    dual: bool,
    charging: bool,
    power_text: &'static str,
    power_chevron: bool,
    reku_pct: f32,
    reku_active: bool,
    // S5 top strip: the conditional AUX/CBB battery glyphs and fault lamp are
    // only shown when a problem exists (PDF p.1), so they are seeded off in
    // every normal state and on only in `fault-aux`.
    aux_visible: bool,
    cbb_visible: bool,
    fault_visible: bool,
    // S6 bottom + road row. `road_layout` is the PDF's "Layout bei
    // Straßennamen" axis: "none" | "street" | "limit" | "overspeed". The two
    // scoring states are the finals: `driving` (none) and `driving-street`
    // (street). The lamp layer is independent (off in Final_Nostreet).
    road_layout: &'static str,
    overspeed: bool,
    lamps: bool,
    range_text: &'static str,
    trip_text: &'static str,
    total_text: &'static str,
}

impl DesignSeed {
    /// The S6 defaults every state shares: the finals' values and no road row.
    fn base() -> Self {
        Self {
            energy_pct: 0.0,
            speed_text: "21",
            speed_unit: true,
            road_name: "",
            speed_limit: "",
            indicator_mode: "off",
            indicator_level: 0.0,
            ambient_halo: true,
            battery_pct: 80.0,
            battery_big: "80%",
            battery_small: "80%",
            dual: true,
            charging: false,
            power_text: "0.8 KW",
            power_chevron: true,
            reku_pct: 100.0,
            reku_active: true,
            aux_visible: false,
            cbb_visible: false,
            fault_visible: false,
            road_layout: "none",
            overspeed: false,
            lamps: false,
            range_text: "86 KM",
            trip_text: "34.0",
            total_text: "13120.0 KM",
        }
    }
}

fn design_seed(id: &str) -> DesignSeed {
    let mut s = DesignSeed::base();
    match id {
        // Final_Nostreet: 21 km/h, energy ring at rest, no road row, the
        // control-lamp layer off, the upper one-line range row. Both finals
        // carry the left turn arrow at full opacity and their static green
        // spill; the blink envelope is not visible in a still, so the level is
        // 1 and `ambient-halo` stays on (S7).
        "driving" => {
            s.indicator_mode = "left";
            s.indicator_level = 1.0;
        }
        // Final_Street: same frame plus the road pill + sign, the two-line
        // range row and the three warning lamps. The address is the reference
        // run (masked, geometry-gated).
        "driving-street" => {
            s.road_name = "Marie-Elisabeth-von-Humboldt-Straße";
            s.speed_limit = "50";
            s.road_layout = "street";
            s.lamps = true;
            s.indicator_mode = "left";
            s.indicator_level = 1.0;
        }
        // S7 indicator states (video f272/f580). They model the video, whose
        // blink has no ambient spill: the measured turn/hazard halo replaces
        // `halo.png`. Values are the oracle frame's: 26/22 km/h, `+0.8 KW`,
        // 50 % pack, no `²`; the hazard frame shows the three warning lamps.
        "left" => {
            s.indicator_mode = "left";
            s.indicator_level = 1.0;
            s.ambient_halo = false;
            s.speed_text = "26";
            s.battery_pct = 50.0;
            s.battery_big = "50%";
            s.dual = false;
            s.power_text = "+0.8 KW";
            s.power_chevron = false;
        }
        "right" => {
            s.indicator_mode = "right";
            s.indicator_level = 1.0;
            s.ambient_halo = false;
            s.speed_text = "26";
            s.battery_pct = 50.0;
            s.battery_big = "50%";
            s.dual = false;
            s.power_text = "+0.8 KW";
            s.power_chevron = false;
        }
        "hazard" => {
            s.indicator_mode = "hazard";
            s.indicator_level = 1.0;
            s.ambient_halo = false;
            s.speed_text = "22";
            s.battery_pct = 50.0;
            s.battery_big = "50%";
            s.dual = false;
            s.power_text = "+0.8 KW";
            s.power_chevron = false;
            s.lamps = true;
        }
        // PDF p.2: "nur Speedlimit" always, upper layout, sign alone.
        "limit-only" => {
            s.speed_limit = "50";
            s.road_layout = "limit";
            s.lamps = true;
        }
        // PDF p.2: "Speedlimit nur bei Überschreitung" - the sign appears only
        // above the limit (same upper layout). 58 > 50.
        "overspeed" => {
            s.speed_text = "58";
            s.speed_limit = "50";
            s.road_layout = "overspeed";
            s.overspeed = true;
            s.lamps = true;
        }
        // The same mode below the limit: no sign at all.
        "overspeed-slow" => {
            s.speed_limit = "50";
            s.road_layout = "overspeed";
            s.lamps = true;
        }
        // Video 30-95: parked `P`, unit hidden.
        "parked" => {
            s.speed_text = "P";
            s.speed_unit = false;
            s.power_text = "0.0 KW";
            s.power_chevron = false;
            s.reku_pct = 0.0;
            s.reku_active = false;
        }
        // V5/V6 (designer boards): 25 % battery, low band orange, no reku
        // (the PDF says the bar is white when no recuperation happens).
        "low-25" => {
            s.battery_pct = 25.0;
            s.battery_big = "25%";
            s.battery_small = "100%";
            s.dual = false;
            s.power_text = "0.0 KW";
            s.power_chevron = false;
            s.reku_active = false;
        }
        // Red from 20 % (the same board geometry, value at the threshold).
        "low-20" => {
            s.battery_pct = 20.0;
            s.battery_big = "20%";
            s.battery_small = "100%";
            s.dual = false;
            s.power_text = "0.0 KW";
            s.power_chevron = false;
            s.reku_active = false;
        }
        // Video 300-400 (and 600): the M8 video form `+0.8 KW`, regen active,
        // 50 % pack, no chevron. Exercises the second static string.
        "regen" => {
            s.battery_pct = 50.0;
            s.battery_big = "50%";
            s.battery_small = "100%";
            s.dual = false;
            s.power_text = "+0.8 KW";
            s.power_chevron = false;
        }
        // Video 686-717: charging, 40 %, lightning. The brief requires the
        // blue reku bar in this state; the video's +0.8 KW reku supplies it.
        "charging" => {
            s.energy_pct = 40.0;
            s.speed_text = "0";
            s.battery_pct = 40.0;
            s.battery_big = "40%";
            s.battery_small = "100%";
            s.dual = false;
            s.charging = true;
            s.power_text = "";
            s.power_chevron = false;
        }
        // Seeded fault/aux condition: both auxiliary packs report a problem
        // and the propulsion-battery fault lamp is on; the rest is `driving`.
        "fault-aux" => {
            s.aux_visible = true;
            s.cbb_visible = true;
            s.fault_visible = true;
        }
        _ => {
            eprintln!("scootie-ui-capture: unknown --design-state {id}");
            usage()
        }
    }
    s
}

fn seed_design(ui: &Dashboard, id: &str, at_ms: Option<u64>) {
    let s = design_seed(id);
    let d = ui.global::<DesignState>();
    d.set_battery_present(true);
    d.set_clock_text("11:30".into());
    d.set_temperature_text("7°".into());
    d.set_temperature_visible(true);
    d.set_cold(true);
    d.set_bluetooth_visible(true);
    d.set_bluetooth_connected(true);
    d.set_cloud_visible(true);
    d.set_cloud_connected(true);
    d.set_modem_visible(true);
    d.set_modem_state(5);
    d.set_access_tech("4G".into());
    d.set_engine_visible(false);
    d.set_hazard_visible(false);
    d.set_turtle_visible(false);
    d.set_energy_pct(s.energy_pct);
    d.set_speed_text(s.speed_text.into());
    d.set_speed_unit_visible(s.speed_unit);
    d.set_road_name(s.road_name.into());
    d.set_speed_limit(s.speed_limit.into());
    // S7: the indicator states are animated from the simulated clock when one
    // is pinned (the 25 fps envelope replay); without a clock they render the
    // still's peak frame. `driving`/`driving-street` are always static.
    let animated = matches!(s.indicator_mode, "left" | "right" | "hazard")
        && !matches!(id, "driving" | "driving-street");
    let level = match (animated, at_ms) {
        (true, Some(ms)) => blink_level(ms),
        _ => s.indicator_level,
    };
    d.set_indicator_mode(s.indicator_mode.into());
    d.set_indicator_level(level);
    d.set_ambient_halo(s.ambient_halo);
    d.set_battery_pct(s.battery_pct);
    d.set_battery_big_text(s.battery_big.into());
    d.set_battery_small_text(s.battery_small.into());
    d.set_battery_dual(s.dual);
    d.set_charging(s.charging);
    d.set_power_text(s.power_text.into());
    d.set_power_chevron(s.power_chevron);
    d.set_reku_pct(s.reku_pct);
    d.set_reku_active(s.reku_active);
    d.set_aux_visible(s.aux_visible);
    d.set_cbb_visible(s.cbb_visible);
    d.set_fault_visible(s.fault_visible);
    d.set_road_layout(s.road_layout.into());
    d.set_overspeed(s.overspeed);
    d.set_lamps_visible(s.lamps);
    d.set_range_text(s.range_text.into());
    d.set_trip_text(s.trip_text.into());
    d.set_total_text(s.total_text.into());
}

/// First reference frame whose dial is on screen: `trace.csv` frame 28 at
/// 25 fps (`dial_present` flips 0 → 1). M2 starts when the cluster is shown.
const DESIGN_SHOW_MS: u64 = 1120;

/// Boot self-test sweep, sampled by the simulated clock. The keyframes and
/// linear interpolation live in `scootie_ui::design_arc`; the charging state
/// repeats the same 1.28 s pattern while charging.
fn sweep_energy_pct(design_state: &str, at_ms: u64) -> f32 {
    let elapsed = at_ms.saturating_sub(DESIGN_SHOW_MS);
    let phase = if design_state == "charging" {
        elapsed % scootie_ui::design_arc::BOOT_SWEEP_MS as u64
    } else {
        elapsed.min(scootie_ui::design_arc::BOOT_SWEEP_MS as u64)
    };
    scootie_ui::design_arc::sweep_pct(phase as f32)
}
/// One trace row (`--trace`). The CSV header names the columns; unknown
/// columns are ignored, so `trace.py` can grow without breaking the harness.
/// The columns the capture consumes are **required**: a trace that omits one
/// would silently replay a constant state, which is exactly the failure the
/// S1 verifier found. Absence is therefore a hard error.
struct TraceRow {
    at_ms: u64,
    energy_pct: f32,
    speed_text: String,
    road_name: String,
    speed_limit: String,
    hazard: bool,
}

fn parse_trace(path: &str) -> Vec<TraceRow> {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    let mut lines = text.lines();
    let header: Vec<&str> = lines
        .next()
        .unwrap_or_else(|| panic!("{path}: empty trace"))
        .split(',')
        .map(str::trim)
        .collect();
    let col = |name: &str| header.iter().position(|h| *h == name);
    let (c_at, c_energy, c_speed, c_road, c_limit, c_hazard) = (
        col("at_ms"),
        col("energy_pct"),
        col("speed_text"),
        col("road_name"),
        col("speed_limit"),
        col("hazard"),
    );
    for (name, at) in [
        ("at_ms", c_at),
        ("energy_pct", c_energy),
        ("speed_text", c_speed),
        ("road_name", c_road),
        ("speed_limit", c_limit),
        ("hazard", c_hazard),
    ] {
        if at.is_none() {
            panic!("{path}: trace header lacks required column `{name}` (header: {header:?})");
        }
    }
    let mut rows = Vec::new();
    for (i, line) in lines.enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let f: Vec<&str> = line.split(',').collect();
        let get = |c: Option<usize>| c.and_then(|i| f.get(i)).map(|s| s.trim()).unwrap_or("");
        let at_ms = get(c_at)
            .parse()
            .unwrap_or_else(|_| panic!("{path}:{}: bad at_ms", i + 2));
        let energy = get(c_energy);
        let energy_pct = if energy.is_empty() {
            0.0
        } else {
            energy
                .parse()
                .unwrap_or_else(|_| panic!("{path}:{}: bad energy_pct {energy:?}", i + 2))
        };
        rows.push(TraceRow {
            at_ms,
            energy_pct,
            speed_text: get(c_speed).to_string(),
            road_name: get(c_road).to_string(),
            speed_limit: get(c_limit).to_string(),
            hazard: get(c_hazard) == "1" || get(c_hazard).eq_ignore_ascii_case("true"),
        });
    }
    rows
}

fn apply_trace(ui: &Dashboard, row: &TraceRow) {
    let d = ui.global::<DesignState>();
    d.set_energy_pct(row.energy_pct);
    // Digits swap cleanly between frames with no vertical displacement, so a
    // trace row just sets its settled text.
    d.set_speed_text(row.speed_text.as_str().into());
    d.set_road_name(row.road_name.as_str().into());
    d.set_speed_limit(row.speed_limit.as_str().into());
    // S6 layout axis: a named street uses the pill layout, a bare limit the
    // upper one (the video carries neither, so its rows select `none`).
    d.set_road_layout(if row.road_name.is_empty() { "none" } else { "street" }.into());
    d.set_indicator_mode(if row.hazard { "hazard" } else { "off" }.into());
    d.set_indicator_level(1.0);
}

fn write_ppm(out: &str, buffer: &[Rgb8]) {
    let mut ppm = Vec::with_capacity((WIDTH * HEIGHT * 3 + 32) as usize);
    ppm.extend_from_slice(format!("P6\n{WIDTH} {HEIGHT}\n255\n").as_bytes());
    for p in buffer {
        ppm.extend_from_slice(&[p.r, p.g, p.b]);
    }
    std::fs::write(out, ppm).unwrap_or_else(|e| panic!("write {out}: {e}"));
}

fn main() {
    // The host side of the startup split (the device's markers are in the
    // linuxkms backend and `scootie-ui`): same component, same embedded faces,
    // same layout, only the renderer differs (software, offscreen). It makes
    // the font-registration and paint halves measurable without a DRM node.
    let started = std::time::Instant::now();
    let mut screen: i32 = 1;
    let mut out: Option<String> = None;
    let mut dark = true;
    let mut map_state: Option<String> = None;
    let mut navigation_preview = false;
    let mut driving = false;
    let mut sysinfo_page: i32 = 0;
    let mut shortcut_visible = false;
    let mut shortcut_selected: i32 = 0;
    // The attention dock: a severity picks the kind/priority and the canonical
    // title/body for simulator notifications; explicit flags override them.
    let mut notif_visible = false;
    let mut notif_severity: Option<Severity> = None;
    let mut notif_title: Option<String> = None;
    let mut notif_body: Option<String> = None;
    let mut notif_priority: Option<i32> = None;
    let mut notif_kind: Option<String> = None;
    // Map screen (8) state.
    let mut route_index: i32 = 0;
    let mut map2d = false;
    let mut map_zoom: f64 = 17.0;
    let mut map_lat: f64 = 52.520008;
    let mut map_lon: f64 = 13.404954;
    let mut map_bearing: f64 = 0.0;
    let mut nav = false;
    let mut odometer_m: Option<i64> = None;
    // The blinker overlay's `vehicleStore.blinkerState` (1 left, 2 right; the
    // overlay only paints for those, `BlinkerOverlay.qml`).
    let mut blinker_state: Option<i32> = None;
    // A run-time string for the cluster's road-name label, the way a street
    // name arrives from the bus — the vehicle's accented-glyph proof.
    let mut road_name: Option<String> = None;
    // Cluster design capture options: `--design-state` selects screen 27 and
    // seeds `DesignState`; `--at-ms` pins the simulated clock; `--trace`
    // replays a CSV, one PPM per row.
    let mut design_state: Option<String> = None;
    let mut at_ms: Option<u64> = None;
    let mut speed_text: Option<String> = None;
    // S3: the value arc's input and the M2 replay switch. `--energy-pct`
    // overrides the state preset; `--boot-sweep` runs the measured self-test
    // from the simulated clock instead.
    let mut energy_pct: Option<f32> = None;
    let mut boot_sweep = false;
    let mut trace: Option<String> = None;
    let mut outdir: Option<String> = None;
    let mut fps: u32 = 25;

    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut value = || args.next().unwrap_or_else(|| usage());
        match a.as_str() {
            "--screen" => screen = value().parse().unwrap_or_else(|_| usage()),
            "--navigation-preview" => { navigation_preview = true; screen = 8; },
            "--out" => out = Some(value()),
            "--dark" => dark = value() != "0",
            "--driving" => driving = value() != "0",
            "--sysinfo-page" => sysinfo_page = value().parse().unwrap_or_else(|_| usage()),
            "--shortcut-visible" => shortcut_visible = value() != "0",
            "--shortcut-selected" => {
                shortcut_selected = value().parse().unwrap_or_else(|_| usage())
            }
            "--notification-visible" => notif_visible = value() != "0",
            "--notification-severity" => {
                let v = value();
                notif_severity = Some(match v.as_str() {
                    "info" => Severity::Info,
                    "success" => Severity::Success,
                    "warning" => Severity::Warning,
                    "error" => Severity::Error,
                    "critical" => Severity::Critical,
                    "debug" => Severity::Debug,
                    _ => usage(),
                });
                notif_visible = true;
            }
            "--notification-title" => notif_title = Some(value()),
            "--notification-body" => notif_body = Some(value()),
            "--notification-priority" => {
                notif_priority = Some(value().parse().unwrap_or_else(|_| usage()))
            }
            "--notification-kind" => notif_kind = Some(value()),
            "--route" => route_index = value().parse().unwrap_or_else(|_| usage()),
            "--map-2d" => map2d = value() != "0",
            "--map-state" => {
                let state = value();
                if !matches!(state.as_str(), "loading" | "missing" | "error") { usage(); }
                map_state = Some(state);
            }
            "--map-zoom" => map_zoom = value().parse().unwrap_or_else(|_| usage()),
            "--map-lat" => map_lat = value().parse().unwrap_or_else(|_| usage()),
            "--map-lon" => map_lon = value().parse().unwrap_or_else(|_| usage()),
            "--map-bearing" => map_bearing = value().parse().unwrap_or_else(|_| usage()),
            "--nav" => nav = value() != "0",
            "--odometer-m" => odometer_m = Some(value().parse().unwrap_or_else(|_| usage())),
            "--blinker-state" => {
                blinker_state = Some(value().parse().unwrap_or_else(|_| usage()))
            }
            "--road-name" => road_name = Some(value()),
            "--design-state" => design_state = Some(value()),
            "--at-ms" => at_ms = Some(value().parse().unwrap_or_else(|_| usage())),
            "--speed-text" => speed_text = Some(value()),
            "--energy-pct" => {
                energy_pct = Some(value().parse().unwrap_or_else(|_| usage()))
            }
            "--boot-sweep" => boot_sweep = value() != "0",
            "--trace" => trace = Some(value()),
            "--outdir" => outdir = Some(value()),
            "--fps" => fps = value().parse().unwrap_or_else(|_| usage()),
            _ => usage(),
        }
    }
    if design_state.is_some() {
        screen = 27;
    }
    if (energy_pct.is_some() || boot_sweep) && design_state.is_none() {
        eprintln!("scootie-ui-capture: --energy-pct/--boot-sweep need --design-state");
        usage();
    }
    if boot_sweep && at_ms.is_none() {
        eprintln!("scootie-ui-capture: --boot-sweep needs --at-ms (the simulated clock)");
        usage();
    }
    if let Some(id) = &design_state {
        eprintln!("scootie-ui-capture: --design-state {id}");
    }
    eprintln!(
        "scootie-ui-capture: clock {}",
        match (&trace, at_ms) {
            (Some(_), _) => "simulated per trace row".to_string(),
            (None, Some(v)) => format!("--at-ms {v}"),
            (None, None) => "wall-clock (default)".to_string(),
        }
    );
    if let Some(path) = &trace {
        eprintln!("scootie-ui-capture: --trace {path} --fps {fps}");
    }
    if trace.is_none() && out.is_none() {
        usage();
    }

    // A simulated clock exists only when asked for; `--trace` implies it.
    let clock = if trace.is_some() || at_ms.is_some() {
        Some(Rc::new(Cell::new(at_ms.unwrap_or(0))))
    } else {
        None
    };
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(CapturePlatform {
        window: window.clone(),
        at_ms: clock.clone(),
        start: started,
    }))
    .expect("Slint platform already set");

    let ui = Dashboard::new().expect("Dashboard component");
    eprintln!(
        "scootie-ui-capture: fonts registered after {} ms",
        started.elapsed().as_millis()
    );
    ui.set_screen(screen);
    ui.global::<Theme>().set_dark(dark);
    // `ui.set_shortcut_visible` is deferred to after the backdrop sample below:
    // the overlay must not be in the item tree when its own backdrop is taken.
    // Screens that show the cluster, alone or behind an overlay/menu, plus the
    // batch-4 content screens whose top status bar is the `TopBar` over the
    // `Cluster` global. Screen 8 (map) seeds itself; screen 0 draws only the
    // backdrop (no boot surface exists).
    if screen != 0 {
        let cluster = ui.global::<Cluster>();
        seed_parked_cluster(&cluster);
        seed_live_design(&ui, driving);
    }
    if let Some(id) = &design_state {
        seed_design(&ui, id, at_ms);
        // A pinned frame may override the seeded speed text (the per-frame
        // replay of the trace rows).
        if let Some(text) = &speed_text {
            ui.global::<DesignState>().set_speed_text(text.as_str().into());
        }
        // Energy-output arc input: `--boot-sweep` replays the self-test sweep
        // from the simulated clock; otherwise `--energy-pct` pins the endpoint.
        if boot_sweep {
            let now = at_ms.unwrap_or_else(|| usage());
            // Before the cluster is shown the arc keeps the seed state (the
            // dial is not on screen yet, as in the reference's splash frames).
            if now >= DESIGN_SHOW_MS {
                ui.global::<DesignState>()
                    .set_energy_pct(sweep_energy_pct(id, now));
            }
        } else if let Some(p) = energy_pct {
            ui.global::<DesignState>().set_energy_pct(p);
        }
    }
    if let Some(state) = map_state {
        let map = ui.global::<Map>();
        map.set_map_ready(false);
        map.set_loading_phase((at_ms.unwrap_or(400) % 1600) as f32 / 1600.0);
        map.set_load_error(match state.as_str() {
            "missing" => "Map not installed",
            "error" => "Map could not load",
            _ => "",
        }.into());
    } else if navigation_preview {
        navigation_preview::seed(&ui);
    } else if screen == 8 {
        #[cfg(feature = "map")]
        seed_map(
            &ui,
            dark,
            MapSeed {
                route_index,
                view2d: map2d,
                zoom: map_zoom,
                lat: map_lat,
                lon: map_lon,
                bearing: map_bearing,
                nav,
            },
        );
        #[cfg(not(feature = "map"))]
        {
            let _ = (route_index, map2d, map_zoom, map_lat, map_lon, map_bearing, nav);
            seed_map();
        }
    }
    // The read-only screens render seeded reference state (see `seed`).
    match screen {
        2 => seed::seed_menu(&ui),
        5 => seed::seed_about(&ui),
        6 => seed::seed_system_info(&ui, sysinfo_page),
        7 => seed::seed_debug(&ui),
        9 => seed::seed_maintenance(&ui),
        10 => seed::seed_version(&ui),
        11 => seed::seed_hibernation(&ui),
        12 => seed::seed_autolock(&ui),
        13..=26 => seed::seed_s4(&ui),
        _ => {}
    }
    if shortcut_visible {
        seed::seed_shortcut(&ui, shortcut_selected);
    }

    // `--odometer-m`: the cluster's `Total` derives from the ECU odometer, so a
    // non-zero value exercises `viewmodel::total_text` rather than the seeded "0.0".
    if let Some(m) = odometer_m {
        let total = scootie_ui::viewmodel::total_text(m);
        ui.global::<DesignState>().set_total_text(format!("{total} KM").into());
    }

    // Applied last so it overrides the seeded name on any screen that shows it.
    if let Some(name) = road_name {
        ui.global::<DesignState>().set_road_layout(if name.is_empty() { "none" } else { "street" }.into());
        ui.global::<DesignState>().set_road_name(name.into());
    }

    // `--blinker-state`: the turn state the overlay paints for; without it the
    // overlay stays off.
    if let Some(state) = blinker_state {
        ui.global::<S4>().set_blinker_state(state);
        let d = ui.global::<DesignState>();
        d.set_indicator_mode(match state { 1 => "left", 2 => "right", 3 => "hazard", _ => "off" }.into());
        d.set_indicator_level(if state == 0 { 0.0 } else { blink_level(at_ms.unwrap_or(500)) });
        d.set_ambient_halo(false);
    }

    if notif_visible {
        // Canonical title/body from the simulator driver unless overridden.
        let (def_title, def_body) = scootie_ui::sim::notification_payload(notif_severity);
        let severity = notif_severity.unwrap_or(Severity::Info);
        ui.set_notification_visible(true);
        ui.set_notification_title(notif_title.as_deref().unwrap_or(def_title).into());
        ui.set_notification_body(notif_body.as_deref().unwrap_or(def_body).into());
        ui.set_notification_priority(
            notif_priority
                .or_else(|| notif_severity.map(|s| s.priority()))
                .unwrap_or_else(|| severity.priority()),
        );
        ui.set_notification_kind(
            notif_kind
                .clone()
                .or_else(|| notif_severity.map(|s| s.kind().to_string()))
                .unwrap_or_else(|| severity.kind().to_string())
                .into(),
        );
    }

    window.set_size(slint::PhysicalSize::new(WIDTH, HEIGHT));

    // The shortcut panel uses a sampled blurred backdrop; the main menu is a
    // lightweight overlay over the live base view.
    if shortcut_visible {
        ui.set_screen(1);
        if let Some(b) =
            scootie_ui::backdrop::capture(ui.window(), scootie_ui::backdrop::SHORTCUT_SIGMA)
        {
            ui.global::<ShortcutMenu>().set_backdrop(b);
        }
        ui.set_screen(screen);
    }

    // The shortcut overlay goes up after its backdrop has been sampled (see the
    // block above), exactly as the running binary raises it after the sample.
    ui.set_shortcut_visible(shortcut_visible);

    ui.show().expect("map the offscreen window");

    let mut buffer = vec![Rgb8::default(); (WIDTH * HEIGHT) as usize];
    if let Some(trace_path) = &trace {
        let dir = outdir.unwrap_or_else(|| panic!("--trace needs --outdir"));
        std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("create {dir}: {e}"));
        let rows = parse_trace(trace_path);
        for (i, row) in rows.iter().enumerate() {
            if let Some(c) = &clock {
                c.set(row.at_ms);
            }
            if design_state.is_some() {
                apply_trace(&ui, row);
            }
            window.request_redraw();
            let drawn = window.draw_if_needed(|renderer| {
                renderer.render(&mut buffer, WIDTH as usize);
            });
            if !drawn {
                eprintln!("scootie-ui-capture: nothing was drawn for trace row {i}");
                std::process::exit(1);
            }
            write_ppm(&format!("{dir}/{i:04}.ppm"), &buffer);
        }
        eprintln!(
            "scootie-ui-capture: {} trace frames at {} fps (simulated clock, no DRM)",
            rows.len(),
            fps
        );
        return;
    }

    window.request_redraw();
    let drawn = window.draw_if_needed(|renderer| {
        renderer.render(&mut buffer, WIDTH as usize);
    });
    if !drawn {
        eprintln!("scootie-ui-capture: nothing was drawn for screen {screen}");
        std::process::exit(1);
    }
    eprintln!(
        "scootie-ui-capture: first paint after {} ms",
        started.elapsed().as_millis()
    );
    write_ppm(&out.unwrap(), &buffer);
}

#[cfg(test)]
#[path = "../../tests/unit/bin/scootie-ui-capture.rs"]
mod tests;
