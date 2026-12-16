//! Cloud configuration and one-time legacy YAML migration.
//!
//! On device, cloud credentials live only in the broker `settings` hash:
//! `cloud.enabled`, `cloud.identifier`, `cloud.server-url` and `cloud.token`.
//! The old `/data/uplink-service/uplink.yaml` file is read once only when
//! `cloud.enabled` is absent from settings; its values are seeded into the
//! settings hash and the file is renamed to `uplink.yaml.migrated`. No new
//! configuration file is created.
//!
//! The legacy YAML parser remains for that migration and for an explicit
//! development `--config` file. It reads `uplink.server_url`,
//! `scooter.identifier`, `scooter.token` and top-level `environment`; unknown
//! keys are ignored.

use std::fs;
use std::path::{Path, PathBuf};

use scootie_bus::broker::Val;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::StateBus;

/// Legacy configuration file migrated into bus settings on first start.
pub const LEGACY_PATH: &str = "/data/uplink-service/uplink.yaml";

/// The subset of the YAML config file the service consumes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileConfig {
    pub server_url: String,
    pub identifier: String,
    pub token: String,
    /// `production` or `development`; empty means "not configured".
    pub environment: String,
}

/// Bus settings key that makes the `cloud.*` credentials authoritative.
pub const KEY_CLOUD_ENABLED: &str = "cloud.enabled";
pub const KEY_CLOUD_IDENTIFIER: &str = "cloud.identifier";
pub const KEY_CLOUD_SERVER_URL: &str = "cloud.server-url";
pub const KEY_CLOUD_TOKEN: &str = "cloud.token";

/// The path a legacy file is renamed to after a successful seed.
pub fn migrated_path(legacy_path: &Path) -> PathBuf {
    let mut name = legacy_path.as_os_str().to_os_string();
    name.push(".migrated");
    PathBuf::from(name)
}

/// Seed legacy YAML credentials into the broker settings hash once.
///
/// Returns `Ok(true)` when a file was migrated and renamed, `Ok(false)` when
/// there was nothing to do (settings already have `cloud.enabled`, or the file
/// does not exist), and `Err` when reading or seeding failed. The file is
/// renamed only after the settings push succeeds, so a failed migration keeps
/// the legacy file intact.
pub fn migrate_legacy_config(bus: &mut impl StateBus, legacy_path: &Path) -> Result<bool, String> {
    let existing = bus
        .state_get_fresh(StateKey::Settings)
        .map_err(|e| format!("read settings: {e}"))?;
    if existing.contains_key(KEY_CLOUD_ENABLED) {
        return Ok(false);
    }
    let text = match fs::read_to_string(legacy_path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(format!(
                "read legacy config {}: {error}",
                legacy_path.display()
            ))
        }
    };
    let file = parse(&text);
    let has_values =
        !file.server_url.is_empty() || !file.identifier.is_empty() || !file.token.is_empty();
    let fields = [
        (
            KEY_CLOUD_ENABLED.to_string(),
            Val::Text(if has_values { "true" } else { "false" }.to_string()),
        ),
        (
            KEY_CLOUD_IDENTIFIER.to_string(),
            Val::Text(file.identifier.clone()),
        ),
        (
            KEY_CLOUD_SERVER_URL.to_string(),
            Val::Text(file.server_url.clone()),
        ),
        (KEY_CLOUD_TOKEN.to_string(), Val::Text(file.token.clone())),
    ];
    bus.state_push(StateKey::Settings, &fields)
        .map_err(|e| format!("seed cloud settings: {e}"))?;
    let migrated = migrated_path(legacy_path);
    fs::rename(legacy_path, &migrated).map_err(|e| {
        format!(
            "rename legacy config {} to {}: {e}",
            legacy_path.display(),
            migrated.display()
        )
    })?;
    log::info!(
        "migrated legacy config {} into cloud.* bus settings; renamed to {}",
        legacy_path.display(),
        migrated.display()
    );
    Ok(true)
}

/// The `cloud.*` fields read from bus settings. `present` is true when
/// `cloud.enabled` exists; only then are settings authoritative over YAML.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CloudSettings {
    pub present: bool,
    pub enabled: bool,
    pub server_url: String,
    pub identifier: String,
    pub token: String,
}

