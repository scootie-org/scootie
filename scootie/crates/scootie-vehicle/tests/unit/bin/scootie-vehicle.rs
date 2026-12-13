use super::*;

fn argv(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[test]
fn wait_budget_keeps_debounce_deadlines_and_sleeps_up_to_60s_when_idle() {
    // Nothing armed: state, sets, and queues are push-driven, so idle sleeps up to 60 s.
    assert_eq!(sleep_budget(None, 1_000_000, IDLE_CAP_MS), 60_000);
    // A far timer does not exceed the 60 s idle cap.
    assert_eq!(
        sleep_budget(Some(1_000_000 + 120_000), 1_000_000, IDLE_CAP_MS),
        60_000
    );
    // Blinker/PWM and debounce deadlines still fire on time.
    assert_eq!(sleep_budget(Some(1_000_800), 1_000_000, IDLE_CAP_MS), 800);
    assert_eq!(sleep_budget(Some(1_000_400), 1_000_000, IDLE_CAP_MS), 400);
    assert_eq!(sleep_budget(Some(1_000_020), 1_000_000, IDLE_CAP_MS), 20);
    // A due timer does not spin at 0 ms.
    assert_eq!(sleep_budget(Some(999_000), 1_000_000, IDLE_CAP_MS), 1);
}

#[test]
fn cli_args_parse_flags_and_reject_unknown_or_missing_values() {
    assert_eq!(
        parse_args(&argv(&["scootie-vehicle"])),
        Ok(VehicleArgs {
            socket: scootie_bus::DEFAULT_SOCKET.to_string(),
            readiness_requested: false,
            boot_led: None,
        })
    );
    assert_eq!(
        parse_args(&argv(&[
            "scootie-vehicle",
            "--socket",
            "/tmp/v.sock",
            "--notify-ready"
        ])),
        Ok(VehicleArgs {
            socket: "/tmp/v.sock".to_string(),
            readiness_requested: true,
            boot_led: None,
        })
    );
    assert_eq!(
        parse_args(&argv(&["scootie-vehicle", "--boot-led", "amber"])),
        Ok(VehicleArgs {
            socket: scootie_bus::DEFAULT_SOCKET.to_string(),
            readiness_requested: false,
            boot_led: Some("amber".to_string()),
        })
    );
    assert_eq!(
        parse_args(&argv(&["scootie-vehicle", "--help"])),
        Err(ArgError::Help)
    );
    assert!(matches!(
        parse_args(&argv(&["scootie-vehicle", "--socket"])),
        Err(ArgError::MissingValue(_))
    ));
    assert!(matches!(
        parse_args(&argv(&["scootie-vehicle", "--bogus"])),
        Err(ArgError::UnknownFlag(_))
    ));
    assert!(matches!(
        parse_args(&argv(&["scootie-vehicle", "extra"])),
        Err(ArgError::UnexpectedPositional(_))
    ));
}
