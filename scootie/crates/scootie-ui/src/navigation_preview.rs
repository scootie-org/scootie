//! Desktop-only visual fixture: a static offline MapLibre frame.
//! The simulator labels it as static; it never replaces a native map renderer.
use super::{Dashboard, Map};
use slint::ComponentHandle;

pub fn seed(ui: &Dashboard) {
    let map = ui.global::<Map>();
    match slint::Image::load_from_data(
        include_bytes!("../assets/simulator/navigation-preview.png"),
        Some("png"),
    ) {
        Ok(img) => map.set_map_image(img),
        Err(e) => eprintln!("scootie-ui: embedded navigation preview: {e}"),
    }
    map.set_map_ready(true);
    map.set_vehicle_offset_y(60.0);
    // This static fixture was rendered at 60°, independently of live policy.
    map.set_vehicle_pitch(60.0);
    map.set_view_2d(false);
    map.set_navigating(true);
    map.set_has_recent_fix(true);
    map.set_eph_circle(30.0);
    map.set_nav_maneuver("turn-right".into());
    map.set_nav_distance("100 m".into());
    map.set_nav_instruction("Rückertstraße".into());
    map.set_nav_dest_distance("5.7 km".into());
    map.set_nav_dest_time("15 min".into());
}
