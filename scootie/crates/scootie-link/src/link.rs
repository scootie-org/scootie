//! The PPP backup link and its routes.
//!
//! Two subcommands live here:
//!
//! * `manage` — watches dashboard power and controls the existing pppd
//!   service through s6. s6 owns process lifetime, restart holdoff and shutdown;
//!   bus reconnections do not stop the serial link.
//! * `link-route` — the `ip-up.d`/`ip-down.d` hook that installs and removes
//!   the metric-200 backup routes, driven by pppd's environment or positional
//!   arguments.
//!
//! ### The link's bus interface (declared, `system` hash)
//!
//! | field | direction | values |
//! |---|---|---|
//! | `dashboard-power` | in — written by `scootie-vehicle` (it owns the GPIO) | `on` \| `off` |
//! | `ppp-link` | out — written by this unit | `started` \| `stopped` |
//!
//! `dashboard-power` and `ppp-link` are fields of the registry's `system` key
//! (`scootie/schema/state-keys.capnp`), which already carries the sibling
//! `usb0-gate` decision. `scootie-vehicle` is the other side of that edge, and
//! it is what this unit needs the other units to honour.

use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use scootie_bus::broker::Val;
use scootie_bus::client::{Client, Notification};
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::sys::install_shutdown_stop;
use scootie_bus::StopHandle;

use crate::plan::{Plan, Role};
use crate::tools::{ppp_param, Paths, Tools};
use crate::version::Version;

/// `system.dashboard-power` — the input edge.
pub const FIELD_DASHBOARD_POWER: &str = "dashboard-power";
/// `system.ppp-link` — the link's own observable state.
pub const FIELD_PPP_LINK: &str = "ppp-link";

/// Reconnect cadence when the bus drops. A bus error is treated as transient:
/// reconnect, re-subscribe, and continue rather than crash-looping while the
/// peer board is unavailable. Same 200 ms → 5 s ladder as `scootie-ui`'s reader.
const RECONNECT_START: Duration = Duration::from_millis(200);
const RECONNECT_MAX: Duration = Duration::from_secs(5);

pub struct Manage {
    pub role: Role,
    pub socket: PathBuf,
    pub paths: Paths,
    /// The route monitor's poll interval (default: 2 s).
    pub interval: Duration,
    /// How `pppd` is started. On the MDB it is **slaved to the DBC's power**:
    /// auto-starting it would leave pppd holding the UART open while the
    /// dashboard is unpowered, whose dead TX line reads as a permanent break
    /// and triggers periodic i.MX UART "RX flood" soft resets. On the DBC
    /// the link is started at boot and stays up.
    pub pppd: PppdMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PppdMode {
    /// Start and stop alongside `system.dashboard-power` (the MDB).
    Gated,
    /// Start at boot and keep running (the DBC).
    Always,
}

impl PppdMode {
    pub fn parse(s: &str) -> Option<PppdMode> {
        match s {
            "gated" => Some(PppdMode::Gated),
            "always" => Some(PppdMode::Always),
            _ => None,
        }
    }
}

/// Why one bus session ended. `subscribed` says the session got its
/// subscriptions in place before it dropped, so the reconnect ladder restarts
/// at its floor after a real outage instead of inheriting the backoff of a
/// boot-time race.
struct SessionEnd {
    subscribed: bool,
    reason: String,
}

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

impl Manage {
    pub fn run(&self) -> i32 {
        let stop = match StopHandle::new() {
            Ok(s) => s,
            Err(e) => {
                log::error!("scootie-link: failed to create shutdown handle: {e}");
                return 1;
            }
        };
        let (sig_ok, _shutdown_guard) = install_shutdown_stop(&SHUTDOWN, &stop);
        if !sig_ok {
            log::warn!("scootie-link: failed to install SIGTERM/SIGINT handlers");
        }
        self.run_with_stop(stop)
    }

