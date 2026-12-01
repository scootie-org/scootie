use super::*;

/// The four `notificationPriority()` branches the card depends on.
#[test]
fn priority_mapping_matches_severities() {
    assert_eq!(notification_priority(2, "warning"), 2);
    assert_eq!(notification_priority(2, "error"), 0);
    assert_eq!(notification_priority(0, "critical"), 0);
    assert_eq!(notification_priority(2, "info"), 4);
    assert_eq!(notification_priority(2, "success"), 3);
    assert_eq!(notification_priority(5, "debug"), 5);
    assert_eq!(notification_priority(9, "other"), 5);
}

/// The three simulated severities land on the styling classes the reference
/// captures show: warning → amber, error/critical → red.
#[test]
fn simulated_severities_style_as_reference() {
    assert_eq!(Severity::Warning.priority(), 2);
    assert_eq!(Severity::Error.priority(), 0);
    assert_eq!(Severity::Critical.priority(), 0);
    assert_eq!(Severity::Warning.kind(), "warning");
    assert_eq!(Severity::Error.kind(), "error");
    assert_eq!(Severity::Critical.kind(), "critical");
}
