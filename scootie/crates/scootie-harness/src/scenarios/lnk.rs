//! Board-to-board link scenarios (`scootie-link` multi-process & s6 supervision)
//! plus WireGuard interface reconciliation.
//!
//! What runs here is the non-physical logic — the address and route plan, boot
//! step ordering, transfer atomicity, firewall policy, and s6-supervised PPP
//! lifecycle — exercised against the real `scootie-link` binary over the real
//! bus, with the external tools (`ip`, `udhcpd`, `iptables`, `pppd`, `ping`,
//! `ssh`, `wg-quick`, `wg`) replaced by scripts that record their arguments.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};
use std::time::{Duration, Instant};

use scootie_bus::broker::Val;
use scootie_bus::state_keys_capnp::StateKey;

use crate::check;
use crate::scenario::{Ctx, Fail, Hw, Layer, Scenario};

// ---------------------------------------------------------------- fixtures

const IP: &str = "\
#!/bin/sh
printf 'ip %s\\n' \"$*\" >> \"${SCOOTIE_TOOL_LOG:-/dev/null}\"
d=$(cd \"$(dirname \"$0\")\" && pwd)
# The kernel's interface state for WireGuard scenarios: the
# WireGuard interfaces the scripted `wg` reports live in `wg.interfaces`, and
# `ip link delete <iface>` really does remove one. Inert for a scenario that
# never creates the file.
[ -f \"$d/wg.interfaces\" ] || exit 0
if [ \"$1\" = \"link\" ] && [ \"$2\" = \"delete\" ]; then
    grep -vx \"$3\" \"$d/wg.interfaces\" > \"$d/wg.interfaces.new\" 2>/dev/null || true
    mv \"$d/wg.interfaces.new\" \"$d/wg.interfaces\" 2>/dev/null || true
fi
exit 0
";
const UDHCPD: &str =
    "#!/bin/sh\nprintf 'udhcpd %s\\n' \"$*\" >> \"${SCOOTIE_TOOL_LOG:-/dev/null}\"\nexit 0\n";
const IPTABLES: &str =
    "#!/bin/sh\nprintf 'iptables %s\\n' \"$*\" >> \"${SCOOTIE_TOOL_LOG:-/dev/null}\"\nexit 0\n";
const RESTORE: &str = "#!/bin/sh\nprintf '%s %s\\n' \"${0##*/}\" \"$*\" >> \"$SCOOTIE_TOOL_LOG\"\ncat >> \"$SCOOTIE_TOOL_LOG\"\n";
// `wg show interfaces`: the kernel's WireGuard interface list, which
// `wg-quick up`/`down` and `ip link delete` keep up to date below. This is the
// *kernel's* state, scripted — the service is still the thing under test.
const WG: &str = "\
#!/bin/sh
d=$(cd \"$(dirname \"$0\")\" && pwd)
printf 'wg %s\\n' \"$*\" >> \"${SCOOTIE_TOOL_LOG:-/dev/null}\"
case \"$*\" in
    \"show interfaces\") cat \"$d/wg.interfaces\" 2>/dev/null | tr '\\n' ' '; printf '\\n' ;;
esac
exit 0
";
// `wg-quick up <path>` gains the interface the config's basename names;
// `down` gives it back. The scripted kernel, not a scripted wg-quick: what the
// service *asks* for is read out of the record, and the interface names are
// derived the way wg-quick derives them.
const WG_QUICK: &str = "\
#!/bin/sh
d=$(cd \"$(dirname \"$0\")\" && pwd)
printf 'wg-quick %s\\n' \"$*\" >> \"${SCOOTIE_TOOL_LOG:-/dev/null}\"
name=\"${2##*/}\"
name=\"${name%.conf}\"
touch \"$d/wg.interfaces\"
case \"$1\" in
    up) grep -qx \"$name\" \"$d/wg.interfaces\" || printf '%s\\n' \"$name\" >> \"$d/wg.interfaces\" ;;
    down)
        grep -vx \"$name\" \"$d/wg.interfaces\" > \"$d/wg.interfaces.new\" 2>/dev/null || true
        mv \"$d/wg.interfaces.new\" \"$d/wg.interfaces\" 2>/dev/null || true
        ;;
esac
exit 0
";
const PING: &str = "\
#!/bin/sh
printf 'ping %s\\n' \"$*\" >> \"${SCOOTIE_TOOL_LOG:-/dev/null}\"
[ -f \"$(dirname \"$0\")/ping.ok\" ] && exit 0
exit 1
";
const PPPD: &str = "\
#!/bin/sh
log=\"${SCOOTIE_TOOL_LOG:-/dev/null}\"
printf 'pppd-start %s\\n' \"$*\" >> \"$log\"
trap 'printf \"pppd-stop\\n\" >> \"$log\"; exit 0' TERM INT
while :; do sleep 0.05; done
";
// A stand-in for the far board's sshd: it runs the remote command locally. On
// the first try it honours `truncate` by writing fewer bytes than it was given,
// which is exactly the failure `dbc_put`'s far-side byte count exists to catch.
const SSH: &str = "\
#!/bin/sh
d=$(cd \"$(dirname \"$0\")\" && pwd)
log=\"${SCOOTIE_TOOL_LOG:-/dev/null}\"
n=$(cat \"$d/ssh.attempts\" 2>/dev/null || echo 0)
n=$((n + 1))
echo \"$n\" > \"$d/ssh.attempts\"
printf 'ssh %s\\n' \"$*\" >> \"$log\"
while [ $# -gt 0 ]; do
    case \"$1\" in
        -K|-I|-p|-i|-o) shift 2 ;;
        -*) shift ;;
        *) break ;;
    esac
done
host=\"$1\"
shift
cmd=\"$*\"
if [ \"$n\" -le 1 ] && [ -f \"$d/truncate\" ]; then
    case \"$cmd\" in
        'cat > '*) head -c 3 > /dev/null; printf 'xxx' > \"${SCOOTIE_PUT_DST:?}.part\"; exit 0 ;;
    esac
fi
exec /bin/sh -c \"$cmd\"
";

/// Create the stub tools and point `SCOOTIE_TOOL_LOG` at their record. The
/// directory is rebuilt from scratch: a scenario's scratch dir survives between
/// runs, and a leftover attempt counter or flag from the last run would make
/// this one test a different thing.
fn install_tools(dir: &Path, names: &[&str]) -> PathBuf {
    let tools = dir.join("tools");
    let _ = std::fs::remove_dir_all(&tools);
    std::fs::create_dir_all(&tools).expect("tools dir");
    let log = tools.join("tools.log");
    std::fs::write(&log, "").expect("tools log");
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
            "pppd" => PPPD,
            "ssh" => SSH,
            "wg" => WG,
            "wg-quick" => WG_QUICK,
            other => panic!("no stub for {other}"),
        };
        let path = tools.join(name);
        std::fs::write(&path, body).expect("stub");
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).expect("chmod");
    }
    tools
}

fn log_of(tools: &Path) -> String {
    std::fs::read_to_string(tools.join("tools.log")).unwrap_or_default()
}

fn clear_log(tools: &Path) {
    std::fs::write(tools.join("tools.log"), "").expect("clear log");
}

/// The WireGuard interfaces the scripted kernel holds, sorted.
fn ifaces(tools: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_to_string(tools.join("wg.interfaces"))
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    v.sort();
    v
}

/// Wait for the scripted kernel's interface list to reach `want`. Setup, not an
/// assertion: the stub writes its record *before* it does its bookkeeping, so
/// the read-back has to be allowed to catch up with the command it just saw.
fn wait_ifaces(tools: &Path, want: &[&str], deadline: Duration) -> Result<(), Fail> {
    let want: Vec<String> = want.iter().map(|s| s.to_string()).collect();
    let end = Instant::now() + deadline;
    loop {
        if ifaces(tools) == want {
            return Ok(());
        }
        if Instant::now() >= end {
            return Err(Fail::new(format!(
                "the interfaces up are {:?}, want {want:?}",
                ifaces(tools)
            )));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn mkdir_sysroot_usb0(dir: &Path) -> PathBuf {
    let sysroot = dir.join("sysroot");
    let _ = std::fs::remove_dir_all(&sysroot);
    std::fs::create_dir_all(sysroot.join("sys/class/net/usb0")).expect("sysroot");
    sysroot
}

/// A sysroot with `usb0` deliberately absent.
fn fresh_sysroot(dir: &Path) -> PathBuf {
    let sysroot = dir.join("sysroot");
    let _ = std::fs::remove_dir_all(&sysroot);
    std::fs::create_dir_all(&sysroot).expect("sysroot");
    sysroot
}

/// Locate the built `scootie-link` binary, the way the harness finds the broker.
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

/// Run the service to completion with the stub tools on its path and its record
/// in the environment.
fn run(
    ctx: &Ctx,
    tools: &Path,
    args: &[&str],
    extra_env: &[(&str, String)],
) -> Result<Output, Fail> {
    let bin = link_bin()?;
    let sysroot = ctx.dir.join("sysroot");
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .env("SCOOTIE_TOOL_LOG", tools.join("tools.log"))
        .env("SCOOTIE_SYSROOT", &sysroot)
        .current_dir(&ctx.dir)
        .stdin(std::process::Stdio::null());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output()
        .map_err(|e| Fail::new(format!("spawning scootie-link {args:?}: {e}")))
}

/// As [`run`], but a non-zero exit is a failure with the service's stderr.
fn run_ok(
    ctx: &Ctx,
    tools: &Path,
    args: &[&str],
    extra_env: &[(&str, String)],
) -> Result<(), Fail> {
    let out = run(ctx, tools, args, extra_env)?;
    check!(
        out.status.success(),
        "scootie-link {} exited {:?}: {}",
        args.join(" "),
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

fn socket_str(ctx: &Ctx) -> String {
    ctx.socket.display().to_string()
}

fn sysroot_str(ctx: &Ctx) -> String {
    ctx.dir.join("sysroot").display().to_string()
}

fn tools_str(tools: &Path) -> String {
    tools.display().to_string()
}

/// A long-running child, killed when the scenario ends however it ends.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Exercise the real platform supervisor; only the UART peer is a stub.
struct NativePpp {
    child: Child,
    service: PathBuf,
}
impl Drop for NativePpp {
    fn drop(&mut self) {
        let _ = Command::new("s6-svc")
            .arg("-dx")
            .arg(&self.service)
            .status();
        let _ = self.child.wait();
    }
}
fn native_ppp(ctx: &Ctx, tools: &Path) -> Result<NativePpp, Fail> {
    use std::os::unix::fs::PermissionsExt;
    let service = ctx.dir.join("sysroot/run/service/scootie-ppp");
    std::fs::create_dir_all(&service).map_err(|e| Fail::new(e.to_string()))?;
    for (name, content) in [
        ("run", include_str!("../../../../../meta-scootie/recipes-core/scootie-link/files/s6-rc/scootie-ppp/run")),
        ("finish", include_str!("../../../../../meta-scootie/recipes-core/scootie-link/files/s6-rc/scootie-ppp/finish")),
        ("down", ""), ("timeout-kill", "5000"), ("timeout-finish", "6000"),
    ] {
        std::fs::write(service.join(name), content).map_err(|e| Fail::new(e.to_string()))?;
        std::fs::set_permissions(service.join(name), std::fs::Permissions::from_mode(0o755))
            .map_err(|e| Fail::new(e.to_string()))?;
    }
    for tool in ["s6-svc", "s6-svstat"] {
        let binary = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|dir| dir.join(tool))
            .find(|p| p.is_file())
            .ok_or_else(|| Fail::new(format!("{tool} must be on the build host PATH")))?;
        std::os::unix::fs::symlink(binary, tools.join(tool))
            .map_err(|e| Fail::new(e.to_string()))?;
    }
    let child = Command::new("s6-supervise")
        .arg(&service)
        .env(
            "PATH",
            format!(
                "{}:{}",
                tools.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .env("SCOOTIE_TOOL_LOG", tools.join("tools.log"))
        .spawn()
        .map_err(|e| Fail::new(format!("start native PPP supervisor: {e}")))?;
    let native = NativePpp { child, service };
    let deadline = Instant::now() + Duration::from_secs(3);
    while !native.service.join("supervise/control").exists() {
        if Instant::now() >= deadline {
            return Err(Fail::new("PPP supervisor did not start"));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(native)
}

/// Poll the bus for a field to reach a value, on the wall clock (setup, not an
/// assertion — a process needs real time to act).
fn wait_field(ctx: &mut Ctx, field: &str, want: &str, deadline: Duration) -> Result<(), Fail> {
    let end = Instant::now() + deadline;
    let mut last = String::from("<absent>");
    loop {
        if let Ok(h) = ctx.client.state_get(StateKey::System) {
            last = h
                .get(field)
                .map(|v| v.to_string())
                .unwrap_or_else(|| "<absent>".to_string());
            if last == want {
                return Ok(());
            }
        }
        if Instant::now() >= end {
            return Err(Fail::new(format!(
                "system.{field} never became {want:?} within {deadline:?} (last: {last:?})"
            )));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A file under the working tree, for the assertions that are about the shipped
/// service definition rather than about a running process.
fn repo_file(rel: &str) -> Result<String, Fail> {
    let mut root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    root.pop(); // crates
    root.pop(); // scootie
    root.pop(); // __rust-rewrite
    let path = root.join(rel);
    std::fs::read_to_string(&path)
        .map_err(|e| Fail::new(format!("reading {}: {e}", path.display())))
}

// ---------------------------------------------------------------- scenarios

/// Both boards' `usb0` addressing: the MDB is `192.168.7.1` with the
/// `192.168.9.0/24` subnet mirrored and a DHCP server for the dashboard side;
/// the DBC is the static `192.168.7.2` client of it.
fn link_usb0_addressing(ctx: &mut Ctx) -> Result<(), Fail> {
    let tools = install_tools(&ctx.dir, &["ip", "udhcpd", "iptables"]);
    let sysroot = sysroot_str(ctx);

    ctx.step("MDB: address plan, mirrored second subnet, DHCP server");
    run_ok(
        ctx,
        &tools,
        &[
            "netcfg",
            "--role",
            "mdb",
            "--sysroot",
            &sysroot,
            "--tools",
            &tools_str(&tools),
        ],
        &[],
    )?;
    let log = log_of(&tools);
    check!(
        log.contains("ip addr replace 192.168.7.1/24 dev usb0"),
        "MDB usb0 address missing:\n{log}"
    );
    check!(
        log.contains("ip addr replace 192.168.9.1/24 dev usb0"),
        "MDB second subnet missing:\n{log}"
    );
    check!(
        log.contains("ip addr replace 192.168.7.1/32 dev lo"),
        "MDB stable service address missing:\n{log}"
    );
    check!(
        !log.contains("udhcpd"),
        "netcfg must not spawn unsupervised udhcpd (owned by scootie-udhcpd):\n{log}"
    );
    check!(
        std::path::Path::new(&sysroot)
            .join("var/volatile/misc/udhcpd.leases")
            .exists(),
        "netcfg did not prepare /var/volatile/misc/udhcpd.leases"
    );
    check!(
        log.contains("ip link set can0 type can bitrate 125000 restart-ms 100"),
        "CAN not configured:\n{log}"
    );

    ctx.step("DBC: static client of 192.168.7.1, default route over usb0");
    clear_log(&tools);
    mkdir_sysroot_usb0(&ctx.dir);
    run_ok(
        ctx,
        &tools,
        &[
            "netcfg",
            "--role",
            "dbc",
            "--sysroot",
            &sysroot,
            "--tools",
            &tools_str(&tools),
        ],
        &[],
    )?;
    let log = log_of(&tools);
    check!(
        log.contains("ip addr replace 192.168.7.2/24 dev usb0"),
        "DBC usb0 address missing:\n{log}"
    );
    check!(
        log.contains("ip addr replace 192.168.9.2/24 dev usb0"),
        "DBC second subnet missing:\n{log}"
    );
    check!(
        log.contains("ip route replace default via 192.168.7.1 dev usb0"),
        "DBC default route missing:\n{log}"
    );

    ctx.observe_state("system", "link", "192.168.7.1/24 <-> 192.168.7.2/24");
    ctx.observe_state("system", "link.second", "192.168.9.0/24 mirrored");
    Ok(())
}

/// The PPP link is slaved to the dashboard's power via `s6-supervise`: on the
/// MDB it is stopped while the dashboard is unpowered and follows `dashboard-power`.
fn link_ppp_power_gate(ctx: &mut Ctx) -> Result<(), Fail> {
    let tools = install_tools(&ctx.dir, &["ip", "ping", "pppd"]);
    mkdir_sysroot_usb0(&ctx.dir);
    let _ppp = native_ppp(ctx, &tools)?;
    let bin = link_bin()?;

    ctx.step("start the link manager; the dashboard is unpowered, so pppd is not started");
    let child = Command::new(bin)
        .args([
            "manage",
            "--role",
            "mdb",
            "--pppd",
            "gated",
            "--socket",
            &socket_str(ctx),
            "--sysroot",
            &sysroot_str(ctx),
            "--tools",
            &tools_str(&tools),
            "--interval-ms",
            "100",
        ])
        .env("SCOOTIE_TOOL_LOG", tools.join("tools.log"))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| Fail::new(format!("spawning scootie-link manage: {e}")))?;
    let _running = Running(child);
    wait_field(ctx, "ppp-link", "stopped", Duration::from_secs(10))?;
    check!(
        !log_of(&tools).contains("pppd-start"),
        "pppd started while the dashboard is unpowered"
    );

    ctx.step("dashboard power on → pppd starts");
    ctx.client
        .state_push(
            StateKey::System,
            &[("dashboard-power".into(), Val::Text("on".into()))],
        )
        .map_err(|e| Fail::new(format!("pushing dashboard-power: {e}")))?;
    wait_field(ctx, "ppp-link", "started", Duration::from_secs(10))?;
    check!(
        log_of(&tools).contains("pppd-start call uart-link nodetach"),
        "pppd was not started with the peer config:\n{}",
        log_of(&tools)
    );

    ctx.step("dashboard power off → pppd is stopped again");
    ctx.client
        .state_push(
            StateKey::System,
            &[("dashboard-power".into(), Val::Text("off".into()))],
        )
        .map_err(|e| Fail::new(format!("pushing dashboard-power: {e}")))?;
    wait_field(ctx, "ppp-link", "stopped", Duration::from_secs(10))?;
    check!(
        log_of(&tools).contains("pppd-stop"),
        "pppd was not stopped with the dashboard:\n{}",
        log_of(&tools)
    );

    ctx.observe_state("system", "ppp-link", "slaved to dashboard-power");
    Ok(())
}

/// Backup routes: pppd's `ip-up`/`ip-down` hooks install and remove the
/// metric-200 routes, and the route monitor maintains the metric-50 USB route
/// while the peer answers.
fn link_backup_routes(ctx: &mut Ctx) -> Result<(), Fail> {
    let tools = install_tools(&ctx.dir, &["ip", "ping"]);

    ctx.step(
        "ppp link up on the DBC: the service route and the default route come up at metric 200",
    );
    run_ok(
        ctx,
        &tools,
        &["link-route", "up", "--tools", &tools_str(&tools)],
        &[
            ("PPP_IFACE", "ppp0".into()),
            ("PPP_LOCAL", "192.168.8.2".into()),
            ("PPP_REMOTE", "192.168.8.1".into()),
        ],
    )?;
    let log = log_of(&tools);
    check!(
        log.contains("ip route replace 192.168.7.1/32 via 192.168.8.1 dev ppp0 metric 200"),
        "the DBC's service route was not installed:\n{log}"
    );
    check!(
        log.contains("ip route replace default via 192.168.8.1 dev ppp0 metric 200"),
        "the DBC's fallback default route was not installed:\n{log}"
    );

    ctx.step("ppp link down: the same routes are removed");
    clear_log(&tools);
    run_ok(
        ctx,
        &tools,
        &["link-route", "down", "--tools", &tools_str(&tools)],
        &[
            ("PPP_IFACE", "ppp0".into()),
            ("PPP_LOCAL", "192.168.8.2".into()),
            ("PPP_REMOTE", "192.168.8.1".into()),
        ],
    )?;
    let log = log_of(&tools);
    check!(
        log.contains("ip route del 192.168.7.1/32 via 192.168.8.1 dev ppp0 metric 200"),
        "the DBC's service route was not removed:\n{log}"
    );
    check!(
        log.contains("ip route del default via 192.168.8.1 dev ppp0 metric 200"),
        "the DBC's fallback default route was not removed:\n{log}"
    );

    ctx.step("the MDB takes no default route over PPP: it is the gateway, not a client of one");
    clear_log(&tools);
    run_ok(
        ctx,
        &tools,
        &["link-route", "up", "--tools", &tools_str(&tools)],
        &[
            ("PPP_IFACE", "ppp0".into()),
            ("PPP_LOCAL", "192.168.8.1".into()),
            ("PPP_REMOTE", "192.168.8.2".into()),
        ],
    )?;
    let log = log_of(&tools);
    check!(
        log.contains("ip route replace 192.168.7.2/32 via 192.168.8.2 dev ppp0 metric 200"),
        "the MDB's service route was not installed:\n{log}"
    );
    check!(
        !log.contains("default"),
        "the MDB installed a default route over PPP:\n{log}"
    );

    ctx.step("the route monitor keeps the metric-50 USB route while the peer answers");
    clear_log(&tools);
    let sysroot = mkdir_sysroot_usb0(&ctx.dir);
    let carrier_path = sysroot.join("sys/class/net/usb0/carrier");
    std::fs::write(&carrier_path, "1\n").expect("usb0 carrier up");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("probe listener");
    let probe_addr = listener.local_addr().expect("probe addr").to_string();
    let bin = link_bin()?;
    let child = Command::new(bin)
        .args([
            "route-monitor",
            "--role",
            "mdb",
            "--sysroot",
            &sysroot.display().to_string(),
            "--tools",
            &tools_str(&tools),
            "--probe-addr",
            &probe_addr,
            "--interval-ms",
            "100",
        ])
        .env("SCOOTIE_TOOL_LOG", tools.join("tools.log"))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| Fail::new(format!("spawning scootie-link route-monitor: {e}")))?;
    let _running = Running(child);
    wait_log(
        &tools,
        "ip route replace 192.168.7.2/32 via 192.168.9.2 dev usb0 metric 50",
        Duration::from_secs(10),
    )?;

    ctx.step("the USB link drops → the route is withdrawn, no black hole");
    std::fs::write(&carrier_path, "0\n").expect("usb0 carrier down");
    wait_log(
        &tools,
        "ip route del 192.168.7.2/32 via 192.168.9.2 dev usb0 metric 50",
        Duration::from_secs(10),
    )?;
    drop(listener);

    ctx.observe_state(
        "route",
        "192.168.7.2/32",
        "via 192.168.9.2 dev usb0 metric 50",
    );
    Ok(())
}

/// Early netconfig without blocking: establishes the board's stable service
/// address first, and when `usb0` is absent returns immediately and names the
/// udev rule that will configure the interface on appearance.
fn link_netcfg_ordering(ctx: &mut Ctx) -> Result<(), Fail> {
    let tools = install_tools(&ctx.dir, &["ip", "udhcpd", "iptables"]);
    let sysroot = fresh_sysroot(&ctx.dir); // usb0 deliberately absent
    let sysroot_s = sysroot.display().to_string();
    let tools_s = tools_str(&tools);

    ctx.step("netcfg on the DBC with usb0 absent: stable address set, one line, no wait");
    let started = Instant::now();
    let out = run(
        ctx,
        &tools,
        &[
            "netcfg",
            "--role",
            "dbc",
            "--sysroot",
            &sysroot_s,
            "--tools",
            &tools_s,
        ],
        &[],
    )?;
    let elapsed = started.elapsed();
    check!(
        out.status.success(),
        "the absent-usb0 step failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    check!(
        elapsed < Duration::from_millis(300),
        "the netconfig step blocked for {elapsed:?} with usb0 absent"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    check!(
        err.contains("usb0 absent; the udev rule will configure it when it appears"),
        "the absent case must name the udev rule, not fail silently: {err:?}"
    );
    check!(
        err.lines()
            .filter(|l| l.starts_with("WARN scootie_link::netcfg:"))
            .count()
            == 1,
        "exactly one log line is expected: {err:?}"
    );
    let log = log_of(&tools);
    check!(
        log.contains("ip addr replace 192.168.7.2/32 dev lo"),
        "the DBC's stable service address was not set:\n{log}"
    );
    check!(
        log.lines()
            .next()
            .unwrap_or("")
            .contains("192.168.7.2/32 dev lo"),
        "the stable service address was not the first thing the step did:\n{log}"
    );

    ctx.step("usb0 present: the DBC interface config is applied (idempotent replace)");
    std::fs::create_dir_all(sysroot.join("sys/class/net/usb0")).expect("usb0 present");
    clear_log(&tools);
    run_ok(
        ctx,
        &tools,
        &[
            "netcfg",
            "--role",
            "dbc",
            "--sysroot",
            &sysroot_s,
            "--tools",
            &tools_s,
        ],
        &[],
    )?;
    let log = log_of(&tools);
    check!(
        log.contains("ip link set usb0 up"),
        "usb0 was not raised:\n{log}"
    );
    check!(
        log.contains("ip addr replace 192.168.7.2/24 dev usb0"),
        "DBC usb0 address missing:\n{log}"
    );
    check!(
        log.contains("ip addr replace 192.168.9.2/24 dev usb0"),
        "DBC second subnet missing:\n{log}"
    );
    check!(
        log.contains("ip route replace default via 192.168.7.1 dev usb0"),
        "DBC default route missing:\n{log}"
    );

    ctx.step("applied twice (boot step + udev rule): no error output, same calls");
    clear_log(&tools);
    let first = run(
        ctx,
        &tools,
        &[
            "netcfg",
            "--role",
            "dbc",
            "--sysroot",
            &sysroot_s,
            "--tools",
            &tools_s,
        ],
        &[],
    )?;
    let second = run(
        ctx,
        &tools,
        &[
            "netcfg",
            "--role",
            "dbc",
            "--sysroot",
            &sysroot_s,
            "--tools",
            &tools_s,
        ],
        &[],
    )?;
    check!(
        first.status.success() && second.status.success(),
        "a repeated apply must succeed"
    );
    check!(
        first.stderr.is_empty() && second.stderr.is_empty(),
        "a repeated apply must produce no error output: {:?} {:?}",
        String::from_utf8_lossy(&first.stderr),
        String::from_utf8_lossy(&second.stderr)
    );
    let log = log_of(&tools);
    check!(
        log.matches("ip addr replace 192.168.7.2/24 dev usb0")
            .count()
            == 2,
        "the applied config is not the same both times:\n{log}"
    );

    ctx.step("the udev event path (role dbc): exactly the four iface commands, nothing else");
    std::fs::create_dir_all(sysroot.join("etc/scootie")).expect("etc/scootie");
    std::fs::write(sysroot.join("etc/scootie/netcfg"), "SCOOTIE_ROLE=dbc\n").expect("role file");
    clear_log(&tools);
    let out = run(
        ctx,
        &tools,
        &["netcfg-iface", "--sysroot", &sysroot_s, "--tools", &tools_s],
        &[],
    )?;
    check!(
        out.status.success() && out.stderr.is_empty(),
        "netcfg-iface failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let log = log_of(&tools);
    let want = "ip link set usb0 up\n\
                ip addr replace 192.168.7.2/24 dev usb0\n\
                ip addr replace 192.168.9.2/24 dev usb0\n\
                ip route replace default via 192.168.7.1 dev usb0\n";
    check!(
        log == want,
        "the event path must issue exactly the iface commands (no lo, firewall, udhcpd, WireGuard):\n{log}"
    );

    ctx.step("a hand-copied rule on an MDB bench is inert (role guard, defence in depth)");
    std::fs::write(sysroot.join("etc/scootie/netcfg"), "SCOOTIE_ROLE=mdb\n").expect("role file");
    clear_log(&tools);
    let out = run(
        ctx,
        &tools,
        &["netcfg-iface", "--sysroot", &sysroot_s, "--tools", &tools_s],
        &[],
    )?;
    check!(out.status.success(), "a non-DBC role must be a clean no-op");
    check!(
        String::from_utf8_lossy(&out.stderr).contains("not dbc; leaving usb0 alone"),
        "the refusal must be logged: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    check!(
        log_of(&tools).is_empty(),
        "an MDB role must issue no ip command: {}",
        log_of(&tools)
    );

    ctx.step("the rule is installed by the same recipe that ships the link's s6 units");
    let rule =
        repo_file("meta-scootie/recipes-core/scootie-link/files/udev/90-scootie-usb0.rules")?;
    check!(
        rule.contains("ACTION==\"add\"")
            && rule.contains("KERNEL==\"usb0\"")
            && rule.contains("RUN+=\"/usr/bin/scootie-link netcfg-iface\""),
        "the udev rule does not match the interface and run the apply:\n{rule}"
    );
    let recipe = repo_file("meta-scootie/recipes-core/scootie-link/scootie-link.bb")?;
    check!(
        recipe.contains("${sysconfdir}/udev/rules.d/90-scootie-usb0.rules"),
        "the recipe does not install the rule into the rootfs"
    );

    ctx.step(
        "the step is ordered on the device manager alone — not on a network daemon or the clock",
    );
    let deps = repo_file(
        "meta-scootie/recipes-core/scootie-link/files/s6-rc/scootie-netcfg/dependencies",
    )?;
    check!(
        deps.contains("scootie-udev-trigger"),
        "unexpected dependency list:\n{deps}"
    );
    check!(
        !deps.contains("chrony") && !deps.contains("network"),
        "the network step waits on something slower than the boot:\n{deps}"
    );

    ctx.observe_state(
        "boot",
        "scootie-netcfg",
        "before scootie-bus, no network-daemon wait, no usb0 wait",
    );
    Ok(())
}

/// File transfer across boards over SSH: atomic move after far-side byte-count
/// verification, with retry on truncation.
fn link_ssh_transfer(ctx: &mut Ctx) -> Result<(), Fail> {
    let tools = install_tools(&ctx.dir, &["ssh"]);
    let src = ctx.dir.join("tiles.tar");
    let payload: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&src, &payload).expect("src");
    let data = ctx.dir.join("data");
    let _ = std::fs::remove_dir_all(&data);
    std::fs::create_dir_all(&data).expect("data dir");
    let dst = data.join("tiles.tar");

    ctx.step("a stream that is cut short on the first attempt must not land under the real name");
    std::fs::write(tools.join("truncate"), "").expect("truncate flag");
    run_ok(
        ctx,
        &tools,
        &[
            "put",
            "--host",
            "root@192.168.7.2",
            "--src",
            &src.display().to_string(),
            "--dst",
            &dst.display().to_string(),
            "--tools",
            &tools_str(&tools),
        ],
        &[("SCOOTIE_PUT_DST", dst.display().to_string())],
    )?;

    check!(
        dst.is_file(),
        "the artifact never landed at {}",
        dst.display()
    );
    let got = std::fs::read(&dst).expect("read dst");
    check!(
        got == payload,
        "the artifact landed truncated ({} of {} bytes)",
        got.len(),
        payload.len()
    );
    check!(
        !data.join("tiles.tar.part").exists(),
        "the partial file was left behind"
    );
    let log = log_of(&tools);
    check!(
        log.contains("rm -f"),
        "a failed attempt was not cleaned up before the retry:\n{log}"
    );
    check!(
        log.matches("cat > ").count() >= 2,
        "the transfer did not retry after the byte-count check failed:\n{log}"
    );

    ctx.step("no HTTP file server: the transfer is ssh only");
    check!(
        !log.contains("8080") && !log.to_lowercase().contains("curl"),
        "an HTTP transfer appeared in the record:\n{log}"
    );

    ctx.observe_state(
        "transfer",
        "tiles.tar",
        "ssh push, 5000 bytes, byte-count verified",
    );
    Ok(())
}

/// Cellular firewall policy: wwan0 ingress is default-dropped and the bus stays
/// on a Unix domain socket.
fn link_cellular_firewall(ctx: &mut Ctx) -> Result<(), Fail> {
    let tools = install_tools(&ctx.dir, &["ip", "udhcpd", "iptables"]);
    let sysroot = sysroot_str(ctx);

    ctx.step("the MDB's router step");
    run_ok(
        ctx,
        &tools,
        &[
            "netcfg",
            "--role",
            "mdb",
            "--sysroot",
            &sysroot,
            "--tools",
            &tools_str(&tools),
        ],
        &[],
    )?;
    let log = log_of(&tools);

    ctx.step(
        "both IP families default-drop ingress and forwarding with established replies allowed",
    );
    check!(
        log.contains("iptables-restore")
            && log.contains("ip6tables-restore")
            && log.matches(":INPUT DROP").count() == 2
            && log.matches(":FORWARD DROP").count() == 2,
        "both families need complete default-drop rules:\n{log}"
    );
    let wwan_input: Vec<&str> = log
        .lines()
        .filter(|l| l.starts_with("-A INPUT") && l.contains("wwan0"))
        .collect();
    check!(
        wwan_input
            .iter()
            .all(|l| l.ends_with("-j DROP") || l.contains("--ctstate ESTABLISHED,RELATED")),
        "a cellular ingress rule other than the reply path: {wwan_input:?}"
    );

    ctx.step("the bus is a Unix socket — there is no datastore port to expose");
    check!(
        !log.contains("6379"),
        "a datastore port rule appeared; the datastore is gone:\n{log}"
    );
    check!(
        scootie_bus::DEFAULT_SOCKET.starts_with('/'),
        "the bus's default endpoint is not a filesystem socket: {}",
        scootie_bus::DEFAULT_SOCKET
    );
    check!(
        ctx.socket.is_absolute(),
        "the running broker is not on a Unix socket: {}",
        ctx.socket.display()
    );

    ctx.observe_state("system", "wwan0-input", "DROP (reply path excepted)");
    Ok(())
}

/// `version:dbc` and `version:mdb` are populated by the folded version boot step.
fn link_version_publish(ctx: &mut Ctx) -> Result<(), Fail> {
    let tools = install_tools(&ctx.dir, &[]);
    let sysroot = fresh_sysroot(&ctx.dir);
    std::fs::create_dir_all(sysroot.join("etc")).expect("sysroot");
    std::fs::write(
        sysroot.join("etc/os-release"),
        "ID=scootie\nVERSION_ID=\"2026.10\"\nVERSION=\"2026.10-wrynose\"\n",
    )
    .expect("os-release");

    ctx.step("the MDB's boot step publishes its release metadata");
    run_ok(
        ctx,
        &tools,
        &[
            "version",
            "--role",
            "mdb",
            "--socket",
            &socket_str(ctx),
            "--sysroot",
            &sysroot.display().to_string(),
        ],
        &[],
    )?;
    let mdb = ctx
        .client
        .state_get(StateKey::VersionMdb)
        .map_err(|e| Fail::new(format!("reading version:mdb: {e}")))?;
    check!(
        mdb.get("version_id").map(|v| v.to_string()).as_deref() == Some("2026.10"),
        "version:mdb is not populated: {mdb:?}"
    );

    ctx.step("the DBC's boot step publishes the DBC's own metadata");
    run_ok(
        ctx,
        &tools,
        &[
            "version",
            "--role",
            "dbc",
            "--socket",
            &socket_str(ctx),
            "--sysroot",
            &sysroot.display().to_string(),
        ],
        &[],
    )?;
    let dbc = ctx
        .client
        .state_get(StateKey::VersionDbc)
        .map_err(|e| Fail::new(format!("reading version:dbc: {e}")))?;
    check!(
        dbc.get("version_id").map(|v| v.to_string()).as_deref() == Some("2026.10"),
        "version:dbc is not populated: {dbc:?}"
    );

    ctx.observe_state("version:mdb", "version_id", "2026.10");
    ctx.observe_state("version:dbc", "version_id", "2026.10");
    Ok(())
}

/// WireGuard interface sync: one interface per provisioned config at boot,
/// re-applied on each apply step, and deleted when its config is removed.
fn link_wireguard_sync(ctx: &mut Ctx) -> Result<(), Fail> {
    let tools = install_tools(&ctx.dir, &["ip", "udhcpd", "iptables", "wg", "wg-quick"]);
    let sysroot = fresh_sysroot(&ctx.dir);
    let wgdir = sysroot.join("data/wireguard");
    std::fs::create_dir_all(&wgdir).expect("wireguard dir");
    std::fs::write(
        wgdir.join("office.conf"),
        "[Interface]\nPrivateKey = aGVsbG8=\n",
    )
    .expect("office.conf");
    std::fs::write(
        wgdir.join("home.conf"),
        "[Interface]\nPrivateKey = d29ybGQ=\n",
    )
    .expect("home.conf");
    let dir = wgdir.display().to_string();

    ctx.step("boot on the MDB: one interface per imported config, named by the config");
    run_ok(
        ctx,
        &tools,
        &[
            "netcfg",
            "--role",
            "mdb",
            "--sysroot",
            &sysroot_str(ctx),
            "--tools",
            &tools_str(&tools),
        ],
        &[],
    )?;
    let log = log_of(&tools);
    check!(
        log.contains(&format!("wg-quick up {dir}/home.conf")),
        "the boot step did not bring `home` up from its config:\n{log}"
    );
    check!(
        log.contains(&format!("wg-quick up {dir}/office.conf")),
        "the boot step did not bring `office` up from its config:\n{log}"
    );
    wait_ifaces(&tools, &["home", "office"], Duration::from_secs(5))?;

    ctx.step("the config set changes: `site` arrives, `home` goes for good");
    std::fs::write(
        wgdir.join("site.conf"),
        "[Interface]\nPrivateKey = c2l0ZQ==\n",
    )
    .expect("site.conf");
    std::fs::remove_file(wgdir.join("home.conf")).expect("remove home.conf");

    ctx.step("the apply step runs again: `site` up, `home` deleted, `office` refreshed");
    clear_log(&tools);
    run_ok(
        ctx,
        &tools,
        &[
            "netcfg",
            "--role",
            "mdb",
            "--sysroot",
            &sysroot_str(ctx),
            "--tools",
            &tools_str(&tools),
        ],
        &[],
    )?;
    let log = log_of(&tools);
    check!(
        log.contains(&format!("wg-quick up {dir}/site.conf")),
        "the reapplied step did not bring `site` up from its config:\n{log}"
    );
    check!(
        log.contains(&format!("wg-quick down {dir}/office.conf")),
        "an already-up interface was not re-applied from its config:\n{log}"
    );
    check!(
        log.contains("ip link delete home"),
        "the interface whose config is gone was not deleted:\n{log}"
    );
    check!(
        !log.contains(&format!("wg-quick up {dir}/home.conf")),
        "the interface whose config is gone was brought back up:\n{log}"
    );
    wait_ifaces(&tools, &["office", "site"], Duration::from_secs(5))?;

    ctx.observe_state(
        "wireguard",
        "interfaces",
        "office,site from /data/wireguard; home removed with its config",
    );

    ctx.step("the DBC applies none of it: no store, no WAN, no wireguard-tools on that image");
    clear_log(&tools);
    let dbc_root = fresh_sysroot(&ctx.dir);
    run_ok(
        ctx,
        &tools,
        &[
            "netcfg",
            "--role",
            "dbc",
            "--sysroot",
            &dbc_root.display().to_string(),
            "--tools",
            &tools_str(&tools),
        ],
        &[],
    )?;
    check!(
        !log_of(&tools).contains("wg-quick") && !log_of(&tools).contains("wg "),
        "the DBC tried to configure WireGuard (WireGuard runs on the MDB):\n{}",
        log_of(&tools)
    );
    Ok(())
}

/// Wait for a line to appear in the stub record.
fn wait_log(tools: &Path, needle: &str, deadline: Duration) -> Result<(), Fail> {
    let end = Instant::now() + deadline;
    loop {
        if log_of(tools).contains(needle) {
            return Ok(());
        }
        if Instant::now() >= end {
            return Err(Fail::new(format!(
                "never saw {needle:?} within {deadline:?}; record was:\n{}",
                log_of(tools)
            )));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn no_settings() -> String {
    String::new()
}

pub static SCENARIOS: &[Scenario] = &[
    Scenario {
        id: "link-usb0-addressing",
        title: "usb0 addressing on both boards: MDB 192.168.7.1 + mirrored 192.168.9.0/24 + DHCP server, DBC 192.168.7.2",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: no_settings,
        run: link_usb0_addressing,
    },
    Scenario {
        id: "link-ppp-power-gate",
        title: "the PPP link is slaved to the dashboard's power: pppd starts and stops with dashboard-power via s6",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: no_settings,
        run: link_ppp_power_gate,
    },
    Scenario {
        id: "link-backup-routes",
        title: "backup routes: ip-up/ip-down hooks install/remove the metric-200 routes, the monitor keeps the metric-50 USB route",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: no_settings,
        run: link_backup_routes,
    },
    Scenario {
        id: "link-netcfg-ordering",
        title: "netconfig ordering: stable address first, no network-daemon wait, no usb0 wait; usb0 config is idempotent and udev-driven",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: no_settings,
        run: link_netcfg_ordering,
    },
    Scenario {
        id: "link-ssh-transfer",
        title: "data-server is gone: the artifact crosses by ssh push, byte-count-checked and moved into place",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: no_settings,
        run: link_ssh_transfer,
    },
    Scenario {
        id: "link-cellular-firewall",
        title: "the datastore is never exposed on cellular: wwan0 ingress is dropped and the bus is a Unix socket",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: no_settings,
        run: link_cellular_firewall,
    },
    Scenario {
        id: "link-version-publish",
        title: "version:dbc and version:mdb are populated by the folded version boot step",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: no_settings,
        run: link_version_publish,
    },
    Scenario {
        id: "link-wireguard-sync",
        title: "WireGuard: an interface per provisioned config, re-applied on each apply step and removed with its config",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: no_settings,
        run: link_wireguard_sync,
    },
];
