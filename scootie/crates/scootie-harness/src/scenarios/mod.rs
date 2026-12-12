//! The scenario registry — genuine multi-process, s6, cross-board, and
//! multi-service integration scenarios, plus harness self-tests.

pub mod bus_bridge;
pub mod cli_owner;
pub mod keycard_vehicle;
pub mod link_route;
pub mod lnk;
pub mod ota_roundtrip;
pub mod self_tests;
pub mod settings;

use std::sync::LazyLock;

use super::scenario::Scenario;

static ALL: LazyLock<Vec<Scenario>> = LazyLock::new(|| {
    let mut v = Vec::with_capacity(
        settings::SCENARIOS.len()
            + lnk::SCENARIOS.len()
            + link_route::SCENARIOS.len()
            + bus_bridge::SCENARIOS.len()
            + cli_owner::SCENARIOS.len()
            + keycard_vehicle::SCENARIOS.len()
            + ota_roundtrip::SCENARIOS.len()
            + self_tests::SCENARIOS.len(),
    );
    v.extend_from_slice(settings::SCENARIOS);
    v.extend_from_slice(lnk::SCENARIOS);
    v.extend_from_slice(link_route::SCENARIOS);
    v.extend_from_slice(bus_bridge::SCENARIOS);
    v.extend_from_slice(cli_owner::SCENARIOS);
    v.extend_from_slice(keycard_vehicle::SCENARIOS);
    v.extend_from_slice(ota_roundtrip::SCENARIOS);
    v.extend_from_slice(self_tests::SCENARIOS);
    v
});

/// Every registered scenario: the integration corpus plus harness self-tests.
/// `Scenario::corpus` distinguishes them.
pub fn all() -> &'static [Scenario] {
    &ALL
}
