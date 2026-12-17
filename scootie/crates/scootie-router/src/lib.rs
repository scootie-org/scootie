//! Offline scooter router implementing the `/route` and `/locate` HTTP subset
//! used by the firmware.

pub mod cli;
pub mod costing;
pub mod engine;
pub mod geo;
pub mod graph;
pub mod narrative;
pub mod search;
mod search_bidir;
pub mod server;
pub mod shortcuts;

pub use engine::{ApiError, Engine};

/// Run the `scootie-router` applet. `args` is the full argv (`args[0]` is the
/// applet name); logging is initialized by the caller.
pub fn applet_main(args: Vec<String>) -> i32 {
    cli::run(args)
}
