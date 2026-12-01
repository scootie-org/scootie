use scootie_bus::state_keys_capnp::StateKey;
use super::*;
use crate::device::{NfcError, NfcTag, TagProtocol};
use scootie_bus::broker::Hash;

/// A recording bus double: enough for the reader-fault and expiry paths,
/// which the harness scenarios cannot drive without real hardware/clock,
/// plus the publisher surface (events, set replacement, counts).
#[derive(Default)]
struct FakeBus {
    settings: Vec<(String, String)>,
    system: Vec<(String, String)>,
    pushes: Vec<(String, String)>,
    /// Typed writes, so `Val::Int` counts stay distinguishable.
    state_writes: Vec<(StateKey, String, Val)>,
    faults: Vec<(bool, String, String)>,
    topics: Vec<(String, String, u32)>,
    sets: Vec<(String, Vec<String>)>,
    transactions: Vec<Vec<String>>,
    queued: std::collections::VecDeque<Vec<u8>>,
    fail_topic: bool,
    fail_settings_push: bool,
    fail_set_all: bool,
    fail_transaction: bool,
    /// Boolean settings, typed as the real broker does (`Val::Bool`).
    bools: Vec<(String, bool)>,
}

impl FakeBus {
    fn seed(&mut self, masters: &str, authorized: &str) {
        self.settings
            .push(("keycard.masters".into(), masters.into()));
        self.settings
            .push(("keycard.authorized".into(), authorized.into()));
    }

    fn set_members(&self, set: &str) -> Vec<String> {
        self.sets
            .iter()
            .find(|(name, _)| name == set)
            .map(|(_, members)| members.clone())
            .unwrap_or_default()
    }

    fn set(&mut self, set: &str, members: &[&str]) {
        self.sets.retain(|(name, _)| name != set);
        self.sets.push((
            set.to_string(),
            members.iter().map(|m| m.to_string()).collect(),
        ));
    }

    fn insert(&mut self, set: &str, member: &str, add: bool) {
        let index = match self.sets.iter().position(|(name, _)| name == set) {
            Some(index) => index,
            None => {
                self.sets.push((set.to_string(), Vec::new()));
                self.sets.len() - 1
            }
        };
        let members = &mut self.sets[index].1;
        if add {
            if !members.iter().any(|m| m == member) {
                members.push(member.to_string());
            }
        } else {
            members.retain(|m| m != member);
        }
        members.sort();
    }

    fn wrote(&self, key: StateKey, field: &str, value: &Val) -> bool {
        self.state_writes
            .iter()
            .any(|(k, f, v)| *k == key && f == field && v == value)
    }

    fn topic(&self, payload: &str) -> bool {
        self.topics
            .iter()
            .any(|(t, p, len)| t == EVENTS_TOPIC && p == payload && *len == EVENT_MAX_LEN)
    }
}

impl Bus for FakeBus {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, String> {
        let mut h = Hash::new();
        if key == StateKey::System {
            h.insert("settings-store-health".into(), Val::Text("healthy".into()));
        }
        let fields = match key {
            StateKey::Settings => &self.settings,
            StateKey::System => &self.system,
            _ => return Ok(h),
        };
        for (k, v) in fields {
            h.insert(k.clone(), Val::Text(v.clone()));
        }
        if key == StateKey::Settings {
            for (k, v) in &self.bools {
                h.insert(k.clone(), Val::Bool(*v));
            }
        }
        Ok(h)
    }
    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, String> {
        if key == StateKey::Settings && self.fail_settings_push {
            return Err("settings write failed".to_string());
        }
        for (n, v) in fields {
            let val = match v {
                Val::Text(t) => t.clone(),
                Val::Absent => "<absent>".to_string(),
                other => format!("{other:?}"),
            };
            self.pushes.push((n.clone(), val));
            self.state_writes.push((key, n.clone(), v.clone()));
            let target = match key {
                StateKey::Settings => &mut self.settings,
                StateKey::System => &mut self.system,
                _ => continue,
            };
            target.retain(|(k, _)| k != n);
            match v {
                Val::Text(t) => target.push((n.clone(), t.clone())),
                Val::Int(i) => target.push((n.clone(), i.to_string())),
                Val::Bool(b) => target.push((n.clone(), b.to_string())),
                _ => {}
            }
        }
        Ok(Vec::new())
    }
    fn topic_publish(&mut self, topic: &str, payload: &[u8], max_len: u32) -> Result<u64, String> {
        self.topics.push((
            topic.to_string(),
            String::from_utf8_lossy(payload).into_owned(),
            max_len,
        ));
        if self.fail_topic {
            return Err("topic publish failed".to_string());
        }
        Ok(self.topics.len() as u64)
    }
    fn set_all(&mut self, set: &str) -> Result<Vec<String>, String> {
        if self.fail_set_all {
            return Err("set_all failed".to_string());
        }
        Ok(self.set_members(set))
    }
    fn transaction(&mut self, ops: &[Op]) -> Result<(), String> {
        if self.fail_transaction {
            return Err("transaction failed".to_string());
        }
        let mut record = Vec::new();
        for op in ops {
            match op {
                Op::SetAdd(set, member) => {
                    record.push(format!("add:{set}:{member}"));
                    self.insert(set, member, true);
                }
                Op::SetRemove(set, member) => {
                    record.push(format!("remove:{set}:{member}"));
                    self.insert(set, member, false);
                }
                _ => record.push("other".to_string()),
            }
        }
        self.transactions.push(record);
        Ok(())
    }
    fn queue_receive(&mut self, _q: &str, _d: u64) -> Result<Option<Vec<u8>>, String> {
        Ok(self.queued.pop_front())
    }
    fn fault_raise(&mut self, g: &str, c: &str, _d: &str) -> Result<bool, String> {
        self.faults.push((true, g.to_string(), c.to_string()));
        Ok(true)
    }
    fn fault_clear(&mut self, g: &str, c: &str) -> Result<bool, String> {
        self.faults.push((false, g.to_string(), c.to_string()));
        Ok(true)
    }
}

#[test]
fn corrupt_preferences_never_reopen_master_enrollment() {
    let mut service = Service::new();
    let mut bus = FakeBus::default();
    bus.seed("", "");
    assert!(
        !service.should_bootstrap(&mut bus),
        "unloaded credentials are not factory-fresh"
    );
    service.sync_settings(&mut bus);
    assert!(service.should_bootstrap(&mut bus));
    bus.system
        .push(("settings-store-health".into(), "recovery-required".into()));
    assert!(!service.should_bootstrap(&mut bus));
}

#[test]
fn malformed_nonempty_credentials_do_not_mean_factory_fresh() {
    let mut service = Service::new();
    let mut bus = FakeBus::default();
    bus.seed("invalid-card", "");
    service.sync_settings(&mut bus);
    assert!(!service.should_bootstrap(&mut bus));
}

struct FakeNfc {
    up: bool,
    uid: Option<Vec<u8>>,
    protocol: TagProtocol,
    /// Open attempts, so the retry cadence is measurable.
    opens: u32,
    /// Scripted APDU replies, consumed in order (`Err` fails the exchange).
    replies: std::collections::VecDeque<Result<Vec<u8>, NfcError>>,
    /// Signs the challenge APDU when scripted replies have run out.
    signer: Option<p256::ecdsa::SigningKey>,
    /// Every APDU the service sent, in order.
    apdus: Vec<Vec<u8>>,
}

impl Default for FakeNfc {
    fn default() -> FakeNfc {
        FakeNfc {
            up: true,
            uid: None,
            protocol: TagProtocol::T2t,
            opens: 0,
            replies: std::collections::VecDeque::new(),
            signer: None,
            apdus: Vec::new(),
        }
    }
}

impl NfcDevice for FakeNfc {
    fn initialize(&mut self) -> Result<(), NfcError> {
        self.opens += 1;
        if self.up {
            Ok(())
        } else {
            Err(NfcError::Hal)
        }
    }
    fn poll(&mut self) -> Result<Option<NfcTag>, NfcError> {
        Ok(self.uid.clone().map(|uid| NfcTag {
            uid,
            protocol: self.protocol,
        }))
    }
    fn exchange_apdu(&mut self, apdu: &[u8]) -> Result<Vec<u8>, NfcError> {
        self.apdus.push(apdu.to_vec());
        if let Some(reply) = self.replies.pop_front() {
            return reply;
        }
        let Some(key) = &self.signer else {
            return Err(NfcError::Hal);
        };
        if apdu.len() != 37 || apdu[..5] != [0x80, 0x10, 0x00, 0x00, 0x20] {
            return Err(NfcError::Hal);
        }
        use p256::ecdsa::signature::hazmat::PrehashSigner;
        use p256::pkcs8::EncodePublicKey;
        let signature: p256::ecdsa::Signature = key
            .sign_prehash(&crate::phone::phone_digest(&apdu[5..]))
            .unwrap();
        let der = key.verifying_key().to_public_key_der().unwrap();
        let mut resp = vec![0x01];
        resp.extend_from_slice(der.as_bytes());
        resp.extend_from_slice(signature.to_der().as_bytes());
        resp.extend_from_slice(&[0x90, 0x00]);
        Ok(resp)
    }
}

#[derive(Default)]
struct FakeLed {
    rgb: Vec<Rgb>,
    blinks: Vec<String>,
    patterns: Vec<(u8, u8)>,
}

impl LedDevice for FakeLed {
    fn set_rgb(&mut self, color: Rgb) {
        self.rgb.push(color);
    }
    fn start_blink(&mut self, interval_ms: u64) {
        self.blinks.push(format!("start:{interval_ms}"));
    }
    fn stop_blink(&mut self) {
        self.blinks.push("stop".to_string());
    }
    fn pattern(&mut self, led: u8, mode: u8) {
        self.patterns.push((led, mode));
    }
}

