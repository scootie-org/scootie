use super::*;

#[test]
fn gps_rejects_invalid_fix_and_normalizes_heading() {
    let mut cluster = Cluster::new();
    let mut h = Hash::new();
    h.insert("latitude".into(), Val::Text("NaN".into()));
    h.insert("longitude".into(), Val::Text("181".into()));
    h.insert("course".into(), Val::Text("-1".into()));
    cluster.apply(StateKey::Gps, &h);
    assert_eq!(cluster.gps_lat, None);
    assert_eq!(cluster.gps_lon, None);
    assert_eq!(cluster.gps_course, Some(359.0));
}

#[cfg(feature = "desktop")]
#[test]
fn route_snapshot_updates_and_clear_removes_the_fixture() {
    let mut cluster = Cluster::new();
    let mut h = Hash::new();
    h.insert("simulator-route".into(), Val::Text("route geometry".into()));
    h.insert("maneuver-distance-m".into(), Val::Int(106));
    h.insert("maneuver-type".into(), Val::Text("turn-right".into()));
    cluster.apply(StateKey::Navigation, &h);
    assert!(cluster.simulator_navigation.route.is_some());
    assert_eq!(cluster.simulator_navigation.maneuver_m, 106);
    h.insert("simulator-route".into(), Val::Text("".into()));
    h.insert("maneuver-distance-m".into(), Val::Int(12));
    cluster.apply(StateKey::Navigation, &h);
    assert!(cluster.simulator_navigation.route.is_none());
    assert_eq!(cluster.simulator_navigation.maneuver_m, 12);
}
