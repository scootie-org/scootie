use super::*;
use std::path::{Path, PathBuf};

fn temp_root(tag: &str) -> PathBuf {
    let root =
        std::env::temp_dir().join(format!("scootie-link-netcfg-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn netcfg(root: &Path, link_owner: Option<bool>) -> Netcfg {
    Netcfg {
        role: Role::Mdb,
        paths: Paths::new(None, root.to_path_buf()),
        tools: Tools::new(None),
        wan_iface: "wwan0".to_string(),
        link_owner,
    }
}

fn install(root: &Path, rel: &str) {
    let p = root.join(rel.trim_start_matches('/'));
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, "#!/bin/sh\n").unwrap();
}

#[test]
fn auto_recognises_the_shipped_scootie_vehicle() {
    let root = temp_root("scootie-vehicle");
    install(&root, "/usr/bin/scootie-vehicle");
    let n = netcfg(&root, None);
    assert_eq!(n.detected_owner(), Some("/usr/bin/scootie-vehicle"));
    assert!(!n.owns_gate(), "scootie-vehicle owns the keycard gate");
}

#[test]
fn auto_ignores_legacy_vehicle_service_binary() {
    let root = temp_root("legacy-vehicle-service");
    install(&root, "/usr/bin/vehicle-service");
    let n = netcfg(&root, None);
    assert_eq!(n.detected_owner(), None);
    assert!(
        n.owns_gate(),
        "only scootie-vehicle owns the keycard gate; legacy vehicle-service is ignored"
    );
}

#[test]
fn auto_raises_the_link_when_no_vehicle_binary_exists() {
    let root = temp_root("no-vehicle");
    let n = netcfg(&root, None);
    assert_eq!(n.detected_owner(), None);
    assert!(n.owns_gate(), "the bootstrap image has no gate owner");
}

#[test]
fn explicit_overrides_still_win_over_detection() {
    let root = temp_root("overrides");
    install(&root, "/usr/bin/scootie-vehicle");
    assert!(!netcfg(&root, Some(true)).owns_gate());
    assert!(netcfg(&root, Some(false)).owns_gate());
}

/// Materialize the executable in a child process. Parallel tests may fork
/// while this parent writes the temporary source: rename preserves that
/// inode, so inherited writable descriptors can cause ETXTBSY even after
/// our own writer closes. `cp` opens the final inode only in its child;
/// waiting for it guarantees no parent/parallel test holds that writer.
fn stub_tool(tools: &Path, name: &str, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(tools).unwrap();
    let p = tools.join(name);
    let tmp = tools.join(format!(".{name}.tmp"));
    std::fs::write(&tmp, body).unwrap();
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(std::process::Command::new("cp")
        .arg(&tmp)
        .arg(&p)
        .status()
        .unwrap()
        .success());
    std::fs::remove_file(tmp).unwrap();
}

/// Run the MDB step against stub tools and count the `usb0` link-ups it
/// issued. `ip` writes its argv to a log; `iptables`/`wg` must not reach the
/// host, so both are stubbed too.
fn mdb_link_ups(root: &Path, link_owner: Option<bool>) -> usize {
    let tools = root.join("tools");
    let log = root.join("ip.log");
    stub_tool(
        &tools,
        "ip",
        &format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n", log.display()),
    );
    stub_tool(
        &tools,
        "iptables-restore",
        "#!/bin/sh\ncat >/dev/null\nexit 0\n",
    );
    stub_tool(
        &tools,
        "ip6tables-restore",
        "#!/bin/sh\ncat >/dev/null\nexit 0\n",
    );
    stub_tool(&tools, "wg", "#!/bin/sh\nexit 0\n");
    let udhcpd_log = root.join("udhcpd.log");
    stub_tool(
        &tools,
        "udhcpd",
        &format!("#!/bin/sh\necho spawned >> '{}'\n", udhcpd_log.display()),
    );

    let n = Netcfg {
        role: Role::Mdb,
        paths: Paths::new(Some(tools.clone()), root.to_path_buf()),
        tools: Tools::new(Some(tools)),
        wan_iface: "wwan0".to_string(),
        link_owner,
    };
    assert_eq!(n.run(), 0);
    assert!(
        !udhcpd_log.exists(),
        "netcfg must not spawn unsupervised udhcpd (supervised by scootie-udhcpd)"
    );
    assert!(
        root.join("var/volatile/misc/udhcpd.leases").exists(),
        "netcfg must still prepare the udhcpd leases file"
    );
    std::fs::read_to_string(&log)
        .unwrap_or_default()
        .lines()
        .filter(|l| *l == "link set usb0 up")
        .count()
}

#[test]
fn failed_ipv6_policy_prevents_forwarding_and_network_bringup() {
    let root = temp_root("firewall-fail");
    let tools = root.join("tools");
    let forward = root.join("proc/sys/net/ipv4/ip_forward");
    std::fs::create_dir_all(forward.parent().unwrap()).unwrap();
    std::fs::write(&forward, "1").unwrap();
    stub_tool(
        &tools,
        "iptables-restore",
        "#!/bin/sh\ncat >/dev/null\nexit 0\n",
    );
    stub_tool(
        &tools,
        "ip6tables-restore",
        "#!/bin/sh\ncat >/dev/null\nexit 1\n",
    );
    let log = root.join("ip.log");
    stub_tool(
        &tools,
        "ip",
        &format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n", log.display()),
    );
    let cfg = Netcfg {
        role: Role::Mdb,
        paths: Paths::new(Some(tools.clone()), root.clone()),
        tools: Tools::new(Some(tools)),
        wan_iface: "wwan0".into(),
        link_owner: Some(false),
    };
    assert_eq!(cfg.run(), 1);
    assert_eq!(std::fs::read_to_string(forward).unwrap(), "0");
    assert!(!std::fs::read_to_string(log)
        .unwrap()
        .contains("link set usb0 up"));
}

#[test]
fn a_gate_owner_on_the_image_leaves_the_link_down() {
    let root = temp_root("gate-owner-run");
    install(&root, "/usr/bin/scootie-vehicle");
    assert_eq!(
        mdb_link_ups(&root, None),
        0,
        "scootie-vehicle owns the gate"
    );
}

#[test]
fn the_bootstrap_image_raises_the_link_exactly_once() {
    let root = temp_root("no-owner-run");
    assert_eq!(mdb_link_ups(&root, None), 1, "nothing owns the gate");
}

#[test]
fn an_explicit_netcfg_gate_raises_the_link_once_even_with_an_owner() {
    let root = temp_root("explicit-netcfg-run");
    install(&root, "/usr/bin/scootie-vehicle");
    assert_eq!(mdb_link_ups(&root, Some(false)), 1);
}

#[test]
fn an_explicit_vehicle_gate_leaves_the_link_down_without_an_owner() {
    let root = temp_root("explicit-vehicle-run");
    assert_eq!(mdb_link_ups(&root, Some(true)), 0);
}

/// The MDB udev path issues only the plan's two addresses. No link-up,
/// no route, no DHCP/firewall/WireGuard — the interface has just
/// reappeared and only its addresses were lost.
#[test]
fn reapply_mdb_issues_exactly_the_two_plan_addresses() {
    let root = temp_root("reapply");
    let tools = root.join("tools");
    let log = root.join("ip.log");
    stub_tool(
        &tools,
        "ip",
        &format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n", log.display()),
    );

    reapply_mdb(&Tools::new(Some(tools)));

    let calls: Vec<String> = std::fs::read_to_string(&log)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        calls,
        vec![
            "addr replace 192.168.7.1/24 dev usb0".to_string(),
            "addr replace 192.168.9.1/24 dev usb0".to_string(),
        ]
    );
}