/// The PN7150 reader being unavailable is the one H3-adjacent path no KC row
/// drives: it must raise the fault and clear it when the reader comes back.
#[test]
fn reader_unavailable_raises_and_clears_the_fault() {
    let mut bus = FakeBus::default();
    let mut nfc = FakeNfc {
        up: false,
        uid: None,
        opens: 0,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    let mut svc = Service::new();

    svc.start(&mut bus, &mut nfc, &mut led);
    svc.advance_to(20, &mut bus, &mut nfc, &mut led);
    assert!(
        bus.faults.contains(&(
            true,
            FAULT_GROUP.to_string(),
            FAULT_NFC_UNAVAILABLE.to_string()
        )),
        "reader down must raise keycard/1: {:?}",
        bus.faults
    );
    assert_eq!(led.rgb.last(), Some(&Rgb::Red), "reader down blinks red");

    nfc.up = true;
    // The failed open at t=0 schedules the retry 1 s later; the ticks in
    // between must not open the reader again. The first retry then finds it
    // and clears the fault.
    svc.advance_to(40, &mut bus, &mut nfc, &mut led);
    assert_eq!(
        nfc.opens, 1,
        "a down reader must not be reopened every tick"
    );
    assert!(
        !bus.faults.iter().any(|(up, _, _)| !up),
        "the fault clears only when the reader answers: {:?}",
        bus.faults
    );
    svc.advance_to(1_000, &mut bus, &mut nfc, &mut led);
    assert!(
        bus.faults.contains(&(
            false,
            FAULT_GROUP.to_string(),
            FAULT_NFC_UNAVAILABLE.to_string()
        )),
        "reader up must clear keycard/1: {:?}",
        bus.faults
    );
}

/// The console, not the fault, is what a bench board without a PN7150 used
/// to flood: one driver open per tick (50/s). The retry must be bounded
/// (1 s doubling to 5 s) and the fault raised once per transition.
#[test]
fn reader_down_retries_back_off_to_five_seconds() {
    let mut bus = FakeBus::default();
    let mut nfc = FakeNfc {
        up: false,
        uid: None,
        opens: 0,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    let mut svc = Service::new();

    svc.start(&mut bus, &mut nfc, &mut led);
    assert_eq!(nfc.opens, 1);
    for t in (20..=10_000).step_by(20) {
        svc.advance_to(t, &mut bus, &mut nfc, &mut led);
    }
    // Open attempts at 0, 1000, 3000, 7000, 12000 — so 4 by t=10 s.
    assert_eq!(nfc.opens, 4, "retry cadence is 1 s, 2 s, 4 s, then 5 s");
    assert_eq!(
        bus.faults.iter().filter(|(up, _, _)| *up).count(),
        1,
        "the fault (and its console line) is raised once, not per attempt"
    );
}

/// The granted-authentication hash clears ten seconds after the tap.
#[test]
fn auth_hash_clears_ten_seconds_after_the_tap() {
    let mut bus = FakeBus::default();
    bus.settings.push(("keycard.masters".into(), "NONE".into()));
    bus.settings
        .push(("keycard.authorized".into(), "04AABBCCDD".into()));
    let mut nfc = FakeNfc {
        up: true,
        uid: Some(vec![0x04, 0xAA, 0xBB, 0xCC, 0xDD]),
        opens: 0,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    let mut svc = Service::new();

    svc.start(&mut bus, &mut nfc, &mut led);
    svc.advance_to(1_000, &mut bus, &mut nfc, &mut led);
    assert!(
        bus.pushes.iter().any(|(_, v)| v == "passed"),
        "authorized tap publishes authentication=passed: {:?}",
        bus.pushes
    );
    assert_eq!(led.rgb.last(), Some(&Rgb::Green));

    svc.advance_to(1_000 + AUTH_TTL_MS, &mut bus, &mut nfc, &mut led);
    assert!(
        bus.pushes.iter().any(|(_, v)| v == "<absent>"),
        "the auth fields must be cleared at the TTL: {:?}",
        bus.pushes
    );
}

/// L4: two authorized taps one second apart — both inside the 10 s TTL —
/// publish two different `tap` values while `authentication`, `type` and
/// `uid` stay identical. The vehicle watcher can therefore see both taps.
#[test]
fn two_taps_inside_the_ttl_publish_two_tap_values() {
    let mut bus = FakeBus::default();
    bus.settings.push(("keycard.masters".into(), "NONE".into()));
    bus.settings
        .push(("keycard.authorized".into(), "04AABBCCDD".into()));
    let uid = vec![0x04, 0xAA, 0xBB, 0xCC, 0xDD];
    let mut nfc = FakeNfc {
        up: true,
        uid: Some(uid.clone()),
        opens: 0,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    let mut svc = Service::new();

    svc.start(&mut bus, &mut nfc, &mut led);
    svc.advance_to(1_000, &mut bus, &mut nfc, &mut led);
    // The card leaves the field briefly, then returns: a second tap.
    nfc.uid = None;
    svc.advance_to(1_500, &mut bus, &mut nfc, &mut led);
    nfc.uid = Some(uid);
    svc.advance_to(2_000, &mut bus, &mut nfc, &mut led);

    let field = |name: &str| -> Vec<&Val> {
        bus.state_writes
            .iter()
            .filter(|(k, f, _)| *k == StateKey::Keycard && f == name)
            .map(|(_, _, v)| v)
            .collect()
    };

    let taps: Vec<i64> = field("tap")
        .into_iter()
        .filter_map(|v| match v {
            Val::Int(i) => Some(*i),
            _ => None,
        })
        .collect();
    assert_eq!(taps, vec![1, 2], "each tap publishes a fresh counter value");

    let auth = field("authentication");
    assert_eq!(auth.len(), 2, "both taps publish authentication");
    assert!(
        auth.iter()
            .all(|v| matches!(v, Val::Text(t) if t == "passed")),
        "authentication stays passed: {auth:?}"
    );
    assert_eq!(
        field("type")
            .iter()
            .filter(|v| matches!(v, Val::Text(t) if t == "scooter"))
            .count(),
        2,
        "type stays scooter on both taps"
    );
    assert_eq!(
        field("uid")
            .iter()
            .filter(|v| matches!(v, Val::Text(t) if t == "04AABBCCDD"))
            .count(),
        2,
        "uid stays the card UID on both taps"
    );
}

/// An unknown card flashes red and publishes no authentication.
#[test]
fn unknown_card_flashes_red_without_publishing_auth() {
    let mut bus = FakeBus::default();
    bus.settings.push(("keycard.masters".into(), "NONE".into()));
    bus.settings
        .push(("keycard.authorized".into(), "04AABBCCDD".into()));
    let mut nfc = FakeNfc {
        up: true,
        uid: Some(vec![0x04, 0xFF, 0xFF, 0xFF, 0xFF]),
        opens: 0,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    let mut svc = Service::new();

    svc.start(&mut bus, &mut nfc, &mut led);
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);
    assert_eq!(led.rgb.last(), Some(&Rgb::Red));
    assert!(
        !bus.pushes.iter().any(|(_, v)| v == "passed"),
        "an unknown card must not publish auth: {:?}",
        bus.pushes
    );
}

// ------------------------------------------------------------- publisher

fn start_with(bus: &mut FakeBus, svc: &mut Service) {
    let mut nfc = FakeNfc {
        up: true,
        uid: None,
        opens: 0,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    svc.start(bus, &mut nfc, &mut led);
}

/// The start snapshot publishes exactly the three set names, the counts as
/// integers (master count without the `NONE` sentinel) and the idle learn
/// state.
#[test]
fn start_publishes_three_sets_counts_and_idle() {
    let mut bus = FakeBus::default();
    bus.seed("NONE", "04AABBCCDD,04EEFF0011");
    start_with(&mut bus, &mut Service::new());

    assert_eq!(
        bus.set_members(SET_AUTHORIZED),
        vec!["04AABBCCDD".to_string(), "04EEFF0011".to_string()]
    );
    assert!(bus.set_members(SET_MASTERS).is_empty());
    assert!(bus.set_members(SET_PHONES).is_empty());
    assert_eq!(
        bus.transactions.len(),
        1,
        "the sets must be replaced by one transaction: {:?}",
        bus.transactions
    );
    assert!(bus.wrote(StateKey::System, FIELD_MASTER_COUNT, &Val::Int(0)));
    assert!(bus.wrote(StateKey::System, FIELD_AUTHORIZED_COUNT, &Val::Int(2)));
    assert!(bus.wrote(StateKey::System, FIELD_LEARN_STATE, &Val::Text("idle".into())));
}

// ------------------------------------------------------------ startup gate

/// Starts a service against seeded settings and returns the doubles, so a
/// test can assert both the resulting mode and what start published.
fn start_gate(
    phones: PhoneStore,
    masters: &str,
    authorized: &str,
    bools: &[(&str, bool)],
    text_settings: &[(&str, &str)],
) -> (Service, FakeBus, FakeLed) {
    let mut bus = FakeBus::default();
    bus.seed(masters, authorized);
    for (k, v) in text_settings {
        bus.settings.push((k.to_string(), v.to_string()));
    }
    for (k, v) in bools {
        bus.bools.push((k.to_string(), *v));
    }
    let mut svc = Service::with_phones(phones);
    let mut nfc = FakeNfc {
        up: true,
        uid: None,
        opens: 0,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    svc.start(&mut bus, &mut nfc, &mut led);
    (svc, bus, led)
}

/// Index of the first typed write of `value` to a `system` field.
fn write_index(bus: &FakeBus, field: &str, value: &Val) -> usize {
    bus.state_writes
        .iter()
        .position(|(k, f, v)| *k == StateKey::System && f == field && v == value)
        .unwrap_or_else(|| panic!("no write of {field}={value:?}: {:?}", bus.state_writes))
}

/// A suppressed bootstrap decision still publishes the snapshot and the
/// idle learn state first, and arms neither the blink nor the event.
fn assert_gate_suppressed(svc: &Service, bus: &FakeBus, led: &FakeLed) {
    assert_eq!(svc.mode(), Mode::Idle, "must not enter bootstrap");
    assert!(
        topic_payloads(bus).is_empty(),
        "no event: {:?}",
        topic_payloads(bus)
    );
    assert!(led.blinks.is_empty(), "no blink: {:?}", led.blinks);
    assert!(bus.wrote(StateKey::System, FIELD_LEARN_STATE, &Val::Text("idle".into())));
    assert!(
        write_index(
            bus,
            FIELD_AUTHORIZED_COUNT,
            &Val::Int(svc.store.count() as i64)
        ) < write_index(bus, FIELD_LEARN_STATE, &Val::Text("idle".into())),
        "the snapshot must precede the learn state"
    );
}

/// Factory-fresh reader: no master, no unlocked credentials, service mode
/// inactive → bootstrap. The snapshot and idle learn state go out first.
#[test]
fn start_factory_fresh_bootstraps_after_publishing_snapshot() {
    let (svc, bus, led) = start_gate(PhoneStore::in_memory(), "", "", &[], &[]);

    assert_eq!(svc.mode(), Mode::Bootstrap);
    assert_eq!(led.blinks, vec![format!("start:{BLINK_MS}")]);
    assert_eq!(
        topic_payloads(&bus),
        vec!["mode-entered:master-bootstrap:boot"]
    );
    assert!(
        write_index(&bus, FIELD_AUTHORIZED_COUNT, &Val::Int(0))
            < write_index(
                &bus,
                FIELD_LEARN_STATE,
                &Val::Text("master-bootstrap".into())
            ),
        "the snapshot must precede the bootstrap decision: {:?}",
        bus.state_writes
    );
    assert!(
        write_index(&bus, FIELD_LEARN_STATE, &Val::Text("idle".into()))
            < write_index(
                &bus,
                FIELD_LEARN_STATE,
                &Val::Text("master-bootstrap".into())
            )
    );
}

/// A master on file (sentinel included) always suppresses bootstrap, even
/// with no authorized cards.
#[test]
fn start_with_master_on_file_does_not_bootstrap() {
    for masters in ["NONE", "04AA00000000"] {
        let (svc, bus, led) = start_gate(PhoneStore::in_memory(), masters, "", &[], &[]);
        assert_gate_suppressed(&svc, &bus, &led);
    }
}

/// An unreadable phone store is not a factory-fresh reader: its temporary
/// absence must not re-arm next-tap master bootstrap.
#[test]
fn start_with_unhealthy_phone_store_does_not_bootstrap() {
    let (svc, bus, led) = start_gate(unhealthy_phones(), "", "", &[], &[]);

    assert!(svc.phones.health().is_err());
    assert_gate_suppressed(&svc, &bus, &led);
    assert!(bus.wrote(StateKey::System, FIELD_MASTER_COUNT, &Val::Int(0)));
}

/// A phone-only credential means the next tap is an unlock attempt, so no
/// bootstrap; the snapshot still lists the fingerprint.
#[test]
fn start_with_phone_credential_does_not_bootstrap() {
    let key = phone_key(9);
    let fp = phone_fingerprint(&test_der(&key));
    let (svc, bus, led) = start_gate(phones_with(&[key]), "", "", &[], &[]);

    assert_gate_suppressed(&svc, &bus, &led);
    assert_eq!(bus.set_members(SET_PHONES), vec![fp]);
}

/// An authorized card without a master also suppresses bootstrap.
#[test]
fn start_with_authorized_card_does_not_bootstrap() {
    let (svc, bus, led) = start_gate(PhoneStore::in_memory(), "", "04AABBCCDD", &[], &[]);

    assert_gate_suppressed(&svc, &bus, &led);
    assert!(bus.wrote(StateKey::System, FIELD_AUTHORIZED_COUNT, &Val::Int(1)));
}

/// Service mode means a technician is driving over commands: no bootstrap.
/// Accepts either a boolean-typed value or a string `"true"`.
#[test]
fn start_in_service_mode_does_not_bootstrap() {
    for (bools, text) in [
        (&[("dashboard.service-mode-active", true)][..], &[][..]),
        (&[][..], &[("dashboard.service-mode-active", "true")][..]),
    ] {
        let (svc, bus, led) = start_gate(PhoneStore::in_memory(), "", "", bools, text);
        assert_gate_suppressed(&svc, &bus, &led);
    }
}

/// An explicit false (boolean or text) leaves the factory-fresh bootstrap
/// armed: the gate only suppresses on `true`.
#[test]
fn start_with_service_mode_false_still_bootstraps() {
    for (bools, text) in [
        (&[("dashboard.service-mode-active", false)][..], &[][..]),
        (&[][..], &[("dashboard.service-mode-active", "false")][..]),
    ] {
        let (svc, bus, led) = start_gate(PhoneStore::in_memory(), "", "", bools, text);
        assert_eq!(svc.mode(), Mode::Bootstrap);
        assert_eq!(
            topic_payloads(&bus),
            vec!["mode-entered:master-bootstrap:boot"]
        );
        assert_eq!(led.blinks, vec![format!("start:{BLINK_MS}")]);
    }
}

/// Stale members are removed and current members added in the same one
/// transaction, so a snapshot never leaves a half-replaced set visible.
#[test]
fn snapshot_batches_stale_removals_and_adds_in_one_transaction() {
    let mut bus = FakeBus::default();
    bus.seed("NONE", "04AABBCCDD");
    bus.set(SET_AUTHORIZED, &["04AABBCCDD", "04DEADBEEF"]);
    bus.set(SET_MASTERS, &["04STALE0000"]);
    bus.set(SET_PHONES, &["FP-STALE"]);
    start_with(&mut bus, &mut Service::new());

    assert_eq!(bus.transactions.len(), 1, "{:?}", bus.transactions);
    let ops = &bus.transactions[0];
    assert!(
        ops.contains(&format!("remove:{SET_AUTHORIZED}:04DEADBEEF")),
        "{ops:?}"
    );
    assert!(
        ops.contains(&format!("remove:{SET_MASTERS}:04STALE0000")),
        "{ops:?}"
    );
    assert!(
        ops.contains(&format!("remove:{SET_PHONES}:FP-STALE")),
        "{ops:?}"
    );
    assert_eq!(
        bus.set_members(SET_AUTHORIZED),
        vec!["04AABBCCDD".to_string()]
    );
    assert!(bus.set_members(SET_MASTERS).is_empty());
    assert!(bus.set_members(SET_PHONES).is_empty());
}

/// Empty lists add nothing (the broker's empty set is already the snapshot).
#[test]
fn empty_lists_produce_no_adds() {
    let mut bus = FakeBus::default();
    bus.seed("NONE", "");
    start_with(&mut bus, &mut Service::new());

    assert!(
        bus.transactions
            .iter()
            .flatten()
            .all(|op| !op.starts_with("add:")),
        "empty lists must not add members: {:?}",
        bus.transactions
    );
    assert!(bus.wrote(StateKey::System, FIELD_AUTHORIZED_COUNT, &Val::Int(0)));
    assert!(bus.wrote(StateKey::System, FIELD_MASTER_COUNT, &Val::Int(0)));
}

/// A last-used card that is no longer authorized is cleared.
#[test]
fn snapshot_clears_last_used_when_no_longer_authorized() {
    let mut bus = FakeBus::default();
    bus.seed("NONE", "04AABBCCDD");
    bus.system
        .push((FIELD_LAST_USED.into(), "04DEADBEEF".into()));
    start_with(&mut bus, &mut Service::new());

    assert!(bus.wrote(StateKey::System, FIELD_LAST_USED, &Val::Absent));
    assert!(
        !bus.system.iter().any(|(k, _)| k == FIELD_LAST_USED),
        "last-used must be gone: {:?}",
        bus.system
    );
}

/// A last-used card that is still authorized survives the snapshot.
#[test]
fn snapshot_keeps_last_used_while_authorized() {
    let mut bus = FakeBus::default();
    bus.seed("NONE", "04AABBCCDD");
    bus.system
        .push((FIELD_LAST_USED.into(), "04AABBCCDD".into()));
    start_with(&mut bus, &mut Service::new());

    assert!(!bus.wrote(StateKey::System, FIELD_LAST_USED, &Val::Absent));
    assert!(bus
        .system
        .iter()
        .any(|(k, v)| k == FIELD_LAST_USED && v == "04AABBCCDD"));
}

/// The phone list in the snapshot comes from the injected `PhoneStore`.
#[test]
fn snapshot_lists_injected_phone_fingerprints() {
    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len() / 2)
            .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
            .collect()
    }
    let der = unhex("3059301306072a8648ce3d020106082a8648ce3d0301070342000467a0991ccbcfa8b02924c58b54e902778a86990e6d67ccdbfc27f5093f23452caeeedc9725d086a4fe74f2b5706f2864ef5557e295ad50639d9e89fb5ad80818");
    let mut phones = PhoneStore::in_memory();
    phones.add(&der).unwrap();
    let fp = crate::phone::phone_fingerprint(&der);
    let mut svc = Service::with_phones(phones);

    let mut bus = FakeBus::default();
    bus.seed("NONE", "04AABBCCDD");
    start_with(&mut bus, &mut svc);
    assert_eq!(bus.set_members(SET_PHONES), vec![fp]);
}

/// An authorized tap writes the last-used UID and emits the event with the
/// bounded topic length.
#[test]
fn authorized_tap_publishes_last_used_and_access_granted() {
    let mut bus = FakeBus::default();
    bus.seed("NONE", "04AABBCCDD");
    let mut nfc = FakeNfc {
        up: true,
        uid: Some(vec![0x04, 0xAA, 0xBB, 0xCC, 0xDD]),
        opens: 0,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    let mut svc = Service::new();

    svc.start(&mut bus, &mut nfc, &mut led);
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);

    assert!(bus.wrote(StateKey::System, FIELD_LAST_USED, &Val::Text("04AABBCCDD".into())));
    assert!(
        bus.topic("access-granted:04AABBCCDD"),
        "event stream: {:?}",
        bus.topics
    );
    assert_eq!(bus.topics[0].0, EVENTS_TOPIC);
    assert_eq!(bus.topics[0].2, EVENT_MAX_LEN);
}

/// An event-publication failure is logged, never allowed to change the card
/// outcome: the authorized tap still opens and flashes green.
#[test]
fn event_failure_does_not_change_the_card_outcome() {
    let mut bus = FakeBus::default();
    bus.seed("NONE", "04AABBCCDD");
    bus.fail_topic = true;
    let mut nfc = FakeNfc {
        up: true,
        uid: Some(vec![0x04, 0xAA, 0xBB, 0xCC, 0xDD]),
        opens: 0,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    let mut svc = Service::new();

    svc.start(&mut bus, &mut nfc, &mut led);
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);
    assert!(bus.pushes.iter().any(|(_, v)| v == "passed"));
    assert_eq!(led.rgb.last(), Some(&Rgb::Green));
}

/// A failed settings write answers `save-failed` and publishes no success
/// snapshot.
#[test]
fn command_persist_failure_answers_save_failed() {
    let mut bus = FakeBus::default();
    bus.seed("NONE", "");
    let mut nfc = FakeNfc {
        up: true,
        uid: None,
        opens: 0,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);

    bus.fail_settings_push = true;
    bus.queued.push_back(b"add:04AABBCCDD".to_vec());
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);

    assert!(
        !svc.store.can_unlock("04AABBCCDD"),
        "failed enrollment must not authorize the card"
    );
    assert!(bus
        .pushes
        .iter()
        .any(|(k, v)| k == "command-error" && v == "save-failed"));
    assert!(bus
        .pushes
        .iter()
        .any(|(k, v)| k == "command-result" && v == "error:save failed"));
    assert!(
        bus.transactions
            .iter()
            .flatten()
            .all(|op| !op.starts_with("add:")),
        "no success snapshot after a failed write: {:?}",
        bus.transactions
    );
}

/// A failed bootstrap write flashes red, emits `error:save-failed:<uid>` and
/// stays in bootstrap.
#[test]
fn bootstrap_persist_failure_flashes_red_and_stays_in_bootstrap() {
    let mut bus = FakeBus::default();
    let mut nfc = FakeNfc {
        up: true,
        uid: Some(vec![0x04, 0xAA, 0x11, 0x11, 0x11, 0x11]),
        opens: 0,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    assert_eq!(svc.mode(), Mode::Bootstrap);

    bus.fail_settings_push = true;
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);

    assert_eq!(led.rgb.last(), Some(&Rgb::Red));
    assert!(
        bus.topic("error:save-failed:04AA11111111"),
        "{:?}",
        bus.topics
    );
    assert_eq!(svc.mode(), Mode::Bootstrap);
    assert!(
        bus.transactions
            .iter()
            .flatten()
            .all(|op| !op.starts_with("add:")),
        "no success snapshot after a failed write: {:?}",
        bus.transactions
    );
}

#[test]
fn command_remove_persist_failure_answers_save_failed() {
    let mut bus = FakeBus::default();
    bus.seed("NONE", "04AABBCCDD,04EEFF0011");
    let mut nfc = FakeNfc {
        up: true,
        uid: None,
        opens: 0,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    bus.transactions.clear();

    bus.fail_settings_push = true;
    bus.queued.push_back(b"remove:04EEFF0011".to_vec());
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);

    assert!(bus
        .pushes
        .iter()
        .any(|(k, v)| k == "command-error" && v == "save-failed"));
    assert!(
        bus.transactions.is_empty(),
        "no success snapshot after a failed write"
    );
}

#[test]
fn command_set_master_persist_failure_answers_save_failed() {
    let mut bus = FakeBus::default();
    bus.seed("04AA00000000", "04CC00000000");
    let mut nfc = FakeNfc {
        up: true,
        uid: None,
        opens: 0,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    bus.transactions.clear();

    bus.fail_settings_push = true;
    bus.queued.push_back(b"set-master:04BB00000000".to_vec());
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);

    assert!(bus
        .pushes
        .iter()
        .any(|(k, v)| k == "command-error" && v == "save-failed"));
    assert!(
        bus.transactions.is_empty(),
        "no success snapshot after a failed write"
    );
}

/// A no-op mutation persists nothing (the `persist` early return).
#[test]
fn unchanged_lists_skip_the_settings_write() {
    let mut bus = FakeBus::default();
    bus.seed("04AA00000000", "04CC00000000");
    let mut nfc = FakeNfc {
        up: true,
        uid: None,
        opens: 0,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    let before = bus.pushes.iter().filter(|(k, _)| k == KEY_MASTERS).count();

    bus.queued.push_back(b"set-master:04AA00000000".to_vec());
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);

    assert_eq!(
        bus.pushes.iter().filter(|(k, _)| k == KEY_MASTERS).count(),
        before,
        "an unchanged master list must not be written again"
    );
    assert!(bus
        .pushes
        .iter()
        .any(|(k, v)| k == "command-result" && v == "ok"));
}

/// A learn session whose commit fails only logs and flashes red, publishes no
/// success snapshot, and returns to idle.
#[test]
fn learn_exit_persist_failure_flashes_red_without_snapshot() {
    let mut bus = FakeBus::default();
    bus.seed("04AA00000000", "04CC00000000");
    let mut nfc = FakeNfc {
        up: true,
        uid: None,
        opens: 0,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    bus.transactions.clear();

    nfc.uid = Some(vec![0x04, 0xAA, 0x00, 0x00, 0x00, 0x00]);
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);
    assert_eq!(svc.mode(), Mode::Learn);

    nfc.uid = Some(vec![0x04, 0xEE, 0x00, 0x00, 0x00, 0x00]);
    svc.advance_to(20, &mut bus, &mut nfc, &mut led);

    bus.fail_settings_push = true;
    nfc.uid = Some(vec![0x04, 0xAA, 0x00, 0x00, 0x00, 0x00]);
    svc.advance_to(30, &mut bus, &mut nfc, &mut led);

    assert_eq!(led.rgb.last(), Some(&Rgb::Red));
    assert!(
        !bus.topic("error:save-failed:04EE00000000"),
        "learn exit commit failure only logs and flashes: {:?}",
        bus.topics
    );
    assert!(
        bus.transactions.is_empty(),
        "no success snapshot after a failed write"
    );
    assert_eq!(svc.mode(), Mode::Idle);
}

/// A learn session appends its cards to the authorized list and preserves the
/// cards that were already there.
#[test]
fn learn_exit_appends_and_preserves_existing_cards() {
    let mut bus = FakeBus::default();
    bus.seed("04AA00000000", "04CC00000000");
    let mut nfc = FakeNfc {
        up: true,
        uid: Some(vec![0x04, 0xAA, 0x00, 0x00, 0x00, 0x00]),
        opens: 0,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    bus.transactions.clear();

    svc.advance_to(10, &mut bus, &mut nfc, &mut led);
    assert_eq!(svc.mode(), Mode::Learn);
    assert_eq!(led.rgb.last(), Some(&Rgb::Amber));
    assert!(bus.topic("mode-entered:learn:card"), "{:?}", bus.topics);

    nfc.uid = Some(vec![0x04, 0xEE, 0x00, 0x00, 0x00, 0x00]);
    svc.advance_to(20, &mut bus, &mut nfc, &mut led);
    assert!(bus.topic("card-learned:04EE00000000"), "{:?}", bus.topics);
    assert_eq!(led.rgb.last(), Some(&Rgb::Green));

    nfc.uid = Some(vec![0x04, 0xAA, 0x00, 0x00, 0x00, 0x00]);
    svc.advance_to(30, &mut bus, &mut nfc, &mut led);
    assert_eq!(svc.mode(), Mode::Idle);
    assert_eq!(
        bus.set_members(SET_AUTHORIZED),
        vec!["04CC00000000".to_string(), "04EE00000000".to_string()],
        "existing cards must survive the session"
    );
    assert_eq!(
        bus.set_members(SET_MASTERS),
        vec!["04AA00000000".to_string()]
    );
    assert!(bus.topic("mode-exited:learn:card"), "{:?}", bus.topics);
    assert!(
        bus.pushes
            .iter()
            .any(|(k, v)| k == KEY_AUTHORIZED && v == "04CC00000000,04EE00000000"),
        "the settings write carries both cards: {:?}",
        bus.pushes
    );
}

/// An empty learn session writes nothing and publishes nothing beyond the
/// mode events.
#[test]
fn empty_learn_session_changes_nothing() {
    let mut bus = FakeBus::default();
    bus.seed("04AA00000000", "04CC00000000");
    let mut nfc = FakeNfc {
        up: true,
        uid: Some(vec![0x04, 0xAA, 0x00, 0x00, 0x00, 0x00]),
        opens: 0,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    let settings_writes = bus
        .pushes
        .iter()
        .filter(|(k, _)| k == KEY_AUTHORIZED || k == KEY_MASTERS)
        .count();
    bus.transactions.clear();

    svc.advance_to(10, &mut bus, &mut nfc, &mut led);
    nfc.uid = None;
    svc.advance_to(15, &mut bus, &mut nfc, &mut led);
    nfc.uid = Some(vec![0x04, 0xAA, 0x00, 0x00, 0x00, 0x00]);
    svc.advance_to(20, &mut bus, &mut nfc, &mut led);

    assert_eq!(svc.mode(), Mode::Idle);
    assert_eq!(
        bus.pushes
            .iter()
            .filter(|(k, _)| k == KEY_AUTHORIZED || k == KEY_MASTERS)
            .count(),
        settings_writes,
        "an empty session must not write settings: {:?}",
        bus.pushes
    );
    assert!(
        bus.transactions.is_empty(),
        "no snapshot: {:?}",
        bus.transactions
    );
    assert_eq!(
        bus.topics
            .iter()
            .filter(|(_, p, _)| p.contains("learn"))
            .map(|(_, p, _)| p.as_str())
            .collect::<Vec<_>>(),
        vec!["mode-entered:learn:card", "mode-exited:learn:card"]
    );
    assert_eq!(led.rgb.last(), Some(&Rgb::Off));
}

/// Both a card that already holds a role and a card already queued in this
/// session flash red and emit `card-duplicate:<uid>` instead of being queued.
#[test]
fn learn_duplicates_flash_red_and_publish_duplicate_events() {
    let mut bus = FakeBus::default();
    bus.seed("04AA00000000", "04CC00000000");
    let mut nfc = FakeNfc {
        up: true,
        uid: Some(vec![0x04, 0xAA, 0x00, 0x00, 0x00, 0x00]),
        opens: 0,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);
    assert_eq!(svc.mode(), Mode::Learn);

    nfc.uid = Some(vec![0x04, 0xCC, 0x00, 0x00, 0x00, 0x00]);
    svc.advance_to(20, &mut bus, &mut nfc, &mut led);
    assert!(bus.topic("card-duplicate:04CC00000000"), "{:?}", bus.topics);
    assert_eq!(led.rgb.last(), Some(&Rgb::Red));

    nfc.uid = Some(vec![0x04, 0xEE, 0x00, 0x00, 0x00, 0x00]);
    svc.advance_to(30, &mut bus, &mut nfc, &mut led);
    assert!(bus.topic("card-learned:04EE00000000"), "{:?}", bus.topics);

    nfc.uid = None;
    svc.advance_to(35, &mut bus, &mut nfc, &mut led);
    nfc.uid = Some(vec![0x04, 0xEE, 0x00, 0x00, 0x00, 0x00]);
    svc.advance_to(40, &mut bus, &mut nfc, &mut led);
    assert!(bus.topic("card-duplicate:04EE00000000"), "{:?}", bus.topics);
    assert_eq!(svc.mode(), Mode::Learn);
    assert_eq!(
        bus.topics
            .iter()
            .filter(|(_, p, _)| p == "card-learned:04EE00000000")
            .count(),
        1,
        "a queued card is only learned once: {:?}",
        bus.topics
    );
}

/// `learn:start` / `learn:stop` use the `command` trigger and move the
/// published learn state between `learn` and `idle`.
#[test]
fn learn_commands_publish_state_and_command_trigger() {
    let mut bus = FakeBus::default();
    bus.seed("NONE", "04CC00000000");
    let mut nfc = FakeNfc {
        up: true,
        uid: None,
        opens: 0,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);

    bus.queued.push_back(b"learn:start".to_vec());
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);
    assert_eq!(svc.mode(), Mode::Learn);
    assert!(bus.wrote(StateKey::System, FIELD_LEARN_STATE, &Val::Text("learn".into())));
    assert!(bus.topic("mode-entered:learn:command"), "{:?}", bus.topics);
    assert!(led.patterns.contains(&(LED_3, LED_MODE_LINEAR_ON)));
    assert!(led.patterns.contains(&(LED_7, LED_MODE_LINEAR_ON)));
    assert!(bus
        .pushes
        .iter()
        .any(|(k, v)| k == "command-result" && v == "ok"));

    bus.queued.push_back(b"learn:stop".to_vec());
    svc.advance_to(20, &mut bus, &mut nfc, &mut led);
    assert_eq!(svc.mode(), Mode::Idle);
    assert!(bus.wrote(StateKey::System, FIELD_LEARN_STATE, &Val::Text("idle".into())));
    assert!(bus.topic("mode-exited:learn:command"), "{:?}", bus.topics);
    assert!(led.patterns.contains(&(LED_3, LED_MODE_LINEAR_OFF)));
    assert!(led.patterns.contains(&(LED_7, LED_MODE_LINEAR_OFF)));
    assert_eq!(led.rgb.last(), Some(&Rgb::Off));
}

/// Phones queued in the session are committed on exit: the key lands in the
/// injected store, the snapshot lists its fingerprint and `phone-added`
/// names it.
#[test]
fn learn_exit_commits_queued_phones() {
    fn der() -> Vec<u8> {
        let hex = "3059301306072a8648ce3d020106082a8648ce3d0301070342000467a0991ccbcfa8b02924c58b54e902778a86990e6d67ccdbfc27f5093f23452caeeedc9725d086a4fe74f2b5706f2864ef5557e295ad50639d9e89fb5ad80818";
        (0..hex.len() / 2)
            .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
            .collect()
    }
    let key = der();
    let fp = phone_fingerprint(&key);
    let mut svc = Service::with_phones(PhoneStore::in_memory());
    let mut bus = FakeBus::default();
    bus.seed("NONE", "04CC00000000");
    let mut nfc = FakeNfc {
        up: true,
        uid: None,
        opens: 0,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    svc.start(&mut bus, &mut nfc, &mut led);

    bus.queued.push_back(b"learn:start".to_vec());
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);
    svc.learned_phones.push(key.clone());

    bus.queued.push_back(b"learn:stop".to_vec());
    svc.advance_to(20, &mut bus, &mut nfc, &mut led);

    assert_eq!(svc.phones.list(), vec![fp.clone()]);
    assert!(bus.topic(&format!("phone-added:{fp}")), "{:?}", bus.topics);
    assert_eq!(bus.set_members(SET_PHONES), vec![fp]);
    assert!(
        !bus.transactions
            .iter()
            .flatten()
            .any(|op| op.starts_with("remove:keycard:authorized")),
        "committing a phone must not replace cards: {:?}",
        bus.transactions
    );
}

/// A learn tap flashes green and re-arms to amber after `FLASH_MS`; the
/// LED never goes dark while the session is still active.
#[test]
fn learn_tap_flashes_green_then_settles_amber() {
    let mut bus = FakeBus::default();
    bus.seed("NONE", "04CC00000000");
    let mut nfc = FakeNfc {
        up: true,
        uid: None,
        opens: 0,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);

    bus.queued.push_back(b"learn:start".to_vec());
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);
    nfc.uid = Some(vec![0x04, 0xEE, 0x00, 0x00, 0x00, 0x00]);
    svc.advance_to(100, &mut bus, &mut nfc, &mut led);
    assert_eq!(led.rgb.last(), Some(&Rgb::Green));

    svc.advance_to(100 + FLASH_MS, &mut bus, &mut nfc, &mut led);
    assert_eq!(
        led.rgb.last(),
        Some(&Rgb::Amber),
        "green must settle on amber"
    );

    svc.advance_to(100 + 4 * FLASH_MS, &mut bus, &mut nfc, &mut led);
    assert_eq!(
        led.rgb.last(),
        Some(&Rgb::Amber),
        "amber must not flash off"
    );
}

/// Trigger strings match the wire event suffixes.
#[test]
fn trigger_strings_match_wire_suffixes() {
    assert_eq!(Trigger::Card.as_str(), "card");
    assert_eq!(Trigger::Command.as_str(), "command");
    assert_eq!(Trigger::Bootstrap.as_str(), "bootstrap");
    assert_eq!(Trigger::TeachIn.as_str(), "teach-in");
}

/// A phone key rejected by the store flashes red, is not enrolled, and the
/// session still exits cleanly.
#[test]
fn learn_exit_phone_failure_flashes_red_and_continues() {
    let mut bus = FakeBus::default();
    bus.seed("NONE", "04CC00000000");
    let mut nfc = FakeNfc {
        up: true,
        uid: None,
        opens: 0,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);

    bus.queued.push_back(b"learn:start".to_vec());
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);
    svc.learned_phones.push(vec![0x01, 0x02, 0x03]);

    bus.queued.push_back(b"learn:stop".to_vec());
    svc.advance_to(20, &mut bus, &mut nfc, &mut led);

    assert!(svc.phones.list().is_empty());
    assert_eq!(led.rgb.last(), Some(&Rgb::Red));
    assert_eq!(svc.mode(), Mode::Idle);
    assert!(bus.topic("mode-exited:learn:command"), "{:?}", bus.topics);
}

/// An unnormalizable queued UID is a save failure: log plus red flash, no
/// `error:save-failed` event, no snapshot, still idle.
#[test]
fn learn_exit_append_error_flashes_red_without_event() {
    let mut bus = FakeBus::default();
    bus.seed("NONE", "04CC00000000");
    let mut nfc = FakeNfc {
        up: true,
        uid: None,
        opens: 0,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    bus.transactions.clear();

    bus.queued.push_back(b"learn:start".to_vec());
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);
    svc.learned.push("not-a-uid".to_string());

    bus.queued.push_back(b"learn:stop".to_vec());
    svc.advance_to(20, &mut bus, &mut nfc, &mut led);

    assert!(
        !bus.topic("error:save-failed:not-a-uid"),
        "learn exit commit failure only logs and flashes: {:?}",
        bus.topics
    );
    assert_eq!(led.rgb.last(), Some(&Rgb::Red));
    assert!(bus.transactions.is_empty(), "{:?}", bus.transactions);
    assert_eq!(svc.mode(), Mode::Idle);
}

/// Set-read and transaction failures are logged; the counts still publish.
#[test]
fn snapshot_survives_broker_set_failures() {
    let mut bus = FakeBus::default();
    bus.seed("NONE", "04AABBCCDD");
    bus.fail_set_all = true;
    bus.fail_transaction = true;
    start_with(&mut bus, &mut Service::new());

    assert!(bus.transactions.is_empty());
    assert!(bus.wrote(StateKey::System, FIELD_AUTHORIZED_COUNT, &Val::Int(1)));
    assert!(bus.wrote(StateKey::System, FIELD_MASTER_COUNT, &Val::Int(0)));
}

// -------------------------------------------------------- phone tap auth

const PHONE_UID: [u8; 6] = [0x04, 0x11, 0x22, 0x33, 0x44, 0x55];
/// `phone_auth.go:199`: SELECT by AID, length `len(AID) = 08`, Le = 00.
const SELECT_APDU: [u8; 14] = [
    0x00, 0xA4, 0x04, 0x00, 0x08, 0xF0, 0x4C, 0x53, 0x43, 0x4F, 0x4F, 0x54, 0x01, 0x00,
];

fn test_key() -> p256::ecdsa::SigningKey {
    p256::ecdsa::SigningKey::from_bytes(&[7u8; 32].into()).unwrap()
}

fn test_der(key: &p256::ecdsa::SigningKey) -> Vec<u8> {
    use p256::pkcs8::EncodePublicKey;
    key.verifying_key()
        .to_public_key_der()
        .unwrap()
        .as_bytes()
        .to_vec()
}

/// An ISO-DEP phone tag whose SELECT succeeds and whose challenge is signed
/// by `key` (the fake sees the challenge bytes it is sent).
fn phone_nfc(key: &p256::ecdsa::SigningKey) -> FakeNfc {
    let mut nfc = FakeNfc {
        uid: Some(PHONE_UID.to_vec()),
        protocol: TagProtocol::IsoDep,
        signer: Some(key.clone()),
        ..FakeNfc::default()
    };
    nfc.replies.push_back(Ok(vec![0x90, 0x00]));
    nfc
}

fn unhealthy_phones() -> PhoneStore {
    PhoneStore::from_raw("not-hex\n")
}

/// The two APDUs are byte-exact: SELECT AID, then the challenge header and 32
/// fresh bytes.
#[test]
fn phone_select_and_challenge_apdus_are_exact() {
    let mut bus = FakeBus::default();
    bus.seed("NONE", "");
    let key = test_key();
    let mut nfc = phone_nfc(&key);
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);

    assert_eq!(nfc.apdus.len(), 2, "SELECT then challenge: {:?}", nfc.apdus);
    assert_eq!(nfc.apdus[0], SELECT_APDU.to_vec(), "exact SELECT APDU");
    assert_eq!(&nfc.apdus[1][..5], &[0x80, 0x10, 0x00, 0x00, 0x20]);
    assert_eq!(nfc.apdus[1].len(), 37, "32-byte challenge");
}

/// A known UID takes the card path even on an ISO-DEP tag: no APDU is sent
/// (`is_known` is checked before the phone path).
#[test]
fn known_uid_wins_over_iso_dep_and_never_exchanges_an_apdu() {
    let mut bus = FakeBus::default();
    bus.seed("NONE", "041122334455");
    let mut nfc = FakeNfc {
        uid: Some(PHONE_UID.to_vec()),
        protocol: TagProtocol::IsoDep,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);

    assert!(
        nfc.apdus.is_empty(),
        "known card must never be probed: {:?}",
        nfc.apdus
    );
    assert!(bus.pushes.iter().any(|(_, v)| v == "passed"));
    assert_eq!(led.rgb.last(), Some(&Rgb::Green));
}

/// A non-ISO-DEP unknown tag is a physical card and never consumes an APDU.
#[test]
fn non_iso_dep_unknown_uses_card_path_without_apdu() {
    let mut bus = FakeBus::default();
    bus.seed("NONE", "04CC00000000");
    let mut nfc = FakeNfc {
        uid: Some(PHONE_UID.to_vec()),
        protocol: TagProtocol::T2t,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);

    assert!(nfc.apdus.is_empty(), "{:?}", nfc.apdus);
    assert_eq!(led.rgb.last(), Some(&Rgb::Red));
    assert!(
        bus.topics.is_empty(),
        "no phone event for a card: {:?}",
        bus.topics
    );
}

/// A SELECT exchange error falls back to UID card handling in learn mode...
#[test]
fn select_error_falls_back_to_card_path_in_enrollment_mode() {
    let mut bus = FakeBus::default();
    bus.seed("04AA00000000", "04CC00000000");
    let mut nfc = FakeNfc {
        protocol: TagProtocol::IsoDep,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    bus.queued.push_back(b"learn:start".to_vec());
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);
    assert_eq!(svc.mode(), Mode::Learn);

    nfc.uid = Some(PHONE_UID.to_vec());
    svc.advance_to(20, &mut bus, &mut nfc, &mut led);

    assert_eq!(nfc.apdus, vec![SELECT_APDU.to_vec()], "one failed SELECT");
    assert!(bus.topic("card-learned:041122334455"), "{:?}", bus.topics);
    assert_eq!(svc.learned, vec!["041122334455".to_string()]);
}

/// ...but outside an enrollment mode the same error is a red flash with no
/// event and no card enrolment (no downgrade to an unknown card).
#[test]
fn select_error_outside_enrollment_flashes_red_without_event() {
    let mut bus = FakeBus::default();
    bus.seed("04AA00000000", "04CC00000000");
    let mut nfc = FakeNfc {
        uid: Some(PHONE_UID.to_vec()),
        protocol: TagProtocol::IsoDep,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);

    assert_eq!(nfc.apdus, vec![SELECT_APDU.to_vec()]);
    assert_eq!(led.rgb.last(), Some(&Rgb::Red));
    assert!(
        bus.topics.is_empty(),
        "no event outside enrollment: {:?}",
        bus.topics
    );
    assert!(svc.learned.is_empty());
}

/// A SELECT response other than exactly `90 00` means "not a phone
/// application": the tag takes the card path, in enrollment or not.
#[test]
fn select_rejection_is_not_a_phone_application() {
    let mut bus = FakeBus::default();
    bus.seed("04AA00000000", "04CC00000000");
    let mut nfc = FakeNfc {
        uid: Some(PHONE_UID.to_vec()),
        protocol: TagProtocol::IsoDep,
        ..FakeNfc::default()
    };
    nfc.replies.push_back(Ok(vec![0x6A, 0x82]));
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    bus.queued.push_back(b"learn:start".to_vec());
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);
    svc.advance_to(20, &mut bus, &mut nfc, &mut led);

    assert_eq!(nfc.apdus, vec![SELECT_APDU.to_vec()], "SELECT only");
    assert!(bus.topic("card-learned:041122334455"), "{:?}", bus.topics);
    assert!(
        !bus.topics.iter().any(|(_, p, _)| p.starts_with("phone-")),
        "not a phone: {:?}",
        bus.topics
    );
}

