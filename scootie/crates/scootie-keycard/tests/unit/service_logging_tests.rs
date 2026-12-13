use super::{KeycardEvent, Trigger};

#[test]
fn event_logs_and_debug_never_include_credentials() {
    let events = [
        KeycardEvent::AccessGranted("SECRET-UID"),
        KeycardEvent::PhoneAdded("SECRET-TOKEN"),
        KeycardEvent::PhoneLearned("SECRET-FP"),
        KeycardEvent::PhoneDuplicate("SECRET-FP"),
        KeycardEvent::PhoneRemoved("SECRET-FP"),
        KeycardEvent::CardAdded("SECRET-UID"),
        KeycardEvent::CardRemoved("SECRET-UID"),
        KeycardEvent::CardLearned("SECRET-UID"),
        KeycardEvent::CardDuplicate("SECRET-UID"),
        KeycardEvent::CardRandomId("SECRET-UID"),
        KeycardEvent::MasterLearned("SECRET-UID"),
        KeycardEvent::MasterAdded {
            uid: "SECRET-UID",
            trigger: Trigger::Command,
        },
        KeycardEvent::MasterRemoved("SECRET-UID"),
        KeycardEvent::RejectedAlreadyAuthorized("SECRET-UID"),
        KeycardEvent::ErrorSaveFailed("SECRET-UID"),
    ];
    for event in events {
        assert!(!event.log_summary().contains("SECRET"));
        assert!(!format!("{event:?}").contains("SECRET"));
    }
    assert_eq!(
        KeycardEvent::AccessGranted("SECRET").log_summary(),
        "authentication accepted"
    );
    assert_eq!(
        KeycardEvent::AccessGranted("SECRET").wire_payload(),
        "access-granted:SECRET"
    );
    assert_eq!(
        KeycardEvent::ErrorSaveFailed("SECRET").log_level(),
        log::Level::Error
    );
    assert_eq!(KeycardEvent::PhoneError.log_level(), log::Level::Error);
}
