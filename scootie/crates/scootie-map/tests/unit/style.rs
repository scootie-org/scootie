use super::*;

#[test]
fn offline_source_is_mbtiles_and_no_network() {
    let s = compose(true, false, "/data/maps/map.mbtiles", None);
    assert!(s.contains("mbtiles:///data/maps/map.mbtiles"));
    assert!(s.contains("\"maxzoom\":14"));
    // no remote tile URL, no traffic raster, no sprite
    assert!(!s.contains("https://tiles.versatiles.org"));
    assert!(!s.contains("google-traffic"));
    assert!(!s.contains("\"sprite\""));
    assert!(!s.contains("\"glyphs\""));
}

#[test]
fn three_d_extrudes_two_d_does_not() {
    let three = compose(true, false, "/m.mbtiles", None);
    let two = compose(true, true, "/m.mbtiles", None);
    assert!(three.contains("\"fill-extrusion\""));
    assert!(
        !two.contains("\"fill-extrusion\"") || !two.contains("\"type\":\"fill-extrusion\"")
    );
    // 2-D carries the flattened building fill
    assert!(two.contains("\"id\":\"building-compat\""));
    assert!(two.contains("\"fill-color\":\"#363D45\""));
}

#[test]
fn route_is_embedded_and_ordered_before_buildings() {
    let gj = "{\"type\":\"FeatureCollection\",\"features\":[{\"type\":\"Feature\",\"geometry\":{\"type\":\"LineString\",\"coordinates\":[[1,2],[3,4]]}}]}";
    let s = compose(true, false, "/m.mbtiles", Some(gj));
    assert!(s.contains("\"coordinates\":[[1,2],[3,4]]"));
    let route_border = s.find("\"id\":\"route-border\"").unwrap();
    let buildings = s.find("\"id\":\"building-compat\"").unwrap();
    assert!(
        route_border < buildings,
        "route must precede the buildings layer"
    );
}
