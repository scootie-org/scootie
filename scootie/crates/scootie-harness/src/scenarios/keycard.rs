//! KC-01…KC-17 — the keycard service.
//!
//! The unit under test is `scootie_keycard::Service`, driven in-process against
//! the real `scootie-broker` process (with its own bus client), the harness
//! `Devices` facade standing in for the PN7150 reader and LP5562/PWM LEDs, and
//! the harness virtual clock standing in for time — so the 10 s authentication
//! TTL, the 500 ms flashes and the reader recovery are exercised without a
//! single wall-clock sleep. Nothing about the system under test is mocked: the
//! keycard service is its own code, the bus is a real process, and every LED
//! action it claims is read back out of the device record.
//!
//! Credentials are stored as broker settings: the scenarios seed them through
//! the `[keycard]` section and assert that add/remove writes back to settings.
//!
//! The physical half — the PN7150 NCI/i²c framing, the LP5562 registers, the real
//! board — is the H3 row set in `HARDWARE-CHECKLIST.md`, deferred.

use std::path::Path;

use p256::ecdsa::signature::hazmat::PrehashSigner;
use p256::ecdsa::{Signature, SigningKey};
use p256::pkcs8::EncodePublicKey;
use scootie_bus::broker::Val;
use scootie_bus::client::{Client, Notification};
use scootie_bus::state_keys_capnp::StateKey;
use scootie_keycard::device::{LedDevice, NfcDevice, NfcError, NfcTag, Rgb, TagProtocol};
use scootie_keycard::{phone_fingerprint, Mode, PhoneStore, Service};
use scootie_vehicle::device::{HwError, VehicleHardware};
use scootie_vehicle::{Service as VehicleService, ServiceConfig};
use sha2::{Digest, Sha256};

use crate::check;
use crate::clock::Clock;
use crate::devices::Devices;
use crate::scenario::{Ctx, Fail, Hw, Layer, Scenario};
use crate::trace::TraceEvent;

/// The `scooter:keycard` command queue.
const QUEUE: &str = "scooter:keycard";

const S_AUTHORIZED: &str = "keycard.authorized";
const S_MASTERS: &str = "keycard.masters";
/// The `keycard:events` retained topic.
const EVENTS_TOPIC: &str = "keycard:events";
const SET_AUTHORIZED: &str = "keycard:authorized";
const SET_MASTERS: &str = "keycard:masters";
const SET_PHONES: &str = "keycard:phones";
const FIELD_MASTER_COUNT: &str = "keycard-master-count";
const FIELD_AUTHORIZED_COUNT: &str = "keycard-authorized-count";
const FIELD_LAST_USED: &str = "keycard-last-used-uid";
const FIELD_LEARN_STATE: &str = "keycard-learn-state";

/// The phone AID select APDU (length byte is 08).
const PHONE_SELECT: [u8; 14] = [
    0x00, 0xA4, 0x04, 0x00, 0x08, 0xF0, 0x4C, 0x53, 0x43, 0x4F, 0x4F, 0x54, 0x01, 0x00,
];
const PHONE_SELECT_HEX: &str = "00a4040008f04c53434f4f540100";
const PHONE_CHALLENGE_HEADER: [u8; 5] = [0x80, 0x10, 0x00, 0x00, 0x20];
const PHONE_DOMAIN: &[u8] = b"scootie-phone-unlock-v1\0";

// ------------------------------------------------------------------ scripted hw

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap_or(0))
        .collect()
}

/// The scripted PN7150: what the scenario injected on `nfc:present`/`nfc:uid` is
/// what the reader reports, and every open/close is recorded.
struct ScriptedNfc<'a> {
    dev: &'a Devices,
    /// When set, the stub answers the select with `90 00` and signs the
    /// challenge APDU as the phone application would. `None` leaves APDU
    /// responses to `nfc:apdu-response:<hex>` injection (or an exchange error).
    signer: Option<SigningKey>,
    /// Sign a different digest while keeping the framing valid: a phone that
    /// answers but does not hold the private key.
    bad_signature: bool,
}

impl<'a> ScriptedNfc<'a> {
    fn new(dev: &'a Devices) -> ScriptedNfc<'a> {
        ScriptedNfc {
            dev,
            signer: None,
            bad_signature: false,
        }
    }
}

impl NfcDevice for ScriptedNfc<'_> {
    fn initialize(&mut self) -> Result<(), NfcError> {
        self.dev.record("nfc:init", "");
        Ok(())
    }
    fn poll(&mut self) -> Result<Option<NfcTag>, NfcError> {
        if self.dev.input("nfc:present").as_deref() == Some("1") {
            let uid = self.dev.input("nfc:uid").unwrap_or_default();
            // `nfc:protocol` is `t2t` (default) or `isodep`; any other value is
            // an NCI RF protocol number in hex.
            let protocol = match self.dev.input("nfc:protocol").as_deref() {
                None | Some("t2t") => TagProtocol::T2t,
                Some("isodep") => TagProtocol::IsoDep,
                Some(other) => {
                    TagProtocol::Other(u8::from_str_radix(other, 16).unwrap_or_default())
                }
            };
            Ok(Some(NfcTag {
                uid: unhex(&uid),
                protocol,
            }))
        } else {
            Ok(None)
        }
    }
    fn exchange_apdu(&mut self, apdu: &[u8]) -> Result<Vec<u8>, NfcError> {
        let hex: String = apdu.iter().map(|b| format!("{b:02x}")).collect();
        self.dev.record(&format!("nfc:apdu:{hex}"), "");

        if apdu == PHONE_SELECT && self.signer.is_some() {
            return Ok(vec![0x90, 0x00]);
        }
        if apdu.len() == PHONE_CHALLENGE_HEADER.len() + 32
            && apdu.starts_with(&PHONE_CHALLENGE_HEADER)
        {
            if let Some(key) = &self.signer {
                let challenge = &apdu[PHONE_CHALLENGE_HEADER.len()..];
                let mut hasher = Sha256::new();
                hasher.update(PHONE_DOMAIN);
                hasher.update(challenge);
                let mut digest = hasher.finalize();
                if self.bad_signature {
                    digest[0] ^= 0xff;
                }
                let signature: Signature = key
                    .sign_prehash(&digest)
                    .expect("scripted phone signs the challenge");
                let spki = key
                    .verifying_key()
                    .to_public_key_der()
                    .expect("P-256 public key DER");
                let mut response = Vec::with_capacity(1 + 91 + 72 + 2);
                response.push(0x01);
                response.extend_from_slice(spki.as_bytes());
                response.extend_from_slice(signature.to_der().as_bytes());
                response.extend_from_slice(&[0x90, 0x00]);
                return Ok(response);
            }
        }

        let response = self
            .dev
            .input(&format!("nfc:apdu-response:{hex}"))
            .unwrap_or_default();
        if response.is_empty() {
            return Err(NfcError::Hal);
        }
        Ok(unhex(&response))
    }
}

/// The scripted LP5562 card-feedback LED plus the PWM learn-mode indicators.
struct ScriptedLed<'a> {
    dev: &'a Devices,
}

impl<'a> ScriptedLed<'a> {
    fn new(dev: &'a Devices) -> ScriptedLed<'a> {
        ScriptedLed { dev }
    }
}

impl LedDevice for ScriptedLed<'_> {
    fn set_rgb(&mut self, color: Rgb) {
        self.dev.record("led:rgb", color.as_str());
    }
    fn start_blink(&mut self, interval_ms: u64) {
        self.dev
            .record("led:rgb:blink", &format!("start:{interval_ms}"));
    }
    fn stop_blink(&mut self) {
        self.dev.record("led:rgb:blink", "stop");
    }
    fn pattern(&mut self, led: u8, mode: u8) {
        self.dev.record(&format!("led:{led}"), &mode.to_string());
    }
}

/// The vehicle service's GPIO/link backend over the harness `Devices` stub
/// (KC-18 drives both services against the same broker).
struct ScriptedHw<'a> {
    dev: &'a Devices,
}

