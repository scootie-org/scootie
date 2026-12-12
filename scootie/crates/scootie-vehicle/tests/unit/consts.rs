use super::*;

#[test]
fn the_dbc_install_hold_is_matched_by_who_and_only_by_who() {
    let plain = vec![INHIBIT_DBC_INSTALL.to_string()];
    let explicit = vec![format!("{INHIBIT_DBC_INSTALL}:block")];
    assert!(holds_dbc_install(&plain));
    assert!(
        holds_dbc_install(&explicit),
        "an explicit :block is the same hold"
    );
    // Other producer member forms and unrelated holds must not be mistaken
    // for the installer's block.
    assert!(!holds_dbc_install(&[
        "scootie-update:install:dbc:delay".to_string(),
        "install:dbc-boot".to_string(),
        "scootie-modem".to_string(),
    ]));
    assert_eq!(inhibitor_who("install:dbc:block"), "install:dbc");
    assert_eq!(inhibitor_who("install:dbc"), "install:dbc");
    assert_eq!(
        inhibitor_who("scootie-update:install:dbc:delay"),
        "scootie-update:install:dbc",
        "an unknown-suffix `who` keeps its colons"
    );
}

#[test]
fn hardware_queue_maps_only_dashboard_on_and_off_remotely() {
    assert_eq!(command_method(Q_HARDWARE, "dashboard:on"), Some(0x0807));
    assert_eq!(command_method(Q_HARDWARE, "dashboard:off"), Some(0x0807));
    for local_only in [
        "engine:on",
        "engine:off",
        "handlebar:lock",
        "handlebar:unlock",
        "dashboard:off:force",
    ] {
        assert_eq!(
            command_method(Q_HARDWARE, local_only),
            None,
            "{local_only} must be local-only"
        );
    }
    assert_eq!(command_method(Q_LED_RING, "rgb:red"), None);
    assert_eq!(command_method(Q_LED_RING, "blink:amber:500"), None);
    assert_eq!(command_method(Q_LED_RING, "off"), None);
}
