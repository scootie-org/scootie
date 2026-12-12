use super::*;
// ---------------------------------------------------------- destinations --

fn save(settings: &mut Hash, req: &str) -> Result<serde_json::Value, String> {
    let bytes = destination_call(
        settings,
        &method(DEST_CHANNEL, "destination.save"),
        req.as_bytes(),
    )?;
    Ok(serde_json::from_slice(&bytes).unwrap())
}

#[test]
fn destination_saves_allocate_slots_and_assign_uuids() {
    let mut settings = Hash::new();
    let first = save(
        &mut settings,
        r#"{"latitude":52.5,"longitude":13.4,"label":"Home"}"#,
    )
    .unwrap();
    assert_eq!(first["id"], 0);
    let uuid = first["uuid"].as_str().unwrap();
    assert!(valid_uuid(uuid));
    assert_eq!(
        setting(&settings, "dashboard.saved-locations.0.latitude"),
        "52.5000000"
    );
    assert_eq!(setting(&settings, "dashboard.saved-locations.0.uuid"), uuid);

    let second = save(
        &mut settings,
        r#"{"latitude":52.6,"longitude":13.5,"label":"Work"}"#,
    )
    .unwrap();
    assert_eq!(second["id"], 1);
    assert_ne!(second["uuid"], first["uuid"]);

    let updated = save(
        &mut settings,
        r#"{"id":0,"latitude":52.51,"longitude":13.41,"label":"Home old"}"#,
    )
    .unwrap();
    assert_eq!(updated["uuid"], uuid);
    assert_eq!(
        setting(&settings, "dashboard.saved-locations.0.label"),
        "Home old"
    );

    set_setting(
        &mut settings,
        "dashboard.saved-locations.0.created-at",
        "2020-01-01T00:00:00Z".into(),
    );
    save(
        &mut settings,
        r#"{"id":0,"latitude":52.52,"longitude":13.42,"label":"Home"}"#,
    )
    .unwrap();
    assert_eq!(
        setting(&settings, "dashboard.saved-locations.0.created-at"),
        "2020-01-01T00:00:00Z"
    );
}

#[test]
fn destination_rejects_out_of_range_ids() {
    let mut settings = Hash::new();
    assert_eq!(
        save(
            &mut settings,
            r#"{"id":30,"latitude":52.5,"longitude":13.4}"#
        )
        .unwrap_err(),
        "location id 30 out of range"
    );
    assert!(save(&mut settings, r#"{"latitude":52.5,"longitude":13.4}"#).is_ok());
}

#[test]
fn destination_delete_clears_the_whole_record_and_prunes_the_item() {
    let mut settings = Hash::new();
    let saved = save(
        &mut settings,
        r#"{"latitude":52.5,"longitude":13.4,"label":"Home"}"#,
    )
    .unwrap();
    let uuid = saved["uuid"].as_str().unwrap().to_string();
    set_setting(
        &mut settings,
        "dashboard.saved-locations.0.quick-slot",
        "1".into(),
    );
    set_setting(
        &mut settings,
        "dashboard.saved-locations.0.quick-icon",
        "home".into(),
    );
    set_setting(
        &mut settings,
        SETTINGS_SHORTCUT_ITEMS,
        format!(r#"["view","destination:{uuid}:home","theme"]"#),
    );

    destination_call(
        &mut settings,
        &method(DEST_CHANNEL, "destination.delete"),
        br#"{"id":0}"#,
    )
    .unwrap();
    assert!(settings
        .keys()
        .all(|k| !k.starts_with("dashboard.saved-locations.0.")));
    assert_eq!(
        setting(&settings, SETTINGS_SHORTCUT_ITEMS),
        r#"["view","theme"]"#
    );
}

#[test]
fn destination_touch_requires_an_existing_record() {
    let mut settings = Hash::new();
    save(
        &mut settings,
        r#"{"latitude":52.5,"longitude":13.4,"label":"Home"}"#,
    )
    .unwrap();
    set_setting(
        &mut settings,
        "dashboard.saved-locations.0.last-used-at",
        "2020-01-01T00:00:00Z".into(),
    );
    destination_call(
        &mut settings,
        &method(DEST_CHANNEL, "destination.touch"),
        br#"{"id":0}"#,
    )
    .unwrap();
    let touched = setting(&settings, "dashboard.saved-locations.0.last-used-at");
    assert_ne!(touched, "2020-01-01T00:00:00Z");
    assert!(!touched.is_empty());
    assert_eq!(
        destination_call(
            &mut settings,
            &method(DEST_CHANNEL, "destination.touch"),
            br#"{"id":7}"#
        )
        .unwrap_err(),
        "location 7 not found"
    );
}

#[test]
fn uuid_shape_matches_canonical_v4_form() {
    let uuid = new_uuid().unwrap();
    assert!(valid_uuid(&uuid));
    assert_eq!(uuid.len(), 36);
    assert_eq!(&uuid[14..15], "4");
    assert!(matches!(&uuid[19..20], "8" | "9" | "a" | "b"));
    assert!(!valid_uuid("not-a-uuid"));
    assert!(valid_uuid("3FA85F64-5717-4562-B3FC-2C963F66AFA6"));
}

#[test]
fn destination_save_rejects_missing_non_finite_and_out_of_range_coordinates() {
    let mut settings = Hash::new();
    // Missing latitude/longitude must fail decode rather than defaulting to 0.0.
    assert!(save(&mut settings, r#"{"label":"Nowhere"}"#).is_err());
    assert!(save(&mut settings, r#"{"latitude":52.5}"#).is_err());
    assert!(save(&mut settings, r#"{"longitude":13.4}"#).is_err());
    // Out-of-range coordinates must be rejected.
    for bad in [
        r#"{"latitude":90.1,"longitude":13.4}"#,
        r#"{"latitude":-90.1,"longitude":13.4}"#,
        r#"{"latitude":52.5,"longitude":180.1}"#,
        r#"{"latitude":52.5,"longitude":-180.1}"#,
    ] {
        assert_eq!(
            save(&mut settings, bad).unwrap_err(),
            "invalid destination coordinates",
            "expected rejection for {bad}"
        );
    }
    // Non-finite floats constructed directly via SaveRequest must be rejected too.
    for (lat, lon) in [
        (f64::NAN, 13.4),
        (52.5, f64::NAN),
        (f64::INFINITY, 13.4),
        (52.5, f64::NEG_INFINITY),
    ] {
        let err = super::save(
            &mut settings,
            SaveRequest {
                id: None,
                latitude: lat,
                longitude: lon,
                label: "Bad".into(),
            },
        )
        .err()
        .expect("non-finite coordinates must fail");
        assert_eq!(err, "invalid destination coordinates");
    }
    assert!(
        settings.is_empty(),
        "rejected saves must not mutate settings"
    );
}
