use super::*;

#[test]
fn camera_interpolation_takes_short_heading_wrap_and_stays_between_fixes() {
    let from = dash_camera(52.0, 13.0, 16.0, 359.0, false);
    let to = dash_camera(52.1, 13.2, 17.0, 1.0, false);
    let middle = interpolate_camera(from, to, 0.5);
    assert_eq!(middle.bearing, 0.0);
    assert!((middle.lat - 52.05).abs() < 1e-9);
    assert!((middle.lon - 13.1).abs() < 1e-9);
    assert_eq!(interpolate_camera(from, to, 1.0), to);
}

#[test]
fn three_d_camera_is_pitched_and_two_d_is_flat() {
    let c = dash_camera(52.52, 13.40, 17.0, 30.0, false);
    assert_eq!(
        c.pitch, 60.0,
        "normal follow view uses the dashboard's default tilt"
    );
    assert_eq!(dash_camera(52.52, 13.40, ZOOM_MIN, 0.0, false).pitch, 60.0);
    assert_eq!(dash_camera(52.52, 13.40, ZOOM_MAX, 0.0, false).pitch, 55.0);
    assert_eq!(c.bearing, 30.0);
    assert_eq!(c.offset_y, 60.0);
    let c2 = dash_camera(52.52, 13.40, 17.0, 30.0, true);
    assert_eq!(c2.pitch, 0.0);
    assert_eq!(c2.bearing, 0.0);
    assert_eq!(c2.offset_y, 0.0);
}

#[test]
fn navigating_zoom_follows_the_distance_to_the_next_maneuver() {
    // The reference frame: 107 m to the Rückertstraße turn (route1).
    let z = nav_zoom(107.0);
    assert!((z - 17.19).abs() < 0.02, "zoom {z}");
    assert_eq!(nav_zoom(10.0), ZOOM_MAX);
    assert_eq!(nav_zoom(5000.0), ZOOM_MIN);
    // Monotonic: nearer maneuver -> closer camera.
    assert!(nav_zoom(100.0) > nav_zoom(400.0));
}

#[test]
fn a_close_second_maneuver_widens_the_frame() {
    assert_eq!(maneuver_focus_distance(107.0, 266.0, 150.0), 107.0);
    assert_eq!(maneuver_focus_distance(60.0, 130.0, 150.0), 130.0);
    assert_eq!(maneuver_focus_distance(60.0, -1.0, 150.0), 60.0);
}

#[test]
fn route_start_is_the_first_coordinate_pair() {
    let gj = std::fs::read_to_string(format!(
        "{}/../scootie-map/assets/routes/route1.geojson",
        env!("CARGO_MANIFEST_DIR")
    ))
    .expect("route fixture");
    let (lat, lon) = route_start(&gj).expect("start");
    // C-burg → Moabit starts on Schillerstraße.
    assert!((lat - 52.50993).abs() < 1e-6, "lat {lat}");
    assert!((lon - 13.305006).abs() < 1e-6, "lon {lon}");
    assert_eq!(route_start("{}"), None);
}

#[test]
fn overview_is_flat_north_up_and_clamped() {
    let c = overview_camera((52.509868, 13.303147, 52.526098, 13.367951));
    assert_eq!(c.pitch, 0.0);
    assert_eq!(c.bearing, 0.0);
    assert_eq!(c.offset_y, 0.0);
    assert!(c.zoom >= 9.0 && c.zoom <= 15.0, "zoom {}", c.zoom);
    assert!((c.lat - 52.517983).abs() < 1e-4);
}

#[test]
fn overview_keeps_route_corners_inside_the_circle() {
    // A diagonal route can fit a square viewport while its endpoints sit
    // outside the circular crop. Check the actual projected radius.
    let bbox = (52.50, 13.30, 52.54, 13.37);
    let camera = overview_camera(bbox);
    let world_px = 256.0 * 2f64.powf(camera.zoom);
    let mercator_y = |lat: f64| {
        (std::f64::consts::FRAC_PI_4 + lat.to_radians() / 2.0)
            .tan()
            .ln()
    };
    for (lat, lon) in [(bbox.0, bbox.1), (bbox.2, bbox.3)] {
        let dx = (lon - camera.lon) / 360.0 * world_px;
        let dy = (mercator_y(lat) - mercator_y(camera.lat)) / std::f64::consts::TAU * world_px;
        assert!(
            dx.hypot(dy) < VIEWPORT_PX.0 as f64 / 2.0,
            "route corner outside circle: ({dx}, {dy})"
        );
    }
}

#[test]
fn bbox_parses_lon_lat_array() {
    let gj = r#"{"type":"FeatureCollection","features":[{"geometry":{"type":"LineString","coordinates":[[13.305,52.51],[13.368,52.526]]}}]}"#;
    let b = geojson_bbox(gj).unwrap();
    assert!((b.1 - 13.305).abs() < 1e-9 && (b.3 - 13.368).abs() < 1e-9);
    assert!((b.0 - 52.51).abs() < 1e-9 && (b.2 - 52.526).abs() < 1e-9);
}

#[test]
fn chevron_is_notched_dart() {
    assert_eq!(
        chevron_path(0.0),
        "M 12.000 2.000 L 20.000 20.000 L 12.000 15.000 L 4.000 20.000 Z"
    );
    assert_eq!(
        chevron_right_path(0.0),
        "M 12.000 2.000 L 20.000 20.000 L 12.000 15.000 Z"
    );
    // A heading 55° clockwise from the map bearing moves the top point right.
    let p55 = chevron_path(55.0);
    assert!(p55.starts_with("M 20.192 6.264"), "{p55}");
    let r55 = chevron_right_path(55.0);
    assert!(r55.starts_with("M 20.192 6.264"), "{r55}");
}
