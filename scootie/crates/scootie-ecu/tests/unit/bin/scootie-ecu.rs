use super::*;

#[test]
fn poll_timeout_respects_deadlines_retries_and_idle_cap() {
    // No timers or retries armed: wait up to the 500 ms idle cap.
    assert_eq!(poll_timeout_ms(None, None, 1_000), 500);
    // The 60 s summary does not pull the idle loop below the cap.
    assert_eq!(poll_timeout_ms(Some(60_000), None, 1_000), 500);
    // A fault debounce nearer than the cap still fires on time.
    assert_eq!(poll_timeout_ms(Some(1_200), None, 1_000), 200);
    // A pending CAN socket reopen wakes on its retry schedule.
    assert_eq!(poll_timeout_ms(Some(60_000), Some(1_150), 1_000), 150);
    // An already-due retry clamps to 1 ms instead of busy-spinning.
    assert_eq!(poll_timeout_ms(None, Some(900), 1_000), 1);
}

fn argv(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[test]
fn socket_parsing_consumes_the_same_argv() {
    let parsed = parse_args(&argv(&[
        "scootie-ecu",
        "--socket",
        "/tmp/a.sock",
        "--can-device",
        "can1",
        "--gear-ratios",
        "1,2,3",
        "/tmp/b.sock",
    ]));
    assert_eq!(parsed.socket, "/tmp/b.sock");
    assert_eq!(parsed.can_device, "can1");
    assert_eq!(parsed.gear_ratios, vec![1, 2, 3]);
    assert_eq!(parsed.odometer_file, DEFAULT_ODOMETER_FILE);

    // The pair is consumed before the next flag, whatever its shape.
    let parsed = parse_args(&argv(&[
        "scootie-ecu",
        "--can-device",
        "can1",
        "--socket",
        "/tmp/a.sock",
    ]));
    assert_eq!(parsed.socket, "/tmp/a.sock");
    assert_eq!(parsed.can_device, "can1");

    // A trailing `--socket` has no value: ignored, defaults stay.
    let parsed = parse_args(&argv(&["scootie-ecu", "--can-device", "can1", "--socket"]));
    assert_eq!(parsed.socket, scootie_bus::DEFAULT_SOCKET);
    assert_eq!(parsed.can_device, "can1");
}
