use super::*;

#[test]
fn schema_is_the_revision10_key_set() {
    let s = Schema::load();
    assert_eq!(s.defs().len(), 75);
    assert_eq!(
        s.get("scooter.onboarding-completed").unwrap().default,
        "false"
    );
    assert!(
        s.get("updates.mdb.method").is_none() && s.get("updates.dbc.method").is_none(),
        "the delta/full choice is automatic, not a settings key"
    );
    assert!(
        s.get("updates.mdb.orchestrate-dbc").is_none()
            && s.get("dashboard.mode").is_none()
            && s.get("dashboard.language").is_none()
            && s.get("alarm.trigger.buttons").is_none(),
        "removed revision-10 keys must be absent"
    );
    assert_eq!(
        s.get("scooter.auto-standby-seconds").unwrap().default,
        "900"
    );
    assert!(s.get("cellular.apn").is_some());
    assert!(s.get("keycard.authorized").is_some());
    assert!(s.get("keycard.labels").is_some());
    assert!(s.get("keycard.masters").is_some());
    assert!(s.get("trip.counter-reset").is_some());
    for key in [
        "cloud.enabled",
        "cloud.identifier",
        "cloud.server-url",
        "cloud.token",
    ] {
        let def = s.get(key).unwrap_or_else(|| panic!("missing {key}"));
        assert!(!def.has_default, "{key} has no default");
        assert!(def.durable, "{key} must be durable");
        assert!(!def.credential, "{key} is not an ownership credential");
    }
    assert_eq!(s.get("dashboard.road-display").unwrap().default, "street");
    for mode in ["street", "limit", "overspeed", "none"] {
        assert!(s.validate("dashboard.road-display", mode).is_ok());
    }
    assert!(s.validate("dashboard.road-display", "invalid").is_err());
}

#[test]
fn schema_rejects_unknown_and_malformed() {
    let s = Schema::load();
    assert!(s.validate("scooter.auto-standby-seconds", "300").is_ok());
    assert!(s.validate("scooter.auto-standby-seconds", "abc").is_err());
    assert!(s.validate("nope.nothing", "1").is_err());
    assert!(s.validate("alarm.enabled", "true").is_ok());
    assert!(s.validate("alarm.enabled", "yes").is_err());
}

fn bound_text(v: f64, def: &Def) -> String {
    if def.duration {
        format!("{v}s")
    } else if def.kind == Kind::Float {
        format!("{v}")
    } else {
        format!("{}", v as i64)
    }
}

#[test]
fn validation_metadata_loads_from_schema() {
    let s = Schema::load();
    let d = s.get("alarm.duration").unwrap();
    assert_eq!(d.min, Some(0.0));
    assert_eq!(d.max, Some(300.0));
    assert!(s.get("updates.dbc.releases-url").unwrap().url);
    assert!(s.get("updates.mdb.releases-url").unwrap().url);
    assert!(s.get("cloud.server-url").unwrap().url);
    assert_eq!(s.get("cloud.enabled").unwrap().kind, Kind::Bool);
    assert!(s.get("pm.wake-timer-ack-timeout").unwrap().duration);
    assert!(s.get("pm.scheduled-hibernate-duration").unwrap().duration);
    assert!(s.get("updates.dbc.check-interval").unwrap().duration);
    assert!(s.get("updates.mdb.check-interval").unwrap().duration);
    assert_eq!(
        s.get("dashboard.shortcut-menu.items")
            .unwrap()
            .format
            .as_str(),
        "shortcut-items"
    );
    // duration keys must round-trip through the TOML writer.
    assert_eq!(s.get("updates.dbc.check-interval").unwrap().kind, Kind::Str);
}

