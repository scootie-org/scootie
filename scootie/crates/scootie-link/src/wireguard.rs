//! WireGuard interface reconciliation from provisioned configs (`/data/wireguard/*.conf`).
//!
//! Configs are provisioned by the installer or an operator over SSH. This
//! module reconciles the running kernel interfaces to match the configs on disk:
//!
//! * one interface per config: `wg-quick up /data/wireguard/<name>.conf`, whose
//!   interface name is the config's basename (`wg-quick`'s own rule), so the
//!   name is never invented here;
//! * a config whose interface is already up is *re-applied*, not skipped:
//!   `wg-quick down` then `up`. `wg-quick` has no reload (`wg syncconf` would
//!   sync peers only, not the address/route/MTU work, so it would be a
//!   half-truth), and the point of the re-apply is that an edited config reaches
//!   the tunnel. At boot nothing is up, so the boot apply is a plain up;
//! * the interfaces whose config is gone are removed with `ip link delete`, not
//!   `wg-quick down`: `down` reads the config to undo its address/route/DNS work
//!   and the config is exactly what is missing. Deleting the link removes its
//!   addresses and routes with it.
//!
//! Which interfaces are up is asked of `wg show interfaces` rather than tracked
//! in a file: it is the tool's own answer, it cannot drift from the kernel, and
//! it survives a restart. If `wg` is not there (the tool is missing, the board
//! half of the image is not installed) the list is empty and nothing is guessed:
//! no interface is removed, and the up attempts report their own failure.
//!
//! Only the MDB applies this (see [`crate::netcfg`]): it is the board with the
//! store and the WAN, and it is the one whose image ships `wireguard-tools`.

use std::path::Path;

use crate::tools::{ip, Paths, Tools};

/// The directory where provisioned WireGuard configs live (`/data/wireguard`).
pub const WIREGUARD_DIR: &str = "/data/wireguard";

/// Maximum MTU allowed on any WireGuard interface. Capping at 1300 bytes keeps
/// WireGuard-encapsulated packets below typical cellular bearer MTUs (1360–1428 B)
/// and avoids outer fragmentation or PMTU blackholes without mutating user configs.
pub const MAX_MTU: u32 = 1300;

/// What an apply must do to one interface, decided purely from the two name
/// sets with no tool call or filesystem access so it is directly unit-testable.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    /// The interface is up and its config is there: take it down and bring it
    /// back up, so an edited config reaches the tunnel.
    Refresh(String),
    /// The interface is not up: bring it up from its config.
    Up(String),
    /// The interface is up and its config is gone: remove it. `wg-quick down`
    /// cannot do this — it needs the config to know what to undo.
    Delete(String),
}

/// The interface names `configs` and `up` imply. Deterministic: configs in the
/// order given, then the leftovers of `up`.
pub fn plan(configs: &[String], up: &[String]) -> Vec<Action> {
    let mut actions = Vec::new();
    for name in configs {
        if up.contains(name) {
            actions.push(Action::Refresh(name.clone()));
        } else {
            actions.push(Action::Up(name.clone()));
        }
    }
    for name in up {
        if !configs.contains(name) {
            actions.push(Action::Delete(name.clone()));
        }
    }
    actions
}

/// Reconcile the running interfaces with the imported configs, then report what
/// was done. Idempotent, so it is safe at boot and on every change signal.
pub fn apply(paths: &Paths, tools: &Tools) -> Summary {
    let dir = paths.root(WIREGUARD_DIR);
    let configs = config_names(&dir);
    let up = up_interfaces(tools);
    let mut summary = Summary::default();
    for action in plan(&configs, &up) {
        match &action {
            Action::Up(name) => {
                let conf_file = dir.join(format!("{name}.conf"));
                let conf = conf_file.to_string_lossy().into_owned();
                if tools.call("wg-quick", &["up".to_string(), conf]) {
                    clamp_mtu(paths, tools, name, &conf_file);
                }
                summary.up += 1;
            }
            Action::Refresh(name) => {
                let conf_file = dir.join(format!("{name}.conf"));
                let conf = conf_file.to_string_lossy().into_owned();
                tools.call("wg-quick", &["down".to_string(), conf.clone()]);
                if tools.call("wg-quick", &["up".to_string(), conf]) {
                    clamp_mtu(paths, tools, name, &conf_file);
                }
                summary.refreshed += 1;
            }
            Action::Delete(name) => {
                tools.call("ip", &ip(&["link", "delete", name]));
                summary.removed += 1;
            }
        }
    }
    summary
}

/// What an apply did, for the one log line a bench wants.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub up: usize,
    pub refreshed: usize,
    pub removed: usize,
}

impl Summary {
    pub fn is_empty(&self) -> bool {
        self.up == 0 && self.refreshed == 0 && self.removed == 0
    }
}

/// Parse an explicit `MTU = <bytes>` from the `[Interface]` section of a
/// `wg-quick` config file.
pub fn parse_config_mtu(contents: &str) -> Option<u32> {
    let mut in_interface = false;
    for raw in contents.lines() {
        let line = raw
            .split(['#', ';'])
            .next()
            .unwrap_or("")
            .trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_interface = line[1..line.len() - 1].trim().eq_ignore_ascii_case("interface");
            continue;
        }
        if !in_interface {
            continue;
        }
        if let Some((key, val)) = line.split_once('=') {
            if key.trim().eq_ignore_ascii_case("mtu") {
                if let Ok(mtu) = val.trim().parse::<u32>() {
                    if mtu > 0 {
                        return Some(mtu);
                    }
                }
            }
        }
    }
    None
}

/// Clamp `name`'s MTU to [`MAX_MTU`] after `wg-quick up`, without raising an
/// interface that already came up with a smaller MTU (e.g. `MTU = 1280` or a
/// low-MTU bearer).
fn clamp_mtu(paths: &Paths, tools: &Tools, name: &str, conf_file: &Path) {
    let sysfs_mtu = std::fs::read_to_string(paths.root(&format!("/sys/class/net/{name}/mtu")))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|&m| m > 0);

    let needs_clamp = match sysfs_mtu {
        Some(live) => live > MAX_MTU,
        None => {
            let cfg_mtu = std::fs::read_to_string(conf_file)
                .ok()
                .and_then(|s| parse_config_mtu(&s));
            cfg_mtu.is_none_or(|m| m > MAX_MTU)
        }
    };

    if needs_clamp {
        let cap = MAX_MTU.to_string();
        tools.call("ip", &ip(&["link", "set", "dev", name, "mtu", &cap]));
    }
}

/// The interface names the configs describe: every `*.conf`'s basename, sorted
/// so a run's command order is a function of the set and not of `read_dir`'s.
fn config_names(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let stem = name.strip_suffix(".conf")?;
            // A stem the kernel cannot hold as an interface name would make
            // `wg-quick` fail on the whole apply; the empty one is the only
            // case cheap to reject here rather than guess at.
            (!stem.is_empty()).then(|| stem.to_string())
        })
        .collect();
    names.sort();
    names
}

/// `wg show interfaces` — the kernel's WireGuard interface list, space
/// separated. Empty when `wg` is absent or fails, which means "nothing is up,
/// and nothing may be removed".
fn up_interfaces(tools: &Tools) -> Vec<String> {
    tools
        .capture("wg", &ip(&["show", "interfaces"]))
        .map(|out| out.split_whitespace().map(str::to_string).collect())
        .unwrap_or_default()
}

#[cfg(test)]
#[path = "../tests/unit/wireguard.rs"]
mod tests;
