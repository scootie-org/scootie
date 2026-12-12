//! The installed-version fact and its refresh policy.
//!
//! `version_id`/`variant_id` are published on the bus by `scootie-link`.
//! The bus can lag a boot: after an A/B activation the
//! new rootfs is running while the published hash still names the old release,
//! and a component that was powered off may publish nothing at all. Every
//! *decision* therefore refreshes this snapshot, and the running rootfs's
//! `/etc/os-release` `VERSION_ID` — surfaced by the transport as
//! [`UpdateState::running_version`](crate::device::UpdateState::running_version)
//! — wins whenever it names a version. The bus remains the source of the
//! variant, which os-release does not carry on the seam.
//!
//! Nothing here defaults an absent version to a value: an unknown stays empty
//! and the callers that need it refuse.

/// One refreshed installed-version snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Installed {
    pub version: String,
    pub variant: String,
}

impl Installed {
    /// The published fact: the bus's `version_id`/`variant_id`.
    pub fn from_bus(version: Option<&str>, variant: Option<&str>) -> Installed {
        Installed {
            version: version.unwrap_or_default().to_string(),
            variant: variant.unwrap_or_default().to_string(),
        }
    }

    /// Prefer the running rootfs's version when it names one. An empty or
    /// whitespace-only value is an absent fact, never a version to adopt.
    pub fn prefer_running(&mut self, running: Option<&str>) {
        if let Some(running) = running {
            let running = running.trim();
            if !running.is_empty() {
                self.version = running.to_string();
            }
        }
    }
}

/// The release channel a version tag names (empty when it names none).
pub fn channel_of(version: &str) -> &'static str {
    let v = version.trim().to_ascii_lowercase();
    if v.starts_with("nightly-") {
        "nightly"
    } else if v.starts_with("testing-") {
        "testing"
    } else if v.starts_with('v') || v.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        "stable"
    } else {
        ""
    }
}

/// `current` spelled on `channel`'s conventions, so a version published from
/// one channel compares correctly inside another.
pub fn normalize_base(current: &str, channel: &str) -> String {
    let c = current.trim().to_ascii_lowercase();
    if c.is_empty() || channel.is_empty() {
        return c;
    }
    let other_channel = match channel {
        "nightly" => c.starts_with("testing-"),
        "testing" => c.starts_with("nightly-"),
        _ => c.starts_with("nightly-") || c.starts_with("testing-"),
    };
    // A version from another channel keeps its identity, so the mismatch is
    // visible instead of being papered over by the prefix.
    if other_channel {
        return c;
    }
    match channel {
        "nightly" | "testing" => {
            if !c.starts_with(&format!("{channel}-"))
                && c.chars().next().is_some_and(|ch| ch.is_ascii_digit())
            {
                format!("{channel}-{c}")
            } else {
                c
            }
        }
        "stable" => {
            if c.starts_with('v') {
                c
            } else {
                format!("v{c}")
            }
        }
        _ => c,
    }
}

/// The release tag an asset filename carries: `scootie-<board>-<tag>.swu`,
/// its `.full.swu` fallback, or a `.part`/`.tmp` transfer of either.
pub fn version_from_asset_name(path: &str) -> String {
    let base = path.rsplit('/').next().unwrap_or(path);
    let mut stem = base;
    for suffix in [".swu.part", ".swu.tmp", ".full.swu", ".swu"] {
        if let Some(rest) = stem.strip_suffix(suffix) {
            stem = rest;
            break;
        }
    }
    let lower = stem.to_ascii_lowercase();
    // Published `scootie-<board>-<tag>`: strip the board prefix verbatim so
    // any valid tag (including bare semver like `1.2.3` or `1.2.3-rc1` without
    // a leading `v`) is preserved intact.
    for prefix in ["scootie-mdb-", "scootie-dbc-"] {
        if let Some(rest) = stem.strip_prefix(prefix) {
            if !rest.is_empty() {
                return rest.to_string();
            }
        }
    }
    // Preserve the complete custom tag; treating it as nightly would let
    // cache cleanup discard the running build.
    if lower.starts_with("custom-nightly-") {
        return stem.to_string();
    }
    for marker in ["-custom-nightly-", "-nightly-", "-testing-"] {
        if let Some(at) = lower.find(marker) {
            return stem[at + 1..].to_string();
        }
    }
    if let Some((at, _)) = lower.match_indices("-v").find(|(at, _)| {
        lower[at + 2..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit())
    }) {
        return stem[at + 1..].to_string();
    }
    // `scootie-unu-<component>-<tag>`: the tag is the fourth token.
    if let Some(rest) = stem.strip_prefix("scootie-") {
        let parts: Vec<&str> = rest.splitn(3, '-').collect();
        if parts.len() == 3 {
            return parts[2].to_string();
        }
    }
    stem.to_string()
}

/// A dotted-numeric comparison: `"v1.2.10"` > `"1.2.9"`.
pub fn cmp_version(a: &str, b: &str) -> i64 {
    let numbers = |s: &str| -> Vec<u64> {
        s.trim()
            .trim_start_matches('v')
            .split(|c: char| !c.is_ascii_digit())
            .filter(|p| !p.is_empty())
            .map(|p| p.parse().unwrap_or(0))
            .collect()
    };
    let (pa, pb) = (numbers(a), numbers(b));
    for i in 0..pa.len().max(pb.len()) {
        let (x, y) = (
            pa.get(i).copied().unwrap_or(0),
            pb.get(i).copied().unwrap_or(0),
        );
        if x != y {
            return if x > y { 1 } else { -1 };
        }
    }
    // Timestamps compare equal numerically only when their tokens differ; the
    // tag itself then decides. A leading `v` is not a difference.
    let la = a.trim().to_ascii_lowercase();
    let lb = b.trim().to_ascii_lowercase();
    let (na, nb) = (la.trim_start_matches('v'), lb.trim_start_matches('v'));
    if na == nb {
        0
    } else if na > nb {
        1
    } else {
        -1
    }
}

#[cfg(test)]
#[path = "../tests/unit/version.rs"]
mod tests;
