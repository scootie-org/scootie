//! `netcfg` — the boot-time network configuration step.
//!
//! Configures addresses, firewall rules, DHCP, CAN, and link parameters using
//! `ip` directly. It configures *addresses and link parameters only*: it does
//! not decide whether `usb0` is up. That decision belongs to `scootie-vehicle`'s
//! keycard gate, so raising the link here would bypass the gate. The one
//! exception is a bootstrap image that ships no vehicle service binary at all,
//! where nothing owns the gate and `netcfg` raises `usb0` itself so the board
//! stays reachable.

use crate::plan::{mdb_firewall, Plan, Role};
use crate::tools::{ip, Paths, Tools};
use crate::wireguard;

/// The binaries that own the `usb0` keycard gate, in probe order. Either binary
/// owns the gate; a bootstrap image ships neither, which is the only case where
/// `netcfg` raises `usb0` itself.
pub const VEHICLE_BINARIES: [&str; 2] = ["/usr/bin/scootie-vehicle", "/usr/bin/vehicle-service"];

pub struct Netcfg {
    pub role: Role,
    pub paths: Paths,
    pub tools: Tools,
    /// The uplink interface the MDB masquerades through.
    pub wan_iface: String,
    /// Whether `scootie-vehicle` exists on this image and therefore owns the
    /// `usb0` gate.
    pub link_owner: Option<bool>,
}

impl Netcfg {
    /// Missing optional links are tolerated; failure to establish the firewall
    /// is a boot dependency failure and must never silently enable routing.
    pub fn run(&self) -> i32 {
        let plan = Plan::for_role(self.role);
        self.stable_address(&plan);
        match self.role {
            Role::Mdb => {
                if !self.mdb(&plan) {
                    return 1;
                }
            }
            Role::Dbc => self.dbc(&plan),
        }

        // Reconcile provisioned WireGuard interfaces. Netcfg owns them because
        // it owns the addresses and routes. Run last, after the base routes
        // exist: `wg-quick up` installs the tunnel's own routes and needs the
        // table it inherits to be present.
        //
        // The MDB alone: it is the board with the persistence store and the
        // WAN, and the one whose image ships `wireguard-tools`. On the DBC this
        // would be `wg-quick: not found` on every boot.
        if self.role == Role::Mdb {
            let summary = wireguard::apply(&self.paths, &self.tools);
            if !summary.is_empty() {
                log::info!(
                    "scootie-link: wireguard: {} up, {} re-applied, {} removed",
                    summary.up,
                    summary.refreshed,
                    summary.removed
                );
            }
        }
        0
    }

    /// The stable service address, kept on `lo` while `usb0` is absent. On the
    /// DBC this is what the MDB pushes to; on the MDB it is what the DBC's
    /// configured gateway resolves to. Setting it first ensures the address
    /// the rest of the boot (and the bus's peer) uses exists before anything
    /// waits on a link.
    fn stable_address(&self, plan: &Plan) {
        // `replace` so a second apply (udev rule + boot step) is a no-op
        // instead of an EEXIST.
        self.tools.call(
            "ip",
            &ip(&[
                "addr",
                "replace",
                &format!("{}/32", plan.service_addr),
                "dev",
                "lo",
            ]),
        );
    }

    fn mdb(&self, plan: &Plan) -> bool {
        self.paths.write("/proc/sys/net/ipv4/ip_forward", "0");
        // The same complete filter policy covers both protocol families.
        // Restore commits each table atomically; repeating netcfg is idempotent.
        for (ipv6, tool) in [(false, "iptables-restore"), (true, "ip6tables-restore")] {
            let Ok(rules) = mdb_firewall(ipv6, &self.wan_iface) else {
                return false;
            };
            if !self.tools.call_input(tool, &ip(&["--wait", "5"]), &rules) {
                log::warn!("scootie-link: {tool} failed; forwarding remains disabled");
                return false;
            }
        }

        self.tools.call(
            "ip",
            &ip(&["addr", "replace", plan.usb_addr, "dev", "usb0"]),
        );
        self.tools.call(
            "ip",
            &ip(&["addr", "replace", plan.usb_second, "dev", "usb0"]),
        );

        // The link-up policy: `scootie-vehicle` owns it when it is there, and
        // `owns_gate` answers whether *this step* may raise it (the bootstrap
        // image, or an explicit `--usb0-gate netcfg`).
        if self.owns_gate() {
            self.tools.call("ip", &ip(&["link", "set", "usb0", "up"]));
        }

        // The MDB is the USB-ethernet DHCP server for the dashboard link.
        // Runtime state: the rootfs is read-only (squashfs on both boards), so
        // the lease file goes on the volatile side, where /etc/udhcpd-usb0.conf
        // points udhcpd too. scootie-early creates the directory.
        let leases = self.paths.root("/var/volatile/misc/udhcpd.leases");
        if let Some(dir) = leases.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::File::create(&leases);
        let _ = self
            .tools
            .spawn("udhcpd", &ip(&["-f", "-S", "/etc/udhcpd-usb0.conf"]));

        // CAN, 125 kbit/s, with the bus-off recovery the ECU side needs.
        self.tools.call(
            "ip",
            &ip(&[
                "link",
                "set",
                "can0",
                "type",
                "can",
                "bitrate",
                "125000",
                "restart-ms",
                "100",
            ]),
        );
        self.tools.call("ip", &ip(&["link", "set", "can0", "up"]));

        log::info!("IPv4 and IPv6 firewall installed; enabling IPv4 forwarding");
        self.paths.write("/proc/sys/net/ipv4/ip_forward", "1");
        true
    }

