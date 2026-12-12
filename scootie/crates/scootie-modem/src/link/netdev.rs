//! The `wwan0` netdev, route, and DNS configuration layer.
//!
//! Configures the cellular netdev using plain `ip` invocations. Every command
//! goes through [`Runner`] as an argv vector, and resolver files go through
//! [`Fs`], so exact command sequences and file outcomes are testable against a
//! temporary root without a board.
//!
//! Default-route metric is 700 (standard GSM metric).

use std::path::Path;

use crate::device::{DataSession, IpMethod, LinkDevice, ModemError};

pub mod runner;

pub use runner::{CommandOutput, Fs, RealFs, Runner, SystemRunner};

/// Where the modem's resolvers are written: `/run` is writable on both boards,
/// while the rootfs is read-only (MDB squashfs).
pub const RESOLV_CONF: &str = "/run/resolv.conf";
/// The temporary file the resolvers are written to before the rename.
pub const RESOLV_TMP: &str = "/run/resolv.conf.tmp";
/// The system resolver file, which the image installs as a symlink to
/// [`RESOLV_CONF`] on both boards.
pub const RESOLV_LINK: &str = "/etc/resolv.conf";
/// Default-route metric for cellular uplinks.
pub const ROUTE_METRIC: &str = "700";

/// `ip link`/`ip route`/`resolv.conf` driver for the modem interface.
pub struct Netdev<R: Runner, F: Fs> {
    runner: R,
    fs: F,
    applied: Option<(String, String, u8)>,
}

impl<R: Runner, F: Fs> Netdev<R, F> {
    pub fn new(runner: R, fs: F) -> Netdev<R, F> {
        Netdev {
            runner,
            fs,
            applied: None,
        }
    }

    /// Run one argv command and return its stdout; a non-zero status or a
    /// spawn failure becomes an `Io` error naming the command.
    fn run_ok(&mut self, argv: &[&str]) -> Result<String, ModemError> {
        let out = self.runner.run(argv)?;
        if !out.success() {
            let detail = if out.stderr.is_empty() {
                format!("exit {}", out.status)
            } else {
                out.stderr.clone()
            };
            return Err(ModemError::Io(format!("{}: {detail}", argv.join(" "))));
        }
        Ok(out.stdout)
    }

    /// Run one argv command whose failure cannot matter (teardown steps).
    fn run_best_effort(&mut self, argv: &[&str]) {
        if let Err(e) = self.run_ok(argv) {
            log::warn!("netdev: {e}");
        }
    }

    /// `ip -o link show dev <iface>`: also the existence check.
    fn show(&mut self, iface: &str) -> Result<String, ModemError> {
        self.run_ok(&["ip", "-o", "link", "show", "dev", iface])
    }

    /// Reads the interface before a sequence whose failures are ignored, so an
    /// absent interface is an error instead of a silent no-op.
    fn require_iface(&mut self, iface: &str) -> Result<(), ModemError> {
        if iface.is_empty() {
            return Err(ModemError::Io("empty interface name".to_string()));
        }
        self.show(iface).map(|_| ())
    }

    /// `ip route replace default ...`: via the gateway when the bearer gave
    /// one, otherwise a device route (point-to-point bearer). Both carry
    /// `ROUTE_METRIC` (700).
    fn route_default(&mut self, iface: &str, gateway: &str) -> Result<(), ModemError> {
        if gateway.is_empty() {
            self.run_ok(&[
                "ip",
                "route",
                "replace",
                "default",
                "dev",
                iface,
                "metric",
                ROUTE_METRIC,
            ])?;
        } else {
            self.run_ok(&[
                "ip",
                "route",
                "replace",
                "default",
                "via",
                gateway,
                "dev",
                iface,
                "onlink",
                "metric",
                ROUTE_METRIC,
            ])?;
        }
        Ok(())
    }

    /// Point `/etc/resolv.conf` at [`RESOLV_CONF`], replacing a stale symlink.
    /// A regular file is never clobbered.
    fn link_resolv_conf(&mut self) -> Result<(), ModemError> {
        let wanted = Path::new(RESOLV_CONF);
        match self.fs.link_target(RESOLV_LINK) {
            Ok(Some(target)) if target == wanted => return Ok(()),
            Ok(Some(_)) => self
                .fs
                .remove_file(RESOLV_LINK)
                .map_err(|e| io_err("remove stale /etc/resolv.conf", e))?,
            Ok(None) => {}
            Err(e) => return Err(io_err("read /etc/resolv.conf", e)),
        }
        self.fs
            .symlink(RESOLV_CONF, RESOLV_LINK)
            .map_err(|e| io_err("link /etc/resolv.conf", e))
    }
}

/// qmi_wwan may report operstate UNKNOWN even with carrier. Administrative UP
/// and LOWER_UP are the meaningful flags; UNKNOWN alone is not a link fault.
fn link_is_up(output: &str) -> bool {
    output.lines().any(|line| {
        line.split_whitespace().any(|token| {
            token
                .strip_prefix('<')
                .and_then(|t| t.strip_suffix('>'))
                .is_some_and(|flags| {
                    let flags: Vec<_> = flags.split(',').collect();
                    flags.contains(&"UP") && flags.contains(&"LOWER_UP")
                })
        })
    })
}

