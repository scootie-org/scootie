//! The source index of the slot that is running: the detached zchunk header
//! (`.zhr`) of the release that was installed into it.
//!
//! The written sw-description names this file as the delta's `source-index`, so
//! SWUpdate does not read and hash the whole 256 MiB slot again on every
//! install (minutes on the scooter). The file is the `slot.ext4` member of the
//! staged `.swu` — the header of the image that was just written, which is
//! exactly the index of the slot.
//!
//! It is cleared when an install completes and written only once the commit
//! proves that slot is the running one: an install writes the *inactive* slot,
//! so its header does not describe the running slot until the reboot/commit
//! switches them. Writing it at install time left the next install reusing
//! chunks from the wrong slot (observed: `fetch=0` and a whole-slot SHA-256
//! mismatch). When no index is written at commit (service restarted by the
//! reboot, staged SWU already reaped), it is computed from the running slot on
//! the next start; a stale file would make SWUpdate fail the install on a
//! digest mismatch rather than write wrong bytes.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::{LazyLock, Mutex};

use crate::config::Component;
use crate::zckplan;

/// Serializes `source.zhr` mutations and tracks a per-path clear/promote epoch
/// so a background indexer finishing right as an install clears that same index
/// can never resurrect a stale `source.zhr`, while unrelated paths never
/// interfere with each other.
static INDEX_STATE: LazyLock<Mutex<BTreeMap<PathBuf, u64>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));
/// Minimum free space required on `/data` to write a detached `.zhr` header
/// (`zck --header-only` writes ~200 KiB, never a full 256 MiB slot body).
const MIN_INDEX_FREE_BYTES: u64 = 4 * 1024 * 1024;

fn path_epoch(index: &Path) -> u64 {
    INDEX_STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(index)
        .copied()
        .unwrap_or(0)
}
pub const SWU_MEMBER: &str = "slot.ext4";

/// Where the active slot's index lives for a component.
pub fn path(component: Component) -> PathBuf {
    PathBuf::from(format!("/data/ota/{}/source.zhr", component.wire()))
}

/// Where a newly installed (uncommitted) slot's header is persisted across
/// reboot until commit proves that slot is the running one.
pub fn pending_path(index: &Path) -> PathBuf {
    let mut os = index.as_os_str().to_os_string();
    os.push(".pending");
    PathBuf::from(os)
}

/// Write `header` as the active slot's index at `index` (the device path, or a
/// harness's scratch).
pub fn store_at(index: &Path, header: &[u8]) -> io::Result<()> {
    let _guard = INDEX_STATE.lock().unwrap_or_else(|e| e.into_inner());
    crate::atomic_file::write(index, header)
}

/// Persist the newly installed slot's header beside `index` so it survives the
/// activation reboot and can be promoted at commit time without re-hashing the
/// 256 MiB slot.
pub fn store_pending_at(index: &Path, header: &[u8]) -> io::Result<()> {
    let _guard = INDEX_STATE.lock().unwrap_or_else(|e| e.into_inner());
    let pending = pending_path(index);
    crate::atomic_file::write(&pending, header)
}

