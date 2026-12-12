//! DNS over the link. The DBC uses `1.1.1.1` and `1.0.0.1`; on a read-only
//! rootfs the resolver lives on the volatile side, so the image ships
//! `/etc/resolv.conf` as a symlink to `/run/resolv.conf` on **both** boards —
//! the DBC's link step and the MDB's modem write that one file — and the link
//! step writes it through its own sysroot.
//!
//! Everything here goes through the real binary against a temp sysroot: the
//! stub `ip` is the hardware and records its argv, so the file content, the
//! idempotence and the four-call event path are all observable end to end.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const RESOLV_CONF: &str = "nameserver 1.1.1.1\nnameserver 1.0.0.1\n";

/// The udev interface event path: link up, both addresses, default route.
const IFACE_CALLS: [&str; 4] = [
    "link set usb0 up",
    "addr replace 192.168.7.2/24 dev usb0",
    "addr replace 192.168.9.2/24 dev usb0",
    "route replace default via 192.168.7.1 dev usb0",
];

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("scootie-link-dns-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn stub(dir: &Path, name: &str, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A temp sysroot with `usb0` present (the DBC boot path's precondition) and
/// stub tools whose `ip` logs one line per argv.
fn fixture(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let root = dir.join("sysroot");
    std::fs::create_dir_all(root.join("sys/class/net/usb0")).unwrap();
    let tools = dir.join("tools");
    let log = dir.join("ip.log");
    stub(
        &tools,
        "ip",
        &format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n", log.display()),
    );
    // The MDB step also reaches for these; stubbing them keeps the test off the
    // host's firewall and DHCP. The two `*-restore` tools read a ruleset on
    // stdin, so they are stubbed as well.
    for name in [
        "iptables",
        "ip6tables",
        "iptables-restore",
        "ip6tables-restore",
    ] {
        stub(&tools, name, "#!/bin/sh\nexit 0\n");
    }
    stub(&tools, "udhcpd", "#!/bin/sh\nexit 0\n");
    stub(&tools, "wg", "#!/bin/sh\nexit 0\n");
    (root, tools, log)
}

fn run(root: &Path, tools: &Path, subcommand: &str, role: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_scootie-link"))
        .args([
            subcommand,
            "--role",
            role,
            "--sysroot",
            root.to_str().unwrap(),
            "--tools",
            tools.to_str().unwrap(),
        ])
        .output()
        .unwrap_or_else(|e| panic!("run scootie-link {subcommand}: {e}"))
}

fn resolv_conf(root: &Path) -> PathBuf {
    root.join("run/resolv.conf")
}

fn log_lines(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn the_dbc_boot_step_writes_the_default_resolvers() {
    let dir = temp_dir("boot");
    let (root, tools, _log) = fixture(&dir);

    let out = run(&root, &tools, "netcfg", "dbc");
    assert!(out.status.success(), "netcfg failed: {out:?}");

    let content = std::fs::read_to_string(resolv_conf(&root)).expect("run/resolv.conf");
    assert_eq!(content, RESOLV_CONF, "expected DNS lines and order");
}

#[test]
fn the_udev_path_writes_the_same_file_and_keeps_the_four_ip_calls() {
    let dir = temp_dir("iface");
    let (root, tools, log) = fixture(&dir);

    let out = run(&root, &tools, "netcfg-iface", "dbc");
    assert!(
        out.status.success() && out.stderr.is_empty(),
        "netcfg-iface failed: {out:?}"
    );

    let content = std::fs::read_to_string(resolv_conf(&root)).expect("run/resolv.conf");
    assert_eq!(content, RESOLV_CONF);
    assert_eq!(
        log_lines(&log),
        IFACE_CALLS,
        "the DNS write adds no process call"
    );
}

#[test]
fn a_second_apply_does_not_rewrite_the_file() {
    let dir = temp_dir("idempotent");
    let (root, tools, _log) = fixture(&dir);

    let first = run(&root, &tools, "netcfg", "dbc");
    assert!(first.status.success(), "first netcfg failed: {first:?}");
    let path = resolv_conf(&root);
    let before = std::fs::metadata(&path).unwrap().modified().unwrap();

    std::thread::sleep(std::time::Duration::from_millis(20));
    let second = run(&root, &tools, "netcfg", "dbc");
    assert!(second.status.success(), "second netcfg failed: {second:?}");

    assert_eq!(std::fs::read_to_string(&path).unwrap(), RESOLV_CONF);
    let after = std::fs::metadata(&path).unwrap().modified().unwrap();
    assert_eq!(
        before, after,
        "identical bytes must be skipped, not rewritten"
    );
}

#[test]
fn the_mdb_writes_no_resolv_conf() {
    let dir = temp_dir("mdb");
    let (root, tools, _log) = fixture(&dir);

    // `--usb0-gate vehicle` keeps the gate decision out of this test.
    let out = Command::new(env!("CARGO_BIN_EXE_scootie-link"))
        .args([
            "netcfg",
            "--role",
            "mdb",
            "--usb0-gate",
            "vehicle",
            "--sysroot",
            root.to_str().unwrap(),
            "--tools",
            tools.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "MDB netcfg failed: {out:?}");

    assert!(
        !resolv_conf(&root).exists(),
        "the MDB's resolver is modem-owned; netcfg must not write one"
    );
}

/// The recipe text: the symlink is installed unconditionally and packaged in
/// the base package. The resolver convention is identical on both boards — the
/// DBC's link step writes `/run/resolv.conf`, the MDB's modem writes the same
/// file — so it is not inside a `*-dbc*` machine gate.
#[test]
fn the_recipe_symlinks_resolv_conf_on_both_boards() {
    let mut root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    root.pop(); // crates
    root.pop(); // scootie
    root.pop(); // repo root
    let recipe_path = root.join("meta-scootie/recipes-core/scootie-link/scootie-link.bb");
    let text = std::fs::read_to_string(&recipe_path)
        .unwrap_or_else(|e| panic!("reading {}: {e}", recipe_path.display()));
    let lines: Vec<&str> = text.lines().collect();

    let link = lines
        .iter()
        .position(|l| l.contains("ln -sf /run/resolv.conf ${D}${sysconfdir}/resolv.conf"))
        .expect("the /etc/resolv.conf → /run/resolv.conf symlink is installed");

    // Unconditional: no `case` block may be open above the install. Walk the
    // recipe's case/esac nesting rather than looking for a nearby branch.
    let mut depth = 0usize;
    for l in &lines[..link] {
        let t = l.trim_start();
        if t.starts_with("case ") {
            depth += 1;
        } else if t == "esac" && depth > 0 {
            depth -= 1;
        }
    }
    assert_eq!(
        depth,
        0,
        "the symlink install must be unconditional, not inside a machine case:\n{}",
        lines[link.saturating_sub(6)..=link].join("\n")
    );

    // Base-package ownership, and no machine-scoped append left over from the
    // old DBC-only convention.
    fn files_value(lines: &[&str], start: usize) -> String {
        let mut out = String::new();
        for l in &lines[start..] {
            out.push_str(l);
            out.push('\n');
            if l.trim_end().ends_with('"') {
                break;
            }
        }
        out
    }
    let base = lines
        .iter()
        .position(|l| l.starts_with("FILES:${PN} ="))
        .expect("the unconditional FILES exists");
    assert!(
        files_value(&lines, base).contains("${sysconfdir}/resolv.conf"),
        "the resolver symlink belongs to the base package:\n{}",
        files_value(&lines, base)
    );
    for l in &lines {
        if l.starts_with("FILES:${PN}:append:") {
            assert!(
                !l.contains("resolv.conf"),
                "the resolver symlink is unconditional, not machine-scoped: {l}"
            );
        }
    }
}

#[test]
fn production_default_installs_cellular_nat_and_keeps_wired_uplinks() {
    let dir = temp_dir("cellular-nat");
    let (root, tools, _) = fixture(&dir);
    let rules = dir.join("ipv4.rules");
    stub(
        &tools,
        "iptables-restore",
        &format!("#!/bin/sh\ncat > '{}'\n", rules.display()),
    );
    let out = run(&root, &tools, "netcfg", "mdb");
    assert!(out.status.success(), "{out:?}");
    let policy = std::fs::read_to_string(rules).unwrap();
    for iface in ["wwan0", "eth0", "end0"] {
        assert_eq!(
            policy
                .matches(&format!("-A POSTROUTING -o {iface} -j MASQUERADE"))
                .count(),
            1
        );
    }
    assert!(policy.contains(":INPUT DROP"));
    assert!(policy.contains(":FORWARD DROP"));
    assert!(!policy.contains("-A INPUT -i wwan0 -j ACCEPT"));
}

#[test]
fn logging_flags_control_diagnostics_without_becoming_link_arguments() {
    for (flag, level, expected) in [("--log-level", "warn", true), ("-l", "off", false)] {
        let out = Command::new(env!("CARGO_BIN_EXE_scootie-link"))
            .args([flag, level, "netcfg-iface", "--role", "mdb"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert_eq!(stderr.contains("WARN"), expected, "{stderr}");
    }
}
