//! Scootie's offline map styles (`mapdark`/`maplight`), with a charcoal/blue
//! dark palette matching the cluster.
//!
//! The style JSON templates are checked in pre-composed — the only dynamic
//! inputs are the mbtiles path and the live route geometry, substituted here.
//! Keeping style composition out of the Rust binary avoids a JSON dependency
//! and parse overhead at startup; the four variants are embedded strings.
//!
//! Style structure:
//! * the vector source uses `mbtiles://<path>` with `maxzoom: 14` (offline
//!   tiles, no network dependency);
//! * traffic raster sources/layers and sprites are omitted;
//! * no glyph directory is shipped on the device, so `symbol` layers are
//!   omitted;
//! * the 2-D variants flatten `fill-extrusion` layers to `fill`, while the 3-D
//!   variants keep building extrusions;
//! * the route is a `geojson` source with `route-border`/`route-fill` layers
//!   inserted before the buildings layer so extrusions occlude it.

const DARK_3D: &str = include_str!("../assets/styles/mapdark-3d.json");
const DARK_2D: &str = include_str!("../assets/styles/mapdark-2d.json");
const LIGHT_3D: &str = include_str!("../assets/styles/maplight-3d.json");
const LIGHT_2D: &str = include_str!("../assets/styles/maplight-2d.json");

const MBTILES_PLACEHOLDER: &str = "{{MBTILES_PATH}}";
const ROUTE_PLACEHOLDER: &str = "{{ROUTE}}";
const EMPTY_ROUTE: &str = "{\"type\":\"FeatureCollection\",\"features\":[]}";

/// Compose the style for the given theme/2-D flags, pointing at `mbtiles_path`
/// (an absolute filesystem path — the caller need not URL-encode it) and
/// embedding `route_geojson` (a GeoJSON FeatureCollection, or `None`).
pub fn compose(dark: bool, view2d: bool, mbtiles_path: &str, route_geojson: Option<&str>) -> String {
    let template = match (dark, view2d) {
        (true, false) => DARK_3D,
        (true, true) => DARK_2D,
        (false, false) => LIGHT_3D,
        (false, true) => LIGHT_2D,
    };
    template
        .replace(MBTILES_PLACEHOLDER, mbtiles_path)
        .replace(ROUTE_PLACEHOLDER, route_geojson.unwrap_or(EMPTY_ROUTE))
}

/// Write a composed style to a temp file and return its `file://` URL, the form
/// `SlintMapLibre::setStyleUrl` accepts.
pub fn write_temp_style(json: &str, tag: &str) -> std::io::Result<(std::path::PathBuf, String)> {
    let mut path = std::env::temp_dir();
    path.push(format!("scootie-map-style-{tag}.json"));
    std::fs::write(&path, json)?;
    let url = format!("file://{}", path.display());
    Ok((path, url))
}

#[cfg(test)]
#[path = "../tests/unit/style.rs"]
mod tests;