#[test]
fn client_validation_returns_expected_error_texts() {
    let s = Schema::load();
    let check = |key: &str, value: &str, want: Option<&str>| {
        assert_eq!(
            client_value_error(s.get(key).unwrap(), value).as_deref(),
            want,
            "{key}={value:?}"
        );
    };

    // bounds: client validation reports "out of range".
    check("alarm.duration", "301", Some("out of range"));
    check("alarm.duration", "-1", Some("out of range"));
    check("alarm.duration", "300", None);
    check("engine-ecu.kers-power", "65536", Some("out of range"));
    check("engine-ecu.kers-power", "65535", None);

    // url: absolute http(s) with a non-empty authority.
    check("updates.mdb.releases-url", "http://localhost:8002/", None);
    check("updates.dbc.releases-url", "https://x/y", None);
    check("cloud.server-url", "wss://uplink.example/ws", None);
    check("cloud.server-url", "ws://127.0.0.1:8080/ws", None);
    for bad in ["not a url", "/relative", "ftp://host/x", "http://", ""] {
        check("updates.mdb.releases-url", bad, Some("invalid url"));
    }
    check("cloud.server-url", "ftp://host/ws", Some("invalid url"));

    // duration: syntax check only; bounds stay the broker's job.
    check("pm.wake-timer-ack-timeout", "10s", None);
    check("updates.dbc.check-interval", "6h", None);
    check("updates.dbc.check-interval", "1m30s", None);
    check("updates.dbc.check-interval", "0", None);
    check(
        "updates.dbc.check-interval",
        "12x",
        Some("invalid duration"),
    );
    check(
        "pm.wake-timer-ack-timeout",
        "nonsense",
        Some("invalid duration"),
    );

    // the two bespoke formats.
    let items = s
        .get("dashboard.shortcut-menu.items")
        .unwrap()
        .default
        .clone();
    check("dashboard.shortcut-menu.items", &items, None);
    check(
        "dashboard.shortcut-menu.items",
        r#"["view","view"]"#,
        Some("invalid shortcut items"),
    );
    check(
        "dashboard.shortcut-menu.items",
        "not json",
        Some("invalid shortcut items"),
    );
}

#[test]
fn indexed_record_keys_are_dynamic_but_validated() {
    let s = Schema::load();
    // Active routes are memory-only RPC state, not persistent settings.
    assert!(s
        .validate("dashboard.route-plan.0.latitude", "52.5")
        .is_err());
    assert!(s
        .validate("dashboard.route-plan.5.latitude", "52.5")
        .is_err());
    assert!(s.validate("dashboard.route-plan.active", "true").is_err());
    assert!(s
        .validate("dashboard.saved-locations.5.latitude", "91")
        .is_err());
    assert!(s
        .validate("dashboard.saved-locations.5.bogus", "1")
        .is_err());
    assert!(s.validate("dashboard.saved-locations.5", "1").is_err());
    assert!(s
        .validate("dashboard.saved-locations.x.latitude", "1")
        .is_err());
    assert!(s
        .validate("dashboard.saved-locations.3.latitude", "1")
        .is_ok());
    assert!(s
        .validate("dashboard.saved-locations.3.label", "Home")
        .is_ok());
    assert!(s
        .validate("dashboard.saved-locations.3.latitude", "abc")
        .is_err());
    // Removed families stay rejected.
    assert!(s
        .validate("dashboard.recent-destinations.2.used-at", "2026-01-01")
        .is_err());
    assert!(s.validate("dashboard.other.0.label", "x").is_err());
}

