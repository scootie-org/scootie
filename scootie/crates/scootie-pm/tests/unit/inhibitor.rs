use super::*;
use crate::bus::INHIBIT_MODEM;

fn mem(s: &str) -> Vec<String> {
    vec![s.to_string()]
}

#[test]
fn plain_member_is_a_block_inhibitor() {
    let inh = Inhibitor::parse(INHIBIT_MODEM).unwrap();
    assert_eq!(inh.who, INHIBIT_MODEM);
    assert_eq!(inh.kind, InhibitType::Block);
    assert!(has_blocking(&[inh], "suspend"));
    assert!(has_blocking(&decode(&mem(INHIBIT_MODEM)), "hibernate"));
    assert!(
        !has_blocking(&decode(&mem(INHIBIT_MODEM)), "reboot"),
        "modem persistent hold must not block reboot"
    );
    assert!(
        has_blocking(&decode(&mem("install:mdb")), "reboot"),
        "non-modem block inhibitors must still block reboot"
    );
}

#[test]
fn delay_member_does_not_hold() {
    let inh = decode(&mem("pm-service:delay"));
    assert_eq!(inh[0].kind, InhibitType::Delay);
    assert!(!has_blocking(&inh, "suspend"));
    assert!(!has_blocking(&inh, "hibernate"));
}

#[test]
fn suspend_only_holds_suspend_not_hibernate() {
    let inh = decode(&mem("update-service:suspend-only"));
    assert!(has_blocking(&inh, "suspend"));
    assert!(!has_blocking(&inh, "hibernate"));
    assert!(!has_blocking(&inh, "hibernate-manual"));
    assert!(has_blocking(&inh, "reboot") == false);
}

#[test]
fn only_modem_blocking_ignores_others() {
    let just_modem = decode(&mem(INHIBIT_MODEM));
    assert!(only_modem_blocking(&just_modem, "hibernate"));
    let with_other = decode(&[INHIBIT_MODEM.to_string(), "update-service".to_string()]);
    assert!(!only_modem_blocking(&with_other, "hibernate"));
    // A suspend-only inhibitor on a hibernate path does not count as other.
    let mixed = decode(&[INHIBIT_MODEM.to_string(), "alarm:suspend-only".to_string()]);
    assert!(only_modem_blocking(&mixed, "hibernate"));
}
