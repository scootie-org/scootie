use super::*;

/// A per-call temp dir: the pid alone is not unique once tests in this
/// binary (or a parallel run) allocate more than one, and a shared path
/// makes helpers race on create/remove (the `Text file busy` class).
fn unique_dir(stem: &str) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("{stem}-{}-{n}", std::process::id()))
}

#[test]
fn link_addressing_matches_expected_plan() {
    let mdb = Plan::for_role(Role::Mdb);
    assert_eq!(mdb.usb_addr, "192.168.7.1/24");
    assert_eq!(mdb.usb_second, "192.168.9.1/24");
    assert_eq!(mdb.service_addr, "192.168.7.1");

    let dbc = Plan::for_role(Role::Dbc);
    assert_eq!(dbc.usb_addr, "192.168.7.2/24");
    assert_eq!(dbc.usb_second, "192.168.9.2/24");
    assert_eq!(dbc.gateway, Some("192.168.7.1"));
}

#[test]
fn each_board_points_at_the_other() {
    let mdb = Plan::for_role(Role::Mdb);
    let dbc = Plan::for_role(Role::Dbc);
    assert_eq!(mdb.service_peer, dbc.service_addr);
    assert_eq!(dbc.service_peer, mdb.service_addr);
    assert_eq!(mdb.usb_peer_second, "192.168.9.2");
    assert_eq!(dbc.usb_peer_second, "192.168.9.1");
}

#[test]
fn the_role_comes_from_the_supervisors_board_file() {
    let dir = unique_dir("scootie-link-role");
    std::fs::create_dir_all(dir.join("etc/scootie")).unwrap();
    std::fs::write(
        dir.join("etc/scootie/netcfg"),
        "# board role\nSCOOTIE_ROLE=dbc\n",
    )
    .unwrap();
    let paths = crate::tools::Paths::new(None, dir.clone());
    assert_eq!(role_from_config(&paths), Some(Role::Dbc));
    std::fs::write(dir.join("etc/scootie/netcfg"), "SCOOTIE_ROLE=nonsense\n").unwrap();
    assert_eq!(role_from_config(&paths), None);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn ppp_local_identifies_the_board() {
    assert_eq!(Plan::from_ppp_local("192.168.8.1").unwrap().role, Role::Mdb);
    assert_eq!(Plan::from_ppp_local("192.168.8.2").unwrap().role, Role::Dbc);
    assert!(Plan::from_ppp_local("10.0.0.1").is_none());
}

#[test]
fn monitor_route_targets_the_peer_over_the_second_subnet() {
    let mdb = Plan::for_role(Role::Mdb);
    assert_eq!(
        mdb.monitor_route(),
        [
            "192.168.7.2/32",
            "via",
            "192.168.9.2",
            "dev",
            "usb0",
            "metric",
            "50"
        ]
    );
}

#[test]
fn only_the_dbc_takes_a_default_route_over_ppp() {
    let mdb = Plan::for_role(Role::Mdb);
    assert_eq!(mdb.ppp_backup_routes("ppp0", "192.168.8.2").len(), 1);
    let dbc = Plan::for_role(Role::Dbc);
    let routes = dbc.ppp_backup_routes("ppp0", "192.168.8.1");
    assert_eq!(routes.len(), 2);
    assert_eq!(routes[1][0], "default");
    assert_eq!(routes[0][0], "192.168.7.1/32");
}

#[test]
fn both_families_default_drop_and_only_trusted_ingress_can_reach_services() {
    for ipv6 in [false, true] {
        let rules = mdb_firewall(ipv6, "wwan0").unwrap();
        assert!(rules.contains(":INPUT DROP"));
        assert!(rules.contains(":FORWARD DROP"));
        for iface in ["lo", "usb0", "ppp0", "wg+"] {
            assert!(rules.contains(&format!("-A INPUT -i {iface} -j ACCEPT")));
        }
        assert!(!rules.contains("-i wwan0 -j ACCEPT"));
        assert!(rules.contains("--ctstate ESTABLISHED,RELATED"));
        assert!(!rules.contains("--dport 22"));
        assert!(!rules.contains("6379"));
    }
    let v4 = mdb_firewall(false, "eth0").unwrap();
    assert_eq!(v4.matches("-A POSTROUTING -o eth0").count(), 1);
    assert!(mdb_firewall(false, "wwan0\n-A INPUT -j ACCEPT").is_err());
    let v6 = mdb_firewall(true, "wwan0").unwrap();
    assert!(v6.contains("--icmpv6-type 2"), "IPv6 PMTU must work");
    assert!(
        v6.contains("--icmpv6-type 135"),
        "neighbour discovery must work"
    );
}
