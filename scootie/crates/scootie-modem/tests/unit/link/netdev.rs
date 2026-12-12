use super::*;
use std::collections::VecDeque;
use std::path::PathBuf;

const UP: &str = "2: wwan0: <BROADCAST,MULTICAST,UP,LOWER_UP> mtu 1500 qdisc fq_codel state UP mode DEFAULT group default qlen 1000\\    link/ether 02:00:00:00:00:00 brd ff:ff:ff:ff:ff:ff\n";
const DOWN: &str = "2: wwan0: <BROADCAST,MULTICAST> mtu 1500 qdisc fq_codel state DOWN mode DEFAULT group default qlen 1000\\    link/ether 02:00:00:00:00:00 brd ff:ff:ff:ff:ff:ff\n";
const UNKNOWN: &str = "7: wwan0: <BROADCAST,MULTICAST,UP,LOWER_UP> mtu 1500 qdisc fq_codel state UNKNOWN mode DEFAULT group default qlen 1000\\    link/ether 02:00:00:00:00:00 brd ff:ff:ff:ff:ff:ff\n";

/// The declared process seam: records argv, replays a script.
#[derive(Default)]
struct Recorder {
    calls: Vec<Vec<String>>,
    script: VecDeque<Result<CommandOutput, ModemError>>,
}

impl Recorder {
    fn with(script: Vec<Result<CommandOutput, ModemError>>) -> Recorder {
        Recorder {
            calls: Vec::new(),
            script: script.into(),
        }
    }

    fn ok_stdout(stdout: &str) -> Recorder {
        Recorder::with(vec![Ok(CommandOutput::ok(stdout))])
    }

    fn calls(&self) -> Vec<Vec<String>> {
        self.calls.clone()
    }
}

impl Runner for Recorder {
    fn run(&mut self, argv: &[&str]) -> Result<CommandOutput, ModemError> {
        self.calls
            .push(argv.iter().map(|s| s.to_string()).collect());
        self.script
            .pop_front()
            .unwrap_or_else(|| Ok(CommandOutput::ok("")))
    }
}

