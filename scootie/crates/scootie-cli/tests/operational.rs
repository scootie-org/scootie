use scootie_bus::{
    broker::{self, Broker, Val},
    client::{Client, Notification},
    settings::Schema,
    state_keys_capnp::StateKey,
};
use serde_json::Value;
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
            .env_remove("NO_COLOR")
            .env_remove("CLICOLOR")
            .env_remove("CLICOLOR_FORCE")
            .arg("--socket")
            .arg(self.dir.join("bus.sock"))
            .args(args)
            .output()
            .unwrap()
    }
    fn cli_env(&self, args: &[&str], envs: &[(&str, &str)]) -> std::process::Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_scootie-cli"));
        cmd.env_remove("NO_COLOR")
            .env_remove("CLICOLOR")
            .env_remove("CLICOLOR_FORCE");
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.arg("--socket")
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
    fn json(&self, args: &[&str]) -> Value {
        let mut full = args.to_vec();
        full.push("--json");
        let raw = self.text(&full);
        serde_json::from_str(&raw).unwrap_or_else(|e| panic!("invalid JSON ({e}): {raw}"))
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if let Some(next) = chars.next() {
                if next == '[' {
                    for seq in chars.by_ref() {
                        if ('@'..='~').contains(&seq) {
                            break;
                        }
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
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
/// values in one visual column (counting Unicode chars, ignoring ANSI).
fn assert_table_layout(output: &str) {
    let plain = strip_ansi(output);
    for line in plain.lines() {
        assert_eq!(line, line.trim_end(), "trailing whitespace in {line:?}");
    }
    let mut column: Option<usize> = None;
    for line in plain.lines() {
        if line.trim().is_empty() || !line.starts_with(' ') {
            column = None;
            continue;
        }
        let indent = line.chars().take_while(|c| *c == ' ').count();
        let rest: String = line.chars().skip(indent).collect();
        let gap = rest.find("  ").expect("a block line needs a two-space gap");
        let before_gap_chars = rest[..gap].chars().count();
        let after_gap = &rest[gap..];
        let gap_spaces = after_gap.chars().take_while(|c| *c == ' ').count();
        let value_column = indent + before_gap_chars + gap_spaces;
        if let Some(expected) = column {
            assert_eq!(
                expected, value_column,
                "unaligned value in {line:?} (got {value_column}, expected {expected})\n{plain}"
            );
        } else {
            column = Some(value_column);
        }
    }
}

/// The value printed for `key` in an aligned block (the first match).
fn field(output: &str, key: &str) -> String {
    let plain = strip_ansi(output);
    plain
        .lines()
        .find_map(|line| {
            let after = line.trim_start().strip_prefix(key)?;
            after
                .starts_with("  ")
                .then(|| after.trim_start().to_string())
        })
        .unwrap_or_else(|| panic!("no {key:?} row in:\n{plain}"))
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
fn invalid_button_commands_do_not_change_input_state_and_exit_2() {
    let mut rig = Rig::new();
    for args in [
        vec!["button"],
        vec!["button", "tap"],
        vec!["button", "tap-unknown"],
        vec!["button", "invalid", "brakeleft"],
        vec!["button", "tap", "brakeleft", "extra"],
    ] {
        let out = rig.cli(&args);
        assert_eq!(out.status.code(), Some(2), "expected exit 2 for {args:?}");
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
                ("temperature:0".into(), Val::Int(23)),
                ("temperature:1".into(), Val::Int(24)),
                ("temperature:2".into(), Val::Int(25)),
                ("temperature:3".into(), Val::Int(24)),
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
        "── Battery 0",
        "[███████░░░] 72%",
        "51.23 V",
        "-1.20 A",
        "24 °C [23, 24, 25, 24]",
        "bms-fault",
        "── Battery 1",
        "── Aux Battery",
        "no published data",
        "── CB Battery",
        "3.75 V",
        "1.50 Ah / 2.00 Ah",
    ] {
        assert!(output.contains(expected), "missing {expected:?}: {output}");
    }
    assert_eq!(field(&output, "Faults"), "● bms-fault");
    assert!(!output.contains("Wh"));
    assert!(!output.contains("72 %"));
    let one = rig.text(&["battery", "status", "0"]);
    assert!(one.contains("pack-7"));
    assert!(!one.contains("Battery 1"));
    assert_eq!(one, rig.text(&["diag", "battery", "0"]));
    assert_eq!(rig.cli(&["battery", "9"]).status.code(), Some(2));

    let j = rig.json(&["battery", "0"]);
    assert_eq!(j["0"]["charge_percent"], 72.0);
    assert_eq!(j["0"]["firmware"], "pack-7");
    assert_eq!(j["0"]["faults"], serde_json::json!(["bms-fault"]));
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
                (
                    "installed-version:dbc".into(),
                    Val::Text("pending-dbc".into()),
                ),
                (
                    "preflight-result:dbc".into(),
                    Val::Text("pending-reboot".into()),
                ),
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
    assert_eq!(field(&output, "MDB"), "mdb-release");
    assert_eq!(field(&output, "Kernel check"), "● ok");
    assert_eq!(field(&output, "DBC"), "dbc-id");
    assert_eq!(field(&output, "nRF"), "nrf-3");
    assert_eq!(field(&output, "ECU"), "—");
    assert_eq!(field(&output, "Battery 0"), "—");
    assert_eq!(field(&output, "OTA (MDB)"), "● idle");
    assert_eq!(field(&output, "OTA (DBC)"), "● failed");
    assert_eq!(field(&output, "Update version"), "next-dbc");
    assert_eq!(field(&output, "Installed version"), "pending-dbc");
    assert_eq!(field(&output, "MDB preflight"), "pending-reboot");
    assert_eq!(field(&output, "Error"), "download");
    assert_eq!(field(&output, "Error detail"), "network unavailable");
    assert!(!output.contains("status=idle"));
    assert!(!output.contains("OTA: system="));
    assert_eq!(output, rig.text(&["diag", "version"]));

    let j = rig.json(&["version"]);
    assert_eq!(j["mdb"]["version"], "mdb-release");
    assert_eq!(j["dbc"]["version"], "dbc-id");
    assert_eq!(j["nrf"], "nrf-3");
    assert_eq!(j["ota"]["dbc"]["status"], "failed");
    assert_eq!(j["ota"]["dbc"]["installed_version"], "pending-dbc");
    assert_eq!(j["ota"]["dbc"]["preflight_result"], "pending-reboot");
    assert_eq!(
        j["ota"]["mdb"]["installed_version"],
        serde_json::Value::Null
    );
    assert_eq!(j["ota"]["dbc"]["error_message"], "network unavailable");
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
        assert!(output.contains("request sent"));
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
    assert_eq!(rig.cli(&["lock", "force"]).status.code(), Some(2));
    assert_eq!(rig.client.queue_receive("scooter:state", 1).unwrap(), None);
    let status = rig.text(&["vehicle", "status"]);
    assert_table_layout(&status);
    assert_eq!(field(&status, "State"), "● ready-to-drive");
    assert_eq!(field(&status, "Handlebar lock"), "—");
    assert_eq!(field(&status, "Seatbox"), "—");

    let j = rig.json(&["vehicle"]);
    assert_eq!(j["state"], "ready-to-drive");
}

#[test]
fn missing_broker_never_reports_a_successful_lock() {
    let output = Command::new(env!("CARGO_BIN_EXE_scootie-cli"))
        .args(["--socket", "/no-such-scootie-cli-test.sock", "lock"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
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
    assert_eq!(field(&output, "Registration"), "● home");
    assert_eq!(field(&output, "Internet status"), "● connected");
    assert_eq!(field(&output, "SIM status"), "● present");
    assert_eq!(field(&output, "APN (modem profile)"), "provider.auto.apn");
    assert_eq!(field(&output, "Link quality"), "73%");
    assert_eq!(field(&output, "Access tech"), "lte");
    assert!(!output.contains("secret"));

    let j = rig.json(&["modem"]);
    assert_eq!(j["registration"], "home");
    assert_eq!(j["link_quality_percent"], 73);
    assert!(!j.to_string().contains("secret"));

    rig.client
        .state_push(
            StateKey::Internet,
            &[("signal-quality".into(), Val::Text("255".into()))],
        )
        .unwrap();
    assert_eq!(field(&rig.text(&["modem"]), "Link quality"), "—");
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
    assert_eq!(field(&output, "Present"), "false");
    assert_eq!(field(&output, "Power confirmed off"), "false");
    assert_eq!(field(&output, "Faults"), "● power-off-unconfirmed");
    rig.client
        .state_push(
            StateKey::Battery1,
            &[("power-confirmed-off".into(), Val::Absent)],
        )
        .unwrap();
    assert_eq!(
        field(&rig.text(&["battery", "1"]), "Power confirmed off"),
        "—"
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
    assert_eq!(field(&missing, "SIM lock"), "—");
    assert_eq!(field(&missing, "Error state"), "—");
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
    assert_eq!(field(&known, "Error state"), "none");
    rig.client
        .state_push(
            StateKey::Modem,
            &[("power-state".into(), Val::Text("off".into()))],
        )
        .unwrap();
    let unavailable = rig.text(&["modem"]);
    assert_eq!(field(&unavailable, "SIM lock"), "—");
    assert_eq!(field(&unavailable, "Error state"), "—");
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
    assert_eq!(field(&locked, "SIM lock"), "● pin");
    assert_eq!(field(&locked, "Error state"), "● sim-locked");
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
    assert_eq!(field(&output, "Connection status"), "● connected");
    assert_eq!(field(&output, "Internet status"), "● disconnected");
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
    assert_eq!(field(&output, "Connection status"), "● disconnected");
    assert_eq!(field(&output, "APN (modem profile)"), "—");
}

#[test]
fn help_and_registry_work_offline_with_success_status() {
    for args in [
        vec![],
        vec!["--help"],
        vec!["help", "modem"],
        vec!["help", "status"],
        vec!["help", "lock"],
        vec!["help", "unlock"],
        vec!["help", "open"],
        vec!["help", "keys"],
        vec!["settings", "--help"],
        vec!["modem", "apn", "--help"],
        vec!["diag", "--help"],
        vec!["gps", "-h"],
        vec!["keys"],
        vec!["keys", "--json"],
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

    let keys_out = Command::new(env!("CARGO_BIN_EXE_scootie-cli"))
        .args(["keys"])
        .output()
        .unwrap();
    let text = String::from_utf8(keys_out.stdout).unwrap();
    assert!(text.starts_with("KEY"), "{text}");
    assert!(text.contains("OWNER"), "{text}");
    assert!(
        !text.contains('\t'),
        "keys must use aligned columns, not tabs"
    );

    let keys_json = Command::new(env!("CARGO_BIN_EXE_scootie-cli"))
        .args(["keys", "--json"])
        .output()
        .unwrap();
    let parsed: Value = serde_json::from_slice(&keys_json.stdout).unwrap();
    assert!(parsed.as_array().is_some_and(|a| !a.is_empty()));
}

#[test]
fn settings_and_apn_use_validated_storage_and_distinguish_saved_from_applied() {
    let mut rig = Rig::new();
    assert!(rig
        .text(&["settings", "set", "cellular.apn", "internet.test"])
        .contains("saved cellular.apn"));
    // Single-key get stays bare and script-friendly.
    assert_eq!(
        rig.text(&["settings", "get", "cellular.apn"]),
        "internet.test\n"
    );
    let list = rig.text(&["settings", "list"]);
    assert_table_layout(&list);
    assert!(list.contains("── cellular"), "{list}");
    assert!(list.contains("── alarm"), "{list}");
    assert_eq!(list, rig.text(&["settings", "get"]));
    assert_eq!(rig.text(&["settings"]), list);

    let multi = rig.text(&["settings", "get", "cellular.apn", "alarm.enabled"]);
    assert_table_layout(&multi);
    assert!(multi.contains("cellular.apn"), "{multi}");
    assert!(multi.contains("internet.test"), "{multi}");

    let j = rig.json(&["settings"]);
    assert_eq!(j["cellular.apn"], "internet.test");
    let j_one = rig.json(&["settings", "get", "cellular.apn"]);
    assert_eq!(j_one["cellular.apn"], "internet.test");

    assert!(!rig
        .cli(&["settings", "get", "nonexistent.key"])
        .status
        .success());
    assert!(!rig
        .cli(&["settings", "set", "nonexistent.key", "value"])
        .status
        .success());
    assert_eq!(
        rig.cli(&["settings", "set", "cellular.apn", "bad", "extra"])
            .status
            .code(),
        Some(2)
    );
    assert!(rig
        .text(&["modem", "apn", "set", "next.test"])
        .contains("APN setting saved"));
    assert_eq!(
        rig.text(&["settings", "get", "cellular.apn"]),
        "next.test\n"
    );
    let apn = rig.text(&["modem", "apn"]);
    assert_table_layout(&apn);
    assert_eq!(field(&apn, "Configured APN"), "next.test");
    assert_eq!(field(&apn, "Modem profile APN"), "—");
    rig.client
        .state_push(
            StateKey::Modem,
            &[("apn".into(), Val::Text("old.test".into()))],
        )
        .unwrap();
    assert_eq!(
        field(&rig.text(&["modem", "apn", "get"]), "Modem profile APN"),
        "old.test"
    );
    rig.text(&["modem", "apn", "set", ""]);
    // Empty setting value produces no spurious blank line.
    assert_eq!(rig.text(&["settings", "get", "cellular.apn"]), "");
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
        assert!(output.contains("request sent"));
        assert_eq!(
            rig.client.queue_receive(queue, 1).unwrap().as_deref(),
            Some(payload.as_bytes())
        );
        assert!(rig.client.state_get(StateKey::Vehicle).unwrap().is_empty());
        assert!(rig.client.state_get(StateKey::Modem).unwrap().is_empty());
    }
    assert_eq!(
        rig.cli(&["modem", "disable", "force"]).status.code(),
        Some(2)
    );
    assert_eq!(rig.client.queue_receive("scooter:modem", 1).unwrap(), None);
}

#[test]
fn consolidated_status_shows_unknowns_live_metrics_and_reported_faults() {
    let mut rig = Rig::new();
    let missing = rig.text(&["status"]);
    assert_table_layout(&missing);
    assert!(missing.contains("── Vehicle"), "{missing}");
    assert!(missing.contains("── Map"), "{missing}");
    assert!(missing.contains("── Batteries"), "{missing}");
    assert!(missing.contains("── Connectivity"), "{missing}");
    assert!(missing.contains("── Faults"), "{missing}");
    assert_eq!(field(&missing, "State"), "—");
    assert_eq!(field(&missing, "Speed"), "—");
    assert_eq!(field(&missing, "Battery 0"), "—");
    assert_eq!(field(&missing, "Active"), "● none");
    assert!(!missing.contains("groups:"));
    assert!(!missing.contains("settings-ready="));

    // Piped broker status keeps `settings-ready=true` for bench-check.sh.
    let broker_plain = rig.text(&["broker", "status"]);
    assert!(
        broker_plain.contains("settings-ready=true"),
        "{broker_plain}"
    );
    assert!(!broker_plain.contains("\x1b["));

    let broker_json = rig.json(&["broker", "status"]);
    assert_eq!(broker_json["settings_ready"], true);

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
            StateKey::System,
            &[
                (
                    "map-version".into(),
                    Val::Text("maps-20261216T180500Z".into()),
                ),
                ("map-region".into(), Val::Text("niedersachsen".into())),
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
    rig.client.fault_raise("vehicle", "20").unwrap();
    let output = rig.text(&["status"]);
    assert_table_layout(&output);
    assert_eq!(field(&output, "State"), "● parked");
    assert_eq!(field(&output, "Map version"), "maps-20261216T180500Z");
    assert_eq!(field(&output, "Map region"), "niedersachsen");
    assert_eq!(field(&output, "Speed"), "12.00 km/h");
    assert_eq!(field(&output, "Odometer"), "12.50 km");
    assert!(field(&output, "Battery 0").contains("[███████░░░] 72%"));
    assert!(field(&output, "Battery 0").contains("● active"));
    assert_eq!(field(&output, "Battery 1"), "not present");
    assert_eq!(
        field(&output, "vehicle"),
        "● 20  Saved vehicle state restore refused"
    );

    let status_json = rig.json(&["status"]);
    assert_eq!(status_json["vehicle"]["state"], "parked");
    assert_eq!(status_json["vehicle"]["odometer_km"], 12.5);
    assert_eq!(status_json["map"]["version"], "maps-20261216T180500Z");
    assert_eq!(status_json["map"]["region"], "niedersachsen");
    assert_eq!(status_json["batteries"]["0"]["charge_percent"], 72.0);
    assert_eq!(status_json["faults"][0]["group"], "vehicle");
    assert_eq!(status_json["faults"][0]["code"], "20");
    assert_eq!(
        status_json["faults"][0]["description"],
        "Saved vehicle state restore refused"
    );

    let faults = rig.text(&["faults", "vehicle"]);
    assert_table_layout(&faults);
    assert_eq!(
        field(&faults, "vehicle"),
        "● 20  Saved vehicle state restore refused"
    );
    assert_eq!(
        rig.text(&["fault", "list", "vehicle"]),
        rig.text(&["diag", "faults", "vehicle"])
    );
    assert_eq!(
        rig.cli(&["fault", "typo", "vehicle", "20"]).status.code(),
        Some(2)
    );
    let faults_json = rig.json(&["faults", "vehicle"]);
    assert_eq!(faults_json["faults"][0]["code"], "20");
    assert_eq!(
        faults_json["faults"][0]["description"],
        "Saved vehicle state restore refused"
    );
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
    assert_eq!(field(&output, "State"), "● fix-established");
    assert_eq!(field(&output, "Fix"), "● 3d");
    assert_eq!(field(&output, "Satellites"), "5 used / 9 visible");
    assert_eq!(field(&output, "Latitude"), "52.5");
    assert_eq!(field(&output, "Longitude"), "13.4");
    assert_eq!(field(&output, "Altitude"), "34.50 m");
    assert_eq!(field(&output, "Speed"), "10.80 km/h");
    assert_eq!(output, rig.text(&["diag", "gps"]));

    let j = rig.json(&["gps"]);
    assert_eq!(j["fix"], "3d");
    assert_eq!(j["latitude"], "52.5");
    assert_eq!(j["satellites_used"], 5);

    rig.client
        .state_push(StateKey::Gps, &[("fix".into(), Val::Text("none".into()))])
        .unwrap();
    assert!(!rig.text(&["gps", "status"]).contains("Latitude"));
}

#[test]
fn get_piped_hard_contract_emits_raw_key_eq_value_without_ansi_or_indent() {
    let mut rig = Rig::new();
    // Empty state emits zero bytes (no extra blank line).
    assert_eq!(rig.text(&["get", "engine-ecu"]), "");

    rig.client
        .state_push(
            StateKey::System,
            &[
                ("usb0-gate".into(), Val::Text("allow".into())),
                ("nrf-fw-version".into(), Val::Text("v2.1".into())),
            ],
        )
        .unwrap();
    let raw = rig.text(&["get", "system"]);
    assert!(
        !raw.contains("\x1b["),
        "piped get must have zero ANSI codes"
    );
    assert!(
        raw.lines().any(|l| l == "usb0-gate=allow"),
        "expected exact ^usb0-gate=allow line in:\n{raw}"
    );
    assert!(raw.lines().all(|l| !l.starts_with(' ')));

    // Forced color still keeps key=value with zero leading indent.
    let colored = rig.text(&["--color=always", "get", "system"]);
    assert!(colored.contains("\x1b["));
    assert_eq!(strip_ansi(&colored), raw);

    // JSON works on `get` too.
    let j = rig.json(&["get", "system"]);
    assert_eq!(j["usb0-gate"], "allow");
}

#[test]
fn color_flags_and_no_color_env_preserve_identical_alignment() {
    let mut rig = Rig::new();
    rig.client
        .state_push(
            StateKey::Vehicle,
            &[("state".into(), Val::Text("parked".into()))],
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

    let plain = rig.text(&["--no-color", "status"]);
    let colored = rig.text(&["--color=always", "status"]);
    assert!(!plain.contains("\x1b["));
    assert!(colored.contains("\x1b["));
    assert_eq!(strip_ansi(&colored), plain);
    assert_table_layout(&colored);

    // CLICOLOR_FORCE=1 enables color; NO_COLOR=1 disables it even with CLICOLOR_FORCE=1.
    let forced = rig.cli_env(&["status"], &[("CLICOLOR_FORCE", "1")]);
    assert!(String::from_utf8(forced.stdout).unwrap().contains("\x1b["));

    let disabled = rig.cli_env(&["status"], &[("CLICOLOR_FORCE", "1"), ("NO_COLOR", "1")]);
    assert!(!String::from_utf8(disabled.stdout)
        .unwrap()
        .contains("\x1b["));

    // Styled broker status when color is enabled.
    let broker_colored = rig.text(&["--color=always", "broker", "status"]);
    assert!(broker_colored.contains("\x1b["));
    assert!(strip_ansi(&broker_colored).contains("── Broker"));
    assert_table_layout(&broker_colored);
}

#[test]
fn queue_validates_arity_and_wait_ms_with_exit_code_2() {
    let rig = Rig::new();
    for bad in [
        vec!["queue"],
        vec!["queue", "send", "q"],
        vec!["queue", "send", "q", "payload", "extra"],
        vec!["queue", "recv"],
        vec!["queue", "recv", "q", "not-a-number"],
        vec!["queue", "recv", "q", "-5"],
        vec!["queue", "recv", "q", "10", "extra"],
    ] {
        let out = rig.cli(&bad);
        assert_eq!(out.status.code(), Some(2), "expected exit 2 for {bad:?}");
    }
    assert_eq!(rig.text(&["queue", "send", "q", "hello"]), "queued\n");
    assert_eq!(rig.text(&["queue", "recv", "q", "10"]), "hello\n");
    assert_eq!(rig.text(&["queue", "recv", "q"]), "empty\n");
}

// ------------------------------------------------------------- golden tables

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
            "── Battery 0  ● active ─────────────────────────────\n",
            "  Present              true\n",
            "  State                ● active\n",
            "  Charge               [███████░░░] 72%\n",
            "  Voltage              51.23 V\n",
            "  Current              -1.20 A\n",
            "  Health               —\n",
            "  Cycles               —\n",
            "  Capacity             1.50 Ah / 2.00 Ah\n",
            "  Temperature          —\n",
            "  Serial               —\n",
            "  Firmware             pack-7\n",
            "  Power confirmed off  —\n",
            "  Faults               ● none\n",
        )
    );
}

#[test]
fn version_report_golden_output_uses_single_global_alignment() {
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
            "── Versions ────────────────────────────────────────\n",
            "  MDB               mdb-release\n",
            "    Kernel check    ● ok\n",
            "  DBC               dbc-id\n",
            "  nRF               nrf-3\n",
            "  ECU               —\n",
            "  Battery 0         —\n",
            "  Battery 1         —\n",
            "\n",
            "── OTA ─────────────────────────────────────────────\n",
            "  OTA (MDB)         ● idle\n",
            "  OTA (DBC)         ● failed\n",
            "    Update version  next-dbc\n",
            "    Error           download\n",
            "    Error detail    network unavailable\n",
        )
    );
}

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
            "── GPS ─────────────────────────────────────────────\n",
            "  State       ● fix-established\n",
            "  Fix         ● 3d\n",
            "  Active      —\n",
            "  Satellites  5 used / 9 visible\n",
            "  Latitude    52.5\n",
            "  Longitude   13.4\n",
            "  Altitude    34.50 m\n",
            "  Speed       10.80 km/h\n",
        )
    );
}

#[test]
fn single_entry_block_golden_output_stays_clean() {
    let rig = Rig::new();
    let output = rig.text(&["battery", "aux"]);
    assert_eq!(
        output,
        concat!(
            "── Aux Battery  no data ────────────────────────────\n",
            "  Status  no published data\n",
        )
    );
    assert_table_layout(&output);
}
