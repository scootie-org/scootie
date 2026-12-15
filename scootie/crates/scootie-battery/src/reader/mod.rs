//! One battery slot: its NFC reader, its `battery:N` state, and its
//! hierarchical state machine, driven by an explicit clock (virtual in
//! scenarios, monotonic completion time in production). Admission is shared
//! between independent reader workers.

mod engine;
mod faults;
mod fsm;
mod nfc;
mod policy;
mod publish;

use crate::admission::{Admission, SharedAdmission};
use crate::config::{LiveSettings, Role, ServiceConfig};
use crate::consts::{BmsState, T_CHECK_PRESENCE_POLL_MIN};
use crate::data::{BmsData, Sensors01Sample, TagFreshness};
use crate::device::{NfcDevice, NfcError};
use crate::faults::FaultManager;
use scootie_bus::broker::Val;
use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;
use std::collections::VecDeque;
use std::time::Instant;

pub use fsm::{next_latched_seatbox_closed, Ev, St};

/// Linux suspend-inclusive clock. A clock failure is fatal: preserving stale
/// admission evidence by falling back to MONOTONIC would be unsafe.
pub use scootie_bus::sys::boottime_ms;

#[derive(Clone, Copy)]
enum PhysicalClock {
    Monotonic(Instant),
    BootTime(u64),
}

impl PhysicalClock {
    fn elapsed_at(self, boot_now: u64) -> u64 {
        match self {
            Self::Monotonic(origin) => origin.elapsed().as_millis() as u64,
            Self::BootTime(origin) => boot_now.saturating_sub(origin),
        }
    }

    fn elapsed(self) -> u64 {
        self.elapsed_at(boottime_ms())
    }
}

// ------------------------------------------------------------------- vehicle

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VehicleState {
    Standby,
    Parked,
    ReadyToDrive,
    WaitingSeatbox,
    ShuttingDown,
    WaitingHibernation,
    WaitingHibernationAdvanced,
    WaitingHibernationSeatbox,
    WaitingHibernationConfirm,
    Other,
}

impl VehicleState {
    pub fn from_wire(s: &str) -> VehicleState {
        match s {
            "stand-by" => VehicleState::Standby,
            "parked" => VehicleState::Parked,
            "ready-to-drive" => VehicleState::ReadyToDrive,
            "waiting-seatbox" => VehicleState::WaitingSeatbox,
            "shutting-down" => VehicleState::ShuttingDown,
            "waiting-hibernation" => VehicleState::WaitingHibernation,
            "waiting-hibernation-advanced" => VehicleState::WaitingHibernationAdvanced,
            "waiting-hibernation-seatbox" => VehicleState::WaitingHibernationSeatbox,
            "waiting-hibernation-confirm" => VehicleState::WaitingHibernationConfirm,
            _ => VehicleState::Other,
        }
    }
}

// -------------------------------------------------------------------- timers

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tk {
    State,
    LastCmd,
    OnOff,
    Off,
    Opened,
    InsertedOpen,
    Heartbeat,
    Confirm,
    AbsentPoll,
    PresencePoll,
    AdmissionPoll,
}

#[derive(Clone, Copy, Debug)]
struct Timer {
    at: u64,
    seq: u64,
    kind: Tk,
    ev: Option<Ev>,
}

// -------------------------------------------------------------------- reader

pub struct Reader {
    pub index: usize,
    pub role: Role,
    pub enabled: bool,
    now: u64,
    clock: Option<PhysicalClock>,
    admission: SharedAdmission,

    st: St,
    queue: VecDeque<Ev>,
    just_inserted: bool,
    just_opened: bool,
    consecutive_read_failures: u32,

    data: BmsData,
    prev_data: BmsData,
    /// Whether the last status read decoded a state word from a full STATUS1
    /// block.
    last_state_decoded: bool,

    vehicle_state: VehicleState,
    seatbox_closed: bool,
    latched_seatbox_closed: bool,
    init_vehicle: bool,
    init_seatbox: bool,
    init_complete_sent: bool,

    fresh: TagFreshness,
    last_good: Sensors01Sample,
    last_good_time_ms: u64,

    faults: FaultManager,
    nfc_reader_error_raised: bool,

