//! Settings seeding, durable TOML persistence, and service-mode overlay logic.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use parking_lot::MutexGuard;

use super::state::{apply_push, Inner, OverlayBase, StateWrite, DATA_STORE_CODE, DATA_STORE_GROUP};
use super::value::{is_absent_or_empty, Hash, Val};
use super::Broker;
use crate::settings::{self, Schema};
use crate::state_keys_capnp::StateKey;

impl Broker {
    /// Seed the global settings set from the settings file and schema defaults,
    /// then flip the state-ready flag. An absent file, empty file, or empty
    /// section seeds defaults only (factory reset). Any value that fails schema
    /// validation falls back to its default.
    pub fn seed_settings(&self) -> Result<u32, String> {
        let _writer = self.settings_writer.lock();
        let mut inner = self.inner.lock();
        // A store that cannot be read at boot must not brick the board:
        // the scooter still needs a bus and (possibly factory) settings. The
        // unreadable store is a real problem, so it raises the fault here; an
        // absent file/directory is simply "no overrides" (already `Ok`).
        let over = match settings::load_overrides(&self.settings_file, &inner.schema) {
            Ok(over) => over,
            Err(_e) => {
                inner.data_store_fault = true;
                inner.fault(DATA_STORE_GROUP, DATA_STORE_CODE, true);
                log::warn!(
                    "scootie-broker: settings store unreadable \
                     ({DATA_STORE_GROUP}/{DATA_STORE_CODE}); seeding schema defaults in memory"
                );
                BTreeMap::new()
            }
        };
        // Recovery of preferences never authorizes ownership enrollment. The
        // marker survives a missing/truncated settings file; quarantine stays
        // unhealthy until explicitly repaired, even if later writes save defaults.
        let provisioned = self.settings_file.with_extension("toml.provisioned");
        let stored_credentials = over
            .iter()
            .any(|(k, v)| is_credential_setting(k) && !v.trim().is_empty());
        let recovery = inner.data_store_fault
            || self.settings_file.with_extension("toml.bad").exists()
            // A degraded boot may already have saved defaults to a nonempty
            // file. Previously provisioned ownership is still missing then.
            || (provisioned.exists() && !stored_credentials)
            || !self.settings_file.parent().is_some_and(|p| p.is_dir())
            || (self.settings_file.starts_with("/data") && !data_mounted_writable());
        inner.state.entry(StateKey::System).or_default().insert(
            "settings-store-health".into(),
            Val::Text(
                if recovery {
                    "recovery-required"
                } else {
                    "healthy"
                }
                .into(),
            ),
        );
        let mut seed = inner.schema.defaults();
        for (k, v) in over {
            if inner.schema.validate(&k, &v).is_ok() {
                seed.insert(k, v);
            }
        }
        let mut hash = Hash::new();
        for (k, v) in seed {
            hash.insert(k, Val::Text(v));
        }
        // Heal missing/invalid saved-location UUIDs before publishing settings
        // and rewrite the TOML file if any record was repaired.
        let repaired = crate::nav::heal_settings(&mut hash);
        let mut delta = Vec::with_capacity(hash.len());
        for (k, v) in &hash {
            let generation = inner.bump_generation(StateKey::Settings, k);
            delta.push(StateWrite {
                name: k.clone(),
                val: v.clone(),
                generation,
                value_changed: true,
            });
        }
        inner.state.insert(StateKey::Settings, hash);
        inner.settings_ready = true;
        inner.seeded_fields = delta.len() as u32;
        inner.emit_state_delta(StateKey::Settings, &delta);
        // Active navigation belongs to this boot, not persistent settings.
        let settings = inner
            .state
            .get(&StateKey::Settings)
            .cloned()
            .unwrap_or_default();
        let projected = apply_push(
            &mut inner,
            StateKey::Navigation,
            crate::nav::projection(None),
            false,
        );
        inner.emit_state_delta(StateKey::Navigation, &projected);
        // Persist repaired records (or newly provisioned credentials) so
        // assigned identities survive reboot. A store failure raises the
        // data-store fault while the broker still boots and serves from memory.
        let has_credentials = settings
            .iter()
            .any(|(k, v)| is_credential_setting(k) && !v.to_string().trim().is_empty());
        if repaired || (has_credentials && !provisioned.exists()) {
            let _ = self.persist_settings_with_fault(&mut inner);
        }
        // If the service-mode sidecar is active across a reboot, re-capture
        // the persisted user base values and force the overlay in memory.
        if load_overlay_active(&self.overlay_state_path()) {
            if let Err(e) = self.apply_overlay_locked(&mut inner) {
                log::warn!("scootie-broker: service overlay re-apply failed: {e}");
            }
        }
        Ok(inner.seeded_fields)
    }

