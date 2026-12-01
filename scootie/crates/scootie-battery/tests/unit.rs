//! Unit tests for the pure battery logic — the auxiliary behaviours the BAT
//! scenarios do not reach (fault debounce, the sensor 0/1 artifact guard, the
//! decode edge cases), plus the tables the scenarios lean on.

use scootie_battery::config::aux_low_latch;
use scootie_battery::consts::{
    BmsState, FAULT_BMS_COMMS_ERROR, FAULT_BMS_NOT_FOLLOWING_CMD, FAULT_BMS_ZERO_DATA,
    FAULT_NFC_READER_ERROR,
};
use scootie_battery::data::*;
use scootie_battery::faults::{FaultEvent, FaultManager};
use scootie_battery::reader::{next_latched_seatbox_closed, VehicleState};

#[test]
fn aux_low_latch_uses_exit_on_the_first_reading_and_hysteresis_after() {
    const ENTER: u64 = 11_500;
    const EXIT: u64 = 12_000;
    let cases = [
        // (was, have_history, mv, want) — first reading judged against exit.
        (false, false, 11_000, true),
        (false, false, 11_500, true),
        (false, false, 11_700, true),
        (false, false, 12_000, false),
        (false, false, 12_500, false),
        (true, true, 11_700, true),
        (true, true, 11_000, true),
        (true, true, 12_000, false),
        (true, true, 12_500, false),
        (false, true, 11_700, false),
        (false, true, 11_500, false),
        (false, true, 11_000, true),
        (false, true, 12_500, false),
    ];
    for (was, hist, mv, want) in cases {
        assert_eq!(
            aux_low_latch(was, hist, mv, ENTER, EXIT),
            want,
            "aux_low_latch(was={was}, hist={hist}, mv={mv})"
        );
    }
}

#[test]
fn latched_seatbox_ignores_an_open_while_ready_to_drive() {
    use VehicleState::*;
    let cases = [
        (Parked, true, false, false),
        (Parked, false, true, true),
        (Standby, true, false, false),
        (ReadyToDrive, true, false, true),
        (ReadyToDrive, true, true, true),
        (ReadyToDrive, false, true, true),
        (ReadyToDrive, false, false, false),
    ];
    for (v, latch, raw, want) in cases {
        assert_eq!(
            next_latched_seatbox_closed(v, latch, raw),
            want,
            "next_latched_seatbox_closed({v:?}, {latch}, {raw})"
        );
    }
}

#[test]
fn sensors01_suspect_flags_only_the_paired_extreme_without_a_credible_predecessor() {
    let warm = Sensors01Sample {
        valid: true,
        temperature: [30, 30],
        ..Default::default()
    };
    let near_hot = Sensors01Sample {
        valid: true,
        temperature: [80, 80],
        ..Default::default()
    };
    let recent = 10_000u64;
    let stale = SENSORS01_PREVIOUS_MAX_AGE_MS + 1_000;
    let cases = [
        (30, 30, warm, recent, false),
        (SENSORS01_EXTREME_HOT, 30, warm, recent, false),
        (SENSORS01_EXTREME_COLD, 30, warm, recent, false),
        (
            SENSORS01_EXTREME_HOT,
            SENSORS01_EXTREME_COLD,
            warm,
            recent,
            false,
        ),
        (
            SENSORS01_EXTREME_HOT,
            SENSORS01_EXTREME_HOT,
            warm,
            recent,
            true,
        ),
        (
            SENSORS01_EXTREME_COLD,
            SENSORS01_EXTREME_COLD,
            warm,
            recent,
            true,
        ),
        (
            SENSORS01_EXTREME_HOT,
            SENSORS01_EXTREME_HOT,
            near_hot,
            recent,
            false,
        ),
        (
            SENSORS01_EXTREME_HOT,
            SENSORS01_EXTREME_HOT,
            Sensors01Sample::default(),
            recent,
            true,
        ),
        (
            SENSORS01_EXTREME_HOT,
            SENSORS01_EXTREME_HOT,
            near_hot,
            stale,
            true,
        ),
    ];
    for (t0, t1, prev, age, want) in cases {
        assert_eq!(
            sensors01_suspect(t0, t1, prev, age),
            want,
            "suspect({t0},{t1},{prev:?},{age})"
        );
    }
}