/// Drop any persisted pending source index (e.g. on install failure or rollback).
pub fn clear_pending_at(index: &Path) {
    let _guard = INDEX_STATE.lock().unwrap_or_else(|e| e.into_inner());
    let pending = pending_path(index);
    match fs::remove_file(&pending) {
        Ok(()) => log::info!("OTA pending source index dropped: {}", pending.display()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => log::warn!("OTA pending source index {}: {e}", pending.display()),
    }
}

/// Atomically promote `source.zhr.pending` to `source.zhr` once the new slot
/// is verified and committed. Returns `Ok(true)` if a pending file was promoted.
pub fn promote_pending_at(index: &Path) -> io::Result<bool> {
    let mut state = INDEX_STATE.lock().unwrap_or_else(|e| e.into_inner());
    let pending = pending_path(index);
    if !pending.is_file() {
        return Ok(false);
    }
    fs::rename(&pending, index)?;
    if let Some(parent) = index.parent() {
        if let Ok(dir) = fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    *state.entry(index.to_path_buf()).or_insert(0) += 1;
    Ok(true)
}

/// Forget the index at `index` (the running slot changed without an install
/// writing it).
pub fn clear_at(index: &Path) {
    let mut state = INDEX_STATE.lock().unwrap_or_else(|e| e.into_inner());
    *state.entry(index.to_path_buf()).or_insert(0) += 1;
    match fs::remove_file(index) {
        Ok(()) => log::info!("OTA source index dropped: {}", index.display()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => log::warn!("OTA source index {}: {e}", index.display()),
    }
}
/// The zchunk CLI the indexer runs. It ships in the image's `zchunk-bin`
/// package; without it the source is indexed by SWUpdate during the install, as
/// before.
pub const INDEX_TOOL: &str = "zck";

/// Where the indexer's scratch `.zck` goes: the same `/data` tree, removed as
/// soon as the header has been taken out of it.
pub fn scratch_path(component: Component) -> PathBuf {
    PathBuf::from(format!("/data/ota/{}/source.zck.tmp", component.wire()))
}

/// Make sure the running slot has a source index at `index`, computing it when
/// missing with explicit paths and tool so the indexer itself is testable
/// without `/data`.
///
/// This is what makes the index independent of how the slot got its bytes: a
/// flash that writes the slots sparsely (bmaptool skips the image's zero
/// blocks and leaves the previous contents there) produces a slot that no
/// published header describes. Indexing the device's own slot is the only
/// answer that is true by construction, and it is what an install would do
/// anyway - this just does it while the scooter is idle instead of inside the
/// install.
///
/// `install_active` is polled while the tool runs: an install reads the same
/// slot, and two readers make both of them slower, so an install always wins and
/// the index is computed later.
///
/// Returns whether an index exists afterwards. A missing `zck` binary is not an
/// error: the install then indexes the source itself.
pub fn ensure_at(
    tool: &str,
    index: &Path,
    scratch: &Path,
    slot: &Path,
    install_active: &std::sync::atomic::AtomicBool,
) -> io::Result<bool> {
    use std::time::Duration;

    let start_epoch = path_epoch(index);
    if index.is_file() {
        return Ok(true);
    }
    if let Some(dir) = index.parent() {
        fs::create_dir_all(dir)?;
    }
    // An abandoned run must not leave scratch behind on `/data`, whether it
    // is abandoned here or when an install starts.
    let _ = fs::remove_file(scratch);
    if install_active.load(Ordering::SeqCst) {
        return Ok(false);
    }
    // `--header-only` writes only the ~200 KiB detached header (never a
    // 256 MiB body), and `st_size` is 0 on Linux block devices (`/dev/slot_a`),
    // so check against a small fixed floor instead of `metadata.len()`.
    let scratch_dir = scratch.parent().unwrap_or(Path::new("/"));
    if let Some(free) = free_bytes(scratch_dir) {
        if free < MIN_INDEX_FREE_BYTES {
            log::info!(
                "OTA source index: {} has {} B free, needs {} B; leaving the index to the install",
                scratch_dir.display(),
                free,
                MIN_INDEX_FREE_BYTES
            );
            return Ok(false);
        }
    }
    // `-u` records the digests of the *uncompressed* bytes, which is what the
    // delta handler compares; the chunk hash type is the one the publisher uses.
    //
    // `--header-only` (our zchunk patch): the chunk data is never written, only
    // the header the index needs. Without it the body is either zstd-compressed
    // (minutes of CPU on the MDB for data that is discarded) or a scratch file
    // the size of the slot - and the device's 100 s wall against 51 s of CPU was
    // exactly that write into a full filesystem.
    // zchunk buffers the chunk data in `$TMPDIR` before writing it out, so the
    // scratch path must live on the same big partition as the output: inheriting
    // the caller's environment can point it at a 242 MB tmpfs and fail with
    // ENOSPC halfway through a 256 MiB slot.
    let tmpdir = scratch.parent().unwrap_or(Path::new("/data/ota"));
    let mut child = match Command::new(tool)
        .env("TMPDIR", tmpdir)
        // Idle work: it must never take CPU from whatever the scooter is doing,
        // and it is cancelled anyway as soon as an install starts.
        .pre_exec_low_priority()
        .args([
            "-u",
            "--chunk-hash-type",
            "sha256",
            "--compression-format=none",
            "--header-only",
            "-o",
        ])
        .arg(scratch)
        .arg(slot)
        .spawn()
    {
        Ok(child) => child,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            log::info!("OTA source index: {tool} not installed; the install will index the source");
            return Ok(false);
        }
        Err(e) => return Err(e),
    };
    let status = loop {
        if install_active.load(Ordering::SeqCst) || path_epoch(index) != start_epoch {
            log::info!("OTA source index: an install started, dropping the index run");
            let _ = child.kill();
            let _ = child.wait();
            let _ = fs::remove_file(scratch);
            return Ok(false);
        }
        match child.try_wait()? {
            Some(status) => break status,
            None => std::thread::sleep(Duration::from_millis(250)),
        }
    };
    if !status.success() {
        let _ = fs::remove_file(scratch);
        return Err(io::Error::other(format!(
            "{tool} exited {status} for {}",
            slot.display()
        )));
    }

    // `--header-only` writes only the ~200 KiB header (no chunk body); read
    // that header prefix and rewrite its lead as detached `\0ZHR1`.
    let header_len = zckplan::header_len_of(scratch)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let header = read_prefix(scratch, header_len as usize)?;
    let _ = fs::remove_file(scratch);
    if header.len() < 5 || &header[..5] != zckplan::LEAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: not a chunked header", scratch.display()),
        ));
    }
    // The detached-header lead; the header checksum covers the ZCK1 form, which
    // zchunk reconstructs (see `read_header_from_file`).
    let mut detached = Vec::with_capacity(header.len());
    detached.extend_from_slice(b"\0ZHR1");
    detached.extend_from_slice(&header[5..]);
    {
        let state = INDEX_STATE.lock().unwrap_or_else(|e| e.into_inner());
        let current_epoch = state.get(index).copied().unwrap_or(0);
        if install_active.load(Ordering::SeqCst) || current_epoch != start_epoch {
            log::info!("OTA source index: install intervened before publish; discarding header");
            return Ok(false);
        }
        crate::atomic_file::write(index, &detached)?;
    }
    log::info!(
        "OTA source index computed from {}: {} bytes",
        slot.display(),
        detached.len()
    );
    Ok(true)
}

