//! Startup-only OTA cache housekeeping. Nothing staged by a previous boot is
//! installed any more: a `.swu` install starts from an explicit source (local
//! file, URL, BLE drop or `apply-staged-updates`), so leftover staged artifacts
//! are residue. Reclaim every `.swu`/`.zck` (and their partials). The active
//! slot's `source.zhr` is not an install artifact and is kept, as is anything
//! else the cache does not own.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub fn cleanup(dir: &str) -> io::Result<()> {
    cleanup_at(Path::new(dir))
}

fn cleanup_at(dir: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_staged_artifact(&name) {
            continue;
        }
        report_remove(&entry.path(), fs::remove_file(entry.path()));
    }
    Ok(())
}

/// A staged install artifact: the SWU, the delta `.zck` byte source, and their
/// interrupted transfers. `source.zhr` deliberately does not match.
fn is_staged_artifact(name: &str) -> bool {
    let stem = name
        .strip_suffix(".part")
        .or_else(|| name.strip_suffix(".tmp"))
        .unwrap_or(name);
    stem.ends_with(".swu") || stem.ends_with(".zck")
}

fn report_remove(path: &PathBuf, result: io::Result<()>) {
    match result {
        Ok(()) => log::info!("removed stale OTA cache {}", path.display()),
        Err(e) => log::warn!("remove stale OTA cache {}: {e}", path.display()),
    }
}

#[cfg(test)]
#[path = "../tests/unit/cache.rs"]
mod tests;