impl VehicleHardware for ScriptedHw<'_> {
    fn read_input(&mut self, line: &str) -> Result<bool, HwError> {
        Ok(self.dev.input(&format!("in:{line}")).as_deref() == Some("1"))
    }
    fn write_output(&mut self, line: &str, value: bool) -> Result<(), HwError> {
        self.dev
            .record(&format!("out:{line}"), if value { "1" } else { "0" });
        Ok(())
    }
    fn play_cue(&mut self, cue: u8) -> Result<(), HwError> {
        self.dev.record("cue", &cue.to_string());
        Ok(())
    }
    fn set_usb0(&mut self, enabled: bool) -> Result<(), HwError> {
        self.dev.record("usb0", if enabled { "1" } else { "0" });
        Ok(())
    }
}

// -------------------------------------------------------------------- the rig

/// The service under test on its own bus connection, plus the scenario's driver
/// connection.
struct Rig<'a> {
    dev: &'a Devices,
    clock: Clock,
    driver: &'a mut Client,
    bus: Client,
    svc: Service,
    nfc: ScriptedNfc<'a>,
    led: ScriptedLed<'a>,
}

impl<'a> Rig<'a> {
    fn new(
        dev: &'a Devices,
        clock: &Clock,
        socket: &Path,
        driver: &'a mut Client,
    ) -> Result<Rig<'a>, Fail> {
        let bus =
            Client::connect(socket).map_err(|e| Fail::new(format!("service bus connect: {e}")))?;
        Ok(Rig {
            dev,
            clock: clock.clone(),
            driver,
            bus,
            svc: Service::new(),
            nfc: ScriptedNfc::new(dev),
            led: ScriptedLed::new(dev),
        })
    }

    /// Inject the phone credential store before `start` (fixtures and the
    /// seeded / unhealthy cases).
    fn use_phones(&mut self, phones: PhoneStore) {
        self.svc = Service::with_phones(phones);
    }

    /// What the scripted phone application holds; `None` makes the tag answer
    /// no APDU at all (an exchange error).
    fn set_signer(&mut self, key: Option<SigningKey>) {
        self.nfc.signer = key;
    }

    fn start(&mut self) {
        self.svc.start(&mut self.bus, &mut self.nfc, &mut self.led);
    }

    fn step(&mut self, ms: u64) {
        self.clock.advance(ms);
        let now = self.clock.now_ms();
        self.svc
            .advance_to(now, &mut self.bus, &mut self.nfc, &mut self.led);
    }

    /// A tap: the card is present for `ms`, then leaves the field, so a second
    /// tap of the same card is a fresh arrival.
    fn tap(&mut self, uid: &str, ms: u64) {
        self.dev.inject("nfc:present", "1");
        self.dev.inject("nfc:uid", uid);
        self.step(ms);
        self.dev.inject("nfc:present", "0");
        self.step(1);
    }

    /// A plain NFC card: T2T, so the phone application is never consulted.
    fn tap_card(&mut self, uid: &str, ms: u64) {
        self.dev.inject("nfc:protocol", "t2t");
        self.tap(uid, ms);
    }

    /// An ISO-DEP tag whose scripted application answers the select and signs
    /// the challenge with the installed signer.
    fn tap_phone(&mut self, uid: &str, ms: u64) {
        self.dev.inject("nfc:protocol", "isodep");
        self.tap(uid, ms);
    }

    /// A phone that answers the select and the challenge with a well-formed
    /// but wrong signature (the signer does not hold the enrolled key).
    fn tap_phone_bad_signature(&mut self, uid: &str, ms: u64) {
        self.nfc.bad_signature = true;
        self.tap_phone(uid, ms);
        self.nfc.bad_signature = false;
    }

    /// An ISO-DEP tag that answers the select with `6A 82`: not a phone app,
    /// so it takes the ordinary card path.
    fn tap_phone_no_app(&mut self, uid: &str, ms: u64) {
        let key = format!("nfc:apdu-response:{PHONE_SELECT_HEX}");
        self.dev.inject(&key, "6a82");
        self.tap_phone(uid, ms);
        self.dev.inject(&key, "");
    }

    /// An ISO-DEP tag whose select cannot be exchanged at all: only an armed
    /// enrollment mode may fall back to UID enrolment.
    fn tap_phone_unreachable(&mut self, uid: &str, ms: u64) {
        self.nfc.signer = None;
        self.tap_phone(uid, ms);
    }

    /// The current members of a dashboard set.
    fn set_members(&mut self, set: &str) -> Result<Vec<String>, Fail> {
        self.driver
            .set_all(set)
            .map_err(|e| Fail::new(format!("set_all {set}: {e}")))
    }

    /// One field of the shared `system` hash.
    fn system_field(&mut self, field: &str) -> Result<Option<String>, Fail> {
        let h = self
            .driver
            .state_get(StateKey::System)
            .map_err(|e| Fail::new(format!("state_get system: {e}")))?;
        Ok(h.get(field).map(|v| v.to_string()))
    }

    fn command(&mut self, cmd: &str) {
        self.driver
            .queue_send(QUEUE, cmd.as_bytes())
            .unwrap_or_else(|e| panic!("queue_send {cmd}: {e}"));
        self.step(1);
    }

    fn setting(&mut self, key: &str) -> Result<Option<String>, Fail> {
        let h = self
            .driver
            .state_get(StateKey::Settings)
            .map_err(|e| Fail::new(format!("state_get settings: {e}")))?;
        Ok(h.get(key).map(|v| v.to_string()))
    }

    fn hash(&mut self, field: &str) -> Result<Option<String>, Fail> {
        let h = self
            .driver
            .state_get(StateKey::Keycard)
            .map_err(|e| Fail::new(format!("state_get keycard: {e}")))?;
        Ok(h.get(field).map(|v| v.to_string()))
    }

    /// Subscribe the scenario connection to the retained event stream starting
    /// at `from_seq` (0 = the first entry the broker still holds).
    fn subscribe_events(&mut self, from_seq: u64) -> Result<(), Fail> {
        self.driver
            .topic_subscribe(EVENTS_TOPIC, from_seq)
            .map_err(|e| Fail::new(format!("topic_subscribe {EVENTS_TOPIC}: {e}")))
    }

    /// Collect exactly `expected` replayed `keycard:events` payloads. The broker
    /// sends the replay as part of the subscribe, so the client has already
    /// buffered every entry — this never waits on the clock.
    fn collect_events(&mut self, expected: usize) -> Result<Vec<String>, Fail> {
        let mut events = Vec::with_capacity(expected);
        while events.len() < expected {
            match self.driver.next_notification() {
                Ok(Notification::TopicEntry { topic, payload, .. }) if topic == EVENTS_TOPIC => {
                    events.push(String::from_utf8_lossy(&payload).into_owned());
                }
                Ok(_) => continue,
                Err(e) => return Err(Fail::new(format!("collect {EVENTS_TOPIC}: {e}"))),
            }
        }
        Ok(events)
    }
}

/// Split the `Ctx` into the rig (service side + driver) and the scenario's
/// step/trace log. The borrows are disjoint fields of `Ctx`.
fn rig<'a>(ctx: &'a mut Ctx) -> Result<(Rig<'a>, &'a mut Vec<String>, &'a mut crate::Trace), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    let dev: &Devices = devices;
    let r = Rig::new(dev, &clock, &socket, client)?;
    Ok((r, steps, trace))
}

fn line_actions(dev: &Devices, line: &str) -> Vec<String> {
    dev.recorded()
        .into_iter()
        .filter(|a| a.line == line)
        .map(|a| a.value)
        .collect()
}

/// Every APDU the scripted reader was asked to exchange, in order.
fn apdus(dev: &Devices) -> Vec<String> {
    dev.recorded()
        .into_iter()
        .filter_map(|a| a.line.strip_prefix("nfc:apdu:").map(str::to_string))
        .collect()
}

fn phone_key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32].into()).expect("seed is a valid P-256 scalar")
}

fn phone_der(key: &SigningKey) -> Vec<u8> {
    key.verifying_key()
        .to_public_key_der()
        .expect("P-256 public key DER")
        .as_bytes()
        .to_vec()
}

fn phone_id(key: &SigningKey) -> String {
    phone_fingerprint(&phone_der(key))
}

/// A healthy store holding `keys` (in-memory unless the scenario uses a file).
fn store_with(keys: &[&SigningKey]) -> PhoneStore {
    let mut store = PhoneStore::in_memory();
    for key in keys {
        store.add(&phone_der(key)).expect("valid phone key");
    }
    store
}

