use scootie_bus::{
    broker::{self, Broker, Val},
    client::{Client, Notification},
    settings::Schema,
    state_keys_capnp::StateKey,
};
use std::{
    path::PathBuf,
    process::Command,
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc,
    },
};

struct Rig {
    dir: PathBuf,
    client: Client,
}
impl Rig {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bus.sock");
        let broker = Arc::new(Broker::new(Schema::load(), dir.join("settings.toml")));
        broker.seed_settings().unwrap();
        let listener = broker::bind(&path).unwrap();
        std::thread::spawn(move || {
            let _ = broker::serve(broker, listener);
        });
        Self {
            dir,
            client: Client::connect(&path).unwrap(),
        }
    }
    fn cli(&self, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_scootie-cli"))
            .arg("--socket")
            .arg(self.dir.join("bus.sock"))
            .args(args)
            .output()
            .unwrap()
    }
    fn text(&self, args: &[&str]) -> String {
        let output = self.cli(args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn button_events(client: &mut Client, count: usize) -> Vec<String> {
    (0..count)
        .map(|_| match client.next_notification().unwrap() {
            Notification::TopicEntry { topic, payload, .. } => {
                assert_eq!(topic, "buttons");
                String::from_utf8(payload).unwrap()
            }
            other => panic!("unexpected button notification: {other:?}"),
        })
        .collect()
}

/// No line may end in whitespace, and every indented block must start its
/// values in one column (two spaces after that block's longest key).
fn assert_table_layout(output: &str) {
    for line in output.lines() {
        assert_eq!(line, line.trim_end(), "trailing whitespace in {line:?}");
    }
    let mut column: Option<usize> = None;
    for line in output.lines() {
        if line.trim().is_empty() || !line.starts_with(' ') {
            column = None;
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        let rest = &line[indent..];
        let gap = rest.find("  ").expect("a block line needs a two-space gap");
        let after_gap = &rest[gap..];
        let value_column = indent + gap + after_gap.len() - after_gap.trim_start().len();
        if let Some(expected) = column {
            assert_eq!(expected, value_column, "unaligned value in {line:?}");
        } else {
            column = Some(value_column);
        }
    }
}

/// The value printed for `key` in an aligned block (the first match).
fn field(output: &str, key: &str) -> String {
    output
        .lines()
        .find_map(|line| {
            let after = line.trim_start().strip_prefix(key)?;
            after
                .starts_with("  ")
                .then(|| after.trim_start().to_string())
        })
        .unwrap_or_else(|| panic!("no {key:?} row in {output}"))
}

#[test]
fn button_tap_and_double_tap_emit_real_edges_and_leave_levers_released() {
    let mut rig = Rig::new();
    rig.client.topic_subscribe("buttons", 0).unwrap();
    rig.text(&["button", "tap-brakeleft"]);
    rig.text(&["button", "double-tap", "brakeright"]);
    assert_eq!(
        button_events(&mut rig.client, 6),
        [
            "brake:left:on",
            "brake:left:off",
            "brake:right:on",
            "brake:right:off",
            "brake:right:on",
            "brake:right:off",
        ]
    );
    let state = rig.client.state_get(StateKey::Vehicle).unwrap();
    assert_eq!(state.get("brake:left"), Some(&Val::Text("off".into())));
    assert_eq!(state.get("brake:right"), Some(&Val::Text("off".into())));
}

#[test]
fn button_both_levers_stay_pressed_until_explicit_release() {
    let mut rig = Rig::new();
    rig.client.topic_subscribe("buttons", 0).unwrap();
    rig.text(&["button", "press", "brakes"]);
    let state = rig.client.state_get(StateKey::Vehicle).unwrap();
    assert_eq!(state.get("brake:left"), Some(&Val::Text("on".into())));
    assert_eq!(state.get("brake:right"), Some(&Val::Text("on".into())));
    rig.text(&["button", "release-brakes"]);
    let state = rig.client.state_get(StateKey::Vehicle).unwrap();
    assert_eq!(state.get("brake:left"), Some(&Val::Text("off".into())));
    assert_eq!(state.get("brake:right"), Some(&Val::Text("off".into())));
    assert_eq!(
        button_events(&mut rig.client, 4),
        [
            "brake:left:on",
            "brake:right:on",
            "brake:left:off",
            "brake:right:off"
        ]
    );
}

#[test]
fn invalid_button_commands_do_not_change_input_state() {
    let mut rig = Rig::new();
    for args in [
        vec!["button"],
        vec!["button", "tap"],
        vec!["button", "tap-unknown"],
        vec!["button", "invalid", "brakeleft"],
        vec!["button", "tap", "brakeleft", "extra"],
    ] {
        assert!(!rig.cli(&args).status.success(), "accepted {args:?}");
    }
    assert!(rig.client.state_get(StateKey::Vehicle).unwrap().is_empty());
}

#[test]
fn battery_status_reads_both_slots_and_auxiliary_units_without_inventing_missing_data() {
    let mut rig = Rig::new();
    rig.client
        .state_push(
            StateKey::Battery0,
            &[
                ("present".into(), Val::Bool(true)),
                ("charge".into(), Val::Int(72)),
                ("voltage".into(), Val::Int(51_230)),
                ("current".into(), Val::Int(-1_200)),
                ("state".into(), Val::Text("active".into())),
                ("fw-version".into(), Val::Text("pack-7".into())),
            ],
        )
        .unwrap();
    rig.client
        .state_push(StateKey::Battery1, &[("present".into(), Val::Bool(false))])
        .unwrap();
    rig.client
        .state_push(
            StateKey::CbBattery,
            &[
                ("present".into(), Val::Bool(true)),
                ("cell-voltage".into(), Val::Int(3_750_000)),
                ("remaining-capacity".into(), Val::Int(1_500_000)),
                ("full-capacity".into(), Val::Int(2_000_000)),
            ],
        )
        .unwrap();
    rig.client.set_add("battery:0:fault", "bms-fault").unwrap();
    let output = rig.text(&["batteries"]);
    assert_table_layout(&output);
    for expected in [
        "Battery 0",
        "72 %",
        "51.23 V",
        "-1.20 A",
        "bms-fault",
        "Battery 1\n  present",
        "Battery aux\n  status  unknown",
        "3.75 V",
    ] {
        assert!(output.contains(expected), "missing {expected:?}: {output}");
    }
    assert!(output.contains("1.50 Ah / 2.00 Ah"));
    assert_eq!(field(&output, "faults"), "bms-fault");
    assert!(!output.contains("Wh"));
    let one = rig.text(&["battery", "status", "0"]);
    assert!(one.contains("pack-7"));
    assert!(!one.contains("Battery 1"));
    assert_eq!(one, rig.text(&["diag", "battery", "0"]));
    assert!(!rig.cli(&["battery", "9"]).status.success());
}

#[test]
fn version_uses_published_board_versions_and_component_firmware() {
    let mut rig = Rig::new();
    rig.client
        .state_push(
            StateKey::VersionMdb,
            &[
                ("version".into(), Val::Text("mdb-release".into())),
                ("kernel_check".into(), Val::Text("ok".into())),
            ],
        )
        .unwrap();
    rig.client
        .state_push(
            StateKey::VersionDbc,
            &[("version_id".into(), Val::Text("dbc-id".into()))],
        )
        .unwrap();
    rig.client
        .state_push(
            StateKey::System,
            &[("nrf-fw-version".into(), Val::Text("nrf-3".into()))],
        )
        .unwrap();
    rig.client
        .state_push(
            StateKey::Ota,
            &[
                ("status:mdb".into(), Val::Text("idle".into())),
                ("status:dbc".into(), Val::Text("failed".into())),
                ("update-version:dbc".into(), Val::Text("next-dbc".into())),
                ("error:dbc".into(), Val::Text("download".into())),
                (
                    "error-message:dbc".into(),
                    Val::Text("network unavailable".into()),
                ),
            ],
        )
        .unwrap();
    let output = rig.text(&["version", "status"]);
    assert_table_layout(&output);
    for expected in [
        "MDB  mdb-release",
        "DBC  dbc-id",
        "kernel_check  ok",
        "nRF  nrf-3",
        "ECU  unknown",
        "Battery 0  unknown",
    ] {
        assert!(output.contains(expected), "{output}");
    }
    for expected in [
        "OTA mdb  status=idle",
        "OTA dbc  status=failed",
        "update-version",
        "next-dbc",
        "download",
        "network unavailable",
    ] {
        assert!(output.contains(expected), "{output}");
    }
    assert_eq!(field(&output, "error-message"), "network unavailable");
    assert!(!output.contains("OTA: system="));
    assert_eq!(output, rig.text(&["diag", "version"]));
}

#[test]
fn vehicle_commands_only_queue_guarded_intent_and_never_claim_completion() {
    let mut rig = Rig::new();
    rig.client
        .state_push(
            StateKey::Vehicle,
            &[("state".into(), Val::Text("ready-to-drive".into()))],
        )
        .unwrap();
    for args in [
        &["lock"][..],
        &["unlock"][..],
        &["vehicle", "lock"][..],
        &["vehicle", "unlock"][..],
    ] {
        let output = rig.text(args);
        assert!(output.contains("request queued; completion is not confirmed"));
        let expected = args.last().unwrap().as_bytes();
        assert_eq!(
            rig.client
                .queue_receive("scooter:state", 1)
                .unwrap()
                .as_deref(),
            Some(expected)
        );
        assert_eq!(
            rig.client.queue_receive("scooter:hardware", 1).unwrap(),
            None
        );
        assert_eq!(
            rig.client
                .state_get(StateKey::Vehicle)
                .unwrap()
                .get("state"),
            Some(&Val::Text("ready-to-drive".into()))
        );
    }
    assert!(!rig.cli(&["lock", "force"]).status.success());
    assert_eq!(rig.client.queue_receive("scooter:state", 1).unwrap(), None);
    let status = rig.text(&["vehicle", "status"]);
    assert_table_layout(&status);
    assert_eq!(field(&status, "state"), "ready-to-drive");
}

#[test]
fn missing_broker_never_reports_a_successful_lock() {
    let output = Command::new(env!("CARGO_BIN_EXE_scootie-cli"))
        .args(["--socket", "/no-such-scootie-cli-test.sock", "lock"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
}

#[test]
fn modem_summary_omits_identity_and_credentials() {
    let mut rig = Rig::new();
    rig.client
        .state_push(
            StateKey::Modem,
            &[
                ("registration".into(), Val::Text("home".into())),
                ("sim-state".into(), Val::Text("present".into())),
                ("sim-pin".into(), Val::Text("secret-pin".into())),
                ("apn".into(), Val::Text("provider.auto.apn".into())),
                ("apn-password".into(), Val::Text("secret-password".into())),
            ],
        )
        .unwrap();
    rig.client
        .state_push(
            StateKey::Internet,
            &[
                ("status".into(), Val::Text("connected".into())),
                ("sim-imsi".into(), Val::Text("secret-imsi".into())),
                ("signal-quality".into(), Val::Text("73".into())),
                ("access-tech".into(), Val::Text("lte".into())),
            ],
        )
        .unwrap();
    let output = rig.text(&["modem", "status"]);
    assert_table_layout(&output);
    assert_eq!(field(&output, "registration"), "home");
    assert_eq!(field(&output, "internet status"), "connected");
    assert_eq!(field(&output, "SIM status"), "present");
    assert_eq!(field(&output, "APN (modem profile)"), "provider.auto.apn");
    assert_eq!(field(&output, "link quality"), "73%");
    assert_eq!(field(&output, "access-tech"), "lte");
    assert!(!output.contains("secret"));
    rig.client
        .state_push(
            StateKey::Internet,
            &[("signal-quality".into(), Val::Text("255".into()))],
        )
        .unwrap();
    assert_eq!(field(&rig.text(&["modem"]), "link quality"), "unknown");
}

#[test]
fn absent_pack_still_shows_shutdown_proof_and_active_faults() {
    let mut rig = Rig::new();
    rig.client
        .state_push(
            StateKey::Battery1,
            &[
                ("present".into(), Val::Bool(false)),
                ("power-confirmed-off".into(), Val::Bool(false)),
            ],
        )
        .unwrap();
    rig.client
        .set_add("battery:1:fault", "power-off-unconfirmed")
        .unwrap();
    let output = rig.text(&["battery", "1"]);
    assert_table_layout(&output);
    assert_eq!(field(&output, "present"), "false");
    assert_eq!(field(&output, "power-confirmed-off"), "false");
    assert_eq!(field(&output, "faults"), "power-off-unconfirmed");
    rig.client
        .state_push(
            StateKey::Battery1,
            &[("power-confirmed-off".into(), Val::Absent)],
        )
        .unwrap();
    assert_eq!(
        field(&rig.text(&["battery", "1"]), "power-confirmed-off"),
        "unknown"
    );
}

#[test]
fn empty_modem_states_mean_none_only_with_valid_present_context() {
    let mut rig = Rig::new();
    rig.client
        .state_push(
            StateKey::Modem,
            &[
                ("power-state".into(), Val::Text("on".into())),
                ("sim-state".into(), Val::Text("present".into())),
                ("registration".into(), Val::Text("home".into())),
            ],
        )
        .unwrap();
    let missing = rig.text(&["modem"]);
    assert_eq!(field(&missing, "SIM lock"), "unknown");
    assert_eq!(field(&missing, "error-state"), "unknown");
    rig.client
        .state_push(
            StateKey::Modem,
            &[
                ("sim-lock".into(), Val::Text(String::new())),
                ("error-state".into(), Val::Text(String::new())),
            ],
        )
        .unwrap();
    let known = rig.text(&["modem"]);
    assert_eq!(field(&known, "SIM lock"), "none");
    assert_eq!(field(&known, "error-state"), "none");
    rig.client
        .state_push(
            StateKey::Modem,
            &[("power-state".into(), Val::Text("off".into()))],
        )
        .unwrap();
    let unavailable = rig.text(&["modem"]);
    assert_eq!(field(&unavailable, "SIM lock"), "unknown");
    assert_eq!(field(&unavailable, "error-state"), "unknown");
    rig.client
        .state_push(
            StateKey::Modem,
            &[
                ("sim-lock".into(), Val::Text("pin".into())),
                ("error-state".into(), Val::Text("sim-locked".into())),
            ],
        )
        .unwrap();
    let locked = rig.text(&["modem"]);
    assert_eq!(field(&locked, "SIM lock"), "pin");
    assert_eq!(field(&locked, "error-state"), "sim-locked");
}

#[test]
fn modem_status_distinguishes_bearer_internet_and_unknown_profile() {
    let mut rig = Rig::new();
    rig.client
        .state_push(
            StateKey::Internet,
            &[
                ("modem-state".into(), Val::Text("connected".into())),
                ("status".into(), Val::Text("disconnected".into())),
                ("connectivity".into(), Val::Text("connected".into())),
            ],
        )
        .unwrap();
    rig.client
        .state_push(
            StateKey::Modem,
            &[
                ("apn".into(), Val::Text(String::new())),
                ("apn-known".into(), Val::Text("true".into())),
            ],
        )
        .unwrap();
    let output = rig.text(&["modem", "status"]);
    assert_table_layout(&output);
    assert_eq!(field(&output, "connection status"), "connected");
    assert_eq!(field(&output, "internet status"), "disconnected");
    assert_eq!(field(&output, "APN (modem profile)"), "operator default");
    assert!(!output.contains("connectivity"));
    rig.client
        .state_push(
            StateKey::Internet,
            &[("modem-state".into(), Val::Text("disconnected".into()))],
        )
        .unwrap();
    rig.client
        .state_push(
            StateKey::Modem,
            &[("apn-known".into(), Val::Text("false".into()))],
        )
        .unwrap();
    let output = rig.text(&["modem", "status"]);
    assert_eq!(field(&output, "connection status"), "disconnected");
    assert_eq!(field(&output, "APN (modem profile)"), "unknown");
}

#[test]
fn help_and_registry_work_offline_with_success_status() {
    for args in [
        vec![],
        vec!["--help"],
        vec!["help", "modem"],
        vec!["settings", "--help"],
        vec!["modem", "apn", "--help"],
        vec!["diag", "--help"],
        vec!["gps", "-h"],
        vec!["keys"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_scootie-cli"))
            .args(["--socket", "/no-such-scootie-help.sock"])
            .args(&args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!output.stdout.is_empty());
        assert!(output.stderr.is_empty());
    }
}

#[test]
fn settings_and_apn_use_validated_storage_and_distinguish_saved_from_applied() {
    let mut rig = Rig::new();
    assert!(rig
        .text(&["settings", "set", "cellular.apn", "internet.test"])
        .contains("saved cellular.apn"));
    assert_eq!(
        rig.text(&["settings", "get", "cellular.apn"]),
        "internet.test\n"
    );
    assert_eq!(
        rig.text(&["settings", "list"]),
        rig.text(&["settings", "get"])
    );
    assert_eq!(rig.text(&["settings"]), rig.text(&["settings", "list"]));
    assert!(!rig
        .cli(&["settings", "get", "nonexistent.key"])
        .status
        .success());
    assert!(!rig
        .cli(&["settings", "set", "nonexistent.key", "value"])
        .status
        .success());
    assert!(!rig
        .cli(&["settings", "set", "cellular.apn", "bad", "extra"])
        .status
        .success());
    assert!(rig
        .text(&["modem", "apn", "set", "next.test"])
        .contains("application is asynchronous"));
    assert_eq!(
        rig.text(&["settings", "get", "cellular.apn"]),
        "next.test\n"
    );
    assert_eq!(
        rig.text(&["modem", "apn"]),
        "configured APN     next.test\nmodem profile APN  unknown\n"
    );
    rig.client
        .state_push(
            StateKey::Modem,
            &[("apn".into(), Val::Text("old.test".into()))],
        )
        .unwrap();
    assert_eq!(
        field(&rig.text(&["modem", "apn", "get"]), "modem profile APN"),
        "old.test"
    );
    rig.text(&["modem", "apn", "set", ""]);
    assert_eq!(rig.text(&["settings", "get", "cellular.apn"]), "\n");
}

#[test]
fn modem_and_seatbox_controls_queue_only_the_existing_guarded_contracts() {
    let mut rig = Rig::new();
    for (args, queue, payload) in [
        (vec!["open"], "scooter:seatbox", "open"),
        (vec!["vehicle", "open"], "scooter:seatbox", "open"),
        (vec!["modem", "enable"], "scooter:modem", "enable"),
        (vec!["modem", "disable"], "scooter:modem", "disable"),
    ] {
        let output = rig.text(&args);
        assert!(output.contains("queued; completion is not confirmed"));
        assert_eq!(
            rig.client.queue_receive(queue, 1).unwrap().as_deref(),
            Some(payload.as_bytes())
        );
        assert!(rig.client.state_get(StateKey::Vehicle).unwrap().is_empty());
        assert!(rig.client.state_get(StateKey::Modem).unwrap().is_empty());
    }
    assert!(!rig.cli(&["modem", "disable", "force"]).status.success());
    assert_eq!(rig.client.queue_receive("scooter:modem", 1).unwrap(), None);
}

#[test]
fn consolidated_status_shows_unknowns_live_metrics_and_reported_faults() {
    let mut rig = Rig::new();
    let missing = rig.text(&["status"]);
    assert_table_layout(&missing);
    assert_eq!(
        field(&missing, "Vehicle"),
        "unknown | kickstand: unknown | seatbox: unknown | steering: unknown"
    );
    assert_eq!(field(&missing, "Motor"), "speed unknown | odometer unknown");
    assert_eq!(field(&missing, "Battery 0"), "unknown (no published data)");
    assert!(!missing.contains("settings-ready="));
    assert!(rig
        .text(&["broker", "status"])
        .contains("settings-ready=true"));
    rig.client
        .state_push(
            StateKey::Vehicle,
            &[("state".into(), Val::Text("parked".into()))],
        )
        .unwrap();
    rig.client
        .state_push(
            StateKey::EngineEcu,
            &[
                ("speed".into(), Val::Int(12)),
                ("odometer".into(), Val::Int(12500)),
            ],
        )
        .unwrap();
    rig.client
        .state_push(
            StateKey::Battery0,
            &[
                ("present".into(), Val::Bool(true)),
                ("charge".into(), Val::Int(72)),
                ("state".into(), Val::Text("active".into())),
            ],
        )
        .unwrap();
    rig.client
        .state_push(StateKey::Battery1, &[("present".into(), Val::Bool(false))])
        .unwrap();
    rig.client.fault_raise("vehicle", "20", "").unwrap();
    let output = rig.text(&["status"]);
    assert_table_layout(&output);
    for expected in [
        "speed 12.00 km/h",
        "odometer 12.50 km",
        "active | charge 72.00 %",
        "not present",
        "vehicle: 20",
    ] {
        assert!(output.contains(expected), "{output}");
    }
    assert_eq!(
        field(&output, "Vehicle"),
        "parked | kickstand: unknown | seatbox: unknown | steering: unknown"
    );
    assert_eq!(field(&output, "Faults"), "vehicle: 20");
    assert_eq!(rig.text(&["faults", "vehicle"]), "vehicle  20\n");
    assert_eq!(
        rig.text(&["fault", "list", "vehicle"]),
        rig.text(&["diag", "faults", "vehicle"])
    );
    assert!(!rig
        .cli(&["fault", "typo", "vehicle", "20"])
        .status
        .success());
    assert_eq!(rig.text(&["faults", "vehicle"]), "vehicle  20\n");
}

#[test]
fn gps_status_uses_published_units_and_hides_position_without_a_fix() {
    let mut rig = Rig::new();
    rig.client
        .state_push(
            StateKey::Gps,
            &[
                ("state".into(), Val::Text("fix-established".into())),
                ("fix".into(), Val::Text("3d".into())),
                ("latitude".into(), Val::Text("52.5".into())),
                ("longitude".into(), Val::Text("13.4".into())),
                ("speed".into(), Val::Text("10.8".into())),
                ("altitude".into(), Val::Text("34.5".into())),
                ("satellites-used".into(), Val::Int(5)),
                ("satellites-visible".into(), Val::Int(9)),
            ],
        )
        .unwrap();
    let output = rig.text(&["gps"]);
    assert_table_layout(&output);
    for expected in ["5 used / 9 visible", "52.5", "10.80 km/h", "34.50 m"] {
        assert!(output.contains(expected), "{output}");
    }
    assert_eq!(field(&output, "satellites"), "5 used / 9 visible");
    assert_eq!(field(&output, "latitude"), "52.5");
    assert_eq!(output, rig.text(&["diag", "gps"]));
    rig.client
        .state_push(StateKey::Gps, &[("fix".into(), Val::Text("none".into()))])
        .unwrap();
    assert!(!rig.text(&["gps", "status"]).contains("latitude"));
}

// ------------------------------------------------------------- golden tables

/// The longest key in the block (`power-confirmed-off`) sets the column; every
/// other row pads to it, and no line carries trailing whitespace.
#[test]
fn battery_block_golden_output_aligns_on_the_longest_key() {
    let mut rig = Rig::new();
    rig.client
        .state_push(
            StateKey::Battery0,
            &[
                ("present".into(), Val::Bool(true)),
                ("charge".into(), Val::Int(72)),
                ("voltage".into(), Val::Int(51_230)),
                ("current".into(), Val::Int(-1_200)),
                ("state".into(), Val::Text("active".into())),
                ("fw-version".into(), Val::Text("pack-7".into())),
                ("remaining-capacity".into(), Val::Int(1_500)),
                ("full-capacity".into(), Val::Int(2_000)),
            ],
        )
        .unwrap();
    let output = rig.text(&["battery", "0"]);
    assert_table_layout(&output);
    assert_eq!(
        output,
        concat!(
            "Battery 0\n",
            "  present              true\n",
            "  state                active\n",
            "  charge               72 %\n",
            "  voltage              51.23 V\n",
            "  current              -1.20 A\n",
            "  health               unknown %\n",
            "  cycles               unknown\n",
            "  capacity             1.50 Ah / 2.00 Ah\n",
            "  temperature          unknown [unknown, unknown, unknown, unknown] C\n",
            "  serial               unknown\n",
            "  firmware             pack-7\n",
            "  power-confirmed-off  unknown\n",
            "  faults               none reported\n",
        )
    );
}

/// A `.zck`-paired version report: one section per component, each aligned
/// against its own keys.
#[test]
fn version_report_golden_output_groups_components_into_aligned_sections() {
    let mut rig = Rig::new();
    rig.client
        .state_push(
            StateKey::VersionMdb,
            &[
                ("version".into(), Val::Text("mdb-release".into())),
                ("kernel_check".into(), Val::Text("ok".into())),
            ],
        )
        .unwrap();
    rig.client
        .state_push(
            StateKey::VersionDbc,
            &[("version_id".into(), Val::Text("dbc-id".into()))],
        )
        .unwrap();
    rig.client
        .state_push(
            StateKey::System,
            &[("nrf-fw-version".into(), Val::Text("nrf-3".into()))],
        )
        .unwrap();
    rig.client
        .state_push(
            StateKey::Ota,
            &[
                ("status:mdb".into(), Val::Text("idle".into())),
                ("status:dbc".into(), Val::Text("failed".into())),
                ("update-version:dbc".into(), Val::Text("next-dbc".into())),
                ("error:dbc".into(), Val::Text("download".into())),
                (
                    "error-message:dbc".into(),
                    Val::Text("network unavailable".into()),
                ),
            ],
        )
        .unwrap();
    let output = rig.text(&["version"]);
    assert_table_layout(&output);
    assert_eq!(
        output,
        concat!(
            "MDB  mdb-release\n",
            "  kernel_check  ok\n",
            "DBC  dbc-id\n",
            "nRF  nrf-3\n",
            "ECU  unknown\n",
            "Battery 0  unknown\n",
            "Battery 1  unknown\n",
            "OTA mdb  status=idle\n",
            "OTA dbc  status=failed\n",
            "  update-version  next-dbc\n",
            "  error           download\n",
            "  error-message   network unavailable\n",
        )
    );
}

/// Position rows appear only with a fix, and every unit gets one space.
#[test]
fn gps_report_golden_output_aligns_units_and_hides_position_without_a_fix() {
    let mut rig = Rig::new();
    rig.client
        .state_push(
            StateKey::Gps,
            &[
                ("state".into(), Val::Text("fix-established".into())),
                ("fix".into(), Val::Text("3d".into())),
                ("latitude".into(), Val::Text("52.5".into())),
                ("longitude".into(), Val::Text("13.4".into())),
                ("speed".into(), Val::Text("10.8".into())),
                ("altitude".into(), Val::Text("34.5".into())),
                ("satellites-used".into(), Val::Int(5)),
                ("satellites-visible".into(), Val::Int(9)),
            ],
        )
        .unwrap();
    let output = rig.text(&["gps"]);
    assert_table_layout(&output);
    assert_eq!(
        output,
        concat!(
            "state       fix-established\n",
            "fix         3d\n",
            "active      unknown\n",
            "satellites  5 used / 9 visible\n",
            "latitude    52.5\n",
            "longitude   13.4\n",
            "altitude    34.50 m\n",
            "speed       10.80 km/h\n",
        )
    );
}

/// A block with one entry has the same two-space gap, not padding.
#[test]
fn single_entry_block_golden_output_stays_a_plain_pair() {
    let rig = Rig::new();
    assert_eq!(
        rig.text(&["battery", "aux"]),
        "Battery aux\n  status  unknown (no published data)\n"
    );
    assert_table_layout(&rig.text(&["battery", "aux"]));
}
