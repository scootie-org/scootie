//! `scootie-ecu` unit tests: frame decode, fault mapping and debounce,
//! KERS policy, regen model, CAN link watcher, watchdog, and odometer cache.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io;
use std::rc::Rc;
use std::time::Duration;

use scootie_bus::broker::Val;
use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_ecu::backend::reconnect::{CanTransport, ReconnectingCanDevice, UNAVAILABLE_CAUSE};
use scootie_ecu::can::{
    BerrCounter, CanDevice, DeviceStats, Frame, LinkCounters, LinkLevel, LinkSample, LinkState,
    LinkWatcher, TX_STATUS_REQUEST,
};
use scootie_ecu::decode::{
    bcd_byte_to_decimal, corrected_speed, format_app_version, format_bcd_version, Ecu, PowerState,
};
use scootie_ecu::faults::{
    map_fault, DiagEvent, Diagnostics, FAULT_BATTERY_OVER_VOLTAGE, FAULT_ECU_COMM_LOST, FAULT_NONE,
    FAULT_OVER_TEMPERATURE,
};
use scootie_ecu::kers::{
    apply_observed_regen, compute_regen, parse_temp_state, reason_for_temp, BatteryTracker,
    KersController, KersReason, TempState,
};
use scootie_ecu::odometer::{FileStore, Store};
use scootie_ecu::service::kers_setting_enabled;
use scootie_ecu::watchdog::{CommLostWatcher, WatchdogEvent};
use scootie_ecu::{Service, ServiceConfig};
use scootie_harness::broker_proc::{broker_binary, BrokerProc};
use scootie_harness::{default_base_dir, unique_run_dir};

const ID_STATUS1: u32 = 0x7E0;
const ID_STATUS2: u32 = 0x7E1;
const ID_STATUS3: u32 = 0x7E2;
const ID_STATUS4: u32 = 0x7E3;
const ID_GEAR: u32 = 0x7E4;
const ID_EBS_STATUS: u32 = 0x7E5;
const ID_STATUS5: u32 = 0x7E8;

/// A recording CAN device: frames in, control frames out, scripted link samples.
#[derive(Default)]
struct FakeCan {
    rx: Vec<Frame>,
    rx_cursor: usize,
    tx: Vec<Frame>,
    link: Vec<Option<LinkSample>>,
    link_cursor: usize,
    /// A scripted transport cause, as the target backend would report.
    unavailable: Option<&'static str>,
    /// Graceful-stop calls (the shipped backend closes its socket).
    shutdowns: usize,
}

impl FakeCan {
    fn tx_ids(&self) -> Vec<u32> {
        self.tx.iter().map(|f| f.id).collect()
    }
}

impl CanDevice for FakeCan {
    fn recv(&mut self) -> Option<Frame> {
        let f = self.rx.get(self.rx_cursor).copied();
        if f.is_some() {
            self.rx_cursor += 1;
        }
        f
    }
    fn send(&mut self, frame: &Frame) {
        self.tx.push(*frame);
    }
    fn link_sample(&mut self) -> Option<LinkSample> {
        if self.link.is_empty() {
            return None;
        }
        // The last entry repeats, like a latched link.
        let i = self.link_cursor.min(self.link.len() - 1);
        self.link_cursor += 1;
        self.link[i]
    }
    fn unavailable(&self) -> Option<&'static str> {
        self.unavailable
    }
    fn shutdown(&mut self) {
        self.shutdowns += 1;
    }
}

fn decode(ecu: &mut Ecu, id: u32, bytes: &[u8]) {
    let mut dev = FakeCan::default();
    ecu.handle_frame(&Frame::new(id, bytes), 0, &mut dev);
}

fn be16(v: u16) -> [u8; 2] {
    v.to_be_bytes()
}
fn be32(v: u32) -> [u8; 4] {
    v.to_be_bytes()
}

fn status1_data(voltage: u16, current: i16, rpm: u16, raw_speed: u8, flags: u8) -> [u8; 8] {
    let mut d = [0u8; 8];
    d[0..2].copy_from_slice(&be16(voltage));
    d[2..4].copy_from_slice(&(current as u16).to_be_bytes());
    d[4..6].copy_from_slice(&be16(rpm));
    d[6] = raw_speed;
    d[7] = flags;
    d
}

// ------------------------------------------------------------------ decode

#[test]
fn status1_decodes_voltage_current_rpm_speed_flags() {
    let mut ecu = Ecu::new(Vec::new());
    decode(
        &mut ecu,
        ID_STATUS1,
        &status1_data(4800, 500, 3000, 45, 0x03),
    );
    assert_eq!(ecu.voltage(), 48_000);
    assert_eq!(ecu.current(), 5_000);
    assert_eq!(ecu.rpm(), 3000);
    assert_eq!(ecu.raw_speed(), 45);
    assert!(ecu.throttle_on());
    assert!(ecu.brake_on());
}

#[test]
fn status1_negative_current() {
    let mut ecu = Ecu::new(Vec::new());
    decode(&mut ecu, ID_STATUS1, &status1_data(4800, -200, 0, 0, 0));
    assert_eq!(ecu.current(), -2_000);
}

#[test]
fn status1_speed_is_calibrated() {
    let mut ecu = Ecu::new(Vec::new());
    decode(&mut ecu, ID_STATUS1, &status1_data(4800, 0, 0, 100, 0));
    let expected = (100.0 * 1.03 * 1.155556f64).round() as u16;
    assert_eq!(ecu.speed(), expected);
    assert_eq!(ecu.corrected_speed(), expected);
    assert_eq!(corrected_speed(100.0), expected);
}

#[test]
fn status1_short_frame_ignored() {
    let mut ecu = Ecu::new(Vec::new());
    let mut dev = FakeCan::default();
    assert!(!ecu.handle_frame(&Frame::new(ID_STATUS1, &[0; 4]), 0, &mut dev));
    assert_eq!(ecu.voltage(), 0);
}

#[test]
fn unknown_id_is_not_liveness() {
    let mut ecu = Ecu::new(Vec::new());
    let mut dev = FakeCan::default();
    assert!(!ecu.handle_frame(&Frame::new(0x123, &[0; 8]), 0, &mut dev));
    // An unrecognised ID is not evidence of life, so it must not open the gate.
    ecu.set_boost_enabled(true, 0, &mut dev);
    assert!(dev.tx.is_empty());
}

#[test]
fn malformed_frame_is_not_liveness() {
    let mut ecu = Ecu::new(Vec::new());
    let mut dev = FakeCan::default();
    assert!(!ecu.handle_frame(&Frame::new(ID_STATUS1, &[0; 4]), 0, &mut dev));
    ecu.set_boost_enabled(true, 0, &mut dev);
    assert!(dev.tx.is_empty());
}

#[test]
fn status2_temperature_and_fault_code() {
    let mut ecu = Ecu::new(Vec::new());
    let mut d = [0u8; 6];
    d[0] = 20;
    d[2..6].copy_from_slice(&be32(0x0B));
    decode(&mut ecu, ID_STATUS2, &d);
    assert_eq!(ecu.temperature(), 20);
    assert_eq!(ecu.fault_code(), 11);
}

#[test]
fn status2_brake_applied_code_is_suppressed() {
    let mut ecu = Ecu::new(Vec::new());
    let mut d = [0u8; 6];
    d[2..6].copy_from_slice(&be32(15));
    decode(&mut ecu, ID_STATUS2, &d);
    assert_eq!(ecu.fault_code(), 0);
}

#[test]
fn status3_odometer_is_calibrated_metres() {
    let mut ecu = Ecu::new(Vec::new());
    decode(&mut ecu, ID_STATUS3, &be32(1000));
    assert_eq!(ecu.odometer(), (1000.0 * 1.07 * 100.0) as u32);
    assert!(ecu.odometer_valid());
}

#[test]
fn status3_zero_is_valid_and_short_is_not() {
    let mut ecu = Ecu::new(Vec::new());
    decode(&mut ecu, ID_STATUS3, &be32(0));
    assert!(ecu.odometer_valid());

    let mut ecu = Ecu::new(Vec::new());
    decode(&mut ecu, ID_STATUS1, &status1_data(0, 0, 0, 0, 0));
    assert!(!ecu.odometer_valid());
    decode(&mut ecu, ID_STATUS3, &[0, 0, 0]);
    assert!(!ecu.odometer_valid());
}

#[test]
fn status4_paired_bits_disable_wins() {
    let mut ecu = Ecu::new(Vec::new());
    decode(&mut ecu, ID_STATUS4, &[0x9A]); // ECU disabled, boost disabled, gear-mode on, KERS off
    assert!(!ecu.ecu_status_enabled());
    assert!(!ecu.boost_active());
    assert!(ecu.gear_mode_enabled());
    assert!(!ecu.kers_ecu_enabled());

    let mut ecu = Ecu::new(Vec::new());
    decode(&mut ecu, ID_STATUS4, &[0x03]); // enable + disable: disable wins
    assert!(!ecu.ecu_status_enabled());
}

#[test]
fn gear_and_ratios() {
    let mut ecu = Ecu::new(Vec::new());
    decode(&mut ecu, ID_GEAR, &[1, 100, 75, 50, 90, 65, 40]);
    assert_eq!(ecu.gear(), 1);
    let r = ecu.gear_ratios();
    assert_eq!(
        (r.high_current, r.mid_current, r.low_current),
        (100, 75, 50)
    );
    assert_eq!((r.high_torque, r.mid_torque, r.low_torque), (90, 65, 40));

    let mut ecu = Ecu::new(Vec::new());
    decode(&mut ecu, ID_GEAR, &[2]);
    assert_eq!(ecu.gear(), 2);
    assert_eq!(ecu.gear_ratios(), Default::default());
}

#[test]
fn status5_firmware_warranty_software_version() {
    let mut ecu = Ecu::new(Vec::new());
    let mut d = [0u8; 8];
    d[0..4].copy_from_slice(&be32(0x2024_0115));
    d[4..8].copy_from_slice(&be32(0xDEAD_BEEF));
    decode(&mut ecu, ID_STATUS5, &d);
    assert_eq!(ecu.firmware_version(), 0xDEAD_BEEF);
    assert_eq!(ecu.warranty_date(), 0x2024_0115);

    let mut ecu = Ecu::new(Vec::new());
    decode(&mut ecu, ID_STATUS5, &[0, 0, 0, 0, 0x04, 0x45, 0x40, 0x0C]);
    let sv = ecu.software_version();
    assert_eq!((sv.motor_rated_power_kw, sv.motor_max_speed_kmh), (4, 45));
    assert_eq!(sv.base_version, "4.0");
    assert_eq!(sv.app_version, "12");
}

