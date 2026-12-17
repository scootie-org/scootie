//! Immutable slot directories, atomic `current`/`previous` symlinks, and GC.

use std::ffi::OsString;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

use crate::error::{MapstoreError, Result};

pub const REQUIRED_FILES: [&str; 6] = [
    "map.mbtiles",
    "router/base.pack",
    "router/manifest.json",
    "geocoder.bin",
    "manifest.json",
    "index.bin",
];

static STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotMeta {
    pub slot: String,
    pub region: String,
    pub version: String,
    pub root: String,
}

impl SlotMeta {
    pub fn dir(&self, root: &Path) -> PathBuf {
        root.join(&self.slot)
    }
}

/// Sync a directory's entries to disk.
pub fn fsync_dir(path: &Path) -> Result<()> {
    let dir = File::open(path).map_err(|err| {
        MapstoreError::new(format!("open dir {} for fsync: {err}", path.display()))
    })?;
    dir.sync_all()
        .map_err(|err| MapstoreError::new(format!("fsync dir {}: {err}", path.display())))?;
    Ok(())
}

/// Create a fresh hidden staging directory under `root`.
pub fn create_stage_dir(root: &Path) -> Result<PathBuf> {
    fs::create_dir_all(root)?;
    let pid = std::process::id();
    for _ in 0..1000 {
        let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = format!(".stage-{pid}-{seq}");
        let path = root.join(&name);
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(MapstoreError::new(format!(
                    "create staging dir {}: {err}",
                    path.display()
                )))
            }
        }
    }
    Err(MapstoreError::new(format!(
        "could not allocate a staging directory under {}",
        root.display()
    )))
}

/// Best-effort removal of a staging directory after a failed operation.
pub fn cleanup_stage(path: &Path) {
    let _ = fs::remove_dir_all(path);
}

/// Read the slot manifest summary from `slot/manifest.json`.
pub fn read_slot_meta(root: &Path, slot: &str) -> Result<SlotMeta> {
    let dir = root.join(slot);
    let path = dir.join("manifest.json");
    let text = fs::read_to_string(&path)
        .map_err(|err| MapstoreError::new(format!("read {}: {err}", path.display())))?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|err| MapstoreError::new(format!("parse {}: {err}", path.display())))?;
    let region = value
        .get("region")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let version = value
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let root_hex = value
        .get("root")
        .and_then(Value::as_str)
        .or_else(|| value.get("content_root").and_then(Value::as_str))
        .unwrap_or_default()
        .to_string();
    if !is_hex32(&root_hex) {
        return Err(MapstoreError::new(format!(
            "{} has missing or invalid root",
            path.display()
        )));
    }
    if version.is_empty() {
        return Err(MapstoreError::new(format!(
            "{} has missing version",
            path.display()
        )));
    }
    Ok(SlotMeta {
        slot: slot.to_string(),
        region,
        version,
        root: root_hex,
    })
}

