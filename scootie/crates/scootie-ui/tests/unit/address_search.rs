use std::sync::Arc;

use super::*;
use crate::geocoder::{tests::sample_geocoder_bytes, Geocoder};

#[test]
fn unavailable_without_geocoder_closes_on_back_or_select() {
    let mut s = AddressSearch::new(None);
    assert_eq!(s.phase(), Phase::Unavailable);
    assert_eq!(s.view(None).mode, "unavailable");
    assert_eq!(s.on_left_long_tap(), AddressAction::Close);
    assert_eq!(s.on_right_tap(), AddressAction::Close);
}

#[test]
fn handlebar_flow_selects_city_street_house_and_starts_navigation() {
    let gc = Arc::new(Geocoder::from_bytes(sample_geocoder_bytes()).unwrap());
    let mut s = AddressSearch::new(Some(gc));

    // Only 2 cities in fixture -> lands directly in CityList (Berlin first by pop).
    assert_eq!(s.phase(), Phase::CityList);
    let v = s.view(None);
    assert_eq!(v.items[0].label, "Berlin");
    assert_eq!(v.items[1].label, "München");

    // Pick Berlin -> 3 streets -> lands in StreetList (Alexanderplatz, Hauptstraße x2).
    assert_eq!(s.on_right_tap(), AddressAction::None);
    assert_eq!(s.phase(), Phase::StreetList);
    let sv = s.view(None);
    assert_eq!(sv.items[0].label, "Alexanderplatz");
    assert_eq!(sv.items[1].subtitle, "10317");
    assert_eq!(sv.items[2].subtitle, "10827");

    // Pick Alexanderplatz -> 3 houses -> HouseList (row 0 = Street center, row 1 = "1").
    assert_eq!(s.on_right_tap(), AddressAction::None);
    assert_eq!(s.phase(), Phase::HouseList);
    s.on_left_tap(); // move to "Alexanderplatz 1"
    assert_eq!(s.on_right_tap(), AddressAction::None);
    assert_eq!(s.phase(), Phase::Confirm);

    let cv = s.view(Some(LatLng::new(52.5200, 13.4050)));
    assert_eq!(cv.confirm_primary, "Alexanderplatz 1");
    assert_eq!(cv.confirm_secondary, "10178 Berlin");
    assert!(!cv.confirm_distance.is_empty());

    // Confirm starts navigation with exact coordinates and label.
    match s.on_right_tap() {
        AddressAction::StartNavigation { lat, lon, label } => {
            assert!((lat - 52.5219).abs() < 1e-4);
            assert!((lon - 13.4132).abs() < 1e-4);
            assert_eq!(label, "Alexanderplatz 1, 10178 Berlin");
        }
        other => panic!("expected StartNavigation, got {other:?}"),
    }
}

#[test]
fn left_long_tap_steps_back_through_phases_to_close() {
    let gc = Arc::new(Geocoder::from_bytes(sample_geocoder_bytes()).unwrap());
    let mut s = AddressSearch::new(Some(gc));
    assert_eq!(s.phase(), Phase::CityList);

    // Pick Berlin -> StreetList -> pick Alexanderplatz -> HouseList -> Street center -> Confirm
    s.on_right_tap();
    s.on_right_tap();
    s.on_right_tap();
    assert_eq!(s.phase(), Phase::Confirm);

    // Step back: Confirm -> HouseList -> StreetList -> CityList -> Close
    assert_eq!(s.on_left_long_tap(), AddressAction::None);
    assert_eq!(s.phase(), Phase::HouseList);
    assert_eq!(s.on_left_long_tap(), AddressAction::None);
    assert_eq!(s.phase(), Phase::StreetList);
    assert_eq!(s.on_left_long_tap(), AddressAction::None);
    assert_eq!(s.phase(), Phase::CityList);
    assert_eq!(s.on_left_long_tap(), AddressAction::Close);
}
