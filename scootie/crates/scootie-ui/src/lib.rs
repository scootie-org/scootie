//! `scootie-ui` — the Rust/Slint dashboard.
//!
//! Built as a direct bus client with Slint components under `ui/` and a focused
//! settings surface (see [`settings`]).
//!
//! What this crate is:
//!
//! * [`service::Service`] — the effectful shell: publishes `dashboard.ready`,
//!   paints the cluster as the first frame, blacks the display out on
//!   `vehicle.state = shutting-down` or SIGTERM, and drives the hop-on combo.
//!   Supervised directly by s6, with `scootie-drm-holder` keeping the DRM node
//!   open across handover.
//! * [`viewmodel::Cluster`] — the pure bus-state → display-fields mapping.
//! * [`hopon::HopOn`] — the pure hop-on combo state machine with pipe-delimited
//!   token grammar, idle-timeout, full-sequence match, and injected clock.
//! * [`settings`] — the dashboard settings surface (`dashboard.*` keys).
//!
//! The Slint views under `ui/` are compiled by `build.rs`; they cannot be
//! measured off-hardware (no GPU here), so the observable assertions live in
//! the view-model, the state machine and the bus/device interactions — see
//! `tests/unit.rs` and `crates/scootie-harness/src/scenarios/bot.rs`.

pub mod address_search;
pub mod backdrop;
pub mod backlight;
pub mod design_arc;
pub mod bus;
pub mod consts;
pub mod device;
pub mod geocoder;
pub mod hopon;
pub mod input;
#[cfg(feature = "map")]
pub mod mapstate;
pub mod menu;
pub mod notification;
pub mod routing;
pub mod service;
pub mod settings;
// The desktop simulator's pure state driver. Host-only: the device build must
// not carry it (or `sim_route`'s embedded route/GeoJSON fixtures). `test` keeps
// its unit tests in the host `cargo test` build, which does not enable `desktop`.
#[cfg(any(feature = "desktop", test))]
pub mod sim;
#[cfg(feature = "desktop")]
pub mod sim_bus;
pub mod viewmodel;

mod applet;
pub use applet::applet_main;

pub use address_search::{AddressAction, AddressListItem, AddressSearch, AddressView};
pub use bus::Q_HOP_ON;
pub use device::{Display, DisplayError};
pub use hopon::{Action, HopOn, HopOnMode, HopOnResult, Inputs, Token};
pub use input::{Detector, Event, Gesture};
pub use menu::{Ctx, Item, Menu, Selected, Target, Verb};
pub use service::{Notice, Phase, Screen, Service, ShortcutItem};
pub use notification::Severity;
pub use viewmodel::{Blinker, Cluster};