/// After a successful SELECT a failed proof is final: learn mode must not
/// treat the tag as a physical card.
#[test]
fn successful_select_never_falls_back_after_proof_failure() {
    let mut bus = FakeBus::default();
    bus.seed("04AA00000000", "04CC00000000");
    let mut nfc = FakeNfc {
        uid: Some(PHONE_UID.to_vec()),
        protocol: TagProtocol::IsoDep,
        ..FakeNfc::default()
    };
    nfc.replies.push_back(Ok(vec![0x90, 0x00]));
    nfc.replies.push_back(Ok(vec![0x01, 0x02, 0x03]));
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    bus.queued.push_back(b"learn:start".to_vec());
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);
    svc.advance_to(20, &mut bus, &mut nfc, &mut led);

    assert_eq!(nfc.apdus.len(), 2, "SELECT + challenge: {:?}", nfc.apdus);
    assert!(bus.topic("phone-rejected"), "{:?}", bus.topics);
    assert!(!bus.topic("card-learned:041122334455"), "{:?}", bus.topics);
    assert!(
        svc.learned.is_empty(),
        "a proven-phone failure is not a card"
    );
    assert_eq!(led.rgb.last(), Some(&Rgb::Red));
    assert_eq!(svc.mode(), Mode::Learn);
}

