//! `scootie-link` — the board-to-board link and its boot steps.
//!
//! One binary, several subcommands, covering getting the two boards onto the
//! USB/PPP link and onto the bus:
//!
//! | entry point | responsibility |
//! |---|---|
//! | [`netcfg`] | boot-time interface addressing, firewall, DHCP, CAN, WireGuard |
//! | [`wireguard`] | reconciling WireGuard interfaces from `/data/wireguard/*.conf` |
//! | [`link`] `manage` | supervising `pppd` and maintaining preferred USB routes |
//! | [`link`] `link-route` | PPP `ip-up`/`ip-down` backup route hook |
//! | [`put`] | pushing files to the peer board over SSH |
//! | [`version`] | publishing `/etc/os-release`, kernel, and OTP serial metadata |

pub mod link;
pub mod netcfg;
pub mod plan;
pub mod put;
pub mod tools;
pub mod version;
pub mod wireguard;

mod applet;
pub use applet::applet_main;