/// Run the indexer at the lowest scheduling priority.
///
/// `Command` has no nice(2), and the indexer is background work on a device that
/// is doing something else at the time: one 256 MiB scan is ~25 s of CPU after
/// the duplicate-hash fix, which must cost the rider nothing.
trait LowPriority {
    fn pre_exec_low_priority(&mut self) -> &mut Self;
}

impl LowPriority for Command {
    fn pre_exec_low_priority(&mut self) -> &mut Self {
        use std::os::unix::process::CommandExt;
        // SAFETY: `setpriority` is async-signal-safe and touches no memory the
        // child shares with the parent, which is what `pre_exec` requires.
        unsafe {
            self.pre_exec(|| {
                libc::setpriority(libc::PRIO_PROCESS, 0, 19);
                Ok(())
            })
        }
    }
}

/// Free bytes on the filesystem holding `dir`, from `statvfs`.
fn free_bytes(dir: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: `statvfs` writes into the buffer it is given; it is zeroed here
    // and the path is a valid NUL-terminated string for the call's duration.
    unsafe {
        let mut buf: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c.as_ptr(), &mut buf) != 0 {
            return None;
        }
        // On 32-bit targets (armv7) statvfs fields are u32; widen before
        // multiplying so >4 GiB filesystems do not overflow.
        #[allow(clippy::useless_conversion)]
        Some(u64::from(buf.f_bavail) * u64::from(buf.f_frsize))
    }
}

fn read_prefix(path: &Path, len: usize) -> io::Result<Vec<u8>> {
    use std::io::Read;
    let mut file = fs::File::open(path)?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf)?;
    Ok(buf)
}

/// Read a named member from a newc cpio `.swu` archive.
pub fn cpio_member(swu: &Path, target_name: &str) -> io::Result<Option<Vec<u8>>> {
    let data = fs::read(swu)?;
    let mut pos = 0usize;

    while pos + 110 <= data.len() {
        let magic = &data[pos..pos + 6];
        if magic != b"070701" && magic != b"070702" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: not a cpio newc archive at {pos}", swu.display()),
            ));
        }
        let field = |idx: usize| -> usize {
            let start = pos + 6 + idx * 8;
            let text = std::str::from_utf8(&data[start..start + 8]).unwrap_or("0");
            usize::from_str_radix(text.trim(), 16).unwrap_or(0)
        };
        let (file_size, name_size) = (field(6), field(11));
        let name_start = pos + 110;
        let name_end = name_start + name_size.max(1);
        if name_end > data.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: truncated cpio name at {pos}", swu.display()),
            ));
        }
        let name = String::from_utf8_lossy(&data[name_start..name_end.saturating_sub(1)]);
        let data_start = (name_end + 3) & !3;
        let data_end = data_start.saturating_add(file_size);
        if data_end > data.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: truncated cpio member {name}", swu.display()),
            ));
        }
        if name == target_name {
            return Ok(Some(data[data_start..data_end].to_vec()));
        }
        if name == "TRAILER!!!" {
            break;
        }
        pos = (data_end + 3) & !3;
    }
    Ok(None)
}

/// The `slot.ext4` member of a `.swu`, if it is there.
///
/// A `.swu` is a newc cpio archive whose first member is `sw-description`.
/// Only the header is wanted, so the members are walked, not extracted.
pub fn header_from_swu(swu: &Path) -> io::Result<Option<Vec<u8>>> {
    cpio_member(swu, SWU_MEMBER)
}

/// Whether a `.swu` on disk is a delta image (its embedded `sw-description`
/// declares `type = "delta"`). Returns `false` for full/raw `.swu`s, missing
/// files, or non-cpio files.
pub fn is_delta_swu(swu: &Path) -> bool {
    let Ok(Some(desc)) = cpio_member(swu, "sw-description") else {
        return false;
    };
    let Ok(text) = std::str::from_utf8(&desc) else {
        return false;
    };
    text.split([';', '{', '}', '(', ')', '\n', '\r', ','])
        .any(|stmt| {
            let Some((key, val)) = stmt.split_once('=') else {
                return false;
            };
            key.trim() == "type" && val.trim() == "\"delta\""
        })
}
#[cfg(test)]
#[path = "../tests/unit/sourceindex.rs"]
mod tests;