/// A challenge exchange error is also a failed proof: no fallback, and in
/// enrollment it reports `phone-rejected`.
#[test]
fn challenge_exchange_error_is_a_rejected_phone() {
    let mut bus = FakeBus::default();
    bus.seed("04AA00000000", "04CC00000000");
    let mut nfc = FakeNfc {
        uid: Some(PHONE_UID.to_vec()),
        protocol: TagProtocol::IsoDep,
        ..FakeNfc::default()
    };
    nfc.replies.push_back(Ok(vec![0x90, 0x00]));
    nfc.replies.push_back(Err(NfcError::Hal));
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    bus.queued.push_back(b"learn:start".to_vec());
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);
    svc.advance_to(20, &mut bus, &mut nfc, &mut led);

    assert_eq!(nfc.apdus.len(), 2);
    assert!(bus.topic("phone-rejected"), "{:?}", bus.topics);
    assert!(!bus.topic("card-learned:041122334455"), "{:?}", bus.topics);
    assert_eq!(led.rgb.last(), Some(&Rgb::Red));
}

/// A proof failure outside enrollment is red with no `phone-rejected`.
#[test]
fn phone_proof_failure_emits_rejected_only_in_enrollment() {
    let mut bus = FakeBus::default();
    bus.seed("04AA00000000", "04CC00000000");
    let mut nfc = FakeNfc {
        uid: Some(PHONE_UID.to_vec()),
        protocol: TagProtocol::IsoDep,
        ..FakeNfc::default()
    };
    nfc.replies.push_back(Ok(vec![0x90, 0x00]));
    nfc.replies.push_back(Ok(vec![0x00]));
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);

    assert_eq!(nfc.apdus.len(), 2);
    assert_eq!(led.rgb.last(), Some(&Rgb::Red));
    assert!(
        bus.topics.is_empty(),
        "no phone-rejected when idle: {:?}",
        bus.topics
    );
    assert!(!bus.pushes.iter().any(|(_, v)| v == "passed"));
}

/// An enrolled phone in idle grants access as `PHONE-<fp>`, without writing
/// `keycard-last-used-uid` (that field is for authorized card UIDs).
#[test]
fn verified_phone_in_idle_grants_access_without_last_used() {
    let key = test_key();
    let der = test_der(&key);
    let fp = phone_fingerprint(&der);
    let mut phones = PhoneStore::in_memory();
    phones.add(&der).unwrap();
    let mut svc = Service::with_phones(phones);

    let mut bus = FakeBus::default();
    bus.seed("04AA00000000", "04CC00000000");
    let mut nfc = phone_nfc(&key);
    let mut led = FakeLed::default();
    svc.start(&mut bus, &mut nfc, &mut led);
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);

    assert!(
        bus.pushes
            .iter()
            .any(|(k, v)| k == "uid" && v == &format!("PHONE-{fp}")),
        "{:?}",
        bus.pushes
    );
    assert!(bus.pushes.iter().any(|(_, v)| v == "passed"));
    assert!(
        bus.topic(&format!("access-granted:PHONE-{fp}")),
        "{:?}",
        bus.topics
    );
    assert!(
        !bus.wrote(StateKey::System, FIELD_LAST_USED, &Val::Text(format!("PHONE-{fp}"))),
        "a phone fingerprint is not an authorized UID"
    );
    assert_eq!(led.rgb.last(), Some(&Rgb::Green));
}

