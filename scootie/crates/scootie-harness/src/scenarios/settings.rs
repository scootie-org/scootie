//! SET-01…07 — broker settings behaviour.
//!
//! The settings owner is the broker's settings capability, not a separate
//! process, so these scenarios run against the real `scootie-broker` binary and
//! need no service or hardware (`HW = N`). `SET-05` is exercised by the link
//! scenarios (`scenarios/lnk.rs`).

use crate::check;
use crate::scenario::{Ctx, Fail, Hw, Layer, Scenario};

/// Defaults-only: an absent/empty file seeds from the schema (bus unit proved
/// it); these scenarios start from a known non-empty precondition.
fn empty() -> String {
    String::new()
}

fn scooter_override() -> String {
    "[scooter]\nauto-standby-seconds = 450\n".to_string()
}

fn empty_section() -> String {
    "[scooter]\n".to_string()
}

/// SET-01 — boot with `/data/settings.toml` present: the settings state is
/// seeded from TOML plus defaults, and a consumer can never observe an unseeded
/// state (the settings state-ready barrier: the broker binds its socket only after
/// seeding, so a successful connect *is* the seeded state).
fn set_01(ctx: &mut Ctx) -> Result<(), Fail> {
    ctx.step("connect (socket is bound only after the settings capability is seeded)");
    let (ready, seeded) = ctx
        .client
        .status()
        .map_err(|e| Fail::new(format!("status: {e}")))?;
    check!(ready, "broker reports settings not ready after a successful connect");
    // Revision 10: 69 schema keys, 57 of them with defaults.
    check!(seeded == 57, "expected the schema defaults to be seeded, got {seeded}");

    ctx.step("read the TOML override and an untouched default");
    let override_val = ctx.setting("scooter.auto-standby-seconds")?;
    check!(
        override_val.as_deref() == Some("450"),
        "TOML override not seeded: scooter.auto-standby-seconds = {override_val:?} (expected \"450\")"
    );
    let default_val = ctx.setting("alarm.enabled")?;
    check!(
        default_val.as_deref() == Some("true"),
        "schema default not seeded: alarm.enabled = {default_val:?} (expected \"true\")"
    );

    ctx.observe_state("settings", "scooter.auto-standby-seconds", "450");
    ctx.observe_state("settings", "alarm.enabled", "true");
    Ok(())
}

/// SET-02 — a settings write (`HSET`+`PUBLISH` → `State.push`) is persisted to
/// TOML with sections/keys split correctly, and notifies subscribers; a write
/// that changes nothing persists nothing.
fn set_02(ctx: &mut Ctx) -> Result<(), Fail> {
    ctx.step("subscribe to the field, then write it");
    ctx.client
        .state_subscribe(scootie_bus::state_keys_capnp::StateKey::Settings, "scooter.auto-standby-seconds")
        .map_err(|e| Fail::new(format!("state_subscribe: {e}")))?;
    let changed = ctx.write_setting("scooter.auto-standby-seconds", "450")?;
    check!(
        changed == vec!["scooter.auto-standby-seconds".to_string()],
        "write-on-change must report exactly the changed field, got {changed:?}"
    );

    ctx.step("the change is published to subscribers");
    match ctx
        .client
        .next_notification()
        .map_err(|e| Fail::new(format!("next_notification: {e}")))?
    {
        scootie_bus::client::Notification::StateDelta { key, changed } => {
            check!(
                key == scootie_bus::state_keys_capnp::StateKey::Settings,
                "delta for the wrong key: {key:?}"
            );
            let got = changed
                .iter()
                .find(|(n, _)| n == "scooter.auto-standby-seconds")
                .map(|(_, v)| v.to_string());
            check!(
                got.as_deref() == Some("450"),
                "subscriber did not receive the new value: {changed:?}"
            );
        }
        other => return Err(Fail::new(format!("expected a settings state delta, got {other:?}"))),
    }

    ctx.step("the change is persisted to /data/settings.toml, section split intact");
    let toml = std::fs::read_to_string(&ctx.settings_file)
        .map_err(|e| Fail::new(format!("reading {}: {e}", ctx.settings_file.display())))?;
    check!(
        toml.contains("[scooter]"),
        "persisted TOML lost its [scooter] section:\n{toml}"
    );
    check!(
        toml.contains("auto-standby-seconds = 450"),
        "persisted TOML missing the new value:\n{toml}"
    );

    ctx.step("a write that changes nothing is a no-op (write-on-change)");
    let changed = ctx.write_setting("scooter.auto-standby-seconds", "450")?;
    check!(
        changed.is_empty(),
        "re-writing the same value must report no change, got {changed:?}"
    );

    ctx.observe_state("settings", "scooter.auto-standby-seconds", "450");
    Ok(())
}