/// Collect exactly `expected` updates of one state `field` from a dedicated
/// observer connection. The subscription is installed before the action, so
/// the broker replays nothing and the entries arrive without a sleep.
fn collect_field(client: &mut Client, field: &str, expected: usize) -> Result<Vec<String>, Fail> {
    let mut values = Vec::with_capacity(expected);
    while values.len() < expected {
        match client.next_notification() {
            Ok(Notification::StateDelta { changed, .. }) => {
                for (name, value) in changed {
                    if name == field {
                        values.push(value.to_string());
                    }
                }
            }
            Ok(_) => continue,
            Err(e) => return Err(Fail::new(format!("collect state {field}: {e}"))),
        }
    }
    Ok(values)
}

/// `sub` appears in `seq` in order (a subsequence).
fn subseq(seq: &[String], sub: &[&str]) -> bool {
    let mut it = seq.iter();
    sub.iter().all(|want| it.any(|got| got == want))
}

fn toml(masters: &str, authorized: &str) -> String {
    format!("[keycard]\nmasters = \"{masters}\"\nauthorized = \"{authorized}\"\n")
}

/// KC-01 — authorized card tap → the transient authentication hash, amber→green.
fn kc_01(ctx: &mut Ctx) -> Result<(), Fail> {
    let (mut rig, steps, trace) = rig(ctx)?;
    steps.push("tap the authorized card".into());
    rig.start();
    rig.tap("04A1B2C3D4E5", 10);

    check!(
        rig.hash("authentication")?.as_deref() == Some("passed"),
        "keycard:authentication={:?}, want passed",
        rig.hash("authentication")?
    );
    check!(
        rig.hash("type")?.as_deref() == Some("scooter"),
        "keycard:type={:?}, want scooter",
        rig.hash("type")?
    );
    check!(
        rig.hash("uid")?.as_deref() == Some("04A1B2C3D4E5"),
        "keycard:uid={:?}, want 04A1B2C3D4E5",
        rig.hash("uid")?
    );
    let rgb = line_actions(rig.dev, "led:rgb");
    check!(
        subseq(&rgb, &["amber", "green"]),
        "LED amber→green, got {rgb:?}"
    );

    trace.push(TraceEvent::StateSet {
        key: "keycard".into(),
        field: "authentication".into(),
        value: "passed".into(),
    });
    Ok(())
}

/// KC-02 — master card tap → learn mode (PWM LEDs 3+7 on).
fn kc_02(ctx: &mut Ctx) -> Result<(), Fail> {
    let (mut rig, steps, _trace) = rig(ctx)?;
    steps.push("tap the master card".into());
    rig.start();
    rig.tap("04AA00000000", 10);

    check!(
        rig.svc.mode() == Mode::Learn,
        "mode={:?}, want Learn",
        rig.svc.mode()
    );
    let l3 = line_actions(rig.dev, "led:3");
    let l7 = line_actions(rig.dev, "led:7");
    check!(
        l3.last().map(String::as_str) == Some("2") && l7.last().map(String::as_str) == Some("2"),
        "learn mode must turn PWM LEDs 3 and 7 on (mode 2); led:3={l3:?} led:7={l7:?}"
    );
    Ok(())
}

/// KC-03 — unknown card tap → amber→red, no authentication published.
fn kc_03(ctx: &mut Ctx) -> Result<(), Fail> {
    let (mut rig, steps, trace) = rig(ctx)?;
    steps.push("tap an unknown card".into());
    rig.start();
    rig.tap("04FFFFFFFF01", 10);

    let rgb = line_actions(rig.dev, "led:rgb");
    check!(
        subseq(&rgb, &["amber", "red"]),
        "LED amber→red, got {rgb:?}"
    );
    check!(
        rig.hash("authentication")?.as_deref() != Some("passed"),
        "an unknown card must publish no auth, got {:?}",
        rig.hash("authentication")?
    );
    trace.push(TraceEvent::StateSet {
        key: "keycard".into(),
        field: "authentication".into(),
        value: String::new(),
    });
    Ok(())
}

/// KC-04 — first boot, no master: the next card becomes master and RGB blinks
/// 500 ms until then. Bootstrap only sets the master; it never touches the
/// authorized list (which is empty in this precondition).
fn kc_04(ctx: &mut Ctx) -> Result<(), Fail> {
    let (mut rig, steps, trace) = rig(ctx)?;
    steps.push("first boot: no master on file, RGB blinks for a card".into());
    rig.start();
    rig.step(100);
    let blink = line_actions(rig.dev, "led:rgb:blink");
    check!(
        blink.first().map(String::as_str) == Some("start:500"),
        "bootstrap must blink the RGB LED at 500 ms; blink={blink:?}"
    );
    check!(
        rig.svc.mode() == Mode::Bootstrap,
        "mode={:?}, want Bootstrap",
        rig.svc.mode()
    );

    steps.push("the first card presented becomes master".into());
    rig.tap("04AA11111111", 10);
    check!(
        rig.setting(S_MASTERS)?.as_deref() == Some("04AA11111111"),
        "master not learned; {S_MASTERS}={:?}",
        rig.setting(S_MASTERS)?
    );
    check!(
        rig.setting(S_AUTHORIZED)?.as_deref() == Some(""),
        "bootstrap must leave the (empty) authorized list alone; {S_AUTHORIZED}={:?}",
        rig.setting(S_AUTHORIZED)?
    );
    check!(
        rig.svc.mode() == Mode::Idle,
        "mode={:?}, want Idle",
        rig.svc.mode()
    );
    check!(
        line_actions(rig.dev, "led:rgb:blink")
            .last()
            .map(String::as_str)
            == Some("stop"),
        "the bootstrap blink must stop once the master is learned"
    );

    trace.push(TraceEvent::StateSet {
        key: "settings".into(),
        field: S_MASTERS.into(),
        value: "04AA11111111".into(),
    });
    Ok(())
}

/// KC-05 — learn mode exit: a session with cards **appends** to the authorized
/// list; an empty session changes nothing; a repeat tap in the session is a
/// duplicate and emits `card-duplicate`.
fn kc_05(ctx: &mut Ctx) -> Result<(), Fail> {
    let (mut rig, steps, trace) = rig(ctx)?;
    rig.subscribe_events(0)?;
    rig.start();

    steps.push("an empty learn session leaves the list unchanged".into());
    rig.tap_card("04AA00000000", 5); // master → enter learn
    rig.tap_card("04AA00000000", 5); // master again → exit learn
    check!(
        rig.setting(S_AUTHORIZED)?.as_deref() == Some("04CC00000000,04DD00000000"),
        "an empty learn session must not change the list; {S_AUTHORIZED}={:?}",
        rig.setting(S_AUTHORIZED)?
    );
    check!(
        rig.collect_events(2)? == ["mode-entered:learn:card", "mode-exited:learn:card"],
        "an empty learn session must only announce the mode"
    );

    steps.push("a session with one new card appends; a repeat is a duplicate".into());
    rig.tap_card("04AA00000000", 5); // enter learn
    rig.tap_card("04EE00000000", 5); // learn one card
    rig.tap_card("04EE00000000", 5); // duplicate
    rig.tap_card("04AA00000000", 5); // exit learn
    check!(
        rig.setting(S_AUTHORIZED)?.as_deref() == Some("04CC00000000,04DD00000000,04EE00000000"),
        "learn exit must append to the list; {S_AUTHORIZED}={:?}",
        rig.setting(S_AUTHORIZED)?
    );
    check!(
        rig.collect_events(4)?
            == [
                "mode-entered:learn:card",
                "card-learned:04EE00000000",
                "card-duplicate:04EE00000000",
                "mode-exited:learn:card",
            ],
        "learn session events"
    );

    trace.push(TraceEvent::StateSet {
        key: "settings".into(),
        field: S_AUTHORIZED.into(),
        value: "04CC00000000,04DD00000000,04EE00000000".into(),
    });
    Ok(())
}

