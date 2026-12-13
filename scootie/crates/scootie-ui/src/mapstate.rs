//! Map-screen state: camera math and offline style composition.
//!
//! Pure and separate from the Slint views so it can be asserted without a
//! renderer (`tests/`), and so the capture bin and the device service compute
//! the same numbers.

use scootie_map::{style, Camera};

/// Minimum dashboard map camera zoom level.
pub const ZOOM_MIN: f64 = 16.0;
pub use scootie_map::{ZOOM_DEFAULT, ZOOM_MAX};
/// Render at the circular dial's native size; the Slint viewport crops the
/// square to a circle without stretching the map or its labels.
pub const VIEWPORT_PX: (u32, u32) = (300, 300);
/// Leave more road ahead of the vehicle in the circular 3-D viewport.
pub const VEHICLE_OFFSET_PX: f64 = 60.0;
/// Berlin Alexanderplatz — the fallback when there is no GPS fix.
pub const FALLBACK: (f64, f64) = (52.520008, 13.404954);

/// Blend native camera positions between GPS updates, turning through the
/// shortest heading difference (359°→1° must not spin around the map).
pub fn interpolate_camera(from: Camera, to: Camera, fraction: f64) -> Camera {
    let t = fraction.clamp(0.0, 1.0);
    let blend = |a: f64, b: f64| a + (b - a) * t;
    let bearing_delta = (to.bearing - from.bearing + 180.0).rem_euclid(360.0) - 180.0;
    Camera {
        lat: blend(from.lat, to.lat),
        lon: blend(from.lon, to.lon),
        zoom: blend(from.zoom, to.zoom),
        pitch: blend(from.pitch, to.pitch),
        bearing: (from.bearing + bearing_delta * t).rem_euclid(360.0),
        offset_y: blend(from.offset_y, to.offset_y),
    }
}

/// The 3-D dashboard camera while moving/free-driving: zoom in the 16–17.5
/// band (tilt riding the zoom), following GPS course, vehicle below centre.
/// The 2-D mode stays flat and north-up.
pub fn dash_camera(lat: f64, lon: f64, zoom: f64, bearing: f64, view2d: bool) -> Camera {
    let zoom = zoom.clamp(ZOOM_MIN, ZOOM_MAX);
    Camera {
        lat,
        lon,
        zoom,
        pitch: if view2d {
            0.0
        } else {
            scootie_map::tilt_for_zoom(zoom)
        },
        bearing: if view2d { 0.0 } else { bearing },
        offset_y: if view2d { 0.0 } else { VEHICLE_OFFSET_PX },
    }
}

/// Rotate `(x, y)` about the centre `(12, 12)` by `deg` degrees. Slint's
/// `Path` cannot rotate, so the vehicle chevron bakes clockwise rotation into
/// its geometry here (y-down coordinate system).
fn rotate_pt(x: f64, y: f64, deg: f64) -> (f64, f64) {
    let a = deg.to_radians();
    let (s, c) = (a.sin(), a.cos());
    let (dx, dy) = (x - 12.0, y - 12.0);
    (12.0 + dx * c - dy * s, 12.0 + dx * s + dy * c)
}

/// The map vehicle chevron: a notched dart rotated by the vehicle course
/// relative to the displayed map bearing. The points in the 24x24 arrow canvas
/// are `(12,2) (20,20) (12,15) (4,20)`; `deg` is the screen rotation. The view
/// applies camera pitch separately.
pub fn chevron_path(deg: f32) -> String {
    let p = |x: f64, y: f64| rotate_pt(x, y, deg as f64);
    let (a, b, c, d) = (p(12.0, 2.0), p(20.0, 20.0), p(12.0, 15.0), p(4.0, 20.0));
    format!(
        "M {:.3} {:.3} L {:.3} {:.3} L {:.3} {:.3} L {:.3} {:.3} Z",
        a.0, a.1, b.0, b.1, c.0, c.1, d.0, d.1
    )
}

/// Right facet triangle of the two-tone map chevron, rotated in lockstep with
/// [`chevron_path`].
pub fn chevron_right_path(deg: f32) -> String {
    let p = |x: f64, y: f64| rotate_pt(x, y, deg as f64);
    let (a, b, c) = (p(12.0, 2.0), p(20.0, 20.0), p(12.0, 15.0));
    format!(
        "M {:.3} {:.3} L {:.3} {:.3} L {:.3} {:.3} Z",
        a.0, a.1, b.0, b.1, c.0, c.1
    )
}

/// Navigating camera zoom as a logarithmic function of the distance to the
/// next maneuver — `ZOOM_MAX` at ≤ 50 m, `ZOOM_MIN` at ≥ 2000 m, interpolated
/// between on `log2(dist / 50) / log2(40)`. The caller folds in close
/// upcoming maneuvers before calling.
pub fn nav_zoom(distance_to_maneuver_m: f64) -> f64 {
    const NEAR: f64 = 50.0;
    const FAR: f64 = 2000.0;
    const LOG_RANGE: f64 = 5.3219; // log2(FAR / NEAR)
    if distance_to_maneuver_m <= NEAR {
        return ZOOM_MAX;
    }
    if distance_to_maneuver_m >= FAR {
        return ZOOM_MIN;
    }
    let ratio = (distance_to_maneuver_m / NEAR).log2() / LOG_RANGE;
    (ZOOM_MAX - (ZOOM_MAX - ZOOM_MIN) * ratio).clamp(ZOOM_MIN, ZOOM_MAX)
}

