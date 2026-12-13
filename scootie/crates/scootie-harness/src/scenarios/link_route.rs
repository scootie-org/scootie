//! Cross-board link addressing, NAT routing, and backup-route precedence.
//!
//! These three integration scenarios exercise both boards jointly against one
//! shared, scripted network. Each outcome is read back as a **route/address
//! table per board** and a **reachability decision computed from it**, using
//! independent literals rather than importing `scootie-link`'s own constants.
//!
//! The physical half — `g_ether` carrier, PPP converging on the real UART, the
//! DBC's real DHCP lease — stays a `HW = Y` board check and is not claimed here.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::check;
use crate::scenario::{Ctx, Fail, Hw, Layer, Scenario};

// ---------------------------------------------------------------- scripted network

// `ip` is the link's whole hardware boundary. This stub does two things: it
// records the call (leaf's pattern) **and** it maintains the board's address and
// route table in `$SCOOTIE_NET_DIR/$SCOOTIE_NET_NS.{addr,route}`, so a scenario can
// read back the *effect* — the table the kernel would have — instead of the
// command string. That is stubbing the hardware, not the unit under test.
const IP: &str = r#"#!/bin/sh
log="${SCOOTIE_TOOL_LOG:-/dev/null}"
printf 'ip %s\n' "$*" >> "$log"
dir="${SCOOTIE_NET_DIR:-}"
[ -n "$dir" ] || exit 0
ns="${SCOOTIE_NET_NS:-default}"
case "$1" in
  addr)
    op="$2"; shift 2
    cidr="$1"; shift
    dev=""
    while [ $# -gt 0 ]; do
      if [ "$1" = dev ]; then dev="$2"; break; fi
      shift
    done
    printf '%s %s %s\n' "$op" "$cidr" "$dev" >> "$dir/$ns.addr"
    ;;
  route)
    op="$2"; shift 2
    line="$*"
    case "$op" in
      replace|add)
        grep -vxF "$line" "$dir/$ns.route" > "$dir/$ns.route.tmp" 2>/dev/null
        printf '%s\n' "$line" >> "$dir/$ns.route.tmp"
        mv "$dir/$ns.route.tmp" "$dir/$ns.route"
        ;;
      del)
        grep -vxF "$line" "$dir/$ns.route" > "$dir/$ns.route.tmp" 2>/dev/null
        mv "$dir/$ns.route.tmp" "$dir/$ns.route" 2>/dev/null
        ;;
    esac
    ;;
esac
exit 0
"#;

const UDHCPD: &str =
    "#!/bin/sh\nprintf 'udhcpd %s\\n' \"$*\" >> \"${SCOOTIE_TOOL_LOG:-/dev/null}\"\nexit 0\n";

const IPTABLES: &str =
    "#!/bin/sh\nprintf 'iptables %s\\n' \"$*\" >> \"${SCOOTIE_TOOL_LOG:-/dev/null}\"\nexit 0\n";
const RESTORE: &str = "#!/bin/sh\nprintf '%s %s\\n' \"${0##*/}\" \"$*\" >> \"$SCOOTIE_TOOL_LOG\"\ncat >> \"$SCOOTIE_TOOL_LOG\"\n";

// The route monitor's probe: reachable while the flag file is present.
const PING: &str = "\
#!/bin/sh
printf 'ping %s\\n' \"$*\" >> \"${SCOOTIE_TOOL_LOG:-/dev/null}\"
[ -f \"$(dirname \"$0\")/ping.ok\" ] && exit 0
exit 1
";

fn install_tools(dir: &Path, names: &[&str]) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let tools = dir.join("tools");
    let _ = std::fs::remove_dir_all(&tools);
    std::fs::create_dir_all(tools.join("net")).expect("tools dir");
    std::fs::write(tools.join("tools.log"), "").expect("tools log");
    let mut names = names.to_vec();
    if names.contains(&"iptables") {
        names.extend(["iptables-restore", "ip6tables-restore"]);
    }
    for name in &names {
        let body = match *name {
            "ip" => IP,
            "udhcpd" => UDHCPD,
            "iptables" => IPTABLES,
            "iptables-restore" | "ip6tables-restore" => RESTORE,
            "ping" => PING,
            other => panic!("no stub for {other}"),
        };
        let path = tools.join(name);
        std::fs::write(&path, body).expect("stub");
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).expect("chmod");
    }
    tools
}