/// SET-03 — an unknown key, a malformed value, an out-of-enum value or a
/// read-only key is rejected at the boundary: never written to state, never
/// persisted (schema validation at the broker).
fn set_03(ctx: &mut Ctx) -> Result<(), Fail> {
    ctx.step("unknown key is rejected");
    let e = ctx.write_setting_err("scooter.not-a-real-key", "1")?;
    check!(e.contains("unknown settings key"), "unexpected rejection: {e:?}");

    ctx.step("a value that does not parse as its kind is rejected");
    let e = ctx.write_setting_err("scooter.auto-standby-seconds", "not-a-number")?;
    check!(e.contains("not an integer"), "unexpected rejection: {e:?}");

    ctx.step("a value outside the schema enum is rejected");
    let e = ctx.write_setting_err("dashboard.theme", "nonsense")?;
    check!(e.contains("not allowed"), "unexpected rejection: {e:?}");

    ctx.step("a read-only key is rejected");
    let e = ctx.write_setting_err("dashboard.service-mode-active", "true")?;
    check!(e.contains("read-only"), "unexpected rejection: {e:?}");

    ctx.step("nothing rejected reached the state or the file");
    let state = ctx.settings()?;
    check!(
        !state.contains_key("scooter.not-a-real-key"),
        "a rejected key reached the settings state"
    );
    check!(
        state.get("dashboard.theme").map(|v| v.to_string()).as_deref() != Some("nonsense"),
        "a rejected enum value reached the settings state"
    );
    let toml = std::fs::read_to_string(&ctx.settings_file).unwrap_or_default();
    check!(
        !toml.contains("not-a-real-key") && !toml.contains("nonsense"),
        "a rejected write was persisted:\n{toml}"
    );
    Ok(())
}

/// SET-04 — `cellular.apn` is a settings key and publishes; there is no
/// `wwan.nmconnection` key (NetworkManager is removed). Applying the APN is
/// `modem-service`'s step (MDM-03), owned by that unit.
fn set_04(ctx: &mut Ctx) -> Result<(), Fail> {
    ctx.step("write cellular.apn");
    let changed = ctx.write_setting("cellular.apn", "internet.unu")?;
    check!(
        changed == vec!["cellular.apn".to_string()],
        "cellular.apn write did not publish exactly that field: {changed:?}"
    );
    let got = ctx.setting("cellular.apn")?;
    check!(
        got.as_deref() == Some("internet.unu"),
        "cellular.apn not in state: {got:?}"
    );

    ctx.step("no NetworkManager-era key exists");
    check!(
        scootie_bus::state_key_from_wire("wwan.nmconnection").is_none(),
        "wwan.nmconnection is a state key; NetworkManager must be gone"
    );

    ctx.observe_state("settings", "cellular.apn", "internet.unu");
    Ok(())
}

/// SET-06 — an empty `[scooter]` section is treated as a factory reset: the
/// state is seeded from schema defaults only, with no persisted override.
/// (An absent or wholly empty file takes the same `load_overrides` early return
/// — proven by the bus unit's own test.)
fn set_06(ctx: &mut Ctx) -> Result<(), Fail> {
    ctx.step("read a key that has a schema default and no TOML value");
    let v = ctx.setting("scooter.auto-standby-seconds")?;
    check!(
        v.as_deref() == Some("900"),
        "factory reset must seed the schema default: got {v:?} (expected \"900\")"
    );
    let toml = std::fs::read_to_string(&ctx.settings_file).unwrap_or_default();
    check!(
        !toml.contains("auto-standby-seconds = 450"),
        "a stale override survived the factory reset:\n{toml}"
    );
    ctx.observe_state("settings", "scooter.auto-standby-seconds", "900");
    Ok(())
}

