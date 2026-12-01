use super::*;

#[test]
fn an_idle_loop_sleeps_at_least_500_ms() {
    // Nothing armed: the old loop woke every 20 ms.
    assert_eq!(sleep_budget(None, 1_000), 500);
    assert_eq!(sleep_budget(Some(60_000), 1_000), 500);
    // Horn/blink/suspend-hold timers still fire on time.
    assert_eq!(sleep_budget(Some(1_250), 1_000), 250);
    assert_eq!(sleep_budget(Some(900), 1_000), 1);
}

fn argv(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[test]
fn socket_parsing_consumes_the_same_argv() {
    assert_eq!(
        parse_socket(&argv(&["scootie-alarm"])),
        scootie_bus::DEFAULT_SOCKET
    );
    assert_eq!(
        parse_socket(&argv(&["scootie-alarm", "--socket", "/tmp/a.sock"])),
        "/tmp/a.sock"
    );
    // The pair is consumed; a later bare argument still overrides it.
    assert_eq!(
        parse_socket(&argv(&[
            "scootie-alarm",
            "--socket",
            "/tmp/a.sock",
            "/tmp/b.sock",
        ])),
        "/tmp/b.sock"
    );
    // A trailing `--socket` has no value: ignored, like the bare-arg arm.
    assert_eq!(
        parse_socket(&argv(&["scootie-alarm", "--socket"])),
        scootie_bus::DEFAULT_SOCKET
    );
    // Its value is taken verbatim, even when it looks like a flag.
    assert_eq!(
        parse_socket(&argv(&["scootie-alarm", "--socket", "--help"])),
        "--help"
    );
}
