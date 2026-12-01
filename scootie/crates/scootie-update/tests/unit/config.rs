use super::*;
use scootie_bus::broker::Val;

/// The release origin is scootie-org. `settings.capnp` is the source of truth
/// for both the schema defaults and the broker's seeded state, so compiled
/// defaults and schema defaults must stay aligned.
#[test]
fn settings_schema_release_default_is_scootie() {
    let schema = scootie_bus::settings::Schema::load();
    for key in ["updates.dbc.releases-url", "updates.mdb.releases-url"] {
        let def = schema.get(key).unwrap_or_else(|| panic!("{key} missing"));
        assert_eq!(
            def.default, "https://scootie-org.github.io/scootie/releases",
            "{key} default must be the scootie-org GitHub Pages release origin"
        );
    }
    assert_eq!(
        ServiceConfig::default().releases_url,
        "https://scootie-org.github.io/scootie/releases",
        "compiled default must match the settings default"
    );
}

/// A settings value wins over the CLI/default config value (`config.rs`
/// precedence: live settings over CLI over default).
#[test]
fn settings_release_url_overrides_config() {
    let cfg = ServiceConfig {
        releases_url: "https://cli.invalid/releases".to_string(),
        ..ServiceConfig::default()
    };
    let mut fields = std::collections::BTreeMap::new();
    fields.insert(
        "updates.mdb.releases-url".to_string(),
        Val::Text("https://settings.invalid/releases".to_string()),
    );
    let live = LiveSettings::from_fields(Component::Mdb, &fields);
    assert_eq!(
        effective_releases_url(&live, &cfg),
        "https://settings.invalid/releases"
    );

    // An empty settings value is unset, so the config value survives.
    fields.insert(
        "updates.mdb.releases-url".to_string(),
        Val::Text(String::new()),
    );
    let live = LiveSettings::from_fields(Component::Mdb, &fields);
    assert_eq!(effective_releases_url(&live, &cfg), cfg.releases_url);
}

/// Channel default: nightly MDB updates gate, nothing else does; an explicit
/// CLI pin wins in both directions.
#[test]
fn commit_gate_default_matches_channel_policy() {
    let mdb = ServiceConfig::new(Component::Mdb);
    let dbc = ServiceConfig::new(Component::Dbc);
    assert!(effective_commit_gate(&mdb, Some(Channel::Nightly)));
    for channel in [Some(Channel::Stable), Some(Channel::Testing), None] {
        assert!(!effective_commit_gate(&mdb, channel));
    }
    assert!(!effective_commit_gate(&dbc, Some(Channel::Nightly)));

    // An explicit CLI pin wins over the channel default, both ways.
    let off = ServiceConfig {
        commit_gate: Some(false),
        ..ServiceConfig::new(Component::Mdb)
    };
    assert!(!effective_commit_gate(&off, Some(Channel::Nightly)));
    let on = ServiceConfig {
        commit_gate: Some(true),
        ..ServiceConfig::new(Component::Dbc)
    };
    assert!(effective_commit_gate(&on, Some(Channel::Stable)));
}

/// The two boards' floors and the shared deadline match the board defaults.
#[test]
fn commit_gate_limits_are_the_boards_defaults() {
    let mdb = ServiceConfig::new(Component::Mdb);
    let dbc = ServiceConfig::new(Component::Dbc);
    assert_eq!(mdb.commit_gate_floor_ms, 180_000);
    assert_eq!(dbc.commit_gate_floor_ms, 60_000);
    assert_eq!(mdb.commit_gate_deadline_ms, 20 * 60_000);
}