fn log_of(tools: &Path) -> String {
    std::fs::read_to_string(tools.join("tools.log")).unwrap_or_default()
}

/// A sysroot with `usb0` present (the link enumerated) and the sysctl tree the
/// MDB's router step writes into.
fn sysroot_with_usb0(dir: &Path) -> PathBuf {
    let sysroot = dir.join("sysroot");
    let _ = std::fs::remove_dir_all(&sysroot);
    std::fs::create_dir_all(sysroot.join("sys/class/net/usb0")).expect("sysroot");
    std::fs::create_dir_all(sysroot.join("proc/sys/net/ipv4")).expect("sysroot sysctl");
    sysroot
}

fn link_bin() -> Result<PathBuf, Fail> {
    if let Some(p) = std::env::var_os("SCOOTIE_LINK_BIN") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Ok(p);
        }
        return Err(Fail::new(format!(
            "SCOOTIE_LINK_BIN={} is not a file",
            p.display()
        )));
    }
    let mut ws = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    ws.pop(); // crates
    ws.pop(); // scootie
    for prof in ["debug", "release"] {
        let c = ws.join("target").join(prof).join("scootie-link");
        if c.is_file() {
            return Ok(c);
        }
    }
    Err(Fail::new(
        "scootie-link binary not found. repro: cargo build --workspace (builds it into target/debug), \
         or set SCOOTIE_LINK_BIN=<path>",
    ))
}

/// Run one `scootie-link` entry point against the shared scripted network, with
/// `ns` selecting the board whose table the stub maintains.
fn run_link(
    ctx: &Ctx,
    tools: &Path,
    ns: &str,
    args: &[&str],
    env: &[(&str, String)],
) -> Result<Output, Fail> {
    let bin = link_bin()?;
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .env("SCOOTIE_TOOL_LOG", tools.join("tools.log"))
        .env("SCOOTIE_NET_DIR", tools.join("net"))
        .env("SCOOTIE_NET_NS", ns)
        .current_dir(&ctx.dir)
        .stdin(std::process::Stdio::null());
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output()
        .map_err(|e| Fail::new(format!("spawning scootie-link {args:?}: {e}")))
}