/// SET-07 — service mode is a broker RPC (`settings:overlay`): apply snapshots
/// and forces the seven service-mode keys, clear restores them, and the
/// read-only status key stays unwritable from outside.
fn set_07(ctx: &mut Ctx) -> Result<(), Fail> {
    ctx.step("service-mode:on applies the seven-key overlay through the broker RPC");
    let before = ctx.settings()?;
    let before_key = |key: &str| before.get(key).map(|v| v.to_string()).unwrap_or_default();
    ctx.client
        .rpc_call(
            scootie_bus::settings::OVERLAY_METHOD,
            scootie_bus::settings::OVERLAY_APPLY.as_bytes(),
            1_000,
        )
        .map_err(|e| Fail::new(format!("overlay apply: {e}")))?;
    let applied = ctx.settings()?;
    check!(
        applied.get(scootie_bus::settings::OVERLAY_STATUS).map(|v| v.to_string())
            == Some("true".into()),
        "apply must set dashboard.service-mode-active=true"
    );
    for (key, forced) in scootie_bus::settings::OVERLAY_FIELDS {
        check!(
            applied.get(key).map(|v| v.to_string()).as_deref() == Some(forced),
            "apply must force {key}={forced}"
        );
    }
    ctx.observe_state("settings", "dashboard.service-mode-active", "true");

    ctx.step("the status key remains read-only to external writers");
    let err = ctx.write_setting_err("dashboard.service-mode-active", "false")?;
    check!(err.contains("read-only"), "status key rejection was {err:?}");

    ctx.step("an external edit to an overlaid key updates the base, not the effective value");
    ctx.write_setting("alarm.enabled", "true")?;
    check!(
        ctx.setting("alarm.enabled")?.as_deref() == Some("false"),
        "an external edit must not override the active overlay"
    );

    ctx.step("service-mode:off restores the captured values");
    ctx.client
        .rpc_call(
            scootie_bus::settings::OVERLAY_METHOD,
            scootie_bus::settings::OVERLAY_CLEAR.as_bytes(),
            1_000,
        )
        .map_err(|e| Fail::new(format!("overlay clear: {e}")))?;
    let restored = ctx.settings()?;
    check!(
        restored.get(scootie_bus::settings::OVERLAY_STATUS).map(|v| v.to_string())
            == Some("false".into()),
        "clear must set dashboard.service-mode-active=false"
    );
    for (key, _) in scootie_bus::settings::OVERLAY_FIELDS {
        let want = if key == "alarm.enabled" {
            // The external edit above is the user's new base.
            "true".to_string()
        } else {
            before_key(key)
        };
        check!(
            restored.get(key).map(|v| v.to_string()).unwrap_or_default() == want,
            "clear must restore {key}={want}"
        );
    }
    ctx.observe_state("settings", "dashboard.service-mode-active", "false");

    ctx.step("an invalid overlay command is rejected");
    let err = ctx
        .client
        .rpc_call(scootie_bus::settings::OVERLAY_METHOD, b"explode", 1_000)
        .expect_err("invalid overlay command accepted");
    check!(err.contains("unknown service overlay command"), "unexpected rejection: {err:?}");
    Ok(())
}

fn no_toml() -> String {
    empty()
}

pub static SCENARIOS: &[Scenario] = &[
    Scenario {
        id: "SET-01",
        title: "settings seeded from /data/settings.toml before any consumer connects",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: scooter_override,
        run: set_01,
    },
    Scenario {
        id: "SET-02",
        title: "settings write syncs to TOML (sections/keys) and notifies; no-op writes persist nothing",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: no_toml,
        run: set_02,
    },
    Scenario {
        id: "SET-03",
        title: "unknown/malformed/enum/read-only settings keys are rejected at the boundary",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: no_toml,
        run: set_03,
    },
    Scenario {
        id: "SET-04",
        title: "cellular.apn is a settings key and publishes; no wwan.nmconnection exists",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: no_toml,
        run: set_04,
    },
    Scenario {
        id: "SET-06",
        title: "empty [scooter] section is a factory reset: defaults only, nothing persisted",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: empty_section,
        run: set_06,
    },
    Scenario {
        id: "SET-07",
        title: "service-mode overlay RPC: apply forces seven keys, clear restores, status is read-only",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: no_toml,
        run: set_07,
    },
];
