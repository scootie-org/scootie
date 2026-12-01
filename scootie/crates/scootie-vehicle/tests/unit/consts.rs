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
        "update-service:install:dbc:delay".to_string(),
        "install:dbc-boot".to_string(),
        "scootie-modem".to_string(),
    ]));
    assert_eq!(inhibitor_who("install:dbc:block"), "install:dbc");
    assert_eq!(inhibitor_who("install:dbc"), "install:dbc");
    assert_eq!(
        inhibitor_who("update-service:install:dbc:delay"),
        "update-service:install:dbc",
        "an unknown-suffix `who` keeps its colons"
    );
}