    pub fn run_with_stop(&self, stop: StopHandle) -> i32 {
        // Route reachability is independent of the dashboard power watcher.
        let monitor = Monitor {
            plan: Plan::for_role(self.role),
            paths: Paths::new(self.paths.tools.clone(), self.paths.sysroot.clone()),
            tools: Tools::new(self.paths.tools.clone()),
            interval: self.interval,
            once: false,
            probe_addr: None,
        };
        let monitor_stop = stop.clone();
        let monitor_thread = std::thread::spawn(move || monitor.run_with_stop(monitor_stop));

        let ppp = PppService::new(&self.paths);
        // DBC starts even before the peer broker becomes available. MDB stays
        // down until dashboard power is known; the service is absent from the
        // automatic s6-rc boot bundle on both boards.
        ppp.set_desired(self.pppd == PppdMode::Always);
        let mut observer_thread: Option<JoinHandle<()>> = None;

        // A bus session is retried until shutdown: while the peer board is away
        // the bridge closes every client it cannot relay, and exiting on that
        // would crash-loop under s6. `pppd` is *not* torn down on a bus loss:
        // s6 owns the process; the next session reconciles current power.
        let mut backoff = RECONNECT_START;
        while !stop.is_stopped() {
            match self.session(&ppp, &mut observer_thread, &stop) {
                Ok(()) => break,
                Err(end) => {
                    if stop.is_stopped() {
                        break;
                    }
                    if end.subscribed {
                        backoff = RECONNECT_START;
                    }
                    log::warn!(
                        "scootie-link: bus session ended ({}) — retrying in {backoff:?}",
                        end.reason
                    );
                }
            }
            if stop.wait_timeout(backoff) {
                break;
            }
            backoff = (backoff * 2).min(RECONNECT_MAX);
        }

        stop.stop();
        let _ = monitor_thread.join();
        if let Some(handle) = observer_thread {
            let _ = handle.join();
        }
        0
    }

    /// One bus session: connect, subscribe, apply the current state, then serve
    /// notifications until the bus drops or `stop` is triggered. Re-subscription
    /// on every reconnect is the contract — subscription state does not survive
    /// the connection.
    fn session(
        &self,
        ppp: &PppService,
        observer_thread: &mut Option<JoinHandle<()>>,
        stop: &StopHandle,
    ) -> Result<(), SessionEnd> {
        log::debug!("connecting link manager to broker");
        let mut client = Client::connect(&self.socket).map_err(|e| SessionEnd {
            subscribed: false,
            reason: format!("cannot reach the bus at {}: {e}", self.socket.display()),
        })?;
        client
            .state_subscribe(StateKey::System, FIELD_DASHBOARD_POWER)
            .map_err(|e| SessionEnd {
                subscribed: false,
                reason: format!("subscribing to {FIELD_DASHBOARD_POWER}: {e}"),
            })?;

        // Publish or refresh the version key at every session start (initial
        // connect and every reconnect), so a bus restart that lost the state,
        // or a stale key from a previous release, is repaired by the running
        // link rather than waiting for the next boot. An identical key is not
        // rewritten. A failure here is logged and retried on the next
        // reconnect.
        let version = Version {
            role: self.role,
            socket: self.socket.clone(),
            paths: Paths::new(self.paths.tools.clone(), self.paths.sysroot.clone()),
        };
        match version.publish_if_changed(&mut client) {
            Ok(true) => log::warn!(
                "scootie-link: published {} on session start",
                scootie_bus::state_key_wire(version.key())
            ),
            Ok(false) => {}
            Err(e) => log::warn!(
                "scootie-link: version publish for {} skipped: {e}",
                scootie_bus::state_key_wire(version.key())
            ),
        }

        // Reconcile the current dashboard power after each bus reconnect.
        // The independent status publisher observes what s6 actually runs.
        let initial = match self.pppd {
            PppdMode::Always => Some("on".to_string()),
            PppdMode::Gated => client
                .state_get(StateKey::System)
                .ok()
                .and_then(|h| h.get(FIELD_DASHBOARD_POWER).map(|v| v.to_string())),
        };
        ppp.apply(initial.as_deref());
        // The first published state also signals that the power watcher is
        // subscribed. Start the independent observer only after that point; PPP
        // itself already starts before the broker on DBC.
        if observer_thread.is_none() {
            let observed = PppService::new(&self.paths);
            let socket = self.socket.clone();
            let obs_stop = stop.clone();
            *observer_thread = Some(std::thread::spawn(move || {
                observed.publish_observed(&socket, &obs_stop);
            }));
        }

        while !stop.is_stopped() {
            match client.next_notification_interruptible(stop.raw_fd()) {
                Ok(None) => return Ok(()),
                Ok(Some(Notification::StateDelta {
                    key: StateKey::System,
                    changed,
                })) => {
                    if self.pppd == PppdMode::Always {
                        continue;
                    }
                    if let Some((_, v)) = changed.iter().find(|(n, _)| n == FIELD_DASHBOARD_POWER) {
                        ppp.apply(Some(&v.to_string()));
                    }
                }
                Ok(Some(_)) => {}
                Err(scootie_bus::BusError::Idle) => continue,
                Err(e) => {
                    return Err(SessionEnd {
                        subscribed: true,
                        reason: format!("bus read failed: {e}"),
                    })
                }
            }
        }
        Ok(())
    }
}

/// Native supervisor control; it owns no child, retry loop or desired-state
/// cache. The shipped s6 finish scripts provide restart pacing and cleanup.
pub struct PppService {
    tools: Tools,
    service: PathBuf,
}

impl PppService {
    pub fn new(paths: &Paths) -> Self {
        Self {
            tools: Tools::new(paths.tools.clone()),
            service: paths.root("/run/service/scootie-ppp"),
        }
    }

