//! Settings seeding, asynchronous durable TOML persistence, and schema-driven
//! named settings overlay logic.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

use parking_lot::{Condvar, Mutex, MutexGuard};

use super::state::{
    apply_decoded_ops, apply_push, encode_push_response, error_response_msg, ok_response_msg,
    ConnId, DecodedOp, Inner, OverlayBase, StateWrite, DATA_STORE_CODE, DATA_STORE_GROUP,
};
use super::value::{is_absent_or_empty, Hash, Val};
use super::Broker;
use crate::settings::{self, Schema, SettingsError};
use crate::state_keys_capnp::StateKey;

/// Typed error returned by broker settings-store operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    Settings(SettingsError),
    Io {
        op: &'static str,
        path: String,
        detail: String,
    },
    UnknownOverlayCommand(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Settings(e) => e.fmt(f),
            Self::Io { op, path, detail } => write!(f, "{op} {path}: {detail}"),
            Self::UnknownOverlayCommand(cmd) => {
                write!(f, "unknown service overlay command {cmd:?}")
            }
        }
    }
}

impl std::error::Error for StoreError {}

impl From<SettingsError> for StoreError {
    fn from(err: SettingsError) -> Self {
        Self::Settings(err)
    }
}

impl From<StoreError> for String {
    fn from(err: StoreError) -> Self {
        err.to_string()
    }
}

/// Asynchronous persistence job executed serially by the broker's dedicated
/// `settings-writer` thread so the `epoll` reactor never blocks on disk I/O
/// and all `StateKey::Settings` and overlay mutations run in strict FIFO order.
pub(super) enum WriterJob {
    SettingsPush {
        conn: ConnId,
        req_id: u64,
        fields: Vec<(String, Val)>,
        seed: bool,
        durable: bool,
    },
    SettingsTransaction {
        conn: ConnId,
        req_id: u64,
        ops: Vec<DecodedOp>,
        durable: bool,
    },
    ApplyOverlay {
        conn: ConnId,
        req_id: u64,
        name: String,
    },
    ClearOverlay {
        conn: ConnId,
        req_id: u64,
        name: String,
    },
}

impl WriterJob {
    fn target_conn(&self) -> Option<ConnId> {
        let conn = match self {
            Self::SettingsPush { conn, .. }
            | Self::SettingsTransaction { conn, .. }
            | Self::ApplyOverlay { conn, .. }
            | Self::ClearOverlay { conn, .. } => *conn,
        };
        (conn != 0).then_some(conn)
    }
}

struct WriterQueueState {
    jobs: VecDeque<WriterJob>,
    in_flight_conn: Option<ConnId>,
    shutdown: bool,
}

pub(super) struct WriterQueue {
    state: Mutex<WriterQueueState>,
    cv: Condvar,
}

impl WriterQueue {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(WriterQueueState {
                jobs: VecDeque::new(),
                in_flight_conn: None,
                shutdown: false,
            }),
            cv: Condvar::new(),
        })
    }

    pub(super) fn push_job(&self, job: WriterJob) {
        let mut g = self.state.lock();
        g.jobs.push_back(job);
        self.cv.notify_one();
    }

    pub(super) fn has_pending_for(&self, conn: ConnId) -> bool {
        let g = self.state.lock();
        g.in_flight_conn == Some(conn) || g.jobs.iter().any(|j| j.target_conn() == Some(conn))
    }

    pub(super) fn shutdown(&self) {
        let mut g = self.state.lock();
        g.shutdown = true;
        self.cv.notify_all();
    }
}

pub(super) fn spawn_settings_writer(
    inner: Arc<Mutex<Inner>>,
    settings_writer: Arc<Mutex<()>>,
    settings_file: PathBuf,
    queue: Arc<WriterQueue>,
) -> Option<thread::JoinHandle<()>> {
    match thread::Builder::new()
        .name("settings-writer".into())
        .spawn(move || writer_thread_loop(inner, settings_writer, settings_file, queue))
    {
        Ok(handle) => Some(handle),
        Err(e) => {
            log::error!("scootie-broker: failed to spawn settings-writer thread: {e}");
            None
        }
    }
}