#[test]
fn config_frames_and_ebs_echo() {
    let mut ecu = Ecu::new(Vec::new());
    decode(&mut ecu, 0x7E9, &be16(0x1B75));
    decode(&mut ecu, 0x7EA, &be16(0x0F99));
    decode(&mut ecu, 0x7EB, &[0x64]);
    decode(&mut ecu, 0x7EC, &[0x7E]);
    decode(&mut ecu, 0x7EE, &be16(0x5208));
    decode(&mut ecu, 0x7EF, &be16(0x03E8));
    decode(&mut ecu, ID_EBS_STATUS, &[0x15, 0xE0, 0x03, 0xE8]);
    let c = ecu.config_report();
    assert_eq!(c.over_voltage_threshold_mv, 70_290);
    assert_eq!(c.under_voltage_threshold_mv, 39_930);
    assert_eq!(c.speed_limit_ratio, 100);
    assert_eq!(c.wheel_circumference_cm, 126);
    assert_eq!(c.max_phase_current_ma, 210_000);
    assert_eq!(c.startup_phase_current_ma, 10_000);
    assert_eq!(ecu.accepted_regen_voltage(), 56_000);
    assert_eq!(ecu.accepted_regen_current(), 10_000);
}

#[test]
fn bcd_and_version_formatting() {
    assert_eq!(bcd_byte_to_decimal(0x04), 4);
    assert_eq!(bcd_byte_to_decimal(0x45), 45);
    assert_eq!(bcd_byte_to_decimal(0xAB), 0xAB);
    assert_eq!(format_bcd_version(0x40), "4.0");
    assert_eq!(format_app_version(0x0C), "12");
}

#[test]
fn kers_control_frames_carry_the_commanded_state() {
    let mut ecu = Ecu::new(Vec::new());
    let mut dev = FakeCan::default();
    ecu.set_powered(PowerState::On, 0);
    ecu.set_kers_enabled(true, 0, &mut dev);
    assert_eq!(dev.tx_ids(), vec![0x4E2, 0x4E0]);
    // EBS Set: 56000/10 = 0x15E0 mV, 10000/10 = 0x03E8 mA.
    assert_eq!(dev.tx[0].bytes(), &[0x15, 0xE0, 0x03, 0xE8]);
    // Control: gear-mode | KERS.
    assert_eq!(dev.tx[1].bytes(), &[0x05]);
}

// -------------------------------------------------------------- power gate

#[test]
fn power_unknown_before_first_read_allows_fresh_frame_tx() {
    let mut ecu = Ecu::new(Vec::new());
    let mut dev = FakeCan::default();
    assert_eq!(ecu.power_state(), PowerState::Unknown);
    // No frame has ever arrived: nothing proves the controller is listening.
    ecu.set_boost_enabled(true, 0, &mut dev);
    assert!(dev.tx.is_empty());

    // A fresh well-formed frame is that evidence, and authorises the transmit.
    ecu.handle_frame(
        &Frame::new(ID_STATUS1, &status1_data(4800, 0, 0, 0, 0)),
        0,
        &mut dev,
    );
    assert_eq!(dev.tx_ids(), vec![0x4E2, 0x4E0]);
}

#[test]
fn power_unknown_uses_two_second_frame_window() {
    let mut ecu = Ecu::new(Vec::new());
    let mut dev = FakeCan::default();
    ecu.handle_frame(
        &Frame::new(ID_STATUS1, &status1_data(4800, 0, 0, 0, 0)),
        0,
        &mut dev,
    );
    dev.tx.clear();
    ecu.set_boost_enabled(true, 1_999, &mut dev);
    assert_eq!(dev.tx_ids(), vec![0x4E2, 0x4E0]);
    dev.tx.clear();
    // 2000 ms of silence is no longer evidence of liveness.
    ecu.set_boost_enabled(true, 2_000, &mut dev);
    assert!(dev.tx.is_empty());
}

#[test]
fn tx_blocked_when_power_off() {
    let mut ecu = Ecu::new(Vec::new());
    let mut dev = FakeCan::default();
    ecu.set_powered(PowerState::On, 0);
    ecu.set_boost_enabled(true, 0, &mut dev);
    assert_eq!(dev.tx_ids(), vec![0x4E2, 0x4E0]);
    dev.tx.clear();

    ecu.set_powered(PowerState::Off, 10);
    ecu.set_boost_enabled(true, 10, &mut dev);
    assert!(dev.tx.is_empty());
}

#[test]
fn power_observed_off_blocks_fresh_frame() {
    let mut ecu = Ecu::new(Vec::new());
    let mut dev = FakeCan::default();
    ecu.set_powered(PowerState::On, 0);
    ecu.set_powered(PowerState::Off, 10);
    // A commanded-off rail outranks a frame that was already on the wire.
    ecu.handle_frame(
        &Frame::new(ID_STATUS1, &status1_data(4800, 0, 0, 0, 0)),
        10,
        &mut dev,
    );
    assert!(dev.tx.is_empty());
    ecu.set_boost_enabled(true, 10, &mut dev);
    assert!(dev.tx.is_empty());
}

#[test]
fn status_request_payload_is_one() {
    let mut ecu = Ecu::new(Vec::new());
    let mut dev = FakeCan::default();
    ecu.set_powered(PowerState::On, 0);
    ecu.request_status(0, &mut dev);
    assert_eq!(dev.tx.len(), 1);
    assert_eq!(dev.tx[0].id, TX_STATUS_REQUEST);
    assert_eq!(dev.tx[0].bytes(), &[0x01]);
}

#[test]
fn commanded_state_asserted_once_on_first_frame() {
    let mut ecu = Ecu::new(Vec::new());
    let mut dev = FakeCan::default();
    ecu.set_powered(PowerState::On, 0);

    ecu.handle_frame(&Frame::new(ID_STATUS4, &[0]), 2_500, &mut dev);
    assert_eq!(dev.tx_ids(), vec![0x4E2, 0x4E0]);

    dev.tx.clear();
    ecu.handle_frame(&Frame::new(ID_STATUS4, &[0]), 3_000, &mut dev);
    assert!(dev.tx.is_empty());
}

#[test]
fn gears_resent_after_power_cycle() {
    let mut ecu = Ecu::new(vec![100, 150, 200]);
    let mut dev = FakeCan::default();
    ecu.set_powered(PowerState::On, 0);
    ecu.handle_frame(
        &Frame::new(ID_STATUS1, &status1_data(4800, 0, 0, 0, 0)),
        0,
        &mut dev,
    );
    assert_eq!(dev.tx.iter().filter(|f| f.id == 0x4E1).count(), 3);

    // The rail drops: the controller comes back with none of it.
    ecu.set_powered(PowerState::Off, 10);
    ecu.set_powered(PowerState::On, 20);
    dev.tx.clear();
    ecu.handle_frame(
        &Frame::new(ID_STATUS1, &status1_data(4800, 0, 0, 0, 0)),
        20,
        &mut dev,
    );
    assert_eq!(dev.tx.iter().filter(|f| f.id == 0x4E1).count(), 3);
    // ...and only once for the new power-up.
    dev.tx.clear();
    ecu.handle_frame(
        &Frame::new(ID_STATUS1, &status1_data(4800, 0, 0, 0, 0)),
        21,
        &mut dev,
    );
    assert_eq!(dev.tx.iter().filter(|f| f.id == 0x4E1).count(), 0);
}

#[test]
fn gear_ratios_are_sent_once_on_the_first_status1() {
    let mut ecu = Ecu::new(vec![100, 150, 200]);
    let mut dev = FakeCan::default();
    ecu.handle_frame(
        &Frame::new(ID_STATUS1, &status1_data(4800, 0, 0, 0, 0)),
        0,
        &mut dev,
    );
    let gear: Vec<_> = dev.tx.iter().filter(|f| f.id == 0x4E1).collect();
    assert_eq!(gear.len(), 3);
    assert_eq!(gear[0].bytes(), &[100]);
    // A second Status1 must not resend.
    ecu.handle_frame(
        &Frame::new(ID_STATUS1, &status1_data(4800, 0, 0, 0, 0)),
        1,
        &mut dev,
    );
    assert_eq!(dev.tx.iter().filter(|f| f.id == 0x4E1).count(), 3);
}

// ------------------------------------------------------------------ faults

#[test]
fn fault_map_known_codes_and_unknown() {
    let (f, cfg) = map_fault(0x01);
    assert_eq!(f, FAULT_BATTERY_OVER_VOLTAGE);
    assert_eq!(cfg.description, "Battery over-voltage");
    assert!(!cfg.unknown);

    let (_, cfg) = map_fault(0x0D);
    assert_eq!(cfg.description, "Motor temperature protection");
    assert!(!cfg.unknown);

    // E20 is synthetic but must resolve like a reported code.
    let (f, cfg) = map_fault(20);
    assert_eq!(f, FAULT_ECU_COMM_LOST);
    assert_eq!(cfg.description, "ECU communication lost");
    assert!(!cfg.unknown);

    let (f, cfg) = map_fault(999);
    assert_eq!(f, 999);
    assert!(cfg.unknown);
    assert_eq!(cfg.description, "Unknown ECU fault code 999");

    let (f, _) = map_fault(0);
    assert_eq!(f, FAULT_NONE);
}

#[test]
fn diagnostics_commit_after_the_stability_window() {
    let mut d = Diagnostics::new();
    d.update(0x0B, 0);
    assert!(d.tick(499).is_none());
    assert_eq!(
        d.tick(500),
        Some(DiagEvent::Committed(FAULT_OVER_TEMPERATURE))
    );
    assert_eq!(d.current(), FAULT_OVER_TEMPERATURE);
}

#[test]
fn diagnostics_repeated_pending_does_not_starve_the_timer() {
    let mut d = Diagnostics::new();
    d.update(0x0B, 0);
    d.update(0x0B, 100);
    d.update(0x0B, 200);
    assert_eq!(
        d.tick(500),
        Some(DiagEvent::Committed(FAULT_OVER_TEMPERATURE))
    );
}

#[test]
fn diagnostics_transition_restarts_the_window() {
    let mut d = Diagnostics::new();
    d.update(0x0B, 0); // over-temperature, commits at 500
    d.update(0x06, 250); // MOSFET, replaces → commits at 750
    assert!(d.tick(500).is_none());
    assert_eq!(d.tick(750), Some(DiagEvent::Committed(6)));
}

#[test]
fn diagnostics_clear_needs_five_seconds_and_repeats_do_not_starve() {
    let mut d = Diagnostics::new();
    d.update(0x0B, 0);
    assert_eq!(
        d.tick(500),
        Some(DiagEvent::Committed(FAULT_OVER_TEMPERATURE))
    );

    d.update(0, 600);
    d.update(0, 700);
    d.update(0, 800);
    assert!(d.tick(5_599).is_none());
    assert_eq!(d.tick(5_600), Some(DiagEvent::Cleared));
    assert_eq!(d.current(), FAULT_NONE);

    // Returning to the committed state cancels the opposite transition.
    d.update(0x0B, 6_000);
    d.update(0, 6_100);
    assert!(d.tick(6_599).is_none());
}

