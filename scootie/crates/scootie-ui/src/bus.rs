//! The state keys and queues the dashboard touches. Callers pass the shipped
//! `scootie-bus` client directly — there is one implementation, so no trait.
//!
//! ## State keys
//!
//! `dashboard` — the UI's own hash (`ready`; `serial-number` on hardware).
//!
//! `vehicle` — the hub hash the cluster and the hop-on inputs read.
//!
//! `engine-ecu` — speed, power, odometer.
//!
//! `battery:0` — charge, voltage, low-soc.
//!
//! `battery:1` — the second main pack on a dual-battery scooter.
//!
//! `cb-battery` — the 12 V control-board battery (`charge`, `present`).
//!
//! `aux-battery` — the 12 V auxiliary pack (`charge`, `voltage`).
//!
//! `scooter` — the vehicle-service hash holding the ambient `temperature`.
//!
//! `navigation` — road name and posted `speed-limit` for the HUD row.
//!
//! `gps` — the fix the map camera and the marker's accuracy circle use.
//!
//! `trip` — duration, average speed and distance for the bottom stats bar.
//!
//! `settings` — the broker's settings capability.

/// The hop-on command queue (`scooter:hop-on`): `engage`, `engage-learning`,
/// `release`, drained by `scootie-vehicle`.
pub const Q_HOP_ON: &str = "scooter:hop-on";
