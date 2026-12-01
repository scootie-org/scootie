//! The peer backend: the DBC fetching its image from the MDB.
//!
//! Precedence-wise it is last and it is *gated*, not merely preferred:
//!
//! * only the DBC uses it — the MDB is the server, never a peer client;
//! * only over the board-to-board link address `192.168.7.1` (the MDB's own
//!   address; `192.168.7.2` is the DBC itself, so dialling that would be a
//!   self-connection), and any other address is refused — nothing else on the
//!   vehicle may be asked for image bytes;
//! * only while an MDB-driven DBC update is active (`vehicle.dbc-updating`),
//!   so the MDB's link-facing range listener exists for this install and the
//!   endpoint is not reachable outside that window.
//!
//! The transport is the same HTTP range protocol the CDN backend speaks, so
//! the source type is [`crate::range::backends::cdn::CdnSource`] opened with [`crate::swupdate::SourceKind::Peer`]; only the
//! url and the gate are different.

use crate::config::Component;

/// The MDB's address on the `g_ether` link: DHCP server/gateway. The DBC dials
/// this; it is the only peer address.
pub const MDB_LINK_HOST: &str = "192.168.7.1";
/// The DBC's address on the same link: the one peer the MDB's range listener
/// accepts.
pub const DBC_LINK_HOST: &str = "192.168.7.2";

/// The MDB's range endpoint, from the DBC's point of view.
pub fn peer_url() -> String {
    format!("http://{MDB_LINK_HOST}:{}/current.zck", crate::range::PORT)
}

/// Why the peer backend may not be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The address is not the MDB's link address (the DBC's own `.2` is a
    /// self-dial, everything else is not a board).
    NotMdbLinkHost(String),
    /// The MDB is the server; it never pulls from a peer.
    NotDbc,
    /// No MDB-driven DBC update is active.
    NoActiveDbcUpdate,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::NotMdbLinkHost(host) => {
                write!(
                    f,
                    "peer backend refused for host {host}: not the MDB link address {MDB_LINK_HOST}"
                )
            }
            Refusal::NotDbc => write!(f, "peer backend refused: this board is the MDB"),
            Refusal::NoActiveDbcUpdate => {
                write!(f, "peer backend refused: no active DBC update")
            }
        }
    }
}

impl std::error::Error for Refusal {}

/// The gate. `host` is the link address the caller would dial; the returned url
/// is only produced when every condition holds.
pub fn allowed(
    component: Component,
    host: &str,
    active_dbc_update: bool,
) -> Result<String, Refusal> {
    if component != Component::Dbc {
        return Err(Refusal::NotDbc);
    }
    // Accept the address with or without the `root@` ssh prefix the link uses,
    // but never a name or any other address.
    let bare = host.trim().trim_start_matches("root@");
    let bare = bare
        .strip_prefix("http://")
        .or_else(|| bare.strip_prefix("https://"))
        .unwrap_or(bare);
    let bare = bare.split(':').next().unwrap_or(bare).trim_end_matches('/');
    if bare != MDB_LINK_HOST {
        return Err(Refusal::NotMdbLinkHost(host.to_string()));
    }
    if !active_dbc_update {
        return Err(Refusal::NoActiveDbcUpdate);
    }
    Ok(peer_url())
}
