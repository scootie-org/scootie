//! Durable replacement for the updater's small state records.
use std::fs;
use std::io::{self, Write};
use std::path::Path;

pub(crate) fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    // Random, exclusively created siblings survive PID reuse without adopting
    // stale files. The guard removes its temporary file on every error path.
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|e| e.error)?;
    // Atomic rename alone is not durable. Never assume an unsynced OTA marker
    // survived a power cut; report a directory-sync failure to the caller.
    fs::File::open(dir)?.sync_all()
}

#[cfg(test)]
#[path = "../tests/unit/atomic_file.rs"]
mod tests;
