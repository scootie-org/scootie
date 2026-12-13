use super::*;
use crate::style::strip_ansi;

fn argv(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[test]
fn global_flags_work_before_and_around_subcommands() {
    let parsed = parse_cli(&argv(&[
        "--socket",
        "/tmp/cli.sock",
        "--color=always",
        "--json",
        "status",
    ]))
    .unwrap();
    assert_eq!(parsed.socket, PathBuf::from("/tmp/cli.sock"));
    assert_eq!(parsed.color_mode, ColorMode::Always);
    assert!(parsed.json);
    assert_eq!(parsed.cmd_args, argv(&["status"]));

    // Inline `--socket=PATH` and trailing global flags after subcommand.
    let parsed = parse_cli(&argv(&[
        "battery",
        "0",
        "--socket=/tmp/alt.sock",
        "--no-color",
        "--json",
    ]))
    .unwrap();
    assert_eq!(parsed.socket, PathBuf::from("/tmp/alt.sock"));
    assert_eq!(parsed.color_mode, ColorMode::Never);
    assert!(parsed.json);
    assert_eq!(parsed.cmd_args, argv(&["battery", "0"]));

    // Bare `--color` defaults to Always without stealing the subcommand name.
    let parsed = parse_cli(&argv(&["--color", "status"])).unwrap();
    assert_eq!(parsed.color_mode, ColorMode::Always);
    assert_eq!(parsed.cmd_args, argv(&["status"]));

    // Space-separated `--color never` works too.
    let parsed = parse_cli(&argv(&["--color", "never", "status"])).unwrap();
    assert_eq!(parsed.color_mode, ColorMode::Never);
    assert_eq!(parsed.cmd_args, argv(&["status"]));
}

#[test]
fn subcommand_flag_values_are_not_stolen_as_global_flags() {
    let parsed = parse_cli(&argv(&[
        "overlay", "show", "Title", "--body", "--json", "--busy",
    ]))
    .unwrap();
    assert!(!parsed.json);
    assert_eq!(
        parsed.cmd_args,
        argv(&["overlay", "show", "Title", "--body", "--json", "--busy"])
    );
}

#[test]
fn invalid_global_flags_return_usage_error() {
    assert!(matches!(
        parse_cli(&argv(&["--socket"])),
        Err(CliError::Usage(_))
    ));
    assert!(matches!(
        parse_cli(&argv(&["--color=rainbow", "status"])),
        Err(CliError::Usage(_))
    ));
    assert!(matches!(
        parse_cli(&argv(&["--bogus", "status"])),
        Err(CliError::Usage(_))
    ));
}

#[test]
fn watch_formats_canonical_wire_key_timestamp_and_colors() {
    let changed = vec![
        ("speed".to_string(), Val::Int(12)),
        ("odometer".to_string(), Val::Int(12500)),
    ];
    let plain = fmt_watch_line(
        "08:25:12",
        StateKey::EngineEcu,
        &changed,
        RenderCtx {
            style: Style::plain(),
            json: false,
        },
    );
    assert_eq!(plain, "08:25:12 engine-ecu speed=12 odometer=12500");
    assert!(!plain.contains("EngineEcu"));

    let colored = fmt_watch_line(
        "08:25:12",
        StateKey::Battery0,
        &changed,
        RenderCtx {
            style: Style::colored(),
            json: false,
        },
    );
    assert!(colored.contains("\x1b["));
    assert_eq!(
        strip_ansi(&colored),
        "08:25:12 battery:0 speed=12 odometer=12500"
    );

    let json_line = fmt_watch_line(
        "08:25:12",
        StateKey::EngineEcu,
        &changed,
        RenderCtx {
            style: Style::plain(),
            json: true,
        },
    );
    let parsed: serde_json::Value = serde_json::from_str(&json_line).unwrap();
    assert_eq!(parsed["time"], "08:25:12");
    assert_eq!(parsed["key"], "engine-ecu");
    assert_eq!(parsed["changed"]["speed"], 12);
}

#[test]
fn help_covers_every_subcommand() {
    let top = help("", Style::plain());
    for group in [
        "Overview:",
        "Vehicle Control:",
        "Diagnostics:",
        "Settings & OTA:",
        "Low-level Bus:",
    ] {
        assert!(top.contains(group), "missing group {group} in {top}");
    }
    for sub in [
        "status", "battery", "version", "vehicle", "lock", "unlock", "open", "modem", "gps",
        "faults", "fault", "diag", "settings", "ota", "firmware", "overlay", "button", "broker",
        "keys", "get", "push", "seed", "watch", "rpc", "queue",
    ] {
        let text = help(sub, Style::plain());
        assert_ne!(text, top, "subcommand {sub} fell back to top help");
        assert!(!text.is_empty());
    }
}
