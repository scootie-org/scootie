use super::*;

#[test]
fn collected_hashes_match_expected_wire_order() {
    let expected = [
        "vehicle",
        "battery:0",
        "battery:1",
        "aux-battery",
        "cb-battery",
        "engine-ecu",
        "power-manager",
        "power-manager:busy-services",
        "power-mux",
        "internet",
        "modem",
        "gps",
        "keycard",
        "ble",
        "dashboard",
        "system",
        "version:mdb",
        "version:dbc",
        "ota",
        "alarm",
        "navigation",
        "scooter",
        "trip",
        "trip:counter",
        "remote-access",
        "settings",
        "access",
    ];
    let wires: Vec<&str> = COLLECTED.iter().map(|s| s.wire).collect();
    assert_eq!(wires, expected);
    for src in COLLECTED {
        assert_eq!(
            scootie_bus::state_key_wire(src.key),
            src.wire,
            "typed handle and wire name must agree"
        );
    }
}

#[test]
fn the_settings_allowlist_lets_platform_keys_through_and_keeps_secrets() {
    assert!(settings_field_allowed("updates.mdb.channel"));
    assert!(settings_field_allowed("pm.hibernation-timer"));
    assert!(settings_field_allowed("alarm.enabled"));
    assert!(settings_field_allowed("engine-ecu.kers"));
    assert!(settings_field_allowed("dashboard.service-mode-active"));
    assert!(settings_field_allowed("scooter.dual-battery"));
    assert!(settings_field_allowed("cellular.apn"));
    assert!(settings_field_allowed("keycard.authorized"));
    assert!(settings_field_allowed("keycard.labels"));
    assert!(settings_field_allowed("dashboard.saved-locations.0.label"));
    assert!(settings_field_allowed("dashboard.saved-locations.29.uuid"));
    assert!(!settings_field_allowed("scooter.developer-mode"));
    // Credentials and locations must never leave the vehicle, and a future
    // key stays on the scooter by omission.
    assert!(!settings_field_allowed("cellular.password"));
    assert!(!settings_field_allowed("cellular.sim-pin"));
    assert!(!settings_field_allowed("keycard.masters"));
    assert!(!settings_field_allowed("keycard.phone-keys"));
    assert!(!settings_field_allowed("dashboard.route-plan.0.latitude"));
    assert!(!settings_field_allowed("some.future.key"));
    // Cloud provisioning credentials are local-only.
    assert!(!settings_field_allowed("cloud.enabled"));
    assert!(!settings_field_allowed("cloud.identifier"));
    assert!(!settings_field_allowed("cloud.server-url"));
    assert!(!settings_field_allowed("cloud.token"));
}

#[test]
fn remote_setting_writable_is_the_exact_firmware_allowlist() {
    for key in [
        "alarm.enabled",
        "alarm.honk",
        "alarm.duration",
        "alarm.hairtrigger",
        "alarm.hairtrigger-duration",
        "alarm.l1-cooldown",
        "alarm.seatbox-trigger",
        "alarm.trigger.motion",
        "alarm.trigger.handlebar",
        "pm.scheduled-hibernate-enabled",
        "pm.scheduled-hibernate-cron",
        "pm.scheduled-hibernate-duration",
        "updates.mdb.channel",
        "updates.dbc.channel",
        "cellular.apn",
    ] {
        assert!(remote_setting_writable(key), "{key} must be writable");
    }
    for key in [
        "cloud.enabled",
        "cloud.identifier",
        "cloud.server-url",
        "cloud.token",
        "keycard.authorized",
        "keycard.labels",
        "keycard.masters",
        "keycard.phone-keys",
        "alarm.unknown",
        "cellular.password",
        "dashboard.saved-locations.0.label",
        "updates.dbc.releases-url",
    ] {
        assert!(!remote_setting_writable(key), "{key} must not be writable");
    }
}

#[test]
fn access_state_key_is_registered_with_expected_wire_name() {
    assert_eq!(scootie_bus::state_key_wire(StateKey::Access), "access");
    assert_eq!(
        scootie_bus::state_key_from_wire("access"),
        Some(StateKey::Access)
    );
    let wires: Vec<&str> = COLLECTED.iter().map(|s| s.wire).collect();
    assert_eq!(wires.last(), Some(&"access"));
}

#[test]
fn hop_on_states_cloudify() {
    assert_eq!(cloudify_vehicle_state("hop-on"), "stand-by");
    assert_eq!(cloudify_vehicle_state("hop-on-learning"), "parked");
    assert_eq!(cloudify_vehicle_state("parked"), "parked");
}

#[test]
fn command_mapping_routes_to_expected_queues() {
    assert_eq!(command_target("unlock"), Some(("scooter:state", "unlock")));
    assert_eq!(
        command_target("lock_hibernate"),
        Some(("scooter:state", "lock-hibernate"))
    );
    assert_eq!(
        command_target("handlebar_lock"),
        Some(("scooter:hardware", "handlebar:lock"))
    );
    assert_eq!(
        command_target("find_scooter"),
        Some(("scooter:blinker", "both"))
    );
    assert_eq!(command_target("wakeup"), Some(("scooter:power", "run")));
    assert_eq!(
        command_target("hibernate_manual"),
        Some(("scooter:power", "hibernate-manual"))
    );
    assert_eq!(
        command_target("alarm_stop"),
        Some(("scooter:alarm", "stop"))
    );
    // The MDB orchestrates the DBC check itself: one push.
    assert_eq!(
        command_target("update_check"),
        Some(("scooter:update:mdb", "check-now"))
    );
    // Unsupported / unknown commands have no queue.
    assert_eq!(command_target("trip_reset"), None);
    assert_eq!(command_target("navigate"), None);
    assert_eq!(command_target("bogus"), None);
}

#[test]
fn priorities_match_expected_buckets() {
    assert_eq!(priority_for("vehicle", "state"), Priority::Immediate);
    assert_eq!(
        priority_for("settings", "alarm.enabled"),
        Priority::Immediate
    );
    assert_eq!(priority_for("gps", "speed"), Priority::Quick);
    assert_eq!(priority_for("battery:0", "voltage"), Priority::Quick);
    assert_eq!(priority_for("scooter", "temperature"), Priority::Slow);
    assert_eq!(priority_for("settings", "pm.x"), Priority::Slow);
    assert_eq!(priority_for("modem", "operator"), Priority::Medium);
    assert_eq!(
        priority_for("access", "grant.0102030405060708"),
        Priority::Immediate
    );
    assert_eq!(priority_for("navigation", "destination"), Priority::Quick);
    for field in [
        "alarm.honk",
        "dashboard.saved-locations.0.label",
        "pm.scheduled-hibernate-enabled",
        "pm.scheduled-hibernate-cron",
        "pm.scheduled-hibernate-duration",
        "updates.mdb.channel",
        "updates.dbc.channel",
        "cellular.apn",
        "keycard.authorized",
    ] {
        assert_eq!(
            priority_for("settings", field),
            Priority::Quick,
            "{field} must be Quick"
        );
    }
}

#[test]
fn quantization_snaps_sensor_jitter() {
    assert_eq!(quantize("battery:0", "voltage", "4037"), "4000");
    assert_eq!(quantize("battery:0", "current", "260"), "250");
    assert_eq!(quantize("gps", "speed", "0.4"), "0");
    // Unbucketed values pass through.
    assert_eq!(quantize("vehicle", "state", "parked"), "parked");
}

#[test]
fn noisy_fields_are_named() {
    assert!(is_noisy("gps", "latitude"));
    assert!(is_noisy("internet", "signal-quality"));
    assert!(!is_noisy("vehicle", "state"));
}
