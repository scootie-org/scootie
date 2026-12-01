//! Bundle-id version tokens: the "already installed" check in START.

/// The version token of a bundle id such as `scootie-mdb-v1.3.0`:
/// everything after the third hyphen. Empty when the id does not have that
/// shape. Callers strip the `.swu` suffix first; the removed Mender and delta
/// artifact types are no longer recognised.
pub fn version_from_bundle_id(id: &str) -> String {
    let mut parts = id.splitn(4, '-');
    parts.next();
    parts.next();
    parts.next();
    parts.next().unwrap_or("").to_owned()
}

/// The channel a version token implies: `nightly`, `testing`, `stable`, or
/// empty when unknown.
pub fn channel_of(version: &str) -> &'static str {
    if version.starts_with("nightly-") {
        "nightly"
    } else if version.starts_with("testing-") {
        "testing"
    } else if version.starts_with('v') {
        "stable"
    } else {
        ""
    }
}

/// Whether a bundle targets the version the board already runs. `installed` is
/// `version:<comp>.version_id`, which drops the filename's channel prefix, so
/// it is normalized to the target's channel before comparing. Unknown on
/// either side means "cannot tell" and reports false.
pub fn same_version(target: &str, installed: &str) -> bool {
    let target = target.trim().to_lowercase();
    let mut installed = installed.trim().to_lowercase();
    if target.is_empty() || installed.is_empty() || installed == "unknown" {
        return false;
    }
    match channel_of(&target) {
        "nightly" | "testing" => {
            let channel = channel_of(&target);
            if !installed.starts_with(&format!("{channel}-"))
                && installed.as_bytes()[0].is_ascii_digit()
            {
                installed = format!("{channel}-{installed}");
            }
        }
        "stable" => {
            if !installed.starts_with('v') {
                installed = format!("v{installed}");
            }
        }
        _ => return false,
    }
    target == installed
}
