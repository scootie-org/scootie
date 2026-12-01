//! The append-only range cache: `<root>/<component>/ranges/`.
//!
//! On target `root` is `/data/ota`, so the files live in
//! `/data/ota/<mdb|dbc>/ranges/`. The cache is written by the server for every
//! block it had to pull from its source and is read back on the next attempt,
//! which is what makes a retried install fetch strictly fewer bytes.
//!
//! # Format
//!
//! `ranges.log` is a sequence of whole frames, appended only:
//!
//! ```text
//! magic  [4]   "RG01"
//! offset [8]   little-endian start of the span
//! length [4]   little-endian payload length (a block is <= 64 KiB)
//! data   [len]
//! ```
//!
//! A frame that does not fit the file (a crash mid-append) is discarded, and
//! frames from an earlier plan (outside the current missing set, or past the
//! ceiling) are dropped when the cache is opened: the log is rewritten with
//! exactly the retained frames, atomically, so it is append-only *between*
//! opens and its size always equals [`RangeCache::bytes`]. `attempts` holds one
//! decimal integer: how many install attempts this cache has served.
//!
//! # Bounds
//!
//! * **Missing set**: a span that is not wholly inside the plan's missing-byte
//!   set is refused, and a lookup outside it is never answered. A 200 full-body
//!   response therefore caches only the bytes the plan actually needed.
//! * **`/data` ceiling**: [`MAX_CACHE_BYTES`] (64 MiB) caps the *on-disk* log,
//!   frame overhead included (16 B per record), so a stream of tiny ranges
//!   cannot amplify past the ceiling. Past it the record is refused (the bytes
//!   are still served); the cache never grows without limit, so an install
//!   cannot fill `/data`, and [`RangeCache::bytes`] always equals the real file
//!   size.
//! * **Lifetime**: the cache is deleted on install success ([`RangeCache::clear`]),
//!   and only its own directory is ever created or removed.
//! * **Retry budget**: [`MAX_FETCH_ATTEMPTS`] install attempts per component;
//!   [`RangeCache::begin_attempt`] persists the count, so a restart cannot
//!   retry forever. A torn/absent counter is never read as a fresh budget: an
//!   unparseable one is treated as exhausted, a missing one (a clean first run)
//!   as zero. Exhaustion refuses the delta; a successful install of **either**
//!   method resets it through [`RangeCache::install_succeeded`].
//!
//! Only fixed names under a component-derived directory are ever touched, and
//! [`RangeCache::open`] refuses a directory that `canonicalize` places outside
//! the root, so a pre-planted symlink at `<root>/<component>/ranges` cannot
//! redirect writes. Residual risk, documented rather than claimed away: between
//! that check and an append, a writer with permission to modify
//! `/data/ota/<component>` could swap the directory or the log file for a
//! symlink (TOCTOU). That attacker can already rewrite `/data` wholesale, so
//! this is not a privilege boundary; it only stops an accidental or stale
//! symlink from silently pointing elsewhere.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use crate::config::Component;

use super::{Range, RangeSet};

/// The append-only log file.
pub const LOG_NAME: &str = "ranges.log";
/// The fixed scratch name a load-time compaction writes before renaming.
const COMPACT_NAME: &str = "ranges.compact";
/// The persisted attempt counter.
pub const ATTEMPTS_NAME: &str = "attempts";
/// Install attempts one cache may serve before delta retries are refused.
pub const MAX_FETCH_ATTEMPTS: u32 = 3;
/// The `/data` ceiling for one component's range cache (64 MiB), counted in
/// on-disk frame bytes so the real file never exceeds it.
pub const MAX_CACHE_BYTES: u64 = 64 * 1024 * 1024;

const MAGIC: [u8; 4] = *b"RG01";
/// magic + offset + length.
const FRAME: u64 = 16;

/// Why a cache operation could not proceed.
#[derive(Debug)]
pub enum CacheError {
    Io(io::Error),
    /// [`MAX_FETCH_ATTEMPTS`] is used up: retrying will not help.
    BudgetExhausted { attempts: u32 },
}

impl fmt::Display for CacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CacheError::Io(e) => write!(f, "range cache: {e}"),
            CacheError::BudgetExhausted { attempts } => write!(
                f,
                "range cache retry budget exhausted after {attempts} attempts"
            ),
        }
    }
}

impl std::error::Error for CacheError {}

impl From<io::Error> for CacheError {
    fn from(e: io::Error) -> CacheError {
        CacheError::Io(e)
    }
}

/// In-memory index entry pointing to a frame's payload on disk in `ranges.log`.
/// Keeping only `(Range, file_offset)` in RAM (24 B/block = ~24 KiB for 64 MiB
/// of 64 KiB blocks) keeps `scootie-update` far below its cgroup memory ceiling.
#[derive(Clone, Copy, Debug)]
struct IndexEntry {
    range: Range,
    /// Byte offset of the payload (immediately after the 16-byte frame header)
    /// inside `ranges.log`.
    file_offset: u64,
}