    pub fn set_desired(&self, want: bool) -> bool {
        self.tools.call(
            "s6-svc",
            &[
                if want { "-U" } else { "-D" }.into(),
                self.service.to_string_lossy().into_owned(),
            ],
        )
    }

    fn apply(&self, power: Option<&str>) {
        self.set_desired(matches!(power, Some("on") | Some("1") | Some("true")));
    }

    /// Report the supervised process by reading `<service>/supervise/status`
    /// directly in-process (zero `s6-svstat` subprocess forks), never the
    /// requested power state.
    pub fn observed(&self) -> &'static str {
        let status_path = self.service.join("supervise/status");
        match std::fs::read(&status_path) {
            Ok(buf) if parse_s6_status_up(&buf) => "started",
            _ => "stopped",
        }
    }

    /// One publisher owns the field, independent of the bus power watcher.
    /// Pushes `FIELD_PPP_LINK` only when observed state changes (or after a
    /// broker reconnect), with zero steady-state broker RPCs or subprocess forks.
    fn publish_observed(&self, socket: &Path, stop: &StopHandle) {
        let mut client: Option<Client> = None;
        let mut previous: Option<&'static str> = None;
        let mut published: Option<&'static str> = None;
        while !stop.is_stopped() {
            let state = self.observed();
            if previous != Some(state) {
                log::info!("PPP link {state}");
                previous = Some(state);
            }
            if let Some(fd) = client.as_ref().and_then(Client::raw_fd) {
                if peer_socket_closed(fd) {
                    client = None;
                    published = None;
                }
            }
            if published != Some(state) {
                if client.is_none() {
                    client = Client::connect(socket).ok();
                }
                if let Some(bus) = client.as_mut() {
                    match bus.state_push(
                        StateKey::System,
                        &[(FIELD_PPP_LINK.into(), Val::Text(state.into()))],
                    ) {
                        Ok(_) => published = Some(state),
                        Err(_) => {
                            client = None;
                            published = None;
                        }
                    }
                }
            }
            if stop.wait_timeout(Duration::from_secs(1)) {
                break;
            }
        }
    }
}

