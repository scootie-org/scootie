//! Feature-free consistency test between the applet manifest and this crate's
//! `Cargo.toml`. Always compiled, so `cargo test --workspace` (default features
//! `[]`) proves the two sources of truth still line up and the preset wiring for
//! *both* boards — including the host-blocked DBC build — is correct.

use std::fs;
use std::path::PathBuf;

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read_table(path: &PathBuf) -> toml::value::Table {
    let text = fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
    text.parse::<toml::Value>()
        .unwrap_or_else(|error| panic!("cannot parse {}: {error}", path.display()))
        .as_table()
        .unwrap_or_else(|| panic!("{} is not a table", path.display()))
        .clone()
}

fn applets(manifest: &toml::value::Table) -> toml::value::Table {
    manifest["applets"]
        .as_table()
        .expect("applets.toml has no [applets] table")
        .clone()
}

fn feature_of(applets: &toml::value::Table, name: &str) -> String {
    applets
        .get(name)
        .unwrap_or_else(|| panic!("preset names undeclared applet {name:?}"))
        .get("feature")
        .and_then(toml::Value::as_str)
        .unwrap_or_else(|| panic!("applet {name:?} has no string `feature`"))
        .to_string()
}

fn preset(applets: &toml::value::Table, manifest: &toml::value::Table, board: &str) -> Vec<String> {
    let names = manifest["presets"][board]
        .as_array()
        .unwrap_or_else(|| panic!("applets.toml has no [presets] {board} array"));
    let mut features: Vec<String> = names
        .iter()
        .map(|value| {
            let name = value
                .as_str()
                .unwrap_or_else(|| panic!("presets.{board} contains a non-string entry"));
            feature_of(applets, name)
        })
        .collect();
    features.sort();
    features
}

fn declared_features<'a>(cargo: &'a toml::value::Table, section: &str) -> Vec<String> {
    cargo[section]
        .as_table()
        .unwrap_or_else(|| panic!("Cargo.toml has no [{section}] table"))
        .keys()
        .cloned()
        .collect()
}

#[test]
fn manifest_matches_cargo_features_and_presets() {
    let root = manifest_dir();
    let manifest = read_table(&root.join("../../applets.toml"));
    let cargo = read_table(&root.join("Cargo.toml"));
    let applets = applets(&manifest);

    let features = declared_features(&cargo, "features");
    let feature_set: std::collections::BTreeSet<&str> =
        features.iter().map(String::as_str).collect();

    // Every applet's `feature` is a real `[features]` key, and its name follows
    // the `applet-<applet>` rule (so build.rs' CARGO_FEATURE_* lookup is sound).
    let mut claimed: Vec<String> = Vec::new();
    for (name, entry) in &applets {
        let feature = entry
            .get("feature")
            .and_then(toml::Value::as_str)
            .unwrap_or_else(|| panic!("applet {name:?} has no string `feature`"));
        assert_eq!(
            feature,
            format!("applet-{name}"),
            "applet {name:?} must use feature applet-{name}"
        );
        assert!(
            feature_set.contains(feature),
            "applet {name:?}: feature {feature:?} missing from Cargo.toml [features]"
        );
        claimed.push(feature.to_string());
    }

    // Every `applet-*` feature is claimed by exactly one applet (no orphan or
    // duplicate arm, so the dispatch table and --list cannot disagree).
    claimed.sort();
    let mut deduped = claimed.clone();
    deduped.dedup();
    assert_eq!(deduped.len(), claimed.len(), "duplicate applet-* features");
    let mut declared_applet_features: Vec<String> = features
        .iter()
        .filter(|feature| feature.starts_with("applet-"))
        .cloned()
        .collect();
    declared_applet_features.sort();
    assert_eq!(
        declared_applet_features, claimed,
        "Cargo.toml declares applet-* features the manifest does not claim"
    );

    // Presets name only declared applets...
    for board in ["mdb", "dbc"] {
        let _ = preset(&applets, &manifest, board);
    }
    let union: std::collections::BTreeSet<&str> = ["mdb", "dbc"]
        .iter()
        .flat_map(|board| manifest["presets"][*board].as_array().unwrap())
        .map(|value| value.as_str().unwrap())
        .collect();
    assert_eq!(
        union.len(),
        applets.len(),
        "the mdb+dbc union must cover every declared applet"
    );

    // ...and each convenience feature equals its preset exactly (order included,
    // since the manifest is the single source of truth).
    for board in ["mdb", "dbc"] {
        let preset_features = preset(&applets, &manifest, board);
        let mut cargo_features: Vec<String> = cargo["features"][board]
            .as_array()
            .unwrap_or_else(|| panic!("Cargo.toml has no `{board}` convenience feature"))
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .expect("feature entry is a string")
                    .to_string()
            })
            .collect();
        let manifest_order: Vec<String> = manifest["presets"][board]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| feature_of(&applets, value.as_str().unwrap()))
            .collect();
        assert_eq!(
            cargo_features, manifest_order,
            "Cargo.toml `{board}` must equal applets.toml presets.{board} exactly"
        );
        cargo_features.sort();
        assert_eq!(cargo_features, preset_features);
    }

    // DBC omits every MDB-only applet, and MDB carries no UI.
    let mdb: Vec<&str> = manifest["presets"]["mdb"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect();
    let dbc: Vec<&str> = manifest["presets"]["dbc"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect();
    assert!(!mdb.contains(&"ui"), "MDB preset must not contain ui");
    for applet in [
        "modem",
        "uplink",
        "vehicle",
        "battery",
        "motion",
        "ecu",
        "keycard",
        "alarm",
        "pm",
        "bluetooth",
    ] {
        assert!(
            !dbc.contains(&applet),
            "DBC preset must not contain {applet}"
        );
    }
}
