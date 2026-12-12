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

use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::Duration;

use scootie_bus::broker::Val;
use scootie_bus::client::{Client, Notification};
use scootie_bus::state_keys_capnp::StateKey;

use crate::plan::{Plan, Role};
use crate::tools::{ip, ppp_param, Paths, Tools};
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

impl Manage {
    pub fn run(&self) -> i32 {
        // Route reachability is independent of the dashboard power watcher.
        let monitor = Monitor {
            plan: Plan::for_role(self.role),
            paths: Paths::new(self.paths.tools.clone(), self.paths.sysroot.clone()),
            tools: Tools::new(self.paths.tools.clone()),
            interval: self.interval,
            once: false,
        };
        let _monitor_thread = std::thread::spawn(move || monitor.run());

        let ppp = PppService::new(&self.paths);
        // DBC starts even before the peer broker becomes available. MDB stays
        // down until dashboard power is known; the service is absent from the
        // automatic s6-rc boot bundle on both boards.
        ppp.set_desired(self.pppd == PppdMode::Always);
        let mut observing = false;

        // A bus session is retried forever: while the peer board is away the
        // bridge closes every client it cannot relay, and exiting on that would
        // crash-loop under s6. `pppd` is *not* torn down on a bus loss: s6 owns
        // the process; the next session reconciles current power.
        let mut backoff = RECONNECT_START;
        loop {
            if let Err(end) = self.session(&ppp, &mut observing) {
                if end.subscribed {
                    backoff = RECONNECT_START;
                }
                log::warn!(
                    "scootie-link: bus session ended ({}) — retrying in {backoff:?}",
                    end.reason
                );
            }
            sleep(backoff);
            backoff = (backoff * 2).min(RECONNECT_MAX);
        }
    }

    /// One bus session: connect, subscribe, apply the current state, then serve
    /// notifications until the bus drops. Re-subscription on every reconnect is
    /// the contract — subscription state does not survive the connection.
    fn session(&self, ppp: &PppService, observing: &mut bool) -> Result<(), SessionEnd> {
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

        // Republish the version key at every session start (initial connect and
        // every reconnect), so a bus restart that lost the state is repaired by
        // the running link rather than waiting for the next boot. A failure
        // here is logged and retried on the next reconnect.
        let version = Version {
            role: self.role,
            socket: self.socket.clone(),
            paths: Paths::new(self.paths.tools.clone(), self.paths.sysroot.clone()),
        };
        match version.publish_if_absent(&mut client) {
            Ok(true) => log::warn!(
                "scootie-link: republished {} on session start",
                scootie_bus::state_key_wire(version.key())
            ),
            Ok(false) => {}
            Err(e) => log::warn!(
                "scootie-link: version republish for {} skipped: {e}",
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
        if !*observing {
            let observed = PppService::new(&self.paths);
            let socket = self.socket.clone();
            std::thread::spawn(move || observed.publish_observed(&socket));
            *observing = true;
        }

        loop {
            match client.next_notification() {
                Ok(Notification::StateDelta {
                    key: StateKey::System,
                    changed,
                }) => {
                    if self.pppd == PppdMode::Always {
                        continue;
                    }
                    if let Some((_, v)) = changed.iter().find(|(n, _)| n == FIELD_DASHBOARD_POWER) {
                        ppp.apply(Some(&v.to_string()));
                    }
                }
                Ok(_) => {}
                Err(scootie_bus::BusError::Idle) => continue,
                Err(e) => {
                    return Err(SessionEnd {
                        subscribed: true,
                        reason: format!("bus read failed: {e}"),
                    })
                }
            }
        }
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

    /// Report the supervised process, never the requested power state.
    pub fn observed(&self) -> &'static str {
        match self
            .tools
            .capture(
                "s6-svstat",
                &[
                    "-o".into(),
                    "up".into(),
                    self.service.to_string_lossy().into_owned(),
                ],
            )
            .as_deref()
            .map(str::trim)
        {
            Some("true") => "started",
            _ => "stopped",
        }
    }

    /// One publisher owns the field, independent of the bus power watcher.
    /// Comparing broker state also repairs it after broker restarts. An outage
    /// only defers publication; s6 continues supervising pppd throughout it.
    fn publish_observed(&self, socket: &Path) {
        let mut client: Option<Client> = None;
        let mut previous = None;
        loop {
            let state = self.observed();
            if previous != Some(state) {
                log::info!("PPP link {state}");
                previous = Some(state);
            }
            if client.is_none() {
                client = Client::connect(socket).ok();
            }
            if let Some(bus) = client.as_mut() {
                let result = bus.state_get(StateKey::System).and_then(|fields| {
                    if fields.get(FIELD_PPP_LINK).map(|v| v.to_string()).as_deref() != Some(state) {
                        bus.state_push(
                            StateKey::System,
                            &[(FIELD_PPP_LINK.into(), Val::Text(state.into()))],
                        )?;
                    }
                    Ok(())
                });
                if result.is_err() {
                    client = None;
                }
            }
            sleep(Duration::from_secs(1));
        }
    }
}

/// The route monitor: while `usb0` is up and the peer answers, reach the
/// peer's service address over the second subnet at metric 50 — better than
/// the PPP fallback's metric 200. The route is removed again the moment the
/// peer stops answering, so a dead USB link never black-holes traffic to the
/// MDB.
pub struct Monitor {
    pub plan: Plan,
    pub paths: Paths,
    pub tools: Tools,
    pub interval: Duration,
    /// Run one pass, then stop (`--once`).
    pub once: bool,
}

impl Monitor {
    pub fn run(&self) -> i32 {
        let mut installed = false;
        loop {
            let present = self.paths.exists("/sys/class/net/usb0");
            let reachable = present
                && self.tools.call(
                    "ping",
                    &ip(&["-c", "1", "-W", "1", self.plan.usb_peer_second]),
                );
            if reachable && !installed {
                let mut args = vec!["route".to_string(), "replace".to_string()];
                args.extend(self.plan.monitor_route());
                self.tools.call("ip", &args);
                log::info!("USB peer reachable; preferred route requested");
                installed = true;
            } else if !reachable && installed {
                let mut args = vec!["route".to_string(), "del".to_string()];
                args.extend(self.plan.monitor_route());
                self.tools.call("ip", &args);
                log::info!("USB peer unavailable; preferred route removal requested");
                installed = false;
            }
            if self.once {
                return 0;
            }
            sleep(self.interval);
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