/// Parse a skarnet s6 `supervise/status` binary file (43 bytes since s6 2.11,
/// 35 bytes in older s6) and return whether the service is up
/// (`pid != 0 && !flagfinishing`), matching `s6-svstat -o up`.
fn parse_s6_status_up(buf: &[u8]) -> bool {
    let flags = match buf.len() {
        43 => buf[42],
        35 => buf[34],
        _ => return false,
    };
    let pid = u64::from_be_bytes([
        buf[24], buf[25], buf[26], buf[27], buf[28], buf[29], buf[30], buf[31],
    ]);
    let flag_finishing = (flags & 0x02) != 0;
    pid != 0 && !flag_finishing
}

/// Non-blocking check whether an idle broker client socket has been closed by
/// a broker restart (making it readable/EOF or hung up).
fn peer_socket_closed(fd: RawFd) -> bool {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `pfd` is a valid single pollfd entry.
    let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
    rc > 0 && (pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0
}

/// Closed port (`DISCARD`) probed with a non-blocking TCP connect to verify
/// L2/L3 USB peer reachability in-process: the peer kernel answers immediately
/// with TCP `RST` (`ConnectionRefused`) without forking or logging in Dropbear.
const PEER_PROBE_PORT: u16 = 9;
/// Timeout for the in-process non-blocking TCP reachability probe.
const PEER_PROBE_TIMEOUT: Duration = Duration::from_secs(1);

/// Snapshot of `usb0` sysfs attributes read in-process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct IfaceSnapshot {
    present: bool,
    ifindex: Option<u32>,
    link_up: bool,
}

impl IfaceSnapshot {
    fn read(paths: &Paths) -> Self {
        if !paths.exists("/sys/class/net/usb0") {
            return Self::default();
        }
        let ifindex = std::fs::read_to_string(paths.root("/sys/class/net/usb0/ifindex"))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok());
        let carrier_down = std::fs::read_to_string(paths.root("/sys/class/net/usb0/carrier"))
            .ok()
            .is_some_and(|s| s.trim() == "0");
        let oper_down = std::fs::read_to_string(paths.root("/sys/class/net/usb0/operstate"))
            .ok()
            .is_some_and(|s| matches!(s.trim(), "down" | "notpresent" | "lowerlayerdown"));
        Self {
            present: true,
            ifindex,
            link_up: !carrier_down && !oper_down,
        }
    }
}

/// Non-blocking `AF_NETLINK` (`NETLINK_ROUTE`, `RTMGRP_LINK | RTMGRP_IPV4_ROUTE`)
/// watcher that wakes [`Monitor`] immediately on `usb0` flaps or route changes.
struct NetlinkRouteWatcher {
    fd: OwnedFd,
}

impl NetlinkRouteWatcher {
    fn open() -> Option<Self> {
        // SAFETY: valid netlink socket parameters.
        let fd = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                libc::NETLINK_ROUTE,
            )
        };
        if fd < 0 {
            return None;
        }
        // SAFETY: `fd` is a newly created valid socket descriptor.
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        addr.nl_pid = 0;
        addr.nl_groups = (libc::RTMGRP_LINK | libc::RTMGRP_IPV4_ROUTE) as u32;
        // SAFETY: `addr` is a properly initialized `sockaddr_nl`.
        let rc = unsafe {
            libc::bind(
                owned.as_raw_fd(),
                (&addr as *const libc::sockaddr_nl).cast::<libc::sockaddr>(),
                std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            return None;
        }
        Some(Self { fd: owned })
    }

    /// Drain all pending netlink route/link notifications; returns `true` when
    /// any `RTM_NEWLINK`, `RTM_DELLINK`, or `RTM_DELROUTE` event (or kernel
    /// `ENOBUFS` overflow) was observed.
    fn drain_events(&self) -> bool {
        let mut relevant = false;
        let mut buf = [0u8; 8192];
        loop {
            // SAFETY: `buf` is valid writable memory of `buf.len()` bytes.
            let n = unsafe {
                libc::recv(
                    self.fd.as_raw_fd(),
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    buf.len(),
                    libc::MSG_DONTWAIT,
                )
            };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::ENOBUFS) {
                    // Kernel dropped netlink messages; conservatively re-verify.
                    relevant = true;
                    continue;
                }
                break;
            }
            if n == 0 {
                break;
            }
            if netlink_has_route_or_link_event(&buf[..n as usize]) {
                relevant = true;
            }
        }
        relevant
    }

    /// Sleep up to `timeout`, waking early if a netlink link/route event
    /// arrives or `stop` is triggered. Returns `true` when stopped.
    fn wait(&self, timeout: Duration, stop: &StopHandle) -> bool {
        if stop.is_stopped() {
            return true;
        }
        let deadline = Instant::now() + timeout;
        loop {
            if stop.is_stopped() {
                return true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            let wait_ms = left.as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
            let mut pfds = [
                libc::pollfd {
                    fd: self.fd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: stop.raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: `pfds` is a valid 2-element pollfd array.
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, wait_ms) };
            if rc > 0 {
                let stop_active = libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL;
                return (pfds[1].revents & stop_active) != 0 || stop.is_stopped();
            }
            if rc == 0 {
                return stop.is_stopped();
            }
            if std::io::Error::last_os_error().kind() != ErrorKind::Interrupted {
                return stop.is_stopped();
            }
        }
    }
}