    current_tag_uid: Option<Vec<u8>>,
    prev_tag_present: bool,
    tags_discovered: bool,
    /// Discovery has been started on the HAL and not yet stopped.
    discovering: bool,
    /// This reader holds a member in `power:inhibits`.
    inhibitor_held: bool,

    comms_fault_count: u32,
    logged_nfc_error: Option<NfcError>,
    logged_admission: Option<&'static str>,
    last_cmd_time_ms: u64,

    timers: Vec<Timer>,
    next_seq: u64,
    presence_backoff: u64,
    /// Last fault-32 criteria value reported from `CondStateOk`.
    last_cond_state_fault: Option<bool>,
    /// Whether `SendClosed` succeeded in the current `HeartbeatActions` cycle.
    closed_cmd_ok: bool,
    /// Consecutive `SendClosed` write retries in the current cycle.
    closed_cmd_retries: u32,
    /// One-shot follow-up heartbeat pending after waking an asleep/unknown pack
    /// with the seatbox closed.
    closed_wake_followup: bool,
    published_power_off: Option<bool>,
    published_generation: u64,
}

/// Everything a reader touches besides itself.
pub struct Env<'a> {
    pub bus: &'a mut Client,
    pub dev: &'a mut dyn NfcDevice,
    pub cfg: &'a ServiceConfig,
    pub live: &'a LiveSettings,
}

impl Reader {
    pub fn new(index: usize, role: Role, enabled: bool, now: u64) -> Reader {
        let admission = Admission::new();
        admission.lock().configure(index, role == Role::Active);
        Reader {
            index,
            role,
            enabled,
            now,
            clock: None,
            admission,
            st: St::Init,
            queue: VecDeque::new(),
            just_inserted: false,
            just_opened: false,
            consecutive_read_failures: 0,
            data: BmsData::default(),
            prev_data: BmsData::default(),
            last_state_decoded: false,
            vehicle_state: VehicleState::Standby,
            seatbox_closed: false,
            latched_seatbox_closed: false,
            init_vehicle: false,
            init_seatbox: false,
            init_complete_sent: false,
            fresh: TagFreshness::default(),
            last_good: Sensors01Sample::default(),
            last_good_time_ms: 0,
            faults: FaultManager::new(),
            nfc_reader_error_raised: false,
            current_tag_uid: None,
            prev_tag_present: false,
            tags_discovered: false,
            discovering: false,
            inhibitor_held: false,
            comms_fault_count: 0,
            logged_nfc_error: None,
            logged_admission: None,
            last_cmd_time_ms: 0,
            timers: Vec::new(),
            next_seq: 0,
            presence_backoff: T_CHECK_PRESENCE_POLL_MIN,
            last_cond_state_fault: None,
            closed_cmd_ok: false,
            closed_cmd_retries: 0,
            closed_wake_followup: false,
            published_power_off: None,
            published_generation: 0,
        }
    }

    /// Production readers share the admission decision, but never their I/O.
    pub fn share_admission(&mut self, admission: SharedAdmission) {
        admission
            .lock()
            .configure(self.index, self.role == Role::Active);
        self.admission = admission;
    }

    /// Wall-clock I/O tests use an Instant. Production uses `use_boottime` so
    /// freshness and stable sample history age while the CPU is suspended.
    pub fn use_realtime(&mut self, origin: Instant) {
        self.clock = Some(PhysicalClock::Monotonic(origin));
        self.sync_now();
    }

    /// Every production worker and its scheduler share this BOOTTIME origin.
    pub fn use_boottime(&mut self, origin: u64) {
        self.clock = Some(PhysicalClock::BootTime(origin));
        self.sync_now();
    }

    fn sync_now(&mut self) {
        if let Some(origin) = self.clock {
            self.now = self.now.max(origin.elapsed());
        }
    }

    pub fn coordinate_dual(&mut self, enabled: bool) {
        self.sync_now();
        self.admission.lock().dual(enabled);
        // Turning dual mode on makes admission coordinated; the tick that
        // drives its rounds is armed from here because `start` ran long ago.
        self.arm_admission_poll();
    }

    pub fn refresh_vehicle_evidence(&mut self, state: Option<VehicleState>) {
        self.sync_now();
        let mut admission = self.admission.lock();
        match state {
            Some(state) => admission.vehicle(state, self.now),
            None => admission.vehicle_unavailable(),
        }
    }

