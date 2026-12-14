//! Runtime configuration and live-reloadable settings.
//!
//! Priority for every setting: a **live settings** value (the broker's
//! `settings`) overrides a **CLI** value, which overrides the hardcoded default
//! — except `channel`, which additionally falls back to the channel inferred
//! from the installed version.

/// One component per instance (`--component`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Component {
    Mdb,
    Dbc,
}

impl Component {
    pub fn wire(self) -> &'static str {
        match self {
            Component::Mdb => "mdb",
            Component::Dbc => "dbc",
        }
    }
}

/// A release channel (`stable`, `testing`, `nightly`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channel {
    Stable,
    Testing,
    Nightly,
}

impl Channel {
    pub fn wire(self) -> &'static str {
        match self {
            Channel::Stable => "stable",
            Channel::Testing => "testing",
            Channel::Nightly => "nightly",
        }
    }

    pub fn parse(s: &str) -> Option<Channel> {
        match s {
            "stable" => Some(Channel::Stable),
            "testing" => Some(Channel::Testing),
            "nightly" => Some(Channel::Nightly),
            _ => None,
        }
    }
}

/// The install method a plan chose (`full` or `delta`). It is **reported**
/// state (`update-method`), never a setting: the plan is decided by the rules
/// in `range::backends::plan` and nothing else.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Method {
    Full,
    /// The release's own SWU, which carries the detached zchunk header.
    #[default]
    Delta,
}

impl Method {
    pub fn wire(self) -> &'static str {
        match self {
            Method::Full => "full",
            Method::Delta => "delta",
        }
    }
}

/// Infer the release channel from an installed version tag. A `v…` or
/// digit-leading tag is stable; `nightly-` and `testing-` prefixes name their
/// channel; anything else returns `None`.
pub fn infer_channel_from_version(version: &str) -> Option<Channel> {
    let v = version.split(' ').next().unwrap_or("");
    if v.starts_with("nightly-") {
        return Some(Channel::Nightly);
    }
    if v.starts_with("testing-") {
        return Some(Channel::Testing);
    }
    if v.starts_with('v') || v.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        return Some(Channel::Stable);
    }
    None
}

/// `updates.<c>.check-interval`: a duration string from the settings (`6h`,
/// `30m`, `never`). Returns `Some(None)` for `never` (checks off).
pub fn parse_check_interval(s: &str) -> Option<Option<u64>> {
    let s = s.trim();
    if s == "never" {
        return Some(None);
    }
    if s.is_empty() {
        return None;
    }
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: u64 = num.parse().ok()?;
    let ms = match unit {
        "ms" => n,
        "s" | "" => n * 1_000,
        "m" => n * 60_000,
        "h" => n * 3_600_000,
        _ => return None,
    };
    Some(Some(ms))
}

/// The startup configuration (flags + defaults).
#[derive(Clone, Debug)]
pub struct ServiceConfig {
    pub component: Component,
    /// `--channel`; `None` = infer from the installed version.
    pub channel: Option<Channel>,
    pub releases_url: String,
    /// `0` disables the automatic check.
    pub check_interval_ms: u64,
    pub download_dir: String,
    pub dry_run: bool,
    /// `--boot-update`: allow the U-Boot boot region to be written.
    pub boot_update: bool,
    /// `--commit-gate`: commit a pending rootfs only after the platform proves
    /// healthy, and roll back when it does not.
    ///
    /// `None` uses the channel default ([`default_commit_gate`]): nightly MDB
    /// updates gate, nothing else does. `Some` explicitly pins the choice.
    pub commit_gate: Option<bool>,
    /// Uptime before the gate judges its probes.
    pub commit_gate_floor_ms: u64,
    /// How long the gate may wait before rolling back.
    pub commit_gate_deadline_ms: u64,
    /// Wall-clock cap on one download attempt (`0` disables it; default 60 min).
    pub download_max_duration_ms: u64,
    /// The throughput floor's rolling window (`0` disables the floor; default 2 min).
    pub download_stall_window_ms: u64,
    /// Bytes required in each stall window (default 64 KiB).
    pub download_stall_min_bytes: u64,
    /// Where the active slot's zchunk header (`source.zhr`) lives. Empty = the
    /// device path under `download_dir`. Tests can point it at scratch space.
    pub index_path: std::path::PathBuf,
    /// MDB only: preflight the DBC on check-now / periodic checks and wake the
    /// dashboard when a DBC update is available or unknown.
    pub orchestrate_dbc: bool,
}

/// Settling floors before the commit gate evaluates probes; the two boards boot
/// at very different speeds.
pub const COMMIT_GATE_FLOOR_MDB_MS: u64 = 180_000;
pub const COMMIT_GATE_FLOOR_DBC_MS: u64 = 60_000;
/// Maximum time a commit-gate window waits for all probes to pass.
pub const COMMIT_GATE_DEADLINE_MS: u64 = 20 * 60_000;

/// Default download-budget limits.
pub const DOWNLOAD_MAX_DURATION_MS: u64 = 60 * 60_000;
pub const DOWNLOAD_STALL_WINDOW_MS: u64 = 2 * 60_000;
pub const DOWNLOAD_STALL_MIN_BYTES: u64 = 64 * 1024;

/// Default commit-gate setting for a component and channel. Nightly MDB
/// updates gate; the DBC stays off until a gated update has been through a
/// real dashboard.
pub fn default_commit_gate(component: Component, channel: Option<Channel>) -> bool {
    component == Component::Mdb && channel == Some(Channel::Nightly)
}