/// Inspect a raw netlink message buffer for `RTM_NEWLINK`, `RTM_DELLINK`, or
/// `RTM_DELROUTE` headers.
fn netlink_has_route_or_link_event(buf: &[u8]) -> bool {
    let hdr_len = std::mem::size_of::<libc::nlmsghdr>();
    let mut offset = 0usize;
    while offset + hdr_len <= buf.len() {
        // SAFETY: `offset + hdr_len <= buf.len()`, using unaligned read.
        let hdr: libc::nlmsghdr =
            unsafe { std::ptr::read_unaligned(buf.as_ptr().add(offset).cast::<libc::nlmsghdr>()) };
        let msg_len = hdr.nlmsg_len as usize;
        if msg_len < hdr_len || offset + msg_len > buf.len() {
            break;
        }
        if matches!(
            hdr.nlmsg_type,
            libc::RTM_NEWLINK | libc::RTM_DELLINK | libc::RTM_DELROUTE
        ) {
            return true;
        }
        // NLMSG_ALIGN(len) = (len + 3) & !3
        let aligned = (msg_len + 3) & !3;
        offset = match offset.checked_add(aligned) {
            Some(next) if next > offset => next,
            _ => break,
        };
    }
    false
}

/// In-process TCP reachability check for `peer_ip:port` without spawning `ping`.
/// Both `Ok` (SYN-ACK) and `ConnectionRefused` (RST) prove the peer host IP
/// stack actively answered over `usb0`.
fn probe_tcp_addr(addr: SocketAddr, timeout: Duration) -> bool {
    match TcpStream::connect_timeout(&addr, timeout) {
        Ok(_) => true,
        Err(e) => e.kind() == ErrorKind::ConnectionRefused,
    }
}

fn probe_tcp_reachable(peer_ip: &str, port: u16, timeout: Duration) -> bool {
    let Ok(ip) = peer_ip.parse::<IpAddr>() else {
        return false;
    };
    probe_tcp_addr(SocketAddr::new(ip, port), timeout)
}

/// Mutable state maintained across [`Monitor`] passes.
#[derive(Default)]
struct MonitorState {
    installed: bool,
    last_snap: IfaceSnapshot,
    initialized: bool,
}

/// The route monitor: while `usb0` is up and the peer answers, reach the
/// peer's service address over the second subnet at metric 50 — better than
/// the PPP fallback's metric 200. The route is removed again the moment the
/// peer stops answering, so a dead USB link never black-holes traffic to the
/// MDB.
///
/// Driven by an `AF_NETLINK` (`RTMGRP_LINK | RTMGRP_IPV4_ROUTE`) socket plus
/// sysfs `ifindex`/`carrier`/`operstate` checks and an in-process non-blocking
/// TCP connect probe (zero `ping` subprocess forks). Any `usb0` flap or kernel
/// route deletion invalidates the cached `installed` state so the metric-50
/// route is always verified and reinstalled.
pub struct Monitor {
    pub plan: Plan,
    pub paths: Paths,
    pub tools: Tools,
    pub interval: Duration,
    /// Run one pass, then stop (`--once`).
    pub once: bool,
    /// Optional TCP probe target override (`ip:port`), used by host tests.
    pub probe_addr: Option<SocketAddr>,
}