/// KC-06 — the management commands: `list`, `count`, `add`/`remove` (a settings
/// write), and the refusal to remove the last card.
fn kc_06(ctx: &mut Ctx) -> Result<(), Fail> {
    let (mut rig, steps, _trace) = rig(ctx)?;
    rig.start();

    steps.push("count and list answer on command-result".into());
    rig.command("count");
    check!(
        rig.hash("command-result")?.as_deref() == Some("count:1"),
        "count answer={:?}, want count:1",
        rig.hash("command-result")?
    );
    rig.command("list");
    check!(
        rig.hash("command-result")?.as_deref() == Some("card:04CC00000000"),
        "list answer={:?}, want card:04CC00000000",
        rig.hash("command-result")?
    );

    steps.push("add is a settings write".into());
    rig.command("add:04EE00000000");
    check!(
        rig.hash("command-result")?.as_deref() == Some("ok"),
        "add answer={:?}, want ok",
        rig.hash("command-result")?
    );
    check!(
        rig.setting(S_AUTHORIZED)?.as_deref() == Some("04CC00000000,04EE00000000"),
        "add must round-trip through settings; {S_AUTHORIZED}={:?}",
        rig.setting(S_AUTHORIZED)?
    );

    steps.push("remove drops a card; the last one cannot be removed".into());
    rig.command("remove:04CC00000000");
    check!(
        rig.setting(S_AUTHORIZED)?.as_deref() == Some("04EE00000000"),
        "remove must round-trip through settings; {S_AUTHORIZED}={:?}",
        rig.setting(S_AUTHORIZED)?
    );
    rig.command("remove:04EE00000000");
    check!(
        rig.hash("command-result")?.as_deref() == Some("error:cannot remove last authorized card"),
        "removing the last card answer={:?}",
        rig.hash("command-result")?
    );
    check!(
        rig.setting(S_AUTHORIZED)?.as_deref() == Some("04EE00000000"),
        "the refused removal must leave the list intact"
    );
    Ok(())
}

/// KC-07 — `set-master:<uid>` replaces the **master list only** and leaves the
/// authorized cards untouched; an authorized UID is rejected; `set-master:NONE`
/// disables the master and still keeps the authorized list.
fn kc_07(ctx: &mut Ctx) -> Result<(), Fail> {
    let (mut rig, steps, trace) = rig(ctx)?;
    rig.start();

    steps.push("set-master replaces the master and preserves the authorized list".into());
    rig.command("set-master:04BB00000000");
    check!(
        rig.hash("command-result")?.as_deref() == Some("ok"),
        "set-master answer={:?}, want ok",
        rig.hash("command-result")?
    );
    check!(
        rig.setting(S_MASTERS)?.as_deref() == Some("04BB00000000"),
        "{S_MASTERS}={:?}",
        rig.setting(S_MASTERS)?
    );
    check!(
        rig.setting(S_AUTHORIZED)?.as_deref() == Some("04CC00000000,04DD00000000"),
        "set-master must not touch the authorized list; {S_AUTHORIZED}={:?}",
        rig.setting(S_AUTHORIZED)?
    );

    steps.push("an authorized UID cannot be promoted to master".into());
    rig.command("set-master:04CC00000000");
    check!(
        rig.hash("command-result")?.as_deref() == Some("error:already registered as a master"),
        "set-master of an authorized UID answer={:?}",
        rig.hash("command-result")?
    );
    check!(
        rig.hash("command-error")?.as_deref() == Some("already-registered"),
        "set-master of an authorized UID code={:?}",
        rig.hash("command-error")?
    );
    check!(
        rig.setting(S_MASTERS)?.as_deref() == Some("04BB00000000"),
        "the rejected set-master must not change the master list; {S_MASTERS}={:?}",
        rig.setting(S_MASTERS)?
    );
    check!(
        rig.setting(S_AUTHORIZED)?.as_deref() == Some("04CC00000000,04DD00000000"),
        "the rejected set-master must not change the authorized list; {S_AUTHORIZED}={:?}",
        rig.setting(S_AUTHORIZED)?
    );

    steps.push("set-master:NONE disables the master and keeps the authorized list".into());
    rig.command("set-master:NONE");
    check!(
        rig.setting(S_MASTERS)?.as_deref() == Some("NONE"),
        "set-master:NONE must record the sentinel; {S_MASTERS}={:?}",
        rig.setting(S_MASTERS)?
    );
    check!(
        rig.setting(S_AUTHORIZED)?.as_deref() == Some("04CC00000000,04DD00000000"),
        "set-master:NONE must not touch the authorized list; {S_AUTHORIZED}={:?}",
        rig.setting(S_AUTHORIZED)?
    );

    trace.push(TraceEvent::StateSet {
        key: "settings".into(),
        field: S_MASTERS.into(),
        value: "NONE".into(),
    });
    Ok(())
}

/// KC-08 — the granted-authentication hash expires ten seconds after the tap, on
/// the clock (no wall-clock sleep).
fn kc_08(ctx: &mut Ctx) -> Result<(), Fail> {
    let (mut rig, steps, trace) = rig(ctx)?;
    steps.push("tap an authorized card".into());
    rig.start();
    rig.tap("04CC00000000", 10);
    check!(
        rig.hash("authentication")?.as_deref() == Some("passed"),
        "precondition: no auth published"
    );

    steps.push("10 s later the hash has expired".into());
    rig.step(10_000);
    check!(
        rig.hash("authentication")?.is_none() || rig.hash("authentication")?.as_deref() == Some(""),
        "keycard:authentication={:?} at the TTL, want it expired",
        rig.hash("authentication")?
    );
    check!(
        rig.hash("uid")?.is_none() || rig.hash("uid")?.as_deref() == Some(""),
        "keycard:uid={:?} at the TTL, want it expired",
        rig.hash("uid")?
    );

    trace.push(TraceEvent::StateSet {
        key: "keycard".into(),
        field: "authentication".into(),
        value: String::new(),
    });
    Ok(())
}

/// KC-18 — the additive tap epoch. A keycard hash already `passed` when
/// the vehicle starts is state, not a tap; each later tap inside the 10 s TTL
/// is a distinct `tap` value and therefore exactly one `KeycardAuth`.
fn kc_18(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let clock = ctx.clock.clone();
    let Ctx {
        client,
        devices,
        steps,
        trace,
        ..
    } = ctx;
    let dev: &Devices = devices;
    let mut kc = Rig::new(dev, &clock, &socket, client)?;
    kc.start();

    steps.push("tap the authorized card once".into());
    kc.tap("04A1B2C3D4E5", 10);
    let tap_1 = kc.hash("tap")?;
    check!(
        kc.hash("authentication")?.as_deref() == Some("passed"),
        "authentication={:?}, want passed",
        kc.hash("authentication")?
    );
    check!(tap_1.is_some(), "the tap must publish a tap value");

    kc.step(1_000);
    steps.push("start the vehicle with the stale passed/tap already on the bus".into());
    let mut vbus =
        Client::connect(&socket).map_err(|e| Fail::new(format!("vehicle bus connect: {e}")))?;
    let mut vsvc = VehicleService::new(ServiceConfig::default());
    let mut hw = ScriptedHw { dev };
    vsvc.start(&mut vbus, &mut hw)
        .map_err(|e| Fail::new(format!("vehicle start: {e}")))?;
    vsvc.pump(&mut vbus, &mut hw);
    let dispatches = |svc: &VehicleService| {
        svc.journal()
            .iter()
            .filter(|l| l.contains("keycard-auth"))
            .count()
    };
    check!(
        dispatches(&vsvc) == 0,
        "a stale authentication at boot dispatched {} keycard-auth events, want 0",
        dispatches(&vsvc)
    );

    steps.push("a second tap one second later".into());
    kc.step(1_000);
    kc.tap("04A1B2C3D4E5", 10);
    let tap_2 = kc.hash("tap")?;
    check!(
        tap_2.is_some() && tap_2 != tap_1,
        "the second tap must publish a fresh tap value: {tap_1:?} -> {tap_2:?}"
    );
    vsvc.pump(&mut vbus, &mut hw);
    check!(
        dispatches(&vsvc) == 1,
        "the second tap dispatched {} keycard-auth events, want 1",
        dispatches(&vsvc)
    );

    steps.push("a third tap one second after the second".into());
    kc.step(1_000);
    kc.tap("04A1B2C3D4E5", 10);
    let tap_3 = kc.hash("tap")?;
    check!(
        tap_3.is_some() && tap_3 != tap_2,
        "the third tap must publish a fresh tap value: {tap_2:?} -> {tap_3:?}"
    );
    vsvc.pump(&mut vbus, &mut hw);
    check!(
        dispatches(&vsvc) == 2,
        "two taps inside the TTL must be two dispatches, got {}",
        dispatches(&vsvc)
    );

    trace.push(TraceEvent::StateSet {
        key: "keycard".into(),
        field: "tap".into(),
        value: tap_3.unwrap_or_default(),
    });
    Ok(())
}

