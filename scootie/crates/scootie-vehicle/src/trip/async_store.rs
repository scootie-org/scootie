//! One coalescing persistence worker. No broker exchange or fsync runs on
//! the vehicle loop. Distance checkpoints may lose at most 30 seconds on an
//! abrupt power loss; ride end and reset commands request an immediate save.
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use super::counter::{BusStore, CounterState, Store, TripError};

#[derive(Default)]
struct Pending {
    initial: Option<Option<CounterState>>,
    state: Option<CounterState>,
    urgent: bool,
    stop: bool,
    writing: bool,
    persisted_commands: BTreeSet<String>,
}

type Shared = Arc<(Mutex<Pending>, Condvar)>;

pub struct AsyncStore {
    shared: Shared,
    last_active: bool,
    last_generation: i64,
    last_commands: usize,
}

impl AsyncStore {
    pub fn new(socket: PathBuf) -> Self {
        Self::with_store(Box::new(BusStore::new(socket)))
    }

    fn with_store(store: Box<dyn Store + Send>) -> Self {
        let shared = Arc::new((Mutex::new(Pending::default()), Condvar::new()));
        let worker = Arc::clone(&shared);
        if let Err(err) = std::thread::Builder::new()
            .name("trip-store".into())
            .spawn(move || run(store, worker))
        {
            log::error!("failed to spawn trip persistence worker: {err}");
        }
        Self {
            shared,
            last_active: false,
            last_generation: -1,
            last_commands: 0,
        }
    }

    pub fn loaded(&self) -> bool {
        self.shared.0.lock().initial.is_some()
    }
}

impl Store for AsyncStore {
    fn load(&mut self) -> Result<Option<CounterState>, TripError> {
        self.shared
            .0
            .lock()
            .initial
            .take()
            .ok_or(TripError::StillLoading)
    }

    fn save(&mut self, state: &CounterState) -> Result<(), TripError> {
        let urgent = (self.last_active && !state.active)
            || self.last_generation != state.generation
            || self.last_commands != state.commands.len();
        self.last_active = state.active;
        self.last_generation = state.generation;
        self.last_commands = state.commands.len();
        let (lock, wake) = &*self.shared;
        let mut pending = lock.lock();
        pending.state = Some(state.clone()); // One replaceable slot, never an unbounded queue.
        pending.urgent |= urgent;
        wake.notify_one();
        Ok(())
    }

    fn command_durable(&self, id: &str) -> bool {
        self.shared.0.lock().persisted_commands.contains(id)
    }

    fn flush(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let (lock, wake) = &*self.shared;
        let mut pending = lock.lock();
        pending.urgent = true;
        wake.notify_one();
        while pending.state.is_some() || pending.writing {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            wake.wait_for(&mut pending, remaining);
        }
        true
    }
}

impl Drop for AsyncStore {
    fn drop(&mut self) {
        let mut pending = self.shared.0.lock();
        pending.stop = true;
        pending.urgent = true;
        self.shared.1.notify_one();
        // Never join a potentially blocked broker worker on the control loop.
    }
}

fn run(mut store: Box<dyn Store + Send>, shared: Shared) {
    let (lock, wake) = &*shared;
    // A missing/restarting broker must not delay hardware readiness or let
    // an empty counter overwrite a durable one. Retry hydration before writes.
    let mut reported = false;
    loop {
        if lock.lock().stop {
            return;
        }
        match store.load() {
            Ok(initial) => {
                let mut pending = lock.lock();
                pending.persisted_commands = initial
                    .as_ref()
                    .map(|s| s.commands.keys().cloned().collect())
                    .unwrap_or_default();
                pending.initial = Some(initial);
                wake.notify_all();
                break;
            }
            Err(e) => {
                if !reported {
                    log::warn!("trip checkpoint load failed; retrying: {e}");
                    reported = true;
                }
                let mut pending = lock.lock();
                if pending.stop {
                    return;
                }
                wake.wait_for(&mut pending, Duration::from_secs(1));
            }
        }
    }
    let mut next = Instant::now();
    loop {
        let mut pending = lock.lock();
        while !pending.stop
            && (pending.state.is_none() || (!pending.urgent && Instant::now() < next))
        {
            if pending.state.is_none() {
                wake.wait(&mut pending);
            } else {
                wake.wait_for(&mut pending, next.saturating_duration_since(Instant::now()));
            }
        }
        let Some(state) = pending.state.take() else {
            if pending.stop {
                return;
            }
            continue;
        };
        pending.writing = true;
        pending.urgent = false;
        drop(pending);
        let result = store.save(&state);
        let mut pending = lock.lock();
        pending.writing = false;
        match result {
            Ok(()) => {
                pending.persisted_commands = state.commands.keys().cloned().collect();
                next = Instant::now() + Duration::from_secs(30);
            }
            Err(e) => {
                log::error!("trip checkpoint failed: {e}");
                if pending.state.is_none() {
                    pending.state = Some(state);
                }
                next = Instant::now() + Duration::from_secs(1);
            }
        }
        wake.notify_all();
        if pending.stop {
            return;
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/trip/async_store.rs"]
mod tests;
