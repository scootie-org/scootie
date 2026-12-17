//! Device-side map store and range update engine for `.scootiemap` v3.
//!
//! The store keeps immutable slots under the active root, swaps the `current`
//! symlink atomically after full verification, retains `previous` for rollback,
//! and updates from any installed version to any target version by fetching
//! only differing bucket tables and missing content ranges.

pub mod ble;
pub mod cli;
pub mod error;
pub mod mbtiles;
pub mod range;
pub mod service;
pub mod slot;
pub mod store;

pub use error::{MapstoreError, Result};
pub use store::{
    ActiveStatus, InstallOutcome, RollbackOutcome, Store, UpdateProgress, UpdateStage, UpdateStats,
};

/// Run the `scootie-mapstore` applet. `args` is the full argv (`args[0]` is the
/// applet name); logging is initialized by the caller.
pub fn applet_main(args: Vec<String>) -> i32 {
    cli::run(args)
}
