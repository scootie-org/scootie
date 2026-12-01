use super::*;

#[test]
fn follows_distance_through_duplicates_and_a_turn() {
    let route = SimRoute::from_geojson(
        r#"{"type":"LineString","coordinates":[[0,0],[0,0],[0.001,0],[0.001,0.001]]}"#,
    )
    .unwrap();
    let halfway = route.position(route.length_m() / 4.0);
    assert!((halfway.1 - 0.0005).abs() < 0.000001);
    assert!((halfway.2 - 90.0).abs() < 0.001);
    let after_turn = route.position(route.length_m() * 0.75);
    assert!((after_turn.0 - 0.0005).abs() < 0.000001);
    assert!(after_turn.2.abs() < 0.001);
    assert_eq!(route.position(1e9), (0.001, 0.001, 0.0));
}

#[test]
fn rejects_bad_or_stationary_routes_and_loads_the_real_fixture() {
    for source in [
        "{}",
        r#"{"type":"LineString","coordinates":[[0,0],[0,0]]}"#,
        r#"{"type":"LineString","coordinates":[[0,0],[0,91]]}"#,
    ] {
        assert!(SimRoute::from_geojson(source).is_err());
    }
    let route = SimRoute::berlin();
    assert!(route.length_m() > 5_000.0);
    let (lat, lon, _) = route.position(0.0);
    assert_eq!((lat, lon), (52.50993, 13.305006));
}

#[test]
fn real_maneuvers_advance_at_shape_indices() {
    let route = SimRoute::berlin();
    let start = route.progress(0.0);
    assert_eq!(start.road, "Schillerstraße");
    assert_eq!(start.next_street, "Rückertstraße");
    assert_eq!(start.kind, "turn-right");
    assert!((start.maneuver_m - 107.0).abs() < 2.0);
    let before_turn = route.progress(start.maneuver_m - 10.0);
    assert!((before_turn.maneuver_m - 10.0).abs() < 0.001);
    let after_turn = route.progress(start.maneuver_m + 1.0);
    assert_eq!(after_turn.road, "Rückertstraße");
    assert_eq!(after_turn.next_street, "Bismarckstraße");
    assert!(after_turn.remaining_m < start.remaining_m);
    let arrived = route.progress(route.length_m());
    assert_eq!(arrived.kind, "arrive");
    assert_eq!(arrived.maneuver_m, 0.0);
    assert_eq!(arrived.remaining_m, 0.0);
}
