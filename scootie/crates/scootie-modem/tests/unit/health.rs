use super::*;

#[test]
fn default_health_starts_normal() {
    let health = Health::default();
    assert_eq!(health.state, STATE_NORMAL);
    assert!(health.can_recover());
    assert!(!health.is_recovering());
    assert!(!health.is_terminal());
}

#[test]
fn finishing_a_non_recovery_attempt_is_a_no_op() {
    let mut health = Health::new();
    assert!(!health.finish_recovery_attempt());
    assert_eq!(health.state, STATE_NORMAL);
}

#[test]
fn a_successful_round_clears_the_counter() {
    let mut health = Health::new();
    health.start_recovery();
    assert!(health.is_recovering());
    health.mark_normal();
    assert_eq!(health.recovery_attempts, 0);
    assert!(!health.is_recovering());
}

#[test]
fn finishing_a_recovery_attempt_returns_to_normal() {
    let mut health = Health::new();
    health.start_recovery();
    assert!(health.finish_recovery_attempt());
    assert_eq!(health.state, STATE_NORMAL);
}

#[test]
fn a_failed_recovery_at_the_cap_waits_for_reboot() {
    let mut health = Health::new();
    health.recovery_attempts = MAX_RECOVERY_ATTEMPTS;
    health.mark_recovery_failed();
    assert_eq!(health.state, STATE_RECOVERY_FAILED_WAIT);
    assert!(health.is_terminal());
}