    fn dbc(&self, plan: &Plan) {
        // `stable_address` has already put the service address on `lo`, and
        // `usb0` is present by now whenever the MDB's gadget has carrier. When
        // it is absent the udev rule (`netcfg-iface`) configures it on
        // appearance, so polling here would only ever elapse in the absent
        // case — pure boot cost.
        if !self.paths.exists("/sys/class/net/usb0") {
            log::warn!(
                "scootie-link: usb0 absent; the udev rule will configure it when it appears"
            );
            return;
        }
        apply_iface_with(&self.paths, &self.tools, plan);
    }

    /// Whether `usb0` is ours to raise. `--usb0-gate auto` (the default) answers
    /// it from the image itself: the bootstrap image ships neither gate owner.
    fn owns_gate(&self) -> bool {
        match self.link_owner {
            Some(owner) => !owner,
            None => self.detected_owner().is_none(),
        }
    }

    /// The first gate-owning binary present on this image, if any.
    /// `scootie-vehicle` is preferred when both names are present.
    fn detected_owner(&self) -> Option<&'static str> {
        VEHICLE_BINARIES
            .iter()
            .copied()
            .find(|p| self.paths.exists(p))
    }
}

/// The udev `add` path: apply the DBC interface config now that `usb0` exists.
/// Issues the same calls as the boot step — including the resolver write — but
/// performs no role read, store lookup, or wait, so the rule works at any time,
/// before or after the boot step.
pub fn apply_iface(paths: &Paths, tools: &Tools) -> i32 {
    apply_iface_with(paths, tools, &Plan::for_role(Role::Dbc));
    0
}

/// Restore the MDB's two `usb0` addresses after the interface reappears.
/// A gadget reload drops the netdev and with it the addresses; only
/// `ip link set usb0 up` is restored elsewhere, so re-adding them is this
/// side's job. Issues only the plan's two `addr replace` calls: no link-up
/// (the keycard gate owns that), no route, no DHCP/firewall/WireGuard.
pub fn reapply_mdb(tools: &Tools) {
    let plan = Plan::for_role(Role::Mdb);
    for addr in [plan.usb_addr, plan.usb_second] {
        tools.call("ip", &ip(&["addr", "replace", addr, "dev", "usb0"]));
    }
}

/// The DBC's DNS resolvers. The rootfs is read-only, so this is written to
/// `/run`, where the image's `/etc/resolv.conf` symlink points.
const DBC_RESOLV_CONF: &str = "nameserver 1.1.1.1\nnameserver 1.0.0.1\n";

/// Write the DBC's resolver unless it already holds exactly those bytes — the
/// boot step and the udev re-apply both call this, and a rewrite would only
/// churn the file's mtime. A missing `/run` is created. Failure is logged, not
/// fatal, so a bench sysroot does not fail the step.
fn write_dbc_dns(paths: &Paths) {
    let file = paths.root("/run/resolv.conf");
    if std::fs::read_to_string(&file).ok().as_deref() == Some(DBC_RESOLV_CONF) {
        return;
    }
    let written = file
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&file, DBC_RESOLV_CONF));
    if let Err(e) = written {
        log::warn!("scootie-link: dns: {}: {e}", file.display());
    }
}

/// The shared body: link up, both addresses, the default route when the plan
/// has a gateway. `addr replace` (not `add`) makes a second apply — boot step
/// and udev rule both running — a no-op instead of an error.
///
/// DBC-only by construction: its two callers are the DBC branch of the boot
/// step and the DBC udev entry point. The resolver is written as part of the
/// same apply so both paths cover it.
fn apply_iface_with(paths: &Paths, tools: &Tools, plan: &Plan) {
    tools.call("ip", &ip(&["link", "set", "usb0", "up"]));
    tools.call(
        "ip",
        &ip(&["addr", "replace", plan.usb_addr, "dev", "usb0"]),
    );
    tools.call(
        "ip",
        &ip(&["addr", "replace", plan.usb_second, "dev", "usb0"]),
    );
    if let Some(gw) = plan.gateway {
        tools.call(
            "ip",
            &ip(&["route", "replace", "default", "via", gw, "dev", "usb0"]),
        );
    }
    write_dbc_dns(paths);
}

#[cfg(test)]
#[path = "../tests/unit/netcfg.rs"]
mod tests;