/// KC-09 — a UID cannot hold both roles: adding a master UID as an authorized
/// card is rejected and changes nothing.
fn kc_09(ctx: &mut Ctx) -> Result<(), Fail> {
    let (mut rig, steps, _trace) = rig(ctx)?;
    rig.start();

    steps.push("add a UID that is already a master".into());
    rig.command("add:04AA00000000");
    check!(
        rig.hash("command-result")?.as_deref() == Some("error:already registered as a master"),
        "cross-role add answer={:?}",
        rig.hash("command-result")?
    );
    check!(
        rig.setting(S_AUTHORIZED)?.as_deref() == Some("04CC00000000"),
        "the rejected add must change nothing; {S_AUTHORIZED}={:?}",
        rig.setting(S_AUTHORIZED)?
    );
    Ok(())
}

/// KC-10 — the `keycard:events` stream. Subscribed before the service
/// starts, so the assertion covers exactly the events this run produced, in
/// order: access, learn enter/exit, card learn, card add/remove, master
/// add/remove/clear and reset. No sleeps and no oracle.
fn kc_10(ctx: &mut Ctx) -> Result<(), Fail> {
    let (mut rig, steps, trace) = rig(ctx)?;
    rig.subscribe_events(0)?;
    rig.start();

    steps.push("an authorized tap grants access".into());
    rig.tap_card("04CC00000000", 5);

    steps.push("learn enter, learn a card, learn exit".into());
    rig.tap_card("04AA00000000", 5);
    rig.tap_card("04EE00000000", 5);
    rig.tap_card("04AA00000000", 5);

    steps.push("command mutations emit card and master events".into());
    rig.command("add:04FF00000000");
    rig.command("remove:04FF00000000");
    rig.command("master:add:04BB00000000");
    rig.command("master:remove:04BB00000000");
    rig.command("master:clear");
    rig.command("reset");

    let want = [
        "access-granted:04CC00000000",
        "mode-entered:learn:card",
        "card-learned:04EE00000000",
        "mode-exited:learn:card",
        "card-added:04FF00000000:command",
        "card-removed:04FF00000000:command",
        "master-added:04BB00000000:command",
        "master-removed:04BB00000000:command",
        "masters-cleared",
        "reset",
    ];
    let got = rig.collect_events(want.len())?;
    check!(got == want, "event stream {got:?}, want {want:?}");

    trace.push(TraceEvent::StateSet {
        key: "keycard:events".into(),
        field: "last".into(),
        value: got.last().cloned().unwrap_or_default(),
    });
    Ok(())
}

/// KC-11 — the dashboard snapshot: the three sets, the `system` counts (with
/// `NONE` excluded), and the last-used card (written on an authorized tap,
/// cleared when that card is removed).
fn kc_11(ctx: &mut Ctx) -> Result<(), Fail> {
    let key = phone_key(7);
    let (mut rig, steps, trace) = rig(ctx)?;
    rig.use_phones(store_with(&[&key]));
    rig.start();

    steps.push("start publishes the authorized, master and phone sets".into());
    check!(
        rig.set_members(SET_AUTHORIZED)? == ["04CC00000000", "04DD00000000"],
        "authorized set={:?}",
        rig.set_members(SET_AUTHORIZED)?
    );
    check!(
        rig.set_members(SET_MASTERS)? == ["04AA00000000"],
        "master set={:?}",
        rig.set_members(SET_MASTERS)?
    );
    check!(
        rig.set_members(SET_PHONES)? == [phone_id(&key)],
        "phone set={:?}",
        rig.set_members(SET_PHONES)?
    );
    check!(
        rig.system_field(FIELD_MASTER_COUNT)?.as_deref() == Some("1"),
        "master count={:?}",
        rig.system_field(FIELD_MASTER_COUNT)?
    );
    check!(
        rig.system_field(FIELD_AUTHORIZED_COUNT)?.as_deref() == Some("2"),
        "authorized count={:?}",
        rig.system_field(FIELD_AUTHORIZED_COUNT)?
    );

    steps.push("an authorized tap records the last-used card".into());
    rig.tap_card("04CC00000000", 5);
    check!(
        rig.system_field(FIELD_LAST_USED)?.as_deref() == Some("04CC00000000"),
        "last-used={:?}",
        rig.system_field(FIELD_LAST_USED)?
    );

    steps.push("removing the last-used card clears it".into());
    rig.command("remove:04CC00000000");
    check!(
        rig.hash("command-result")?.as_deref() == Some("ok"),
        "remove answer={:?}",
        rig.hash("command-result")?
    );
    check!(
        rig.set_members(SET_AUTHORIZED)? == ["04DD00000000"],
        "authorized set after remove={:?}",
        rig.set_members(SET_AUTHORIZED)?
    );
    check!(
        rig.system_field(FIELD_LAST_USED)?
            .unwrap_or_default()
            .is_empty(),
        "last-used after remove={:?}",
        rig.system_field(FIELD_LAST_USED)?
    );
    check!(
        rig.system_field(FIELD_AUTHORIZED_COUNT)?.as_deref() == Some("1"),
        "authorized count after remove={:?}",
        rig.system_field(FIELD_AUTHORIZED_COUNT)?
    );

    steps.push("set-master:NONE leaves the set empty and the count at zero".into());
    rig.command("set-master:NONE");
    check!(
        rig.set_members(SET_MASTERS)?.is_empty(),
        "master set after NONE={:?}",
        rig.set_members(SET_MASTERS)?
    );
    check!(
        rig.system_field(FIELD_MASTER_COUNT)?.as_deref() == Some("0"),
        "master count after NONE={:?}",
        rig.system_field(FIELD_MASTER_COUNT)?
    );
    check!(
        rig.system_field(FIELD_AUTHORIZED_COUNT)?.as_deref() == Some("1"),
        "set-master must not touch the authorized count"
    );

    trace.push(TraceEvent::StateSet {
        key: "system".into(),
        field: FIELD_MASTER_COUNT.into(),
        value: "0".into(),
    });
    Ok(())
}

