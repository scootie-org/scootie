use super::*;
use crate::device::{BearerProfile, BearerUsage, SmsProps, Snapshot};
use std::collections::{BTreeMap, BTreeSet};

/// Scripted `ModemDevice` for the module's own ordering tests. The SMS
/// methods record every call; the rest of the trait is unused here.
struct Fake {
    calls: Vec<String>,
    ids: Vec<String>,
    props: BTreeMap<String, SmsProps>,
    delete_fail: BTreeSet<String>,
    create: Result<String, ModemError>,
    send: Result<(), ModemError>,
    list: Result<(), ModemError>,
}

impl Fake {
    fn new() -> Fake {
        Fake {
            calls: Vec::new(),
            ids: Vec::new(),
            props: BTreeMap::new(),
            delete_fail: BTreeSet::new(),
            create: Ok("1".into()),
            send: Ok(()),
            list: Ok(()),
        }
    }

    fn with(messages: &[(&str, SmsProps)]) -> Fake {
        let mut f = Fake::new();
        for (id, p) in messages {
            f.ids.push((*id).into());
            f.props.insert((*id).into(), p.clone());
        }
        f
    }

    fn deletes(&self, id: &str) -> usize {
        self.calls
            .iter()
            .filter(|c| *c == &format!("delete_sms {id}"))
            .count()
    }
}

impl ModemDevice for Fake {
    fn snapshot(&mut self) -> Result<Snapshot, ModemError> {
        Err(ModemError::NotSupported)
    }
    fn probe_ready(&mut self) -> Result<(), ModemError> {
        Err(ModemError::NotSupported)
    }
    fn power(&mut self, _on: bool) -> Result<(), ModemError> {
        Err(ModemError::NotSupported)
    }
    fn reset(&mut self) -> Result<(), ModemError> {
        Err(ModemError::NotSupported)
    }
    fn set_bearer_profile(&mut self, _p: &BearerProfile) -> Result<(), ModemError> {
        Err(ModemError::NotSupported)
    }
    fn get_bearer_profile(&mut self) -> Result<BearerProfile, ModemError> {
        Err(ModemError::NotSupported)
    }
    fn reattach(&mut self) -> Result<(), ModemError> {
        Err(ModemError::NotSupported)
    }
    fn bearer_usage(&mut self) -> Result<Option<BearerUsage>, ModemError> {
        Err(ModemError::NotSupported)
    }
    fn send_pin(&mut self, _pin: &str) -> Result<(), ModemError> {
        Err(ModemError::NotSupported)
    }
    fn enable_pin_lock(&mut self, _pin: &str) -> Result<(), ModemError> {
        Err(ModemError::NotSupported)
    }
    fn list_sms(&mut self) -> Result<Vec<String>, ModemError> {
        self.calls.push("list_sms".into());
        self.list.clone().map(|()| self.ids.clone())
    }
    fn sms_props(&mut self, id: &str) -> Result<SmsProps, ModemError> {
        self.calls.push(format!("sms_props {id}"));
        self.props
            .get(id)
            .cloned()
            .ok_or_else(|| ModemError::Io(format!("no sms {id}")))
    }
    fn delete_sms(&mut self, id: &str) -> Result<(), ModemError> {
        self.calls.push(format!("delete_sms {id}"));
        if self.delete_fail.contains(id) {
            return Err(ModemError::Io(format!("delete sms {id}")));
        }
        Ok(())
    }
    fn create_sms(&mut self, to: &str, text: &str) -> Result<String, ModemError> {
        self.calls.push(format!("create_sms {to}|{text}"));
        self.create.clone()
    }
    fn send_sms(&mut self, id: &str) -> Result<(), ModemError> {
        self.calls.push(format!("send_sms {id}"));
        self.send.clone()
    }
}

fn props(number: &str, text: &str, kind: &str) -> SmsProps {
    SmsProps {
        number: number.into(),
        text: text.into(),
        timestamp: "2026-10-20T00:00:00Z".into(),
        kind: kind.into(),
    }
}

fn inbound() -> Fake {
    Fake::with(&[("1", props("42", "hi", "received"))])
}

fn request() -> SendRequest {
    SendRequest {
        id: "r1".into(),
        to: "123".into(),
        text: "hi".into(),
    }
}

// The caller owns the bus commit, so the drain must hand the message over
// without touching the module copy.
#[test]
fn pending_drain_leaves_the_module_copy_in_place() {
    let mut dev = inbound();
    let mut sms = SmsManager::new();
    let pending = sms.drain_pending(&mut dev).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, "1");
    assert_eq!(pending[0].message.number, "42");
    assert_eq!(pending[0].message.text, "hi");
    assert_eq!(dev.deletes("1"), 0);
}

