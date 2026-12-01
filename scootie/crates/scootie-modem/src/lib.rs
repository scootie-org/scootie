//! `scootie-modem` — cellular modem, GPS, and SMS manager.
//!
//! ModemManager owns modem protocols, SIM handling and bearer establishment.
//! This service uses its persistent system D-Bus API and applies the reported
//! static IPv4 address, route, MTU and DNS directly. Vendor GPS commands also
//! go through ModemManager; gpsd alone consumes the NMEA port.
//!
//! Runs as an explicit, virtual-clock-driven state machine backed by bus state
//! (`internet`, `modem`, `gps`, `clock`, `sms`), bounded topics
//! (`sms:received`/`sms:sent`), the power-inhibitor set, and
//! `/data/settings.toml`-backed settings.
//!
//! ```text
//! let mut svc = Service::new(ServiceConfig::default());
//! svc.start(&mut bus, &mut dev)?;
//! svc.pump(&mut bus, &mut dev, &mut link, &mut probe);
//! svc.advance_to(now_ms, &mut bus, &mut dev, &mut link, &mut probe);
//! ```

pub mod apn;
pub mod bus;
pub mod connectivity;
pub mod datausage;
pub mod device;
pub mod gps;
pub mod health;
pub mod link;
pub mod power;
pub mod recovery;
pub mod runner;
pub mod service;
pub mod sim;
pub mod sms;

pub use service::{Service, ServiceConfig};

// ---------------------------------------------------------------------------
// Applet entry point
// ---------------------------------------------------------------------------
//
// `scootie-modem` — the shipped service entry point. All logic lives in
// [`runner`], so this is only process glue.

/// Run the `modem` applet. `args` is the full argv, `args[0]` being the applet
/// name; logging is already initialised by the caller.
pub fn applet_main(args: Vec<String>) -> i32 {
    if matches!(args.get(1).map(String::as_str), Some("-h" | "--help")) {
        println!(
            "usage: {} [--socket PATH] [--usage-path PATH] [--log-level LEVEL]",
            args[0]
        );
        return 0;
    }
    runner::main(&args)
}