impl CloudSettings {
    pub fn from_fields(fields: &std::collections::BTreeMap<String, String>) -> Self {
        let Some(enabled) = fields.get(KEY_CLOUD_ENABLED) else {
            return Self::default();
        };
        Self {
            present: true,
            enabled: enabled == "true",
            server_url: fields
                .get(KEY_CLOUD_SERVER_URL)
                .cloned()
                .unwrap_or_default(),
            identifier: fields
                .get(KEY_CLOUD_IDENTIFIER)
                .cloned()
                .unwrap_or_default(),
            token: fields.get(KEY_CLOUD_TOKEN).cloned().unwrap_or_default(),
        }
    }
}

/// Effective cloud endpoint after CLI, bus settings, and YAML precedence.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CloudEndpoint {
    pub enabled: bool,
    pub server_url: String,
    pub identifier: String,
    pub token: String,
}

impl CloudEndpoint {
    /// True when cloud dialing may run: enabled and all required fields set.
    pub fn is_complete(&self) -> bool {
        self.enabled
            && !self.server_url.is_empty()
            && !self.identifier.is_empty()
            && !self.token.is_empty()
    }
}

/// Resolve the effective endpoint: CLI non-empty values override bus settings
/// when `cloud.enabled` is present, which in turn override the YAML file.
pub fn resolve_endpoint(
    cli: &FileConfig,
    file: &FileConfig,
    settings: &CloudSettings,
) -> CloudEndpoint {
    let mut endpoint = if settings.present {
        CloudEndpoint {
            enabled: settings.enabled,
            server_url: settings.server_url.clone(),
            identifier: settings.identifier.clone(),
            token: settings.token.clone(),
        }
    } else {
        CloudEndpoint {
            enabled: true,
            server_url: file.server_url.clone(),
            identifier: file.identifier.clone(),
            token: file.token.clone(),
        }
    };
    if !cli.server_url.is_empty() {
        endpoint.server_url = cli.server_url.clone();
    }
    if !cli.identifier.is_empty() {
        endpoint.identifier = cli.identifier.clone();
    }
    if !cli.token.is_empty() {
        endpoint.token = cli.token.clone();
    }
    if settings.present && endpoint.enabled && !endpoint.is_complete() {
        log::warn!(
            "cloud settings enabled but incomplete (server-url configured={}, identifier configured={}, token configured={}); disabling cloud connection",
            !endpoint.server_url.is_empty(),
            !endpoint.identifier.is_empty(),
            !endpoint.token.is_empty()
        );
        endpoint.enabled = false;
    }
    endpoint
}

/// Parse the legacy YAML configuration. Lenient by design: malformed or
/// unknown lines are skipped so deployment configs with extra keys still load.
pub fn parse(text: &str) -> FileConfig {
    let mut out = FileConfig::default();
    let mut section = String::new();
    for line in text.lines() {
        let line = strip_comment(line);
        let line = line.trim_end();
        if line.trim().is_empty() {
            continue;
        }
        let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
        let body = line.trim_start_matches([' ', '\t']);
        let Some((key, value)) = body.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = scalar(value);
        if indent == 0 && value.is_empty() {
            // A top-level mapping opens a section.
            section = key.to_string();
            continue;
        }
        let path = if indent == 0 {
            key.to_string()
        } else {
            format!("{section}.{key}")
        };
        match path.as_str() {
            "uplink.server_url" => out.server_url = value,
            "scooter.identifier" => out.identifier = value,
            "scooter.token" => out.token = value,
            "environment" => out.environment = value,
            _ => {}
        }
    }
    out
}

/// Drop an inline `# comment` unless it is inside a quoted scalar.
fn strip_comment(line: &str) -> &str {
    let mut quote = None;
    for (i, ch) in line.char_indices() {
        match ch {
            '"' | '\'' if quote == Some(ch) => quote = None,
            '"' | '\'' if quote.is_none() => quote = Some(ch),
            '#' if quote.is_none() => return &line[..i],
            _ => {}
        }
    }
    line
}

/// Trim and remove one pair of matching quotes; leave everything else intact so
/// a token containing `#` or spaces survives a quoted YAML scalar.
fn scalar(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2 {
        let first = value.as_bytes()[0];
        let last = value.as_bytes()[value.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return value[1..value.len() - 1].to_string();
        }
    }
    value.to_string()
}

#[cfg(test)]
#[path = "../tests/unit/config.rs"]
mod tests;