/// A verified phone in bootstrap cannot become master: red + rejected, the
/// mode stays armed for a physical card.
#[test]
fn verified_phone_in_bootstrap_is_rejected() {
    let key = test_key();
    let mut svc = Service::new();
    let mut bus = FakeBus::default();
    bus.seed("", "");
    let mut nfc = phone_nfc(&key);
    let mut led = FakeLed::default();
    svc.start(&mut bus, &mut nfc, &mut led);
    assert_eq!(svc.mode(), Mode::Bootstrap);
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);

    assert!(bus.topic("phone-rejected"), "{:?}", bus.topics);
    assert_eq!(led.rgb.last(), Some(&Rgb::Red));
    assert_eq!(svc.mode(), Mode::Bootstrap);
    assert!(!bus.pushes.iter().any(|(_, v)| v == "passed"));
}

/// A verified phone in learn is queued (LED stays amber) and committed by
/// the session exit; the tap itself only announces `phone-learned`.
#[test]
fn verified_phone_in_learn_queues_and_emits_learned() {
    let key = test_key();
    let der = test_der(&key);
    let fp = phone_fingerprint(&der);
    let mut svc = Service::new();
    let mut bus = FakeBus::default();
    bus.seed("04AA00000000", "04CC00000000");
    let mut nfc = FakeNfc::default();
    let mut led = FakeLed::default();
    svc.start(&mut bus, &mut nfc, &mut led);
    bus.queued.push_back(b"learn:start".to_vec());
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);

    nfc = phone_nfc(&key);
    svc.advance_to(20, &mut bus, &mut nfc, &mut led);

    assert_eq!(svc.learned_phones, vec![der.clone()]);
    assert!(
        bus.topic(&format!("phone-learned:{fp}")),
        "{:?}",
        bus.topics
    );
    assert_eq!(
        led.rgb.last(),
        Some(&Rgb::Amber),
        "learn session stays amber"
    );
    assert!(
        svc.phones.list().is_empty(),
        "committed on exit, not on tap"
    );
    assert!(!bus.topic(&format!("phone-added:{fp}")), "{:?}", bus.topics);
}

/// An already-enrolled phone is a duplicate in learn, not re-queued.
#[test]
fn enrolled_phone_in_learn_is_duplicate() {
    let key = test_key();
    let der = test_der(&key);
    let fp = phone_fingerprint(&der);
    let mut phones = PhoneStore::in_memory();
    phones.add(&der).unwrap();
    let mut svc = Service::with_phones(phones);
    let mut bus = FakeBus::default();
    bus.seed("04AA00000000", "04CC00000000");
    let mut nfc = FakeNfc::default();
    let mut led = FakeLed::default();
    svc.start(&mut bus, &mut nfc, &mut led);
    bus.queued.push_back(b"learn:start".to_vec());
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);

    nfc = phone_nfc(&key);
    svc.advance_to(20, &mut bus, &mut nfc, &mut led);

    assert!(
        bus.topic(&format!("phone-duplicate:{fp}")),
        "{:?}",
        bus.topics
    );
    assert!(svc.learned_phones.is_empty());
    assert_eq!(led.rgb.last(), Some(&Rgb::Red));
}

/// A phone already queued in the session is a duplicate by fingerprint.
#[test]
fn pending_phone_in_learn_is_duplicate() {
    let key = test_key();
    let der = test_der(&key);
    let fp = phone_fingerprint(&der);
    let mut svc = Service::new();
    let mut bus = FakeBus::default();
    bus.seed("04AA00000000", "04CC00000000");
    let mut nfc = FakeNfc::default();
    let mut led = FakeLed::default();
    svc.start(&mut bus, &mut nfc, &mut led);
    bus.queued.push_back(b"learn:start".to_vec());
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);

    nfc = phone_nfc(&key);
    svc.advance_to(20, &mut bus, &mut nfc, &mut led);
    assert_eq!(svc.learned_phones.len(), 1);

    nfc.uid = None;
    svc.advance_to(25, &mut bus, &mut nfc, &mut led);
    nfc.uid = Some(PHONE_UID.to_vec());
    nfc.replies.push_back(Ok(vec![0x90, 0x00]));
    svc.advance_to(30, &mut bus, &mut nfc, &mut led);

    assert!(
        bus.topic(&format!("phone-duplicate:{fp}")),
        "{:?}",
        bus.topics
    );
    assert_eq!(
        svc.learned_phones.len(),
        1,
        "pending phone is not queued twice"
    );
}

/// A verified phone that is not enrolled cannot unlock in idle.
#[test]
fn unknown_phone_in_idle_flashes_red() {
    let key = test_key();
    let mut svc = Service::new();
    let mut bus = FakeBus::default();
    bus.seed("04AA00000000", "04CC00000000");
    let mut nfc = phone_nfc(&key);
    let mut led = FakeLed::default();
    svc.start(&mut bus, &mut nfc, &mut led);
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);

    assert_eq!(led.rgb.last(), Some(&Rgb::Red));
    assert!(!bus.pushes.iter().any(|(_, v)| v == "passed"));
    assert!(bus.topics.is_empty(), "{:?}", bus.topics);
}

/// An unhealthy phone store disables phone auth: red, and in enrollment
/// modes `phone-error`; physical cards are unaffected.
#[test]
fn unhealthy_phone_store_blocks_phone_auth_with_phone_error() {
    let key = test_key();
    let mut svc = Service::with_phones(unhealthy_phones());
    let mut bus = FakeBus::default();
    bus.seed("04AA00000000", "04CC00000000");
    let mut nfc = FakeNfc::default();
    let mut led = FakeLed::default();
    svc.start(&mut bus, &mut nfc, &mut led);

    // Outside enrollment: red, no event.
    nfc = phone_nfc(&key);
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);
    assert_eq!(led.rgb.last(), Some(&Rgb::Red));
    assert!(bus.topics.is_empty(), "{:?}", bus.topics);
    assert!(!bus.pushes.iter().any(|(_, v)| v == "passed"));

    // In learn: `phone-error`, still nothing enrolled.
    nfc.uid = None;
    svc.advance_to(15, &mut bus, &mut nfc, &mut led);
    bus.queued.push_back(b"learn:start".to_vec());
    svc.advance_to(20, &mut bus, &mut nfc, &mut led);
    nfc.uid = Some(PHONE_UID.to_vec());
    nfc.replies.push_back(Ok(vec![0x90, 0x00]));
    svc.advance_to(30, &mut bus, &mut nfc, &mut led);

    assert!(bus.topic("phone-error"), "{:?}", bus.topics);
    assert!(svc.learned_phones.is_empty());
    assert_eq!(led.rgb.last(), Some(&Rgb::Red));
}

/// One arrival per held tag: the proof exchange runs once, not every tick.
#[test]
fn held_iso_dep_tag_runs_proof_once() {
    let key = test_key();
    let mut svc = Service::new();
    let mut bus = FakeBus::default();
    bus.seed("04AA00000000", "04CC00000000");
    let mut nfc = phone_nfc(&key);
    let mut led = FakeLed::default();
    svc.start(&mut bus, &mut nfc, &mut led);
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);
    assert_eq!(nfc.apdus.len(), 2);

    for t in [20, 30, 40] {
        svc.advance_to(t, &mut bus, &mut nfc, &mut led);
    }
    assert_eq!(
        nfc.apdus.len(),
        2,
        "a held tag is not re-proven: {:?}",
        nfc.apdus
    );
}

// ------------------------------------------------- bootstrap / teach-in

fn topic_payloads(bus: &FakeBus) -> Vec<String> {
    bus.topics
        .iter()
        .filter(|(t, _, _)| t == EVENTS_TOPIC)
        .map(|(_, p, _)| p.clone())
        .collect()
}

/// Bootstrap announces itself on the event stream and the learn state, and
/// blinks amber at the 500 ms cadence.
#[test]
fn bootstrap_enter_blinks_publishes_state_and_boot_event() {
    let mut bus = FakeBus::default();
    bus.seed("", "");
    let mut nfc = FakeNfc::default();
    let mut led = FakeLed::default();
    let mut svc = Service::new();

    svc.start(&mut bus, &mut nfc, &mut led);

    assert_eq!(svc.mode(), Mode::Bootstrap);
    assert_eq!(svc.current_mode_name(), "master-bootstrap");
    assert!(
        led.blinks.contains(&format!("start:{BLINK_MS}")),
        "{:?}",
        led.blinks
    );
    assert!(bus.wrote(
        StateKey::System,
        FIELD_LEARN_STATE,
        &Val::Text("master-bootstrap".into())
    ));
    assert_eq!(
        topic_payloads(&bus),
        vec!["mode-entered:master-bootstrap:boot"]
    );
}

/// The bootstrap tap replaces the master list, leaves the authorized list
/// untouched, exits to idle, and emits the expected events in order.
#[test]
fn bootstrap_tap_sets_master_preserves_authorized_and_orders_events() {
    let mut bus = FakeBus::default();
    bus.seed("", "04CC00000000");
    let mut nfc = FakeNfc::default();
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    assert_eq!(svc.mode(), Mode::Idle);
    svc.enter_bootstrap(&mut bus, &mut led);
    bus.transactions.clear();
    bus.topics.clear();

    nfc.uid = Some(vec![0x04, 0xAA, 0x00, 0x00, 0x00, 0x00]);
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);

    assert_eq!(svc.mode(), Mode::Idle);
    assert_eq!(svc.current_mode_name(), "idle");
    assert_eq!(
        bus.set_members(SET_MASTERS),
        vec!["04AA00000000".to_string()]
    );
    assert_eq!(
        bus.set_members(SET_AUTHORIZED),
        vec!["04CC00000000".to_string()],
        "bootstrap must never clear authorized"
    );
    assert!(svc.store.can_unlock("04CC00000000"));
    assert_eq!(
        topic_payloads(&bus),
        vec![
            "master-added:04AA00000000:bootstrap",
            "mode-exited:master-bootstrap:card",
        ]
    );
    assert!(bus.wrote(StateKey::System, FIELD_LEARN_STATE, &Val::Text("idle".into())));
    assert!(led.blinks.contains(&"stop".to_string()), "{:?}", led.blinks);
    assert_eq!(led.rgb.last(), Some(&Rgb::Amber));
    assert_eq!(
        bus.transactions.len(),
        1,
        "one snapshot after the successful tap"
    );
}

/// A UID that already holds a role is rejected in bootstrap: red, exact
/// event, mode stays armed and nothing is written.
#[test]
fn bootstrap_rejects_registered_uid_and_stays_armed() {
    let mut bus = FakeBus::default();
    bus.seed("", "04CC00000000");
    let mut nfc = FakeNfc::default();
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    svc.enter_bootstrap(&mut bus, &mut led);
    bus.transactions.clear();
    bus.topics.clear();

    nfc.uid = Some(vec![0x04, 0xCC, 0x00, 0x00, 0x00, 0x00]);
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);

    assert_eq!(
        topic_payloads(&bus),
        vec!["rejected:already-authorized:04CC00000000"],
        "only the rejection event is emitted"
    );
    assert_eq!(svc.mode(), Mode::Bootstrap);
    assert_eq!(led.rgb.last(), Some(&Rgb::Red));
    assert!(
        bus.transactions.is_empty(),
        "no success snapshot: {:?}",
        bus.transactions
    );
    assert_eq!(
        bus.set_members(SET_AUTHORIZED),
        vec!["04CC00000000".to_string()]
    );
}

/// `cancelBootstrap` leaves no write behind, turns the LED off and is
/// idempotent (a second cancel emits nothing).
#[test]
fn cancel_bootstrap_is_idempotent_and_clears_blink() {
    let mut bus = FakeBus::default();
    bus.seed("", "");
    let mut nfc = FakeNfc::default();
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    assert_eq!(svc.mode(), Mode::Bootstrap);
    bus.topics.clear();
    let writes = bus.pushes.len();

    svc.cancel_bootstrap(&mut bus, &mut led, Trigger::Command);
    assert_eq!(svc.mode(), Mode::Idle);
    assert_eq!(
        topic_payloads(&bus),
        vec!["mode-exited:master-bootstrap:command"]
    );
    assert!(bus.wrote(StateKey::System, FIELD_LEARN_STATE, &Val::Text("idle".into())));
    assert_eq!(led.blinks.last().map(String::as_str), Some("stop"));
    assert_eq!(led.rgb.last(), Some(&Rgb::Off));
    assert_eq!(
        bus.pushes.iter().filter(|(k, _)| k == KEY_MASTERS).count(),
        0,
        "cancel writes no credential list"
    );

    svc.cancel_bootstrap(&mut bus, &mut led, Trigger::Card);
    assert_eq!(
        topic_payloads(&bus),
        vec!["mode-exited:master-bootstrap:command"]
    );
    assert!(
        bus.pushes.len() > writes,
        "the first cancel did publish state"
    );
}

/// `learn:master:stop` cancels bootstrap as well as teach-in.
#[test]
fn learn_master_stop_cancels_bootstrap() {
    let mut bus = FakeBus::default();
    bus.seed("", "");
    let mut nfc = FakeNfc::default();
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    assert_eq!(svc.mode(), Mode::Bootstrap);
    bus.topics.clear();
    bus.transactions.clear();

    bus.queued.push_back(b"learn:master:stop".to_vec());
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);

    assert_eq!(svc.mode(), Mode::Idle);
    assert!(bus
        .pushes
        .iter()
        .any(|(k, v)| k == "command-result" && v == "ok"));
    assert_eq!(
        topic_payloads(&bus),
        vec!["mode-exited:master-bootstrap:command"]
    );
    assert!(bus.wrote(StateKey::System, FIELD_LEARN_STATE, &Val::Text("idle".into())));
    assert_eq!(led.blinks.last().map(String::as_str), Some("stop"));
    assert_eq!(led.rgb.last(), Some(&Rgb::Off));
    assert!(bus.transactions.is_empty());
}

/// `learn:master:start` arms teach-in with the learn state, the blink and
/// the `mode-entered:master` event.
#[test]
fn learn_master_start_enters_teach_in() {
    let mut bus = FakeBus::default();
    bus.seed("NONE", "04CC00000000");
    let mut nfc = FakeNfc::default();
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    bus.topics.clear();

    bus.queued.push_back(b"learn:master:start".to_vec());
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);

    assert_eq!(svc.mode(), Mode::MasterTeachIn);
    assert_eq!(svc.current_mode_name(), "master-teach-in");
    assert_eq!(topic_payloads(&bus), vec!["mode-entered:master"]);
    assert!(bus.wrote(
        StateKey::System,
        FIELD_LEARN_STATE,
        &Val::Text("master-teach-in".into())
    ));
    assert!(
        led.blinks.contains(&format!("start:{BLINK_MS}")),
        "{:?}",
        led.blinks
    );
    assert!(bus
        .pushes
        .iter()
        .any(|(k, v)| k == "command-result" && v == "ok"));
}

