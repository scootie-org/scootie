//! The scenario registry — the executable batch, one module per domain
//! Scenario modules — one file per domain.

pub mod alarm;
pub mod battery;
pub mod bluetooth;
#[cfg(feature = "ui-scenarios")]
pub mod bot;
pub mod bus_bridge;
pub mod cli_owner;
pub mod ecu;
pub mod keycard;
pub mod link_route;
pub mod lnk;
pub mod modem;
pub mod motion;
pub mod ota;
pub mod ota_gate;
pub mod ota_races;
pub mod ota_roundtrip;
pub mod ota_staged;
pub mod pm;
pub mod self_tests;
pub mod settings;
pub mod uplink;
pub mod vehicle;

use std::sync::LazyLock;

use super::scenario::Scenario;

#[cfg(feature = "ui-scenarios")]
fn bot_count() -> usize {
    bot::SCENARIOS.len()
}
#[cfg(not(feature = "ui-scenarios"))]
fn bot_count() -> usize {
    0
}
#[cfg(feature = "ui-scenarios")]
fn bot_scenarios() -> &'static [Scenario] {
    bot::SCENARIOS
}
#[cfg(not(feature = "ui-scenarios"))]
fn bot_scenarios() -> &'static [Scenario] {
    &[]
}

static ALL: LazyLock<Vec<Scenario>> = LazyLock::new(|| {
    let mut v = Vec::with_capacity(
        settings::SCENARIOS.len()
            + self_tests::SCENARIOS.len()
            + lnk::SCENARIOS.len()
            + link_route::SCENARIOS.len()
            + battery::SCENARIOS.len()
            + motion::SCENARIOS.len()
            + ecu::SCENARIOS.len()
            + bot_count()
            + bus_bridge::SCENARIOS.len()
            + alarm::SCENARIOS.len()
            + pm::SCENARIOS.len(),
    );
    v.extend_from_slice(settings::SCENARIOS);
    v.extend_from_slice(lnk::SCENARIOS);
    v.extend_from_slice(link_route::SCENARIOS);
    v.extend_from_slice(battery::SCENARIOS);
    v.extend_from_slice(motion::SCENARIOS);
    v.extend_from_slice(ecu::SCENARIOS);
    v.extend_from_slice(keycard::SCENARIOS);
    v.extend_from_slice(vehicle::SCENARIOS);
    v.extend_from_slice(cli_owner::SCENARIOS);
    v.extend_from_slice(bot_scenarios());
    v.extend_from_slice(bus_bridge::SCENARIOS);
    v.extend_from_slice(modem::SCENARIOS);
    v.extend_from_slice(uplink::SCENARIOS);
    v.extend_from_slice(alarm::SCENARIOS);
    v.extend_from_slice(ota::SCENARIOS);
    v.extend_from_slice(ota_gate::SCENARIOS);
    v.extend_from_slice(ota_races::SCENARIOS);
    v.extend_from_slice(ota_roundtrip::SCENARIOS);
    v.extend_from_slice(ota_staged::SCENARIOS);
    v.extend_from_slice(bluetooth::SCENARIOS);
    v.extend_from_slice(pm::SCENARIOS);
    v.extend_from_slice(self_tests::SCENARIOS);
    v
});

/// Every registered scenario: the corpus rows the harness can execute today,
/// plus the harness self-tests. `Scenario::corpus` distinguishes them. Catalogue
/// rows whose service does not exist yet are deliberately *absent* rather than
/// registered as a passing stub.
pub fn all() -> &'static [Scenario] {
    &ALL
}