/// KC-12 — the master commands and teach-in. Starts factory-fresh, cancels the
/// bootstrap with `learn:master:stop` (the installer's blind command), then
/// exercises `master:list/add/remove/clear`, the idempotent
/// `master:bootstrap-cancel`, and a teach-in tap. The authorized list is never
/// touched.
fn kc_12(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let (mut rig, steps, trace) = rig(ctx)?;
    rig.subscribe_events(0)?;

    // A fresh observer per `master:list`: the broker only notifies a value
    // change, so repeated `ok` answers must be read with a plain state get.
    let list = |rig: &mut Rig<'_>, cmd: &str, expected: usize| -> Result<Vec<String>, Fail> {
        let mut obs =
            Client::connect(&socket).map_err(|e| Fail::new(format!("observer connect: {e}")))?;
        obs.state_subscribe(StateKey::Keycard, "command-result")
            .map_err(|e| Fail::new(format!("state_subscribe command-result: {e}")))?;
        rig.command(cmd);
        collect_field(&mut obs, "command-result", expected)
    };

    rig.start();
    check!(
        rig.svc.mode() == Mode::Bootstrap,
        "factory-fresh mode={:?}, want Bootstrap",
        rig.svc.mode()
    );

    steps.push("learn:master:stop cancels the bootstrap, answering ok".into());
    rig.command("learn:master:stop");
    check!(
        rig.hash("command-result")?.as_deref() == Some("ok"),
        "learn:master:stop answer={:?}",
        rig.hash("command-result")?
    );
    check!(
        rig.svc.mode() == Mode::Idle,
        "mode={:?}, want Idle",
        rig.svc.mode()
    );

    steps.push("master:bootstrap-cancel is idempotent".into());
    rig.command("master:bootstrap-cancel");
    check!(
        rig.hash("command-result")?.as_deref() == Some("ok"),
        "first bootstrap-cancel answer"
    );
    rig.command("master:bootstrap-cancel");
    check!(
        rig.hash("command-result")?.as_deref() == Some("ok"),
        "second bootstrap-cancel answer"
    );

    steps.push("master:add appends; master:list answers count and entries".into());
    rig.command("master:add:04AA00000000");
    check!(
        rig.hash("command-result")?.as_deref() == Some("ok"),
        "master:add answer={:?}",
        rig.hash("command-result")?
    );
    rig.command("master:add:04BB00000000");
    check!(
        rig.hash("command-result")?.as_deref() == Some("ok"),
        "second master:add answer"
    );
    check!(
        list(&mut rig, "master:list", 3)?
            == ["count:2", "master:04AA00000000", "master:04BB00000000"],
        "master:list answer"
    );

    steps.push("an authorized UID cannot become a master".into());
    rig.command("add:04CC00000000");
    check!(
        rig.hash("command-result")?.as_deref() == Some("ok"),
        "add answer={:?}",
        rig.hash("command-result")?
    );
    rig.command("master:add:04CC00000000");
    check!(
        rig.hash("command-result")?.as_deref() == Some("error:already registered as a master"),
        "cross-role master:add answer={:?}",
        rig.hash("command-result")?
    );

    steps.push("master:remove and master:clear".into());
    rig.command("master:remove:04BB00000000");
    check!(
        rig.hash("command-result")?.as_deref() == Some("ok"),
        "master:remove answer={:?}",
        rig.hash("command-result")?
    );
    rig.command("master:clear");
    check!(
        rig.hash("command-result")?.as_deref() == Some("ok"),
        "master:clear answer={:?}",
        rig.hash("command-result")?
    );
    check!(
        list(&mut rig, "master:list", 1)? == ["count:0"],
        "master:list after clear"
    );

    steps.push("teach-in learns one master and exits".into());
    rig.command("learn:master:start");
    check!(
        rig.hash("command-result")?.as_deref() == Some("ok"),
        "learn:master:start answer"
    );
    check!(
        rig.svc.mode() == Mode::MasterTeachIn,
        "mode={:?}",
        rig.svc.mode()
    );
    rig.tap_card("04EE00000000", 5);
    check!(
        rig.setting(S_MASTERS)?.as_deref() == Some("04EE00000000"),
        "taught-in master={:?}",
        rig.setting(S_MASTERS)?
    );
    check!(rig.svc.mode() == Mode::Idle, "teach-in must exit to Idle");
    rig.command("learn:master:stop");
    check!(
        rig.hash("command-result")?.as_deref() == Some("error:not in master teach-in"),
        "learn:master:stop when idle answer={:?}",
        rig.hash("command-result")?
    );

    let want = [
        "mode-entered:master-bootstrap:boot",
        "mode-exited:master-bootstrap:command",
        "master-added:04AA00000000:command",
        "master-added:04BB00000000:command",
        "card-added:04CC00000000:command",
        "master-removed:04BB00000000:command",
        "masters-cleared",
        "mode-entered:master",
        "master-learned:04EE00000000",
        "master-added:04EE00000000:teach-in",
        "mode-exited:master",
    ];
    let got = rig.collect_events(want.len())?;
    check!(got == want, "master event stream {got:?}, want {want:?}");

    trace.push(TraceEvent::StateSet {
        key: "settings".into(),
        field: S_MASTERS.into(),
        value: "04EE00000000".into(),
    });
    Ok(())
}

/// KC-13 — the phone credential store as the dashboard sees it: `phone:list`
/// (count and sorted fingerprints), not-found, the last-credential refusal, the
/// `:force` override, `phone-removed`, and the set snapshot. The store is
/// broker-backed, so the whole path exercises the settings capability.
fn kc_13(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let first = phone_key(7);
    let second = phone_key(8);
    let mut want: Vec<String> = vec![phone_id(&first), phone_id(&second)];
    want.sort();
    let fp1 = phone_id(&first);
    let fp2 = phone_id(&second);

    let mut phones = PhoneStore::in_memory();
    phones.add(&phone_der(&first)).expect("first phone");
    phones.add(&phone_der(&second)).expect("second phone");

    let (mut rig, steps, _trace) = rig(ctx)?;
    rig.use_phones(phones);
    rig.subscribe_events(0)?;
    rig.start();

    steps.push("phone:list answers the count and the sorted entries".into());
    let mut obs =
        Client::connect(&socket).map_err(|e| Fail::new(format!("observer connect: {e}")))?;
    obs.state_subscribe(StateKey::Keycard, "command-result")
        .map_err(|e| Fail::new(format!("state_subscribe command-result: {e}")))?;
    rig.command("phone:list");
    let mut listed = vec!["count:2".to_string()];
    listed.extend(want.iter().map(|fp| format!("phone:{fp}")));
    check!(
        collect_field(&mut obs, "command-result", listed.len())? == listed,
        "phone:list answer"
    );
    drop(obs);

    steps.push("phone:remove drops one credential and emits phone-removed".into());
    rig.command(&format!("phone:remove:{fp1}"));
    check!(
        rig.hash("command-result")?.as_deref() == Some("ok"),
        "phone:remove answer={:?}",
        rig.hash("command-result")?
    );
    check!(
        rig.set_members(SET_PHONES)? == [fp2.clone()],
        "phone set={:?}",
        rig.set_members(SET_PHONES)?
    );
    check!(
        rig.collect_events(1)? == [format!("phone-removed:{fp1}")],
        "phone-removed event"
    );

    steps.push("an unknown fingerprint is not found".into());
    rig.command("phone:remove:DEADBEEF");
    check!(
        rig.hash("command-result")?.as_deref() == Some("error:not found"),
        "phone:remove not-found answer={:?}",
        rig.hash("command-result")?
    );

    steps.push("the last credential cannot go without :force".into());
    rig.command(&format!("phone:remove:{fp2}"));
    check!(
        rig.hash("command-result")?.as_deref() == Some("error:cannot remove last authorized card"),
        "last phone refusal answer={:?}",
        rig.hash("command-result")?
    );
    check!(
        rig.set_members(SET_PHONES)? == [fp2.clone()],
        "refused removal must leave the phone set intact"
    );

    steps.push(":force removes the last credential; the broker value is empty".into());
    rig.command(&format!("phone:remove:{fp2}:force"));
    check!(
        rig.hash("command-result")?.as_deref() == Some("ok"),
        "forced removal answer={:?}",
        rig.hash("command-result")?
    );
    check!(
        rig.set_members(SET_PHONES)?.is_empty(),
        "phone set after force={:?}",
        rig.set_members(SET_PHONES)?
    );
    check!(
        rig.collect_events(1)? == [format!("phone-removed:{fp2}")],
        "second phone-removed event"
    );
    check!(
        rig.bus.state_get(StateKey::Settings).map_err(Fail::new)?.get(scootie_keycard::phone::KEY_PHONES) == Some(&Val::Text(String::new())),
        "the broker credential value must be empty after the forced removal"
    );
    Ok(())
}