fn argv(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| s.to_string()).collect()
}

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> TempRoot {
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "scootie-netdev-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        TempRoot(path)
    }

    fn at(&self, path: &str) -> PathBuf {
        self.0.join(path.strip_prefix('/').unwrap())
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Records the filesystem operations the resolv.conf handling performs.
struct RecordingFs {
    inner: RealFs,
    calls: Vec<String>,
}

impl RecordingFs {
    fn new(root: &TempRoot) -> RecordingFs {
        RecordingFs {
            inner: RealFs::new(&root.0),
            calls: Vec::new(),
        }
    }
}

impl Fs for RecordingFs {
    fn write(&mut self, path: &str, contents: &str) -> std::io::Result<()> {
        self.calls.push(format!("write {path}"));
        self.inner.write(path, contents)
    }
    fn rename(&mut self, from: &str, to: &str) -> std::io::Result<()> {
        self.calls.push(format!("rename {from} {to}"));
        self.inner.rename(from, to)
    }
    fn remove_file(&mut self, path: &str) -> std::io::Result<()> {
        self.calls.push(format!("remove {path}"));
        self.inner.remove_file(path)
    }
    fn symlink(&mut self, target: &str, link: &str) -> std::io::Result<()> {
        self.calls.push(format!("symlink {target} {link}"));
        self.inner.symlink(target, link)
    }
    fn link_target(&mut self, link: &str) -> std::io::Result<Option<PathBuf>> {
        self.inner.link_target(link)
    }
    fn is_regular_file(&mut self, path: &str) -> bool {
        self.inner.is_regular_file(path)
    }
}

fn session(addr: &str, prefix: u8, gateway: &str) -> DataSession {
    DataSession {
        addr: addr.to_string(),
        prefix,
        gateway: gateway.to_string(),
        dns: Vec::new(),
        ..DataSession::default()
    }
}

// --- is_up -----------------------------------------------------------

#[test]
fn netdev_is_up_requires_state_up_and_lower_up() {
    let root = TempRoot::new("r1");
    let mut up = Netdev::new(Recorder::ok_stdout(UP), RealFs::new(&root.0));
    assert!(up.is_up("wwan0"));
    let mut down = Netdev::new(Recorder::ok_stdout(DOWN), RealFs::new(&root.0));
    assert!(!down.is_up("wwan0"));
}

#[test]
fn netdev_is_up_accepts_unknown_operstate_with_admin_up_and_carrier() {
    let root = TempRoot::new("r3");
    let mut dev = Netdev::new(Recorder::ok_stdout(UNKNOWN), RealFs::new(&root.0));
    assert!(dev.is_up("wwan0"));
}

#[test]
fn netdev_is_up_rejects_lower_up_without_state_up() {
    let line = "2: wwan0: <BROADCAST,MULTICAST,LOWER_UP> mtu 1500 state DOWN mode DEFAULT\n";
    let root = TempRoot::new("r4");
    let mut dev = Netdev::new(Recorder::ok_stdout(line), RealFs::new(&root.0));
    assert!(!dev.is_up("wwan0"));
}

#[test]
fn netdev_is_up_is_false_when_ip_fails_or_cannot_spawn() {
    let root = TempRoot::new("r5");
    let mut failing = Netdev::new(
        Recorder::with(vec![Ok(CommandOutput::failed(1, "Cannot find device"))]),
        RealFs::new(&root.0),
    );
    assert!(!failing.is_up("wwan0"));

    let mut broken = Netdev::new(
        Recorder::with(vec![Err(ModemError::Unavailable)]),
        RealFs::new(&root.0),
    );
    assert!(!broken.is_up("wwan0"));
    assert_eq!(
        broken.runner.calls(),
        vec![argv(&["ip", "-o", "link", "show", "dev", "wwan0"])]
    );
}

#[test]
fn netdev_is_up_never_runs_a_command_for_an_empty_interface() {
    let root = TempRoot::new("r6");
    let mut dev = Netdev::new(Recorder::default(), RealFs::new(&root.0));
    assert!(!dev.is_up(""));
    assert!(dev.runner.calls().is_empty());
}

// --- bring_up_session ------------------------------------------------

#[test]
fn netdev_bring_up_session_runs_link_address_and_route() {
    let root = TempRoot::new("r8");
    let mut dev = Netdev::new(Recorder::default(), RealFs::new(&root.0));
    dev.bring_up_session("wwan0", &session("10.64.1.7", 30, "10.64.1.1"))
        .unwrap();
    assert_eq!(
        dev.runner.calls(),
        vec![
            argv(&["ip", "link", "set", "wwan0", "up"]),
            argv(&["ip", "-4", "addr", "flush", "dev", "wwan0"]),
            argv(&[
                "ip",
                "-4",
                "addr",
                "replace",
                "10.64.1.7/30",
                "dev",
                "wwan0"
            ]),
            argv(&[
                "ip",
                "route",
                "replace",
                "default",
                "via",
                "10.64.1.1",
                "dev",
                "wwan0",
                "onlink",
                "metric",
                "700"
            ]),
        ]
    );
}

#[test]
fn netdev_bring_up_session_without_gateway_uses_a_device_route() {
    let root = TempRoot::new("r9");
    let mut dev = Netdev::new(Recorder::default(), RealFs::new(&root.0));
    dev.bring_up_session("wwan0", &session("10.64.1.7", 32, ""))
        .unwrap();
    assert_eq!(
        dev.runner.calls(),
        vec![
            argv(&["ip", "link", "set", "wwan0", "up"]),
            argv(&["ip", "-4", "addr", "flush", "dev", "wwan0"]),
            argv(&[
                "ip",
                "-4",
                "addr",
                "replace",
                "10.64.1.7/32",
                "dev",
                "wwan0"
            ]),
            argv(&["ip", "route", "replace", "default", "dev", "wwan0", "metric", "700",]),
        ]
    );
}

#[test]
fn netdev_rejects_missing_address_or_nonstatic_method_before_mutation() {
    let root = TempRoot::new("missing-method");
    let mut dev = Netdev::new(Recorder::default(), RealFs::new(&root.0));
    assert!(dev
        .bring_up_session("wwan0", &session("", 0, "10.64.1.1"))
        .is_err());
    for method in [IpMethod::Dhcp, IpMethod::Unknown] {
        let mut config = session("10.64.1.7", 30, "10.64.1.1");
        config.method = method;
        assert!(dev.bring_up_session("wwan0", &config).is_err());
    }
    assert!(dev.runner.calls().is_empty());
}

#[test]
fn netdev_applies_reported_mtu_before_enabling_interface() {
    let root = TempRoot::new("bearer-mtu");
    let mut dev = Netdev::new(Recorder::default(), RealFs::new(&root.0));
    let mut config = session("10.64.1.7", 30, "10.64.1.1");
    config.mtu = Some(1428);
    config.iface = "wwan1".into();
    assert!(dev.bring_up_session("wwan0", &config).is_err());
    assert!(dev.runner.calls().is_empty());
    dev.bring_up_session("wwan1", &config).unwrap();
    assert_eq!(
        dev.runner.calls()[0],
        argv(&["ip", "link", "set", "dev", "wwan1", "mtu", "1428"])
    );
}

#[test]
fn netdev_bring_up_session_reports_a_failed_command_and_stops() {
    let root = TempRoot::new("r11");
    let mut dev = Netdev::new(
        Recorder::with(vec![
            Ok(CommandOutput::ok("")),
            Ok(CommandOutput::ok("")),
            Ok(CommandOutput::failed(2, "RTNETLINK answers: File exists")),
        ]),
        RealFs::new(&root.0),
    );
    let err = dev
        .bring_up_session("wwan0", &session("10.64.1.7", 30, "10.64.1.1"))
        .unwrap_err();
    match err {
        ModemError::Io(m) => {
            assert!(m.contains("ip -4 addr replace"), "{m}");
            assert!(m.contains("File exists"), "{m}");
        }
        other => panic!("expected Io, got {other:?}"),
    }
    assert_eq!(
        dev.runner.calls(),
        vec![
            argv(&["ip", "link", "set", "wwan0", "up"]),
            argv(&["ip", "-4", "addr", "flush", "dev", "wwan0"]),
            argv(&[
                "ip",
                "-4",
                "addr",
                "replace",
                "10.64.1.7/30",
                "dev",
                "wwan0"
            ]),
        ]
    );
}

#[test]
fn netdev_bring_up_session_rejects_an_invalid_prefix_before_acting() {
    let root = TempRoot::new("r12");
    let mut dev = Netdev::new(Recorder::default(), RealFs::new(&root.0));
    let err = dev
        .bring_up_session("wwan0", &session("10.64.1.7", 33, "10.64.1.1"))
        .unwrap_err();
    assert!(matches!(err, ModemError::Io(_)), "{err:?}");
    assert!(dev.runner.calls().is_empty());
}

// --- teardown --------------------------------------------------------

#[test]
fn netdev_teardown_removes_route_flushes_addr_and_drops_the_link() {
    let root = TempRoot::new("r14");
    let mut dev = Netdev::new(
        Recorder::with(vec![
            Ok(CommandOutput::ok(UP)),
            Ok(CommandOutput::ok("")),
            Ok(CommandOutput::failed(2, "Cannot assign requested address")),
            Ok(CommandOutput::ok("")),
        ]),
        RealFs::new(&root.0),
    );
    dev.teardown("wwan0").unwrap();
    assert_eq!(
        dev.runner.calls(),
        vec![
            argv(&["ip", "-o", "link", "show", "dev", "wwan0"]),
            argv(&["ip", "route", "del", "default", "dev", "wwan0"]),
            argv(&["ip", "-4", "addr", "flush", "dev", "wwan0"]),
            argv(&["ip", "link", "set", "wwan0", "down"]),
        ]
    );
}

#[test]
fn netdev_teardown_is_ok_when_the_link_is_already_down() {
    let root = TempRoot::new("r15");
    let mut dev = Netdev::new(
        Recorder::with(vec![
            Ok(CommandOutput::ok(DOWN)),
            Ok(CommandOutput::failed(2, "No such process")),
            Ok(CommandOutput::ok("")),
            Ok(CommandOutput::ok("")),
        ]),
        RealFs::new(&root.0),
    );
    assert!(dev.teardown("wwan0").is_ok());
    assert_eq!(dev.runner.calls().len(), 4);
}

#[test]
fn netdev_teardown_reports_an_absent_interface_without_mutating() {
    let root = TempRoot::new("r16");
    let mut dev = Netdev::new(
        Recorder::with(vec![Ok(CommandOutput::failed(
            1,
            "Device \"wwan0\" does not exist.",
        ))]),
        RealFs::new(&root.0),
    );
    let err = dev.teardown("wwan0").unwrap_err();
    match err {
        ModemError::Io(m) => assert!(m.contains("does not exist"), "{m}"),
        other => panic!("expected Io, got {other:?}"),
    }
    assert_eq!(
        dev.runner.calls(),
        vec![argv(&["ip", "-o", "link", "show", "dev", "wwan0"])]
    );
}

#[test]
fn netdev_teardown_rejects_an_empty_interface_without_running_anything() {
    let root = TempRoot::new("r17");
    let mut dev = Netdev::new(Recorder::default(), RealFs::new(&root.0));
    let err = dev.teardown("").unwrap_err();
    assert!(matches!(err, ModemError::Io(_)), "{err:?}");
    assert!(dev.runner.calls().is_empty());
}

#[test]
fn netdev_teardown_reports_a_failed_link_down() {
    let root = TempRoot::new("r18");
    let mut dev = Netdev::new(
        Recorder::with(vec![
            Ok(CommandOutput::ok(UP)),
            Ok(CommandOutput::ok("")),
            Ok(CommandOutput::ok("")),
            Ok(CommandOutput::failed(1, "Operation not permitted")),
        ]),
        RealFs::new(&root.0),
    );
    let err = dev.teardown("wwan0").unwrap_err();
    assert!(matches!(err, ModemError::Io(_)), "{err:?}");
}

#[test]
fn netdev_reports_a_failure_without_stderr() {
    let root = TempRoot::new("r19");
    let mut dev = Netdev::new(
        Recorder::with(vec![Ok(CommandOutput::failed(1, ""))]),
        RealFs::new(&root.0),
    );
    let err = dev
        .bring_up_session("wwan0", &session("10.64.1.7", 30, "10.64.1.1"))
        .unwrap_err();
    match err {
        ModemError::Io(m) => {
            assert!(m.contains("ip link set wwan0 up"), "{m}");
            assert!(m.contains("exit 1"), "{m}");
        }
        other => panic!("expected Io, got {other:?}"),
    }
}

// --- set_dns ---------------------------------------------------------

#[test]
fn netdev_resolv_conf_lives_in_run_and_etc_links_to_it() {
    // One convention on both boards: the image installs the symlink, so a
    // read-only root never needs a symlink() to succeed.
    assert_eq!(RESOLV_CONF, "/run/resolv.conf");
    assert_eq!(RESOLV_LINK, "/etc/resolv.conf");
}

fn dns_netdev(root: &TempRoot, runner: Recorder) -> Netdev<Recorder, RecordingFs> {
    Netdev::new(runner, RecordingFs::new(root))
}

#[test]
fn netdev_set_dns_writes_and_renames_then_links_resolv_conf() {
    let root = TempRoot::new("d1");
    let mut dev = dns_netdev(&root, Recorder::default());
    dev.set_dns("wwan0", &["10.64.1.2".to_string(), "10.64.1.3".to_string()])
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(root.at(RESOLV_CONF)).unwrap(),
        "nameserver 10.64.1.2\nnameserver 10.64.1.3\n"
    );
    assert!(!root.at(RESOLV_TMP).exists());
    assert_eq!(
        dev.fs.calls.clone(),
        vec![
            format!("write {RESOLV_TMP}"),
            format!("rename {RESOLV_TMP} {RESOLV_CONF}"),
            format!("symlink {RESOLV_CONF} {RESOLV_LINK}"),
        ]
    );
    assert_eq!(
        std::fs::read_link(root.at(RESOLV_LINK)).unwrap(),
        Path::new(RESOLV_CONF)
    );
}