fn run_ok(
    ctx: &Ctx,
    tools: &Path,
    ns: &str,
    args: &[&str],
    env: &[(&str, String)],
) -> Result<(), Fail> {
    let out = run_link(ctx, tools, ns, args, env)?;
    check!(
        out.status.success(),
        "scootie-link {} exited {:?}: {}",
        args.join(" "),
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

// ---------------------------------------------------------------- route table

/// One route as `ip route` would hold it (dst, optional next hop, device, the
/// metric — absent metric is 0, the kernel's default).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Route {
    dst: String,
    via: String,
    dev: String,
    metric: u32,
}

/// The board's addresses and routes as the scripted kernel recorded them: the
/// observable effect of the boot steps, read from outside the SUT.
#[derive(Default)]
struct Table {
    addrs: Vec<(String, String)>, // (cidr, dev)
    routes: Vec<Route>,
}

fn read_table(tools: &Path, ns: &str) -> Table {
    let mut t = Table::default();
    if let Ok(addrs) = std::fs::read_to_string(tools.join("net").join(format!("{ns}.addr"))) {
        for l in addrs.lines() {
            let p: Vec<&str> = l.split_whitespace().collect();
            if p.len() == 3 {
                t.addrs.push((p[1].to_string(), p[2].to_string()));
            }
        }
    }
    if let Ok(routes) = std::fs::read_to_string(tools.join("net").join(format!("{ns}.route"))) {
        for l in routes.lines() {
            let p: Vec<&str> = l.split_whitespace().collect();
            if p.is_empty() {
                continue;
            }
            let mut r = Route {
                dst: p[0].to_string(),
                via: String::new(),
                dev: String::new(),
                metric: 0,
            };
            let mut i = 1;
            while i + 1 < p.len() {
                match p[i] {
                    "via" => r.via = p[i + 1].to_string(),
                    "dev" => r.dev = p[i + 1].to_string(),
                    "metric" => r.metric = p[i + 1].parse().unwrap_or(0),
                    _ => {}
                }
                i += 2;
            }
            t.routes.push(r);
        }
    }
    t
}

impl Table {
    fn has_addr(&self, cidr: &str, dev: &str) -> bool {
        self.addrs.iter().any(|(c, d)| c == cidr && d == dev)
    }

    /// The route that would win for `dst`: longest prefix, then lowest metric.
    /// A connected prefix from [`Table::has_addr`]-style addresses is not
    /// modelled as a route here, so this answers "which *route* carries it".
    fn route_for(&self, dst: &str) -> Option<&Route> {
        // `"default"` names the fallback lookup — the target is any address no
        // more specific route matches, i.e. 0.0.0.0 for the prefix test.
        let ip = if dst == "default" { 0 } else { ip4(dst)? };
        let mut best: Option<(&Route, u32)> = None; // (route, prefix len)
        for r in &self.routes {
            let (net, len) = if r.dst == "default" {
                (0, 0)
            } else {
                parse_cidr(&r.dst)?
            };
            if !in_prefix(net, len, ip) {
                continue;
            }
            let better = match best {
                None => true,
                Some((b, blen)) => len > blen || (len == blen && r.metric < b.metric),
            };
            if better {
                best = Some((r, len));
            }
        }
        best.map(|(r, _)| r)
    }

    /// Whether `dst` is on-link (covered by one of this board's own addresses)
    /// or reached through a route, or neither.
    fn reach(&self, dst: &str) -> Reach {
        if let Some(ip) = ip4(dst) {
            let mut onlink: Option<(u32, String)> = None;
            for (cidr, dev) in &self.addrs {
                if let Some((net, len)) = parse_cidr(cidr) {
                    if in_prefix(net, len, ip)
                        && onlink.as_ref().map(|(l, _)| *l < len).unwrap_or(true)
                    {
                        onlink = Some((len, dev.clone()));
                    }
                }
            }
            if let Some((_, dev)) = onlink {
                return Reach::OnLink(dev);
            }
            if let Some(r) = self.route_for(dst) {
                return Reach::Via(r.via.clone(), r.dev.clone());
            }
        }
        Reach::Unreachable
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Reach {
    OnLink(String),
    Via(String, String),
    Unreachable,
}

fn ip4(s: &str) -> Option<u32> {
    let mut it = s.split('.');
    let mut v = 0u32;
    for _ in 0..4 {
        let b: u32 = it.next()?.parse().ok()?;
        if b > 255 {
            return None;
        }
        v = (v << 8) | b;
    }
    if it.next().is_some() {
        return None;
    }
    Some(v)
}

fn parse_cidr(s: &str) -> Option<(u32, u32)> {
    match s.split_once('/') {
        Some((a, l)) => Some((ip4(a)?, l.parse().ok()?)),
        None => Some((ip4(s)?, 32)),
    }
}

fn in_prefix(net: u32, len: u32, ip: u32) -> bool {
    if len == 0 {
        return true;
    }
    if len >= 32 {
        return net == ip;
    }
    let mask = u32::MAX << (32 - len);
    (net & mask) == (ip & mask)
}

// ---------------------------------------------------------------- scenarios

/// Both boards' `usb0` addressing and the mirrored second subnet, read as a
/// table on each board and then as **reachability**: each board is on-link to
/// the other across both subnets, and only the DBC has a default route (to MDB).
fn link_cross_board_addr(ctx: &mut Ctx) -> Result<(), Fail> {
    let tools = install_tools(&ctx.dir, &["ip", "udhcpd", "iptables"]);
    let sysroot = sysroot_with_usb0(&ctx.dir);
    let sysroot = sysroot.display().to_string();

    ctx.step("MDB: the gateway end of the link — both subnets, no default route of its own");
    run_ok(
        ctx,
        &tools,
        "mdb",
        &[
            "netcfg",
            "--role",
            "mdb",
            "--sysroot",
            &sysroot,
            "--tools",
            &tools.display().to_string(),
            "--usb0-gate",
            "vehicle",
        ],
        &[],
    )?;
    let mdb = read_table(&tools, "mdb");
    check!(
        mdb.has_addr("192.168.7.1/24", "usb0"),
        "MDB usb0 address missing: {:?}",
        mdb.addrs
    );
    check!(
        mdb.has_addr("192.168.9.1/24", "usb0"),
        "MDB mirrored subnet missing: {:?}",
        mdb.addrs
    );
    check!(
        mdb.has_addr("192.168.7.1/32", "lo"),
        "MDB stable service address missing: {:?}",
        mdb.addrs
    );
    check!(
        mdb.route_for("default").is_none(),
        "the MDB installed a default route over the link; it is the gateway, not a client: {:?}",
        mdb.routes
    );

    ctx.step("DBC: the client end — both subnets, and its default route is the MDB");
    run_ok(
        ctx,
        &tools,
        "dbc",
        &[
            "netcfg",
            "--role",
            "dbc",
            "--sysroot",
            &sysroot,
            "--tools",
            &tools.display().to_string(),
            "--usb0-gate",
            "netcfg",
        ],
        &[],
    )?;
    let dbc = read_table(&tools, "dbc");
    check!(
        dbc.has_addr("192.168.7.2/24", "usb0"),
        "DBC usb0 address missing: {:?}",
        dbc.addrs
    );
    check!(
        dbc.has_addr("192.168.9.2/24", "usb0"),
        "DBC mirrored subnet missing: {:?}",
        dbc.addrs
    );
    let def = dbc.route_for("default").cloned();
    check!(
        def.as_ref().map(|r| (r.via.as_str(), r.dev.as_str())) == Some(("192.168.7.1", "usb0")),
        "the DBC's default route is not via the MDB (192.168.7.1 on usb0): {:?}",
        dbc.routes
    );

    ctx.step("reachability, computed from the two tables: both subnets are on-link on both boards");
    check!(
        dbc.reach("192.168.7.1") == Reach::OnLink("usb0".into()),
        "DBC cannot reach 192.168.7.1: {:?}",
        dbc.reach("192.168.7.1")
    );
    check!(
        mdb.reach("192.168.7.2") == Reach::OnLink("usb0".into()),
        "MDB cannot reach 192.168.7.2: {:?}",
        mdb.reach("192.168.7.2")
    );
    check!(
        dbc.reach("192.168.9.1") == Reach::OnLink("usb0".into()),
        "DBC cannot reach 192.168.9.1: {:?}",
        dbc.reach("192.168.9.1")
    );
    check!(
        mdb.reach("192.168.9.2") == Reach::OnLink("usb0".into()),
        "MDB cannot reach 192.168.9.2: {:?}",
        mdb.reach("192.168.9.2")
    );

    ctx.step(
        "off-link traffic: the DBC hands it to the MDB; the MDB has no link default to hand it to",
    );
    check!(
        dbc.reach("203.0.113.7") == Reach::Via("192.168.7.1".into(), "usb0".into()),
        "the DBC does not route off-link traffic via the MDB: {:?}",
        dbc.reach("203.0.113.7")
    );
    check!(
        mdb.reach("203.0.113.7") == Reach::Unreachable,
        "the MDB gained a link default route: {:?}",
        mdb.reach("203.0.113.7")
    );

    ctx.observe_state("system", "link", "MDB 192.168.7.1/24+192.168.9.1/24 (gateway) <-> DBC 192.168.7.2/24+192.168.9.2/24 (client, default via .7.1)");
    Ok(())
}

/// Which board routes what: the MDB masquerades the dashboard's traffic onto
/// the cellular uplink (`wwan0`), forwards `usb0`/`ppp0`, enables `ip_forward`,
/// and takes no default route over the link; the DBC routes off-link via MDB.
fn link_cross_board_nat(ctx: &mut Ctx) -> Result<(), Fail> {
    let tools = install_tools(&ctx.dir, &["ip", "udhcpd", "iptables"]);
    let sysroot = sysroot_with_usb0(&ctx.dir);
    let sysroot_s = sysroot.display().to_string();

    ctx.step("MDB: the router step");
    run_ok(
        ctx,
        &tools,
        "mdb",
        &[
            "netcfg",
            "--role",
            "mdb",
            "--sysroot",
            &sysroot_s,
            "--tools",
            &tools.display().to_string(),
            "--usb0-gate",
            "vehicle",
            "--wan-iface",
            "wwan0",
        ],
        &[],
    )?;
    let log = log_of(&tools);

    ctx.step("the dashboard's traffic is masqueraded onto the cellular uplink and forwarded");
    check!(
        log.contains("-A POSTROUTING -o wwan0 -j MASQUERADE"),
        "the MDB does not masquerade the link onto wwan0:\n{log}"
    );
    check!(
        log.contains("-A FORWARD -i usb0 -j ACCEPT"),
        "usb0 is not forwarded:\n{log}"
    );
    check!(
        log.contains("-A FORWARD -i ppp0 -j ACCEPT"),
        "ppp0 is not forwarded:\n{log}"
    );
    check!(
        std::fs::read_to_string(sysroot.join("proc/sys/net/ipv4/ip_forward"))
            .map(|s| s.trim() == "1")
            .unwrap_or(false),
        "ip_forward was not enabled: the MDB cannot route the dashboard out"
    );

    ctx.step("and nothing answers on the cellular side (default-drop ingress policy)");
    check!(
        log.matches(":INPUT DROP").count() == 2,
        "both IP families must default-drop cellular ingress:\n{log}"
    );

    ctx.step("the DBC's whole uplink is the MDB: its off-link path resolves to 192.168.7.1");
    run_ok(
        ctx,
        &tools,
        "dbc",
        &[
            "netcfg",
            "--role",
            "dbc",
            "--sysroot",
            &sysroot_s,
            "--tools",
            &tools.display().to_string(),
            "--usb0-gate",
            "netcfg",
        ],
        &[],
    )?;
    let dbc = read_table(&tools, "dbc");
    check!(
        dbc.reach("203.0.113.7") == Reach::Via("192.168.7.1".into(), "usb0".into()),
        "the DBC does not route its uplink through the MDB: {:?}",
        dbc.reach("203.0.113.7")
    );

    ctx.observe_state("system", "wwan0-input", "DROP (reply path excepted)");
    ctx.observe_state(
        "route",
        "dbc.uplink",
        "via 192.168.7.1 dev usb0 -> MDB MASQUERADE wwan0",
    );
    Ok(())
}

/// Backup-route precedence over the link: the metric-50 USB route beats the
/// metric-200 PPP fallback, and only the DBC (`LOCAL = 192.168.8.2`) takes a
/// PPP default route (the MDB takes no default).
fn link_route_precedence(ctx: &mut Ctx) -> Result<(), Fail> {
    let tools = install_tools(&ctx.dir, &["ip", "udhcpd", "iptables", "ping"]);
    let sysroot = sysroot_with_usb0(&ctx.dir);
    let sysroot_s = sysroot.display().to_string();
    let ppp_dbc: Vec<(&str, String)> = vec![
        ("PPP_IFACE", "ppp0".into()),
        ("PPP_LOCAL", "192.168.8.2".into()),
        ("PPP_REMOTE", "192.168.8.1".into()),
    ];

    ctx.step("DBC, USB link down: the PPP fallback carries the default at metric 200");
    run_ok(
        ctx,
        &tools,
        "dbc",
        &["link-route", "up", "--tools", &tools.display().to_string()],
        &ppp_dbc,
    )?;
    let dbc = read_table(&tools, "dbc");
    let def = dbc.route_for("default").cloned();
    check!(
        def.as_ref()
            .map(|r| (r.via.as_str(), r.dev.as_str(), r.metric))
            == Some(("192.168.8.1", "ppp0", 200)),
        "the DBC's PPP fallback default is not metric 200 via the peer: {:?}",
        def
    );

    ctx.step("the USB link comes up: the DBC's default moves to the MDB and the monitor adds the metric-50 route");
    run_ok(
        ctx,
        &tools,
        "dbc",
        &[
            "netcfg",
            "--role",
            "dbc",
            "--sysroot",
            &sysroot_s,
            "--tools",
            &tools.display().to_string(),
            "--usb0-gate",
            "netcfg",
        ],
        &[],
    )?;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("probe listener");
    let probe_addr = listener.local_addr().expect("probe addr").to_string();
    run_ok(
        ctx,
        &tools,
        "dbc",
        &[
            "route-monitor",
            "--role",
            "dbc",
            "--sysroot",
            &sysroot_s,
            "--tools",
            &tools.display().to_string(),
            "--probe-addr",
            &probe_addr,
            "--once",
        ],
        &[],
    )?;
    drop(listener);
    let dbc = read_table(&tools, "dbc");
    let def = dbc.route_for("default").cloned();
    check!(
        def.as_ref().map(|r| (r.via.as_str(), r.dev.as_str())) == Some(("192.168.7.1", "usb0")),
        "the USB default did not win over the metric-200 PPP fallback: {:?}",
        def
    );
    let service = dbc.route_for("192.168.7.1").cloned();
    check!(
        service
            .as_ref()
            .map(|r| (r.via.as_str(), r.dev.as_str(), r.metric))
            == Some(("192.168.9.1", "usb0", 50)),
        "the DBC's service route is not the metric-50 USB route over the second subnet: {:?}",
        service
    );
    check!(
        dbc.routes
            .iter()
            .any(|r| r.dst == "192.168.7.1/32" && r.dev == "ppp0" && r.metric == 200),
        "the metric-200 PPP backup route for the MDB is missing: {:?}",
        dbc.routes
    );

    ctx.step("the PPP link drops: the USB path is unaffected, the backup was only a fallback");
    run_ok(
        ctx,
        &tools,
        "dbc",
        &[
            "link-route",
            "down",
            "--tools",
            &tools.display().to_string(),
        ],
        &ppp_dbc,
    )?;
    let dbc = read_table(&tools, "dbc");
    check!(
        dbc.route_for("192.168.7.1")
            .map(|r| (r.via.as_str(), r.dev.as_str(), r.metric))
            == Some(("192.168.9.1", "usb0", 50)),
        "the service route did not survive the PPP link dropping: {:?}",
        dbc.route_for("192.168.7.1")
    );
    check!(
        dbc.route_for("default")
            .map(|r| (r.via.as_str(), r.dev.as_str()))
            == Some(("192.168.7.1", "usb0")),
        "the default route did not survive the PPP link dropping: {:?}",
        dbc.route_for("default")
    );

    ctx.step("the MDB takes no default over PPP: it is the gateway both links point at");
    let ppp_mdb: Vec<(&str, String)> = vec![
        ("PPP_IFACE", "ppp0".into()),
        ("PPP_LOCAL", "192.168.8.1".into()),
        ("PPP_REMOTE", "192.168.8.2".into()),
    ];
    run_ok(
        ctx,
        &tools,
        "mdb",
        &["link-route", "up", "--tools", &tools.display().to_string()],
        &ppp_mdb,
    )?;
    let mdb = read_table(&tools, "mdb");
    check!(
        mdb.route_for("192.168.7.2")
            .map(|r| (r.via.as_str(), r.dev.as_str(), r.metric))
            == Some(("192.168.8.2", "ppp0", 200)),
        "the MDB's PPP backup route for the DBC is missing: {:?}",
        mdb.route_for("192.168.7.2")
    );
    check!(
        mdb.route_for("default").is_none(),
        "the MDB installed a default route over PPP: {:?}",
        mdb.routes
    );

    ctx.observe_state(
        "route",
        "usb-vs-ppp",
        "usb0 metric 50 preferred; ppp0 metric 200 fallback; MDB default none",
    );
    Ok(())
}

pub static SCENARIOS: &[Scenario] = &[
    Scenario {
        id: "link-cross-board-addr",
        title: "cross-board addressing: MDB <-> DBC over usb0 and the mirrored 192.168.9.0/24, both on-link, only the DBC has a default",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: link_cross_board_addr,
    },
    Scenario {
        id: "link-cross-board-nat",
        title: "which board routes what: the MDB masquerades/forwards the link and takes no default; the DBC's uplink is the MDB",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: link_cross_board_nat,
    },
    Scenario {
        id: "link-route-precedence",
        title: "backup-route precedence: the metric-50 USB route beats the metric-200 PPP fallback; only the DBC takes a PPP default",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: || String::new(),
        run: link_route_precedence,
    },
];
