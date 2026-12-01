use super::*;
#[test]
fn suspend_time_expires_pre_sleep_admission_evidence() {
    let clock = PhysicalClock::BootTime(1_000);
    let shared = Admission::new();
    let mut admission = shared.lock().unwrap();
    admission.configure(0, true);
    admission.absent(0, clock.elapsed_at(1_100));
    admission.vehicle(VehicleState::Parked, clock.elapsed_at(1_100));
    assert!(admission.power_confirmed_off(0, clock.elapsed_at(1_100)));
    // No CPU time or reader tick occurs during this hour of sleep.
    let resumed = clock.elapsed_at(3_601_100);
    assert_eq!(resumed, 3_600_100);
    assert!(!admission.power_confirmed_off(0, resumed));
    assert!(admission.request_on(0, resumed, 1_000).is_err());
}