impl Monitor {
    pub fn run(&self) -> i32 {
        let stop = match StopHandle::new() {
            Ok(s) => s,
            Err(e) => {
                log::error!("scootie-link: failed to create shutdown handle: {e}");
                return 1;
            }
        };
        let _shutdown_guard = (!self.once).then(|| install_shutdown_stop(&SHUTDOWN, &stop));
        self.run_with_stop(stop)
    }

    pub fn run_with_stop(&self, stop: StopHandle) -> i32 {
        let netlink = NetlinkRouteWatcher::open();
        let mut state = MonitorState::default();
        while !stop.is_stopped() {
            let nl_event = netlink
                .as_ref()
                .is_some_and(NetlinkRouteWatcher::drain_events);
            self.step(&mut state, nl_event, |peer| match self.probe_addr {
                Some(addr) => probe_tcp_addr(addr, PEER_PROBE_TIMEOUT),
                None => probe_tcp_reachable(peer, PEER_PROBE_PORT, PEER_PROBE_TIMEOUT),
            });
            if self.once || stop.is_stopped() {
                return 0;
            }
            let stopped = match &netlink {
                Some(nl) => nl.wait(self.interval, &stop),
                None => stop.wait_timeout(self.interval),
            };
            if stopped {
                break;
            }
        }
        0
    }

    fn step(&self, state: &mut MonitorState, nl_event: bool, mut probe: impl FnMut(&str) -> bool) {
        let snap = IfaceSnapshot::read(&self.paths);
        let iface_changed = !state.initialized || snap != state.last_snap;
        state.initialized = true;
        state.last_snap = snap;

        let needs_reverify = nl_event || iface_changed;
        let reachable = snap.link_up && probe(self.plan.usb_peer_second);
        if reachable && (!state.installed || needs_reverify) {
            let mut args = vec!["route".to_string(), "replace".to_string()];
            args.extend(self.plan.monitor_route());
            if self.tools.call("ip", &args) {
                log::info!("USB peer reachable; preferred route installed");
                state.installed = true;
            } else {
                log::warn!("USB peer reachable, but ip route replace failed; will retry");
                state.installed = false;
            }
        } else if !reachable && state.installed {
            let mut args = vec!["route".to_string(), "del".to_string()];
            args.extend(self.plan.monitor_route());
            self.tools.call("ip", &args);
            log::info!("USB peer unavailable; preferred route removal requested");
            state.installed = false;
        }
    }
}