/// The per-component disk-backed range cache, indexed from its log at
/// construction without holding cached payloads in RAM.
pub struct RangeCache {
    dir: PathBuf,
    missing: RangeSet,
    limit: u64,
    bytes: u64,
    attempts: u32,
    entries: Vec<IndexEntry>,
    reader: Option<File>,
}

impl RangeCache {
    /// `<root>/<component>/ranges`, bounded by [`MAX_CACHE_BYTES`].
    pub fn open(root: &Path, component: Component, missing: RangeSet) -> io::Result<RangeCache> {
        RangeCache::open_with_limit(root, component, missing, MAX_CACHE_BYTES)
    }

    /// The same cache with an explicit `/data` ceiling (tests, tighter `/data`).
    pub fn open_with_limit(
        root: &Path,
        component: Component,
        missing: RangeSet,
        limit: u64,
    ) -> io::Result<RangeCache> {
        let dir = component_dir(root, component);
        if !dir.starts_with(root) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "range cache directory escapes its root",
            ));
        }
        fs::create_dir_all(&dir)?;
        // Lexical containment is not enough: `<root>/<component>/ranges` may
        // already be a symlink pointing anywhere. Resolve both sides and
        // refuse if the real directory left the real root.
        let real_root = fs::canonicalize(root)?;
        let real_dir = fs::canonicalize(&dir)?;
        if !real_dir.starts_with(&real_root) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "range cache directory resolves outside its root",
            ));
        }
        let mut cache = RangeCache {
            dir,
            missing,
            limit,
            bytes: 0,
            attempts: 0,
            entries: Vec::new(),
            reader: None,
        };
        cache.attempts = cache.read_attempts()?;
        cache.load()?;
        Ok(cache)
    }

    /// The directory this cache owns: `<root>/<component>/ranges`.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Bytes currently on disk: whole frames, header overhead included.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Number of indexed frames tracked in RAM (each entry is 24 bytes, never
    /// the payload itself).
    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    /// Whether `[start, start+len)` is wholly covered by a cached frame inside
    /// the plan's missing set (O(N) metadata check, zero disk I/O).
    pub fn contains(&self, start: u64, len: u64) -> bool {
        if len == 0 {
            return true;
        }
        if !self.missing.contains(start, len) {
            return false;
        }
        let Some(end) = start.checked_add(len - 1) else {
            return false;
        };
        self.entries
            .iter()
            .any(|entry| entry.range.start <= start && end <= entry.range.end)
    }

    /// The cached bytes for `[start, start+len)`, read directly from disk if
    /// one record covers them and the span is inside the plan's missing set.
    pub fn get(&self, start: u64, len: u64) -> Option<Vec<u8>> {
        if len == 0 {
            return Some(Vec::new());
        }
        if !self.missing.contains(start, len) {
            return None;
        }
        let end = start.checked_add(len - 1)?;
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.range.start <= start && end <= entry.range.end)?;
        let file_offset = entry.file_offset + (start - entry.range.start);
        let mut buf = vec![0u8; len as usize];
        if let Some(reader) = self.reader.as_ref() {
            reader.read_exact_at(&mut buf, file_offset).ok()?;
        } else {
            let reader = File::open(self.log_path()).ok()?;
            reader.read_exact_at(&mut buf, file_offset).ok()?;
        }
        Some(buf)
    }

    /// Append one span. Returns `false` (without writing) when the span is not
    /// wholly inside the missing set, already cached, or past the `/data`
    /// ceiling.
    pub fn record(&mut self, start: u64, data: &[u8]) -> io::Result<bool> {
        let len = data.len() as u64;
        if len == 0 || len > u32::MAX as u64 {
            return Ok(false);
        }
        if !self.missing.contains(start, len) {
            return Ok(false);
        }
        if self.contains(start, len) {
            return Ok(false);
        }
        if self.bytes + FRAME + len > self.limit {
            return Ok(false);
        }
        let mut header = [0u8; FRAME as usize];
        header[0..4].copy_from_slice(&MAGIC);
        header[4..12].copy_from_slice(&start.to_le_bytes());
        header[12..16].copy_from_slice(&(len as u32).to_le_bytes());
        // A success cleared the directory; a later attempt recreates it.
        fs::create_dir_all(&self.dir)?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log_path())?;
        file.write_all(&header)?;
        file.write_all(data)?;
        file.flush()?;
        let payload_offset = self.bytes + FRAME;
        self.entries.push(IndexEntry {
            range: Range {
                start,
                end: start + len - 1,
            },
            file_offset: payload_offset,
        });
        self.bytes += FRAME + len;
        if self.reader.is_none() {
            self.reader = File::open(self.log_path()).ok();
        }
        Ok(true)
    }
    /// How many install attempts this cache has served.
    pub fn attempts(&self) -> u32 {
        self.attempts
    }

    /// Count one install attempt. `Err(BudgetExhausted)` means
    /// [`MAX_FETCH_ATTEMPTS`] is used up and the caller must stop retrying.
    pub fn begin_attempt(&mut self) -> Result<u32, CacheError> {
        let next = self.attempts.saturating_add(1);
        self.attempts = next;
        fs::create_dir_all(&self.dir)?;
        fs::write(self.dir.join(ATTEMPTS_NAME), format!("{next}\n"))?;
        if next > MAX_FETCH_ATTEMPTS {
            return Err(CacheError::BudgetExhausted { attempts: next });
        }
        Ok(next)
    }

    /// Delete the cache and reset the retry budget. This is the success hook
    /// for **either** install method; [`RangeCache::install_succeeded`] names
    /// that intent for a full-image success.
    pub fn clear(&mut self) -> io::Result<()> {
        self.entries.clear();
        self.reader = None;
        self.bytes = 0;
        self.attempts = 0;
        remove_if_present(&self.log_path())?;
        remove_if_present(&self.dir.join(ATTEMPTS_NAME))?;
        match fs::remove_dir(&self.dir) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            // Something else owns the directory: leave it, never recurse.
            Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// **The single success hook: call after a successful install of either
    /// method.** A local full `.swu` install proves the device no longer needs
    /// the abandoned delta, so the next delta plan gets a fresh
    /// [`MAX_FETCH_ATTEMPTS`] budget; a delta success is the same reset plus its
    /// now-dead bytes. Without this call the three failed attempts of an
    /// abandoned delta would refuse every later delta on the component.
    pub fn install_succeeded(&mut self) -> io::Result<()> {
        self.clear()
    }

    fn log_path(&self) -> PathBuf {
        self.dir.join(LOG_NAME)
    }

    fn read_attempts(&self) -> io::Result<u32> {
        match fs::read_to_string(self.dir.join(ATTEMPTS_NAME)) {
            // A torn counter is the *exhausted* budget: treating it as zero
            // would silently grant a fresh set of retries after a crash.
            Ok(text) => Ok(text.trim().parse().unwrap_or(MAX_FETCH_ATTEMPTS)),
            // No file means a clean first run for this component.
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(0),
            Err(e) => Err(e),
        }
    }

    fn load(&mut self) -> io::Result<()> {
        let path = self.log_path();
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        let file_len = file.metadata()?.len();
        let mut pos = 0u64;
        let mut stale = false;
        let mut header = [0u8; FRAME as usize];
        while pos + FRAME <= file_len {
            file.seek(SeekFrom::Start(pos))?;
            file.read_exact(&mut header)?;
            if header[0..4] != MAGIC {
                stale = true;
                break;
            }
            let start = u64::from_le_bytes(
                header[4..12]
                    .try_into()
                    .expect("8 bytes for the offset"),
            );
            let len = u32::from_le_bytes(
                header[12..16]
                    .try_into()
                    .expect("4 bytes for the length"),
            ) as u64;
            let payload_offset = pos + FRAME;
            let Some(end) = payload_offset.checked_add(len) else {
                stale = true;
                break;
            };
            if end > file_len {
                stale = true;
                break;
            }
            // A record outside the current plan's missing set (or past the
            // ceiling) cannot be used; it is dropped from the log below, never
            // left to occupy space the new plan's appends may reuse.
            if len > 0 && self.missing.contains(start, len) && self.bytes + FRAME + len <= self.limit
            {
                self.entries.push(IndexEntry {
                    range: Range {
                        start,
                        end: start + len - 1,
                    },
                    file_offset: payload_offset,
                });
                self.bytes += FRAME + len;
            } else {
                stale = true;
            }
            pos = end;
        }
        if pos != file_len {
            stale = true;
        }
        if stale {
            self.compact(file)?;
        } else {
            self.reader = Some(file);
        }
        Ok(())
    }

    /// Rewrite the log with exactly the retained frames by streaming from the
    /// old file in fixed 64 KiB chunks: frames from an earlier plan, frames
    /// past the ceiling and a torn tail are removed without loading the log
    /// into RAM.
    fn compact(&mut self, old_file: File) -> io::Result<()> {
        let temp = self.dir.join(COMPACT_NAME);
        let mut buf = vec![0u8; 64 * 1024];
        {
            let mut out = File::create(&temp)?;
            let mut new_pos = 0u64;
            for entry in &mut self.entries {
                let len = entry.range.len();
                let mut header = [0u8; FRAME as usize];
                header[0..4].copy_from_slice(&MAGIC);
                header[4..12].copy_from_slice(&entry.range.start.to_le_bytes());
                header[12..16].copy_from_slice(&(len as u32).to_le_bytes());
                out.write_all(&header)?;
                let mut copied = 0u64;
                while copied < len {
                    let step = (len - copied).min(buf.len() as u64) as usize;
                    old_file.read_exact_at(&mut buf[..step], entry.file_offset + copied)?;
                    out.write_all(&buf[..step])?;
                    copied += step as u64;
                }
                entry.file_offset = new_pos + FRAME;
                new_pos += FRAME + len;
            }
            out.flush()?;
        }
        drop(old_file);
        fs::rename(&temp, self.log_path())?;
        self.reader = File::open(self.log_path()).ok();
        Ok(())
    }
}

/// `<root>/<component>/ranges` — the only directory this module writes.
pub fn component_dir(root: &Path, component: Component) -> PathBuf {
    root.join(component.wire()).join("ranges")
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}
