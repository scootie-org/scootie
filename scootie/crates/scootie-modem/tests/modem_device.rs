//! Modem device-seam contract.
//!
//! These assertions go through the public crate boundary — the same way the
//! service consumes [`scootie_modem::device`] — so the strings and helper
//! branches that feed the bus cannot drift from what a consumer sees.

use scootie_modem::device::{
    BearerProfile, DataSession, LinkDevice, ModemError, ProbeOutcome, Snapshot,
};

#[test]
fn modem_error_display_is_the_published_contract() {
    assert_eq!(ModemError::Unavailable.to_string(), "modem unavailable");
    assert_eq!(
        ModemError::Io("qmi wds 9".into()).to_string(),
        "io: qmi wds 9"
    );
    assert_eq!(ModemError::WrongPin.to_string(), "wrong PIN");
    assert_eq!(ModemError::Puk.to_string(), "PUK required");
    assert_eq!(
        ModemError::NotSupported.to_string(),
        "not supported by modem"
    );
}

#[test]
fn bearer_profile_treats_missing_auth_as_none() {
    let unset = BearerProfile::default();
    assert!(unset.is_empty());
    assert!(BearerProfile {
        auth: "none".into(),
        ..BearerProfile::default()
    }
    .is_empty());
    assert!(!BearerProfile {
        apn: "internet".into(),
        ..BearerProfile::default()
    }
    .is_empty());

    let explicit_none = BearerProfile {
        apn: "internet".into(),
        username: "u".into(),
        password: "p".into(),
        auth: "none".into(),
    };
    let implicit_none = BearerProfile {
        auth: String::new(),
        ..explicit_none.clone()
    };
    assert!(explicit_none.eq_profile(&implicit_none));
    assert!(implicit_none.eq_profile(&explicit_none));
    assert!(!explicit_none.eq_profile(&BearerProfile {
        apn: "other".into(),
        ..implicit_none.clone()
    }));
    assert!(!explicit_none.eq_profile(&BearerProfile {
        auth: "pap".into(),
        ..implicit_none
    }));
}

#[test]
fn snapshot_roaming_and_status_are_derived_from_fields() {
    let roaming = Snapshot {
        registration: "roaming".into(),
        ..Snapshot::default()
    };
    assert!(roaming.is_roaming());
    assert!(!Snapshot::default().is_roaming());

    let off = Snapshot::off();
    assert_eq!(off.power, "off");
    assert!(!off.present);
    assert_eq!(off.status(), "off");
    assert_eq!(Snapshot::default().status(), "off");
    assert_eq!(
        Snapshot {
            power: "on".into(),
            ..Snapshot::default()
        }
        .status(),
        "no-modem"
    );
    assert_eq!(
        Snapshot {
            power: "on".into(),
            present: true,
            bearer_up: true,
            ..Snapshot::default()
        }
        .status(),
        "connected"
    );
    assert_eq!(
        Snapshot {
            power: "on".into(),
            present: true,
            ..Snapshot::default()
        }
        .status(),
        "disconnected"
    );
}

#[test]
fn probe_outcome_constructors_carry_the_detail() {
    let ok = ProbeOutcome::ok();
    assert!(ok.reachable);
    assert_eq!(ok.detail, "echo-reply");
    let down = ProbeOutcome::unreachable("tried 8.8.8.8:53");
    assert!(!down.reachable);
    assert_eq!(down.detail, "tried 8.8.8.8:53");
}

struct RecordingLink {
    calls: Vec<String>,
}

impl LinkDevice for RecordingLink {
    fn is_up(&mut self, _iface: &str) -> bool {
        false
    }
    fn bring_up_session(&mut self, iface: &str, _session: &DataSession) -> Result<(), ModemError> {
        self.calls.push(format!("bring_up_session {iface}"));
        Ok(())
    }
    fn teardown(&mut self, iface: &str) -> Result<(), ModemError> {
        self.calls.push(format!("teardown {iface}"));
        Ok(())
    }
    fn set_dns(&mut self, iface: &str, servers: &[String]) -> Result<(), ModemError> {
        self.calls
            .push(format!("set_dns {iface} {}", servers.join(",")));
        Ok(())
    }
}

#[test]
fn link_device_surface_records_session_teardown_and_dns() {
    let mut link = RecordingLink { calls: Vec::new() };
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
    assert_eq!(
        link.calls,
        vec![
            "bring_up_session wwan0",
            "teardown wwan0",
            "set_dns wwan0 1.1.1.1",
        ]
    );
}