#[test]
fn netdev_set_dns_replaces_a_stale_symlink() {
    let root = TempRoot::new("d2");
    std::fs::create_dir_all(root.at("/etc")).unwrap();
    std::os::unix::fs::symlink(
        "/run/systemd/resolve/stub-resolv.conf",
        root.at(RESOLV_LINK),
    )
    .unwrap();
    let mut dev = dns_netdev(&root, Recorder::default());
    dev.set_dns("wwan0", &["1.1.1.1".to_string()]).unwrap();
    assert_eq!(
        std::fs::read_link(root.at(RESOLV_LINK)).unwrap(),
        Path::new(RESOLV_CONF)
    );
    assert_eq!(
        dev.fs.calls.clone(),
        vec![
            format!("write {RESOLV_TMP}"),
            format!("rename {RESOLV_TMP} {RESOLV_CONF}"),
            format!("remove {RESOLV_LINK}"),
            format!("symlink {RESOLV_CONF} {RESOLV_LINK}"),
        ]
    );
}

#[test]
fn netdev_set_dns_keeps_a_matching_symlink() {
    let root = TempRoot::new("d3");
    std::fs::create_dir_all(root.at("/etc")).unwrap();
    std::os::unix::fs::symlink(RESOLV_CONF, root.at(RESOLV_LINK)).unwrap();
    let mut dev = dns_netdev(&root, Recorder::default());
    dev.set_dns("wwan0", &[]).unwrap();
    assert_eq!(
        dev.fs.calls.clone(),
        vec![
            format!("write {RESOLV_TMP}"),
            format!("rename {RESOLV_TMP} {RESOLV_CONF}"),
        ]
    );
    assert_eq!(std::fs::read_to_string(root.at(RESOLV_CONF)).unwrap(), "");
}

