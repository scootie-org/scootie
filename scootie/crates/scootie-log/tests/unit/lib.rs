use super::*;

#[test]
fn logging_options_preserve_service_arguments_and_numeric_levels() {
    let (level, args) = parse_cli(
        [
            "service",
            "--socket",
            "/tmp/bus",
            "-log",
            "4",
            "--log-level=warn",
            "--",
            "-l",
        ]
        .map(str::to_string)
        .to_vec(),
    )
    .unwrap();
    assert_eq!(level, LevelFilter::Warn);
    assert_eq!(args, ["service", "--socket", "/tmp/bus", "--", "-l"]);
    assert!(parse_cli(vec!["service".into(), "--log-level".into()]).is_err());
    assert!(parse_cli(vec!["service".into(), "--log-level=invalid".into()]).is_err());
    assert_eq!(
        parse_cli(vec!["service".into(), "--log=debug".into()])
            .unwrap()
            .0,
        LevelFilter::Debug
    );
}

// `init` is idempotent (the writer thread is behind a `OnceLock`), so calling
// `init_cli_from` repeatedly here installs the logger once and changes the
// level thereafter.
#[test]
fn init_cli_from_strips_log_flags_and_preserves_argv_zero() {
    assert_eq!(
        init_cli_from(
            [
                "scootie-alarm",
                "--log-level",
                "debug",
                "--socket",
                "/run/x"
            ]
            .map(str::to_string)
            .to_vec()
        ),
        ["scootie-alarm", "--socket", "/run/x"]
    );
    assert_eq!(
        init_cli_from(["prog", "--", "-l", "x"].map(str::to_string).to_vec()),
        ["prog", "--", "-l", "x"]
    );
}

#[test]
fn records_are_single_line_and_stop_formatting_at_the_byte_limit() {
    struct Endless;
    impl std::fmt::Display for Endless {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            loop {
                f.write_str("é\n")?;
            }
        }
    }
    let line = format_line(format_args!("INFO test: {Endless}"));
    assert!(line.len() <= MAX_RECORD_BYTES);
    assert!(line.ends_with("..."));
    assert!(!line.contains('\n'));
}

#[test]
fn a_stalled_sink_does_not_block_producers_and_reports_overflow() {
    let (sender, receiver) = mpsc::sync_channel(2);
    enqueue(&sender, "INFO test: first".into());
    enqueue(&sender, "INFO test: second".into());
    let before = std::time::Instant::now();
    for _ in 0..1000 {
        enqueue(&sender, "INFO test: excess".into());
    }
    assert!(before.elapsed() < Duration::from_secs(1));
    // A permanently full queue also cannot hold shutdown indefinitely.
    let before = Instant::now();
    flush_sender(&sender);
    assert!(before.elapsed() < Duration::from_secs(1));
    drop(sender);
    let mut output = Vec::new();
    write_loop(&mut output, receiver);
    let output = String::from_utf8(output).unwrap();
    assert!(output.contains("dropped 1000 log records"));
    assert!(output.contains("INFO test: first\nINFO test: second"));
}
