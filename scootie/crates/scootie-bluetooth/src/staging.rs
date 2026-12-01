//! The OTA staging tree: `<dir>/<component>/<staged_name>.part` while a bundle
//! is being received, `<staged_name>` once it has been verified, and a
//! `<bundle_id>.json` sidecar holding the transfer identity.
//!
//! A cut transfer (BLE disconnect, iMX reboot) leaves the `.part` and its
//! sidecar behind; the next START resumes at a chunk boundary of the received
//! bytes when the identity matches, and restarts from zero otherwise. The
//! bundle only appears at the final path in [`Staging::complete`], so a listing
//! never exposes a half-written file.

use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Kept free on top of a bundle's size so staging never starves the rest of
/// `/data`.
pub const FREE_SPACE_MARGIN: u64 = 32 << 20;

/// How long an untouched partial transfer survives before cleanup.
pub const STALE_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Transfer identity recorded next to the `.part` file. A START whose identity
/// does not match restarts the transfer from zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sidecar {
    pub bundle_id: String,
    pub component: String,
    pub total_size: u32,
    pub sha256: String,
    pub chunk_size: u16,
    pub created_at: String,
}

/// The identity a START carries. A sidecar resumes only when all of these
/// match; bundle and component are already implied by the file's path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResumeIdentity<'a> {
    pub sha256: &'a str,
    pub total_size: u32,
    pub chunk_size: u16,
}

impl Sidecar {
    /// Whether a START with this identity may resume an existing `.part`.
    pub fn matches(&self, identity: &ResumeIdentity<'_>) -> bool {
        self.sha256 == identity.sha256
            && self.total_size == identity.total_size
            && self.chunk_size == identity.chunk_size
    }
}

/// On-disk name of a completed bundle. A `.swu` bundle keeps its name; every
/// other ID names a full image and gets `.swu` — the only artifact type an
/// update carries since the Mender bundle was deleted.
pub fn staged_name(bundle_id: &str) -> String {
    if bundle_id.ends_with(".swu") {
        bundle_id.to_owned()
    } else {
        format!("{bundle_id}.swu")
    }
}

pub struct Staging {
    dir: PathBuf,
}

impl Staging {
    pub fn new(dir: impl Into<PathBuf>) -> Staging {
        Staging { dir: dir.into() }
    }

    fn component_dir(&self, component: &str) -> PathBuf {
        self.dir.join(component)
    }

    /// Partial bundle — the write target.
    pub fn part_path(&self, component: &str, bundle_id: &str) -> PathBuf {
        self.component_dir(component)
            .join(format!("{}.part", staged_name(bundle_id)))
    }

    /// Where a verified bundle lands.
    pub fn final_path(&self, component: &str, bundle_id: &str) -> PathBuf {
        self.component_dir(component).join(staged_name(bundle_id))
    }

    pub fn sidecar_path(&self, component: &str, bundle_id: &str) -> PathBuf {
        self.component_dir(component)
            .join(format!("{bundle_id}.json"))
    }

    /// The sidecar for a bundle, or `None` when absent or not a valid sidecar.
    pub fn load_sidecar(&self, component: &str, bundle_id: &str) -> Option<Sidecar> {
        let data = fs::read(self.sidecar_path(component, bundle_id)).ok()?;
        Sidecar::from_json(&data)
    }

    /// Persist the sidecar atomically: write and fsync a `.tmp`, rename it into
    /// place, then fsync the directory.
    pub fn write_sidecar(&self, component: &str, sc: &Sidecar) -> io::Result<()> {
        let dir = self.component_dir(component);
        fs::create_dir_all(&dir)?;
        let path = self.sidecar_path(component, &sc.bundle_id);
        write_atomic(&path, &sc.to_json())?;
        sync_dir(&dir)
    }

    /// Remove the partial file, the completed bundle and the sidecar.
    pub fn discard(&self, component: &str, bundle_id: &str) {
        let _ = fs::remove_file(self.part_path(component, bundle_id));
        let _ = fs::remove_file(self.final_path(component, bundle_id));
        let _ = fs::remove_file(self.sidecar_path(component, bundle_id));
    }

    /// Remove the transfer bookkeeping but keep a completed bundle.
    pub fn forget(&self, component: &str, bundle_id: &str) {
        let _ = fs::remove_file(self.part_path(component, bundle_id));
        let _ = fs::remove_file(self.sidecar_path(component, bundle_id));
    }

    /// Current size of the partial file (0 when absent).
    pub fn part_size(&self, component: &str, bundle_id: &str) -> u32 {
        fs::metadata(self.part_path(component, bundle_id))
            .map(|m| m.len() as u32)
            .unwrap_or(0)
    }

