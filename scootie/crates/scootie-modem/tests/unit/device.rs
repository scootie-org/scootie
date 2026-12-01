use super::*;

struct BareLink {
    calls: Vec<String>,
}

impl LinkDevice for BareLink {
    fn is_up(&mut self, _iface: &str) -> bool {
        false
    }
    fn bring_up_session(&mut self, iface: &str, _session: &DataSession) -> Result<(), ModemError> {
        self.calls.push(format!("bring_up_session {iface}"));
        Ok(())
    }
    fn teardown(&mut self, _iface: &str) -> Result<(), ModemError> {
        Ok(())
    }
    fn set_dns(&mut self, _iface: &str, _servers: &[String]) -> Result<(), ModemError> {
        Ok(())
    }
}

#[test]
fn link_device_records_session_and_aux_methods() {
    let mut link = BareLink { calls: Vec::new() };
    let session = DataSession {
        addr: "10.0.0.2".into(),
        prefix: 24,
        gateway: "10.0.0.1".into(),
        dns: vec!["1.1.1.1".into()],
        ..DataSession::default()
    };
    link.bring_up_session("wwan0", &session).unwrap();
    assert_eq!(link.calls, vec!["bring_up_session wwan0"]);
    assert!(!link.is_up("wwan0"));
    link.teardown("wwan0").unwrap();
    link.set_dns("wwan0", &["1.1.1.1".into()]).unwrap();
    assert_eq!(link.calls, vec!["bring_up_session wwan0"]);
}

#[test]
fn modem_error_display_is_the_bus_contract() {
    assert_eq!(ModemError::Unavailable.to_string(), "modem unavailable");
    assert_eq!(
        ModemError::Io("qmi dms 3".into()).to_string(),
        "io: qmi dms 3"
    );
    assert_eq!(ModemError::WrongPin.to_string(), "wrong PIN");
    assert_eq!(ModemError::Puk.to_string(), "PUK required");
    assert_eq!(
        ModemError::NotSupported.to_string(),
        "not supported by modem"
    );
}

#[test]
fn bearer_profile_unset_and_equality_semantics() {
    let unset = BearerProfile::default();
    assert!(unset.is_empty());
    assert!(BearerProfile {
        auth: "none".into(),
        ..BearerProfile::default()
    }
    .is_empty());

    for p in [
        BearerProfile {
            apn: "internet".into(),
            ..BearerProfile::default()
        },
        BearerProfile {
            username: "u".into(),
            ..BearerProfile::default()
        },
        BearerProfile {
            password: "p".into(),
            ..BearerProfile::default()
        },
        BearerProfile {
            auth: "pap".into(),
            ..BearerProfile::default()
        },
    ] {
        assert!(!p.is_empty(), "{p:?} must not be considered unset");
    }

    let none_auth = BearerProfile {
        apn: "internet".into(),
        username: "u".into(),
        password: "p".into(),
        auth: "none".into(),
    };
    let empty_auth = BearerProfile {
        auth: String::new(),
        ..none_auth.clone()
    };
    assert!(none_auth.eq_profile(&empty_auth));
    assert!(empty_auth.eq_profile(&none_auth));
    assert!(unset.eq_profile(&BearerProfile::default()));

    let other_apn = BearerProfile {
        apn: "other".into(),
        ..empty_auth.clone()
    };
    assert!(!none_auth.eq_profile(&other_apn));
    let other_user = BearerProfile {
        username: "v".into(),
        ..empty_auth.clone()
    };
    assert!(!none_auth.eq_profile(&other_user));
    let other_pass = BearerProfile {
        password: "q".into(),
        ..empty_auth.clone()
    };
    assert!(!none_auth.eq_profile(&other_pass));
    let pap = BearerProfile {
        auth: "pap".into(),
        ..empty_auth.clone()
    };
    let chap = BearerProfile {
        auth: "chap".into(),
        ..empty_auth
    };
    assert!(!pap.eq_profile(&chap));
    assert!(pap.eq_profile(&pap.clone()));
}

#[test]
fn is_roaming_tracks_only_the_roaming_registration() {
    let roaming = Snapshot {
        registration: "roaming".into(),
        ..Snapshot::default()
    };
    assert!(roaming.is_roaming());
    for reg in ["home", "denied", "failed", "unknown", ""] {
        let s = Snapshot {
            registration: reg.into(),
            ..Snapshot::default()
        };
        assert!(!s.is_roaming(), "registration {reg:?} is not roaming");
    }
}

#[test]
fn status_maps_power_presence_and_bearer() {
    let off = Snapshot::default();
    assert_eq!(off.status(), "off");

    let no_modem = Snapshot {
        power: "on".into(),
        present: false,
        ..Snapshot::default()
    };
    assert_eq!(no_modem.status(), "no-modem");

    let connected = Snapshot {
        power: "on".into(),
        present: true,
        bearer_up: true,
        ..Snapshot::default()
    };
    assert_eq!(connected.status(), "connected");

    let disconnected = Snapshot {
        power: "on".into(),
        present: true,
        bearer_up: false,
        ..Snapshot::default()
    };
    assert_eq!(disconnected.status(), "disconnected");
}

#[test]
fn probe_outcome_constructors_report_reachability() {
    let ok = ProbeOutcome::ok();
    assert!(ok.reachable);
    assert_eq!(ok.detail, "echo-reply");
    let down = ProbeOutcome::unreachable("tried 8.8.8.8:53");
    assert!(!down.reachable);
    assert_eq!(down.detail, "tried 8.8.8.8:53");
}

#[test]
fn new_snapshot_fields_default_empty() {
    let s = Snapshot::default();
    assert_eq!(s.operator_code, "");
    assert_eq!(s.registration_fail, "");
    assert!(s.dns_servers.is_empty());
    let d = DataSession::default();
    assert_eq!(d.addr, "");
    assert_eq!(d.prefix, 0);
    assert_eq!(d.gateway, "");
    assert!(d.dns.is_empty());
    let off = Snapshot::off();
    assert_eq!(off.power, "off");
    assert_eq!(off.status(), "off");
}
