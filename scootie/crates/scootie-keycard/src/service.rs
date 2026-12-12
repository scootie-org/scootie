//! The keycard service: card auth + roles, master/learn modes, and the
//! management command interface, driven by an explicit virtual-clock step over
//! the typed bus.
//!
//! Credentials live in the broker's settings capability: the three credential
//! settings are `keycard.masters`, `keycard.authorized` (read through
//! [`crate::store`]), and `keycard.phone-keys` (read through [`crate::phone`]).
//! A tap is a settings read; an add/remove is a settings write through the
//! broker.
//!
//! ```text
//! let mut svc = Service::new();
//! svc.start(&mut bus, &mut nfc, &mut led);
//! svc.advance_to(now_ms, &mut bus, &mut nfc, &mut led);
//! ```

use scootie_bus::broker::Val;
use scootie_bus::client::Op;
use scootie_bus::state_keys_capnp::StateKey;

use crate::bus::Bus;
use crate::device::{LedDevice, NfcDevice, Rgb, TagProtocol};
use crate::phone::{phone_fingerprint, PhoneError, PhoneStore, KEY_PHONES};
use crate::store::{Store, StoreError, KEY_AUTHORIZED, KEY_MASTERS};
use crate::uid::{normalize_uid, uid_from_bytes, MASTER_DISABLED};

/// How long the granted-authentication hash stays readable.
pub const AUTH_TTL_MS: u64 = 10_000;
/// LED flash duration (the "once" of a confirmation flash).
pub const FLASH_MS: u64 = 500;
/// RGB blink interval while master bootstrap waits for its card.
pub const BLINK_MS: u64 = 500;

/// The management-command queue name.
pub const COMMAND_QUEUE: &str = "scooter:keycard";
/// Queue poll budget per step. The broker's `deadline_ms == 0` means *block
/// forever*, not "poll", so a bounded 1 ms budget drains whatever is already
/// queued on each step.
pub const QUEUE_POLL_MS: u64 = 1;

/// The dashboard event stream and the retention bound of its topic.
pub const EVENTS_TOPIC: &str = "keycard:events";
pub const EVENT_MAX_LEN: u32 = 200;

/// SELECT the phone AID, Le = 0: `00 A4 04 00 08 F0 4C 53 43 4F 4F 54 01 00`.
/// The length byte is `len(AID)` (`0x08`).
const PHONE_SELECT_APDU: [u8; 14] = [
    0x00, 0xA4, 0x04, 0x00, 0x08, 0xF0, 0x4C, 0x53, 0x43, 0x4F, 0x4F, 0x54, 0x01, 0x00,
];
/// The proof request header; the 32-byte random challenge follows it.
const PHONE_CHALLENGE_HEADER: [u8; 5] = [0x80, 0x10, 0x00, 0x00, 0x20];

/// Credential sets the dashboard reads (replaced atomically on every snapshot).
pub const SET_AUTHORIZED: &str = "keycard:authorized";
pub const SET_MASTERS: &str = "keycard:masters";
pub const SET_PHONES: &str = "keycard:phones";

pub const FIELD_MASTER_COUNT: &str = "keycard-master-count";
pub const FIELD_AUTHORIZED_COUNT: &str = "keycard-authorized-count";
pub const FIELD_LAST_USED: &str = "keycard-last-used-uid";
pub const FIELD_LEARN_STATE: &str = "keycard-learn-state";
/// Settings overlay flag that suppresses first-boot bootstrap.
pub const SERVICE_MODE_FIELD: &str = "dashboard.service-mode-active";
pub const LEARN_STATE_IDLE: &str = "idle";

/// Learn-mode turn-signal indicators and the `ledcontrol.sh` linear on/off modes.
pub const LED_3: u8 = 3;
pub const LED_7: u8 = 7;
pub const LED_MODE_LINEAR_ON: u8 = 2;
pub const LED_MODE_LINEAR_OFF: u8 = 3;

/// The reader-unavailable fault (`keycard` group, code `1`).
pub const FAULT_GROUP: &str = "keycard";
pub const FAULT_NFC_UNAVAILABLE: &str = "1";

/// Re-open cadence while no reader answers. A board booted without a PN7150
/// (`/dev/pn5xx_i2c2` absent) used to try to open it on every tick — 50 times a
/// second — and each attempt made the driver power the chip's rails on and off.
/// The retry is therefore spread out: 1 s, doubling to 5 s, and one line on the
/// console per transition instead of one per attempt. The service's behaviour
/// with a reader present is untouched: the first successful open is immediate
/// (at start, and on the tick after a reader drops out), and a failed open only
/// delays the *next* attempt.
pub const OPEN_BACKOFF_MIN_MS: u64 = 1_000;
pub const OPEN_BACKOFF_MAX_MS: u64 = 5_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Idle,
    /// First boot: the next card presented becomes master.
    Bootstrap,
    /// A master tap (or `learn:start`) appends the session's cards to the
    /// authorized list.
    Learn,
    /// `learn:master:start`: the next fresh card is appended to the master
    /// list.
    MasterTeachIn,
}

/// What moved the service into or out of learn mode; the suffix of the
/// `mode-entered` / `mode-exited` events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    Card,
    Command,
    Bootstrap,
    TeachIn,
}

impl Trigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Trigger::Card => "card",
            Trigger::Command => "command",
            Trigger::Bootstrap => "bootstrap",
            Trigger::TeachIn => "teach-in",
        }
    }
}

/// Result of attempting a phone-application proof exchange with a detected tag.
enum PhoneProof {
    /// Not ISO-DEP, or the SELECT was answered but not with `90 00`: the tag
    /// is not a phone application and takes the ordinary card path.
    NotPhone,
    /// The phone path was entered and failed. `selected` distinguishes a
    /// SELECT that could not be exchanged (fallback to UID enrolment is
    /// allowed while a mode is armed) from a phone that failed after a
    /// successful SELECT (never a fallback).
    Failed { selected: bool },
    /// A verified 91-byte DER credential.
    Verified(Vec<u8>),
}

pub struct Service {
    store: Store,
    /// Cached broker credentials. Unavailable until the first healthy settings read.
    phones: PhoneStore,
    seen_phones: Option<String>,
    /// Simulation-only seed; a real broker value always takes precedence.
    injected_phones: bool,
    /// Last settings values this service observed, so an external write is seen
    /// and its own writes are not re-read.
    seen: Option<(String, String)>,
    mode: Mode,
    /// Cards queued during the current learn session.
    learned: Vec<String>,
    /// Phone keys queued during the current learn session, committed on exit.
    learned_phones: Vec<Vec<u8>>,
    /// First-tap random UID (`0x08` 4-byte ISO 14443-3 ID) awaiting a matching
    /// repeat tap during the current enrollment mode. Cleared on mode change.
    random_uid_pending: Option<String>,
    /// UID in the field, so a present card is an arrival exactly once.
    current: Option<String>,
    /// Successful taps this process has granted. Published as `tap`, so a tap
    /// inside the authentication TTL is still a distinct bus value: the
    /// authentication field itself stays the constant `passed` (L4).
    tap_seq: u64,
    now: u64,
    /// When the confirmation flash turns the LED off.
    flash_off_at: Option<u64>,
    /// When a two-step flash (learn tap: green → amber) restores its colour.
    flash_restore_at: Option<(u64, Rgb)>,
    /// When the granted-authentication hash clears.
    auth_clear_at: Option<u64>,
    reader_up: bool,
    fault_active: bool,
    /// Virtual-clock time of the next open attempt while the reader is down.
    next_open_at: u64,
    /// Current gap between open attempts, `OPEN_BACKOFF_MIN_MS`..`MAX`.
    open_backoff_ms: u64,
}