/// KC-14 — phone authentication over ISO-DEP: the select and challenge APDUs,
/// a signed response granting `PHONE-<fp>`, unknown and bad-signature phones
/// rejected, and no UID fallback after a successful select. UID enrolment is
/// still available when the select cannot be exchanged inside a learned mode.
fn kc_14(ctx: &mut Ctx) -> Result<(), Fail> {
    let good = phone_key(7);
    let other = phone_key(8);
    let fp = phone_id(&good);
    let (mut rig, steps, trace) = rig(ctx)?;
    rig.use_phones(store_with(&[&good]));
    rig.subscribe_events(0)?;
    rig.start();

    steps.push("a phone in the field selects the app and signs the challenge".into());
    rig.set_signer(Some(phone_key(7)));
    rig.tap_phone("04E000000001", 5);
    check!(
        rig.hash("authentication")?.as_deref() == Some("passed"),
        "authentication={:?}",
        rig.hash("authentication")?
    );
    check!(
        rig.hash("uid")?.as_deref() == Some(format!("PHONE-{fp}").as_str()),
        "uid={:?}, want PHONE-{fp}",
        rig.hash("uid")?
    );
    check!(
        rig.system_field(FIELD_LAST_USED)?
            .unwrap_or_default()
            .is_empty(),
        "a phone must not write the card last-used field"
    );
    let frames = apdus(rig.dev);
    check!(
        frames.first().map(String::as_str) == Some(PHONE_SELECT_HEX),
        "first APDU={frames:?}, want the phone select"
    );
    check!(
        frames.len() == 2 && frames[1].starts_with("8010000020") && frames[1].len() == 74,
        "challenge APDU={:?}, want 80 10 00 00 20 + 32 bytes",
        frames.get(1)
    );

    steps.push("an unknown phone is rejected without falling back to its UID".into());
    rig.set_signer(Some(other.clone()));
    rig.tap_phone("04BAD0000002", 5);
    check!(
        rig.hash("uid")?.as_deref() == Some(format!("PHONE-{fp}").as_str()),
        "an unknown phone must not authenticate its UID"
    );

    steps.push("a bad signature is rejected without falling back to its UID".into());
    rig.tap_phone_bad_signature("04BAD0000001", 5);
    check!(
        rig.hash("uid")?.as_deref() == Some(format!("PHONE-{fp}").as_str()),
        "a failed proof must not authenticate the UID"
    );

    steps.push("a tag that does not answer the phone select takes the card path".into());
    rig.set_signer(None);
    rig.tap_phone_no_app("04BAD0000004", 5);
    check!(
        rig.hash("uid")?.as_deref() == Some(format!("PHONE-{fp}").as_str()),
        "a non-phone ISO-DEP tag must not authenticate"
    );

    steps.push("in learn mode a bad proof is phone-rejected, not card-learned".into());
    rig.command("learn:start");
    rig.set_signer(Some(phone_key(7)));
    rig.tap_phone_bad_signature("04BAD0000003", 5);

    steps.push("a select that cannot be exchanged falls back to UID enrolment".into());
    rig.tap_phone_unreachable("04FA11000001", 5);
    rig.command("learn:stop");

    check!(
        rig.setting(S_AUTHORIZED)?.as_deref() == Some("04FA11000001"),
        "only the unreachable tag may enrol by UID; {S_AUTHORIZED}={:?}",
        rig.setting(S_AUTHORIZED)?
    );
    let want = [
        format!("access-granted:PHONE-{fp}"),
        "mode-entered:learn:command".to_string(),
        "phone-rejected".to_string(),
        "card-learned:04FA11000001".to_string(),
        "mode-exited:learn:command".to_string(),
    ];
    let got = rig.collect_events(want.len())?;
    check!(got == want, "phone event stream {got:?}, want {want:?}");

    trace.push(TraceEvent::StateSet {
        key: "keycard".into(),
        field: "uid".into(),
        value: format!("PHONE-{fp}"),
    });
    Ok(())
}

/// KC-15 — learn-mode details: a duplicate card and a duplicate phone event, a
/// pending phone committed on exit (`phone-added`), the `learn`→`idle` state,
/// and a phone rejected in master teach-in. (The bootstrap rejection is KC-16.)
fn kc_15(ctx: &mut Ctx) -> Result<(), Fail> {
    let socket = ctx.socket.clone();
    let existing = phone_key(7);
    let pending = phone_key(8);
    let pending_fp = phone_id(&pending);
    let (mut rig, steps, trace) = rig(ctx)?;
    rig.use_phones(store_with(&[&existing]));
    rig.subscribe_events(0)?;
    let mut obs =
        Client::connect(&socket).map_err(|e| Fail::new(format!("observer connect: {e}")))?;
    obs.state_subscribe(StateKey::System, FIELD_LEARN_STATE)
        .map_err(|e| Fail::new(format!("state_subscribe learn-state: {e}")))?;
    rig.start();

    steps.push("enter learn; duplicate card, then enroll a phone".into());
    rig.command("learn:start");
    rig.tap_card("04CC00000000", 5);
    rig.set_signer(Some(phone_key(8)));
    rig.tap_phone("04F000000002", 5);
    steps.push("a second tap of the same phone is a duplicate".into());
    rig.tap_phone("04F000000002", 5);

    steps.push("exit learn commits the pending phone".into());
    rig.command("learn:stop");
    check!(
        rig.set_members(SET_PHONES)? == {
            let mut want = vec![phone_id(&existing), pending_fp.clone()];
            want.sort();
            want
        },
        "phone set after commit={:?}",
        rig.set_members(SET_PHONES)?
    );

    steps.push("a phone cannot become a master in teach-in".into());
    rig.command("learn:master:start");
    rig.set_signer(Some(phone_key(7)));
    rig.tap_phone("04F000000001", 5);
    rig.command("learn:master:stop");

    let want = [
        "mode-entered:learn:command".to_string(),
        "card-duplicate:04CC00000000".to_string(),
        format!("phone-learned:{pending_fp}"),
        format!("phone-duplicate:{pending_fp}"),
        format!("phone-added:{pending_fp}"),
        "mode-exited:learn:command".to_string(),
        "mode-entered:master".to_string(),
        "phone-rejected".to_string(),
        "mode-exited:master".to_string(),
    ];
    let got = rig.collect_events(want.len())?;
    check!(got == want, "learn event stream {got:?}, want {want:?}");

    let states = collect_field(&mut obs, FIELD_LEARN_STATE, 5)?;
    check!(
        states == ["idle", "learn", "idle", "master-teach-in", "idle"],
        "learn-state transitions {states:?}"
    );

    trace.push(TraceEvent::StateSet {
        key: "system".into(),
        field: FIELD_LEARN_STATE.into(),
        value: "idle".into(),
    });
    Ok(())
}

/// KC-16 — startup gating. Three services on the same broker, in an order that
/// never writes settings before the last: an unhealthy phone setting suppresses
/// bootstrap, a phone-only credential suppresses it, and factory-fresh arms it.
/// In bootstrap a phone is rejected, then a card becomes master.
///
/// The fourth gate (`dashboard.service-mode-active`) is **not** seeded
/// here: that settings field is read-only and the broker rejects a TOML seed.
/// That branch is covered by unit tests rather than this scenario.
fn kc_16(ctx: &mut Ctx) -> Result<(), Fail> {
    let phone = phone_key(7);

    {
        let (mut rig, steps, _trace) = rig(ctx)?;
        steps.push("an unhealthy phone setting suppresses master bootstrap".into());
        rig.use_phones(PhoneStore::from_raw("not a key\n"));
        rig.start();
        check!(
            rig.svc.mode() == Mode::Idle,
            "unhealthy phone store mode={:?}, want Idle",
            rig.svc.mode()
        );
        rig.command("phone:list");
        check!(
            rig.hash("command-result")?.as_deref() == Some("error:save failed"),
            "unhealthy phone:list answer={:?}",
            rig.hash("command-result")?
        );
        check!(
            rig.hash("command-error")?.as_deref() == Some("save-failed"),
            "unhealthy phone:list code={:?}",
            rig.hash("command-error")?
        );
    }

    {
        let (mut rig, steps, _trace) = rig(ctx)?;
        steps.push("a phone-only credential suppresses master bootstrap".into());
        rig.use_phones(store_with(&[&phone]));
        rig.start();
        check!(
            rig.svc.mode() == Mode::Idle,
            "phone-only mode={:?}, want Idle",
            rig.svc.mode()
        );
    }

    {
        let (mut rig, steps, _trace) = rig(ctx)?;
        steps.push("factory-fresh: bootstrap blinks; a phone is rejected, a card is master".into());
        rig.use_phones(store_with(&[]));
        rig.subscribe_events(0)?;
        rig.start();
        check!(
            rig.svc.mode() == Mode::Bootstrap,
            "factory-fresh mode={:?}, want Bootstrap",
            rig.svc.mode()
        );
        rig.set_signer(Some(phone_key(7)));
        rig.tap_phone("04F000000001", 5);
        check!(
            rig.svc.mode() == Mode::Bootstrap,
            "a phone must not end bootstrap; mode={:?}",
            rig.svc.mode()
        );
        check!(
            rig.setting(S_MASTERS)?.as_deref() == Some(""),
            "a phone must not become a master; {S_MASTERS}={:?}",
            rig.setting(S_MASTERS)?
        );
        rig.tap_card("04AA12345678", 5);
        check!(
            rig.setting(S_MASTERS)?.as_deref() == Some("04AA12345678"),
            "master={:?}",
            rig.setting(S_MASTERS)?
        );
        check!(
            rig.svc.mode() == Mode::Idle,
            "mode after master tap={:?}",
            rig.svc.mode()
        );
        let want = [
            "mode-entered:master-bootstrap:boot",
            "phone-rejected",
            "master-added:04AA12345678:bootstrap",
            "mode-exited:master-bootstrap:card",
        ];
        let got = rig.collect_events(want.len())?;
        check!(got == want, "bootstrap event stream {got:?}, want {want:?}");
    }

    ctx.trace.push(TraceEvent::StateSet {
        key: "settings".into(),
        field: S_MASTERS.into(),
        value: "04AA12345678".into(),
    });
    Ok(())
}