    /// Refresh `vehicle.state` directly from the broker when an admission
    /// decision needs fresh evidence and the quiet-bus mirror has not seen a
    /// recent change. Keeps quiet operation free of polling while preserving
    /// the fail-closed freshness guard across suspend or broker loss.
    fn ensure_fresh_vehicle_evidence(&mut self, env: &mut Env) {
        self.sync_now();
        if self.admission.lock().vehicle_fresh(self.now) {
            return;
        }
        match env.bus.state_get(StateKey::Vehicle) {
            Ok(h) => {
                let state = scootie_bus::broker::field_text(&h, "state")
                    .as_deref()
                    .map(VehicleState::from_wire);
                self.refresh_vehicle_evidence(state);
            }
            Err(_) => {
                self.refresh_vehicle_evidence(None);
            }
        }
    }

    pub fn state(&self) -> St {
        self.st
    }

    pub fn bms_state(&self) -> BmsState {
        self.data.state
    }

    // ------------------------------------------------------------- lifecycle

    /// `reader.Start()` + `run()`: publish initial status, read the initial bus
    /// state, and kick off discovery.
    pub fn start(&mut self, env: &mut Env) {
        self.sync_now();
        self.arm_admission_poll();
        self.publish_status(env);
        self.fetch_initial_bus_state(env);
        // `Service.loadInitialVehicleState` supplies stand-by/closed for keys
        // the vehicle service has not published yet, so a cold boot does not
        // wait out the fallback before the reader touches its NFC reader.
        if !self.init_vehicle {
            self.handle_vehicle_state_change(VehicleState::Standby, env);
            self.refresh_vehicle_evidence(None);
        }
        if !self.init_seatbox {
            self.handle_seatbox_lock_change(true, env);
        }
        self.check_init_complete(env);
    }

    /// Graceful stop: cancel the FSM timers, pending fault debounces, release
    /// the suspend inhibitor, and deinitialize the HAL. Leaves the last
    /// published `battery:N` bus state in place.
    pub fn stop(&mut self, env: &mut Env) {
        self.timers.clear();
        self.faults.cancel_pending();
        self.release_inhibitor(env);
        let _ = env.dev.deinitialize(self.index);
    }

    pub fn fetch_initial_bus_state(&mut self, env: &mut Env) {
        if let Ok(h) = env.bus.state_get(StateKey::Vehicle) {
            if let Some(Val::Text(s)) = h.get("state") {
                self.handle_vehicle_state_change(VehicleState::from_wire(s), env);
            }
            if let Some(Val::Text(s)) = h.get("seatbox:lock") {
                self.handle_seatbox_lock_change(s == "closed", env);
            }
        }
    }

    // ------------------------------------------------------------- scheduling