#[test]
fn sensors01_guard_holds_the_last_good_sample_and_does_not_adopt_the_artifact() {
    let mut d = BmsData {
        temperature: [27, 27, 24, 24],
        voltage: 57_805,
        current: -40,
        ..Default::default()
    };
    let mut last = Sensors01Sample::default();
    let mut artifacts = 0u64;
    assert!(apply_sensors01_guard(
        &mut d,
        &mut last,
        0,
        30_000,
        &mut artifacts
    ));

    d.temperature = [SENSORS01_EXTREME_HOT, SENSORS01_EXTREME_HOT, 25, 25];
    d.voltage = 21_091;
    d.current = 0;
    assert!(apply_sensors01_guard(
        &mut d,
        &mut last,
        30_000,
        60_000,
        &mut artifacts
    ));
    assert_eq!(
        d.temperature,
        [27, 27, 25, 25],
        "last trusted sensors stood in"
    );
    assert_eq!(d.voltage, 57_805);
    assert_eq!(d.current, -40);
    assert_eq!(artifacts, 1);
    // The artifact must not become the reference.
    assert_eq!(last.temperature, [27, 27]);
}

#[test]
fn decode_rejects_empty_and_zero_frames_but_reads_a_real_one() {
    let mut d = BmsData::default();
    assert!(!decode_status_blocks(&mut d, &[], &[0u8; 16], &[0u8; 16]));
    assert_eq!(d.empty_or_0_data, 1);
    assert!(!decode_status_blocks(
        &mut d, &[0u8; 16], &[0u8; 16], &[0u8; 16]
    ));
    assert_eq!(d.empty_or_0_data, 2);

    let mut s0 = Vec::new();
    s0.extend_from_slice(&57_805u16.to_le_bytes());
    s0.extend_from_slice(&(-40i16).to_le_bytes());
    s0.extend_from_slice(&[1, 0]);
    s0.extend_from_slice(&75u16.to_le_bytes());
    s0.extend_from_slice(&100u16.to_le_bytes());
    s0.extend_from_slice(&0u16.to_le_bytes());
    s0.extend_from_slice(&[25, 25, 99, 0]);
    let mut s1 = Vec::new();
    s1.extend_from_slice(&0xC658_3518u32.to_le_bytes());
    s1.extend_from_slice(b"UNU-TEST-0001");
    let mut s2 = Vec::new();
    s2.extend_from_slice(b"ABCD20240115");
    s2.extend_from_slice(&7u16.to_le_bytes());
    s2.extend_from_slice(&[24, 24]);
    let mut d = BmsData::default();
    assert!(decode_status_blocks(&mut d, &s0, &s1, &s2));
    assert!(d.present);
    assert_eq!(d.voltage, 57_805);
    assert_eq!(d.current, -40);
    assert_eq!(d.charge, 75);
    assert_eq!(d.state, BmsState::Active);
    assert_eq!(d.serial_number, "UNU-TEST-000ABCD");
    assert_eq!(d.manufacturing_date, "2024-01-15");
    assert_eq!(d.cycle_count, 7);
    assert_eq!(d.temperature, [25, 25, 24, 24]);
}

#[test]
fn temperature_state_gates_on_the_first_out_of_range_sensor() {
    let cases = [
        ([20, 21, 22, 23], TempState::Ideal),
        ([3, 42, 20, 20], TempState::Ideal),
        ([20, 2, 25, 30], TempState::Cold),
        ([-5, 25, 25, 25], TempState::Cold),
        ([20, 20, 43, 20], TempState::Hot),
        ([50, -5, 20, 20], TempState::Hot),
        ([-5, 20, 50, 20], TempState::Cold),
    ];
    for (temps, want) in cases {
        let mut d = BmsData {
            temperature: temps,
            ..Default::default()
        };
        update_temperature_state(&mut d, true);
        assert_eq!(d.temperature_state, want, "temps={temps:?}");
    }
}

#[test]
fn status_frame_changed_sees_measurement_movement_not_a_serial_rename() {
    let a = BmsData {
        voltage: 56_071,
        charge: 79,
        cycle_count: 83,
        state: BmsState::Asleep,
        ..Default::default()
    };
    let b = BmsData {
        voltage: 50_636,
        charge: 37,
        cycle_count: 84,
        state: BmsState::Active,
        ..Default::default()
    };
    assert!(!status_frame_changed(&a, &a));
    assert!(status_frame_changed(&a, &b));
    let mut drift = a.clone();
    drift.voltage += 1;
    assert!(status_frame_changed(&drift, &a));
    let mut renamed = a.clone();
    renamed.serial_number = "T-UNU22009170066".into();
    assert!(!status_frame_changed(&renamed, &a));
}

