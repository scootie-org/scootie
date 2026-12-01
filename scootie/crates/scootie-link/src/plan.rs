//! The board-to-board link address plan.
//!
//! Pure data, no I/O: the two boards differ only in which end of the USB
//! ethernet and PPP link they are on, so the role is the single input and every
//! address the link uses is derived from it.

/// Which board this process is on (`SCOOTIE_ROLE` in `/etc/scootie/netcfg`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Mdb,
    Dbc,
}

impl Role {
    pub fn parse(s: &str) -> Option<Role> {
        match s {
            "mdb" => Some(Role::Mdb),
            "dbc" => Some(Role::Dbc),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Role::Mdb => "mdb",
            Role::Dbc => "dbc",
        }
    }
}

/// The board's role, as the supervisor bakes it into `/etc/scootie/netcfg`
/// (`SCOOTIE_ROLE=dbc`). One source of truth for which board this is: the s6
/// service directories do not repeat it.
pub fn role_from_config(paths: &crate::tools::Paths) -> Option<Role> {
    let text = std::fs::read_to_string(paths.root("/etc/scootie/netcfg")).ok()?;
    let value = text
        .lines()
        .filter_map(|l| l.trim().split_once('='))
        .find(|(k, _)| k.trim() == "SCOOTIE_ROLE")
        .map(|(_, v)| v.trim().trim_matches('"').to_string())?;
    Role::parse(&value)
}

/// Every address the link uses on one board.
pub struct Plan {
    pub role: Role,
    /// The stable service address, kept on `lo` while `usb0` is absent
    /// (`ip addr replace <addr>/32 dev lo`). The MDB's `192.168.7.1` on `lo`
    /// makes the peer's configured gateway resolvable before the link
    /// is up; the DBC's `192.168.7.2` is the address the MDB pushes to.
    pub service_addr: &'static str,
    /// `usb0` address with prefix.
    pub usb_addr: &'static str,
    /// The mirrored second subnet on `usb0`.
    pub usb_second: &'static str,
    /// The peer's address on the second subnet — the route monitor's target.
    pub usb_peer_second: &'static str,
    /// The peer's stable service address.
    pub service_peer: &'static str,
    /// The DBC's default gateway (the MDB's service address); `None` on the MDB.
    pub gateway: Option<&'static str>,
}

impl Plan {
    pub fn for_role(role: Role) -> Plan {
        match role {
            Role::Mdb => Plan {
                role,
                service_addr: "192.168.7.1",
                usb_addr: "192.168.7.1/24",
                usb_second: "192.168.9.1/24",
                usb_peer_second: "192.168.9.2",
                service_peer: "192.168.7.2",
                gateway: None,
            },
            Role::Dbc => Plan {
                role,
                service_addr: "192.168.7.2",
                usb_addr: "192.168.7.2/24",
                usb_second: "192.168.9.2/24",
                usb_peer_second: "192.168.9.1",
                service_peer: "192.168.7.1",
                gateway: Some("192.168.7.1"),
            },
        }
    }

    /// The route monitor's route: reach the peer's service address over the
    /// second subnet on `usb0` at metric 50 (preferred over the PPP fallback).
    pub fn monitor_route(&self) -> Vec<String> {
        vec![
            format!("{}/32", self.service_peer),
            "via".into(),
            self.usb_peer_second.into(),
            "dev".into(),
            "usb0".into(),
            "metric".into(),
            "50".into(),
        ]
    }

    /// The PPP `ip-up`/`ip-down` backup route (metric 200). The DBC
    /// additionally takes a default route over PPP: it is the board that
    /// reaches the MDB's services by default and loses them when the USB link
    /// is down.
    pub fn ppp_backup_routes(&self, iface: &str, peer: &str) -> Vec<Vec<String>> {
        let mut routes = vec![vec![
            format!("{}/32", self.service_peer),
            "via".into(),
            peer.to_string(),
            "dev".into(),
            iface.to_string(),
            "metric".into(),
            "200".into(),
        ]];
        if self.role == Role::Dbc {
            routes.push(vec![
                "default".into(),
                "via".into(),
                peer.to_string(),
                "dev".into(),
                iface.to_string(),
                "metric".into(),
                "200".into(),
            ]);
        }
        routes
    }

    /// Map the PPP link's local address back to this board's plan. The hook
    /// receives only PPP environment variables, so the role is recovered from
    /// the local PPP address.
    pub fn from_ppp_local(local: &str) -> Option<Plan> {
        match local {
            "192.168.8.1" => Some(Plan::for_role(Role::Mdb)),
            "192.168.8.2" => Some(Plan::for_role(Role::Dbc)),
            _ => None,
        }
    }
}

