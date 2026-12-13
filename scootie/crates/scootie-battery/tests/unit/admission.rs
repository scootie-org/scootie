use super::*;
fn data(state: BmsState, voltage: u64, current: i64) -> BmsData {
    BmsData {
        present: true,
        voltage,
        current,
        charge: 70,
        state,
        ..Default::default()
    }
}
fn dual() -> SharedAdmission {
    let shared = Admission::new();
    {
        let mut a = shared.lock();
        a.configure(0, true);
        a.configure(1, true);
        a.vehicle(VehicleState::Parked, 0);
    }
    shared
}
fn pair(a: &mut Admission, at: u64, first: BmsData, second: BmsData) {
    a.vehicle(VehicleState::Parked, at);
    let id = a.claim(0, at).expect("slot zero round");
    assert_eq!(a.claim(1, at), Some(id));
    a.observe(0, first, at, at + 10, at + 30, Some(id));
    a.observe(1, second, at + 10, at + 20, at + 40, Some(id));
}
fn settled(a: &mut Admission, v0: u64, v1: u64) {
    // First complete frame provides no proof that the BMS has updated NFC.
    pair(
        a,
        0,
        data(BmsState::Active, v0, 0),
        data(BmsState::Idle, v1, 0),
    );
    for n in 1..=3 {
        pair(
            a,
            n * POLL_MS,
            data(BmsState::Active, v0 + n, n as i64),
            data(BmsState::Idle, v1 + n, n as i64),
        );
    }
}
#[test]
fn power_proof_distinguishes_unknown_absent_stale_and_reserved() {
    let shared = Admission::new();
    let mut a = shared.lock();
    a.configure(0, true);
    a.vehicle(VehicleState::Parked, 0);
    assert!(
        !a.power_confirmed_off(0, 0),
        "startup absence of evidence is unknown"
    );
    a.absent(0, 100);
    assert!(a.power_confirmed_off(0, 100));
    assert!(
        !a.power_confirmed_off(0, 10_101),
        "absence evidence expires"
    );
    assert!(a.request_on(0, 200, 1_000).is_ok());
    assert!(!a.power_confirmed_off(0, 200));
    a.absent(0, 300);
    assert!(
        !a.power_confirmed_off(0, 300),
        "NFC departure cannot release possible supply"
    );
    a.off_attempt(0, 400);
    a.observe(0, data(BmsState::Idle, 51_000, 0), 500, 500, 500, None);
    assert!(!a.power_confirmed_off(0, 500));
    a.observe(0, data(BmsState::Idle, 51_001, 0), 600, 600, 600, None);
    assert!(a.power_confirmed_off(0, 600));
    assert!(!a.power_confirmed_off(0, 10_601));
}
#[test]
fn stable_pair_admits_second_pack_and_preserves_first() {
    let shared = dual();
    let mut a = shared.lock();
    settled(&mut a, 51_000, 50_500);
    assert!(a.request_on(1, 9_050, 1_000).is_ok());
    a.vehicle(VehicleState::ReadyToDrive, 9_060);
    assert!(a.request_on(0, 9_070, 1_000).is_ok());
    assert!(
        a.request_on(1, 9_070, 1_000).is_err(),
        "unconfirmed ON is not an established supply"
    );
}
#[test]
fn stale_unchanged_frames_never_become_evidence() {
    let shared = dual();
    let mut a = shared.lock();
    for t in [0, 3_000, 6_000, 9_000, 12_000, 15_000] {
        pair(
            &mut a,
            t,
            data(BmsState::Active, 51_000, 0),
            data(BmsState::Idle, 50_500, 0),
        );
    }
    assert!(a.request_on(1, 15_100, 1_000).is_err());
    assert!(!a.slots[0].fresh(15_100));
}
#[test]
fn high_load_and_unequal_voltage_are_refused_even_when_guard_setting_zero() {
    for limit in [0, 1_000, 50_000] {
        let shared = dual();
        let mut a = shared.lock();
        settled(&mut a, 53_000, 50_000);
        assert!(a.request_on(1, 9_050, limit).is_err());
        assert!(
            a.request_on(0, 9_050, limit).is_ok(),
            "do not drop current supply"
        );
    }
    let shared = dual();
    let mut a = shared.lock();
    settled(&mut a, 51_000, 50_500);
    pair(
        &mut a,
        12_000,
        data(BmsState::Active, 51_004, -1_001),
        data(BmsState::Idle, 50_504, 4),
    );
    assert!(a.request_on(1, 12_050, 1_000).is_err());
}
#[test]
fn changed_vehicle_state_or_missing_evidence_cancels_admission_not_supply() {
    for state in [
        VehicleState::ReadyToDrive,
        VehicleState::ShuttingDown,
        VehicleState::Other,
    ] {
        let shared = dual();
        let mut a = shared.lock();
        settled(&mut a, 51_000, 50_500);
        a.vehicle(state, 9_050);
        assert!(a.request_on(1, 9_060, 1_000).is_err());
        assert!(a.request_on(0, 9_060, 1_000).is_ok());
    }
}
#[test]
fn failed_on_departure_and_uid_change_cannot_release_reservation() {
    let shared = dual();
    let mut a = shared.lock();
    settled(&mut a, 51_000, 50_500);
    assert!(a.request_on(1, 9_050, 1_000).is_ok()); // The I2C write subsequently fails.
    a.invalidate(1);
    a.absent(1, 9_100);
    a.tag(1, b"replacement");
    assert!(a.slots[1].held);
    assert!(!a.slots[1].absent);
    a.off_attempt(1, 9_200);
    a.observe(
        1,
        data(BmsState::Idle, 50_500, 0),
        9_300,
        9_310,
        9_320,
        None,
    );
    assert!(
        !a.off_confirmed(1),
        "first/stale OFF frame is not positive evidence"
    );
    a.observe(
        1,
        data(BmsState::Idle, 50_501, 0),
        9_400,
        9_410,
        9_420,
        None,
    );
    assert!(a.off_confirmed(1));
}
#[test]
fn retry_gate_rechecks_vehicle_and_retains_uncertain_supply() {
    let shared = dual();
    let mut a = shared.lock();
    settled(&mut a, 51_000, 50_500);
    assert!(a.request_on(1, 9_050, 1_000).is_ok());
    a.vehicle(VehicleState::ReadyToDrive, 9_060);
    assert!(a.request_on(1, 9_070, 1_000).is_err());
    assert!(a.slots[1].held);
    assert!(a.request_on(0, 9_070, 1_000).is_ok());
}
#[test]
fn changing_role_does_not_forget_a_possible_live_supply() {
    let shared = dual();
    let mut a = shared.lock();
    settled(&mut a, 51_000, 50_500);
    assert!(a.request_on(1, 9_050, 1_000).is_ok());
    a.configure(1, false);
    assert!(a.coordinated && a.slots[1].held);
    assert!(a.request_on(1, 9_100, 1_000).is_err());
    assert!(a.request_on(0, 9_100, 1_000).is_ok());
}
#[test]
fn slow_or_skewed_acquisition_invalidates_the_entire_pair_window() {
    for (end, complete, peer_start) in [(10, 2_001, 10), (1_001, 1_010, 10), (10, 30, 1_100)] {
        let shared = dual();
        let mut a = shared.lock();
        settled(&mut a, 51_000, 50_500);
        let at = 12_000;
        let id = a.claim(0, at).unwrap();
        assert_eq!(a.claim(1, at), Some(id));
        a.observe(
            0,
            data(BmsState::Active, 51_004, 4),
            at,
            at + end,
            at + complete,
            Some(id),
        );
        a.observe(
            1,
            data(BmsState::Idle, 50_504, 4),
            at + peer_start,
            at + peer_start + 10,
            at + peer_start + 30,
            Some(id),
        );
        assert!(a.paired.is_none());
        assert!(a.request_on(1, at + 2_100, 1_000).is_err());
    }
}
#[test]
fn higher_voltage_pack_wins_first_activation_and_ties_favor_slot_zero() {
    for (v0, v1, winner) in [
        (50_000, 51_000, 1),
        (51_000, 50_000, 0),
        (51_000, 51_000, 0),
    ] {
        let shared = dual();
        let mut a = shared.lock();
        pair(
            &mut a,
            0,
            data(BmsState::Idle, v0, 0),
            data(BmsState::Idle, v1, 0),
        );
        pair(
            &mut a,
            3_000,
            data(BmsState::Idle, v0 + 1, 1),
            data(BmsState::Idle, v1 + 1, 1),
        );
        assert!(a.request_on(1 - winner, 3_050, 1_000).is_err());
        assert!(a.request_on(winner, 3_050, 1_000).is_ok());
        assert!(a.request_on(1 - winner, 3_060, 1_000).is_err());
    }
}

#[test]
fn coordinated_poll_needed_only_when_a_slot_wants_on_or_round_is_open() {
    let shared = dual();
    let mut a = shared.lock();
    assert!(!a.poll_needed(0));
    assert!(!a.poll_needed(1));

    // Slot 1 wants ON -> both slots participate in paired admission rounds.
    let _ = a.set_want_on(1, true);
    assert!(a.poll_needed(0));
    assert!(a.poll_needed(1));

    // Once slot 1 is Active (want_on = false) and no round is open -> both stop polling.
    let _ = a.set_want_on(1, false);
    assert!(!a.poll_needed(0));
    assert!(!a.poll_needed(1));

    // Dual disabled -> no polling even if want_on is set.
    let _ = a.set_want_on(1, true);
    a.dual(false);
    assert!(!a.poll_needed(0));
    assert!(!a.poll_needed(1));
}
