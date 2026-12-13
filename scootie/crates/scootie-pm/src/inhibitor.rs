//! The suspend-inhibitor protocol.
//!
//! Inhibitors are tracked in a single bus **set** of free-form members,
//! `power:inhibits`:
//!
//! * a plain member is the inhibitor's `who` and its type defaults to `block`
//!   (for example, the modem marker `scootie-modem`);
//! * an optional `:<type>` suffix specifies another kind: `who:delay` or
//!   `who:suspend-only`.
//!
//! The service reads the set, honours the members, and republishes the
//! classification to `power-manager:busy-services` under the **same member
//! string** (field = member, value = type). Producers read back that same
//! member string as an acknowledgement (such as the update service's boot
//! block).

/// Inhibitor kinds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InhibitType {
    /// Holds every low-power transition.
    Block,
    /// Holds low-power transitions except automatic last-ditch hibernation.
    BlockExceptLastDitch,
    /// Published to `busy-services` without blocking transitions.
    Delay,
    /// Blocks suspend but not hibernate/poweroff/reboot.
    SuspendOnly,
}

impl InhibitType {
    pub fn wire(self) -> &'static str {
        match self {
            InhibitType::Block => "block",
            InhibitType::BlockExceptLastDitch => "block-except-last-ditch",
            InhibitType::Delay => "delay",
            InhibitType::SuspendOnly => "suspend-only",
        }
    }

    fn parse(s: &str) -> Option<InhibitType> {
        match s {
            "block" => Some(InhibitType::Block),
            "block-except-last-ditch" => Some(InhibitType::BlockExceptLastDitch),
            "delay" => Some(InhibitType::Delay),
            "suspend-only" => Some(InhibitType::SuspendOnly),
            _ => None,
        }
    }
}

/// One inhibitor, decoded from a set member.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inhibitor {
    /// The free-form set member exactly as published (the `busy-services` key).
    pub member: String,
    /// The inhibitor's owner, with any `:<type>` suffix stripped.
    pub who: String,
    pub kind: InhibitType,
}

impl Inhibitor {
    /// Decode a `power:inhibits` member. An empty member (or an empty `who`) is
    /// not an inhibitor. An unknown suffix is part of the name, not a bogus
    /// type, so a service whose name contains `:` is not misclassified.
    pub fn parse(member: &str) -> Option<Inhibitor> {
        let (who, kind) = match member.rsplit_once(':') {
            Some((who, t)) => match InhibitType::parse(t) {
                Some(k) => (who, k),
                None => (member, InhibitType::Block),
            },
            None => (member, InhibitType::Block),
        };
        if who.is_empty() {
            return None;
        }
        Some(Inhibitor {
            member: member.to_string(),
            who: who.to_string(),
            kind,
        })
    }
}

/// True when `target` is a hibernate/reboot path — the paths a `suspend-only`
/// inhibitor does not hold.
pub fn is_hibernate_path(target: &str) -> bool {
    matches!(
        target,
        "hibernate" | "hibernate-manual" | "hibernate-timer" | "hibernate-for" | "reboot"
    )
}

/// Decode the whole set and return the inhibitors, in member order.
pub fn decode(members: &[String]) -> Vec<Inhibitor> {
    let mut out: Vec<Inhibitor> = members.iter().filter_map(|m| Inhibitor::parse(m)).collect();
    out.sort_by(|a, b| a.member.cmp(&b.member));
    out.dedup();
    out
}

fn holds_target(i: &Inhibitor, target: &str, last_ditch: bool) -> bool {
    // The modem holds `scootie-modem` continuously while enabled so PM sends
    // `scooter:modem disable` before RAM suspend or poweroff. On a reboot,
    // `s6-rc` stops `scootie-modem` directly during `rc.shutdown`, so the
    // modem's persistent hold must never block or delay a reboot.
    if i.who == crate::bus::INHIBIT_MODEM && target == crate::fsm::T_REBOOT {
        return false;
    }
    let hibernating = is_hibernate_path(target);
    match i.kind {
        InhibitType::Delay => false,
        InhibitType::SuspendOnly => !hibernating,
        InhibitType::BlockExceptLastDitch => !last_ditch,
        InhibitType::Block => true,
    }
}

/// Does any inhibitor hold a low-power transition to `target`?
pub fn has_blocking(inhibitors: &[Inhibitor], target: &str) -> bool {
    has_blocking_for(inhibitors, target, false)
}

/// Does any inhibitor hold a low-power transition to `target`, taking
/// automatic last-ditch hibernation into account?
pub fn has_blocking_for(inhibitors: &[Inhibitor], target: &str, last_ditch: bool) -> bool {
    inhibitors
        .iter()
        .any(|i| holds_target(i, target, last_ditch))
}

/// Does any inhibitor other than `scootie-modem` hold a low-power
/// transition to `target`? Used once `CanProceedPastModemWait` allows
/// proceeding past a retained modem inhibitor after `inhibitor_wait_ms`.
pub fn has_non_modem_blocking(inhibitors: &[Inhibitor], target: &str) -> bool {
    has_non_modem_blocking_for(inhibitors, target, false)
}

/// Non-modem blocking check taking automatic last-ditch hibernation into account.
pub fn has_non_modem_blocking_for(
    inhibitors: &[Inhibitor],
    target: &str,
    last_ditch: bool,
) -> bool {
    inhibitors
        .iter()
        .any(|i| i.who != crate::bus::INHIBIT_MODEM && holds_target(i, target, last_ditch))
}

/// Is the modem the only blocker?
pub fn only_modem_blocking(inhibitors: &[Inhibitor], target: &str) -> bool {
    only_modem_blocking_for(inhibitors, target, false)
}

/// Modem-only blocker check taking automatic last-ditch hibernation into account.
pub fn only_modem_blocking_for(inhibitors: &[Inhibitor], target: &str, last_ditch: bool) -> bool {
    let mut modem = false;
    let mut other = false;
    for i in inhibitors {
        if !holds_target(i, target, last_ditch) {
            continue;
        }
        if i.who == crate::bus::INHIBIT_MODEM {
            modem = true;
        } else {
            other = true;
        }
    }
    modem && !other
}

#[cfg(test)]
#[path = "../tests/unit/inhibitor.rs"]
mod tests;
