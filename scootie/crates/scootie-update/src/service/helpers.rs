//! Pure tag, version, path, and asset naming helpers for the update service.

use crate::config::{infer_channel_from_version, Channel, Component};
use crate::version::cmp_version;

/// Validate a release tag against the channel's naming rules
/// (`invalid-release-tag`).
pub fn validate_release_tag(tag: &str, channel: Channel) -> Result<(), String> {
    let ok = match channel {
        Channel::Nightly => tag.starts_with("nightly-"),
        Channel::Testing => tag.starts_with("testing-"),
        Channel::Stable => {
            tag.starts_with('v') || tag.chars().next().is_some_and(|c| c.is_ascii_digit())
        }
    };
    if ok {
        Ok(())
    } else {
        Err(format!(
            "release tag {tag:?} is not a valid {} tag",
            channel.wire()
        ))
    }
}

/// Compare a candidate release tag against the installed version: a channel
/// switch is always considered newer; within a channel, stable compares
/// numerically while testing/nightly compare by tag.
pub fn is_version_newer(release_tag: &str, installed: &str, channel: Channel) -> bool {
    let ic = infer_channel_from_version(installed);
    let switching = ic.is_some() && ic != Some(channel);
    if switching {
        return true;
    }
    if channel == Channel::Stable {
        return cmp_version(release_tag, installed) > 0;
    }
    release_tag.to_lowercase() > installed.to_lowercase()
}

/// Parse `src[#sha256=<hex>|:sha256:<hex>]` into `(src, Some("sha256:<hex>"))`.
pub fn parse_update_source(source: &str) -> (String, Option<String>) {
    if let Some(idx) = source.find("#sha256=") {
        return (
            source[..idx].to_string(),
            Some(format!("sha256:{}", &source[idx + "#sha256=".len()..])),
        );
    }
    if let Some(idx) = source.find(":sha256:") {
        return (
            source[..idx].to_string(),
            Some(format!("sha256:{}", &source[idx + ":sha256:".len()..])),
        );
    }
    (source.to_string(), None)
}

pub fn filename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// `file://` URL → the local path it names (`file:///x`, `file://localhost/x`).
/// Anything else is returned unchanged.
pub(super) fn local_source_path(source: &str) -> String {
    let Some(rest) = source.strip_prefix("file://") else {
        return source.to_string();
    };
    rest.strip_prefix("localhost").unwrap_or(rest).to_string()
}

/// `scootie-<board>-<tag>.{img.zck,swu,full.swu}` → `(board, tag)`. `None`
/// when the name does not follow the publisher's naming, so a mismatch can
/// never be invented from a name that carries no identity.
pub(super) fn asset_identity(path: &str) -> Option<(String, String)> {
    let name = filename(path);
    let stem = name
        .strip_suffix(".img.zck")
        .or_else(|| name.strip_suffix(".full.swu"))
        .or_else(|| name.strip_suffix(".swu"))
        .or_else(|| name.strip_suffix(".zck"))?;
    let rest = stem.strip_prefix("scootie-")?;
    let (board, tag) = rest.split_once('-')?;
    if !matches!(board, "mdb" | "dbc") || tag.is_empty() {
        return None;
    }
    Some((board.to_string(), tag.to_string()))
}

/// The delta `.swu` beside a `.zck` (`x.img.zck` → `x.swu`).
pub(super) fn sibling_swu(zck: &str) -> Option<String> {
    let name = filename(zck);
    let stem = name
        .strip_suffix(".img.zck")
        .or_else(|| name.strip_suffix(".zck"))?;
    let dir = &zck[..zck.len() - name.len()];
    Some(format!("{dir}{stem}.swu"))
}

/// The `.zck` beside a delta `.swu`, when the publisher staged both
/// (`x.swu` → `x.img.zck`).
///
/// A `x.full.swu` deliberately has no pairing: it is the explicit fallback and
/// carries its own image (`type = "raw"`, `compressed = "zstd"`). Pairing it
/// with the sibling `.zck` would route a full install through the delta
/// pipeline — the delta plan, the loopback range server and `method=delta` —
/// while SWUpdate still writes the full image, which reads as a delta in the
/// logs and in `ota:status`.
pub(super) fn sibling_zck(swu: &str) -> Option<String> {
    let name = filename(swu);
    if name.ends_with(".full.swu") {
        return None;
    }
    let stem = name.strip_suffix(".swu")?;
    let dir = &swu[..swu.len() - name.len()];
    [format!("{dir}{stem}.img.zck"), format!("{dir}{stem}.zck")]
        .into_iter()
        .find(|candidate| std::path::Path::new(candidate).is_file())
}

pub(super) fn artifact_path(dir: &str, asset_name: &str, tag: &str) -> String {
    if asset_name.is_empty() {
        format!("{dir}/{tag}.swu")
    } else {
        format!("{dir}/{asset_name}")
    }
}

/// Find a single staged DBC `.img.zck` under `<cache_root>/dbc/` for the MDB's
/// peer range server. Returns `None` if absent or ambiguous (more than one).
pub(super) fn find_staged_dbc_zck(cache_root: &std::path::Path) -> Option<std::path::PathBuf> {
    let dir = cache_root.join(Component::Dbc.wire());
    let entries = std::fs::read_dir(dir).ok()?;
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with("scootie-dbc-") && name.ends_with(".img.zck") {
            found.push(path);
        }
    }
    if found.len() == 1 {
        found.pop()
    } else {
        None
    }
}
