//! Deterministic virtual clock for the scenario harness.
//!
//! Wall-clock and timers are the main nondeterminism in the corpus (1 s park
//! debounce, 5 s imminent, 15 s hold, 30 s/60 s windows, the 5-day timer, the
//! 2-min nRF check-in). In-process scenarios hold a [`Clock`] and declare when
//! time advances without sleeping; subprocess integration scenarios (`lnk`,
//! `bus_bridge`) still use short real-time polls for OS process startup/exit.
//!
//! [`Clock`] itself is purely virtual: it never reads wall time, and
//! [`Clock::advance`] moves it instantly and exactly.

use std::sync::{Arc, Mutex};

/// Monotonic milliseconds. Advanced only by [`Clock::advance`]; never reads
/// wall time.
#[derive(Clone)]
pub struct Clock(Arc<Mutex<u64>>);

impl Clock {
    pub fn virtual_clock() -> Clock {
        Clock(Arc::new(Mutex::new(0)))
    }

    pub fn now_ms(&self) -> u64 {
        *self.0.lock().expect("clock")
    }

    /// Advance by `ms`, instantly and exactly. Never sleeps.
    pub fn advance(&self, ms: u64) {
        *self.0.lock().expect("clock") += ms;
    }
}