    /// Persist the settings state, surfacing a `/data` store failure as ONE
    /// bus fault (`system`/`data-store-unwritable`) with one log line per
    /// transition, and clearing it on the next successful persist.
    ///
    /// The broker never exits on this failure: the in-memory settings stay
    /// authoritative (the scooter runs, possibly on factory defaults) and every
    /// later accepted write retries the persist. `inner.data_store_fault` makes
    /// repeated failures silent, so a full disk does not flood the log or the
    /// fault stream.
    pub(super) fn persist_settings_with_fault(
        &self,
        inner: &mut MutexGuard<'_, Inner>,
    ) -> Result<(), String> {
        let hash = inner
            .state
            .get(&StateKey::Settings)
            .cloned()
            .unwrap_or_default();
        let overlay = inner.overlay.clone();
        self.persist_candidate_settings_with_overlay(inner, hash, overlay.as_ref())
    }

    pub(super) fn persist_candidate_settings_with_overlay(
        &self,
        inner: &mut MutexGuard<'_, Inner>,
        mut candidate: Hash,
        overlay: Option<&OverlayBase>,
    ) -> Result<(), String> {
        // Service mode is a temporary overlay; a periodic trip checkpoint must
        // not turn its forced values into permanent user preferences.
        if let Some(overlay) = overlay {
            for (name, base) in &overlay.values {
                match base {
                    Some(value) => {
                        candidate.insert(name.clone(), Val::Text(value.clone()));
                    }
                    None => {
                        candidate.remove(name);
                    }
                }
            }
        }
        let schema = inner.schema.clone();
        // The settings writer gate keeps this snapshot ordered with other
        // settings writes. Live state reads/writes continue during disk I/O.
        let result = MutexGuard::unlocked(inner, || {
            persist_settings(candidate, &schema, &self.settings_file)
        });
        match &result {
            Err(e) => {
                if !inner.data_store_fault {
                    inner.data_store_fault = true;
                    inner.fault(DATA_STORE_GROUP, DATA_STORE_CODE, true);
                    log::warn!(
                        "scootie-broker: data store unwritable ({DATA_STORE_GROUP}/{DATA_STORE_CODE}): \
                         {e}"
                    );
                }
            }
            Ok(()) => {
                if inner.data_store_fault {
                    inner.data_store_fault = false;
                    inner.fault(DATA_STORE_GROUP, DATA_STORE_CODE, false);
                    log::info!(
                        "scootie-broker: data store writable again \
                         ({DATA_STORE_GROUP}/{DATA_STORE_CODE} cleared)"
                    );
                }
            }
        }
        result
    }

    /// Capture the base values and force service mode atomically. The captured
    /// base is what a later clear restores; the forced values are never
    /// persisted to `/data/settings.toml`, so a reboot recovers the user's
    /// configuration.
    pub(super) fn apply_overlay_locked(
        &self,
        inner: &mut MutexGuard<'_, Inner>,
    ) -> Result<(), String> {
        if inner.overlay.is_some() {
            return Ok(());
        }
        let current = inner
            .state
            .get(&StateKey::Settings)
            .cloned()
            .unwrap_or_default();
        let mut base = BTreeMap::new();
        let mut writes: Vec<(String, Val)> = Vec::with_capacity(settings::OVERLAY_FIELDS.len() + 1);
        for (key, forced) in settings::OVERLAY_FIELDS {
            base.insert(key.to_string(), current.get(key).map(|v| v.to_string()));
            writes.push((key.to_string(), Val::Text(forced.to_string())));
        }
        writes.push((
            settings::OVERLAY_STATUS.to_string(),
            Val::Text("true".to_string()),
        ));
        log::info!("service overlay enabled");
        inner.overlay = Some(OverlayBase { values: base });
        let delta = apply_push(inner, StateKey::Settings, writes, false);
        inner.emit_state_delta(StateKey::Settings, &delta);
        if let Err(e) = MutexGuard::unlocked(inner, || {
            save_overlay_active(&self.overlay_state_path(), true)
        }) {
            log::warn!("scootie-broker: persist service overlay flag: {e}");
        }
        Ok(())
    }

    /// Restore the captured base values (absent keys fall back to the schema
    /// default or are dropped), clear the status flag and persist the restored
    /// user base.
    pub(super) fn clear_overlay_locked(
        &self,
        inner: &mut MutexGuard<'_, Inner>,
    ) -> Result<(), String> {
        let Some(base) = inner.overlay.take() else {
            return Ok(());
        };
        log::info!("service overlay disabled; restoring user settings");
        let defaults = inner.schema.defaults();
        let mut writes: Vec<(String, Val)> = Vec::with_capacity(base.values.len() + 1);
        for (key, old) in &base.values {
            let val = match old {
                Some(v) => Val::Text(v.clone()),
                None => match defaults.get(key) {
                    Some(d) => Val::Text(d.clone()),
                    None => Val::Absent,
                },
            };
            writes.push((key.clone(), val));
        }
        writes.push((
            settings::OVERLAY_STATUS.to_string(),
            Val::Text("false".to_string()),
        ));
        let delta = apply_push(inner, StateKey::Settings, writes, false);
        inner.emit_state_delta(StateKey::Settings, &delta);
        let _ = self.persist_settings_with_fault(inner);
        if let Err(e) = MutexGuard::unlocked(inner, || {
            save_overlay_active(&self.overlay_state_path(), false)
        }) {
            log::warn!("scootie-broker: persist service overlay flag: {e}");
        }
        Ok(())
    }