fn io_err(what: &str, e: std::io::Error) -> ModemError {
    ModemError::Io(format!("{what}: {e}"))
}

impl<R: Runner, F: Fs> LinkDevice for Netdev<R, F> {
    fn is_up(&mut self, iface: &str) -> bool {
        if iface.is_empty() {
            return false;
        }
        match self.show(iface) {
            Ok(output) => link_is_up(&output),
            Err(e) => {
                log::debug!("netdev: interface {iface} not up: {e}");
                false
            }
        }
    }

    fn bring_up_session(&mut self, iface: &str, session: &DataSession) -> Result<(), ModemError> {
        // SIM7100 QMI bearers provide static addressing. Never treat a DHCP,
        // PPP, or missing method as a successful static configuration.
        if session.method != IpMethod::Static {
            return Err(ModemError::Io(format!(
                "unsupported bearer IP method {:?}",
                session.method
            )));
        }
        if iface.is_empty()
            || iface.len() > 15
            || !iface
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
            || (!session.iface.is_empty() && session.iface != iface)
        {
            return Err(ModemError::Io(
                "invalid or mismatched bearer interface".into(),
            ));
        }
        let address = session
            .addr
            .parse::<std::net::Ipv4Addr>()
            .map_err(|_| ModemError::Io("missing or invalid static bearer address".into()))?;
        if address.is_unspecified() || address.is_multicast() || address.is_broadcast() {
            return Err(ModemError::Io("invalid static bearer address".into()));
        }
        if session.mtu.is_some_and(|mtu| !(68..=65535).contains(&mtu)) {
            return Err(ModemError::Io("invalid bearer MTU".into()));
        }
        if !session.addr.is_empty() && session.prefix > 32 {
            return Err(ModemError::Io(format!(
                "invalid IPv4 prefix {} for {}",
                session.prefix, session.addr
            )));
        }
        if let Some(mtu) = session.mtu {
            self.run_ok(&["ip", "link", "set", "dev", iface, "mtu", &mtu.to_string()])?;
        }
        self.run_ok(&["ip", "link", "set", iface, "up"])?;
        if !session.addr.is_empty() {
            let identity = (iface.to_string(), session.addr.clone(), session.prefix);
            if self.applied.as_ref() != Some(&identity) {
                // A new bearer address must replace the old one, including
                // stale addresses inherited from a previous process/session.
                self.run_ok(&["ip", "-4", "addr", "flush", "dev", iface])?;
            }
            let addr = format!("{}/{}", session.addr, session.prefix);
            self.run_ok(&["ip", "-4", "addr", "replace", &addr, "dev", iface])?;
            self.applied = Some(identity);
        }
        self.route_default(iface, &session.gateway)
    }

    fn teardown(&mut self, iface: &str) -> Result<(), ModemError> {
        // The route removal and address flush are expected to fail when the
        // session is already gone; without this read an absent interface would
        // look like a successful teardown.
        self.require_iface(iface)?;
        self.run_best_effort(&["ip", "route", "del", "default", "dev", iface]);
        self.run_best_effort(&["ip", "-4", "addr", "flush", "dev", iface]);
        self.run_ok(&["ip", "link", "set", iface, "down"])?;
        self.applied = None;
        Ok(())
    }

    fn set_dns(&mut self, _iface: &str, servers: &[String]) -> Result<(), ModemError> {
        for server in servers {
            if server.is_empty() || server.split_whitespace().count() != 1 {
                return Err(ModemError::Io(format!("invalid nameserver {server:?}")));
            }
        }
        // A regular file is somebody else's resolver configuration: refuse
        // before writing anything, so the refusal has no side effect.
        if self.fs.is_regular_file(RESOLV_LINK) {
            log::warn!("netdev: {RESOLV_LINK} is a regular file; refusing to replace it");
            return Err(ModemError::Io(format!(
                "{RESOLV_LINK} is a regular file; refusing to replace it"
            )));
        }
        if let Err(e) = self.fs.link_target(RESOLV_LINK) {
            log::warn!("netdev: {RESOLV_LINK} is not a symlink; refusing to replace it: {e}");
            return Err(io_err("read /etc/resolv.conf", e));
        }
        let mut content = String::new();
        for server in servers {
            content.push_str("nameserver ");
            content.push_str(server);
            content.push('\n');
        }
        self.fs
            .write(RESOLV_TMP, &content)
            .map_err(|e| io_err("write resolv.conf", e))?;
        self.fs
            .rename(RESOLV_TMP, RESOLV_CONF)
            .map_err(|e| io_err("install resolv.conf", e))?;
        self.link_resolv_conf()
    }
}

#[cfg(test)]
#[path = "../../tests/unit/link/netdev.rs"]
mod tests;