fn writer_thread_loop(
    inner: Arc<Mutex<Inner>>,
    settings_writer: Arc<Mutex<()>>,
    settings_file: PathBuf,
    queue: Arc<WriterQueue>,
) {
    let overlay_path = overlay_state_path_for(&settings_file);
    loop {
        let job = {
            let mut g = queue.state.lock();
            loop {
                if let Some(job) = g.jobs.pop_front() {
                    g.in_flight_conn = job.target_conn();
                    break Some(job);
                }
                if g.shutdown {
                    break None;
                }
                queue.cv.wait(&mut g);
            }
        };

        let Some(job) = job else {
            return;
        };

        {
            let _io_guard = settings_writer.lock();
            execute_writer_job(job, &inner, &settings_file, &overlay_path);
        }

        let finished_conn = {
            let mut g = queue.state.lock();
            g.in_flight_conn.take()
        };
        if let Some(conn) = finished_conn {
            inner.lock().wake_conn(conn);
        }
    }
}

fn execute_writer_job(
    job: WriterJob,
    inner: &Mutex<Inner>,
    settings_file: &Path,
    overlay_path: &Path,
) {
    match job {
        WriterJob::SettingsPush {
            conn,
            req_id,
            mut fields,
            seed,
            durable,
        } => {
            if durable {
                let persist = {
                    let mut guard = inner.lock();
                    if !guard.settings_ready {
                        guard.send(conn, error_response_msg(req_id, "settings not ready"));
                        return;
                    }
                    let mut before = guard
                        .state
                        .get(&StateKey::Settings)
                        .cloned()
                        .unwrap_or_default();
                    apply_overlay_base_to_snapshot(&mut before, guard.overlay.as_ref());
                    let mut candidate_overlay = guard.overlay.clone();
                    let _ = intercept_settings_overlay(
                        &guard.schema,
                        &mut candidate_overlay,
                        &mut fields,
                        seed,
                    );
                    let mut candidate = guard
                        .state
                        .get(&StateKey::Settings)
                        .cloned()
                        .unwrap_or_default();
                    stage_settings(&mut candidate, &fields, seed);
                    apply_overlay_base_to_snapshot(&mut candidate, candidate_overlay.as_ref());
                    let needs_disk = guard.data_store_fault
                        || settings_disk_changed(&before, &candidate, &guard.schema)
                        || needs_initial_settings_persist(&candidate, &guard.schema, settings_file);
                    if needs_disk {
                        Some((candidate, candidate_overlay, guard.schema.clone(), fields))
                    } else {
                        guard.overlay = candidate_overlay;
                        guard.expire_now(StateKey::Settings);
                        let delta = apply_push(&mut guard, StateKey::Settings, fields, seed);
                        let reply = encode_push_response(req_id, seed, &delta);
                        guard.emit_state_delta(StateKey::Settings, &delta);
                        guard.send(conn, reply);
                        None
                    }
                };
                if let Some((candidate, candidate_overlay, schema, fields)) = persist {
                    let res = persist_settings(candidate, &schema, settings_file);
                    let mut guard = inner.lock();
                    update_data_store_fault(&mut guard, &res);
                    match res {
                        Err(e) => {
                            guard.send(conn, error_response_msg(req_id, &e.to_string()));
                        }
                        Ok(()) => {
                            guard.overlay = candidate_overlay;
                            guard.expire_now(StateKey::Settings);
                            let delta = apply_push(&mut guard, StateKey::Settings, fields, seed);
                            let reply = encode_push_response(req_id, seed, &delta);
                            guard.emit_state_delta(StateKey::Settings, &delta);
                            guard.send(conn, reply);
                        }
                    }
                }
            } else {
                let persist = {
                    let mut guard = inner.lock();
                    if !guard.settings_ready {
                        guard.send(conn, error_response_msg(req_id, "settings not ready"));
                        return;
                    }
                    let mut candidate_overlay = guard.overlay.clone();
                    let overlay_base_changed = intercept_settings_overlay(
                        &guard.schema,
                        &mut candidate_overlay,
                        &mut fields,
                        seed,
                    );
                    guard.overlay = candidate_overlay;
                    guard.expire_now(StateKey::Settings);
                    let delta = apply_push(&mut guard, StateKey::Settings, fields, seed);
                    let reply = encode_push_response(req_id, seed, &delta);
                    guard.emit_state_delta(StateKey::Settings, &delta);
                    let persistent_changed = delta
                        .iter()
                        .any(|w| w.value_changed && !guard.schema.is_transient(&w.name));
                    if overlay_base_changed || persistent_changed {
                        let mut snapshot = guard
                            .state
                            .get(&StateKey::Settings)
                            .cloned()
                            .unwrap_or_default();
                        apply_overlay_base_to_snapshot(&mut snapshot, guard.overlay.as_ref());
                        Some((snapshot, guard.schema.clone(), reply))
                    } else {
                        guard.send(conn, reply);
                        None
                    }
                };
                if let Some((snapshot, schema, reply)) = persist {
                    let res = persist_settings(snapshot, &schema, settings_file);
                    let mut guard = inner.lock();
                    update_data_store_fault(&mut guard, &res);
                    guard.send(conn, reply);
                }
            }
        }
        WriterJob::SettingsTransaction {
            conn,
            req_id,
            mut ops,
            durable,
        } => {
            if durable {
                let persist = {
                    let mut guard = inner.lock();
                    if !guard.settings_ready {
                        guard.send(conn, error_response_msg(req_id, "settings not ready"));
                        return;
                    }
                    let mut before = guard
                        .state
                        .get(&StateKey::Settings)
                        .cloned()
                        .unwrap_or_default();
                    apply_overlay_base_to_snapshot(&mut before, guard.overlay.as_ref());
                    let mut candidate = guard
                        .state
                        .get(&StateKey::Settings)
                        .cloned()
                        .unwrap_or_default();
                    let mut candidate_overlay = guard.overlay.clone();
                    for op in &mut ops {
                        if let DecodedOp::StateWrite {
                            key: StateKey::Settings,
                            fields,
                            seed,
                        } = op
                        {
                            let _ = intercept_settings_overlay(
                                &guard.schema,
                                &mut candidate_overlay,
                                fields,
                                *seed,
                            );
                            stage_settings(&mut candidate, fields, *seed);
                        }
                    }
                    apply_overlay_base_to_snapshot(&mut candidate, candidate_overlay.as_ref());
                    let needs_disk = guard.data_store_fault
                        || settings_disk_changed(&before, &candidate, &guard.schema)
                        || needs_initial_settings_persist(&candidate, &guard.schema, settings_file);
                    if needs_disk {
                        Some((candidate, candidate_overlay, guard.schema.clone(), ops))
                    } else {
                        guard.overlay = candidate_overlay;
                        let _ = apply_decoded_ops(&mut guard, ops);
                        guard.send(conn, ok_response_msg(req_id));
                        None
                    }
                };
                if let Some((candidate, candidate_overlay, schema, ops)) = persist {
                    let res = persist_settings(candidate, &schema, settings_file);
                    let mut guard = inner.lock();
                    update_data_store_fault(&mut guard, &res);
                    match res {
                        Err(e) => {
                            guard.send(conn, error_response_msg(req_id, &e.to_string()));
                        }
                        Ok(()) => {
                            guard.overlay = candidate_overlay;
                            let _ = apply_decoded_ops(&mut guard, ops);
                            guard.send(conn, ok_response_msg(req_id));
                        }
                    }
                }
            } else {
                let persist = {
                    let mut guard = inner.lock();
                    if !guard.settings_ready {
                        guard.send(conn, error_response_msg(req_id, "settings not ready"));
                        return;
                    }
                    let mut candidate_overlay = guard.overlay.clone();
                    let mut overlay_base_changed = false;
                    for op in &mut ops {
                        if let DecodedOp::StateWrite {
                            key: StateKey::Settings,
                            fields,
                            seed,
                        } = op
                        {
                            overlay_base_changed |= intercept_settings_overlay(
                                &guard.schema,
                                &mut candidate_overlay,
                                fields,
                                *seed,
                            );
                        }
                    }
                    guard.overlay = candidate_overlay;
                    let settings_live_changed = apply_decoded_ops(&mut guard, ops);
                    let reply = ok_response_msg(req_id);
                    if settings_live_changed || overlay_base_changed {
                        let mut snapshot = guard
                            .state
                            .get(&StateKey::Settings)
                            .cloned()
                            .unwrap_or_default();
                        apply_overlay_base_to_snapshot(&mut snapshot, guard.overlay.as_ref());
                        Some((snapshot, guard.schema.clone(), reply))
                    } else {
                        guard.send(conn, reply);
                        None
                    }
                };
                if let Some((snapshot, schema, reply)) = persist {
                    let res = persist_settings(snapshot, &schema, settings_file);
                    let mut guard = inner.lock();
                    update_data_store_fault(&mut guard, &res);
                    guard.send(conn, reply);
                }
            }
        }
        WriterJob::ApplyOverlay { conn, req_id, name } => {
            {
                let guard = inner.lock();
                if guard.schema.overlay(&name).is_none() {
                    guard.send(
                        conn,
                        error_response_msg(
                            req_id,
                            &StoreError::UnknownOverlayCommand(format!("apply:{name}")).to_string(),
                        ),
                    );
                    return;
                }
                if guard.overlay.is_some() {
                    guard.send(conn, ok_response_msg(req_id));
                    return;
                }
            }
            let res = save_overlay_active(overlay_path, true);
            let mut guard = inner.lock();
            update_data_store_fault(&mut guard, &res);
            match res {
                Err(e) => {
                    log::warn!("scootie-broker: persist service overlay flag: {e}");
                    guard.send(conn, error_response_msg(req_id, &e.to_string()));
                }
                Ok(()) => match apply_overlay_in_memory(&name, &mut guard) {
                    Ok(()) => guard.send(conn, ok_response_msg(req_id)),
                    Err(e) => guard.send(conn, error_response_msg(req_id, &e.to_string())),
                },
            }
        }
        WriterJob::ClearOverlay { conn, req_id, name } => {
            let (writes, candidate, schema) = {
                let guard = inner.lock();
                if guard.schema.overlay(&name).is_none() {
                    guard.send(
                        conn,
                        error_response_msg(
                            req_id,
                            &StoreError::UnknownOverlayCommand(format!("clear:{name}")).to_string(),
                        ),
                    );
                    return;
                }
                let Some(base) = guard.overlay.as_ref() else {
                    guard.send(conn, ok_response_msg(req_id));
                    return;
                };
                let writes = build_clear_overlay_writes(&guard.schema.defaults(), base);
                let mut candidate = guard
                    .state
                    .get(&StateKey::Settings)
                    .cloned()
                    .unwrap_or_default();
                stage_settings(&mut candidate, &writes, false);
                (writes, candidate, guard.schema.clone())
            };
            let res = match persist_settings(candidate, &schema, settings_file) {
                Ok(()) => match save_overlay_active(overlay_path, false) {
                    Ok(()) => Ok(()),
                    Err(e) => {
                        log::warn!("scootie-broker: persist service overlay flag: {e}");
                        Err(e)
                    }
                },
                Err(e) => Err(e),
            };
            let mut guard = inner.lock();
            update_data_store_fault(&mut guard, &res);
            match res {
                Err(e) => {
                    guard.send(conn, error_response_msg(req_id, &e.to_string()));
                }
                Ok(()) => {
                    guard.overlay = None;
                    log::info!("service overlay disabled; restoring user settings");
                    let delta = apply_push(&mut guard, StateKey::Settings, writes, false);
                    guard.emit_state_delta(StateKey::Settings, &delta);
                    guard.send(conn, ok_response_msg(req_id));
                }
            }
        }
    }
}