/// The pppd `ip-up`/`ip-down` hook. pppd passes the link's parameters in the
/// environment, with positional fallbacks accepted so the hook can be driven
/// from either interface.
pub fn link_route(up: bool, tools: &Tools, positional: &[String]) -> i32 {
    let iface = ppp_param("PPP_IFACE", positional.first());
    let local = ppp_param("PPP_LOCAL", positional.get(3));
    let remote = ppp_param("PPP_REMOTE", positional.get(4));
    if iface.is_empty() || local.is_empty() || remote.is_empty() {
        return 0;
    }
    let plan = match Plan::from_ppp_local(&local) {
        Some(p) => p,
        None => return 0,
    };
    for route in plan.ppp_backup_routes(&iface, &remote) {
        let mut args = vec![
            "route".to_string(),
            if up { "replace" } else { "del" }.to_string(),
        ];
        args.extend(route);
        tools.call("ip", &args);
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;

    fn make_s6_status_43(pid: u64, flags: u8) -> [u8; 43] {
        let mut buf = [0u8; 43];
        buf[24..32].copy_from_slice(&pid.to_be_bytes());
        buf[42] = flags;
        buf
    }

    fn make_s6_status_35(pid: u64, flags: u8) -> [u8; 35] {
        let mut buf = [0u8; 35];
        buf[24..32].copy_from_slice(&pid.to_be_bytes());
        buf[34] = flags;
        buf
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("scootie-link-unit-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_stub(dir: &Path, name: &str, body: &str) {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        let tmp = dir.join(format!(".{name}.tmp"));
        std::fs::write(&tmp, body).unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(std::process::Command::new("cp")
            .arg(&tmp)
            .arg(&path)
            .status()
            .unwrap()
            .success());
        std::fs::remove_file(tmp).unwrap();
    }

    #[test]
    fn parse_s6_status_up_matches_43_and_35_byte_layouts() {
        // 43-byte s6 2.11+ format: up iff pid != 0 && !flagfinishing (bit 1).
        assert!(parse_s6_status_up(&make_s6_status_43(1234, 0x00)));
        assert!(parse_s6_status_up(&make_s6_status_43(1234, 0x08))); // wantup
        assert!(!parse_s6_status_up(&make_s6_status_43(1234, 0x02))); // finishing
        assert!(!parse_s6_status_up(&make_s6_status_43(0, 0x00))); // down

        // 35-byte older s6 format.
        assert!(parse_s6_status_up(&make_s6_status_35(42, 0x00)));
        assert!(!parse_s6_status_up(&make_s6_status_35(42, 0x02)));
        assert!(!parse_s6_status_up(&make_s6_status_35(0, 0x00)));

        // Truncated or unexpected length is stopped.
        assert!(!parse_s6_status_up(&[]));
        assert!(!parse_s6_status_up(&[0xff; 20]));
    }

    #[test]
    fn ppp_service_observed_reads_status_file_without_s6_svstat() {
        let root = temp_dir("ppp-status");
        let tools = root.join("tools");
        let status_file = root.join("run/service/scootie-ppp/supervise/status");
        std::fs::create_dir_all(status_file.parent().unwrap()).unwrap();
        let svstat_log = root.join("svstat.log");
        write_stub(
            &tools,
            "s6-svstat",
            &format!(
                "#!/bin/sh\necho forked >> '{}'\necho true\n",
                svstat_log.display()
            ),
        );
        let ppp = PppService::new(&Paths::new(Some(tools), root.clone()));

        assert_eq!(ppp.observed(), "stopped");
        std::fs::write(&status_file, make_s6_status_43(777, 0x08)).unwrap();
        assert_eq!(ppp.observed(), "started");
        std::fs::write(&status_file, make_s6_status_43(777, 0x02)).unwrap();
        assert_eq!(ppp.observed(), "stopped");
        std::fs::write(&status_file, make_s6_status_43(0, 0x00)).unwrap();
        assert_eq!(ppp.observed(), "stopped");
        assert!(!svstat_log.exists(), "observed() must not fork s6-svstat");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn monitor_reinstalls_route_after_usb0_flap_and_checks_ip_status() {
        let root = temp_dir("monitor-flap");
        let tools = root.join("tools");
        let usb0 = root.join("sys/class/net/usb0");
        std::fs::create_dir_all(&usb0).unwrap();
        std::fs::write(usb0.join("ifindex"), "3\n").unwrap();
        std::fs::write(usb0.join("carrier"), "1\n").unwrap();
        std::fs::write(usb0.join("operstate"), "up\n").unwrap();

        let ip_log = root.join("ip.log");
        let fail_flag = root.join("fail-ip");
        std::fs::write(&fail_flag, "1").unwrap();
        write_stub(
            &tools,
            "ip",
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ -f '{}' ]; then exit 1; fi\nexit 0\n",
                ip_log.display(),
                fail_flag.display()
            ),
        );

        let monitor = Monitor {
            plan: Plan::for_role(Role::Dbc),
            paths: Paths::new(Some(tools.clone()), root.clone()),
            tools: Tools::new(Some(tools)),
            interval: Duration::from_millis(50),
            once: true,
            probe_addr: None,
        };
        let mut state = MonitorState::default();

        // First attempt: `ip route replace` fails -> must NOT mark installed.
        monitor.step(&mut state, false, |_| true);
        assert!(
            !state.installed,
            "failed ip route replace must not mark installed"
        );

        // Second attempt: `ip route replace` succeeds -> installed becomes true.
        std::fs::remove_file(&fail_flag).unwrap();
        monitor.step(&mut state, false, |_| true);
        assert!(state.installed);

        // Steady state with no event or flap -> no redundant `ip route replace`.
        let count_after_install = std::fs::read_to_string(&ip_log).unwrap().lines().count();
        monitor.step(&mut state, false, |_| true);
        assert_eq!(
            std::fs::read_to_string(&ip_log).unwrap().lines().count(),
            count_after_install
        );

        // Fast usb0 flap changes ifindex (3 -> 4) -> invalidates installed and reinstalls!
        std::fs::write(usb0.join("ifindex"), "4\n").unwrap();
        monitor.step(&mut state, false, |_| true);
        assert!(state.installed);
        assert_eq!(
            std::fs::read_to_string(&ip_log).unwrap().lines().count(),
            count_after_install + 1,
            "ifindex change must reinstall metric-50 route"
        );

        // Netlink RTM_DELROUTE event invalidates installed and reinstalls!
        monitor.step(&mut state, true, |_| true);
        assert!(state.installed);
        assert_eq!(
            std::fs::read_to_string(&ip_log).unwrap().lines().count(),
            count_after_install + 2,
            "netlink route/link event must reinstall metric-50 route"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tcp_probe_accepts_listening_and_refused_loopback_ports() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(probe_tcp_reachable(
            "127.0.0.1",
            port,
            Duration::from_millis(200)
        ));
        drop(listener);
        // Closed loopback port answers RST (ConnectionRefused) -> peer IP stack is reachable!
        assert!(probe_tcp_reachable(
            "127.0.0.1",
            port,
            Duration::from_millis(200)
        ));
        // Invalid IP is not reachable.
        assert!(!probe_tcp_reachable(
            "not-an-ip",
            port,
            Duration::from_millis(50)
        ));
        // Default probe targets closed port 9 (DISCARD), not SSH port 22.
        assert_eq!(PEER_PROBE_PORT, 9);
    }

    #[test]
    fn manage_exits_cleanly_and_joins_workers_on_stop() {
        use scootie_bus::broker::{self, Broker};
        use scootie_bus::settings::Schema;
        use std::sync::Arc;

        let root = temp_dir("manage-stop");
        let tools = root.join("tools");
        write_stub(&tools, "s6-svc", "#!/bin/sh\nexit 0\n");
        write_stub(&tools, "ip", "#!/bin/sh\nexit 0\n");

        let sock = root.join("bus.sock");
        let broker = Arc::new(Broker::new(Schema::load(), root.join("settings.toml")));
        broker.seed_settings().unwrap();
        let listener = broker::bind(&sock).unwrap();
        let srv_stop = StopHandle::new().unwrap();
        let srv_stop_bg = srv_stop.clone();
        let srv_handle = std::thread::spawn(move || {
            let _ = broker::serve_listeners(broker, Some(listener), None, srv_stop_bg);
        });

        let stop = StopHandle::new().unwrap();
        let stopper = stop.clone();
        let manage = Manage {
            role: Role::Mdb,
            socket: sock,
            paths: Paths::new(Some(tools), root.clone()),
            interval: Duration::from_secs(30),
            pppd: PppdMode::Gated,
        };

        let trigger = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            stopper.stop();
        });

        let started = Instant::now();
        let code = manage.run_with_stop(stop);
        let elapsed = started.elapsed();
        trigger.join().unwrap();

        assert_eq!(code, 0);
        assert!(
            elapsed < Duration::from_secs(2),
            "Manage::run_with_stop must exit promptly on stop (took {elapsed:?})"
        );

        srv_stop.stop();
        let _ = srv_handle.join();
        let _ = std::fs::remove_dir_all(&root);
    }
}