// Publish/commit precedes delete; the ordered call log proves it.
#[test]
fn commit_precedes_delete_for_inbound() {
    let mut dev = inbound();
    let mut sms = SmsManager::new();
    let pending = sms.drain_pending(&mut dev).unwrap();
    dev.calls.push("publish".into());
    sms.commit_delivered(&mut dev, &pending[0], true);
    let publish = dev.calls.iter().position(|c| c == "publish").unwrap();
    let delete = dev.calls.iter().position(|c| c == "delete_sms 1").unwrap();
    assert!(
        publish < delete,
        "commit must precede delete: {:?}",
        dev.calls
    );
    assert_eq!(dev.deletes("1"), 1);
}

// A failed commit keeps the modem copy as the retry buffer.
#[test]
fn failed_commit_does_not_delete_and_redelivers() {
    let mut dev = inbound();
    let mut sms = SmsManager::new();
    let pending = sms.drain_pending(&mut dev).unwrap();
    sms.commit_delivered(&mut dev, &pending[0], false);
    assert_eq!(dev.deletes("1"), 0, "no delete before a commit");
    let again = sms.drain_pending(&mut dev).unwrap();
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].message, pending[0].message);
}

// Delivered-but-undeleted retries only the delete.
#[test]
fn delete_failure_is_retried_without_redelivery() {
    let mut dev = inbound();
    dev.delete_fail.insert("1".into());
    let mut sms = SmsManager::new();
    let pending = sms.drain_pending(&mut dev).unwrap();
    sms.commit_delivered(&mut dev, &pending[0], true);
    assert_eq!(dev.deletes("1"), 1);

    assert!(
        sms.drain_pending(&mut dev).unwrap().is_empty(),
        "no republish"
    );
    assert_eq!(dev.deletes("1"), 2, "delete retried");

    dev.delete_fail.clear();
    assert!(sms.drain_pending(&mut dev).unwrap().is_empty());
    assert_eq!(dev.deletes("1"), 3);
}

// A reused object id is only a duplicate when the identity matches.
#[test]
fn id_reuse_with_a_new_identity_is_delivered_again() {
    let mut dev = inbound();
    dev.delete_fail.insert("1".into());
    let mut sms = SmsManager::new();
    let first = sms.drain_pending(&mut dev).unwrap();
    sms.commit_delivered(&mut dev, &first[0], true);
    assert!(sms.drain_pending(&mut dev).unwrap().is_empty());

    dev.props
        .insert("1".into(), props("42", "second", "received"));
    let second = sms.drain_pending(&mut dev).unwrap();
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].message.text, "second");
}

// Status reports and stale outbound objects are removed, not read.
#[test]
fn status_report_and_stale_outbound_are_deleted_without_delivery() {
    let mut dev = Fake::with(&[
        ("1", props("1", "", "status-report")),
        ("2", props("2", "old", "sending")),
        ("3", props("3", "old", "sent")),
    ]);
    let mut sms = SmsManager::new();
    assert!(sms.drain_pending(&mut dev).unwrap().is_empty());
    for id in ["1", "2", "3"] {
        assert_eq!(dev.deletes(id), 1, "delete_sms {id}");
    }
}

// `receiving` multipart fragments are left for a later drain.
#[test]
fn receiving_is_left_in_the_store() {
    let mut dev = Fake::with(&[("1", props("1", "part", "receiving"))]);
    let mut sms = SmsManager::new();
    assert!(sms.drain_pending(&mut dev).unwrap().is_empty());
    assert_eq!(dev.deletes("1"), 0);
}

#[test]
fn unreadable_props_are_skipped_and_list_errors_propagate() {
    let mut dev = Fake::new();
    dev.ids.push("1".into());
    let mut sms = SmsManager::new();
    assert!(sms.drain_pending(&mut dev).unwrap().is_empty());

    dev.list = Err(ModemError::Unavailable);
    assert_eq!(sms.drain_pending(&mut dev), Err(ModemError::Unavailable));
}

// Outcome vocabulary for `sms.state` and `sms:sent`.
#[test]
fn outcome_wire_and_state() {
    assert_eq!(Outcome::Ok.wire(), "sent");
    assert_eq!(Outcome::Error.wire(), "error");
    assert_eq!(Outcome::NoModem.wire(), "error");
    assert_eq!(Outcome::Ok.state(), "idle");
    assert_eq!(Outcome::Error.state(), "error");
    assert_eq!(Outcome::NoModem.state(), "error");
}

