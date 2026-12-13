use super::*;

#[test]
fn an_idle_loop_sleeps_at_least_500_ms() {
    // Link up with no negotiation/keepalive/check-in deadline armed.
    assert_eq!(sleep_budget(None, 1_000, IDLE_CAP_MS), 500);
    assert_eq!(sleep_budget(Some(60_000), 1_000, IDLE_CAP_MS), 500);
    // Keepalive/negotiation deadlines still fire on time.
    assert_eq!(sleep_budget(Some(1_200), 1_000, IDLE_CAP_MS), 200);
    assert_eq!(sleep_budget(Some(900), 1_000, IDLE_CAP_MS), 1);
}

fn argv(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[test]
fn cli_args_support_double_and_single_dash_flags() {
    let CliAction::Run(parsed) = parse_args(&argv(&[
        "scootie-bluetooth",
        "-socket",
        "/tmp/ble.sock",
        "-baud=1000000",
        "--auto-update=false",
        "-grants-file",
        "/tmp/grants.json",
    ]))
    .unwrap() else {
        panic!("expected Run");
    };
    assert_eq!(parsed.socket, "/tmp/ble.sock");
    assert_eq!(parsed.baud, 1_000_000);
    assert!(!parsed.auto_update);
    assert_eq!(parsed.grants_file.as_deref(), Some("/tmp/grants.json"));

    assert_eq!(
        parse_args(&argv(&["scootie-bluetooth", "-help"])),
        Ok(CliAction::Help)
    );
    assert_eq!(
        parse_args(&argv(&["scootie-bluetooth", "--version"])),
        Ok(CliAction::Version)
    );
    assert!(matches!(
        parse_args(&argv(&["scootie-bluetooth", "--bogus"])),
        Err(ArgError::UnknownFlag(_))
    ));
}