/// Teach-in appends the new card as master, keeps the authorized list and
/// emits the three expected events in order.
#[test]
fn teach_in_appends_master_and_emits_three_events() {
    let mut bus = FakeBus::default();
    bus.seed("NONE", "04CC00000000");
    let mut nfc = FakeNfc::default();
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    bus.queued.push_back(b"learn:master:start".to_vec());
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);
    bus.topics.clear();
    bus.transactions.clear();

    nfc.uid = Some(vec![0x04, 0xEE, 0x00, 0x00, 0x00, 0x00]);
    svc.advance_to(20, &mut bus, &mut nfc, &mut led);

    assert_eq!(svc.mode(), Mode::Idle);
    assert_eq!(
        bus.set_members(SET_MASTERS),
        vec!["04EE00000000".to_string()]
    );
    assert_eq!(
        bus.set_members(SET_AUTHORIZED),
        vec!["04CC00000000".to_string()]
    );
    assert_eq!(
        topic_payloads(&bus),
        vec![
            "master-learned:04EE00000000",
            "master-added:04EE00000000:teach-in",
            "mode-exited:master",
        ]
    );
    assert!(bus.wrote(StateKey::System, FIELD_LEARN_STATE, &Val::Text("idle".into())));
    assert!(led.blinks.contains(&"stop".to_string()));
    assert_eq!(led.rgb.last(), Some(&Rgb::Amber));
    assert_eq!(bus.transactions.len(), 1);
}

/// A card known in either role is rejected in teach-in; the mode stays
/// armed and the lists are unchanged.
#[test]
fn teach_in_rejects_known_uid_in_either_role() {
    let mut bus = FakeBus::default();
    bus.seed("04AA00000000", "04CC00000000");
    let mut nfc = FakeNfc::default();
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    bus.queued.push_back(b"learn:master:start".to_vec());
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);
    bus.topics.clear();
    bus.transactions.clear();

    nfc.uid = Some(vec![0x04, 0xAA, 0x00, 0x00, 0x00, 0x00]);
    svc.advance_to(20, &mut bus, &mut nfc, &mut led);
    assert_eq!(
        topic_payloads(&bus),
        vec!["rejected:already-authorized:04AA00000000"]
    );
    assert_eq!(svc.mode(), Mode::MasterTeachIn);
    assert_eq!(led.rgb.last(), Some(&Rgb::Red));

    nfc.uid = None;
    svc.advance_to(25, &mut bus, &mut nfc, &mut led);
    nfc.uid = Some(vec![0x04, 0xCC, 0x00, 0x00, 0x00, 0x00]);
    svc.advance_to(30, &mut bus, &mut nfc, &mut led);
    assert_eq!(
        topic_payloads(&bus),
        vec![
            "rejected:already-authorized:04AA00000000",
            "rejected:already-authorized:04CC00000000",
        ]
    );
    assert_eq!(svc.mode(), Mode::MasterTeachIn);
    assert_eq!(
        bus.set_members(SET_MASTERS),
        vec!["04AA00000000".to_string()]
    );
    assert_eq!(
        bus.set_members(SET_AUTHORIZED),
        vec!["04CC00000000".to_string()]
    );
    assert!(bus.transactions.is_empty());
}

/// A failed settings write in teach-in is red, names the UID, emits no
/// success event and leaves the mode armed.
#[test]
fn teach_in_persist_failure_stays_in_teach_in() {
    let mut bus = FakeBus::default();
    bus.seed("NONE", "04CC00000000");
    let mut nfc = FakeNfc::default();
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    bus.queued.push_back(b"learn:master:start".to_vec());
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);
    bus.topics.clear();
    bus.transactions.clear();

    bus.fail_settings_push = true;
    nfc.uid = Some(vec![0x04, 0xEE, 0x00, 0x00, 0x00, 0x00]);
    svc.advance_to(20, &mut bus, &mut nfc, &mut led);

    assert_eq!(topic_payloads(&bus), vec!["error:save-failed:04EE00000000"]);
    assert_eq!(svc.mode(), Mode::MasterTeachIn);
    assert_eq!(led.rgb.last(), Some(&Rgb::Red));
    assert!(bus.transactions.is_empty());
}

/// `learn:master:start` supersedes bootstrap: the bootstrap exit event
/// precedes the teach-in entry, and the command succeeds.
#[test]
fn learn_master_start_supersedes_bootstrap() {
    let mut bus = FakeBus::default();
    bus.seed("", "");
    let mut nfc = FakeNfc::default();
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    assert_eq!(svc.mode(), Mode::Bootstrap);
    bus.topics.clear();

    bus.queued.push_back(b"learn:master:start".to_vec());
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);

    assert_eq!(svc.mode(), Mode::MasterTeachIn);
    assert_eq!(
        topic_payloads(&bus),
        vec![
            "mode-exited:master-bootstrap:command",
            "mode-entered:master"
        ]
    );
    assert!(bus
        .pushes
        .iter()
        .any(|(k, v)| k == "command-result" && v == "ok"));
    assert!(bus.wrote(
        StateKey::System,
        FIELD_LEARN_STATE,
        &Val::Text("master-teach-in".into())
    ));
    assert_eq!(led.blinks.last(), Some(&format!("start:{BLINK_MS}")));
}

/// Every mode conflict answers with its error message and `wrong-mode:<mode>`.
#[test]
fn teach_in_commands_use_expected_prose_and_modes() {
    let mut bus = FakeBus::default();
    bus.seed("NONE", "04CC00000000");
    let mut nfc = FakeNfc::default();
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);

    // learn:master:start while learning.
    bus.queued.push_back(b"learn:start".to_vec());
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);
    bus.queued.push_back(b"learn:master:start".to_vec());
    svc.advance_to(20, &mut bus, &mut nfc, &mut led);
    assert_eq!(svc.mode(), Mode::Learn);
    assert!(bus
        .pushes
        .iter()
        .any(|(k, v)| k == "command-error" && v == "wrong-mode:learn"));
    assert!(bus
        .pushes
        .iter()
        .any(|(k, v)| k == "command-result" && v == "error:in learn mode"));

    // learn:master:start while already in teach-in.
    bus.queued.push_back(b"learn:stop".to_vec());
    svc.advance_to(30, &mut bus, &mut nfc, &mut led);
    bus.queued.push_back(b"learn:master:start".to_vec());
    svc.advance_to(40, &mut bus, &mut nfc, &mut led);
    assert_eq!(svc.mode(), Mode::MasterTeachIn);
    bus.queued.push_back(b"learn:start".to_vec());
    svc.advance_to(45, &mut bus, &mut nfc, &mut led);
    assert_eq!(
        svc.mode(),
        Mode::MasterTeachIn,
        "learn:start must not supersede teach-in"
    );
    assert!(bus
        .pushes
        .iter()
        .any(|(k, v)| k == "command-result" && v == "error:in master teach-in"));
    bus.queued.push_back(b"learn:master:start".to_vec());
    svc.advance_to(50, &mut bus, &mut nfc, &mut led);
    assert!(bus
        .pushes
        .iter()
        .any(|(k, v)| k == "command-error" && v == "wrong-mode:master-teach-in"));
    assert!(bus
        .pushes
        .iter()
        .any(|(k, v)| k == "command-result" && v == "error:already in master teach-in"));

    // learn:master:stop ends teach-in.
    bus.topics.clear();
    bus.queued.push_back(b"learn:master:stop".to_vec());
    svc.advance_to(60, &mut bus, &mut nfc, &mut led);
    assert_eq!(svc.mode(), Mode::Idle);
    assert_eq!(topic_payloads(&bus), vec!["mode-exited:master"]);
    assert!(bus.wrote(StateKey::System, FIELD_LEARN_STATE, &Val::Text("idle".into())));
    assert_eq!(led.blinks.last().map(String::as_str), Some("stop"));

    // learn:master:stop outside a master mode is a wrong-mode answer.
    bus.queued.push_back(b"learn:master:stop".to_vec());
    svc.advance_to(70, &mut bus, &mut nfc, &mut led);
    assert!(bus
        .pushes
        .iter()
        .any(|(k, v)| k == "command-error" && v == "wrong-mode:idle"));
    assert!(bus
        .pushes
        .iter()
        .any(|(k, v)| k == "command-result" && v == "error:not in master teach-in"));
}

/// A verified phone can never become master: red + `phone-rejected` in
/// teach-in as in bootstrap, and the mode stays armed.
#[test]
fn verified_phone_in_teach_in_is_rejected() {
    let key = test_key();
    let mut svc = Service::new();
    let mut bus = FakeBus::default();
    bus.seed("NONE", "04CC00000000");
    let mut nfc = FakeNfc::default();
    let mut led = FakeLed::default();
    svc.start(&mut bus, &mut nfc, &mut led);
    bus.queued.push_back(b"learn:master:start".to_vec());
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);
    assert_eq!(svc.mode(), Mode::MasterTeachIn);
    bus.topics.clear();

    nfc = phone_nfc(&key);
    svc.advance_to(20, &mut bus, &mut nfc, &mut led);

    assert_eq!(topic_payloads(&bus), vec!["phone-rejected"]);
    assert_eq!(led.rgb.last(), Some(&Rgb::Red));
    assert_eq!(svc.mode(), Mode::MasterTeachIn);
    assert!(svc.store.list_masters().is_empty());
}

/// An ISO-DEP tag whose SELECT cannot be exchanged is still eligible for
/// UID enrolment in teach-in.
#[test]
fn select_error_falls_back_to_card_path_in_teach_in() {
    let mut bus = FakeBus::default();
    bus.seed("NONE", "04CC00000000");
    let mut nfc = FakeNfc::default();
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    bus.queued.push_back(b"learn:master:start".to_vec());
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);
    bus.topics.clear();

    nfc.uid = Some(PHONE_UID.to_vec());
    nfc.protocol = TagProtocol::IsoDep;
    svc.advance_to(20, &mut bus, &mut nfc, &mut led);

    assert_eq!(nfc.apdus, vec![SELECT_APDU.to_vec()]);
    assert_eq!(
        topic_payloads(&bus),
        vec![
            "master-learned:041122334455",
            "master-added:041122334455:teach-in",
            "mode-exited:master",
        ]
    );
    assert_eq!(svc.mode(), Mode::Idle);
}