/// Widen the camera focus distance to include the second maneuver when it lies
/// inside `look_ahead`, keeping a close consecutive turn in frame.
pub fn maneuver_focus_distance(first: f64, second: f64, look_ahead: f64) -> f64 {
    if second > 0.0 && second < look_ahead {
        first.max(second)
    } else {
        first
    }
}

/// The route's first `[lon,lat]` pair — where the vehicle sits when a test route
/// is loaded. `None` when the GeoJSON carries no usable geometry.
pub fn route_start(geojson: &str) -> Option<(f64, f64)> {
    let value: serde_json::Value = serde_json::from_str(geojson).ok()?;
    let mut first = None;
    visit_geojson_coords(&value, &mut |lat, lon| {
        first = Some((lat, lon));
        false
    });
    first
}

/// The route overview camera: top-down, north-up, framed to the route bounds
/// with zoom clamped to `[9, 15]`.
pub fn overview_camera(bbox: (f64, f64, f64, f64)) -> Camera {
    let (min_lat, min_lon, max_lat, max_lon) = bbox;
    let center_lat = (min_lat + max_lat) * 0.5;
    let center_lon = (min_lon + max_lon) * 0.5;

    const EARTH_RADIUS: f64 = 6_371_000.0;
    let clat = center_lat * std::f64::consts::PI / 180.0;
    let height = (max_lat - min_lat) * std::f64::consts::PI / 180.0 * EARTH_RADIUS;
    let width =
        (max_lon - min_lon) * std::f64::consts::PI / 180.0 * EARTH_RADIUS * clat.cos().max(0.01);
    // A rectangle's diagonal must fit inside the circle, including routes
    // whose opposite corners would be cropped by a width/height-only fit.
    let extent = width.hypot(height) * 1.1;
    let zoom = if extent < 1.0 {
        15.0
    } else {
        const GROUND_RES_Z0: f64 = 156_543.033_92;
        (GROUND_RES_Z0 * clat.cos().max(0.01) * VIEWPORT_PX.0 as f64 / extent)
            .log2()
            .clamp(9.0, 15.0)
    };

    Camera {
        lat: center_lat,
        lon: center_lon,
        zoom,
        pitch: 0.0,
        bearing: 0.0,
        offset_y: 0.0,
    }
}

/// Bounding box of a GeoJSON LineString/`FeatureCollection` (the route shape).
/// Returns `None` when there is no usable geometry.
pub fn geojson_bbox(geojson: &str) -> Option<(f64, f64, f64, f64)> {
    let value: serde_json::Value = serde_json::from_str(geojson).ok()?;
    let (mut min_lat, mut min_lon, mut max_lat, mut max_lon) =
        (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    let mut seen = false;
    visit_geojson_coords(&value, &mut |lat, lon| {
        min_lat = min_lat.min(lat);
        max_lat = max_lat.max(lat);
        min_lon = min_lon.min(lon);
        max_lon = max_lon.max(lon);
        seen = true;
        true
    });
    seen.then_some((min_lat, min_lon, max_lat, max_lon))
}

fn visit_coord_array(value: &serde_json::Value, f: &mut impl FnMut(f64, f64) -> bool) -> bool {
    let Some(arr) = value.as_array() else {
        return true;
    };
    if arr.len() >= 2 {
        if let (Some(lon), Some(lat)) = (arr[0].as_f64(), arr[1].as_f64()) {
            if lon.is_finite() && lat.is_finite() && lat.abs() <= 90.0 && lon.abs() <= 180.0 {
                return f(lat, lon);
            }
            return true;
        }
    }
    for elem in arr {
        if !visit_coord_array(elem, f) {
            return false;
        }
    }
    true
}

fn visit_geojson_coords(value: &serde_json::Value, f: &mut impl FnMut(f64, f64) -> bool) -> bool {
    match value {
        serde_json::Value::Array(_) => visit_coord_array(value, f),
        serde_json::Value::Object(map) => {
            if let Some(coords) = map.get("coordinates") {
                if !visit_coord_array(coords, f) {
                    return false;
                }
            }
            if let Some(geom) = map.get("geometry") {
                if !visit_geojson_coords(geom, f) {
                    return false;
                }
            }
            if let Some(geoms) = map.get("geometries").and_then(serde_json::Value::as_array) {
                for g in geoms {
                    if !visit_geojson_coords(g, f) {
                        return false;
                    }
                }
            }
            if let Some(features) = map.get("features").and_then(serde_json::Value::as_array) {
                for feat in features {
                    if !visit_geojson_coords(feat, f) {
                        return false;
                    }
                }
            }
            true
        }
        _ => true,
    }
}

/// Compose the offline style for the screen and write it to a temp file,
/// returning its `file://` URL. 3-D picks the extruded style, 2-D the flat one.
pub fn style_url(
    dark: bool,
    view2d: bool,
    mbtiles: &str,
    route: Option<&str>,
) -> std::io::Result<(std::path::PathBuf, String)> {
    let json = style::compose(dark, view2d, mbtiles, route);
    let tag = format!(
        "{}-{}",
        if dark { "dark" } else { "light" },
        if view2d { "2d" } else { "3d" }
    );
    style::write_temp_style(&json, &tag)
}

#[cfg(test)]
#[path = "../tests/unit/mapstate.rs"]
mod tests;