    /// Whether the staging filesystem can hold `need` more bytes plus
    /// [`FREE_SPACE_MARGIN`].
    pub fn has_space(&self, need: u64) -> bool {
        if fs::create_dir_all(&self.dir).is_err() {
            return false;
        }
        let Ok(path) = CString::new(self.dir.as_os_str().as_bytes()) else {
            return false;
        };
        let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statfs(path.as_ptr(), &mut stat) } != 0 {
            // Let the write path surface the real error.
            return true;
        }
        let free = (stat.f_bavail as u64).saturating_mul(stat.f_bsize as u64);
        free >= need.saturating_add(FREE_SPACE_MARGIN)
    }

    /// Remove `.swu.part` transfers untouched for [`STALE_AGE`] and their
    /// sidecars. Completed bundles are never touched.
    /// Returns the number of partial transfers removed.
    pub fn cleanup_stale(&self) -> usize {
        let mut removed = 0;
        for component in ["mdb", "dbc"] {
            let dir = self.component_dir(component);
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let file_name = entry.file_name();
                let Some(name) = file_name.to_str() else {
                    continue;
                };
                let Some(bundle_id) = name.strip_suffix(".swu.part") else {
                    continue;
                };
                let Ok(modified) = entry.metadata().and_then(|m| m.modified()) else {
                    continue;
                };
                if SystemTime::now()
                    .duration_since(modified)
                    .unwrap_or_default()
                    < STALE_AGE
                {
                    continue;
                }
                if fs::remove_file(entry.path()).is_err() {
                    continue;
                }
                // The sidecar is keyed by the bundle ID, not the staged name.
                let _ = fs::remove_file(dir.join(format!("{bundle_id}.json")));
                removed += 1;
            }
        }
        removed
    }

    /// Write `chunk` at `offset` and fsync the partial file before returning.
    pub fn append(
        &self,
        component: &str,
        bundle_id: &str,
        offset: u64,
        chunk: &[u8],
    ) -> io::Result<u64> {
        fs::create_dir_all(self.component_dir(component))?;
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.part_path(component, bundle_id))?;
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(chunk)?;
        file.sync_all()?;
        Ok(offset + chunk.len() as u64)
    }

    /// Move the verified `.part` to its final path, fsync file and directory,
    /// and keep the sidecar. The bundle becomes visible only here, but the
    /// transfer is not over: the sidecar is released by [`Staging::forget`] or
    /// [`Staging::discard`] when the install reaches a terminal state, so a
    /// crash before then still finds the completed bundle. Calling this again
    /// for a bundle that is already final reports the same path.
    pub fn complete(&self, component: &str, bundle_id: &str) -> io::Result<PathBuf> {
        let final_path = self.final_path(component, bundle_id);
        let part = self.part_path(component, bundle_id);
        if !part.exists() && final_path.exists() {
            return Ok(final_path);
        }
        let dir = self.component_dir(component);
        fs::create_dir_all(&dir)?;
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(&part)?
            .sync_all()?;
        fs::rename(&part, &final_path)?;
        sync_dir(&dir)?;
        Ok(final_path)
    }

    /// Resume offset for a START, or 0 when the transfer must restart from
    /// zero. A missing or identity-mismatched sidecar drops the partial and its
    /// bookkeeping so the new transfer cannot inherit stale bytes; a verified
    /// final is never removed here.
    pub fn resume_offset(
        &self,
        component: &str,
        bundle_id: &str,
        identity: &ResumeIdentity<'_>,
    ) -> u64 {
        let Some(sidecar) = self.load_sidecar(component, bundle_id) else {
            self.forget(component, bundle_id);
            return 0;
        };
        if !sidecar.matches(identity) || identity.chunk_size == 0 {
            self.forget(component, bundle_id);
            return 0;
        }
        let size = u64::from(self.part_size(component, bundle_id));
        let chunk = u64::from(identity.chunk_size);
        // An unsynced tail may be torn after a hard reboot; only whole chunks
        // are safe to resume.
        let resume = size - size % chunk;
        if resume > u64::from(identity.total_size) {
            0
        } else {
            resume
        }
    }
}

impl Sidecar {
    fn to_json(&self) -> Vec<u8> {
        serde_json::json!({
            "bundle_id": self.bundle_id,
            "component": self.component,
            "total_size": self.total_size,
            "sha256": self.sha256,
            "chunk_size": self.chunk_size,
            "created_at": self.created_at,
        })
        .to_string()
        .into_bytes()
    }

    /// All six fields are required. The reference contract tolerates a partial
    /// object, but a sidecar without an identity field cannot authorize a
    /// resume; rejecting it deliberately restarts the transfer from zero.
    fn from_json(data: &[u8]) -> Option<Sidecar> {
        let value: serde_json::Value = serde_json::from_slice(data).ok()?;
        let object = value.as_object()?;
        Some(Sidecar {
            bundle_id: object.get("bundle_id")?.as_str()?.to_owned(),
            component: object.get("component")?.as_str()?.to_owned(),
            total_size: u32::try_from(object.get("total_size")?.as_u64()?).ok()?,
            sha256: object.get("sha256")?.as_str()?.to_owned(),
            chunk_size: u16::try_from(object.get("chunk_size")?.as_u64()?).ok()?,
            created_at: object.get("created_at")?.as_str()?.to_owned(),
        })
    }
}

fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut tmp_name = path.as_os_str().to_owned();
    tmp_name.push(".tmp");
    let tmp = PathBuf::from(tmp_name);
    let write = (|| -> io::Result<()> {
        let mut file = File::create(&tmp)?;
        file.write_all(data)?;
        file.sync_all()
    })();
    if let Err(err) = write {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}
