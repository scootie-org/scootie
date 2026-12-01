use super::event_log_summary;
#[test]
fn event_logs_never_include_credentials_or_unrecognized_payloads() {
    for payload in [
        "access-granted:SECRET-UID",
        "phone-added:SECRET-TOKEN",
        "SECRET-PAYLOAD",
        "error:save-failed:SECRET-UID",
    ] {
        assert!(!event_log_summary(payload).1.contains("SECRET"));
    }
    assert_eq!(
        event_log_summary("access-granted:SECRET").1,
        "authentication accepted"
    );
    assert_eq!(
        event_log_summary("error:save-failed:SECRET").0,
        log::Level::Error
    );
}
