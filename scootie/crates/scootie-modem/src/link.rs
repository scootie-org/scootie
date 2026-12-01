//! Local connectivity-layer assessment and remedy selection.
//!
//! Remote reachability **never** justifies modem action: a restricted APN may
//! intentionally reject every probe target. So `assess` walks the local layers
//! 0–6 only, and reports the lowest failing rung plus the cheapest remedy that
//! could plausibly fix it. The layer-7 liveness rule (session flapping) is
//! included because a bearer that keeps tearing itself down is destination-
//! independent evidence in a way remote silence never is.

pub mod netdev;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layer {
    Hardware,
    Sim,
    Registration,
    PacketService,
    Bearer,
    Netdev,
    Liveness,
}

impl Layer {
    pub fn wire(self) -> &'static str {
        match self {
            Layer::Hardware => "hardware",
            Layer::Sim => "sim",
            Layer::Registration => "registration",
            Layer::PacketService => "packet-service",
            Layer::Bearer => "bearer",
            Layer::Netdev => "netdev",
            Layer::Liveness => "liveness",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Remedy {
    None,
    /// LTE reattach through ModemManager.
    Reattach,
    /// Bounce the data session.
    BearerBounce,
    /// The full recovery ladder.
    ModemReset,
}

impl Remedy {
    pub fn wire(self) -> &'static str {
        match self {
            Remedy::None => "none",
            Remedy::Reattach => "reattach",
            Remedy::BearerBounce => "bearer-bounce",
            Remedy::ModemReset => "modem-reset",
        }
    }
}

/// A session that comes up and dies again inside this many seconds was not
/// really up.
pub const STABLE_SESSION_SECONDS: u64 = 120;
/// How many short-lived sessions in a row constitute a flapping session.
pub const FLAPS_BEFORE_FAILING: u32 = 3;

/// One observation of the local layers. Empty/unknown fields are treated as
/// passing, so a flaky read can never manufacture a remedy.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Snapshot {
    pub modem_present: bool,
    pub power_state: String,
    pub sim_lock: String,
    pub registration: String,
    pub packet_service: String,

    pub bearer_known: bool,
    pub bearer_connected: bool,
    pub bearer_connected_known: bool,
    pub bearer_ip: String,
    pub bearer_if: String,
    pub bearer_session_known: bool,
    pub bearer_attempts: u32,
    pub bearer_duration_s: u64,

    pub carrier_known: bool,
    pub carrier: bool,
    pub netdev_ip: String,
    pub default_route_known: bool,
    pub has_default_route: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Assessment {
    pub healthy: bool,
    pub failed_layer: Layer,
    pub reason: String,
    pub remedy: Remedy,
}

impl Assessment {
    pub fn healthy() -> Assessment {
        Assessment {
            healthy: true,
            failed_layer: Layer::Netdev,
            reason: String::new(),
            remedy: Remedy::None,
        }
    }
}

/// Holds the state the liveness rule needs across ticks.
#[derive(Clone, Debug, Default)]
pub struct Assessor {
    prev: Option<Snapshot>,
    flaps: u32,
    escalation: usize,
}

/// Layer-7 remedies, cheapest first. Deliberately excludes a modem reset until
/// layer-7 detection is validated on affected hardware; dead modems still reach
/// reset through layer 0.
const LIVENESS_LADDER: [Remedy; 2] = [Remedy::BearerBounce, Remedy::Reattach];

impl Assessor {
    pub fn new() -> Assessor {
        Assessor::default()
    }

    pub fn assess(&mut self, cur: Snapshot) -> Assessment {
        let prev = self.prev.replace(cur.clone());

        if let Some(fail) = check_local(&cur) {
            return fail;
        }

        if let Some(p) = &prev {
            if session_flapped(p, &cur) {
                self.flaps += 1;
            } else if cur.bearer_session_known && cur.bearer_duration_s >= STABLE_SESSION_SECONDS {
                // The session has been up long enough to count as stable, so
                // past flaps are history and the ladder starts over.
                self.flaps = 0;
                self.escalation = 0;
            }
        }

        if self.flaps >= FLAPS_BEFORE_FAILING {
            return Assessment {
                healthy: false,
                failed_layer: Layer::Liveness,
                reason: format!(
                    "data session flapping: {FLAPS_BEFORE_FAILING} short-lived sessions, latest lasted {}s",
                    cur.bearer_duration_s
                ),
                remedy: LIVENESS_LADDER[self.escalation.min(LIVENESS_LADDER.len() - 1)],
            };
        }

        Assessment::healthy()
    }

    /// Advance the liveness ladder — called only when a remedy actually ran, so
    /// a cooldown-suppressed remedy cannot buy promotion to a costlier action.
    pub fn note_remedy_applied(&mut self, layer: Layer, r: Remedy) {
        if r == Remedy::None || layer != Layer::Liveness {
            return;
        }
        self.escalation += 1;
    }
}

/// Walk layers 0 through 6 and return the first failure.
fn check_local(s: &Snapshot) -> Option<Assessment> {
    let fail = |l: Layer, r: Remedy, reason: String| {
        Some(Assessment {
            healthy: false,
            failed_layer: l,
            reason,
            remedy: r,
        })
    };

    if !s.modem_present {
        return fail(
            Layer::Hardware,
            Remedy::ModemReset,
            "modem not present".into(),
        );
    }
    if !s.power_state.is_empty() && s.power_state != "on" {
        return fail(
            Layer::Hardware,
            Remedy::ModemReset,
            format!("power state {:?}", s.power_state),
        );
    }
    // PIN2 gates fixed dialling, not attach or data, so it is not a lock.
    if !crate::device::sim_lock_allows_data(&s.sim_lock) {
        return fail(
            Layer::Sim,
            Remedy::None,
            format!("SIM locked ({})", s.sim_lock),
        );
    }
    // Roaming is as healthy as home: the restricted fleet registers roaming.
    if !s.registration.is_empty() && s.registration != "home" && s.registration != "roaming" {
        return fail(
            Layer::Registration,
            Remedy::None,
            format!("registration {:?}", s.registration),
        );
    }
    if s.packet_service == "detached" {
        return fail(
            Layer::PacketService,
            Remedy::Reattach,
            "packet service detached".into(),
        );
    }
    if s.bearer_known && s.bearer_connected_known && !s.bearer_connected {
        return fail(
            Layer::Bearer,
            Remedy::BearerBounce,
            "bearer not connected".into(),
        );
    }
    if s.carrier_known && !s.carrier {
        return fail(
            Layer::Netdev,
            Remedy::BearerBounce,
            format!("no carrier on {}", s.bearer_if),
        );
    }
    if s.default_route_known && !s.has_default_route {
        return fail(
            Layer::Netdev,
            Remedy::BearerBounce,
            format!("no default route via {}", s.bearer_if),
        );
    }
    if !s.bearer_ip.is_empty() && !s.netdev_ip.is_empty() && s.netdev_ip != s.bearer_ip {
        return fail(
            Layer::Netdev,
            Remedy::BearerBounce,
            format!(
                "interface address {} disagrees with bearer address {}",
                s.netdev_ip, s.bearer_ip
            ),
        );
    }
    None
}

/// A reconnect into a short-lived session — a rising attempt count plus a
/// duration still inside the stability mark.
fn session_flapped(prev: &Snapshot, cur: &Snapshot) -> bool {
    if !prev.bearer_session_known || !cur.bearer_session_known {
        return false;
    }
    if cur.bearer_attempts <= prev.bearer_attempts {
        return false;
    }
    cur.bearer_duration_s < STABLE_SESSION_SECONDS
}