fn build_clear_overlay_writes(
    defaults: &BTreeMap<String, String>,
    base: &OverlayBase,
) -> Vec<(String, Val)> {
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
    writes.push((base.status_key.clone(), Val::Text("false".to_string())));
    writes
}

fn apply_overlay_base_to_snapshot(candidate: &mut Hash, overlay: Option<&OverlayBase>) {
    // Active overlays are temporary; periodic checkpoints and preferences must
    // not turn forced overlay values into permanent user settings.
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
}

fn update_data_store_fault(inner: &mut Inner, result: &Result<(), StoreError>) {
    match result {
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
}

impl Broker {
    /// Seed the global settings set from the settings file and schema defaults,
    /// then flip the state-ready flag. An absent file, empty file, or empty
    /// section seeds defaults only (factory reset). Any value that fails schema
    /// validation falls back to its default.
    pub fn seed_settings(&self) -> Result<u32, StoreError> {
        let _writer = self.settings_writer.lock();
        let mut inner = self.inner.lock();
        let over = match &self.settings_file {
            Some(path) => match settings::load_overrides(path, &inner.schema) {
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
            },
            None => BTreeMap::new(),
        };

        // Recovery of preferences never authorizes ownership enrollment. The
        // marker survives a missing/truncated settings file; quarantine stays
        // unhealthy until explicitly repaired, even if later writes save defaults.
        let stored_credentials = over
            .iter()
            .any(|(k, v)| inner.schema.is_credential(k) && !v.trim().is_empty());
        let recovery = match &self.settings_file {
            Some(path) => {
                let provisioned = path.with_extension("toml.provisioned");
                inner.data_store_fault
                    || path.with_extension("toml.bad").exists()
                    || (provisioned.exists() && !stored_credentials)
                    || !path.parent().is_some_and(|p| p.is_dir())
                    || (path.starts_with("/data") && !data_mounted_writable())
            }
            None => false,
        };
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
        let has_credentials = hash
            .iter()
            .any(|(k, v)| inner.schema.is_credential(k) && !v.to_string().trim().is_empty());
        inner.state.insert(StateKey::Settings, hash);
        inner.settings_ready = true;
        inner.seeded_fields = delta.len() as u32;
        inner.emit_state_delta(StateKey::Settings, &delta);

        // Persist newly provisioned credentials at boot (before opening the
        // socket) so the provisioned marker exists immediately.
        if let Some(path) = &self.settings_file {
            let provisioned = path.with_extension("toml.provisioned");
            if has_credentials && !provisioned.exists() {
                let mut candidate = inner
                    .state
                    .get(&StateKey::Settings)
                    .cloned()
                    .unwrap_or_default();
                apply_overlay_base_to_snapshot(&mut candidate, inner.overlay.as_ref());
                let schema = inner.schema.clone();
                let res =
                    MutexGuard::unlocked(&mut inner, || persist_settings(candidate, &schema, path));
                update_data_store_fault(&mut inner, &res);
            }
            // If the service-mode sidecar is active across a reboot, re-capture
            // the persisted user base values and force the overlay in memory.
            if load_overlay_active(&overlay_state_path_for(path)) {
                if let Err(e) = apply_overlay_in_memory("service", &mut inner) {
                    log::warn!("scootie-broker: service overlay re-apply failed: {e}");
                }
            }
        }
        Ok(inner.seeded_fields)
    }

    pub(super) fn enqueue_settings_push(
        &self,
        inner: &Inner,
        conn: ConnId,
        req_id: u64,
        fields: Vec<(String, Val)>,
        seed: bool,
        durable: bool,
    ) {
        if let Some(queue) = &self.writer_queue {
            queue.push_job(WriterJob::SettingsPush {
                conn,
                req_id,
                fields,
                seed,
                durable,
            });
        } else {
            inner.send(
                conn,
                error_response_msg(req_id, "settings writer unavailable"),
            );
        }
    }

    pub(super) fn enqueue_settings_transaction(
        &self,
        inner: &Inner,
        conn: ConnId,
        req_id: u64,
        ops: Vec<DecodedOp>,
        durable: bool,
    ) {
        if let Some(queue) = &self.writer_queue {
            queue.push_job(WriterJob::SettingsTransaction {
                conn,
                req_id,
                ops,
                durable,
            });
        } else {
            inner.send(
                conn,
                error_response_msg(req_id, "settings writer unavailable"),
            );
        }
    }

    /// Apply a named overlay: on file-backed brokers, enqueue on the serial
    /// settings-writer thread; on in-memory brokers, apply directly.
    pub(super) fn enqueue_apply_overlay(
        &self,
        name: &str,
        inner: &mut MutexGuard<'_, Inner>,
        conn: ConnId,
        req_id: u64,
    ) {
        if inner.schema.overlay(name).is_none() {
            inner.send(
                conn,
                error_response_msg(
                    req_id,
                    &StoreError::UnknownOverlayCommand(format!("apply:{name}")).to_string(),
                ),
            );
            return;
        }
        if self.settings_file.is_some() {
            if let Some(queue) = &self.writer_queue {
                queue.push_job(WriterJob::ApplyOverlay {
                    conn,
                    req_id,
                    name: name.to_string(),
                });
            } else {
                inner.send(
                    conn,
                    error_response_msg(req_id, "settings writer unavailable"),
                );
            }
            return;
        }
        match apply_overlay_in_memory(name, inner) {
            Ok(()) => inner.send(conn, ok_response_msg(req_id)),
            Err(e) => inner.send(conn, error_response_msg(req_id, &e.to_string())),
        }
    }

    /// Clear a named overlay: on file-backed brokers, enqueue on the serial
    /// settings-writer thread; on in-memory brokers, restore directly.
    pub(super) fn enqueue_clear_overlay(
        &self,
        name: &str,
        inner: &mut MutexGuard<'_, Inner>,
        conn: ConnId,
        req_id: u64,
    ) {
        if inner.schema.overlay(name).is_none() {
            inner.send(
                conn,
                error_response_msg(
                    req_id,
                    &StoreError::UnknownOverlayCommand(format!("clear:{name}")).to_string(),
                ),
            );
            return;
        }
        if self.settings_file.is_some() {
            if let Some(queue) = &self.writer_queue {
                queue.push_job(WriterJob::ClearOverlay {
                    conn,
                    req_id,
                    name: name.to_string(),
                });
            } else {
                inner.send(
                    conn,
                    error_response_msg(req_id, "settings writer unavailable"),
                );
            }
            return;
        }
        let Some(base) = inner.overlay.take() else {
            inner.send(conn, ok_response_msg(req_id));
            return;
        };
        log::info!("service overlay disabled; restoring user settings");
        let writes = build_clear_overlay_writes(&inner.schema.defaults(), &base);
        let delta = apply_push(inner, StateKey::Settings, writes, false);
        inner.emit_state_delta(StateKey::Settings, &delta);
        inner.send(conn, ok_response_msg(req_id));
    }

    #[cfg(test)]
    pub(super) fn apply_overlay_locked(
        &self,
        inner: &mut MutexGuard<'_, Inner>,
    ) -> Result<(), StoreError> {
        if inner.schema.overlay("service").is_none() {
            return Err(StoreError::UnknownOverlayCommand("apply:service".into()));
        }
        if let Some(queue) = &self.writer_queue {
            queue.push_job(WriterJob::ApplyOverlay {
                conn: 0,
                req_id: 0,
                name: "service".into(),
            });
            return Ok(());
        }
        apply_overlay_in_memory("service", inner)
    }
}

fn apply_overlay_in_memory(
    name: &str,
    inner: &mut MutexGuard<'_, Inner>,
) -> Result<(), StoreError> {
    let Some(def) = inner.schema.overlay(name).cloned() else {
        return Err(StoreError::UnknownOverlayCommand(format!("apply:{name}")));
    };
    if inner.overlay.is_some() {
        return Ok(());
    }
    let current = inner
        .state
        .get(&StateKey::Settings)
        .cloned()
        .unwrap_or_default();
    let mut base = BTreeMap::new();
    let mut writes: Vec<(String, Val)> = Vec::with_capacity(def.fields.len() + 1);
    for (key, forced) in &def.fields {
        base.insert(key.clone(), current.get(key).map(|v| v.to_string()));
        writes.push((key.clone(), Val::Text(forced.clone())));
    }
    writes.push((def.status_key.clone(), Val::Text("true".to_string())));
    log::info!("service overlay enabled");
    inner.overlay = Some(OverlayBase {
        name: def.name,
        status_key: def.status_key,
        values: base,
    });
    let delta = apply_push(inner, StateKey::Settings, writes, false);
    inner.emit_state_delta(StateKey::Settings, &delta);
    Ok(())
}

/// Sidecar state file (`service-mode.json`), located beside the settings TOML.
fn overlay_state_path_for(settings_file: &Path) -> PathBuf {
    settings_file
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("service-mode.json")
}

/// Intercept writes to overlaid settings keys while an overlay is active.
///
/// Updates `candidate_overlay` with any modified base values and rewrites live
/// op values to the forced overlay value so live state stays forced while the
/// captured base (persisted to TOML and restored on `clear:<name>`) stays up
/// to date. For `seed == true` (`SeedIfAbsent`), absent/empty checks run
/// against the captured base value rather than the forced live value.
///
/// Returns `true` when at least one captured base value changed.
pub(super) fn intercept_settings_overlay(
    schema: &Schema,
    candidate_overlay: &mut Option<OverlayBase>,
    fields: &mut [(String, Val)],
    seed: bool,
) -> bool {
    let Some(overlay) = candidate_overlay.as_mut() else {
        return false;
    };
    let Some(def) = schema.overlay(&overlay.name) else {
        return false;
    };
    let mut base_changed = false;
    for (name, val) in fields.iter_mut() {
        let Some(forced) = def.value(name) else {
            continue;
        };
        let slot = overlay.values.entry(name.clone()).or_insert(None);
        let new_base = Some(val.to_string());
        if seed {
            let existing = slot.as_ref().map(|s| Val::Text(s.clone()));
            if is_absent_or_empty(existing.as_ref()) && *slot != new_base {
                *slot = new_base;
                if !schema.is_transient(name) {
                    base_changed = true;
                }
            }
        } else if *slot != new_base {
            *slot = new_base;
            if !schema.is_transient(name) {
                base_changed = true;
            }
        }
        *val = Val::Text(forced.to_string());
    }
    base_changed
}

fn settings_disk_changed(
    before: &BTreeMap<String, Val>,
    after: &BTreeMap<String, Val>,
    schema: &Schema,
) -> bool {
    for (k, v) in before {
        if !schema.is_transient(k) && after.get(k) != Some(v) {
            return true;
        }
    }
    for (k, v) in after {
        if !schema.is_transient(k) && before.get(k) != Some(v) {
            return true;
        }
    }
    false
}

fn needs_initial_settings_persist(
    snapshot: &BTreeMap<String, Val>,
    schema: &Schema,
    settings_file: &Path,
) -> bool {
    if !settings_file.exists() {
        return true;
    }
    let has_credentials = snapshot
        .iter()
        .any(|(k, v)| schema.is_credential(k) && !v.to_string().trim().is_empty());
    has_credentials && !settings_file.with_extension("toml.provisioned").exists()
}

/// Load the service-mode overlay sidecar; missing or malformed means inactive.
pub(super) fn load_overlay_active(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    if let Some(idx) = text.find("\"active\"") {
        let rest = text[idx + "\"active\"".len()..].trim_start();
        if let Some(after_colon) = rest.strip_prefix(':') {
            return after_colon.trim_start().starts_with("true");
        }
    }
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(val) = trimmed.strip_prefix("active=") {
            return val.trim() == "true";
        }
    }
    false
}