    pub fn next_deadline(&self) -> Option<u64> {
        let t = self.timers.iter().map(|t| t.at).min();
        match (t, self.faults.next_deadline()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    pub fn advance_to(&mut self, target: u64, env: &mut Env) {
        if self.clock.is_some() {
            self.sync_now();
            self.drain(env);
            self.sync_admission_poll(true);
            self.fire_due(env);
            self.sync_now();
            self.sync_admission_poll(false);
            return;
        }
        let mut guard = 0;
        loop {
            guard += 1;
            if guard > 1_000_000 {
                break;
            }
            // Process any queued events first: they can arm new timers.
            self.drain(env);
            self.sync_admission_poll(true);
            match self.next_deadline() {
                Some(d) if d <= target => {
                    self.now = d;
                    self.fire_due(env);
                }
                _ => {
                    self.now = target;
                    self.drain(env);
                    self.sync_admission_poll(false);
                    // A drain can arm a timer that is already due; loop again.
                    if self.next_deadline().is_some_and(|d| d <= target) {
                        continue;
                    }
                    break;
                }
            }
        }
    }

    fn fire_due(&mut self, env: &mut Env) {
        let mut guard = 0;
        loop {
            guard += 1;
            if guard > 100_000 {
                break;
            }
            let now = self.now;
            // Fault debounces first: an elapsed debounce is a real event.
            let fev = self.faults.tick(now);
            self.pump_fault_events(fev, env);

            // Pop one live timer at a time. A transition can cancel another
            // already-due timer; never execute a stale snapshot of that list.
            let Some(timer) = self
                .timers
                .iter()
                .filter(|t| t.at <= now)
                .min_by_key(|t| (t.at, t.seq))
                .copied()
            else {
                break;
            };
            self.timers.retain(|t| t.seq != timer.seq);
            self.fire_timer(timer.kind, timer.ev, env);
            self.sync_now();
            if self.clock.is_some() && guard >= 64 {
                break;
            }
        }
    }

    fn fire_timer(&mut self, kind: Tk, ev: Option<Ev>, env: &mut Env) {
        match kind {
            Tk::State | Tk::LastCmd | Tk::Off | Tk::Opened | Tk::Heartbeat | Tk::Confirm => {
                if let Some(ev) = ev {
                    self.send(ev, env);
                }
            }
            Tk::OnOff => {
                self.read_status_action(env);
                self.send(Ev::OnOffTimeout, env);
            }
            Tk::InsertedOpen => {
                self.read_status_action(env);
                self.send(Ev::InsertedOpenTimeout, env);
            }
            Tk::AbsentPoll => self.absent_poll(env),
            Tk::PresencePoll => self.presence_poll(env),
            Tk::AdmissionPoll => {
                if !self.admission.lock().poll_needed(self.index) {
                    return;
                }
                // Poll in a settled state only: never interrupt a physical
                // command's settling interval or a pending OFF confirmation.
                if self.st == St::WaitUpdate {
                    let round = self.admission.lock().claim(self.index, self.now);
                    if let Some(round) = round {
                        self.read_status_round(env, Some(round));
                    }
                    // Do not start a command/read cycle for a deferred ON:
                    // its unpaired read would repeatedly erase the stability
                    // window. Check without reserving; write_command rechecks
                    // and reserves atomically at the actual wire boundary.
                    if self.enabled && self.data.state != BmsState::Active {
                        self.ensure_fresh_vehicle_evidence(env);
                        let ready = self
                            .admission
                            .lock()
                            .check_on(self.index, self.now, env.live.max_voltage_delta_mv)
                            .is_ok();
                        if ready {
                            self.send(Ev::HeartbeatTimeout, env);
                        }
                    }
                }
                self.sync_now();
                if self.admission.lock().poll_needed(self.index) {
                    self.set_timer(Tk::AdmissionPoll, self.now + 250, None);
                }
            }
        }
    }

    fn set_timer(&mut self, kind: Tk, at: u64, ev: Option<Ev>) {
        self.timers.retain(|t| t.kind != kind);
        self.next_seq += 1;
        let seq = self.next_seq;
        self.timers.push(Timer { at, seq, kind, ev });
    }

    fn clear_timer(&mut self, kind: Tk) {
        self.timers.retain(|t| t.kind != kind);
    }

    /// Arm or disarm the dual-admission poll timer based on whether active
    /// dual-pack admission is actually in progress.
    fn arm_admission_poll(&mut self) {
        self.sync_admission_poll(false);
    }

    fn sync_admission_poll(&mut self, immediate: bool) {
        let want_on = self.enabled && self.data.present && self.data.state != BmsState::Active;
        let (wake, needed) = {
            let mut a = self.admission.lock();
            let wake = a.set_want_on(self.index, want_on);
            let needed = a.poll_needed(self.index);
            (wake, needed)
        };
        if let Some(cb) = wake {
            cb();
        }
        if needed {
            if !self.timers.iter().any(|t| t.kind == Tk::AdmissionPoll) {
                let at = if immediate { self.now } else { self.now + 250 };
                self.set_timer(Tk::AdmissionPoll, at, None);
            }
        } else {
            self.clear_timer(Tk::AdmissionPoll);
        }
    }

    /// Republish `power-confirmed-off` if the bus session was replaced. The
    /// client drops the proof on reconnect (`client.rs:372`), and pm treats a
    /// missing proof as blocking, so this must not wait for the next status
    /// read.
    pub fn refresh_power_state(&mut self, env: &mut Env) {
        self.publish_power_state(env);
    }

    /// Whether this reader's interlock publication is stale for the current bus
    /// session. Cheap enough to ask every scheduler pass.
    pub fn needs_refresh(&self, bus: &Client) -> bool {
        self.published_generation != bus.generation()
    }
}

#[cfg(test)]
#[path = "../../tests/unit/reader_clock_tests.rs"]
mod clock_tests;