    /// Sidecar state file (`service-mode.json`), located beside the settings TOML.
    pub(super) fn overlay_state_path(&self) -> PathBuf {
        self.settings_file
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("service-mode.json")
    }
}

/// Intercept writes to overlaid settings keys while service mode is active.
///
/// Updates `candidate_overlay` with any modified base values and rewrites live
/// op values to the forced service-mode value so live state stays forced while
/// the captured base (persisted to TOML and restored on `clear:service`) stays
/// up to date. For `seed == true` (`SeedIfAbsent`), absent/empty checks run
/// against the captured base value rather than the forced live value.
///
/// Returns `true` when at least one captured base value changed.
pub(super) fn intercept_settings_overlay(
    candidate_overlay: &mut Option<OverlayBase>,
    fields: &mut [(String, Val)],
    seed: bool,
) -> bool {
    let Some(overlay) = candidate_overlay.as_mut() else {
        return false;
    };
    let mut base_changed = false;
    for (name, val) in fields.iter_mut() {
        let Some(forced) = settings::overlay_value(name) else {
            continue;
        };
        let slot = overlay.values.entry(name.clone()).or_insert(None);
        let new_base = Some(val.to_string());
        if seed {
            let existing = slot.as_ref().map(|s| Val::Text(s.clone()));
            if is_absent_or_empty(existing.as_ref()) && *slot != new_base {
                *slot = new_base;
                base_changed = true;
            }
        } else if *slot != new_base {
            *slot = new_base;
            base_changed = true;
        }
        *val = Val::Text(forced.to_string());
    }
    base_changed
}

/// Load the service-mode overlay sidecar; a missing or malformed file means
/// "not active".
pub(super) fn load_overlay_active(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|v| v.get("active").and_then(serde_json::Value::as_bool))
        .unwrap_or(false)
}

/// Atomically persist the service-mode overlay sidecar (separate from settings TOML).
pub(super) fn save_overlay_active(path: &Path, active: bool) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    }
    let body = serde_json::json!({"active": active, "name": "service"}).to_string();
    let tmp = path.with_extension("json.tmp");
    let mut file =
        std::fs::File::create(&tmp).map_err(|e| format!("creating {}: {e}", tmp.display()))?;
    file.write_all(body.as_bytes())
        .map_err(|e| format!("writing {}: {e}", tmp.display()))?;
    file.sync_all()
        .map_err(|e| format!("syncing {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("renaming {}: {e}", path.display()))?;
    if let Some(dir) = path.parent() {
        let sync_dir = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        };
        std::fs::File::open(sync_dir)
            .and_then(|d| d.sync_all())
            .map_err(|e| format!("syncing {}: {e}", sync_dir.display()))?;
    }
    Ok(())
}

/// A missing /data mount is degraded storage, never a factory-fresh scooter.
fn data_mounted_writable() -> bool {
    std::fs::read_to_string("/proc/mounts").is_ok_and(|mounts| {
        mounts.lines().any(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            fields.len() > 3 && fields[1] == "/data" && fields[3].split(',').any(|f| f == "rw")
        })
    })
}

pub(super) fn is_credential_setting(name: &str) -> bool {
    matches!(
        name,
        "keycard.masters" | "keycard.authorized" | "keycard.phone-keys"
    )
}

pub(super) fn requires_durable_setting(name: &str) -> bool {
    is_credential_setting(name) || name == "internal.trip-counter"
}

pub(super) fn stage_settings(hash: &mut Hash, fields: &[(String, Val)], seed: bool) {
    for (name, value) in fields {
        if seed && !is_absent_or_empty(hash.get(name)) {
            continue;
        }
        if *value == Val::Absent {
            hash.remove(name);
        } else {
            hash.insert(name.clone(), value.clone());
        }
    }
}

fn persist_settings(hash: Hash, schema: &Schema, path: &Path) -> Result<(), String> {
    let map: BTreeMap<String, String> = hash
        .into_iter()
        .filter_map(|(k, v)| match v {
            Val::Absent => None,
            other => Some((k, other.to_string())),
        })
        .collect();
    // Establish this before saving credentials so any interrupted creation
    // fails closed rather than looking like a new scooter on the next boot.
    if map
        .iter()
        .any(|(k, v)| is_credential_setting(k) && !v.trim().is_empty())
    {
        let marker = path.with_extension("toml.provisioned");
        if !marker.exists() {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&marker)
                .map_err(|e| e.to_string())?;
            f.sync_all().map_err(|e| e.to_string())?;
            if let Some(parent) = path.parent() {
                std::fs::File::open(parent)
                    .and_then(|f| f.sync_all())
                    .map_err(|e| e.to_string())?;
            }
        }
    }
    settings::save(&map, schema, path)
}