/// Reader recovery re-arms the amber blink in bootstrap as well as teach-in.
#[test]
fn reader_recovery_restores_amber_blink_in_master_modes() {
    // Bootstrap: the factory-fresh start fails to open, then the reader
    // comes back.
    let mut bus = FakeBus::default();
    bus.seed("", "");
    let mut nfc = FakeNfc {
        up: false,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    assert_eq!(svc.mode(), Mode::Bootstrap);
    assert_eq!(led.rgb.last(), Some(&Rgb::Red), "reader fault is red");
    nfc.up = true;
    svc.advance_to(1_000, &mut bus, &mut nfc, &mut led);
    assert_eq!(led.rgb.last(), Some(&Rgb::Amber));
    assert_eq!(led.blinks.last(), Some(&format!("start:{BLINK_MS}")));

    // Teach-in: reader down at start (authorized card suppresses bootstrap),
    // command arms teach-in, reader returns.
    let mut bus = FakeBus::default();
    bus.seed("NONE", "04CC00000000");
    let mut nfc = FakeNfc {
        up: false,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    let mut svc = Service::new();
    svc.start(&mut bus, &mut nfc, &mut led);
    bus.queued.push_back(b"learn:master:start".to_vec());
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);
    assert_eq!(svc.mode(), Mode::MasterTeachIn);
    assert_eq!(led.rgb.last(), Some(&Rgb::Red));
    nfc.up = true;
    svc.advance_to(1_000, &mut bus, &mut nfc, &mut led);
    assert_eq!(led.rgb.last(), Some(&Rgb::Amber));
    assert_eq!(led.blinks.last(), Some(&format!("start:{BLINK_MS}")));
}

/// The mode-name contract covers all four states; idle is the default.
#[test]
fn current_mode_names_match_contract() {
    assert_eq!(Service::new().current_mode_name(), "idle");
}

// ------------------------------------------------- K7 command surface

/// The (command-result, command-error) pairs in publish order.
fn answers(bus: &FakeBus) -> Vec<(String, String)> {
    bus.pushes
        .windows(2)
        .filter(|w| w[0].0 == "command-result" && w[1].0 == "command-error")
        .map(|w| (w[0].1.clone(), w[1].1.clone()))
        .collect()
}

fn answer(prose: &str, code: &str) -> (String, String) {
    (prose.to_string(), code.to_string())
}

/// A started service over seeded lists, with the start-time publishes
/// cleared so a test only observes its own command.
fn start_seeded(masters: &str, authorized: &str) -> (Service, FakeBus) {
    let mut bus = FakeBus::default();
    bus.seed(masters, authorized);
    let mut svc = Service::new();
    start_with(&mut bus, &mut svc);
    bus.pushes.clear();
    bus.state_writes.clear();
    bus.topics.clear();
    bus.transactions.clear();
    (svc, bus)
}

fn run(svc: &mut Service, bus: &mut FakeBus, cmd: &str) {
    let mut nfc = FakeNfc {
        up: true,
        uid: None,
        opens: 0,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    bus.queued.push_back(cmd.as_bytes().to_vec());
    svc.advance_to(svc.now + 10, bus, &mut nfc, &mut led);
}

fn setting(bus: &FakeBus, key: &str) -> String {
    bus.settings
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.clone())
        .unwrap_or_default()
}

fn phone_key(seed: u8) -> p256::ecdsa::SigningKey {
    p256::ecdsa::SigningKey::from_bytes(&[seed; 32].into()).unwrap()
}

fn phones_with(keys: &[p256::ecdsa::SigningKey]) -> PhoneStore {
    let mut phones = PhoneStore::in_memory();
    for key in keys {
        phones.add(&test_der(key)).unwrap();
    }
    phones
}

#[test]
fn list_and_count_answer_in_expected_order() {
    let (mut svc, mut bus) = start_seeded("NONE", "04AABBCCDD,04EEFF0011");

    run(&mut svc, &mut bus, "list");
    assert_eq!(
        answers(&bus),
        vec![
            answer("count:2", ""),
            answer("card:04AABBCCDD", ""),
            answer("card:04EEFF0011", ""),
        ]
    );

    bus.pushes.clear();
    run(&mut svc, &mut bus, "count");
    assert_eq!(answers(&bus), vec![answer("count:2", "")]);

    bus.pushes.clear();
    run(&mut svc, &mut bus, "master:list");
    assert_eq!(answers(&bus), vec![answer("count:0", "")]);
}

#[test]
fn add_authorized_normalizes_snapshots_and_emits_command_event() {
    let (mut svc, mut bus) = start_seeded("NONE", "");

    run(&mut svc, &mut bus, "add:04:aa:bb:cc:dd");

    assert_eq!(answers(&bus), vec![answer("ok", "")]);
    assert_eq!(setting(&bus, KEY_AUTHORIZED), "04AABBCCDD");
    assert!(
        bus.topic("card-added:04AABBCCDD:command"),
        "{:?}",
        bus.topics
    );
    assert_eq!(
        bus.set_members(SET_AUTHORIZED),
        vec!["04AABBCCDD".to_string()]
    );
    assert!(bus.wrote(StateKey::System, FIELD_AUTHORIZED_COUNT, &Val::Int(1)));
}

#[test]
fn add_errors_use_expected_code_and_prose() {
    let cases = [
        ("add:", "error:empty uid", "empty-uid"),
        ("add:ZZ", "error:invalid uid", "bad-uid"),
        (
            "add:04AABBCCDD",
            "error:already authorized",
            "already-authorized",
        ),
        (
            "add:04AA00000000",
            "error:already registered as a master",
            "already-registered",
        ),
    ];
    for (cmd, prose, code) in cases {
        let (mut svc, mut bus) = start_seeded("04AA00000000", "04AABBCCDD");
        run(&mut svc, &mut bus, cmd);
        assert_eq!(answers(&bus), vec![answer(prose, code)], "{cmd}");
        assert!(bus.transactions.is_empty(), "{cmd}: no snapshot");
        assert!(bus.topics.is_empty(), "{cmd}: no event");
    }
}

#[test]
fn remove_force_matrix_uses_expected_precedence() {
    let (mut svc, mut bus) = start_seeded("NONE", "04AABBCCDD");
    // Membership is checked before the last-credential rule.
    run(&mut svc, &mut bus, "remove:04EEFF0011");
    assert_eq!(answers(&bus), vec![answer("error:not found", "not-found")]);
    assert!(bus.topics.is_empty());

    bus.pushes.clear();
    run(&mut svc, &mut bus, "remove:04AABBCCDD");
    assert_eq!(
        answers(&bus),
        vec![answer(
            "error:cannot remove last authorized card",
            "last-credential"
        )]
    );
    assert!(bus.topics.is_empty());
    assert!(bus.transactions.is_empty());

    bus.pushes.clear();
    run(&mut svc, &mut bus, "remove:04AABBCCDD:force");
    assert_eq!(answers(&bus), vec![answer("ok", "")]);
    assert_eq!(setting(&bus, KEY_AUTHORIZED), "");
    assert!(
        bus.topic("card-removed:04AABBCCDD:command"),
        "{:?}",
        bus.topics
    );
    assert!(bus.set_members(SET_AUTHORIZED).is_empty());

    let (mut svc, mut bus) = start_seeded("NONE", "04AABBCCDD,04EEFF0011");
    run(&mut svc, &mut bus, "remove:");
    assert_eq!(answers(&bus), vec![answer("error:empty uid", "empty-uid")]);
    bus.pushes.clear();
    run(&mut svc, &mut bus, "remove:ZZ");
    assert_eq!(answers(&bus), vec![answer("error:invalid uid", "bad-uid")]);
}

#[test]
fn master_list_and_mutations_emit_snapshots_and_events() {
    let (mut svc, mut bus) = start_seeded("04AA00000000", "04CC00000000");

    run(&mut svc, &mut bus, "master:list");
    assert_eq!(
        answers(&bus),
        vec![answer("count:1", ""), answer("master:04AA00000000", "")]
    );

    bus.pushes.clear();
    bus.topics.clear();
    run(&mut svc, &mut bus, "master:add:04BB00000000");
    assert_eq!(answers(&bus), vec![answer("ok", "")]);
    assert_eq!(setting(&bus, KEY_MASTERS), "04AA00000000,04BB00000000");
    assert!(
        bus.topic("master-added:04BB00000000:command"),
        "{:?}",
        bus.topics
    );
    assert_eq!(
        bus.set_members(SET_MASTERS),
        vec!["04AA00000000".to_string(), "04BB00000000".to_string()]
    );
    assert_eq!(
        bus.set_members(SET_AUTHORIZED),
        vec!["04CC00000000".to_string()]
    );

    bus.pushes.clear();
    bus.topics.clear();
    run(&mut svc, &mut bus, "master:remove:04AA00000000");
    assert_eq!(answers(&bus), vec![answer("ok", "")]);
    assert_eq!(setting(&bus, KEY_MASTERS), "04BB00000000");
    assert!(
        bus.topic("master-removed:04AA00000000:command"),
        "{:?}",
        bus.topics
    );

    bus.pushes.clear();
    bus.topics.clear();
    run(&mut svc, &mut bus, "master:clear");
    assert_eq!(answers(&bus), vec![answer("ok", "")]);
    assert_eq!(setting(&bus, KEY_MASTERS), "");
    assert!(bus.topic("masters-cleared"), "{:?}", bus.topics);
    assert!(bus.set_members(SET_MASTERS).is_empty());
    assert_eq!(
        bus.set_members(SET_AUTHORIZED),
        vec!["04CC00000000".to_string()]
    );

    // Idempotent, writes nothing and says nothing on the event stream.
    bus.pushes.clear();
    bus.topics.clear();
    bus.transactions.clear();
    run(&mut svc, &mut bus, "master:bootstrap-cancel");
    assert_eq!(answers(&bus), vec![answer("ok", "")]);
    assert!(bus.topics.is_empty());
    assert!(bus.transactions.is_empty());
}

#[test]
fn master_errors_use_expected_code_and_prose() {
    let cases = [
        ("master:add:", "error:empty uid", "empty-uid"),
        ("master:add:ZZ", "error:invalid uid", "bad-uid"),
        (
            "master:add:04AA00000000",
            "error:already registered as a master",
            "already-registered",
        ),
        (
            "master:add:04CC00000000",
            "error:already registered as a master",
            "already-registered",
        ),
        ("master:remove:", "error:empty uid", "empty-uid"),
        ("master:remove:ZZ", "error:invalid uid", "bad-uid"),
        ("master:remove:04EE00000000", "error:not found", "not-found"),
    ];
    for (cmd, prose, code) in cases {
        let (mut svc, mut bus) = start_seeded("04AA00000000", "04CC00000000");
        run(&mut svc, &mut bus, cmd);
        assert_eq!(answers(&bus), vec![answer(prose, code)], "{cmd}");
        assert!(bus.transactions.is_empty(), "{cmd}: no snapshot");
        assert!(bus.topics.is_empty(), "{cmd}: no event");
    }
}

#[test]
fn master_add_and_set_master_cancel_bootstrap_before_snapshot() {
    let (mut svc, mut bus) = start_seeded("", "");
    assert_eq!(svc.mode(), Mode::Bootstrap);

    run(&mut svc, &mut bus, "master:add:04AA00000000");
    assert_eq!(svc.mode(), Mode::Idle);
    assert_eq!(
        topic_payloads(&bus),
        vec![
            "mode-exited:master-bootstrap:command",
            "master-added:04AA00000000:command"
        ]
    );
    assert_eq!(answers(&bus), vec![answer("ok", "")]);

    let (mut svc, mut bus) = start_seeded("", "");
    assert_eq!(svc.mode(), Mode::Bootstrap);
    run(&mut svc, &mut bus, "set-master:04BB00000000");
    assert_eq!(svc.mode(), Mode::Idle);
    assert_eq!(
        topic_payloads(&bus),
        vec![
            "mode-exited:master-bootstrap:command",
            "master-added:04BB00000000:command"
        ]
    );
}

#[test]
fn set_master_preserves_authorized_and_handles_none() {
    let (mut svc, mut bus) = start_seeded("04AA00000000", "04CC00000000");

    run(&mut svc, &mut bus, "set-master:04BB00000000");
    assert_eq!(answers(&bus), vec![answer("ok", "")]);
    assert_eq!(setting(&bus, KEY_MASTERS), "04BB00000000");
    assert_eq!(setting(&bus, KEY_AUTHORIZED), "04CC00000000");
    assert!(
        bus.topic("master-added:04BB00000000:command"),
        "{:?}",
        bus.topics
    );
    assert_eq!(
        bus.set_members(SET_MASTERS),
        vec!["04BB00000000".to_string()]
    );
    assert_eq!(
        bus.set_members(SET_AUTHORIZED),
        vec!["04CC00000000".to_string()]
    );

    bus.pushes.clear();
    bus.topics.clear();
    run(&mut svc, &mut bus, "set-master:NONE");
    assert_eq!(answers(&bus), vec![answer("ok", "")]);
    assert_eq!(setting(&bus, KEY_MASTERS), "NONE");
    assert!(bus.topic("masters-cleared"), "{:?}", bus.topics);
    assert!(bus.set_members(SET_MASTERS).is_empty());

    bus.pushes.clear();
    bus.topics.clear();
    bus.transactions.clear();
    run(&mut svc, &mut bus, "set-master:04CC00000000");
    assert_eq!(
        answers(&bus),
        vec![answer(
            "error:already registered as a master",
            "already-registered"
        )]
    );
    assert_eq!(
        setting(&bus, KEY_MASTERS),
        "NONE",
        "a rejected set writes nothing"
    );
    assert!(bus.topics.is_empty());
    assert!(bus.transactions.is_empty());

    bus.pushes.clear();
    run(&mut svc, &mut bus, "set-master:");
    assert_eq!(answers(&bus), vec![answer("error:empty uid", "empty-uid")]);
    bus.pushes.clear();
    run(&mut svc, &mut bus, "set-master:GG");
    assert_eq!(answers(&bus), vec![answer("error:invalid uid", "bad-uid")]);
}

#[test]
fn phone_list_and_remove_rules() {
    let key = phone_key(7);
    let der = test_der(&key);
    let fp = phone_fingerprint(&der);
    let mut svc = Service::with_phones(phones_with(&[key]));
    let mut bus = FakeBus::default();
    bus.seed("NONE", "");
    start_with(&mut bus, &mut svc);
    bus.pushes.clear();
    bus.state_writes.clear();
    bus.topics.clear();
    bus.transactions.clear();

    run(&mut svc, &mut bus, "phone:list");
    assert_eq!(
        answers(&bus),
        vec![answer("count:1", ""), answer(&format!("phone:{fp}"), "")]
    );

    // The only credential on the vehicle is the last one.
    bus.pushes.clear();
    run(&mut svc, &mut bus, &format!("phone:remove:{fp}"));
    assert_eq!(
        answers(&bus),
        vec![answer(
            "error:cannot remove last authorized card",
            "last-credential"
        )]
    );
    assert_eq!(svc.phones.list(), vec![fp.clone()]);
    assert!(bus.topics.is_empty());

    // Force removes it; the event and the snapshot carry the uppercase id.
    bus.pushes.clear();
    bus.topics.clear();
    run(
        &mut svc,
        &mut bus,
        &format!("phone:remove:{}:force", fp.to_lowercase()),
    );
    assert_eq!(answers(&bus), vec![answer("ok", "")]);
    assert!(svc.phones.list().is_empty());
    assert!(
        bus.topic(&format!("phone-removed:{fp}")),
        "{:?}",
        bus.topics
    );
    assert!(bus.set_members(SET_PHONES).is_empty());
    assert!(bus.wrote(StateKey::System, FIELD_AUTHORIZED_COUNT, &Val::Int(0)));

    bus.pushes.clear();
    run(&mut svc, &mut bus, &format!("phone:remove:{fp}"));
    assert_eq!(answers(&bus), vec![answer("error:not found", "not-found")]);

    // With an authorized card present the last phone may go without force.
    let key = phone_key(8);
    let fp8 = phone_fingerprint(&test_der(&key));
    let mut svc = Service::with_phones(phones_with(&[key]));
    let mut bus = FakeBus::default();
    bus.seed("NONE", "04CC00000000");
    start_with(&mut bus, &mut svc);
    bus.pushes.clear();
    run(&mut svc, &mut bus, &format!("phone:remove:{fp8}"));
    assert_eq!(answers(&bus), vec![answer("ok", "")]);
    assert!(svc.phones.list().is_empty());
}

#[test]
fn phone_removal_speaks_one_wire_name_and_answers_it() {
    let key = phone_key(9);
    let fp = phone_fingerprint(&test_der(&key));
    let mut svc = Service::with_phones(phones_with(&[key]));
    let mut bus = FakeBus::default();
    // An authorized card keeps the only phone removable without `:force`.
    bus.seed("NONE", "04CC00000000");
    start_with(&mut bus, &mut svc);
    bus.pushes.clear();
    bus.state_writes.clear();
    bus.topics.clear();
    bus.transactions.clear();

    // The old sender spelling has no handler: it must not look like success.
    run(&mut svc, &mut bus, &format!("phone-remove:{fp}"));
    assert_eq!(
        answers(&bus),
        vec![answer("error:unknown command", "unknown-command")]
    );
    assert!(bus.topics.is_empty());
    assert_eq!(svc.phones.list(), vec![fp.clone()]);

    // The one accepted spelling answers `ok`, publishes that it removed this
    // exact fingerprint, and drops it from the published set.
    bus.pushes.clear();
    run(&mut svc, &mut bus, &format!("phone:remove:{}", fp.to_lowercase()));
    assert_eq!(answers(&bus), vec![answer("ok", "")]);
    assert!(bus.topic(&format!("phone-removed:{fp}")), "{:?}", bus.topics);
    assert!(svc.phones.list().is_empty());
    assert!(bus.set_members(SET_PHONES).is_empty());
}

#[test]
fn phone_commands_report_unhealthy_store_as_save_failed() {
    let mut svc = Service::with_phones(unhealthy_phones());
    let mut bus = FakeBus::default();
    bus.seed("NONE", "04CC00000000");
    start_with(&mut bus, &mut svc);
    bus.pushes.clear();
    bus.transactions.clear();

    run(&mut svc, &mut bus, "phone:list");
    assert_eq!(
        answers(&bus),
        vec![answer("error:save failed", "save-failed")]
    );

    bus.pushes.clear();
    run(
        &mut svc,
        &mut bus,
        "phone:remove:00112233445566778899AABBCCDDEEFF",
    );
    assert_eq!(
        answers(&bus),
        vec![answer("error:save failed", "save-failed")]
    );
    assert!(bus.transactions.is_empty());
    assert!(bus.topics.is_empty());
}

#[test]
fn learn_start_cancels_bootstrap_and_rejects_active_modes() {
    let (mut svc, mut bus) = start_seeded("", "");
    assert_eq!(svc.mode(), Mode::Bootstrap);

    run(&mut svc, &mut bus, "learn:start");
    assert_eq!(svc.mode(), Mode::Learn);
    assert_eq!(
        topic_payloads(&bus),
        vec![
            "mode-exited:master-bootstrap:command",
            "mode-entered:learn:command"
        ]
    );
    assert_eq!(answers(&bus), vec![answer("ok", "")]);

    bus.pushes.clear();
    run(&mut svc, &mut bus, "learn:start");
    assert_eq!(
        answers(&bus),
        vec![answer("error:already in learn mode", "wrong-mode:learn")]
    );
    assert_eq!(svc.mode(), Mode::Learn);

    run(&mut svc, &mut bus, "learn:stop");
    run(&mut svc, &mut bus, "learn:master:start");
    assert_eq!(svc.mode(), Mode::MasterTeachIn);
    bus.pushes.clear();
    run(&mut svc, &mut bus, "learn:start");
    assert_eq!(
        answers(&bus),
        vec![answer(
            "error:in master teach-in",
            "wrong-mode:master-teach-in"
        )]
    );
    assert_eq!(svc.mode(), Mode::MasterTeachIn);
}

#[test]
fn reset_clears_cards_phones_and_announces() {
    let key = phone_key(7);
    let fp = phone_fingerprint(&test_der(&key));
    let mut svc = Service::with_phones(phones_with(&[key]));
    let mut bus = FakeBus::default();
    bus.seed("04AA00000000", "04CC00000000");
    start_with(&mut bus, &mut svc);
    bus.pushes.clear();
    bus.state_writes.clear();
    bus.topics.clear();
    bus.transactions.clear();

    run(&mut svc, &mut bus, "reset");

    assert_eq!(answers(&bus), vec![answer("ok", "")]);
    assert_eq!(setting(&bus, KEY_MASTERS), "");
    assert_eq!(setting(&bus, KEY_AUTHORIZED), "");
    assert!(svc.phones.list().is_empty(), "phones cleared: {fp}");
    for set in [SET_MASTERS, SET_AUTHORIZED, SET_PHONES] {
        assert!(bus.set_members(set).is_empty(), "{set}");
    }
    assert!(bus.wrote(StateKey::System, FIELD_LEARN_STATE, &Val::Text("idle".into())));
    assert!(bus.wrote(StateKey::System, FIELD_MASTER_COUNT, &Val::Int(0)));
    assert!(bus.wrote(StateKey::System, FIELD_AUTHORIZED_COUNT, &Val::Int(0)));
    assert_eq!(topic_payloads(&bus), vec!["reset"]);
    assert_eq!(svc.mode(), Mode::Idle);
}

#[test]
fn reset_in_learn_discards_pending_cards_and_announces_exit() {
    let (mut svc, mut bus) = start_seeded("NONE", "04CC00000000");
    let mut nfc = FakeNfc {
        up: true,
        uid: None,
        opens: 0,
        ..FakeNfc::default()
    };
    let mut led = FakeLed::default();
    bus.queued.push_back(b"learn:start".to_vec());
    svc.advance_to(10, &mut bus, &mut nfc, &mut led);
    nfc.uid = Some(vec![0x04, 0xEE, 0x00, 0x00, 0x00, 0x00]);
    svc.advance_to(20, &mut bus, &mut nfc, &mut led);
    assert_eq!(svc.learned, vec!["04EE00000000".to_string()]);

    bus.pushes.clear();
    bus.state_writes.clear();
    bus.topics.clear();
    bus.transactions.clear();
    bus.queued.push_back(b"reset".to_vec());
    svc.advance_to(30, &mut bus, &mut nfc, &mut led);

    assert_eq!(svc.mode(), Mode::Idle);
    assert!(svc.learned.is_empty(), "pending cards discarded");
    assert_eq!(
        topic_payloads(&bus),
        vec!["mode-exited:learn:command", "reset"]
    );
    assert_eq!(
        setting(&bus, KEY_AUTHORIZED),
        "",
        "pending card never committed"
    );
    assert_eq!(answers(&bus), vec![answer("ok", "")]);
}

#[test]
fn reset_in_teach_in_exits_master_mode() {
    let (mut svc, mut bus) = start_seeded("NONE", "04CC00000000");
    run(&mut svc, &mut bus, "learn:master:start");
    assert_eq!(svc.mode(), Mode::MasterTeachIn);
    bus.pushes.clear();
    bus.topics.clear();
    bus.transactions.clear();

    run(&mut svc, &mut bus, "reset");
    assert_eq!(svc.mode(), Mode::Idle);
    assert_eq!(topic_payloads(&bus), vec!["mode-exited:master", "reset"]);
    assert_eq!(answers(&bus), vec![answer("ok", "")]);
}

#[test]
fn reset_phone_failure_stops_before_card_reset() {
    let mut svc = Service::with_phones(unhealthy_phones());
    let mut bus = FakeBus::default();
    bus.seed("04AA00000000", "04CC00000000");
    start_with(&mut bus, &mut svc);
    bus.pushes.clear();
    bus.state_writes.clear();
    bus.topics.clear();
    bus.transactions.clear();

    run(&mut svc, &mut bus, "reset");

    assert_eq!(
        answers(&bus),
        vec![answer("error:save failed", "save-failed")]
    );
    assert_eq!(setting(&bus, KEY_MASTERS), "04AA00000000");
    assert_eq!(setting(&bus, KEY_AUTHORIZED), "04CC00000000");
    assert!(bus.transactions.is_empty());
    assert!(
        bus.topics.is_empty(),
        "no reset event on failure: {:?}",
        bus.topics
    );
}

#[test]
fn unknown_command_answers_expected_prose() {
    let (mut svc, mut bus) = start_seeded("NONE", "04CC00000000");
    run(&mut svc, &mut bus, "master:nonsense");
    assert_eq!(
        answers(&bus),
        vec![answer("error:unknown command", "unknown-command")]
    );
}

#[test]
fn command_results_clear_the_previous_error_code() {
    let (mut svc, mut bus) = start_seeded("NONE", "");
    run(&mut svc, &mut bus, "bogus");
    assert_eq!(
        answers(&bus),
        vec![answer("error:unknown command", "unknown-command")]
    );

    bus.pushes.clear();
    run(&mut svc, &mut bus, "count");
    assert_eq!(answers(&bus), vec![answer("count:0", "")]);
    assert_eq!(
        bus.pushes.last().map(|(k, v)| (k.as_str(), v.as_str())),
        Some(("command-error", ""))
    );
}

#[test]
fn learn_stop_outside_learn_is_wrong_mode() {
    let (mut svc, mut bus) = start_seeded("NONE", "04CC00000000");
    run(&mut svc, &mut bus, "learn:stop");
    assert_eq!(
        answers(&bus),
        vec![answer("error:not in learn mode", "wrong-mode:idle")]
    );
    assert_eq!(svc.mode(), Mode::Idle);
}

#[test]
fn master_writes_report_save_failed_and_skip_snapshot_and_event() {
    let cases = [
        ("master:add:04BB00000000", "04AA00000000"),
        ("master:remove:04AA00000000", "04AA00000000"),
        ("master:clear", "04AA00000000"),
        ("set-master:04BB00000000", "04AA00000000"),
    ];
    for (cmd, masters) in cases {
        let (mut svc, mut bus) = start_seeded(masters, "04CC00000000");
        bus.fail_settings_push = true;
        run(&mut svc, &mut bus, cmd);
        assert_eq!(
            answers(&bus),
            vec![answer("error:save failed", "save-failed")],
            "{cmd}"
        );
        assert!(bus.transactions.is_empty(), "{cmd}: no success snapshot");
        assert!(bus.topics.is_empty(), "{cmd}: no event");
    }
}

#[test]
fn reset_persist_failure_answers_save_failed() {
    let (mut svc, mut bus) = start_seeded("04AA00000000", "04CC00000000");
    bus.fail_settings_push = true;
    run(&mut svc, &mut bus, "reset");
    assert_eq!(
        answers(&bus),
        vec![answer("error:save failed", "save-failed")]
    );
    assert!(bus.transactions.is_empty());
    assert!(bus.topics.is_empty(), "no reset event: {:?}", bus.topics);
}

/// A failed broker persistence ACK cannot revoke the cached credential.
#[test]
fn phone_remove_save_failure_answers_save_failed() {
    let key = phone_key(9);
    let fp = phone_fingerprint(&test_der(&key));
    let mut svc = Service::with_phones(phones_with(&[key]));
    let mut bus = FakeBus::default();
    bus.seed("NONE", "04CC00000000");
    start_with(&mut bus, &mut svc);
    bus.fail_settings_push = true;
    bus.pushes.clear();
    run(&mut svc, &mut bus, &format!("phone:remove:{fp}"));
    assert_eq!(
        answers(&bus),
        vec![answer("error:save failed", "save-failed")]
    );
    assert_eq!(svc.phones.list(), vec![fp], "the credential is retained");
}

#[test]
fn phone_enrollment_survives_service_restart_through_broker() {
    let key = phone_key(9);
    let der = test_der(&key);
    let mut bus = FakeBus::default();
    bus.seed("NONE", "04CC00000000");
    let mut svc = Service::new();
    start_with(&mut bus, &mut svc);
    svc.update_phones(&mut bus, |phones| phones.add(&der))
        .unwrap();
    let mut restarted = Service::new();
    start_with(&mut bus, &mut restarted);
    assert!(restarted.phones.has(&der));
    restarted
        .update_phones(&mut bus, PhoneStore::clear)
        .unwrap();
    let mut cleared = Service::new();
    start_with(&mut bus, &mut cleared);
    assert!(cleared.phones.list().is_empty());
}

#[test]
fn failed_phone_enrollment_does_not_grant_access() {
    let key = phone_key(9);
    let der = test_der(&key);
    let mut bus = FakeBus::default();
    bus.seed("NONE", "04CC00000000");
    let mut svc = Service::new();
    start_with(&mut bus, &mut svc);
    bus.fail_settings_push = true;
    assert!(svc
        .update_phones(&mut bus, |phones| phones.add(&der))
        .is_err());
    assert!(!svc.phones.has(&der));
    assert!(svc.phones.list().is_empty());
}

#[test]
fn unhealthy_settings_disables_cached_credentials_until_reloaded() {
    let key = phone_key(9);
    let der = test_der(&key);
    let phones = phones_with(&[key]);
    let mut bus = FakeBus::default();
    bus.seed("NONE", "04CC00000000");
    bus.settings.push((KEY_PHONES.into(), phones.raw()));
    let mut svc = Service::new();
    start_with(&mut bus, &mut svc);
    assert!(svc.phones.has(&der));
    assert!(svc.store.can_unlock("04CC00000000"));
    bus.system
        .push(("settings-store-health".into(), "corrupt".into()));
    svc.sync_settings(&mut bus);
    assert!(svc.phones.health().is_err());
    assert!(!svc.phones.has(&der));
    assert!(!svc.store.can_unlock("04CC00000000"));
    assert!(!svc.should_bootstrap(&mut bus));
    svc.store.add_authorized("04DD00000000").unwrap();
    assert!(svc.persist(&mut bus).is_err());
    assert!(!svc.store.can_unlock("04DD00000000"));
    bus.system.retain(|(key, _)| key != "settings-store-health");
    svc.sync_settings(&mut bus);
    assert!(svc.phones.has(&der));
    assert!(svc.store.can_unlock("04CC00000000"));
}

#[test]
fn corrupt_broker_phone_setting_blocks_bootstrap() {
    let mut bus = FakeBus::default();
    bus.seed("", "");
    bus.settings.push((KEY_PHONES.into(), "bad-key".into()));
    let mut svc = Service::new();
    start_with(&mut bus, &mut svc);
    assert_eq!(svc.mode(), Mode::Idle);
    assert!(svc.phones.health().is_err());
}

#[test]
fn is_random_uid_matches_iso14443_3_four_byte_0x08_prefix() {
    use crate::uid::is_random_uid;
    for (uid, want) in [
        ("08A1B2C3", true),
        ("08a1b2c3", true),
        ("08000000", true),
        ("AABBCCDD", false),
        ("11223344", false),
        ("", false),
        ("08A1B2C3D4E5F6", false), // 7-byte UIDs have no random-ID marker
        ("18A1B2C3", false),
    ] {
        assert_eq!(is_random_uid(uid), want, "uid={uid}");
    }
}

#[test]
fn learn_discards_random_uid_until_repeated_and_mode_change_clears_pending() {
    let mut bus = FakeBus::default();
    bus.seed("AABBCCDD", "");
    let mut svc = Service::new();
    let mut led = FakeLed::default();
    start_with(&mut bus, &mut svc);
    svc.enter_learn(&mut bus, &mut led, Trigger::Command);

    // First random UID is discarded with warning event.
    svc.learn_uid("08A1B2C3", &mut bus, &mut led);
    assert!(bus.topic("card-random-id:08A1B2C3"));
    assert!(svc.learned.is_empty());

    // Changing random UID (phone behaviour) is discarded again.
    svc.learn_uid("08D4E5F6", &mut bus, &mut led);
    assert!(bus.topic("card-random-id:08D4E5F6"));
    assert!(svc.learned.is_empty());

    // Repeating the same random UID accepts it (static non-standard card).
    svc.learn_uid("08D4E5F6", &mut bus, &mut led);
    assert!(bus.topic("card-learned:08D4E5F6"));
    assert_eq!(svc.learned, vec!["08D4E5F6"]);

    // Normal card is unaffected.
    svc.learn_uid("11223344", &mut bus, &mut led);
    assert!(bus.topic("card-learned:11223344"));

    // Pending random UID must not survive entering another enrollment mode.
    svc.learn_uid("08112233", &mut bus, &mut led);
    assert_eq!(svc.random_uid_pending.as_deref(), Some("08112233"));
    svc.enter_master_teach_in(&mut bus, &mut led);
    assert!(svc.random_uid_pending.is_none());
}

#[test]
fn master_bootstrap_and_teach_in_discard_random_uid_until_repeated() {
    // Bootstrap: first tap rejected, mode stays armed; repeat tap enrolls.
    let mut bus = FakeBus::default();
    bus.seed("", "");
    let mut svc = Service::new();
    let mut led = FakeLed::default();
    start_with(&mut bus, &mut svc);
    assert_eq!(svc.mode(), Mode::Bootstrap);

    svc.bootstrap_master("08A1B2C3", &mut bus, &mut led);
    assert_eq!(svc.mode(), Mode::Bootstrap);
    assert!(!svc.store.has_master_on_file());
    assert!(bus.topic("card-random-id:08A1B2C3"));

    svc.bootstrap_master("08A1B2C3", &mut bus, &mut led);
    assert_eq!(svc.mode(), Mode::Idle);
    assert!(svc.store.is_master("08A1B2C3"));

    // Teach-in: first tap rejected, mode stays armed; repeat tap enrolls.
    svc.enter_master_teach_in(&mut bus, &mut led);
    svc.teach_in_master("08E5F607", &mut bus, &mut led);
    assert_eq!(svc.mode(), Mode::MasterTeachIn);
    assert!(!svc.store.is_master("08E5F607"));
    assert!(bus.topic("card-random-id:08E5F607"));

    svc.teach_in_master("08E5F607", &mut bus, &mut led);
    assert_eq!(svc.mode(), Mode::Idle);
    assert!(svc.store.is_master("08E5F607"));
}
