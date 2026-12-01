use super::*;

#[test]
fn offline_source_is_mbtiles_z13_and_no_network() {
    let s = compose(true, false, "/run/maps/map.mbtiles", None);
    assert!(s.contains("mbtiles:///run/maps/map.mbtiles"));
    assert!(s.contains("\"maxzoom\":13"));
    // no remote tile URL, no traffic raster, no sprite, no glyphs
    assert!(!s.contains("https://tiles.versatiles.org"));
    assert!(!s.contains("google-traffic"));
    assert!(!s.contains("\"sprite\""));
    assert!(!s.contains("\"glyphs\""));
}

#[test]
fn lean_layers_omit_buildings_land_and_ditches_but_keep_motorways_and_water() {
    for (dark, view2d) in [(true, false), (true, true), (false, false), (false, true)] {
        let s = compose(dark, view2d, "/m.mbtiles", None);
        assert!(!s.contains("building-compat"));
        assert!(!s.contains("\"source-layer\":\"land\""));
        assert!(!s.contains("water_lines_ditch"));
        assert!(!s.contains("water_lines_stream"));
        assert!(s.contains("\"id\":\"major-roads\""));
        assert!(s.contains("\"motorway\""));
        assert!(s.contains("\"trunk\""));
        assert!(s.contains("\"id\":\"minor-roads\""));
        assert!(s.contains("\"water_polygons\""));
        assert!(s.contains("\"id\":\"water_lines_river\""));
    }
}

#[test]
fn route_is_embedded_above_roads() {
    let gj = "{\"type\":\"FeatureCollection\",\"features\":[{\"type\":\"Feature\",\"geometry\":{\"type\":\"LineString\",\"coordinates\":[[1,2],[3,4]]}}]}";
    let s = compose(true, false, "/m.mbtiles", Some(gj));
    assert!(s.contains("\"coordinates\":[[1,2],[3,4]]"));
    let major_roads = s.find("\"id\":\"major-roads\"").unwrap();
    let route_border = s.find("\"id\":\"route-border\"").unwrap();
    let route_fill = s.find("\"id\":\"route-fill\"").unwrap();
    assert!(major_roads < route_border && route_border < route_fill);
}