// ------------------------------------------------------------------ kers

#[test]
fn battery_temp_precedence_is_slot_independent() {
    let cases = [
        (TempState::Hot, TempState::Cold, TempState::Hot),
        (TempState::Cold, TempState::Hot, TempState::Hot),
        (TempState::Cold, TempState::Unknown, TempState::Cold),
        (TempState::Unknown, TempState::Ideal, TempState::Unknown),
    ];
    for (a, b, want) in cases {
        let mut t = BatteryTracker::default();
        t.set_state(0, true, a);
        t.set_state(1, true, b);
        assert_eq!(t.active_temp_state(), want, "({a:?},{b:?})");
    }
    let t = BatteryTracker::default();
    assert_eq!(t.active_temp_state(), TempState::Unknown);
    assert!(!t.dual_active());
    let mut t = BatteryTracker::default();
    t.set_state(0, true, TempState::Ideal);
    t.set_state(1, true, TempState::Ideal);
    assert!(t.dual_active());
}

#[test]
fn temp_state_and_reason_mapping() {
    assert_eq!(parse_temp_state("cold"), TempState::Cold);
    assert_eq!(parse_temp_state("hot"), TempState::Hot);
    assert_eq!(parse_temp_state("ideal"), TempState::Ideal);
    assert_eq!(parse_temp_state("nonsense"), TempState::Unknown);
    assert_eq!(reason_for_temp(TempState::Ideal), KersReason::None);
    assert_eq!(reason_for_temp(TempState::Unknown), KersReason::Unknown);
    // The wire value keeps the public enum stable: unknown reports as none.
    assert_eq!(KersReason::Unknown.wire(), "none");
    assert_eq!(KersReason::Cold.wire(), "cold");
}

#[test]
fn kers_enables_only_after_the_ready_delay() {
    let mut k = KersController::new();
    assert_eq!(
        k.set_temp_state(TempState::Ideal).reason,
        Some(KersReason::None)
    );
    k.set_ready_to_drive(true, 1_000);
    assert!(k.tick(2_499).enable.is_none());
    let a = k.tick(2_500);
    assert_eq!(a.enable, Some(true));
    assert_eq!(a.reason, Some(KersReason::None));
    assert!(k.enabled());
}

#[test]
fn kers_duplicate_ready_does_not_restart_the_delay() {
    let mut k = KersController::new();
    k.set_temp_state(TempState::Ideal);
    k.set_ready_to_drive(true, 0);
    k.set_ready_to_drive(true, 100); // duplicate edge: ignored
    assert_eq!(k.tick(1_500).enable, Some(true));
}

#[test]
fn kers_leaving_ready_cancels_and_reentry_gets_the_full_delay() {
    let mut k = KersController::new();
    k.set_temp_state(TempState::Ideal);
    k.set_ready_to_drive(true, 0);
    assert_eq!(k.set_ready_to_drive(false, 100).enable, None); // was not enabled
    assert!(k.tick(400).enable.is_none());
    k.set_ready_to_drive(true, 500);
    assert!(k.tick(1_900).enable.is_none());
    assert_eq!(k.tick(2_000).enable, Some(true));
}

#[test]
fn kers_unknown_temperature_disables_when_ready_and_stopped() {
    let mut k = KersController::new();
    k.set_temp_state(TempState::Ideal);
    k.set_ready_to_drive(true, 0);
    assert_eq!(k.tick(1_500).enable, Some(true));
    let a = k.set_temp_state(TempState::Unknown);
    assert_eq!(a.enable, Some(false));
    assert_eq!(a.reason, Some(KersReason::Unknown));
    assert!(!k.enabled());
}

#[test]
fn kers_settings_disabled_inhibits_even_when_ideal() {
    let mut k = KersController::new();
    k.set_temp_state(TempState::Ideal);
    k.set_ready_to_drive(true, 0);
    assert_eq!(k.set_settings_enabled(false).enable, None); // engine not ready yet
    assert_eq!(k.tick(1_500).enable, Some(false));
    assert!(!k.enabled());
    // Re-enabling while ready and stopped turns it back on.
    assert_eq!(k.set_settings_enabled(true).enable, Some(true));
}

#[test]
fn kers_setting_enabled_reads_disabled_and_false_as_off() {
    assert!(kers_setting_enabled("enabled"));
    assert!(kers_setting_enabled(""));
    assert!(!kers_setting_enabled("disabled"));
    assert!(!kers_setting_enabled("false"));
}

// ------------------------------------------------------------------ regen

#[test]
fn regen_reasons_and_envelope() {
    let off = compute_regen(true, KersReason::Cold, 100, 50_000, 56_000, 10_000);
    assert!(!off.available);
    assert_eq!(off.reason, "cold");

    let stand = compute_regen(true, KersReason::None, 50, 50_000, 56_000, 10_000);
    assert_eq!(stand.reason, "standstill");

    let policy_off = compute_regen(false, KersReason::None, 100, 50_000, 56_000, 10_000);
    assert_eq!(policy_off.reason, "off");

    // No accepted caps yet: available, no expected envelope.
    let unknown_caps = compute_regen(true, KersReason::None, 100, 50_000, 0, 0);
    assert!(unknown_caps.available);
    assert_eq!(unknown_caps.expected_ma, 0);

    // Voltage at the cap: regen fully cancelled.
    let full = compute_regen(true, KersReason::None, 100, 60_000, 56_000, 10_000);
    assert!(!full.available);
    assert_eq!(full.reason, "full");

    // Below the cap: authority = 10000/10 - 100 = 900 counts → 9000 mA.
    let ok = compute_regen(true, KersReason::None, 100, 55_000, 56_000, 10_000);
    assert!(ok.available);
    assert_eq!(ok.expected_ma, 9_000);
}

#[test]
fn observed_current_overrides_the_model() {
    let predicted = compute_regen(true, KersReason::Cold, 100, 50_000, 56_000, 10_000);
    assert!(!predicted.available);
    let observed = apply_observed_regen(predicted, -500);
    assert!(observed.available);
    assert_eq!(observed.reason, "none");
    // Small negative noise does not.
    assert!(!apply_observed_regen(predicted, -100).available);
}

// ------------------------------------------------------------------ link watcher

fn sample(state: LinkState, counters: Option<LinkCounters>) -> LinkSample {
    LinkSample { state, counters }
}

fn counters() -> LinkCounters {
    LinkCounters {
        stats: Some(DeviceStats {
            bus_error: 40,
            error_passive: 4,
            bus_off: 1,
            ..Default::default()
        }),
        berr: Some(BerrCounter { tx: 255, rx: 0 }),
        ..Default::default()
    }
}

#[test]
fn link_watcher_bus_off_warns_once_with_prior_state_and_counters() {
    let mut w = LinkWatcher::new();
    w.observe(sample(LinkState::ErrorActive, None));
    w.observe(sample(LinkState::BusOff, Some(counters())));
    w.observe(sample(LinkState::BusOff, Some(counters())));
    w.observe(sample(LinkState::BusOff, Some(counters())));

    let warns: Vec<_> = w
        .events()
        .iter()
        .filter(|e| e.level == LinkLevel::Warn)
        .collect();
    assert_eq!(warns.len(), 1);
    assert_eq!(warns[0].from, Some(LinkState::ErrorActive));
    assert_eq!(warns[0].to, LinkState::BusOff);
    assert!(warns[0].counters.is_some());
    // One first-sample INFO plus one WARN.
    assert_eq!(w.events().len(), 2);
}

#[test]
fn link_watcher_recovery_logs_info_once() {
    let mut w = LinkWatcher::new();
    w.observe(sample(LinkState::BusOff, Some(counters()))); // first sample: found bus-off → WARN
    w.observe(sample(LinkState::ErrorActive, None));
    w.observe(sample(LinkState::ErrorActive, None));

    let warns = w
        .events()
        .iter()
        .filter(|e| e.level == LinkLevel::Warn)
        .count();
    let recoveries = w
        .events()
        .iter()
        .filter(|e| e.level == LinkLevel::Info && e.from == Some(LinkState::BusOff))
        .count();
    assert_eq!(warns, 1);
    assert_eq!(recoveries, 1);
}

#[test]
fn link_watcher_quiet_link_emits_one_startup_line() {
    let mut w = LinkWatcher::new();
    for _ in 0..10 {
        w.observe(sample(LinkState::ErrorActive, None));
    }
    assert_eq!(w.events().len(), 1);
    assert_eq!(w.events()[0].level, LinkLevel::Info);
}

#[test]
fn link_watcher_read_error_keeps_the_baseline() {
    let mut dev = FakeCan {
        link: vec![
            Some(sample(LinkState::ErrorActive, None)),
            None,
            None,
            Some(sample(LinkState::BusOff, Some(counters()))),
        ],
        ..FakeCan::default()
    };
    let mut w = LinkWatcher::new();
    for t in 1..=4 {
        w.poll(&mut dev, t * 1_000);
    }
    let warns: Vec<_> = w
        .events()
        .iter()
        .filter(|e| e.level == LinkLevel::Warn)
        .collect();
    assert_eq!(warns.len(), 1);
    assert_eq!(warns[0].from, Some(LinkState::ErrorActive));
}

#[test]
fn link_watcher_samples_once_per_second() {
    let mut dev = FakeCan {
        link: vec![
            Some(sample(LinkState::ErrorActive, None)),
            Some(sample(LinkState::BusOff, None)),
            Some(sample(LinkState::ErrorActive, None)),
        ],
        ..FakeCan::default()
    };
    let mut w = LinkWatcher::new();
    w.poll(&mut dev, 1_000);
    w.poll(&mut dev, 2_000);
    assert_eq!(w.events().len(), 2);
    // Jumping 60 s ahead samples at most once (no catch-up burst).
    w.poll(&mut dev, 62_000);
    assert_eq!(w.events().len(), 3);
}

// ------------------------------------------------------------------ odometer

fn temp_path(name: &str) -> std::path::PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("scootie-ecu-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    p.join("odometer.json")
}