#[test]
fn indexed_records_round_trip_through_toml() {
    let dir = std::env::temp_dir().join(format!("scootie-indexed-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("settings.toml");
    let s = Schema::load();
    let mut state = s.defaults();
    state.insert("dashboard.saved-locations.3.latitude".into(), "52.5".into());
    state.insert("dashboard.saved-locations.1.label".into(), "Home".into());
    save(&state, &s, &file).unwrap();
    let over = load_overrides(&file, &s).unwrap();
    assert_eq!(
        over.get("dashboard.saved-locations.3.latitude").unwrap(),
        "52.5"
    );
    assert_eq!(
        over.get("dashboard.saved-locations.1.label").unwrap(),
        "Home"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn every_bounded_key_accepts_its_limits_and_rejects_outside() {
    let s = Schema::load();
    let mut checked = 0;
    for (key, def) in s.defs() {
        if let Some(min) = def.min {
            let at = bound_text(min, def);
            assert!(
                s.validate(key, &at).is_ok(),
                "{key} must accept its minimum {at}: {:?}",
                s.validate(key, &at)
            );
            let below = bound_text(min - 1.0, def);
            assert!(
                s.validate(key, &below).is_err(),
                "{key} must reject {below} below min {min}"
            );
            checked += 1;
        }
        if let Some(max) = def.max {
            let at = bound_text(max, def);
            assert!(
                s.validate(key, &at).is_ok(),
                "{key} must accept its maximum {at}: {:?}",
                s.validate(key, &at)
            );
            let above = bound_text(max + 1.0, def);
            assert!(
                s.validate(key, &above).is_err(),
                "{key} must reject {above} above max {max}"
            );
        }
    }
    assert!(checked >= 15, "only {checked} bounded keys checked");
}

#[test]
fn every_url_key_requires_an_absolute_url() {
    let s = Schema::load();
    let mut checked = 0;
    for (key, def) in s.defs() {
        if !def.url {
            continue;
        }
        checked += 1;
        assert!(s
            .validate(key, "https://downloads.example/releases")
            .is_ok());
        assert!(s.validate(key, "http://localhost:8002/").is_ok());
        assert!(s.validate(key, "not a url").is_err(), "{key}");
        assert!(s.validate(key, "/relative/path").is_err(), "{key}");
        assert!(s.validate(key, "scheme:").is_err(), "{key}");
        assert!(s.validate(key, "wss://uplink.example/ws").is_ok(), "{key}");
        if def.has_default {
            assert!(
                s.validate(key, &def.default).is_ok(),
                "{key} default {:?} must validate",
                def.default
            );
        }
    }
    assert_eq!(checked, 3);
}

#[test]
fn every_duration_key_parses_durations_and_bounds() {
    let s = Schema::load();
    let mut checked = 0;
    for (key, def) in s.defs() {
        if !def.duration {
            continue;
        }
        checked += 1;
        assert!(s.validate(key, &def.default).is_ok(), "{key} default");
        assert!(s.validate(key, "12h").is_ok(), "{key}");
        assert!(s.validate(key, "1m30s").is_ok(), "{key}");
        assert!(s.validate(key, "250ms").is_ok(), "{key}");
        assert!(s.validate(key, "nonsense").is_err(), "{key}");
        assert!(s.validate(key, "12x").is_err(), "{key}");
        assert!(s.validate(key, "-1s").is_err(), "{key} below min 0");
    }
    assert_eq!(checked, 4);
}

#[test]
fn shortcut_items_format_validates_entries() {
    let s = Schema::load();
    let key = "dashboard.shortcut-menu.items";
    assert!(s.validate(key, &s.get(key).unwrap().default).is_ok());
    assert!(s.validate(key, r#"["view","theme"]"#).is_ok());
    assert!(s
        .validate(
            key,
            r#"["destination:04a1b2c3-0000-4000-8000-000000000000:home"]"#
        )
        .is_ok());
    assert!(s.validate(key, "['view']").is_err());
    assert!(s.validate(key, r#"["view","view"]"#).is_err());
    assert!(s.validate(key, r#"["bogus"]"#).is_err());
    assert!(s
        .validate(key, r#"["destination:not-a-uuid:home"]"#)
        .is_err());
    assert!(s
        .validate(
            key,
            r#"["destination:04a1b2c3-0000-4000-8000-000000000000:garage"]"#
        )
        .is_err());
    assert!(s.validate(key, r#"{"view":true}"#).is_err());
    // Malformed unicode escapes must return Err without panicking on UTF-8 boundaries.
    assert!(s.validate(key, "[\"\\u000é\"]").is_err());
    assert!(s.validate(key, "[\"\\u00€\"]").is_err());
    assert!(s.validate(key, r#"["\u+041"]"#).is_err());
    assert!(s.validate(key, r#"["\uD83D"]"#).is_err());
    assert!(s.validate(key, r#"["\uDE00"]"#).is_err());
    assert!(s.validate(key, r#"["\u0076iew"]"#).is_ok());
    assert!(parse_json_string_array_or_null(r#"["\uD83D\uDE00"]"#) == Ok(Some(vec!["😀".into()])));
}

#[test]
fn rider_settings_exclude_development_and_implementation_controls() {
    let schema = Schema::load();
    for key in [
        "trip.expunge",
        "experimental.battery.dual-pack-admission",
        "experimental.battery.dual-pack-admission-while-stopped",
    ] {
        assert!(schema.get(key).is_none(), "obsolete setting {key}");
        assert!(schema.validate(key, "true").is_err());
    }
    let shortcuts = &schema.get("dashboard.shortcut-menu.items").unwrap().default;
    assert!(!shortcuts.contains("debug") && !shortcuts.contains("theme"));
}

#[test]
fn toml_round_trip_sections_and_keys() {
    let dir = std::env::temp_dir().join(format!("scootie-set-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("settings.toml");
    std::fs::write(
        &file,
        "[scooter]\nauto-standby-seconds = 300\n\n[alarm]\nenabled = false\n",
    )
    .unwrap();
    let s = Schema::load();
    let over = load_overrides(&file, &s).unwrap();
    assert_eq!(over.get("scooter.auto-standby-seconds").unwrap(), "300");
    assert_eq!(over.get("alarm.enabled").unwrap(), "false");

    // write back a merged state and re-read: sections/keys survive.
    let mut state = s.defaults();
    state.insert("scooter.auto-standby-seconds".into(), "42".into());
    save(&state, &s, &file).unwrap();
    let over2 = load_overrides(&file, &s).unwrap();
    assert_eq!(over2.get("scooter.auto-standby-seconds").unwrap(), "42");
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains("[scooter]"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn set06_empty_file_is_factory_reset() {
    let dir = std::env::temp_dir().join(format!("scootie-set06-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("settings.toml");
    std::fs::write(&file, "").unwrap();
    let s = Schema::load();
    assert!(load_overrides(&file, &s).unwrap().is_empty());
    std::fs::write(&file, "[scooter]\n").unwrap();
    assert!(load_overrides(&file, &s).unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn non_finite_floats_are_rejected_by_schema_and_client_validation() {
    let s = Schema::load();
    let lat_key = "dashboard.saved-locations.0.latitude";
    let lat_def = s.get(lat_key).expect("latitude schema def");
    for bad in ["NaN", "nan", "-NaN", "inf", "-inf", "Infinity", "-Infinity"] {
        assert!(
            s.validate(lat_key, bad).is_err(),
            "Schema::validate must reject {bad:?} for {lat_key}"
        );
        assert!(
            s.validate("dashboard.saved-locations.3.longitude", bad)
                .is_err(),
            "Schema::validate must reject {bad:?} for indexed float key"
        );
        assert!(
            client_value_error(lat_def, bad).is_some(),
            "client_value_error must reject {bad:?}"
        );
    }
    assert!(s.validate(lat_key, "52.52").is_ok());
    assert!(client_value_error(lat_def, "52.52").is_none());
}

#[test]
fn every_writable_default_passes_schema_validation() {
    let s = Schema::load();
    let mut checked = 0;
    for (key, def) in s.defs() {
        if def.has_default && !def.read_only {
            assert!(
                s.validate(key, &def.default).is_ok(),
                "{key} default {:?} failed validation: {:?}",
                def.default,
                s.validate(key, &def.default)
            );
            checked += 1;
        }
    }
    assert!(
        checked >= 55,
        "expected >= 55 writable defaults, checked {checked}"
    );
}

#[test]
fn durable_credential_and_overlay_metadata_load_from_schema() {
    let s = Schema::load();
    for key in [
        "keycard.masters",
        "keycard.authorized",
        "keycard.phone-keys",
    ] {
        assert!(s.is_credential(key), "{key} must be marked credential");
        assert!(s.is_durable(key), "{key} must be marked durable");
    }
    assert!(s.is_durable("internal.trip-counter"));
    assert!(!s.is_credential("internal.trip-counter"));
    for key in [
        "cloud.enabled",
        "cloud.identifier",
        "cloud.server-url",
        "cloud.token",
    ] {
        assert!(s.is_durable(key), "{key} must be durable");
        assert!(!s.is_credential(key), "{key} must not be a credential");
    }
    assert!(!s.is_durable("scooter.auto-standby-seconds"));
    assert!(!s.is_credential("scooter.auto-standby-seconds"));

    let overlay = s.overlay("service").expect("service overlay in schema");
    assert_eq!(overlay.name, "service");
    assert_eq!(overlay.status_key, "dashboard.service-mode-active");
    assert_eq!(overlay.fields.len(), 6);
    assert_eq!(overlay.value("scooter.auto-standby-seconds"), Some("0"));
    assert_eq!(overlay.value("alarm.enabled"), Some("false"));
    assert_eq!(overlay.value("scooter.handlebar-unlocked"), Some("true"));
}