#[test]
fn netdev_set_dns_refuses_to_clobber_a_regular_file() {
    let root = TempRoot::new("d4");
    std::fs::create_dir_all(root.at("/etc")).unwrap();
    std::fs::write(root.at(RESOLV_LINK), "nameserver 9.9.9.9\n").unwrap();
    let mut dev = dns_netdev(&root, Recorder::default());
    let err = dev.set_dns("wwan0", &["1.1.1.1".to_string()]).unwrap_err();
    assert!(matches!(err, ModemError::Io(_)), "{err:?}");
    assert_eq!(
        std::fs::read_to_string(root.at(RESOLV_LINK)).unwrap(),
        "nameserver 9.9.9.9\n"
    );
    assert!(
        dev.fs.calls.clone().is_empty(),
        "refusal happens before any write"
    );
    assert!(!root.at(RESOLV_CONF).exists());
}

#[test]
fn netdev_set_dns_reports_a_non_symlink_resolv_conf() {
    let root = TempRoot::new("d5");
    std::fs::create_dir_all(root.at(RESOLV_LINK)).unwrap();
    let mut dev = dns_netdev(&root, Recorder::default());
    let err = dev.set_dns("wwan0", &["1.1.1.1".to_string()]).unwrap_err();
    assert!(matches!(err, ModemError::Io(_)), "{err:?}");
    assert!(dev.fs.calls.clone().is_empty());
}

#[test]
fn netdev_set_dns_rejects_a_malformed_nameserver_before_writing() {
    let root = TempRoot::new("d6");
    let mut dev = dns_netdev(&root, Recorder::default());
    let err = dev
        .set_dns("wwan0", &["1.1.1.1 nameserver 6.6.6.6".to_string()])
        .unwrap_err();
    assert!(matches!(err, ModemError::Io(_)), "{err:?}");
    assert!(dev.fs.calls.clone().is_empty());
    assert!(!root.at(RESOLV_CONF).exists());

    let err = dev.set_dns("wwan0", &[String::new()]).unwrap_err();
    assert!(matches!(err, ModemError::Io(_)), "{err:?}");
}