impl Default for ServiceConfig {
    fn default() -> Self {
        ServiceConfig {
            component: Component::Mdb,
            channel: None,
            releases_url: "https://scootie-org.github.io/scootie/releases".to_string(),
            check_interval_ms: 6 * 3_600_000,
            download_dir: String::new(),
            dry_run: false,
            boot_update: false,
            commit_gate: None,
            commit_gate_floor_ms: COMMIT_GATE_FLOOR_MDB_MS,
            commit_gate_deadline_ms: COMMIT_GATE_DEADLINE_MS,
            download_max_duration_ms: DOWNLOAD_MAX_DURATION_MS,
            download_stall_window_ms: DOWNLOAD_STALL_WINDOW_MS,
            download_stall_min_bytes: DOWNLOAD_STALL_MIN_BYTES,
            index_path: std::path::PathBuf::new(),
            orchestrate_dbc: true,
        }
    }
}

impl ServiceConfig {
    pub fn new(component: Component) -> ServiceConfig {
        ServiceConfig {
            component,
            commit_gate_floor_ms: match component {
                Component::Dbc => COMMIT_GATE_FLOOR_DBC_MS,
                Component::Mdb => COMMIT_GATE_FLOOR_MDB_MS,
            },
            download_dir: format!("/data/ota/{}", component.wire()),
            orchestrate_dbc: component == Component::Mdb,
            ..ServiceConfig::default()
        }
    }

    /// The active slot's source-index path, defaulted from the component.
    pub fn index_path(&self) -> std::path::PathBuf {
        if self.index_path.as_os_str().is_empty() {
            crate::sourceindex::path(self.component)
        } else {
            self.index_path.clone()
        }
    }

    /// The component's download dir, defaulted from the component when unset.
    pub fn dir(&self) -> String {
        if self.download_dir.is_empty() {
            format!("/data/ota/{}", self.component.wire())
        } else {
            self.download_dir.clone()
        }
    }
}

/// The settings the service hot-reloads (`updates.<component>.*`).
#[derive(Clone, Debug, Default)]
pub struct LiveSettings {
    pub channel: Option<Channel>,
    pub dry_run: Option<bool>,
    pub releases_url: Option<String>,
    pub check_interval_ms: Option<u64>,
    /// DBC channel override (`updates.dbc.channel`), read by the MDB for DBC
    /// preflight.
    pub dbc_channel: Option<Channel>,
}

impl LiveSettings {
    /// What the service observes from the settings hash for `component`.
    pub fn from_fields(
        component: Component,
        fields: &std::collections::BTreeMap<String, scootie_bus::broker::Val>,
    ) -> LiveSettings {
        use scootie_bus::broker::Val;
        let field_text = |full: &str| -> Option<String> {
            match fields.get(full) {
                Some(Val::Text(t)) => Some(t.clone()),
                Some(Val::Int(i)) => Some(i.to_string()),
                Some(Val::Bool(b)) => Some(b.to_string()),
                _ => None,
            }
        };
        let p = format!("updates.{}.", component.wire());
        let text = |name: &str| -> Option<String> { field_text(&format!("{p}{name}")) };
        let dry_run = text("dry-run")
            .as_deref()
            .and_then(|v| v.parse::<bool>().ok());
        let releases_url = text("releases-url").filter(|v| !v.is_empty());
        let check_interval_ms = text("check-interval")
            .as_deref()
            .and_then(parse_check_interval)
            .flatten();
        // `channel` defaultText is "None"; treat that (and "") as unset so the
        // installed version's channel is inferred instead.
        let channel = text("channel")
            .filter(|v| v != "None" && !v.is_empty())
            .as_deref()
            .and_then(Channel::parse);
        let dbc_channel = field_text("updates.dbc.channel")
            .filter(|v| v != "None" && !v.is_empty())
            .as_deref()
            .and_then(Channel::parse);
        LiveSettings {
            channel,
            dry_run,
            releases_url,
            check_interval_ms,
            dbc_channel,
        }
    }
}

/// Channel resolution: settings override → CLI → inferred from installed version.
pub fn effective_channel(
    live: &LiveSettings,
    cfg_channel: Option<Channel>,
    installed: &str,
) -> Option<Channel> {
    live.channel
        .or(cfg_channel)
        .or_else(|| infer_channel_from_version(installed))
}

/// The effective check interval: live settings over the CLI value.
pub fn effective_check_interval(live: &LiveSettings, cfg: &ServiceConfig) -> u64 {
    live.check_interval_ms.unwrap_or(cfg.check_interval_ms)
}

/// The effective release-index base URL: live settings over the CLI value.
pub fn effective_releases_url(live: &LiveSettings, cfg: &ServiceConfig) -> String {
    live.releases_url
        .clone()
        .unwrap_or_else(|| cfg.releases_url.clone())
}

/// The effective dry-run flag: live settings over the CLI value.
pub fn effective_dry_run(live: &LiveSettings, cfg: &ServiceConfig) -> bool {
    live.dry_run.unwrap_or(cfg.dry_run)
}

/// Whether the commit gate owns a pending commit: the CLI pin, then the
/// channel default (nightly MDB on, DBC off). `channel` is the service's
/// resolved channel, never the installed version.
pub fn effective_commit_gate(cfg: &ServiceConfig, channel: Option<Channel>) -> bool {
    cfg.commit_gate
        .unwrap_or_else(|| default_commit_gate(cfg.component, channel))
}

/// The effective CDN download budgets from `ServiceConfig`.
/// A zero field disables that limit.
pub fn effective_download_budget(cfg: &ServiceConfig) -> crate::range::backends::cdn::Budget {
    crate::range::backends::cdn::Budget {
        max_duration_ms: cfg.download_max_duration_ms,
        stall_window_ms: cfg.download_stall_window_ms,
        stall_min_bytes: cfg.download_stall_min_bytes,
    }
}

#[cfg(test)]
#[path = "../tests/unit/config.rs"]
mod tests;