impl Default for Service {
    fn default() -> Self {
        Service::new()
    }
}

impl Service {
    pub fn new() -> Service {
        Service {
            store: Store::default(),
            phones: PhoneStore::unavailable("phone settings not loaded"),
            seen_phones: None,
            injected_phones: false,
            seen: None,
            mode: Mode::Idle,
            learned: Vec::new(),
            learned_phones: Vec::new(),
            random_uid_pending: None,
            current: None,
            tap_seq: 0,
            now: 0,
            flash_off_at: None,
            flash_restore_at: None,
            auth_clear_at: None,
            reader_up: false,
            fault_active: false,
            next_open_at: 0,
            open_backoff_ms: OPEN_BACKOFF_MIN_MS,
        }
    }

    /// Seed phone credentials for tests/harness. Production uses broker settings.
    pub fn with_phones(phones: PhoneStore) -> Service {
        let mut svc = Service::new();
        svc.phones = phones;
        svc.injected_phones = true;
        svc
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Whether the PN7150 reader is open (the bin keeps a 100 ms presence probe
    /// only while it is).
    pub fn reader_is_up(&self) -> bool {
        self.reader_up
    }

    /// Earliest armed LED/auth/reader-reopen deadline (idle-loop deadline).
    pub fn next_deadline(&self) -> Option<u64> {
        [
            self.flash_off_at,
            self.flash_restore_at.map(|(at, _)| at),
            self.auth_clear_at,
            (!self.reader_up).then_some(self.next_open_at),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Wire name of the current mode, used as the suffix of `wrong-mode:<mode>`.
    pub fn current_mode_name(&self) -> &'static str {
        match self.mode {
            Mode::Idle => "idle",
            Mode::Learn => "learn",
            Mode::Bootstrap => "master-bootstrap",
            Mode::MasterTeachIn => "master-teach-in",
        }
    }

    /// Open the reader and load the credential lists from settings.
    /// Cards are optional: an unprovisioned reader stays idle with the LED off
    /// instead of blinking in automatic first-boot bootstrap.
    pub fn start(&mut self, bus: &mut dyn Bus, nfc: &mut dyn NfcDevice, _led: &mut dyn LedDevice) {
        self.try_open_reader(bus, nfc, _led);
        self.sync_settings(bus);
        self.publish_snapshot(bus);
        self.publish_learn_state(bus, LEARN_STATE_IDLE);
    }

    /// Gate for first-boot bootstrap: only a factory-fresh reader bootstraps.
    /// With an authorized card or a phone credential enrolled, the next tap is
    /// an owner expecting to unlock (a master never unlocks); in service mode
    /// a technician is driving the vehicle over commands. An unreadable phone
    /// store is not factory-fresh either, so its temporary absence must not
    /// re-arm next-tap master bootstrap.
    #[cfg(test)]
    fn should_bootstrap(&self, bus: &mut dyn Bus) -> bool {
        // Ambient pairing state lives in the shared `system` hash, not in the
        // transient `keycard` auth hash; missing/corrupt persistence is not
        // evidence of a factory reset.
        let Ok(system) = bus.state_get(StateKey::System) else {
            return false;
        };
        if text_of(&system, "settings-store-health") != "healthy" {
            return false;
        }
        let Ok(settings) = bus.state_get(StateKey::Settings) else {
            return false;
        };
        // Even malformed nonempty credentials must never enable enrollment.
        if !text_of(&settings, KEY_MASTERS).trim().is_empty()
            || !text_of(&settings, KEY_AUTHORIZED).trim().is_empty()
            || !text_of(&settings, KEY_PHONES).trim().is_empty()
        {
            return false;
        }

        if self.store.has_master_on_file() {
            return false;
        }
        if let Err(err) = self.phones.health() {
            log::warn!(
                "scootie-keycard: phone credentials unavailable ({err}) - not entering master bootstrap"
            );
            return false;
        }
        if self.store.count() > 0 || !self.phones.list().is_empty() {
            log::info!(
                "scootie-keycard: no master stored, but unlocking credentials exist - not entering master bootstrap"
            );
            return false;
        }
        if Self::service_mode_active(bus) {
            log::info!(
                "scootie-keycard: no master stored, but service mode is active - not entering master bootstrap"
            );
            return false;
        }
        true
    }

    /// Returns whether service mode is active; a missing field or read error
    /// reads as inactive.
    #[cfg(test)]
    fn service_mode_active(bus: &mut dyn Bus) -> bool {
        let Ok(hash) = bus.state_get(StateKey::Settings) else {
            return false;
        };
        match hash.get(SERVICE_MODE_FIELD) {
            Some(Val::Bool(active)) => *active,
            Some(Val::Text(text)) => text == "true",
            _ => false,
        }
    }

    /// One explicit step. The scenario declares when time advances; this reads
    /// the credential lists, drains the command queue, polls the reader and
    /// services the flash/expiry timers.
    pub fn advance_to(
        &mut self,
        now: u64,
        bus: &mut dyn Bus,
        nfc: &mut dyn NfcDevice,
        led: &mut dyn LedDevice,
    ) {
        self.now = now;
        self.sync_settings(bus);
        self.drain_commands(bus, led);
        if !self.reader_up && self.now >= self.next_open_at {
            self.try_open_reader(bus, nfc, led);
        }
        if self.reader_up {
            self.poll_reader(bus, nfc, led);
        }
        self.timers(bus, led);
    }

    // ---------------------------------------------------------------- settings

    /// Read credential settings from the broker and rebuild caches when they
    /// change.
    fn sync_settings(&mut self, bus: &mut dyn Bus) {
        let Ok(system) = bus.state_get(StateKey::System) else {
            self.invalidate_credentials();
            return;
        };
        if text_of(&system, "settings-store-health") != "healthy" {
            self.invalidate_credentials();
            return;
        }
        let Ok(hash) = bus.state_get(StateKey::Settings) else {
            self.invalidate_credentials();
            return;
        };
        // Missing means empty on a new image. Malformed types/keys are faults,
        // never evidence that this is an unenrolled scooter.
        match hash.get(KEY_PHONES) {
            Some(Val::Text(raw)) => {
                if self.seen_phones.as_ref() != Some(raw) {
                    self.phones = PhoneStore::from_raw(raw);
                    self.seen_phones = Some(raw.clone());
                }
            }
            None | Some(Val::Absent) if !self.injected_phones => {
                self.phones = PhoneStore::in_memory();
                self.seen_phones = Some(String::new());
            }
            None | Some(Val::Absent) => {}
            _ => {
                self.phones = PhoneStore::unavailable("invalid phone settings value");
                self.seen_phones = None;
            }
        }
        let m = text_of(&hash, KEY_MASTERS);
        let a = text_of(&hash, KEY_AUTHORIZED);
        if self.seen.as_ref() != Some(&(m.clone(), a.clone())) {
            self.store = Store::from_raw(&m, &a);
            self.seen = Some((m, a));
        }
    }

    fn invalidate_credentials(&mut self) {
        self.store = Store::default();
        self.seen = None;
        self.phones = PhoneStore::unavailable("credential settings unavailable");
        self.seen_phones = None;
    }

    /// Persist the credential lists that changed via a broker settings write.
    /// Failed writes restore the last committed credential cache before
    /// reporting failure.
    fn persist(&mut self, bus: &mut dyn Bus) -> Result<(), String> {
        let m = self.store.masters_raw();
        let a = self.store.authorized_raw();
        let Some((prev_m, prev_a)) = self.seen.clone() else {
            self.store = Store::default();
            return Err("credential settings not loaded".into());
        };
        let mut fields: Vec<(String, Val)> = Vec::new();
        if m != prev_m {
            fields.push((KEY_MASTERS.to_string(), Val::Text(m.clone())));
        }
        if a != prev_a {
            fields.push((KEY_AUTHORIZED.to_string(), Val::Text(a.clone())));
        }
        if fields.is_empty() {
            return Ok(());
        }
        if let Err(error) = bus.state_push(StateKey::Settings, &fields) {
            self.store = Store::from_raw(&prev_m, &prev_a);
            return Err(error);
        }
        self.seen = Some((m, a));
        Ok(())
    }

    /// Stage a phone change, then expose it only after durable broker ACK.
    fn update_phones<T>(
        &mut self,
        bus: &mut dyn Bus,
        change: impl FnOnce(&mut PhoneStore) -> Result<T, PhoneError>,
    ) -> Result<T, String> {
        let mut next = self.phones.clone();
        let result = change(&mut next).map_err(|e| e.to_string())?;
        let raw = next.raw();
        if raw != self.phones.raw() {
            bus.state_push(StateKey::Settings, &[(KEY_PHONES.to_string(), Val::Text(raw.clone()))])?;
            self.seen_phones = Some(raw);
        }
        self.phones = next;
        Ok(result)
    }

    // ---------------------------------------------------------------- publish

    /// Fire-and-forget event publication: a subscriber that misses an event
    /// must not change what the vehicle does about the card in front of it.
    fn publish_event(&self, bus: &mut dyn Bus, payload: &str) {
        // Payload suffixes contain UIDs/fingerprints. Log only a fixed vocabulary.
        let (level, event) = event_log_summary(payload);
        log::log!(level, "keycard event: {event}");
        if let Err(err) = bus.topic_publish(EVENTS_TOPIC, payload.as_bytes(), EVENT_MAX_LEN) {
            log::warn!("scootie-keycard: failed to publish keycard event: {err}");
        }
    }

    fn publish_learn_state(&self, bus: &mut dyn Bus, state: &str) {
        log::info!("keycard mode: {state}");
        if let Err(err) = bus.state_push(
            StateKey::System,
            &[(FIELD_LEARN_STATE.to_string(), Val::Text(state.to_string()))],
        ) {
            log::warn!("scootie-keycard: failed to publish learn state {state}: {err}");
        }
    }

    fn set_last_used(&self, bus: &mut dyn Bus, uid: &str) {
        if let Err(err) = bus.state_push(
            StateKey::System,
            &[(FIELD_LAST_USED.to_string(), Val::Text(uid.to_string()))],
        ) {
            log::warn!("scootie-keycard: failed to publish last-used card: {err}");
        }
    }

    /// Replace the three dashboard sets and publish the ambient counts. The
    /// diff for all sets goes in one transaction, so readers never observe a
    /// half-replaced snapshot; empty lists simply add nothing.
    fn publish_snapshot(&mut self, bus: &mut dyn Bus) {
        let sets: [(&str, Vec<String>); 3] = [
            (SET_AUTHORIZED, self.store.authorized()),
            (SET_MASTERS, self.store.list_masters()),
            (SET_PHONES, self.phones.list()),
        ];
        let mut ops: Vec<Op> = Vec::new();
        for (name, members) in &sets {
            let Ok(current) = bus.set_all(name) else {
                continue;
            };
            for stale in current.iter().filter(|m| !members.contains(m)) {
                ops.push(Op::SetRemove(name.to_string(), stale.clone()));
            }
            for wanted in members.iter().filter(|m| !current.contains(m)) {
                ops.push(Op::SetAdd(name.to_string(), wanted.clone()));
            }
        }
        if !ops.is_empty() {
            if let Err(err) = bus.transaction(&ops) {
                log::warn!("scootie-keycard: failed to publish keycard sets: {err}");
            }
        }

        let counts = [
            (
                FIELD_MASTER_COUNT.to_string(),
                Val::Int(self.store.master_count() as i64),
            ),
            (
                FIELD_AUTHORIZED_COUNT.to_string(),
                Val::Int(self.store.count() as i64),
            ),
        ];
        if let Err(err) = bus.state_push(StateKey::System, &counts) {
            log::warn!("scootie-keycard: failed to publish keycard counts: {err}");
        }

        // A last-used card that is no longer authorized must not linger.
        if let Ok(hash) = bus.state_get(StateKey::System) {
            if let Some(Val::Text(uid)) = hash.get(FIELD_LAST_USED) {
                if !uid.is_empty() && !self.store.can_unlock(uid) {
                    let _ = bus.state_push(StateKey::System, &[(FIELD_LAST_USED.to_string(), Val::Absent)]);
                }
            }
        }
    }

    // ---------------------------------------------------------------- reader

    fn try_open_reader(
        &mut self,
        bus: &mut dyn Bus,
        nfc: &mut dyn NfcDevice,
        led: &mut dyn LedDevice,
    ) {
        match nfc.initialize() {
            Ok(()) => {
                if !self.reader_up && !self.fault_active { log::info!("PN7150 reader initialized"); }
                self.reader_up = true;
                self.next_open_at = 0;
                self.open_backoff_ms = OPEN_BACKOFF_MIN_MS;
                if self.fault_active {
                    log::info!("PN7150 reader recovered");
                    let _ = bus.fault_clear(FAULT_GROUP, FAULT_NFC_UNAVAILABLE);
                    self.fault_active = false;
                    led.stop_blink();
                    if matches!(self.mode, Mode::Bootstrap | Mode::MasterTeachIn) {
                        led.set_rgb(Rgb::Amber);
                        led.start_blink(BLINK_MS);
                    }
                }
            }
            Err(_) => {
                self.reader_down(bus, led);
                // The next attempt is already scheduled; widen the gap after
                // this one so a reader that never appears costs one open per
                // 5 s rather than one per tick.
                self.open_backoff_ms = (self.open_backoff_ms * 2).min(OPEN_BACKOFF_MAX_MS);
            }
        }
    }

    /// The reader is unavailable: raise the fault once and blink red until a
    /// later open succeeds. Called on a failed open and on a reader that drops
    /// out mid-poll; schedules the next open attempt with backoff.
    fn reader_down(&mut self, bus: &mut dyn Bus, led: &mut dyn LedDevice) {
        self.reader_up = false;
        self.next_open_at = self.now + self.open_backoff_ms;
        if self.fault_active {
            return;
        }
        log::warn!(
            "scootie-keycard: PN7150 reader unavailable; retrying every {} ms",
            self.open_backoff_ms
        );
        let _ = bus.fault_raise(
            FAULT_GROUP,
            FAULT_NFC_UNAVAILABLE,
            "PN7150 reader unavailable",
        );
        self.fault_active = true;
        led.set_rgb(Rgb::Red);
        led.start_blink(BLINK_MS);
    }

    fn poll_reader(&mut self, bus: &mut dyn Bus, nfc: &mut dyn NfcDevice, led: &mut dyn LedDevice) {
        let seen = match nfc.poll() {
            Ok(seen) => seen,
            Err(_) => {
                // The reader dropped out mid-poll: raise the fault and re-arm the
                // open retry. The next tick reinitialises.
                self.reader_down(bus, led);
                return;
            }
        };
        match seen {
            Some(tag) => {
                let uid = uid_from_bytes(&tag.uid);
                if self.current.as_deref() != Some(uid.as_str()) {
                    self.current = Some(uid.clone());
                    self.handle_detected_tag(&uid, tag.protocol, bus, nfc, led);
                }
            }
            None => self.current = None,
        }
    }

    // ---------------------------------------------------------------- taps

    /// Dispatch a detected tag: a known UID is handled as a card; an unknown
    /// ISO-DEP tag is offered to the phone application; everything else is a
    /// card.
    fn handle_detected_tag(
        &mut self,
        uid: &str,
        protocol: TagProtocol,
        bus: &mut dyn Bus,
        nfc: &mut dyn NfcDevice,
        led: &mut dyn LedDevice,
    ) {
        if self.store.is_known(uid) {
            self.handle_tap(uid, bus, led);
            return;
        }
        match self.read_phone_proof(protocol, nfc) {
            PhoneProof::NotPhone => self.handle_tap(uid, bus, led),
            PhoneProof::Verified(der) => self.handle_phone(&der, bus, led),
            PhoneProof::Failed { selected } => {
                if selected { log::warn!("authentication denied: phone proof failed"); }
                else { log::debug!("phone application unavailable on presented tag"); }
                if !selected && self.enrollment_mode() {
                    // A SELECT that could not be exchanged leaves a plain
                    // ISO-DEP card eligible for UID enrolment.
                    self.handle_tap(uid, bus, led);
                    return;
                }
                if selected && self.enrollment_mode() {
                    self.publish_event(bus, "phone-rejected");
                }
                self.flash(Rgb::Red, led);
            }
        }
    }

    /// Whether a mode is armed that may enrol an unknown tag. A phone can never
    /// become a master, but bootstrap/teach-in still report `phone-rejected`.
    fn enrollment_mode(&self) -> bool {
        matches!(
            self.mode,
            Mode::Learn | Mode::Bootstrap | Mode::MasterTeachIn
        )
    }

    /// Attempt the phone-unlock proof: only an ISO-DEP tag is asked, only an
    /// exact `90 00` SELECT starts the proof, and only a verified response
    /// yields a credential.
    fn read_phone_proof(&mut self, protocol: TagProtocol, nfc: &mut dyn NfcDevice) -> PhoneProof {
        use crate::phone::{random_challenge, verify_phone_response};

        if protocol != TagProtocol::IsoDep {
            return PhoneProof::NotPhone;
        }
        match nfc.exchange_apdu(&PHONE_SELECT_APDU) {
            Ok(resp) if resp.as_slice() == [0x90, 0x00] => {}
            Ok(_) => return PhoneProof::NotPhone,
            Err(_) => return PhoneProof::Failed { selected: false },
        }
        let Ok(challenge) = random_challenge() else {
            return PhoneProof::Failed { selected: true };
        };
        let mut apdu = Vec::with_capacity(PHONE_CHALLENGE_HEADER.len() + challenge.len());
        apdu.extend_from_slice(&PHONE_CHALLENGE_HEADER);
        apdu.extend_from_slice(&challenge);
        let Ok(resp) = nfc.exchange_apdu(&apdu) else {
            return PhoneProof::Failed { selected: true };
        };
        match verify_phone_response(&resp, &challenge) {
            Ok(der) => PhoneProof::Verified(der.to_vec()),
            Err(_) => PhoneProof::Failed { selected: true },
        }
    }

    /// Handle a verified phone proof: store health gates phone auth before any
    /// mode-specific outcome is considered.
    fn handle_phone(&mut self, der: &[u8], bus: &mut dyn Bus, led: &mut dyn LedDevice) {
        if self.phones.health().is_err() {
            log::warn!("scootie-keycard: phone credentials unavailable");
            if self.enrollment_mode() {
                self.publish_event(bus, "phone-error");
            }
            self.flash(Rgb::Red, led);
            return;
        }
        let fp = phone_fingerprint(der);
        match self.mode {
            Mode::Bootstrap | Mode::MasterTeachIn => {
                self.publish_event(bus, "phone-rejected");
                self.flash(Rgb::Red, led);
            }
            Mode::Learn => {
                let pending = self
                    .learned_phones
                    .iter()
                    .any(|p| phone_fingerprint(p) == fp);
                if self.phones.has(der) || pending {
                    self.publish_event(bus, &format!("phone-duplicate:{fp}"));
                    self.flash(Rgb::Red, led);
                    return;
                }
                self.learned_phones.push(der.to_vec());
                led.set_rgb(Rgb::Amber);
                self.publish_event(bus, &format!("phone-learned:{fp}"));
            }
            Mode::Idle => {
                if !self.phones.has(der) {
                    log::info!("authentication denied: unregistered phone");
                    self.flash(Rgb::Red, led);
                    return;
                }
                self.grant_access(&format!("PHONE-{fp}"), bus, led);
            }
        }
    }

    fn handle_tap(&mut self, uid: &str, bus: &mut dyn Bus, led: &mut dyn LedDevice) {
        led.set_rgb(Rgb::Amber);
        match self.mode {
            Mode::Bootstrap => self.bootstrap_master(uid, bus, led),
            Mode::MasterTeachIn => self.teach_in_master(uid, bus, led),
            Mode::Learn => {
                if self.store.is_master(uid) {
                    self.exit_learn(bus, led, Trigger::Card);
                } else {
                    self.learn_uid(uid, bus, led);
                }
            }
            Mode::Idle => {
                if self.store.is_master(uid) {
                    self.enter_learn(bus, led, Trigger::Card);
                } else if self.store.can_unlock(uid) {
                    self.grant_access(uid, bus, led);
                } else {
                    log::info!("authentication denied: unregistered card");
                    self.flash(Rgb::Red, led);
                }
            }
        }
    }

    /// Authorized tap: publish the transient authentication hash, then flash green.
    ///
    /// `tap` is a strictly increasing per-process counter. Because the
    /// `authentication` field is always `"passed"`, the counter ensures a
    /// second tap within the 10 s TTL is still a distinct bus delta.
    fn grant_access(&mut self, uid: &str, bus: &mut dyn Bus, led: &mut dyn LedDevice) {
        self.tap_seq += 1;
        let published = bus.state_push(
            StateKey::Keycard,
            &[
                (
                    "authentication".to_string(),
                    Val::Text("passed".to_string()),
                ),
                ("type".to_string(), Val::Text("scooter".to_string())),
                ("uid".to_string(), Val::Text(uid.to_string())),
                ("tap".to_string(), Val::Int(self.tap_seq as i64)),
            ],
        );
        if published.is_err() { log::error!("authentication accepted but publication failed"); }
        // A phone grants as `PHONE-<fp>`, which is not an authorized card UID:
        // only physical authorized cards write `keycard-last-used-uid`.
        if self.store.can_unlock(uid) {
            self.set_last_used(bus, uid);
        }
        self.publish_event(bus, &format!("access-granted:{uid}"));
        self.auth_clear_at = Some(self.now + AUTH_TTL_MS);
        self.flash(Rgb::Green, led);
    }

    /// Guard enrollment against random UIDs: a 4-byte ISO 14443-3 random UID
    /// (`08xxxxxx`) is discarded with a warning event the first time.
    /// Presenting the exact same UID a second time in the same enrollment mode
    /// accepts it, so a non-standard static card can still be enrolled while an
    /// ever-changing phone random UID never can.
    fn accept_enrollment_uid(
        &mut self,
        uid: &str,
        bus: &mut dyn Bus,
        led: &mut dyn LedDevice,
    ) -> bool {
        let upper = uid.to_ascii_uppercase();
        if !crate::uid::is_random_uid(&upper) {
            return true;
        }
        if self.random_uid_pending.as_deref() == Some(upper.as_str()) {
            self.random_uid_pending = None;
            return true;
        }
        self.random_uid_pending = Some(upper.clone());
        log::warn!("scootie-keycard: random UID discarded; present the same ID again to enroll it");
        self.flash(Rgb::Red, led);
        self.publish_event(bus, &format!("card-random-id:{upper}"));
        false
    }

    #[cfg(test)]
    fn enter_bootstrap(&mut self, bus: &mut dyn Bus, led: &mut dyn LedDevice) {
        self.mode = Mode::Bootstrap;
        self.random_uid_pending = None;
        led.start_blink(BLINK_MS);
        self.publish_learn_state(bus, "master-bootstrap");
        self.publish_event(bus, "mode-entered:master-bootstrap:boot");
    }

    /// Leave bootstrap without writing anything. Idempotent, so a blind
    /// `learn:master:stop` is harmless.
    fn cancel_bootstrap(&mut self, bus: &mut dyn Bus, led: &mut dyn LedDevice, trigger: Trigger) {
        if self.mode != Mode::Bootstrap {
            return;
        }
        self.mode = Mode::Idle;
        self.random_uid_pending = None;
        led.stop_blink();
        led.set_rgb(Rgb::Off);
        self.publish_learn_state(bus, LEARN_STATE_IDLE);
        self.publish_event(
            bus,
            &format!("mode-exited:master-bootstrap:{}", trigger.as_str()),
        );
    }

    /// First-boot master bootstrap: the first card becomes master and bootstrap
    /// ends with a confirmation flash. A failed settings write reports the tap
    /// and leaves the mode armed. `set_master` replaces only the master list,
    /// so authorized cards survive.
    fn bootstrap_master(&mut self, uid: &str, bus: &mut dyn Bus, led: &mut dyn LedDevice) {
        if !self.accept_enrollment_uid(uid, bus, led) {
            return;
        }
        if self.store.set_master(uid).is_err() {
            self.publish_event(bus, &format!("rejected:already-authorized:{uid}"));
            self.flash(Rgb::Red, led);
            return;
        }
        if self.persist(bus).is_err() {
            self.publish_event(bus, &format!("error:save-failed:{uid}"));
            self.flash(Rgb::Red, led);
            return;
        }
        self.publish_snapshot(bus);
        self.mode = Mode::Idle;
        self.random_uid_pending = None;
        self.publish_learn_state(bus, LEARN_STATE_IDLE);
        led.stop_blink();
        self.flash(Rgb::Amber, led);
        self.publish_event(
            bus,
            &format!("master-added:{uid}:{}", Trigger::Bootstrap.as_str()),
        );
        self.publish_event(
            bus,
            &format!("mode-exited:master-bootstrap:{}", Trigger::Card.as_str()),
        );
    }

    /// Command-driven counterpart to bootstrap: blinks like bootstrap, but
    /// appends the presented card via `add_master`.
    fn enter_master_teach_in(&mut self, bus: &mut dyn Bus, led: &mut dyn LedDevice) {
        self.mode = Mode::MasterTeachIn;
        self.random_uid_pending = None;
        led.start_blink(BLINK_MS);
        self.publish_learn_state(bus, "master-teach-in");
        self.publish_event(bus, "mode-entered:master");
    }

    /// Exit master teach-in mode back to idle.
    fn exit_master_teach_in(&mut self, bus: &mut dyn Bus, led: &mut dyn LedDevice) {
        self.mode = Mode::Idle;
        self.random_uid_pending = None;
        led.stop_blink();
        self.publish_learn_state(bus, LEARN_STATE_IDLE);
        self.publish_event(bus, "mode-exited:master");
    }

    /// Enrol a master card in teach-in mode: a UID known in either role is
    /// rejected; a fresh one is appended and ends the mode. The authorized
    /// list is never touched.
    fn teach_in_master(&mut self, uid: &str, bus: &mut dyn Bus, led: &mut dyn LedDevice) {
        if self.store.is_known(uid) {
            self.publish_event(bus, &format!("rejected:already-authorized:{uid}"));
            self.flash(Rgb::Red, led);
            return;
        }
        if !self.accept_enrollment_uid(uid, bus, led) {
            return;
        }
        match self.store.add_master(uid) {
            Ok(true) => {}
            Ok(false) => {
                // Race: known since the check above. Still a duplicate.
                self.publish_event(bus, &format!("rejected:already-authorized:{uid}"));
                self.flash(Rgb::Red, led);
                return;
            }
            Err(_) => {
                self.publish_event(bus, &format!("error:save-failed:{uid}"));
                self.flash(Rgb::Red, led);
                return;
            }
        }
        if self.persist(bus).is_err() {
            self.publish_event(bus, &format!("error:save-failed:{uid}"));
            self.flash(Rgb::Red, led);
            return;
        }
        self.publish_snapshot(bus);
        self.mode = Mode::Idle;
        self.random_uid_pending = None;
        self.publish_learn_state(bus, LEARN_STATE_IDLE);
        led.stop_blink();
        self.flash(Rgb::Amber, led);
        // `master-learned` is what the installer matches on; `master-added` is
        // the same fact in the vocabulary every other path uses.
        self.publish_event(bus, &format!("master-learned:{uid}"));
        self.publish_event(
            bus,
            &format!("master-added:{uid}:{}", Trigger::TeachIn.as_str()),
        );
        self.publish_event(bus, "mode-exited:master");
    }

    fn enter_learn(&mut self, bus: &mut dyn Bus, led: &mut dyn LedDevice, trigger: Trigger) {
        self.mode = Mode::Learn;
        self.random_uid_pending = None;
        self.learned.clear();
        self.learned_phones.clear();
        led.pattern(LED_3, LED_MODE_LINEAR_ON);
        led.pattern(LED_7, LED_MODE_LINEAR_ON);
        self.publish_learn_state(bus, "learn");
        self.publish_event(bus, &format!("mode-entered:learn:{}", trigger.as_str()));
    }

    /// Commit the learn session: phones first, then queued cards are appended
    /// to the authorized list (never replaced). Publishes a snapshot once per
    /// committed phone and once for the cards only when at least one was added;
    /// a failed write logs and flashes red without publishing a snapshot.
    fn exit_learn(&mut self, bus: &mut dyn Bus, led: &mut dyn LedDevice, trigger: Trigger) {
        // The tap handler left the LED amber for the session; clear it before
        // any branch decides whether to flash.
        self.flash_restore_at = None;
        led.pattern(LED_3, LED_MODE_LINEAR_OFF);
        led.pattern(LED_7, LED_MODE_LINEAR_OFF);
        led.set_rgb(Rgb::Off);

        for der in std::mem::take(&mut self.learned_phones) {
            match self.update_phones(bus, |phones| phones.add(&der)) {
                Ok(()) => {
                    self.publish_snapshot(bus);
                    self.publish_event(bus, &format!("phone-added:{}", phone_fingerprint(&der)));
                }
                Err(err) => {
                    // Report the failure and keep committing remaining items.
                    log::warn!("scootie-keycard: failed to save phone credential: {err}");
                    self.flash(Rgb::Red, led);
                }
            }
        }

        let mut added = 0;
        let mut save_failed = false;
        if !self.learned.is_empty() {
            match self.store.append_authorized(&self.learned) {
                Ok(n) => {
                    added = n;
                    if self.persist(bus).is_err() {
                        save_failed = true;
                        self.flash(Rgb::Red, led);
                    }
                }
                Err(err) => {
                    log::warn!("scootie-keycard: failed to append learned cards: {err:?}");
                    save_failed = true;
                    self.flash(Rgb::Red, led);
                }
            }
        }

        if !save_failed && added > 0 {
            self.publish_snapshot(bus);
            self.flash(Rgb::Amber, led);
        }

        if save_failed { log::error!("keycard enrollment commit failed"); }
        else { log::info!("keycard enrollment committed: {added} cards added"); }
        self.learned.clear();
        self.random_uid_pending = None;
        self.mode = Mode::Idle;
        self.publish_learn_state(bus, LEARN_STATE_IDLE);
        self.publish_event(bus, &format!("mode-exited:learn:{}", trigger.as_str()));
    }

    fn learn_uid(&mut self, uid: &str, bus: &mut dyn Bus, led: &mut dyn LedDevice) {
        if self.store.is_known(uid) || self.learned.iter().any(|u| u == uid) {
            self.flash(Rgb::Red, led);
            self.publish_event(bus, &format!("card-duplicate:{uid}"));
            return;
        }
        let Ok(u) = crate::uid::normalize_uid(uid) else {
            self.flash(Rgb::Red, led);
            return;
        };
        if !self.accept_enrollment_uid(&u, bus, led) {
            return;
        }
        self.learned.push(u.clone());
        self.flash_then(Rgb::Green, Rgb::Amber, led);
        self.publish_event(bus, &format!("card-learned:{u}"));
    }

    // ---------------------------------------------------------------- commands

    fn drain_commands(&mut self, bus: &mut dyn Bus, led: &mut dyn LedDevice) {
        while let Ok(Some(payload)) = bus.queue_receive(COMMAND_QUEUE, QUEUE_POLL_MS) {
            let cmd = String::from_utf8_lossy(&payload).trim().to_string();
            if cmd.is_empty() {
                continue;
            }
            self.handle_command(&cmd, bus, led);
        }
    }

    /// Dispatch a management command: exact tokens first, then prefix arms.
    fn handle_command(&mut self, cmd: &str, bus: &mut dyn Bus, led: &mut dyn LedDevice) {
        match cmd {
            "list" => {
                let cards = self.store.authorized();
                self.respond_list("card", &cards, bus);
            }
            "count" => self.publish_result(&format!("count:{}", self.store.count()), bus),
            "master:list" => {
                let masters = self.store.list_masters();
                self.respond_list("master", &masters, bus);
            }
            "phone:list" => {
                if self.phones.health().is_err() {
                    self.publish_error("save-failed", "error:save failed", bus);
                } else {
                    let phones = self.phones.list();
                    self.respond_list("phone", &phones, bus);
                }
            }
            "master:clear" => self.command_master_clear(bus),
            "master:bootstrap-cancel" => {
                self.cancel_bootstrap(bus, led, Trigger::Command);
                self.publish_ok(bus);
            }
            "learn:start" => match self.mode {
                Mode::Learn => {
                    self.publish_error("wrong-mode:learn", "error:already in learn mode", bus)
                }
                Mode::MasterTeachIn => self.publish_mode_error("error:in master teach-in", bus),
                _ => {
                    // A command supersedes the bootstrap: it answered the
                    // question the bootstrap was waiting on.
                    self.cancel_bootstrap(bus, led, Trigger::Command);
                    self.enter_learn(bus, led, Trigger::Command);
                    self.publish_ok(bus);
                }
            },
            "learn:stop" => {
                if self.mode != Mode::Learn {
                    self.publish_mode_error("error:not in learn mode", bus);
                } else {
                    self.exit_learn(bus, led, Trigger::Command);
                    self.publish_ok(bus);
                }
            }
            // A command supersedes bootstrap; an already-armed enrollment mode
            // reports an error instead of restarting.
            "learn:master:start" => match self.mode {
                Mode::Learn => self.publish_mode_error("error:in learn mode", bus),
                Mode::MasterTeachIn => {
                    self.publish_mode_error("error:already in master teach-in", bus)
                }
                _ => {
                    self.cancel_bootstrap(bus, led, Trigger::Command);
                    self.enter_master_teach_in(bus, led);
                    self.publish_ok(bus);
                }
            },
            // The installer sends this blind after a service start, so it ends
            // bootstrap too even though bootstrap is not "teach-in".
            "learn:master:stop" => match self.mode {
                Mode::MasterTeachIn => {
                    self.exit_master_teach_in(bus, led);
                    self.publish_ok(bus);
                }
                Mode::Bootstrap => {
                    self.cancel_bootstrap(bus, led, Trigger::Command);
                    self.publish_ok(bus);
                }
                _ => self.publish_mode_error("error:not in master teach-in", bus),
            },
            "reset" => self.command_reset(bus, led),
            _ => {
                if let Some(arg) = cmd.strip_prefix("phone:remove:") {
                    self.command_phone_remove(arg, bus);
                } else if let Some(uid) = cmd.strip_prefix("add:") {
                    self.command_add(uid, bus);
                } else if let Some(arg) = cmd.strip_prefix("remove:") {
                    let (uid, force) = parse_remove_arg(arg);
                    self.command_remove(uid, force, bus);
                } else if let Some(uid) = cmd.strip_prefix("master:add:") {
                    self.command_master_add(uid, bus, led);
                } else if let Some(uid) = cmd.strip_prefix("master:remove:") {
                    self.command_master_remove(uid, bus);
                } else if let Some(uid) = cmd.strip_prefix("set-master:") {
                    self.command_set_master(uid, bus, led);
                } else {
                    self.publish_error("unknown-command", "error:unknown command", bus);
                }
            }
        }
    }

    /// Publish a list response: the count first, then one result per entry.
    fn respond_list(&mut self, kind: &str, items: &[String], bus: &mut dyn Bus) {
        self.publish_result(&format!("count:{}", items.len()), bus);
        for item in items {
            self.publish_result(&format!("{kind}:{item}"), bus);
        }
    }

    fn command_add(&mut self, uid: &str, bus: &mut dyn Bus) {
        match self.store.add_authorized(uid) {
            Ok(true) => {
                if self.persist(bus).is_err() {
                    self.publish_error("save-failed", "error:save failed", bus);
                    return;
                }
                let normalized = normalize_uid(uid).unwrap_or_default();
                self.publish_snapshot(bus);
                self.publish_event(bus, &format!("card-added:{normalized}:command"));
                self.publish_ok(bus);
            }
            Ok(false) => {
                if self.store.is_master(uid) {
                    self.publish_error(
                        "already-registered",
                        "error:already registered as a master",
                        bus,
                    );
                } else {
                    self.publish_error("already-authorized", "error:already authorized", bus);
                }
            }
            Err(err) => self.publish_store_error(err, bus),
        }
    }

    fn command_remove(&mut self, uid: &str, force: bool, bus: &mut dyn Bus) {
        match self.store.remove_authorized_with_force(uid, force) {
            Ok(true) => {
                if self.persist(bus).is_err() {
                    self.publish_error("save-failed", "error:save failed", bus);
                    return;
                }
                let normalized = normalize_uid(uid).unwrap_or_default();
                self.publish_snapshot(bus);
                self.publish_event(bus, &format!("card-removed:{normalized}:command"));
                self.publish_ok(bus);
            }
            Ok(false) => self.publish_error("not-found", "error:not found", bus),
            Err(err) => self.publish_store_error(err, bus),
        }
    }

    fn command_master_add(&mut self, uid: &str, bus: &mut dyn Bus, led: &mut dyn LedDevice) {
        match self.store.add_master(uid) {
            Ok(true) => {
                if self.persist(bus).is_err() {
                    self.publish_error("save-failed", "error:save failed", bus);
                    return;
                }
                let normalized = normalize_uid(uid).unwrap_or_default();
                self.cancel_bootstrap(bus, led, Trigger::Command);
                self.publish_snapshot(bus);
                self.publish_event(bus, &format!("master-added:{normalized}:command"));
                self.publish_ok(bus);
            }
            Ok(false) => self.publish_error(
                "already-registered",
                "error:already registered as a master",
                bus,
            ),
            Err(err) => self.publish_store_error(err, bus),
        }
    }

    fn command_master_remove(&mut self, uid: &str, bus: &mut dyn Bus) {
        // Normalize first and report any UID validation error.
        if let Err(err) = normalize_uid(uid) {
            self.publish_store_error(err.into(), bus);
            return;
        }
        if !self.store.remove_master(uid) {
            self.publish_error("not-found", "error:not found", bus);
            return;
        }
        if self.persist(bus).is_err() {
            self.publish_error("save-failed", "error:save failed", bus);
            return;
        }
        let normalized = normalize_uid(uid).unwrap_or_default();
        self.publish_snapshot(bus);
        self.publish_event(bus, &format!("master-removed:{normalized}:command"));
        self.publish_ok(bus);
    }

    fn command_master_clear(&mut self, bus: &mut dyn Bus) {
        self.store.clear_masters();
        if self.persist(bus).is_err() {
            self.publish_error("save-failed", "error:save failed", bus);
            return;
        }
        self.publish_snapshot(bus);
        self.publish_event(bus, "masters-cleared");
        self.publish_ok(bus);
    }

    fn command_set_master(&mut self, uid: &str, bus: &mut dyn Bus, led: &mut dyn LedDevice) {
        match self.store.set_master(uid) {
            Ok(()) => {
                if self.persist(bus).is_err() {
                    self.publish_error("save-failed", "error:save failed", bus);
                    return;
                }
                let normalized = normalize_uid(uid).unwrap_or_default();
                self.cancel_bootstrap(bus, led, Trigger::Command);
                self.publish_snapshot(bus);
                if normalized == MASTER_DISABLED {
                    self.publish_event(bus, "masters-cleared");
                } else {
                    self.publish_event(bus, &format!("master-added:{normalized}:command"));
                }
                self.publish_ok(bus);
            }
            Err(err) => self.publish_store_error(err, bus),
        }
    }

    fn command_phone_remove(&mut self, arg: &str, bus: &mut dyn Bus) {
        let (id, force) = parse_remove_arg(arg);
        if self.phones.health().is_err() {
            self.publish_error("save-failed", "error:save failed", bus);
            return;
        }
        let upper = id.to_uppercase();
        let phones = self.phones.list();
        if !phones.contains(&upper) {
            self.publish_error("not-found", "error:not found", bus);
        } else if !force && phones.len() == 1 && self.store.count() == 0 {
            self.publish_error(
                "last-credential",
                "error:cannot remove last authorized card",
                bus,
            );
        } else {
            match self.update_phones(bus, |phones| phones.remove(id)) {
                Ok(true) => {
                    self.publish_snapshot(bus);
                    self.publish_event(bus, &format!("phone-removed:{upper}"));
                    self.publish_ok(bus);
                }
                Ok(false) => self.publish_error("not-found", "error:not found", bus),
                Err(_) => self.publish_error("save-failed", "error:save failed", bus),
            }
        }
    }

    /// Reset all credentials: leave every mode, revoke phones (a failure stops
    /// before wiping card lists), wipe both lists, snapshot and announce.
    fn command_reset(&mut self, bus: &mut dyn Bus, led: &mut dyn LedDevice) {
        if self.mode == Mode::MasterTeachIn {
            self.exit_master_teach_in(bus, led);
        }
        self.cancel_bootstrap(bus, led, Trigger::Command);
        if self.mode == Mode::Learn {
            // Nothing queued this session is committed.
            self.learned.clear();
            self.learned_phones.clear();
            self.random_uid_pending = None;
            self.flash_restore_at = None;
            led.pattern(LED_3, LED_MODE_LINEAR_OFF);
            led.pattern(LED_7, LED_MODE_LINEAR_OFF);
            led.set_rgb(Rgb::Off);
            self.mode = Mode::Idle;
            self.publish_event(
                bus,
                &format!("mode-exited:learn:{}", Trigger::Command.as_str()),
            );
        }
        if self.update_phones(bus, PhoneStore::clear).is_err() {
            self.flash(Rgb::Red, led);
            self.publish_error("save-failed", "error:save failed", bus);
            return;
        }
        self.store.reset_all();
        if self.persist(bus).is_err() {
            self.flash(Rgb::Red, led);
            self.publish_error("save-failed", "error:save failed", bus);
            return;
        }
        self.publish_snapshot(bus);
        self.publish_learn_state(bus, LEARN_STATE_IDLE);
        self.publish_event(bus, "reset");
        self.publish_ok(bus);
    }

    fn publish_store_error(&mut self, err: StoreError, bus: &mut dyn Bus) {
        let (code, prose) = store_error_parts(err);
        self.publish_error(code, prose, bus);
    }

    // ---------------------------------------------------------------- results

    fn publish_ok(&mut self, bus: &mut dyn Bus) {
        self.publish_result("ok", bus);
    }

    /// One write of the pair, so a stale code is never read as this command's.
    fn publish_result(&mut self, result: &str, bus: &mut dyn Bus) {
        let _ = bus.state_push(
            StateKey::Keycard,
            &[
                ("command-result".to_string(), Val::Text(result.to_string())),
                ("command-error".to_string(), Val::Text(String::new())),
            ],
        );
    }

    fn publish_error(&mut self, code: &str, prose: &str, bus: &mut dyn Bus) {
        log::warn!("keycard command rejected: {code}");
        let _ = bus.state_push(
            StateKey::Keycard,
            &[
                ("command-result".to_string(), Val::Text(prose.to_string())),
                ("command-error".to_string(), Val::Text(code.to_string())),
            ],
        );
    }

    /// Publish a mode-conflict error with code `wrong-mode:<current mode>`.
    fn publish_mode_error(&mut self, prose: &str, bus: &mut dyn Bus) {
        let code = format!("wrong-mode:{}", self.current_mode_name());
        self.publish_error(&code, prose, bus);
    }

    // ---------------------------------------------------------------- timers

    fn timers(&mut self, bus: &mut dyn Bus, led: &mut dyn LedDevice) {
        if let Some(t) = self.flash_off_at {
            if self.now >= t {
                led.set_rgb(Rgb::Off);
                self.flash_off_at = None;
            }
        }
        if let Some((t, color)) = self.flash_restore_at {
            if self.now >= t {
                led.set_rgb(color);
                self.flash_restore_at = None;
            }
        }
        if let Some(t) = self.auth_clear_at {
            if self.now >= t {
                // The granted-authentication hash expires ten seconds after
                // the tap on the service's monotonic clock.
                let _ = bus.state_push(
                    StateKey::Keycard,
                    &[
                        ("authentication".to_string(), Val::Absent),
                        ("type".to_string(), Val::Absent),
                        ("uid".to_string(), Val::Absent),
                    ],
                );
                self.auth_clear_at = None;
            }
        }
    }

    fn flash(&mut self, color: Rgb, led: &mut dyn LedDevice) {
        led.set_rgb(color);
        self.flash_off_at = Some(self.now + FLASH_MS);
    }

    /// Show `color`, then settle on `after` once `FLASH_MS` has passed (e.g.,
    /// a learn tap's green → amber transition).
    fn flash_then(&mut self, color: Rgb, after: Rgb, led: &mut dyn LedDevice) {
        led.set_rgb(color);
        self.flash_restore_at = Some((self.now + FLASH_MS, after));
    }
}

/// Map every store failure to its wire error code and message. The match is
/// exhaustive so a new variant cannot silently inherit `bad-uid`.
fn store_error_parts(err: StoreError) -> (&'static str, &'static str) {
    match err {
        StoreError::Empty => ("empty-uid", "error:empty uid"),
        StoreError::InvalidUid => ("bad-uid", "error:invalid uid"),
        StoreError::AlreadyRegistered => {
            ("already-registered", "error:already registered as a master")
        }
        StoreError::LastCredential => (
            "last-credential",
            "error:cannot remove last authorized card",
        ),
    }
}

/// Split a `remove:` argument: a trailing `:force` suffix is the force flag,
/// not part of the ID.
fn parse_remove_arg(arg: &str) -> (&str, bool) {
    match arg.strip_suffix(":force") {
        Some(uid) => (uid, true),
        None => (arg, false),
    }
}

#[cfg(test)]
#[path = "../tests/unit/service.rs"]
mod tests;

fn text_of(hash: &scootie_bus::broker::Hash, field: &str) -> String {
    match hash.get(field) {
        Some(Val::Text(t)) => t.clone(),
        Some(Val::Int(i)) => i.to_string(),
        Some(Val::Bool(b)) => b.to_string(),
        Some(Val::Float(f)) => f.to_string(),
        _ => String::new(),
    }
}

fn event_log_summary(payload: &str) -> (log::Level, &'static str) {
    use log::Level;
    let event = payload.split(':').next().unwrap_or("");
    let label = match event {
        "access-granted" => "authentication accepted",
        "mode-entered" => "enrollment entered",
        "mode-exited" => "enrollment exited",
        "master-added" | "master-learned" => "master enrolled",
        "master-removed" => "master removed",
        "masters-cleared" => "master list cleared",
        "card-learned" => "card queued for enrollment",
        "card-random-id" => "random UID card discarded",
        "card-added" => "card enrolled",
        "card-removed" => "card revoked",
        "card-duplicate" => "duplicate card rejected",
        "phone-duplicate" => "duplicate phone rejected",
        "phone-learned" => "phone queued for enrollment",
        "phone-added" => "phone enrolled",
        "phone-removed" => "phone revoked",
        "phone-rejected" | "rejected" => "enrollment rejected",
        "reset" => "credentials reset",
        "error" | "phone-error" => return (Level::Error, "credential operation failed"),
        _ => return (Level::Debug, "unclassified keycard event"),
    };
    (Level::Info, label)
}

#[cfg(test)]
#[path = "../tests/unit/service_logging_tests.rs"]
mod logging_tests;