#[test]
fn sent_payload_escapes_every_json_control() {
    let req = SendRequest {
        id: "r1".into(),
        to: "1".into(),
        text: "q\"b\\n\nt\tr\r\u{1}".into(),
    };
    let payload = req.sent_payload(Outcome::Error, "bad \"x\"", "2026-10-20T00:00:00Z");
    assert!(payload.contains(r#"q\""#), "{payload}");
    assert!(payload.contains(r#"b\\"#), "{payload}");
    assert!(payload.contains(r#"\n"#), "{payload}");
    assert!(payload.contains(r#"\t"#), "{payload}");
    assert!(payload.contains(r#"\r"#), "{payload}");
    assert!(payload.contains(r#"\u0001"#), "{payload}");
    assert!(payload.contains(r#"bad \"x\""#), "{payload}");
}

// `sms:sent` carries all result fields plus an RFC3339 `timestamp`.
#[test]
fn sent_payload_has_expected_keys_and_timestamp() {
    let req = SendRequest {
        id: "r1".into(),
        to: "123".into(),
        text: "hi".into(),
    };
    let payload = req.sent_payload(Outcome::Ok, "", "2026-10-20T07:00:00Z");
    let v: serde_json::Value = serde_json::from_str(&payload).expect("valid JSON");
    assert_eq!(v["request-id"], "r1");
    assert_eq!(v["to"], "123");
    assert_eq!(v["text"], "hi");
    assert_eq!(v["outcome"], "sent");
    assert_eq!(v["error"], "");
    assert_eq!(v["timestamp"], "2026-10-20T07:00:00Z");
    assert_eq!(v.as_object().unwrap().len(), 6, "{payload}");
}

#[test]
fn unused_fake_methods_report_not_supported() {
    let mut dev = Fake::new();
    assert!(dev.snapshot().is_err());
    assert!(dev.probe_ready().is_err());
    assert!(dev.power(true).is_err());
    assert!(dev.reset().is_err());
    assert!(dev.set_bearer_profile(&BearerProfile::default()).is_err());
    assert!(dev.get_bearer_profile().is_err());
    assert!(dev.reattach().is_err());
    assert!(dev.bearer_usage().is_err());
    assert!(dev.send_pin("1").is_err());
    assert!(dev.enable_pin_lock("1").is_err());
}

#[test]
fn sent_payload_echoes_the_request_id() {
    let payload = request().sent_payload(Outcome::Ok, "", "t");
    assert!(payload.contains("\"request-id\":\"r1\""), "{payload}");
    assert!(payload.contains("\"outcome\":\"sent\""), "{payload}");
    let failed = request().sent_payload(Outcome::NoModem, "no modem", "t");
    assert!(failed.contains("\"outcome\":\"error\""), "{failed}");
    assert!(failed.contains("\"error\":\"no modem\""), "{failed}");
}

// `&mut self` serializes send against drain; the send's create→send→delete
// block is contiguous in the modem call log.
#[test]
fn send_and_drain_are_serialized() {
    fn use_both(sms: &mut SmsManager, dev: &mut dyn ModemDevice) {
        let _ = sms.send(dev, &request());
        let _ = sms.drain_pending(dev);
    }
    let mut dev = Fake::new();
    let mut sms = SmsManager::new();
    use_both(&mut sms, &mut dev);
    assert_eq!(
        dev.calls,
        vec![
            "create_sms 123|hi".to_string(),
            "send_sms 1".to_string(),
            "delete_sms 1".to_string(),
            "list_sms".to_string(),
        ]
    );
}

// A send failure still deletes; a create failure created nothing.
#[test]
fn send_failure_still_deletes_the_created_object() {
    let mut dev = Fake::new();
    dev.send = Err(ModemError::Io("wms".into()));
    let mut sms = SmsManager::new();
    let (outcome, detail) = sms.send(&mut dev, &request());
    assert_eq!(outcome, Outcome::Error);
    assert!(detail.contains("send sms"), "{detail}");
    assert_eq!(dev.deletes("1"), 1);
}

#[test]
fn create_failure_has_nothing_to_delete() {
    let mut dev = Fake::new();
    dev.create = Err(ModemError::Io("wms".into()));
    let mut sms = SmsManager::new();
    let (outcome, detail) = sms.send(&mut dev, &request());
    assert_eq!(outcome, Outcome::Error);
    assert!(detail.contains("create sms"), "{detail}");
    assert!(dev.calls.iter().all(|c| !c.starts_with("delete_sms")));
}