fn is_hex32(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Lightweight validation of an immutable slot before it is activated or
/// used as a rollback target: required files exist and are non-empty, and the
/// manifest carries region/version/root.
pub fn validate_slot(root: &Path, slot: &str) -> Result<SlotMeta> {
    if slot.contains('/') || slot.is_empty() || slot.starts_with('.') {
        return Err(MapstoreError::new(format!("invalid slot name {slot:?}")));
    }
    let dir = root.join(slot);
    if !dir.is_dir() {
        return Err(MapstoreError::new(format!(
            "slot directory {} does not exist",
            dir.display()
        )));
    }
    for rel in REQUIRED_FILES {
        let path = dir.join(rel);
        let meta = fs::metadata(&path).map_err(|err| {
            MapstoreError::new(format!("slot {} missing {rel}: {err}", dir.display()))
        })?;
        if !meta.is_file() || meta.len() == 0 {
            return Err(MapstoreError::new(format!(
                "slot {} has empty or non-file {rel}",
                dir.display()
            )));
        }
    }
    read_slot_meta(root, slot)
}

/// Choose a slot directory name for `root_hex`, handling prefix collisions.
pub fn choose_slot_name(root: &Path, root_hex: &str) -> Result<String> {
    if !is_hex32(root_hex) {
        return Err(MapstoreError::new(format!("invalid root hex {root_hex:?}")));
    }
    for len in [16usize, 24, 32, 48, 64] {
        let name = format!("slot-{}", &root_hex[..len]);
        let path = root.join(&name);
        match read_slot_meta(root, &name) {
            Ok(meta) if meta.root == root_hex => return Ok(name),
            Ok(_) if len < 64 => continue,
            Ok(_) => {
                return Err(MapstoreError::new(format!(
                    "slot {name} exists with a different root"
                )));
            }
            Err(_) if path.exists() => {
                // An unreadable leftover slot directory: pick a longer prefix
                // unless we already used the full root.
                if len < 64 {
                    continue;
                }
                return Err(MapstoreError::new(format!(
                    "slot {name} exists and is not a valid slot"
                )));
            }
            Err(_) => return Ok(name),
        }
    }
    Err(MapstoreError::new("could not choose a slot name"))
}

/// Atomically move a finished stage directory to its immutable slot name.
///
/// If the destination already exists with the same manifest root, the staged
/// copy is discarded and the existing slot is reused.
pub fn publish_stage(root: &Path, stage: &Path, root_hex: &str) -> Result<String> {
    let slot = choose_slot_name(root, root_hex)?;
    let dest = root.join(&slot);
    if dest.exists() {
        let same_root = read_slot_meta(root, &slot).is_ok_and(|meta| meta.root == root_hex);
        if same_root && validate_slot(root, &slot).is_ok() {
            cleanup_stage(stage);
            return Ok(slot);
        }
        if same_root {
            // Repair a corrupted slot with the newly staged verified copy.
            fs::remove_dir_all(&dest).map_err(|err| {
                MapstoreError::new(format!("remove corrupted slot {}: {err}", dest.display()))
            })?;
        } else {
            return Err(MapstoreError::new(format!(
                "slot {} already exists with different content",
                dest.display()
            )));
        }
    }
    fsync_dir(stage)?;
    if stage.join("router").is_dir() {
        fsync_dir(&stage.join("router"))?;
    }
    fs::rename(stage, &dest).map_err(|err| {
        MapstoreError::new(format!(
            "rename stage {} -> {}: {err}",
            stage.display(),
            dest.display()
        ))
    })?;
    fsync_dir(root)?;
    Ok(slot)
}

fn read_link_target(path: &Path) -> Option<OsString> {
    fs::read_link(path)
        .ok()
        .map(|target| target.into_os_string())
}

fn link_slot_name(path: &Path) -> Option<String> {
    let target = read_link_target(path)?;
    let target_path = Path::new(&target);
    let name = target_path.file_name()?.to_string_lossy().into_owned();
    if name.is_empty() || name.starts_with('.') || name.contains('/') {
        return None;
    }
    Some(name)
}

pub fn current_slot(root: &Path) -> Option<String> {
    link_slot_name(&root.join("current"))
}

pub fn previous_slot(root: &Path) -> Option<String> {
    link_slot_name(&root.join("previous"))
}

fn atomic_symlink(root: &Path, link_name: &str, target: &str) -> Result<()> {
    let temp_name = format!(
        ".{link_name}.tmp.{}.{}",
        std::process::id(),
        STAGE_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let temp = root.join(&temp_name);
    let _ = fs::remove_file(&temp);
    std::os::unix::fs::symlink(target, &temp).map_err(|err| {
        MapstoreError::new(format!(
            "create temporary symlink {} -> {target}: {err}",
            temp.display()
        ))
    })?;
    let link = root.join(link_name);
    fs::rename(&temp, &link).map_err(|err| {
        let _ = fs::remove_file(&temp);
        MapstoreError::new(format!(
            "rename symlink {} -> {}: {err}",
            temp.display(),
            link.display()
        ))
    })?;
    fsync_dir(root)?;
    Ok(())
}

/// Atomically activate `new_slot`, keeping the old current as `previous`.
/// Returns the previous slot name if any.
pub fn activate_slot(root: &Path, new_slot: &str) -> Result<Option<String>> {
    let existing_current = current_slot(root);
    if existing_current.as_deref() == Some(new_slot) {
        // Already active: leave previous untouched.
        return Ok(previous_slot(root));
    }
    let had_current = existing_current.is_some();
    let old = existing_current.filter(|s| s != new_slot);
    if let Some(old) = &old {
        atomic_symlink(root, "previous", old)?;
    } else if !had_current {
        // Clear any stale rollback pointer left by an interrupted first install.
        let stale = root.join("previous");
        if stale.symlink_metadata().is_ok() {
            let _ = fs::remove_file(&stale);
            fsync_dir(root)?;
        }
    }
    atomic_symlink(root, "current", new_slot)?;
    Ok(old)
}

/// Swap `current` and `previous` after validating the previous slot.
pub fn rollback_slot(root: &Path) -> Result<(String, String)> {
    let current =
        current_slot(root).ok_or_else(|| MapstoreError::new("no active slot to roll back"))?;
    let previous = previous_slot(root)
        .ok_or_else(|| MapstoreError::new("no previous slot available for rollback"))?;
    if previous == current {
        return Err(MapstoreError::new("previous slot equals current slot"));
    }
    validate_slot(root, &previous)?;
    atomic_symlink(root, "previous", &current)?;
    atomic_symlink(root, "current", &previous)?;
    Ok((previous, current))
}

/// Remove slot directories other than current and previous. Errors are returned
/// for logging by the caller; activation stays successful.
pub fn gc_old_slots(root: &Path) -> Result<Vec<String>> {
    let keep: Vec<String> = [current_slot(root), previous_slot(root)]
        .into_iter()
        .flatten()
        .collect();
    let mut removed = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("slot-") {
            continue;
        }
        if keep.iter().any(|k| k == &name) {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            fs::remove_dir_all(&path).map_err(|err| {
                MapstoreError::new(format!("remove old slot {}: {err}", path.display()))
            })?;
            removed.push(name);
        }
    }
    if !removed.is_empty() {
        fsync_dir(root)?;
    }
    Ok(removed)
}