/// Atomically persist the service-mode overlay sidecar (separate from settings TOML).
pub(super) fn save_overlay_active(path: &Path, active: bool) -> Result<(), StoreError> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| StoreError::Io {
            op: "creating",
            path: dir.display().to_string(),
            detail: e.to_string(),
        })?;
    }
    let body = if active {
        "{\"active\":true}\n"
    } else {
        "{\"active\":false}\n"
    };
    let tmp = path.with_extension("json.tmp");
    let mut file = std::fs::File::create(&tmp).map_err(|e| StoreError::Io {
        op: "creating",
        path: tmp.display().to_string(),
        detail: e.to_string(),
    })?;
    file.write_all(body.as_bytes())
        .map_err(|e| StoreError::Io {
            op: "writing",
            path: tmp.display().to_string(),
            detail: e.to_string(),
        })?;
    file.sync_all().map_err(|e| StoreError::Io {
        op: "syncing",
        path: tmp.display().to_string(),
        detail: e.to_string(),
    })?;
    std::fs::rename(&tmp, path).map_err(|e| StoreError::Io {
        op: "renaming",
        path: path.display().to_string(),
        detail: e.to_string(),
    })?;
    if let Some(dir) = path.parent() {
        let sync_dir = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        };
        std::fs::File::open(sync_dir)
            .and_then(|d| d.sync_all())
            .map_err(|e| StoreError::Io {
                op: "syncing",
                path: sync_dir.display().to_string(),
                detail: e.to_string(),
            })?;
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

fn persist_settings(hash: Hash, schema: &Schema, path: &Path) -> Result<(), StoreError> {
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
        .any(|(k, v)| schema.is_credential(k) && !v.trim().is_empty())
    {
        let marker = path.with_extension("toml.provisioned");
        if !marker.exists() {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| StoreError::Io {
                    op: "creating",
                    path: parent.display().to_string(),
                    detail: e.to_string(),
                })?;
            }
            let f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&marker)
                .map_err(|e| StoreError::Io {
                    op: "creating",
                    path: marker.display().to_string(),
                    detail: e.to_string(),
                })?;
            f.sync_all().map_err(|e| StoreError::Io {
                op: "syncing",
                path: marker.display().to_string(),
                detail: e.to_string(),
            })?;
            if let Some(parent) = path.parent() {
                std::fs::File::open(parent)
                    .and_then(|f| f.sync_all())
                    .map_err(|e| StoreError::Io {
                        op: "syncing",
                        path: parent.display().to_string(),
                        detail: e.to_string(),
                    })?;
            }
        }
    }
    settings::save(&map, schema, path)?;
    Ok(())
}