/// KC-17 — wrong-mode prose and `reset`: every conflicting command answers the
/// expected error text and a `wrong-mode:<mode>` code; `reset` clears cards and
/// phones, leaves every mode, emits `reset`, answers ok, and empties the sets.
fn kc_17(ctx: &mut Ctx) -> Result<(), Fail> {
    let phone = phone_key(7);
    let (mut rig, steps, trace) = rig(ctx)?;
    rig.use_phones(store_with(&[&phone]));
    rig.subscribe_events(0)?;
    rig.start();

    let prose = |rig: &mut Rig<'_>, cmd: &str, want: &str, code: &str| -> Result<(), Fail> {
        rig.command(cmd);
        check!(
            rig.hash("command-result")?.as_deref() == Some(want),
            "{cmd} answer={:?}, want {want:?}",
            rig.hash("command-result")?
        );
        check!(
            rig.hash("command-error")?.as_deref() == Some(code),
            "{cmd} code={:?}, want {code:?}",
            rig.hash("command-error")?
        );
        Ok(())
    };

    steps.push("idle: stop, then start and stop teach-in".into());
    prose(
        &mut rig,
        "learn:stop",
        "error:not in learn mode",
        "wrong-mode:idle",
    )?;
    rig.command("learn:master:start");
    check!(
        rig.hash("command-result")?.as_deref() == Some("ok"),
        "learn:master:start answer={:?}",
        rig.hash("command-result")?
    );
    prose(
        &mut rig,
        "learn:master:start",
        "error:already in master teach-in",
        "wrong-mode:master-teach-in",
    )?;
    prose(
        &mut rig,
        "learn:start",
        "error:in master teach-in",
        "wrong-mode:master-teach-in",
    )?;
    rig.command("learn:master:stop");

    steps.push("learn: a second start and a teach-in start are wrong-mode".into());
    rig.command("learn:start");
    check!(
        rig.svc.mode() == Mode::Learn,
        "mode={:?}, want Learn",
        rig.svc.mode()
    );
    prose(
        &mut rig,
        "learn:start",
        "error:already in learn mode",
        "wrong-mode:learn",
    )?;
    prose(
        &mut rig,
        "learn:master:start",
        "error:in learn mode",
        "wrong-mode:learn",
    )?;

    steps.push("reset leaves learn, clears cards and phones, announces reset".into());
    rig.command("reset");
    check!(
        rig.hash("command-result")?.as_deref() == Some("ok"),
        "reset answer={:?}",
        rig.hash("command-result")?
    );
    check!(
        rig.svc.mode() == Mode::Idle,
        "reset mode={:?}, want Idle",
        rig.svc.mode()
    );
    check!(
        rig.setting(S_MASTERS)?.as_deref() == Some(""),
        "reset master list={:?}",
        rig.setting(S_MASTERS)?
    );
    check!(
        rig.setting(S_AUTHORIZED)?.as_deref() == Some(""),
        "reset authorized list={:?}",
        rig.setting(S_AUTHORIZED)?
    );
    check!(
        rig.set_members(SET_PHONES)?.is_empty(),
        "reset phone set={:?}",
        rig.set_members(SET_PHONES)?
    );
    check!(
        rig.set_members(SET_AUTHORIZED)?.is_empty(),
        "reset authorized set={:?}",
        rig.set_members(SET_AUTHORIZED)?
    );
    check!(
        rig.set_members(SET_MASTERS)?.is_empty(),
        "reset master set={:?}",
        rig.set_members(SET_MASTERS)?
    );
    check!(
        rig.system_field(FIELD_LEARN_STATE)?.as_deref() == Some("idle"),
        "reset learn state={:?}",
        rig.system_field(FIELD_LEARN_STATE)?
    );

    let want = [
        "mode-entered:master",
        "mode-exited:master",
        "mode-entered:learn:command",
        "mode-exited:learn:command",
        "reset",
    ];
    let got = rig.collect_events(want.len())?;
    check!(got == want, "reset event stream {got:?}, want {want:?}");

    trace.push(TraceEvent::StateSet {
        key: "settings".into(),
        field: S_AUTHORIZED.into(),
        value: String::new(),
    });
    Ok(())
}

// ------------------------------------------------------------------- settings

fn cfg_authorized() -> String {
    toml("NONE", "04A1B2C3D4E5")
}
fn cfg_master() -> String {
    toml("04AA00000000", "04CC00000000")
}
fn cfg_learn() -> String {
    toml("04AA00000000", "04CC00000000,04DD00000000")
}
fn cfg_first_boot() -> String {
    String::new()
}
fn cfg_one_authorized() -> String {
    toml("NONE", "04CC00000000")
}
/// Master disabled (`NONE` counts as "on file", so no bootstrap) and no
/// authorized cards: the phone scenarios' precondition.
fn cfg_masters_disabled() -> String {
    toml("NONE", "")
}

pub static SCENARIOS: &[Scenario] = &[
    Scenario {
        id: "KC-01",
        title: "authorized tap: authentication=passed/type=scooter/uid, amber→green",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: cfg_authorized,
        run: kc_01,
    },
    Scenario {
        id: "KC-02",
        title: "master tap: learn mode, PWM LEDs 3+7 on",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: cfg_master,
        run: kc_02,
    },
    Scenario {
        id: "KC-03",
        title: "unknown tap: amber→red, no authentication published",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: cfg_authorized,
        run: kc_03,
    },
    Scenario {
        id: "KC-04",
        title: "first boot, no master: first card becomes master, RGB blinks 500 ms, list untouched",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: cfg_first_boot,
        run: kc_04,
    },
    Scenario {
        id: "KC-05",
        title: "learn exit: a session appends to the authorized list; empty is a no-op; duplicates reported",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: cfg_learn,
        run: kc_05,
    },
    Scenario {
        id: "KC-06",
        title: "commands list/count/add/remove via the queue; last card cannot be removed",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: cfg_one_authorized,
        run: kc_06,
    },
    Scenario {
        id: "KC-07",
        title: "set-master replaces masters only; authorized UID rejected; NONE disables",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: cfg_learn,
        run: kc_07,
    },
    Scenario {
        id: "KC-08",
        title: "the authentication hash expires ten seconds after the tap",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: cfg_one_authorized,
        run: kc_08,
    },
    Scenario {
        id: "KC-09",
        title: "a UID cannot hold two roles: adding a master UID is rejected",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: cfg_master,
        run: kc_09,
    },
    Scenario {
        id: "KC-10",
        title: "keycard:events: exact ordered stream for access, learn, card/master mutations, reset",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: cfg_learn,
        run: kc_10,
    },
    Scenario {
        id: "KC-11",
        title: "snapshot sets, system counts (NONE excluded), last-used set and cleared",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: cfg_learn,
        run: kc_11,
    },
    Scenario {
        id: "KC-12",
        title: "master:list/add/remove/clear, bootstrap-cancel, teach-in events, learn:master:stop",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: cfg_first_boot,
        run: kc_12,
    },
    Scenario {
        id: "KC-13",
        title: "phone list/remove: count, sorted entries, not-found, last-credential, force, file round-trip",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: cfg_masters_disabled,
        run: kc_13,
    },
    Scenario {
        id: "KC-14",
        title: "phone APDU auth: select + signed challenge, PHONE-<fp>, rejects, no UID fallback",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: cfg_masters_disabled,
        run: kc_14,
    },
    Scenario {
        id: "KC-15",
        title: "learn details: duplicate card/phone, pending phone commit, learn state, teach-in rejection",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: cfg_learn,
        run: kc_15,
    },
    Scenario {
        id: "KC-16",
        title: "startup gating: unhealthy phone setting and phone-only suppress bootstrap; fresh arms it",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: cfg_first_boot,
        run: kc_16,
    },
    Scenario {
        id: "KC-17",
        title: "wrong-mode prose/codes for learn and teach-in; reset clears cards+phones and announces",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: cfg_learn,
        run: kc_17,
    },
    Scenario {
        id: "KC-18",
        title: "tap epoch: a stale passed at boot is silent; each tap inside the TTL is one dispatch",
        layer: Layer::H2,
        hw: Hw::P,
        corpus: true,
        settings_toml: cfg_authorized,
        run: kc_18,
    },
];