#[test]
fn battery_is_empty_only_when_the_bms_flags_it_and_charge_is_zero() {
    let cases = [
        (true, 0u64, true),
        (true, 5, false),
        (false, 0, false),
        (false, 50, false),
    ];
    for (low, charge, want) in cases {
        let d = BmsData {
            low_soc: low,
            charge,
            ..Default::default()
        };
        assert_eq!(is_battery_empty(&d), want, "low={low} charge={charge}");
    }
}

#[test]
fn fault_debounce_activates_and_clears_only_after_the_window() {
    let mut f = FaultManager::new();
    // Comms error: 5 s set, 10 s reset.
    assert!(
        f.set(FAULT_BMS_COMMS_ERROR, true, 0).is_empty(),
        "not immediate"
    );
    assert!(f.tick(4_999).is_empty(), "before the debounce");
    assert_eq!(
        f.tick(5_000),
        vec![FaultEvent::Activated(FAULT_BMS_COMMS_ERROR)]
    );
    assert!(f.is_present(FAULT_BMS_COMMS_ERROR));

    // Re-requesting while present must be a no-op, not a re-arm.
    assert!(f.set(FAULT_BMS_COMMS_ERROR, true, 6_000).is_empty());
    assert!(
        f.set(FAULT_BMS_COMMS_ERROR, false, 6_000).is_empty(),
        "reset is debounced"
    );
    assert!(f.tick(15_999).is_empty());
    assert_eq!(
        f.tick(16_000),
        vec![FaultEvent::Deactivated(FAULT_BMS_COMMS_ERROR)]
    );
    assert!(!f.is_present(FAULT_BMS_COMMS_ERROR));
}

#[test]
fn fault_debounce_restarts_when_the_request_reverses_before_it_elapses() {
    let mut f = FaultManager::new();
    f.set(FAULT_BMS_NOT_FOLLOWING_CMD, true, 0);
    // A success before the 5 s window cancels the pending set.
    assert!(f.set(FAULT_BMS_NOT_FOLLOWING_CMD, false, 1_000).is_empty());
    assert!(f.tick(10_000).is_empty());
    assert!(!f.is_present(FAULT_BMS_NOT_FOLLOWING_CMD));
}

#[test]
fn a_critical_fault_clears_the_lesser_faults_and_reports_immediately() {
    let mut f = FaultManager::new();
    // Hardware fault 1 is immediate.
    assert_eq!(f.set(1, true, 0), vec![FaultEvent::Activated(1)]);
    assert!(f.is_present(1));
    // Zero-data (33) is critical and immediate; it clears fault 1 on the way.
    let ev = f.set(FAULT_BMS_ZERO_DATA, true, 100);
    assert!(
        ev.contains(&FaultEvent::Deactivated(1)),
        "lesser fault cleared: {ev:?}"
    );
    assert!(ev.contains(&FaultEvent::Activated(FAULT_BMS_ZERO_DATA)));
    assert!(!f.is_present(1));
}

#[test]
fn reader_error_fault_debounces_for_30s_and_a_re_request_re_arms_it() {
    let mut f = FaultManager::new();
    f.set(FAULT_NFC_READER_ERROR, true, 0);
    assert_eq!(f.next_deadline(), Some(30_000));
    assert!(f.tick(29_999).is_empty());
    // The manager re-arms on a fresh request; the *reader* keeps this fault
    // edge-triggered (it calls `set` once per error episode) so the reinit loop
    // cannot restart the debounce.
    f.set(FAULT_NFC_READER_ERROR, true, 10_000);
    assert_eq!(f.next_deadline(), Some(40_000));
    assert!(f.tick(30_000).is_empty());
    assert_eq!(
        f.tick(40_000),
        vec![FaultEvent::Activated(FAULT_NFC_READER_ERROR)]
    );
}

/// `tag_freshness_test.go`: a tag change starts an unconfirmed window that ends
/// at `tagConfirmDeadline` even if the frame never moves.
#[test]
fn tag_freshness_window_starts_unconfirmed_and_expires_at_the_deadline() {
    let mut f = TagFreshness::default();
    f.mark(1_000);
    assert!(f.unconfirmed);
    assert!(!f.have_frame, "a new tag has no first frame yet");
    assert!(!f.expired(1_000 + scootie_battery::consts::T_CONFIRM_DEADLINE - 1));
    assert!(f.expired(1_000 + scootie_battery::consts::T_CONFIRM_DEADLINE));
}