/// Complete, authoritative policy loaded atomically with iptables-restore.
/// Reapplying replaces the tables rather than accumulating duplicate rules.
/// Trusted ingress is a physical/internal interface, never a local destination
/// address: cellular traffic to the board's service address remains filtered.
pub fn mdb_firewall(ipv6: bool, wan_iface: &str) -> Result<String, &'static str> {
    if wan_iface.is_empty()
        || wan_iface.len() > 15
        || !wan_iface
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.:-".contains(&c))
    {
        return Err("invalid WAN interface");
    }
    let mut rules = if ipv6 { FIREWALL_V6 } else { FIREWALL_V4 }.to_string();
    if !ipv6 {
        rules.push_str("*nat\n:PREROUTING ACCEPT [0:0]\n:INPUT ACCEPT [0:0]\n:OUTPUT ACCEPT [0:0]\n:POSTROUTING ACCEPT [0:0]\n");
        // Preserve both wired naming conventions alongside the cellular netdev.
        // Cellular is wwan0; end0 may remain on older/predictably named images.
        for iface in ["eth0", "end0", wan_iface]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
        {
            rules.push_str(&format!("-A POSTROUTING -o {iface} -j MASQUERADE\n"));
        }
        rules.push_str("COMMIT\n");
    }
    Ok(rules)
}

const FIREWALL_V4: &str = r#"*filter
:INPUT DROP [0:0]
:FORWARD DROP [0:0]
:OUTPUT ACCEPT [0:0]
-A INPUT -i lo -j ACCEPT
-A INPUT -m conntrack --ctstate INVALID -j DROP
-A INPUT -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
# Trust ingress links, not the destination address of a local socket.
-A INPUT -i usb0 -j ACCEPT
-A INPUT -i ppp0 -j ACCEPT
-A INPUT -i wg+ -j ACCEPT
-A INPUT -p udp --sport 67 --dport 68 -j ACCEPT
-A INPUT -p icmp --icmp-type destination-unreachable -j ACCEPT
-A INPUT -p icmp --icmp-type time-exceeded -j ACCEPT
-A INPUT -p icmp --icmp-type parameter-problem -j ACCEPT
-A INPUT -p icmp --icmp-type echo-request -j ACCEPT
-A FORWARD -m conntrack --ctstate INVALID -j DROP
-A FORWARD -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
-A FORWARD -i usb0 -j ACCEPT
-A FORWARD -i ppp0 -j ACCEPT
-A FORWARD -i wg+ -j ACCEPT
COMMIT
"#;
const FIREWALL_V6: &str = r#"*filter
:INPUT DROP [0:0]
:FORWARD DROP [0:0]
:OUTPUT ACCEPT [0:0]
-A INPUT -i lo -j ACCEPT
-A INPUT -m conntrack --ctstate INVALID -j DROP
-A INPUT -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
-A INPUT -i usb0 -j ACCEPT
-A INPUT -i ppp0 -j ACCEPT
-A INPUT -i wg+ -j ACCEPT
-A INPUT -p udp --sport 547 --dport 546 -j ACCEPT
# ICMPv6 errors, echo, multicast discovery and neighbour/router discovery.
-A INPUT -p ipv6-icmp --icmpv6-type 1 -j ACCEPT
-A INPUT -p ipv6-icmp --icmpv6-type 2 -j ACCEPT
-A INPUT -p ipv6-icmp --icmpv6-type 3 -j ACCEPT
-A INPUT -p ipv6-icmp --icmpv6-type 4 -j ACCEPT
-A INPUT -p ipv6-icmp --icmpv6-type 128 -j ACCEPT
-A INPUT -s fe80::/10 -p ipv6-icmp --icmpv6-type 130 -j ACCEPT
-A INPUT -s fe80::/10 -p ipv6-icmp --icmpv6-type 131 -j ACCEPT
-A INPUT -s fe80::/10 -p ipv6-icmp --icmpv6-type 132 -j ACCEPT
-A INPUT -s fe80::/10 -p ipv6-icmp --icmpv6-type 134 -j ACCEPT
-A INPUT -p ipv6-icmp --icmpv6-type 135 -j ACCEPT
-A INPUT -p ipv6-icmp --icmpv6-type 136 -j ACCEPT
-A INPUT -s fe80::/10 -p ipv6-icmp --icmpv6-type 143 -j ACCEPT
-A FORWARD -m conntrack --ctstate INVALID -j DROP
-A FORWARD -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
-A FORWARD -i usb0 -j ACCEPT
-A FORWARD -i ppp0 -j ACCEPT
-A FORWARD -i wg+ -j ACCEPT
COMMIT
"#;

#[cfg(test)]
#[path = "../tests/unit/plan.rs"]
mod tests;
