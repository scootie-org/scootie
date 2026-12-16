//! Reader for the `/data/uplink-service/uplink.yaml` configuration subset.
//!
//! Only the cloud endpoint and credentials are consumed here; unknown keys are
//! ignored so richer deployment configs still parse. This is a small
//! indentation-aware reader rather than a full YAML dependency:
//! `uplink.server_url`, `scooter.identifier`, `scooter.token` and the top-level
//! `environment` are plain scalars, and none of them is a block/multiline value.
//!
//! Keys read: `uplink.server_url`, `scooter.identifier`, `scooter.token`,
//! `environment`. Unknown keys are ignored. CLI flags override these values.

/// The subset of the YAML config file the service consumes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileConfig {
    pub server_url: String,
    pub identifier: String,
    pub token: String,
    /// `production` or `development`; empty means "not configured".
    pub environment: String,
}

/// Default configuration file path on `/data`.
pub const DEFAULT_PATH: &str = "/data/uplink-service/uplink.yaml";

/// Bus settings key that makes the `cloud.*` credentials authoritative.
pub const KEY_CLOUD_ENABLED: &str = "cloud.enabled";
pub const KEY_CLOUD_IDENTIFIER: &str = "cloud.identifier";
pub const KEY_CLOUD_SERVER_URL: &str = "cloud.server-url";
pub const KEY_CLOUD_TOKEN: &str = "cloud.token";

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

/// Parse the uplink YAML configuration. Lenient by design: malformed or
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
