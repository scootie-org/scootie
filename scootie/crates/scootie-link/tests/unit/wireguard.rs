use super::*;

fn names(xs: &[&str]) -> Vec<String> {
    xs.iter().map(|s| s.to_string()).collect()
}

#[test]
fn every_config_is_brought_up_at_boot() {
    // Boot: the kernel holds no WireGuard interface yet.
    assert_eq!(
        plan(&names(&["home", "office"]), &[]),
        vec![Action::Up("home".into()), Action::Up("office".into())]
    );
}

#[test]
fn a_config_whose_interface_is_up_is_reapplied() {
    assert_eq!(
        plan(&names(&["office"]), &names(&["office"])),
        vec![Action::Refresh("office".into())]
    );
}

#[test]
fn an_interface_whose_config_is_gone_is_removed() {
    assert_eq!(
        plan(&names(&["office"]), &names(&["home", "office"])),
        vec![
            Action::Refresh("office".into()),
            Action::Delete("home".into())
        ]
    );
}

#[test]
fn nothing_present_and_nothing_up_is_no_work() {
    assert!(plan(&[], &[]).is_empty());
}

#[test]
fn nothing_up_is_never_removed() {
    // An absent `wg` reads as "nothing is up": no interface may be removed.
    assert_eq!(
        plan(&names(&["office"]), &[]),
        vec![Action::Up("office".into())]
    );
}

#[test]
fn config_names_reads_conf_stems_sorted_and_ignores_the_rest() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("scootie-wg-test-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("office.conf"), "[Interface]\n").unwrap();
    std::fs::write(dir.join("home.conf"), "[Interface]\n").unwrap();
    std::fs::write(dir.join("notes.txt"), "not a config").unwrap();
    std::fs::write(dir.join(".conf"), "empty stem").unwrap();
    assert_eq!(config_names(&dir), names(&["home", "office"]));
    assert_eq!(config_names(&dir.join("absent")), Vec::<String>::new());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn parse_config_mtu_reads_interface_section_only() {
    assert_eq!(parse_config_mtu("[Interface]\nPrivateKey = x\n"), None);
    assert_eq!(
        parse_config_mtu("[Interface]\nMTU = 1420\n[Peer]\nMTU = 1280\n"),
        Some(1420)
    );
    assert_eq!(
        parse_config_mtu("[interface]\n  mtu = 1280 # cellular\n"),
        Some(1280)
    );
    assert_eq!(
        parse_config_mtu("[Peer]\nMTU = 1280\n[Interface]\nPrivateKey = x\n"),
        None
    );
}

#[test]
fn apply_clamps_wireguard_mtu_to_max_without_raising_smaller_values() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "scootie-wg-mtu-test-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    let sysroot = root.join("sysroot");
    let tools_dir = root.join("tools");
    let wg_dir = sysroot.join("data/wireguard");
    std::fs::create_dir_all(&wg_dir).unwrap();
    std::fs::create_dir_all(&tools_dir).unwrap();

    // Four configs covering all clamp paths:
    // - `auto`: no MTU in config, sysfs reports 1420 -> clamped to 1300
    // - `high`: MTU = 1420 in config, no sysfs -> clamped to 1300
    // - `low`: MTU = 1280 in config, no sysfs -> untouched
    // - `smallsys`: no MTU in config, sysfs reports 1240 -> untouched (never raised)
    std::fs::write(wg_dir.join("auto.conf"), "[Interface]\nPrivateKey = a\n").unwrap();
    std::fs::write(wg_dir.join("high.conf"), "[Interface]\nMTU = 1420\n").unwrap();
    std::fs::write(wg_dir.join("low.conf"), "[Interface]\nMTU = 1280\n").unwrap();
    std::fs::write(
        wg_dir.join("smallsys.conf"),
        "[Interface]\nPrivateKey = s\n",
    )
    .unwrap();

    std::fs::create_dir_all(sysroot.join("sys/class/net/auto")).unwrap();
    std::fs::write(sysroot.join("sys/class/net/auto/mtu"), "1420\n").unwrap();
    std::fs::create_dir_all(sysroot.join("sys/class/net/smallsys")).unwrap();
    std::fs::write(sysroot.join("sys/class/net/smallsys/mtu"), "1240\n").unwrap();

    let log_file = root.join("tools.log");
    let install = |name: &str, body: &str| {
        let p = tools_dir.join(name);
        std::fs::write(&p, body).unwrap();
        let mut perms = std::fs::metadata(&p).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&p, perms).unwrap();
    };
    let log_str = log_file.display().to_string();
    install("wg", "#!/bin/sh\nexit 0\n");
    install(
        "wg-quick",
        &format!("#!/bin/sh\nprintf 'wg-quick %s\\n' \"$*\" >> '{log_str}'\nexit 0\n"),
    );
    install(
        "ip",
        &format!("#!/bin/sh\nprintf 'ip %s\\n' \"$*\" >> '{log_str}'\nexit 0\n"),
    );

    let paths = Paths::new(Some(tools_dir.clone()), sysroot);
    let tools = Tools::new(Some(tools_dir));
    let summary = apply(&paths, &tools);
    assert_eq!(summary.up, 4);

    let log = std::fs::read_to_string(&log_file).unwrap();
    assert!(
        log.contains("ip link set dev auto mtu 1300"),
        "expected auto (sysfs 1420) to clamp:\n{log}"
    );
    assert!(
        log.contains("ip link set dev high mtu 1300"),
        "expected high (MTU=1420) to clamp:\n{log}"
    );
    assert!(
        !log.contains("ip link set dev low"),
        "low (MTU=1280) must not be raised:\n{log}"
    );
    assert!(
        !log.contains("ip link set dev smallsys"),
        "smallsys (sysfs 1240) must not be raised:\n{log}"
    );
    let _ = std::fs::remove_dir_all(&root);
}