#[test]
fn file_store_round_trips_version1_json() {
    let path = temp_path("roundtrip");
    let mut store = FileStore::new(&path);
    assert_eq!(store.load().unwrap(), None);
    store.save(123_456).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text, "{\"version\":1,\"odometer\":123456}\n");
    assert_eq!(store.load().unwrap(), Some(123_456));
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn file_store_rejects_a_foreign_cache() {
    let path = temp_path("foreign");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "{\"version\":2,\"odometer\":5}\n").unwrap();
    let mut store = FileStore::new(&path);
    assert!(store.load().is_err());
    std::fs::write(&path, "{\"version\":1}\n").unwrap();
    assert!(store.load().is_err());
    std::fs::write(&path, "not json").unwrap();
    assert!(store.load().is_err());
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn accept_status3_odometer_retries_unacknowledged_publication() {
    let path = temp_path("retry");
    let mut svc = Service::new(ServiceConfig::default(), Box::new(FileStore::new(&path)));
    let mut dev = FakeCan::default();
    svc.ecu_mut()
        .handle_frame(&Frame::new(ID_STATUS3, &be32(0)), 0, &mut dev);
    // The first valid zero requests publication...
    assert!(svc.accept_status3_odometer());
    // ...and until it is acknowledged, an identical Status3 must request it again.
    assert!(svc.accept_status3_odometer());
    assert!(svc.odometer_state().2);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

// ------------------------------------------------------ power gate on the bus

/// The real `scootie-broker`, as every harness test uses it: the service reads
/// the `vehicle` hash through a live client, so nothing about the gate is
/// mocked. The broker is located the same way the harness locates it.
struct Rig {
    broker: Option<BrokerProc>,
    client: Client,
    svc: Service,
}

impl Rig {
    fn new() -> Rig {
        let bin = broker_binary(None)
            .expect("scootie-broker not built\nrepro: cargo build -p scootie-bus");
        let dir = unique_run_dir(&default_base_dir());
        let mut broker = BrokerProc::start(&bin, &dir, "").expect("start broker");
        let client = broker
            .connect(Duration::from_secs(10))
            .expect("connect broker");
        let store = FileStore::new(dir.join("odometer.json"));
        let svc = Service::new(ServiceConfig::default(), Box::new(store));
        Rig {
            broker: Some(broker),
            client,
            svc,
        }
    }

    fn start(&mut self, dev: &mut dyn CanDevice, now: u64) {
        self.svc.start(&mut self.client, dev, now);
    }

    fn advance(&mut self, dev: &mut dyn CanDevice, now: u64) {
        self.svc.advance_to(&mut self.client, dev, now);
    }

    fn pump(&mut self, dev: &mut dyn CanDevice, now: u64) {
        self.svc.pump(&mut self.client, dev, now);
    }

    /// The `vehicle` hash as `scootie-vehicle` publishes it: only the fields
    /// named here, merged into whatever an earlier push left behind.
    fn push_vehicle(&mut self, fields: &[(&str, &str)]) {
        let fields: Vec<(String, Val)> = fields
            .iter()
            .map(|(k, v)| ((*k).to_string(), Val::Text((*v).to_string())))
            .collect();
        self.client
            .state_push(StateKey::Vehicle, &fields)
            .expect("push vehicle");
    }

    fn power(&mut self) -> PowerState {
        self.svc.ecu_mut().power_state()
    }

    /// Kill the broker, so the next `vehicle` read fails rather than returning
    /// a hash.
    fn kill_broker(&mut self) {
        self.broker = None;
    }
}

fn fresh_status1() -> Frame {
    Frame::new(ID_STATUS1, &status1_data(4800, 0, 0, 0, 0))
}

/// The reconnect seam with scripted reads: a frame is a receive and an error is
/// a transport failure. Opens succeed by default, writes are recorded, and
/// [`ReconnectTransport::fail_opens`] makes the socket unopenable; the schedule
/// itself is tested in the module.
#[derive(Clone, Default)]
struct ReconnectTransport {
    reads: Rc<RefCell<VecDeque<io::Result<Option<Frame>>>>>,
    written: Rc<RefCell<Vec<Frame>>>,
    /// When set, every open fails, as on a machine with no CAN interface.
    open_fails: Rc<Cell<bool>>,
}

impl ReconnectTransport {
    fn push_frame(&self, frame: Frame) {
        self.reads.borrow_mut().push_back(Ok(Some(frame)));
    }

    fn fail_read(&self, kind: io::ErrorKind) {
        self.reads
            .borrow_mut()
            .push_back(Err(io::Error::from(kind)));
    }

    fn fail_opens(&self) {
        self.open_fails.set(true);
    }

    fn tx_ids(&self) -> Vec<u32> {
        self.written.borrow().iter().map(|f| f.id).collect()
    }
}

impl CanTransport for ReconnectTransport {
    fn open(&mut self) -> io::Result<()> {
        if self.open_fails.get() {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        Ok(())
    }
    fn read(&mut self) -> io::Result<Option<Frame>> {
        self.reads.borrow_mut().pop_front().unwrap_or(Ok(None))
    }
    fn write(&mut self, frame: &Frame) -> io::Result<()> {
        self.written.borrow_mut().push(*frame);
        Ok(())
    }
    fn close(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A reconnect device on a hand-advanced clock, over the scripted transport.
fn reconnect_harness() -> (
    Rc<Cell<u64>>,
    ReconnectTransport,
    ReconnectingCanDevice<ReconnectTransport>,
) {
    let now = Rc::new(Cell::new(0u64));
    let transport = ReconnectTransport::default();
    let clock = {
        let now = now.clone();
        move || now.get()
    };
    let dev = ReconnectingCanDevice::new(transport.clone(), clock);
    (now, transport, dev)
}

fn powered_rig() -> Rig {
    let mut rig = Rig::new();
    rig.push_vehicle(&[
        ("state", "parked"),
        ("engine-power", "on"),
        ("main-power", "on"),
    ]);
    rig
}

#[test]
fn tx_blocked_until_both_rails_on() {
    let mut rig = Rig::new();
    let mut dev = FakeCan::default();
    // engine-power alone is not enough: the battery's 48 V rail must be up too.
    rig.push_vehicle(&[("state", "parked"), ("engine-power", "on")]);
    rig.start(&mut dev, 0);
    rig.advance(&mut dev, 0);
    assert_eq!(rig.power(), PowerState::Off);

    dev.rx.push(fresh_status1());
    rig.pump(&mut dev, 0);
    assert!(
        dev.tx.is_empty(),
        "a fresh frame opened a gate the rails had closed"
    );

    // The second rail completes the conjunction.
    rig.push_vehicle(&[("main-power", "on")]);
    rig.advance(&mut dev, 500);
    assert_eq!(rig.power(), PowerState::On);
    dev.rx.push(fresh_status1());
    rig.pump(&mut dev, 500);
    assert_eq!(dev.tx_ids(), vec![0x4E2, 0x4E0]);
}

#[test]
fn power_absent_fields_are_off_after_first_read() {
    let mut rig = Rig::new();
    let mut dev = FakeCan::default();
    // A successful read that carries neither rail field is still an observation.
    rig.push_vehicle(&[("state", "parked")]);
    rig.start(&mut dev, 0);
    rig.advance(&mut dev, 0);
    assert_eq!(rig.power(), PowerState::Off);

    dev.rx.push(fresh_status1());
    rig.pump(&mut dev, 0);
    assert!(dev.tx.is_empty());
}

#[test]
fn power_one_rail_without_partner_is_off() {
    let mut rig = Rig::new();
    let mut dev = FakeCan::default();
    rig.push_vehicle(&[("engine-power", "on"), ("main-power", "off")]);
    rig.start(&mut dev, 0);
    rig.advance(&mut dev, 0);
    assert_eq!(rig.power(), PowerState::Off);

    // The other rail alone is no better, and a removed field never revives
    // `Unknown` once a read has landed.
    rig.push_vehicle(&[("engine-power", "off"), ("main-power", "on")]);
    rig.advance(&mut dev, 500);
    assert_eq!(rig.power(), PowerState::Off);
}

#[test]
fn power_gate_refreshed_only_on_advance_grid() {
    let mut rig = Rig::new();
    let mut dev = FakeCan::default();
    rig.push_vehicle(&[
        ("state", "parked"),
        ("engine-power", "on"),
        ("main-power", "on"),
    ]);
    rig.start(&mut dev, 0);
    rig.advance(&mut dev, 0);
    assert_eq!(rig.power(), PowerState::On);

    // The rails drop, but only the 500 ms grid reads the hash: `pump` must not
    // move the gate, and neither must an advance inside the tick.
    rig.push_vehicle(&[("main-power", "off")]);
    rig.pump(&mut dev, 100);
    assert_eq!(rig.power(), PowerState::On, "pump moved the gate");
    rig.advance(&mut dev, 499);
    assert_eq!(
        rig.power(),
        PowerState::On,
        "the gate moved inside the tick"
    );
    rig.advance(&mut dev, 500);
    assert_eq!(rig.power(), PowerState::Off);
}

#[test]
fn failed_power_read_keeps_the_state() {
    let mut rig = Rig::new();
    let mut dev = FakeCan::default();
    rig.push_vehicle(&[("engine-power", "on"), ("main-power", "on")]);
    rig.start(&mut dev, 0);
    rig.advance(&mut dev, 0);
    assert_eq!(rig.power(), PowerState::On);

    rig.kill_broker();
    rig.advance(&mut dev, 500);
    assert_eq!(
        rig.power(),
        PowerState::On,
        "a failed read is not an observation"
    );
}

// ------------------------------------------------------ comm-lost watchdog

/// Construct a watcher past the boot grace: a frame at `base` and a power-on
/// edge far enough back that the boot grace has already expired.
fn watcher_past_grace(base: u64, speed: u16) -> CommLostWatcher {
    let mut w = CommLostWatcher::new();
    w.observe(Some(base), Some(base - 14_000), speed);
    w
}

/// A frame well past the raise threshold, and a power-on edge past the grace:
/// the state the probe path is exercised from.
fn stale_watcher(base: u64, speed: u16) -> CommLostWatcher {
    let mut w = CommLostWatcher::new();
    w.observe(Some(base - 7_000), Some(base - 14_000), speed);
    w
}

/// Drive the outage scenario to a raised episode: probe, second probe 3 s
/// later, then E20 1.5 s after that.
fn raised_watcher(base: u64) -> CommLostWatcher {
    let mut w = stale_watcher(base, 15);
    assert!(!w.evaluate_at(base, true));
    assert!(w.take_probe_request());
    assert!(
        !w.evaluate_at(base + 3_000, true),
        "raised before the second probe window"
    );
    assert!(w.take_probe_request());
    assert!(w.evaluate_at(base + 4_500, true), "outage not raised");
    w
}

#[test]
fn watchdog_ignores_unpowered_and_boot_grace() {
    // Unpowered: never probes, never raises, however stale.
    let mut w = watcher_past_grace(20_000, 15);
    assert!(!w.evaluate_at(60_000, false));
    assert!(!w.take_probe_request());
    assert!(!w.active());

    // Booting: powered at 0, still inside the 8 s grace.
    let mut w = CommLostWatcher::new();
    w.observe(Some(0), Some(0), 15);
    assert!(!w.evaluate_at(7_999, true));
    assert!(!w.take_probe_request());
    assert_eq!(w.probe_attempts(), 0);

    // A fresh frame needs no probe.
    let mut w = CommLostWatcher::new();
    w.observe(Some(20_000), Some(0), 15);
    assert!(!w.evaluate_at(20_000, true));
    assert!(!w.take_probe_request());
}

#[test]
fn watchdog_two_probes_then_e20_including_failed_sends() {
    // A failed send still consumes the attempt: the watcher counts a probe when
    // it falls due, and `CanDevice::send` has no failure channel, so the count
    // never depends on the frame reaching the wire.
    let base = 20_000u64;
    let mut w = watcher_past_grace(base, 15);
    let mut probes = 0;
    for tick in 0..=14u64 {
        let now = base + tick * 500;
        assert!(
            !w.evaluate_at(now, true),
            "raised early at {} ms",
            tick * 500
        );
        if w.take_probe_request() {
            probes += 1;
            assert!(matches!(tick * 500, 3_000 | 6_000), "probe at wrong time");
        }
    }
    assert!(
        w.evaluate_at(base + 7_500, true),
        "no E20 after the second probe window"
    );
    assert!(w.active());
    assert_eq!(probes, 2, "probe count");
    assert_eq!(w.probe_attempts(), 2);
    // Probes never exceed two for one silence.
    for tick in 16..=120u64 {
        assert!(w.evaluate_at(base + tick * 500, true));
        assert!(!w.take_probe_request(), "probe {} after the cap", tick);
    }
    assert_eq!(w.probe_attempts(), 2);
}

#[test]
fn watchdog_probe_reply_prevents_e20() {
    let base = 20_000u64;
    // Without a retry: the first probe is answered inside its window.
    let mut w = stale_watcher(base, 15);
    assert!(!w.evaluate_at(base, true));
    assert!(w.take_probe_request());
    w.observe(Some(base + 1), Some(base - 14_000), 15);
    assert!(
        !w.evaluate_at(base + 1_500, true),
        "a valid reply did not prevent E20"
    );
    assert_eq!(w.probe_attempts(), 0, "a reply must reset the attempts");

    // On the retry: a frame between the probes resets them too.
    let mut w = stale_watcher(base, 15);
    assert!(!w.evaluate_at(base, true));
    assert!(w.take_probe_request());
    assert!(!w.evaluate_at(base + 3_000, true));
    assert!(w.take_probe_request());
    w.observe(Some(base + 3_001), Some(base - 14_000), 15);
    assert!(
        !w.evaluate_at(base + 4_500, true),
        "reply after the retry did not prevent E20"
    );
    assert_eq!(w.probe_attempts(), 0);
}

#[test]
fn watchdog_probe_cooldown_survives_replies() {
    let base = 20_000u64;
    let mut w = stale_watcher(base, 15);
    assert!(!w.evaluate_at(base, true));
    assert!(w.take_probe_request());
    // A reply resets the attempt counter but not the send cooldown.
    w.observe(Some(base + 100), Some(base - 14_000), 15);
    assert!(!w.evaluate_at(base + 1_500, true));
    assert!(!w.take_probe_request(), "probe inside the 3 s cooldown");
    assert!(!w.evaluate_at(base + 3_000, true));
    assert!(!w.take_probe_request(), "probe before 3 s silence");
    assert!(!w.evaluate_at(base + 3_100, true));
    assert!(w.take_probe_request(), "cooldown expired without a probe");
}

#[test]
fn watchdog_recovery_single_frame() {
    let base = 20_000u64;
    let mut w = raised_watcher(base);
    // An isolated frame keeps E20 raised...
    let first = base + 5_500;
    w.observe(Some(first), Some(base - 14_000), 15);
    assert!(w.evaluate_at(first, true), "a single frame cleared E20");
    // ...and one probe interval after the outage probe the watcher asks for
    // confirmation.
    let probe = first + 500;
    assert!(w.evaluate_at(probe, true));
    assert!(w.take_probe_request(), "no recovery probe");
    assert!(
        w.evaluate_at(probe + 500, true),
        "isolated frame cleared E20"
    );
    // A reply after that probe is the missing evidence.
    w.observe(Some(probe + 1), Some(base - 14_000), 15);
    assert!(
        !w.evaluate_at(probe + 1, true),
        "reply to the recovery probe did not clear"
    );
    assert!(!w.active());
}

#[test]
fn watchdog_recovery_sustained() {
    let base = 20_000u64;
    let mut w = raised_watcher(base);
    let since = base + 5_500;
    w.observe(Some(since), Some(base - 14_000), 15);
    assert!(w.evaluate_at(since, true));
    w.observe(Some(since + 500), Some(base - 14_000), 15);
    assert!(w.evaluate_at(since + 500, true), "cleared too early");
    w.observe(Some(since + 1_000), Some(base - 14_000), 15);
    assert!(
        !w.evaluate_at(since + 1_000, true),
        "sustained traffic not accepted"
    );
}

#[test]
fn watchdog_recovery_probe() {
    let base = 20_000u64;
    let mut w = raised_watcher(base);
    let first = base + 5_500;
    w.observe(Some(first), Some(base - 14_000), 15);
    assert!(w.evaluate_at(first, true), "a single frame cleared E20");
    // One probe interval after the outage probe, ask for confirmation.
    let probe_at = base + 6_000;
    assert!(w.evaluate_at(probe_at, true));
    assert!(w.take_probe_request(), "no recovery probe");
    w.observe(Some(probe_at + 1), Some(base - 14_000), 15);
    assert!(
        !w.evaluate_at(probe_at + 1, true),
        "confirmed recovery not accepted"
    );
}

#[test]
fn watchdog_transport_cause_raises_and_power_off_clears() {
    let base = 20_000u64;
    let mut w = stale_watcher(base, 15);
    w.set_transport_cause(Some("CAN link can0 is BUS-OFF"));
    assert!(w.evaluate_at(base, true));
    assert_eq!(w.failure_cause(), Some("CAN link can0 is BUS-OFF"));
    assert!(!w.take_probe_request(), "probed a failed transport");
    // Power removed: monitoring stops, and the clear is not a recovery.
    assert!(!w.evaluate_at(base + 1_000, false));
    assert!(!w.active());
    let events = w.drain_events();
    assert!(
        events.contains(&WatchdogEvent::ClearedPowerOff),
        "{events:?}"
    );
    // Power back on restarts the grace window; the cause is gone.
    w.set_transport_cause(None);
    w.observe(Some(base), Some(base + 2_000), 15);
    assert!(!w.evaluate_at(base + 2_000, true), "power-on grace missing");
    assert!(
        !w.evaluate_at(base + 2_000 + 8_000, true),
        "raised without probing"
    );
}

#[test]
fn watchdog_frame_age_clamped_to_power_on_edge() {
    // The controller's last frame predates this power cycle by minutes.
    let mut w = CommLostWatcher::new();
    w.observe(Some(0), Some(100_000), 12);
    assert!(
        !w.evaluate_at(107_999, true),
        "raised inside the boot grace"
    );
    assert!(!w.take_probe_request());
    // Grace expires: age is measured from the edge, so the carried timestamp
    // cannot trip E20 instantly.
    assert!(
        !w.evaluate_at(108_000, true),
        "carried timestamp raised E20 at grace expiry"
    );
    assert!(w.take_probe_request(), "no probe after grace");
    assert!(!w.evaluate_at(111_000, true));
    assert!(w.take_probe_request());
    assert!(
        w.evaluate_at(112_500, true),
        "silence after grace did not raise"
    );
}

#[test]
fn watchdog_silent_at_rest_logged_not_gated() {
    let base = 20_000u64;
    let mut w = stale_watcher(base, 0);
    let first = base + 60_000;
    assert!(!w.evaluate_at(first, true));
    assert!(w.silent_at_rest(), "at-rest silence must be recorded");
    assert!(w.take_probe_request());
    assert!(!w.evaluate_at(first + 3_000, true));
    assert!(w.take_probe_request());
    assert!(
        w.evaluate_at(first + 4_500, true),
        "speed 0 must not gate E20"
    );
    // The log line edges once, not every tick.
    assert!(w.evaluate_at(first + 5_000, true));
    let events = w.drain_events();
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, WatchdogEvent::SilentAtRest { .. }))
            .count(),
        1,
        "{events:?}"
    );
}

#[test]
fn diagnostics_reset_drops_pending_debounce() {
    let mut d = Diagnostics::new();
    d.update(FAULT_OVER_TEMPERATURE, 0);
    d.reset();
    assert_eq!(d.current(), FAULT_NONE);
    assert_eq!(d.tick(10_000), None, "a reset must drop the pending commit");
}

#[test]
fn ecu_liveness_accessors_and_invalidation() {
    let mut ecu = Ecu::new(Vec::new());
    let mut dev = FakeCan::default();
    assert!(!ecu.saw_frame());
    assert_eq!(ecu.last_frame_ms(), None);
    assert_eq!(ecu.power_on_ms(), None);

    ecu.set_powered(PowerState::On, 7);
    assert_eq!(ecu.power_on_ms(), Some(7));
    ecu.handle_frame(
        &Frame::new(ID_STATUS2, &[20, 0, 0, 0, 0, 11, 0, 0]),
        5,
        &mut dev,
    );
    assert!(ecu.saw_frame());
    assert_eq!(ecu.last_frame_ms(), Some(5));
    assert_eq!(ecu.fault_code(), 11);
    ecu.invalidate_fault();
    assert_eq!(ecu.fault_code(), 0);
}

/// Implements only the three required methods: default methods on `CanDevice`
/// must let minimal implementations compile unchanged.
struct MinimalCan;

impl CanDevice for MinimalCan {
    fn recv(&mut self) -> Option<Frame> {
        None
    }
    fn send(&mut self, _frame: &Frame) {}
    fn link_sample(&mut self) -> Option<LinkSample> {
        None
    }
}

#[test]
fn can_device_defaults_are_no_ops() {
    let mut dev = MinimalCan;
    assert_eq!(dev.unavailable(), None);
    dev.note_frame_accepted();
}

#[test]
fn link_watcher_failure_attribution_expires() {
    for (state, want_cause) in [
        (LinkState::BusOff, true),
        (LinkState::Stopped, true),
        (LinkState::Sleeping, true),
        (LinkState::ErrorActive, false),
    ] {
        let mut w = LinkWatcher::new();
        let mut dev = FakeCan {
            link: vec![Some(sample(state, None))],
            ..FakeCan::default()
        };
        w.poll(&mut dev, 1_000);
        match w.failure(1_000) {
            Some(cause) => {
                assert!(want_cause, "{state:?} must not be a cause");
                assert!(cause.contains(&state.name()), "{cause}");
            }
            None => assert!(!want_cause, "{state:?} must be a cause"),
        }
        // A sample older than three ticks cannot latch E20 forever.
        assert_eq!(
            w.failure(4_001),
            None,
            "{state:?} cause outlived its sample"
        );
    }
}

// ------------------------------------------------------------ E20 lifecycle

fn hash_int(h: &scootie_bus::broker::Hash, key: &str) -> Option<i64> {
    match h.get(key) {
        Some(Val::Int(v)) => Some(*v),
        _ => None,
    }
}

fn hash_text(h: &scootie_bus::broker::Hash, key: &str) -> Option<String> {
    match h.get(key) {
        Some(Val::Text(v)) => Some(v.clone()),
        _ => None,
    }
}

/// Power both rails, report a real ECU fault, and let the controller fall
/// silent past the boot grace and both probe windows.
fn silent_after_fault(rig: &mut Rig, dev: &mut FakeCan) -> Vec<u64> {
    rig.push_vehicle(&[
        ("state", "parked"),
        ("engine-power", "on"),
        ("main-power", "on"),
    ]);
    rig.start(dev, 0);
    rig.advance(dev, 0);
    assert_eq!(rig.power(), PowerState::On);
    // Status2 temperature 20, fault code 11 (over-temperature).
    dev.rx
        .push(Frame::new(ID_STATUS2, &[20, 0, 0, 0, 0, 11, 0, 0]));
    rig.pump(dev, 0);
    assert_eq!(rig.svc.ecu_mut().fault_code(), 11);
    (500..=12_500)
        .step_by(500)
        .inspect(|&t| rig.advance(dev, t))
        .collect()
}

#[test]
fn comm_lost_overrides_status_and_invalidates_cached_fault() {
    let mut rig = Rig::new();
    let mut dev = FakeCan::default();
    let ticks = silent_after_fault(&mut rig, &mut dev);

    assert!(
        rig.svc.comm_lost_active(),
        "E20 not raised after the last tick"
    );
    assert_eq!(
        dev.tx.iter().filter(|f| f.id == 0x4EF).count(),
        2,
        "probe count"
    );
    // The cached ECU fault is invalidated, so recovery cannot republish it
    // without a fresh Status2.
    assert_eq!(rig.svc.ecu_mut().fault_code(), 0);
    // The status hash carries E20 even though no frame arrived to publish it.
    let hash = rig.client.state_get(StateKey::EngineEcu).unwrap();
    assert_eq!(hash_int(&hash, "fault:code"), Some(20));
    assert_eq!(
        hash_text(&hash, "fault:description").as_deref(),
        Some("ECU communication lost")
    );
    // One bus fault raise per episode: the previous ECU code is retired.
    assert!(rig.client.set_has("engine-ecu:fault", "20").unwrap());
    assert!(!rig.client.set_has("engine-ecu:fault", "11").unwrap());
    // A frame during the episode reports its own status; the override keeps the
    // published fault at E20 instead of overwriting it with the raw code.
    dev.rx
        .push(Frame::new(ID_STATUS2, &[20, 0, 0, 0, 0, 0, 0, 0]));
    rig.pump(&mut dev, 12_500);
    let hash = rig.client.state_get(StateKey::EngineEcu).unwrap();
    assert_eq!(hash_int(&hash, "fault:code"), Some(20));
    assert_eq!(
        hash_text(&hash, "fault:description").as_deref(),
        Some("ECU communication lost")
    );
    assert!(ticks.last() == Some(&12_500));
    assert_eq!(
        rig.svc
            .drain_watchdog_events()
            .iter()
            .filter(|e| matches!(e, WatchdogEvent::Raised { .. }))
            .count(),
        1
    );
}

#[test]
fn comm_lost_clear_republishes_ecu_fault() {
    let mut rig = Rig::new();
    let mut dev = FakeCan::default();
    silent_after_fault(&mut rig, &mut dev);
    assert!(rig.svc.comm_lost_active());

    // The controller answers: a fresh Status2 still reporting code 11.
    dev.rx
        .push(Frame::new(ID_STATUS2, &[20, 0, 0, 0, 0, 11, 0, 0]));
    rig.pump(&mut dev, 12_500);
    rig.advance(&mut dev, 13_000);
    rig.advance(&mut dev, 13_500);
    assert!(
        rig.svc.comm_lost_active(),
        "one frame cleared E20 before confirmation"
    );
    // One probe interval after the outage probe, confirm the resumed traffic.
    rig.advance(&mut dev, 14_000);
    assert_eq!(
        dev.tx.iter().filter(|f| f.id == 0x4EF).count(),
        3,
        "no recovery probe"
    );
    // A reply after that probe clears the episode.
    dev.rx.push(fresh_status1());
    rig.pump(&mut dev, 15_000);
    rig.advance(&mut dev, 15_000);
    assert!(
        !rig.svc.comm_lost_active(),
        "confirmed recovery did not clear E20"
    );

    // The last ECU-reported code is republished, not E20.
    let hash = rig.client.state_get(StateKey::EngineEcu).unwrap();
    assert_eq!(hash_int(&hash, "fault:code"), Some(11));
    assert_eq!(
        hash_text(&hash, "fault:description").as_deref(),
        Some("Over-temperature")
    );
    assert!(!rig.client.set_has("engine-ecu:fault", "20").unwrap());
    // Diagnostics resumes with the code and commits through the normal debounce.
    rig.advance(&mut dev, 15_500);
    assert!(rig.client.set_has("engine-ecu:fault", "11").unwrap());
}

// ------------------------------------------------- transport unavailability

#[test]
fn unavailable_cleared_by_valid_status1_only() {
    let mut rig = powered_rig();
    let (now, transport, mut dev) = reconnect_harness();
    rig.start(&mut dev, 0);
    rig.advance(&mut dev, 0);
    assert_eq!(
        dev.unavailable(),
        None,
        "a fresh socket is not a failed transport"
    );

    // A first real failure latches; a successful reopen does not clear it.
    transport.fail_read(io::ErrorKind::BrokenPipe);
    rig.pump(&mut dev, 0);
    assert_eq!(dev.unavailable(), Some(UNAVAILABLE_CAUSE));
    now.set(500);
    rig.pump(&mut dev, 500);
    assert_eq!(
        dev.unavailable(),
        Some(UNAVAILABLE_CAUSE),
        "open is not acceptance"
    );

    transport.written.borrow_mut().clear();
    transport.push_frame(fresh_status1());
    rig.pump(&mut dev, 500);
    assert_eq!(
        dev.unavailable(),
        None,
        "a well-formed Status1 clears the latch"
    );
    let ids: Vec<u32> = transport.written.borrow().iter().map(|f| f.id).collect();
    assert!(
        ids.contains(&scootie_ecu::can::TX_CONTROL) && ids.contains(&scootie_ecu::can::TX_EBS_SET),
        "first valid Status1 after reconnect must transmit control frames, got {ids:#x?}"
    );
}

#[test]
fn unavailable_not_cleared_by_unknown_frame() {
    let mut rig = powered_rig();
    let (now, transport, mut dev) = reconnect_harness();
    rig.start(&mut dev, 0);
    rig.advance(&mut dev, 0);

    transport.fail_read(io::ErrorKind::BrokenPipe);
    rig.pump(&mut dev, 0);
    assert_eq!(dev.unavailable(), Some(UNAVAILABLE_CAUSE));
    now.set(500);
    rig.pump(&mut dev, 500);

    // An ID the decoder does not consume is raw traffic, not liveness.
    transport.push_frame(Frame::new(0x123, &[1, 2, 3]));
    rig.pump(&mut dev, 500);
    assert_eq!(dev.unavailable(), Some(UNAVAILABLE_CAUSE));
}

#[test]
fn unavailable_not_cleared_by_short_frame() {
    let mut rig = powered_rig();
    let (now, transport, mut dev) = reconnect_harness();
    rig.start(&mut dev, 0);
    rig.advance(&mut dev, 0);

    transport.fail_read(io::ErrorKind::BrokenPipe);
    rig.pump(&mut dev, 0);
    assert_eq!(dev.unavailable(), Some(UNAVAILABLE_CAUSE));
    now.set(500);
    rig.pump(&mut dev, 500);

    // Status1 needs eight bytes; a short one is dispatched but not liveness.
    transport.push_frame(Frame::new(ID_STATUS1, &[0, 0]));
    rig.pump(&mut dev, 500);
    assert_eq!(dev.unavailable(), Some(UNAVAILABLE_CAUSE));
}

#[test]
fn boot_silent_powered_ecu_probes_are_transmitted() {
    let mut rig = powered_rig();
    let (_now, transport, mut dev) = reconnect_harness();
    rig.start(&mut dev, 0);
    rig.advance(&mut dev, 0);
    assert_eq!(dev.unavailable(), None);

    // Nothing is heard. Inside the 8 s boot grace the watchdog sends no probe
    // (blind commanded-state assertions are separate traffic).
    rig.advance(&mut dev, 7_500);
    assert!(
        !transport.tx_ids().contains(&TX_STATUS_REQUEST),
        "probed during boot grace: {:?}",
        transport.tx_ids()
    );

    // At grace expiry the watchdog sends its first status request; the
    // reconnect wrapper must not treat "never heard from" as a transport
    // failure and swallow it.
    rig.advance(&mut dev, 8_000);
    assert!(
        transport.tx_ids().contains(&TX_STATUS_REQUEST),
        "watchdog probe was not transmitted: {:?}",
        transport.tx_ids()
    );
    assert_eq!(dev.unavailable(), None);
}

#[test]
fn reconnect_preserves_liveness() {
    let mut rig = powered_rig();
    let (now, transport, mut dev) = reconnect_harness();
    rig.start(&mut dev, 0);
    rig.advance(&mut dev, 0);

    transport.push_frame(fresh_status1());
    now.set(100);
    rig.pump(&mut dev, 100);
    assert_eq!(rig.svc.ecu_mut().last_frame_ms(), Some(100));
    assert!(rig.svc.ecu_mut().saw_frame());

    // The transport dies; the reconnect must not fabricate a fresh frame.
    transport.fail_read(io::ErrorKind::BrokenPipe);
    now.set(200);
    rig.pump(&mut dev, 200);
    assert_eq!(dev.unavailable(), Some(UNAVAILABLE_CAUSE));

    now.set(700);
    rig.advance(&mut dev, 700);
    assert_eq!(
        rig.svc.ecu_mut().last_frame_ms(),
        Some(100),
        "reopen changed liveness"
    );
    assert!(rig.svc.ecu_mut().saw_frame());
    assert_eq!(
        dev.unavailable(),
        Some(UNAVAILABLE_CAUSE),
        "open is not acceptance"
    );
}

#[test]
fn socket_outage_raises_e20_with_transport_cause() {
    let mut rig = powered_rig();
    let (now, transport, mut dev) = reconnect_harness();
    rig.start(&mut dev, 0);
    rig.advance(&mut dev, 0);

    transport.fail_read(io::ErrorKind::BrokenPipe);
    now.set(500);
    rig.pump(&mut dev, 500);
    assert_eq!(dev.unavailable(), Some(UNAVAILABLE_CAUSE));

    // Past the 8 s power-on grace with the socket down, the watchdog attributes
    // the silence to the transport and raises E20 without probing.
    now.set(8_500);
    rig.advance(&mut dev, 8_500);
    assert!(rig.svc.comm_lost_active(), "E20 raised after the grace");

    let events = rig.svc.drain_watchdog_events();
    assert!(
        events.iter().any(
            |e| matches!(e, WatchdogEvent::Unavailable { cause } if cause == UNAVAILABLE_CAUSE)
        ),
        "transport cause reported: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, WatchdogEvent::Raised { cause } if cause == UNAVAILABLE_CAUSE)),
        "E20 raise carries the cause: {events:?}"
    );
}

#[test]
fn first_open_failure_reports_transport_cause_after_grace() {
    let mut rig = powered_rig();
    let (now, transport, mut dev) = reconnect_harness();
    transport.fail_opens();
    rig.start(&mut dev, 0);
    rig.advance(&mut dev, 0);
    rig.pump(&mut dev, 0);
    assert_eq!(
        dev.unavailable(),
        Some(UNAVAILABLE_CAUSE),
        "a socket that never opened is a failed transport"
    );

    // Inside the boot grace nothing is raised, and no probe is written into a
    // socket that never opened.
    rig.advance(&mut dev, 7_500);
    assert!(!rig.svc.comm_lost_active());
    assert!(
        transport.tx_ids().is_empty(),
        "probed a socket that never opened: {:?}",
        transport.tx_ids()
    );

    // Past the grace the silence is attributed to the transport, not to a
    // controller that stopped answering.
    now.set(8_500);
    rig.advance(&mut dev, 8_500);
    assert!(rig.svc.comm_lost_active(), "E20 raised after the grace");

    let events = rig.svc.drain_watchdog_events();
    assert!(
        events.iter().any(
            |e| matches!(e, WatchdogEvent::Unavailable { cause } if cause == UNAVAILABLE_CAUSE)
        ),
        "transport cause reported: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, WatchdogEvent::Raised { cause } if cause == UNAVAILABLE_CAUSE)),
        "E20 raise carries the cause: {events:?}"
    );
}

// ---------------------------------------------------------- counter summary

#[test]
fn link_counters_text_full_case_keeps_expected_order() {
    let c = LinkCounters {
        stats: Some(DeviceStats {
            bus_error: 40,
            error_warning: 3,
            error_passive: 4,
            bus_off: 1,
            arbitration_lost: 2,
            restarts: 5,
        }),
        berr: Some(BerrCounter { tx: 255, rx: 7 }),
        rx_errors: 1,
        tx_errors: 120,
        rx_dropped: 0,
        tx_dropped: 3,
    };
    assert_eq!(
        c.to_text(),
        "bus-error=40 err-warn=3 err-passive=4 bus-off=1 arbit-lost=2 restarts=5 \
         rx-err=1 tx-err=120 rx-drop=0 tx-drop=3 berr-tx=255 berr-rx=7"
    );
}

#[test]
fn link_counters_text_without_xstats_starts_at_rx_err() {
    let c = LinkCounters {
        berr: Some(BerrCounter { tx: 255, rx: 7 }),
        rx_errors: 1,
        tx_errors: 120,
        rx_dropped: 0,
        tx_dropped: 3,
        ..Default::default()
    };
    assert_eq!(
        c.to_text(),
        "rx-err=1 tx-err=120 rx-drop=0 tx-drop=3 berr-tx=255 berr-rx=7"
    );
}

#[test]
fn link_counters_text_without_berr_ends_at_tx_drop() {
    let c = LinkCounters {
        stats: Some(DeviceStats {
            bus_error: 40,
            ..Default::default()
        }),
        rx_errors: 1,
        tx_errors: 120,
        rx_dropped: 0,
        tx_dropped: 3,
        ..Default::default()
    };
    assert_eq!(
        c.to_text(),
        "bus-error=40 err-warn=0 err-passive=0 bus-off=0 arbit-lost=0 restarts=0 \
         rx-err=1 tx-err=120 rx-drop=0 tx-drop=3"
    );
    assert_eq!(
        LinkCounters::default().to_text(),
        "rx-err=0 tx-err=0 rx-drop=0 tx-drop=0"
    );
}

// ------------------------------------------------------------ frame summary

#[test]
fn frame_summary_counts_every_raw_frame_sorted_and_resets() {
    let mut rig = Rig::new();
    let mut dev = FakeCan::default();
    rig.start(&mut dev, 0);
    // Raw traffic: unconsumed IDs count too, exactly as `dev.recv` returned them.
    dev.rx.push(Frame::new(0x123, &[0]));
    dev.rx.push(Frame::new(0x05, &[0]));
    dev.rx.push(fresh_status1());
    dev.rx.push(fresh_status1());
    dev.rx.push(Frame::new(0x123, &[1]));
    rig.pump(&mut dev, 0);

    rig.advance(&mut dev, 59_999);
    assert!(
        rig.svc.drain_frame_summaries().is_empty(),
        "summary before the period"
    );

    rig.advance(&mut dev, 60_000);
    assert_eq!(
        rig.svc.drain_frame_summaries(),
        vec!["CAN 60s: 5 frames from 3 IDs: 005 x1 123 x2 7E0 x2".to_string()]
    );
    // The counts reset: the next period only sees what arrives after it.
    rig.advance(&mut dev, 61_000);
    assert!(rig.svc.drain_frame_summaries().is_empty());
    dev.rx.push(fresh_status1());
    rig.pump(&mut dev, 61_000);
    rig.advance(&mut dev, 120_000);
    assert_eq!(
        rig.svc.drain_frame_summaries(),
        vec!["CAN 60s: 1 frames from 1 IDs: 7E0 x1".to_string()]
    );
}

#[test]
fn frame_summary_silent_when_no_frames_arrived() {
    let mut rig = Rig::new();
    let mut dev = FakeCan::default();
    rig.start(&mut dev, 0);
    rig.advance(&mut dev, 180_000);
    assert!(rig.svc.drain_frame_summaries().is_empty());
}

/// Graceful stop on SIGTERM: the CAN socket is closed through the device seam
/// and the 60 s frame-summary deadline is disarmed, so a late tick cannot
/// publish a summary after the stop.
#[test]
fn stop_closes_the_can_socket_and_disarms_the_frame_summary() {
    let mut rig = Rig::new();
    let mut dev = FakeCan::default();
    rig.start(&mut dev, 0);

    rig.svc.stop(&mut rig.client, &mut dev);
    assert_eq!(dev.shutdowns, 1, "stop must close the CAN socket");

    // Past the 60 s summary deadline: nothing may be produced after a stop.
    rig.advance(&mut dev, 120_000);
    assert!(
        rig.svc.drain_frame_summaries().is_empty(),
        "a stopped service must not fire the frame summary"
    );
}

#[test]
fn motion_proof_requires_a_fresh_status1_and_invalidates_after_a_stall() {
    let mut rig = Rig::new();
    let mut dev = FakeCan::default();
    rig.start(&mut dev, 0);
    rig.pump(&mut dev, 0); // initial batch is not continuity proof
    dev.rx.push(fresh_status1());
    rig.pump(&mut dev, 20);
    let h = rig.client.state_get(StateKey::EngineEcu).unwrap();
    assert_eq!(h.get("motion:stopped"), Some(&Val::Bool(true)));
    assert_eq!(hash_int(&h, "motion:sample-boottime-ms"), Some(0));
    let sequence = hash_int(&h, "motion:sequence");
    dev.rx.push(Frame::new(ID_STATUS2, &[0; 8]));
    rig.pump(&mut dev, 40);
    let h = rig.client.state_get(StateKey::EngineEcu).unwrap();
    assert_eq!(hash_int(&h, "motion:sequence"), sequence);
    assert_eq!(hash_int(&h, "motion:sample-boottime-ms"), Some(0));
    dev.rx.push(fresh_status1());
    rig.pump(&mut dev, 1000); // queued frame could predate the stall
    let h = rig.client.state_get(StateKey::EngineEcu).unwrap();
    assert_eq!(h.get("motion:stopped"), Some(&Val::Bool(false)));
    assert!(!h.contains_key("motion:sample-boottime-ms"));
    dev.rx
        .push(Frame::new(ID_STATUS1, &status1_data(4800, 0, 1, 0, 0)));
    rig.pump(&mut dev, 1020);
    let h = rig.client.state_get(StateKey::EngineEcu).unwrap();
    assert_eq!(
        h.get("motion:stopped"),
        Some(&Val::Bool(false)),
        "nonzero RPM vetoes zero integer speed"
    );
    assert_eq!(hash_int(&h, "motion:sample-boottime-ms"), Some(1000));
}

#[test]
fn saturated_can_drain_is_bounded_and_cannot_prove_stationary() {
    let mut rig = Rig::new();
    let mut dev = FakeCan::default();
    rig.start(&mut dev, 0);
    rig.pump(&mut dev, 0);
    for _ in 0..300 {
        dev.rx.push(fresh_status1());
    }
    rig.pump(&mut dev, 20);
    assert_eq!(dev.rx.len() - dev.rx_cursor, 44);
    let h = rig.client.state_get(StateKey::EngineEcu).unwrap();
    assert_eq!(h.get("motion:stopped"), Some(&Val::Bool(false)));
    rig.pump(&mut dev, 40);
    let h = rig.client.state_get(StateKey::EngineEcu).unwrap();
    assert_eq!(
        h.get("motion:stopped"),
        Some(&Val::Bool(false)),
        "residual backlog remains unproven"
    );
    dev.rx.push(fresh_status1());
    rig.pump(&mut dev, 60);
    let h = rig.client.state_get(StateKey::EngineEcu).unwrap();
    assert_eq!(h.get("motion:stopped"), Some(&Val::Bool(true)));
}

#[test]
fn mirrored_client_serves_watched_keys_and_idle_ticks_skip_redundant_motion_pushes() {
    use scootie_bus::broker::Hash;
    use scootie_bus::{BusError, DisconnectPolicy, FaultBus, MirroredClient, StateBus, StopHandle};
    use scootie_ecu::bus::mirror_spec;
    use std::sync::Arc;

    struct CountingBus<B> {
        inner: B,
        motion_pushes: usize,
    }

    impl<B: StateBus> StateBus for CountingBus<B> {
        fn state_get(&mut self, key: StateKey) -> Result<Hash, BusError> {
            self.inner.state_get(key)
        }
        fn state_push(
            &mut self,
            key: StateKey,
            fields: &[(String, Val)],
        ) -> Result<Vec<String>, BusError> {
            if key == StateKey::EngineEcu && fields.iter().any(|(k, _)| k == "motion:stopped") {
                self.motion_pushes += 1;
            }
            self.inner.state_push(key, fields)
        }
        fn get_field(&mut self, key: StateKey, field: &str) -> Result<Option<String>, BusError> {
            self.inner.get_field(key, field)
        }
    }

    impl<B: FaultBus> FaultBus for CountingBus<B> {
        fn fault_raise(&mut self, group: &str, code: &str) -> Result<bool, BusError> {
            self.inner.fault_raise(group, code)
        }
        fn fault_clear(&mut self, group: &str, code: &str) -> Result<bool, BusError> {
            self.inner.fault_clear(group, code)
        }
    }

    let dir = unique_run_dir(&default_base_dir());
    let socket = dir.join("bus.sock");
    let broker = scootie_bus::broker::Broker::new(
        scootie_bus::settings::Schema::load(),
        dir.join("settings.toml"),
    );
    broker.seed_settings().unwrap();
    let listener = scootie_bus::broker::bind(&socket).unwrap();
    let broker = Arc::new(broker);
    std::thread::spawn(move || {
        let _ = scootie_bus::broker::serve(broker, listener);
    });

    let mut writer = Client::connect(&socket).expect("connect writer");
    let stop = StopHandle::new().expect("stop handle");
    let mirrored = MirroredClient::builder(mirror_spec())
        .disconnect_policy(DisconnectPolicy::FallbackToClient)
        .stop(stop.clone())
        .connect(&socket)
        .expect("connect mirrored client");
    assert!(
        mirrored.is_mirror_connected(),
        "mirror should be seeded and connected"
    );

    let mut bus = CountingBus {
        inner: mirrored,
        motion_pushes: 0,
    };
    let mut svc = Service::new(
        ServiceConfig::default(),
        Box::new(FileStore::new(dir.join("odometer.json"))),
    );
    let mut dev = FakeCan::default();

    // Start publishes initial motion fields once.
    svc.start(&mut bus, &mut dev, 0);
    assert_eq!(bus.motion_pushes, 1);

    // Repeated unpowered idle ticks (500 ms spacing) must NOT spam motion:stopped.
    for tick in 0..10u64 {
        let now = tick * 500;
        svc.advance_to(&mut bus, &mut dev, now);
        svc.pump(&mut bus, &mut dev, now);
    }
    assert_eq!(
        bus.motion_pushes, 1,
        "idle unpowered ticks emitted redundant motion:stopped pushes"
    );

    let wait_field = |mirror: &scootie_bus::StateMirror, key: StateKey, field: &str, want: &str| {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while mirror.get_field(key, field).as_deref() != Some(want) {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(
                !left.is_zero(),
                "mirror did not observe {key:?}[{field}]={want:?}; got {:?}",
                mirror.get_field(key, field)
            );
            let g = mirror.generation();
            mirror.wait_change(g, left);
        }
    };

    // Push updates to all four watched keys (Settings, Vehicle, Battery0, Battery1)
    // and wait for the mirror to receive every subscribed field in memory.
    writer
        .state_push(
            StateKey::Settings,
            &[
                ("engine-ecu.boost".into(), Val::Text("true".into())),
                ("engine-ecu.kers".into(), Val::Text("enabled".into())),
                ("engine-ecu.kers-power".into(), Val::Text("9000".into())),
                (
                    "engine-ecu.kers-power-dual".into(),
                    Val::Text("15000".into()),
                ),
            ],
        )
        .unwrap();
    wait_field(
        bus.inner.mirror(),
        StateKey::Settings,
        "engine-ecu.boost",
        "true",
    );
    wait_field(
        bus.inner.mirror(),
        StateKey::Settings,
        "engine-ecu.kers",
        "enabled",
    );
    wait_field(
        bus.inner.mirror(),
        StateKey::Settings,
        "engine-ecu.kers-power",
        "9000",
    );
    wait_field(
        bus.inner.mirror(),
        StateKey::Settings,
        "engine-ecu.kers-power-dual",
        "15000",
    );
    svc.pump(&mut bus, &mut dev, 4_500);
    assert!(svc.ecu_mut().boost_enabled());

    writer
        .state_push(
            StateKey::Vehicle,
            &[
                ("state".into(), Val::Text("ready-to-drive".into())),
                ("engine-power".into(), Val::Text("on".into())),
                ("main-power".into(), Val::Text("on".into())),
            ],
        )
        .unwrap();
    wait_field(
        bus.inner.mirror(),
        StateKey::Vehicle,
        "state",
        "ready-to-drive",
    );
    wait_field(bus.inner.mirror(), StateKey::Vehicle, "engine-power", "on");
    wait_field(bus.inner.mirror(), StateKey::Vehicle, "main-power", "on");

    writer
        .state_push(
            StateKey::Battery0,
            &[
                ("state".into(), Val::Text("active".into())),
                ("temperature-state".into(), Val::Text("ideal".into())),
            ],
        )
        .unwrap();
    wait_field(bus.inner.mirror(), StateKey::Battery0, "state", "active");
    wait_field(
        bus.inner.mirror(),
        StateKey::Battery0,
        "temperature-state",
        "ideal",
    );

    writer
        .state_push(
            StateKey::Battery1,
            &[
                ("state".into(), Val::Text("active".into())),
                ("temperature-state".into(), Val::Text("ideal".into())),
            ],
        )
        .unwrap();
    wait_field(bus.inner.mirror(), StateKey::Battery1, "state", "active");
    wait_field(
        bus.inner.mirror(),
        StateKey::Battery1,
        "temperature-state",
        "ideal",
    );

    // Verify all four watched hashes are populated in the in-memory mirror.
    assert_eq!(
        bus.inner
            .mirror()
            .get_field(StateKey::Vehicle, "engine-power")
            .as_deref(),
        Some("on")
    );
    assert_eq!(
        bus.inner
            .mirror()
            .get_field(StateKey::Battery0, "temperature-state")
            .as_deref(),
        Some("ideal")
    );
    assert_eq!(
        bus.inner
            .mirror()
            .get_field(StateKey::Battery1, "temperature-state")
            .as_deref(),
        Some("ideal")
    );
    assert_eq!(
        bus.inner
            .mirror()
            .get_field(StateKey::Settings, "engine-ecu.boost")
            .as_deref(),
        Some("true")
    );

    // Service consumes Vehicle, Battery0, Battery1, Settings from MirroredClient.
    svc.advance_to(&mut bus, &mut dev, 5_000);
    assert_eq!(svc.ecu_mut().power_state(), PowerState::On);
    svc.pump(&mut bus, &mut dev, 5_000);
    assert!(svc.ecu_mut().boost_enabled());
    // Ready-to-drive KERS delay elapses 1500 ms after 5000 -> 6500.
    svc.advance_to(&mut bus, &mut dev, 6_500);
    assert!(svc.kers().enabled());
    // Dual-battery KERS power (15000 mA -> 0x05DC) should be in the last EBS Set frame.
    let last_ebs = dev
        .tx
        .iter()
        .rev()
        .find(|f| f.id == scootie_ecu::can::TX_EBS_SET)
        .expect("EBS Set frame emitted");
    assert_eq!(last_ebs.bytes(), &[0x15, 0xE0, 0x05, 0xDC]);

    // Transition: fresh STATUS1 pushes motion proof, stall clears it ONCE, further idle ticks emit 0.
    svc.pump(&mut bus, &mut dev, 6_500); // baseline for freshness window
    let pushes_before_fresh = bus.motion_pushes;
    dev.rx.push(fresh_status1());
    svc.pump(&mut bus, &mut dev, 6_520);
    assert_eq!(bus.motion_pushes, pushes_before_fresh + 1);
    let h = writer.state_get(StateKey::EngineEcu).unwrap();
    assert_eq!(h.get("motion:stopped"), Some(&Val::Bool(true)));

    // Stall (> 200 ms gap): emits exactly ONE clear push.
    svc.pump(&mut bus, &mut dev, 7_500);
    assert_eq!(bus.motion_pushes, pushes_before_fresh + 2);
    let h = writer.state_get(StateKey::EngineEcu).unwrap();
    assert_eq!(h.get("motion:stopped"), Some(&Val::Bool(false)));
    assert!(!h.contains_key("motion:sample-boottime-ms"));

    // Subsequent idle ticks emit ZERO additional clear pushes.
    for tick in 1..=6u64 {
        svc.pump(&mut bus, &mut dev, 7_500 + tick * 500);
    }
    assert_eq!(
        bus.motion_pushes,
        pushes_before_fresh + 2,
        "repeated stale ticks after clear must not re-push motion:stopped"
    );

    bus.inner.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn gear_ratios_diff_seen_settings_absent_and_idle_off_deadline() {
    let mut rig = Rig::new();
    let mut dev = FakeCan::default();
    rig.push_vehicle(&[("engine-power", "off"), ("main-power", "off")]);
    rig.start(&mut dev, 0);
    rig.advance(&mut dev, 500);
    // With ECU power observed off and no frames, next_deadline is None (no 2 Hz wake).
    assert_eq!(rig.svc.next_deadline(), None);

    // Power on, receive gear ratios + two status1 frames -> gear ratios pushed only once.
    rig.push_vehicle(&[
        ("engine-power", "on"),
        ("main-power", "on"),
        ("state", "ready-to-drive"),
    ]);
    rig.advance(&mut dev, 1_000);
    assert!(rig.svc.next_deadline().is_some());

    dev.rx
        .push(Frame::new(0x7E4, &[10, 20, 30, 40, 50, 60, 0, 0]));
    rig.pump(&mut dev, 1_050);
    let (_, gens1) = rig.client.state_get_gen(StateKey::EngineEcu).unwrap();
    let g1 = gens1.get("gear:high-current-ratio").copied();
    assert!(g1.is_some());

    // Second frame with unchanged gear ratios must not re-push the 6 gear ratio fields.
    dev.rx.push(fresh_status1());
    rig.pump(&mut dev, 1_100);
    let (_, gens2) = rig.client.state_get_gen(StateKey::EngineEcu).unwrap();
    assert_eq!(gens2.get("gear:high-current-ratio").copied(), g1);

    // Absent optional setting must not re-trigger boost CAN transmission every tick.
    let tx_before = dev.tx.len();
    for t in [1_150, 1_200, 1_250, 1_300] {
        rig.pump(&mut dev, t);
    }
    assert_eq!(
        dev.tx.len(),
        tx_before,
        "unchanged/absent settings must not re-trigger boost CAN transmission every tick"
    );
}

#[test]
fn async_file_store_persists_and_flushes_on_drop() {
    let path = temp_path("async-odometer");
    {
        let mut store = scootie_ecu::AsyncFileStore::new(&path);
        store.save(1234).unwrap();
        store.save(5678).unwrap();
    }
    let mut reader = FileStore::new(&path);
    assert_eq!(reader.load().unwrap(), Some(5678));
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}
