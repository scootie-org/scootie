//! One battery slot: its NFC reader, its `battery:N` state, and its
//! hierarchical state machine. Ported from `battery-service/battery/{reader,
//! actions,battery_status,nfc_operations}.go` and `battery/fsm/state_machine.go`
//! with an explicit clock: virtual in scenarios, monotonic completion time
//! in production. Admission is shared between independent reader workers.

use scootie_bus::state_keys_capnp::StateKey;
use crate::admission::{Admission, SharedAdmission};
use std::collections::VecDeque;
use std::time::Instant;

use scootie_bus::broker::Val;

use crate::bus::{inhibitor_member, SET_POWER_INHIBITS};
use crate::config::{LiveSettings, Role, ServiceConfig};
use crate::consts::*;
use crate::data::*;
use crate::device::{NfcDevice, NfcError};
use crate::faults::{FaultEvent, FaultManager};
use scootie_bus::client::Client;

/// Linux suspend-inclusive clock. A clock failure is fatal: preserving stale
/// admission evidence by falling back to MONOTONIC would be unsafe.
pub fn boottime_ms() -> u64 {
    let mut value = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut value) },
        0,
        "battery CLOCK_BOOTTIME unavailable"
    );
    (value.tv_sec as u64).saturating_mul(1_000) + value.tv_nsec as u64 / 1_000_000
}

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

// ---------------------------------------------------------------- state machine

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum St {
    Init,
    NfcReaderOff,
    NfcReaderOn,
    DiscoverTag,
    WaitArrival,
    TagAbsent,
    TagPresent,
    CondCheckPresence,
    CheckPresence,
    WaitLastCmd,
    CondSeatboxLock,
    Heartbeat,
    HeartbeatActions,
    SendClosed,
    SendOnOff,
    CondStateOk,
    WaitUpdate,
    SendInsertedClosed,
    CondJustInserted,
    CondOff,
    SendOff,
    ReadOffStatus,
    SendOpened,
    SendInsertedOpen,
}

fn parent(s: St) -> Option<St> {
    use St::*;
    Some(match s {
        DiscoverTag | TagPresent => NfcReaderOn,
        WaitArrival | TagAbsent => DiscoverTag,
        CondCheckPresence | CheckPresence | WaitLastCmd | CondSeatboxLock | Heartbeat | SendOff
        | ReadOffStatus | SendOpened | SendInsertedOpen | CondJustInserted | CondOff => TagPresent,
        HeartbeatActions | SendClosed | SendOnOff | CondStateOk | WaitUpdate
        | SendInsertedClosed => match s {
            HeartbeatActions => Heartbeat,
            _ => HeartbeatActions,
        },
        Init | NfcReaderOff | NfcReaderOn => return None,
    })
}

fn default_child(s: St) -> Option<St> {
    use St::*;
    match s {
        NfcReaderOn => Some(DiscoverTag),
        DiscoverTag => Some(WaitArrival),
        TagPresent => Some(CondCheckPresence),
        Heartbeat => Some(HeartbeatActions),
        HeartbeatActions => Some(SendClosed),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ev {
    InitComplete,
    Reinit,
    TagArrived,
    TagDeparted,
    Restart,
    HeartbeatTimeout,
    SeatboxOpened,
    SeatboxClosed,
    DepartureTimeout,
    CheckPresenceTimeout,
    CheckPresenceReady,
    LastCmdTimeout,
    ClosedTimeout,
    OnOffTimeout,
    InsertedClosedTimeout,
    OffTimeout,
    OffConfirmedInactive,
    OffRetry,
    OpenedTimeout,
    InsertedOpenTimeout,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrAct {
    None,
    JustInserted,
    JustInsertedClear,
    JustOpenedSet,
    JustOpenedClear,
    CheckCorrectOrDepart,
    RestartDiscovery,
}

fn table(from: St, ev: Ev) -> Option<(St, TrAct)> {
    use Ev::*;
    use St::*;
    Some(match (from, ev) {
        (Init, InitComplete) => (NfcReaderOn, TrAct::None),
        (NfcReaderOff, Reinit) => (NfcReaderOn, TrAct::None),
        (NfcReaderOn, Reinit) => (NfcReaderOff, TrAct::None),
        (NfcReaderOn, TagArrived) => (DiscoverTag, TrAct::None),
        (DiscoverTag, Reinit) => (NfcReaderOff, TrAct::None),
        (DiscoverTag, TagArrived) => (TagPresent, TrAct::JustInserted),
        (DiscoverTag, TagDeparted) => (TagAbsent, TrAct::None),
        (WaitArrival, Reinit) => (NfcReaderOff, TrAct::None),
        (WaitArrival, TagArrived) => (TagPresent, TrAct::JustInserted),
        (WaitArrival, DepartureTimeout) => (TagAbsent, TrAct::None),
        (TagAbsent, Reinit) => (NfcReaderOff, TrAct::None),
        (TagAbsent, TagArrived) => (TagPresent, TrAct::JustInserted),
        (TagAbsent, Restart) => (TagAbsent, TrAct::RestartDiscovery),
        (TagPresent, TagDeparted) => (DiscoverTag, TrAct::None),
        (TagPresent, Reinit) => (NfcReaderOff, TrAct::None),
        (TagPresent, Restart) => (TagPresent, TrAct::None),
        (TagPresent, SeatboxClosed) => (WaitLastCmd, TrAct::None),
        (CheckPresence, Restart) => (CheckPresence, TrAct::None),
        (CheckPresence, CheckPresenceTimeout) => (CondCheckPresence, TrAct::None),
        (CheckPresence, CheckPresenceReady) => (CondCheckPresence, TrAct::None),
        (WaitLastCmd, LastCmdTimeout) => (CondSeatboxLock, TrAct::None),
        (Heartbeat, SeatboxOpened) => (CondJustInserted, TrAct::None),
        (HeartbeatActions, HeartbeatTimeout) => (Heartbeat, TrAct::None),
        (SendClosed, ClosedTimeout) => (SendOnOff, TrAct::None),
        (SendOnOff, OnOffTimeout) => (CondStateOk, TrAct::None),
        (WaitUpdate, HeartbeatTimeout) => (Heartbeat, TrAct::CheckCorrectOrDepart),
        (SendInsertedClosed, InsertedClosedTimeout) => (SendClosed, TrAct::None),
        (SendOff, OffTimeout) => (ReadOffStatus, TrAct::None),
        (ReadOffStatus, OffConfirmedInactive) => (SendOpened, TrAct::JustOpenedSet),
        (ReadOffStatus, OffRetry) => (SendOff, TrAct::None),
        (SendOpened, OpenedTimeout) => (SendInsertedOpen, TrAct::JustOpenedClear),
        (SendInsertedOpen, InsertedOpenTimeout) => (Heartbeat, TrAct::JustInsertedClear),
        _ => return None,
    })
}

fn state_timeout(s: St) -> Option<(u64, Ev)> {
    use St::*;
    Some(match s {
        NfcReaderOff => (T_REINIT, Ev::Reinit),
        WaitArrival => (T_DEPARTURE, Ev::DepartureTimeout),
        CheckPresence => (T_CHECK_PRESENCE, Ev::CheckPresenceTimeout),
        SendClosed => (T_CMD, Ev::ClosedTimeout),
        SendInsertedClosed => (T_CMD, Ev::InsertedClosedTimeout),
        ReadOffStatus => (T_OFF_CONFIRM, Ev::OffRetry),
        _ => return None,
    })
}

/// `nextLatchedSeatboxClosed` — while ready-to-drive an *opening* report is
/// ignored so a latch bounce can't cut 48 V mid-ride.
pub fn next_latched_seatbox_closed(vehicle: VehicleState, latch: bool, raw_closed: bool) -> bool {
    if vehicle != VehicleState::ReadyToDrive || (raw_closed && !latch) {
        raw_closed
    } else {
        latch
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
        admission
            .lock()
            .unwrap()
            .configure(index, role == Role::Active);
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
            published_power_off: None,
            published_generation: 0,
        }
    }

    /// Production readers share the admission decision, but never their I/O.
    pub fn share_admission(&mut self, admission: SharedAdmission) {
        admission
            .lock()
            .unwrap()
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
        self.admission.lock().unwrap().dual(enabled);
        // Turning dual mode on makes admission coordinated; the tick that
        // drives its rounds is armed from here because `start` ran long ago.
        self.arm_admission_poll();
    }

    pub fn refresh_vehicle_evidence(&mut self, state: Option<VehicleState>) {
        self.sync_now();
        let mut admission = self.admission.lock().unwrap();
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
        if self.admission.lock().unwrap().vehicle_fresh(self.now) {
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
            self.fire_due(env);
            self.sync_now();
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
            match self.next_deadline() {
                Some(d) if d <= target => {
                    self.now = d;
                    self.fire_due(env);
                }
                _ => {
                    self.now = target;
                    self.drain(env);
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
                // Dual-pack admission is the only consumer of a fixed-rate
                // tick: the round has to be opened and claimed for both slots.
                // Single-pack operation is driven purely by the FSM's own
                // timers, so the tick stops here.
                if !self.admission.lock().unwrap().coordinated() {
                    return;
                }
                // Poll in a settled state only: never interrupt a physical
                // command's settling interval or a pending OFF confirmation.
                if self.st == St::WaitUpdate {
                    let round = self.admission.lock().unwrap().claim(self.index, self.now);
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
                            .unwrap()
                            .check_on(self.index, self.now, env.live.max_voltage_delta_mv)
                            .is_ok();
                        if ready {
                            self.send(Ev::HeartbeatTimeout, env);
                        }
                    }
                }
                self.sync_now();
                self.set_timer(Tk::AdmissionPoll, self.now + 250, None);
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

    /// Arm the dual-admission tick, but only when admission is actually
    /// coordinated. Single-pack operation has nothing to poll: the FSM's own
    /// timers already drive every command.
    fn arm_admission_poll(&mut self) {
        if self.admission.lock().unwrap().coordinated() {
            self.set_timer(Tk::AdmissionPoll, self.now + 250, None);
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

    // --------------------------------------------------------------- fsm core

    fn in_state(&self, s: St) -> bool {
        let mut cur = Some(self.st);
        while let Some(c) = cur {
            if c == s {
                return true;
            }
            cur = parent(c);
        }
        false
    }

    fn send(&mut self, ev: Ev, env: &mut Env) {
        self.queue.push_back(ev);
        self.drain(env);
    }

    fn drain(&mut self, env: &mut Env) {
        let mut guard = 0;
        while let Some(ev) = self.queue.pop_front() {
            guard += 1;
            if guard > 10_000 {
                break;
            }
            self.process(ev, env);
        }
    }

    fn process(&mut self, ev: Ev, env: &mut Env) {
        // Walk the ancestor chain; the innermost matching transition wins.
        let mut cur = Some(self.st);
        while let Some(s) = cur {
            if let Some((target, act)) = table(s, ev) {
                // Guards.
                if s == St::Heartbeat && ev == Ev::SeatboxOpened && self.should_keep_active(env) {
                    return; // absorbed: keep heartbeating across the open
                }
                if s == St::SendInsertedOpen && ev == Ev::InsertedOpenTimeout {
                    if self.should_keep_active(env) {
                        self.apply(TrAct::JustInsertedClear);
                        self.goto(St::Heartbeat, env);
                    } else {
                        self.apply(TrAct::JustInsertedClear);
                        self.goto(St::SendOpened, env);
                    }
                    return;
                }
                self.run_transition_act(act, env);
                self.apply(act);
                self.goto(target, env);
                return;
            }
            cur = parent(s);
        }
    }

    fn run_transition_act(&mut self, act: TrAct, env: &mut Env) {
        match act {
            TrAct::CheckCorrectOrDepart => {
                if !self.check_state_correct() {
                    self.queue.push_back(Ev::TagDeparted);
                }
            }
            TrAct::RestartDiscovery
                if self.start_discovery(env).is_err() => {
                    self.queue.push_back(Ev::Reinit);
                }
            _ => {}
        }
    }

    fn apply(&mut self, act: TrAct) {
        match act {
            TrAct::JustInserted => self.just_inserted = true,
            TrAct::JustInsertedClear => self.just_inserted = false,
            TrAct::JustOpenedSet => self.just_opened = true,
            TrAct::JustOpenedClear => self.just_opened = false,
            _ => {}
        }
    }

    fn goto(&mut self, target: St, env: &mut Env) {
        if target == self.st {
            return;
        }
        log::debug!("battery {}: {:?} -> {:?}", self.index, self.st, target);
        match self.lca(self.st, target) {
            Some(l) => {
                // Exit current..l (exclusive).
                let mut s = self.st;
                while s != l {
                    self.on_exit(s, env);
                    s = parent(s).expect("ancestor to lca");
                }
                if target == l {
                    // Target is a strict ancestor: re-enter it (its on_enter
                    // runs, e.g. the heartbeat timer restarts) and descend into
                    // its default child.
                    self.enter_state(l, env);
                } else {
                    let mut path = Vec::new();
                    let mut t = target;
                    while t != l {
                        path.push(t);
                        t = parent(t).expect("path to lca");
                    }
                    path.reverse();
                    for st in path {
                        self.enter_state(st, env);
                    }
                }
            }
            None => {
                // No shared ancestor (root-to-root): exit the whole chain, then
                // enter the target.
                let mut s = Some(self.st);
                while let Some(x) = s {
                    self.on_exit(x, env);
                    s = parent(x);
                }
                self.enter_state(target, env);
            }
        }
    }

    fn lca(&self, a: St, b: St) -> Option<St> {
        let mut anc_a = Vec::new();
        let mut s = Some(a);
        while let Some(x) = s {
            anc_a.push(x);
            s = parent(x);
        }
        let mut s = Some(b);
        while let Some(x) = s {
            if anc_a.contains(&x) {
                return Some(x);
            }
            s = parent(x);
        }
        None
    }

    fn enter_state(&mut self, s: St, env: &mut Env) {
        self.sync_now();
        self.st = s;
        self.on_enter(s, env);
        self.sync_now();
        if let Some((dur, ev)) = state_timeout(s) {
            self.set_timer(Tk::State, self.now + dur, Some(ev));
        } else {
            self.clear_timer(Tk::State);
        }
        if let Some(dc) = default_child(s) {
            self.enter_state(dc, env);
            return;
        }
        if let Some(next) = self.eval_condition(s, env) {
            self.goto(next, env);
        }
    }

    fn eval_condition(&mut self, s: St, env: &mut Env) -> Option<St> {
        match s {
            St::CondCheckPresence => {
                self.zero_retry_counters();
                if self.read_status(env) {
                    Some(St::WaitLastCmd)
                } else {
                    Some(St::CheckPresence)
                }
            }
            St::CondSeatboxLock => {
                if self.latched_seatbox_closed {
                    self.just_inserted = false;
                    Some(St::Heartbeat)
                } else {
                    Some(St::CondJustInserted)
                }
            }
            St::CondStateOk => {
                // `checkStateCorrect(true)` as deployed: the fault is gated
                // off while the service is trying to switch on into a low-SOC
                // or already-faulted pack, and when the frame carried no data.
                let correct = self.check_state_correct_with_fault(env);
                if correct {
                    Some(St::WaitUpdate)
                } else {
                    Some(St::SendInsertedClosed)
                }
            }
            St::CondJustInserted => {
                if self.just_inserted {
                    Some(St::CondOff)
                } else {
                    Some(St::SendOff)
                }
            }
            St::CondOff => {
                if self.check_inactive() {
                    self.just_opened = true;
                    Some(St::SendOpened)
                } else if self.should_keep_active(env) {
                    self.just_inserted = false;
                    Some(St::Heartbeat)
                } else {
                    Some(St::SendOff)
                }
            }
            _ => None,
        }
    }

    fn on_enter(&mut self, s: St, env: &mut Env) {
        match s {
            St::NfcReaderOff => {
                let _ = env.dev.deinitialize(self.index);
                self.raise_nfc_reader_error(env);
            }
            St::NfcReaderOn => {
                // `Initialize()` clears the reader fault only when the HAL
                // init succeeds; a failed one leaves the 30 s debounce armed.
                match env.dev.initialize(self.index) {
                    Ok(()) => {
                        log::info!("battery {}: NFC reader initialized", self.index);
                        self.clear_nfc_reader_error(env);
                    }
                    Err(error) => {
                        if !self.nfc_reader_error_raised { log::error!("battery {}: NFC reader initialization failed: {:?}", self.index, error); }
                        self.queue.push_back(Ev::Reinit);
                    },
                }
            }
            St::WaitArrival => {
                self.take_inhibitor(env);
                if self.start_discovery(env).is_err() {
                    // StartDiscovery failure is logged and left to the timeout.
                }
                // Wait on the reader descriptor so a tag arrival wakes the
                // slot immediately rather than waiting out the departure window.
                self.set_timer(
                    Tk::AbsentPoll,
                    self.now + self.absent_wait_ms(),
                    None,
                );
            }
            St::TagAbsent => {
                if self.start_discovery(env).is_err() {
                    self.queue.push_back(Ev::Reinit);
                    return;
                }
                self.set_timer(Tk::AbsentPoll, self.now + self.absent_wait_ms(), None);
            }
            St::CondCheckPresence => {
                self.take_inhibitor(env);
            }
            St::CheckPresence => {
                let _ = self.write_command(BmsCommand::InsertedInScooter, env);
                self.presence_backoff = T_CHECK_PRESENCE_POLL_MIN;
                self.set_timer(Tk::PresencePoll, self.now + self.presence_backoff, None);
            }
            St::WaitLastCmd => {
                self.clear_timer(Tk::Heartbeat);
                let remaining = self.get_remaining_cmd_time();
                self.set_timer(Tk::LastCmd, self.now + remaining, Some(Ev::LastCmdTimeout));
            }
            St::CondSeatboxLock => {
                self.latched_seatbox_closed = self.seatbox_closed;
                if !self.latched_seatbox_closed {
                    self.release_inhibitor(env);
                }
            }
            St::Heartbeat => {
                let interval = self.get_heartbeat_interval(env);
                self.set_timer(Tk::Heartbeat, self.now + interval, Some(Ev::HeartbeatTimeout));
            }
            St::HeartbeatActions => {
                self.take_inhibitor(env);
            }
            St::SendClosed => {
                let _ = self.write_command(BmsCommand::SeatboxClosed, env);
            }
            St::SendOnOff => {
                let cmd = if self.should_send_on() {
                    BmsCommand::On
                } else {
                    BmsCommand::Off
                };
                let _ = self.write_command(cmd, env);
                // Timer starts after the write so the BMS has the full interval.
                self.set_timer(Tk::OnOff, self.now + T_CMD, None);
            }
            St::CondStateOk => {
                // `cond_state_ok` stops discovery once the pack is correct.
                if self.check_state_correct() {
                    self.stop_discovery(env);
                }
            }
            St::WaitUpdate => {
                self.stop_timer_if_battery_empty(env);
                self.release_inhibitor(env);
            }
            St::SendInsertedClosed => {
                let _ = self.write_command(BmsCommand::InsertedInScooter, env);
            }
            St::SendOff => {
                let _ = self.write_off_command(env);
                self.set_timer(Tk::Off, self.now + T_CMD, Some(Ev::OffTimeout));
            }
            St::ReadOffStatus => {
                if self.read_fresh_off_state(env) {
                    self.queue.push_back(Ev::OffConfirmedInactive);
                } else {
                    self.queue.push_back(Ev::OffRetry);
                }
            }
            St::SendOpened => {
                let _ = self.write_command(BmsCommand::SeatboxOpened, env);
                let t = self.get_opened_time();
                self.set_timer(Tk::Opened, self.now + t, Some(Ev::OpenedTimeout));
            }
            St::SendInsertedOpen => {
                let _ = self.write_command(BmsCommand::InsertedInScooter, env);
                let t = self.get_inserted_time();
                self.set_timer(Tk::InsertedOpen, self.now + t, None);
            }
            _ => {}
        }
    }

    fn on_exit(&mut self, s: St, env: &mut Env) {
        match s {
            St::WaitArrival => {
                self.clear_timer(Tk::AbsentPoll);
                self.release_inhibitor(env);
            }
            St::CondCheckPresence | St::HeartbeatActions => {
                self.release_inhibitor(env);
            }
            St::TagAbsent => {
                self.clear_timer(Tk::AbsentPoll);
                self.release_inhibitor(env);
            }
            St::CheckPresence => {
                self.clear_timer(Tk::PresencePoll);
            }
            St::Heartbeat => {
                self.clear_timer(Tk::Heartbeat);
            }
            _ => {}
        }
    }

    // --------------------------------------------------------- reader actions

    fn check_state_correct(&self) -> bool {
        if self
            .admission
            .lock()
            .unwrap()
            .waiting(self.index, self.data.state)
        {
            return true;
        }
        if self.enabled && !is_battery_empty(&self.data) {
            return self.data.state == BmsState::Active;
        }
        self.data.state == BmsState::Idle || self.data.state == BmsState::Asleep
    }

    /// Check whether the pack matches the commanded state and update fault 32:
    /// raise fault 32 only when the pack is not in the expected state *and*
    /// the service is not deliberately switching on a low-SOC/faulted pack
    /// *and* the frame actually carried data.
    fn check_state_correct_with_fault(&mut self, env: &mut Env) -> bool {
        let correct = self.check_state_correct();
        let trying_to_switch_on_with_low_soc_or_fault =
            self.enabled && (self.data.low_soc || self.data.fault_code != 0);
        let criteria = !correct
            && !trying_to_switch_on_with_low_soc_or_fault
            && self.data.empty_or_0_data == 0;
        // Edge-triggered on the *criteria*: this condition node is re-entered
        // on every command cycle, and a repeated same request would restart
        // the 5 s debounce forever.
        if self.last_cond_state_fault != Some(criteria) {
            self.last_cond_state_fault = Some(criteria);
            self.set_fault(FAULT_BMS_NOT_FOLLOWING_CMD, criteria, env);
        }
        correct
    }

    /// Pure predicate with no fault side effect: an inactive pack is anything
    /// other than `Active`, so an unrecognised state word counts as inactive.
    fn check_inactive(&self) -> bool {
        self.data.state != BmsState::Active
    }

    fn should_send_on(&self) -> bool {
        self.enabled && !is_battery_empty(&self.data)
    }

    fn should_keep_active(&self, env: &Env) -> bool {
        self.role == Role::Active && env.live.effective_keep_active()
    }

    fn get_heartbeat_interval(&self, env: &Env) -> u64 {
        match self.role {
            Role::Inactive => env.cfg.off_update_time_ms,
            // Outside stand-by an enabled pack gets the fast keep-alive (10 s)
            // because the BMS falls asleep otherwise; stand-by uses the
            // configured beat, and an inactive slot uses the slow off-update.
            // An unknown vehicle state is not stand-by, so it keeps the fast beat.
            Role::Active if self.vehicle_state == VehicleState::Standby => {
                env.cfg.heartbeat_timeout_ms
            }
            Role::Active => env.cfg.update_on_ms,
        }
    }

    fn get_remaining_cmd_time(&self) -> u64 {
        let elapsed = self.now.saturating_sub(self.last_cmd_time_ms);
        T_CMD.saturating_sub(elapsed)
    }

    fn get_opened_time(&self) -> u64 {
        if self.just_inserted {
            T_CMD
        } else if self.just_opened {
            if self.data.state == BmsState::Asleep {
                T_CMD_FIRST_OPENED_ASLEEP
            } else {
                T_CMD_FIRST_OPENED_AWAKE
            }
        } else {
            T_CMD_SLOW
        }
    }

    fn get_inserted_time(&self) -> u64 {
        if self.just_inserted {
            T_CMD
        } else {
            T_CMD_SLOW
        }
    }

    fn zero_retry_counters(&mut self) {
        self.data.empty_or_0_data = 0;
    }

    fn stop_timer_if_battery_empty(&mut self, env: &mut Env) {
        if is_battery_empty(&self.data) {
            self.clear_timer(Tk::Heartbeat);
            self.data.state = BmsState::Idle;
            self.publish_status(env);
        }
    }

    pub(crate) fn trigger_restart(&mut self) {
        // The restart only belongs to a settled tag-present state: from
        // `CheckPresence` it would fight the presence poll, and from
        // `TagAbsent` it would restart discovery just to poll again.
        if !self.in_state(St::TagPresent) || self.in_state(St::CheckPresence) {
            return;
        }
        // `restartChan` is a size-1 channel: a request already pending is not
        // queued twice.
        if !self.queue.contains(&Ev::Restart) {
            self.queue.push_back(Ev::Restart);
        }
    }

    fn check_init_complete(&mut self, env: &mut Env) {
        if self.init_complete_sent {
            return;
        }
        if self.init_vehicle && self.init_seatbox {
            self.init_complete_sent = true;
            self.send(Ev::InitComplete, env);
        }
    }

    // --------------------------------------------------------- vehicle/seatbox

    pub fn handle_vehicle_state_change(&mut self, new_state: VehicleState, env: &mut Env) {
        self.init_vehicle = true;
        let old = self.vehicle_state;
        self.vehicle_state = new_state;
        self.refresh_vehicle_evidence(Some(new_state));
        if old == VehicleState::ReadyToDrive
            && new_state != VehicleState::ReadyToDrive
            && !self.seatbox_closed
            && self.latched_seatbox_closed
        {
            self.latched_seatbox_closed = false;
            if self.in_state(St::TagPresent) {
                self.trigger_restart();
            }
        }
        if old != VehicleState::ReadyToDrive && new_state != VehicleState::ReadyToDrive {
            self.data.empty_or_0_data = 0;
        }
        self.check_init_complete(env);
        self.drain(env);
    }

    pub fn handle_seatbox_lock_change(&mut self, closed: bool, env: &mut Env) {
        self.init_seatbox = true;
        self.seatbox_closed = closed;
        let old_latch = self.latched_seatbox_closed;
        self.latched_seatbox_closed =
            next_latched_seatbox_closed(self.vehicle_state, old_latch, closed);
        let latch_closed = self.latched_seatbox_closed;
        let latch_changed = latch_closed != old_latch;

        if self.role == Role::Active {
            let new_enabled = if env.live.effective_keep_active() {
                true
            } else {
                latch_closed
            };
            if self.enabled != new_enabled {
                self.enabled = new_enabled;
                if !latch_changed && self.in_state(St::TagPresent) {
                    self.trigger_restart();
                }
            }
        }
        if self.vehicle_state != VehicleState::ReadyToDrive || !latch_closed {
            self.data.empty_or_0_data = 0;
        }
        if !latch_closed && old_latch {
            self.queue.push_back(Ev::SeatboxOpened);
        } else if latch_closed && !old_latch {
            self.queue.push_back(Ev::SeatboxClosed);
        }
        self.check_init_complete(env);
        self.drain(env);
    }

    pub fn set_role(&mut self, role: Role) {
        if self.role != role { log::info!("battery {}: role {:?} -> {:?}", self.index, self.role, role); }
        self.admission
            .lock()
            .unwrap()
            .configure(self.index, role == Role::Active);
        self.role = role;
        self.enabled = role == Role::Active;
    }

    // ------------------------------------------------------------- nfc device

    /// `takeInhibitor`: hold this reader's member in pm's `power:inhibits`
    /// set for the NFC critical section. Bus operations have a bounded deadline;
    /// the independently published possible-supply interlock prevents suspend
    /// if an ON may have reached the pack. New ON requires that publication.
    fn take_inhibitor(&mut self, env: &mut Env) {
        if self.inhibitor_held {
            return;
        }
        // Retry up to ten times, 1 ms apart, and log if acquisition fails so
        // an unprotected NFC transaction is never silent.
        let member = inhibitor_member(self.index);
        for _ in 0..10 {
            if env.bus.set_add(SET_POWER_INHIBITS, &member).is_ok() {
                self.inhibitor_held = true;
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        log::error!(
            "battery {}: cannot acquire a suspend inhibitor for {SET_POWER_INHIBITS}",
            self.index
        );
    }

    /// Release the suspend inhibitor unconditionally and idempotently.
    fn release_inhibitor(&mut self, env: &mut Env) {
        if !self.inhibitor_held {
            return;
        }
        let _ = env
            .bus
            .set_remove(SET_POWER_INHIBITS, &inhibitor_member(self.index));
        self.inhibitor_held = false;
    }

    /// Discovery poll period: poll fast while a pack is expected (waiting for
    /// arrival or talking to one) or while the seatbox is open; use the slow
    /// period only for an absent pack in a closed seatbox.
    fn discovery_period(&self) -> u32 {
        if self.in_state(St::WaitArrival) || self.in_state(St::TagPresent) || !self.seatbox_closed {
            DISCOVERY_POLL_FAST
        } else {
            DISCOVERY_POLL_SLOW
        }
    }

    /// Start NFC discovery; failures route through `handle_nfc_error` (so a
    /// HAL error triggers reader reinit) and are still returned to the caller.
    fn start_discovery(&mut self, env: &mut Env) -> Result<(), NfcError> {
        self.tags_discovered = false;
        let period = self.discovery_period();
        match env.dev.start_discovery(self.index, period) {
            Ok(()) => {
                self.discovering = true;
                Ok(())
            }
            Err(e) => {
                self.handle_nfc_error(e, env);
                Err(e)
            }
        }
    }

    fn stop_discovery(&mut self, env: &mut Env) {
        // Only issue stop when discovery is active; any failure is routed with
        // its own error class so a transient error does not reinit the reader.
        if self.discovering {
            if let Err(e) = env.dev.stop_discovery(self.index) {
                self.discovering = false;
                self.handle_nfc_error(e, env);
            }
        }
        self.discovering = false;
        self.tags_discovered = false;
    }

    fn discover_battery_tag(&mut self, env: &mut Env) -> bool {
        if self.tags_discovered {
            return true;
        }
        if self.start_discovery(env).is_err() {
            return false;
        }
        let tags = match env.dev.detect_tags(self.index) {
            Ok(t) => t,
            Err(e) => {
                self.handle_nfc_error(e, env);
                return false;
            }
        };
        if tags.is_empty() {
            self.sync_now();
            self.admission.lock().unwrap().absent(self.index, self.now);
            if self.prev_tag_present {
                self.prev_tag_present = false;
                self.tags_discovered = false;
                self.handle_departure(env);
                self.queue.push_back(Ev::TagDeparted);
            }
            return false;
        }
        // More than one tag, or a tag that is not a Type 2 Tag, is not a
        // battery pack. Reading it would fail as a HAL error and reinitialise
        // the reader in a loop while a phone sits on the pad, so report a
        // departure instead and let discovery retry.
        if tags.len() > 1 || !tags[0].t2t {
            self.prev_tag_present = false;
            self.tags_discovered = false;
            self.handle_departure(env);
            self.queue.push_back(Ev::TagDeparted);
            return false;
        }
        self.prev_tag_present = true;
        self.tags_discovered = true;
        self.note_tag_present(&tags[0].uid);
        true
    }

    fn note_tag_present(&mut self, uid: &[u8]) {
        if uid.is_empty() || self.current_tag_uid.as_deref() == Some(uid) {
            return;
        }
        self.admission.lock().unwrap().tag(self.index, uid);
        log::info!("battery {}: pack detected", self.index);
        self.current_tag_uid = Some(uid.to_vec());
        self.fresh.mark(self.now);
        self.arm_confirm_read();
    }

    fn arm_confirm_read(&mut self) {
        self.set_timer(
            Tk::Confirm,
            self.now + T_CONFIRM_RETRY,
            Some(Ev::HeartbeatTimeout),
        );
    }

    fn read_with_verification(&mut self, addr: u16, env: &mut Env) -> Result<Vec<u8>, NfcError> {
        let mut check_buffer: Option<Vec<u8>> = None;
        let mut last_err: Option<NfcError> = None;
        for _ in 0..MAX_READ_RETRIES {
            match env.dev.read_binary(self.index, addr) {
                Ok(data) => {
                    if let Some(cb) = &check_buffer {
                        if data == *cb {
                            return Ok(data);
                        }
                    }
                    check_buffer = Some(data);
                }
                Err(NfcError::TagDeparted) => return Err(NfcError::TagDeparted),
                Err(NfcError::ArbiterBusy) => {
                    // `SelectTag(0)`'s departure error is the read's result.
                    if matches!(
                        env.dev.select_tag(self.index, 0),
                        Err(NfcError::TagDeparted)
                    ) {
                        return Err(NfcError::TagDeparted);
                    }
                    check_buffer = None;
                    last_err = Some(NfcError::ArbiterBusy);
                }
                Err(e) => {
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap_or(NfcError::Transient))
    }

    fn read_status_action(&mut self, env: &mut Env) {
        if self.read_status(env) {
            self.consecutive_read_failures = 0;
        } else {
            self.consecutive_read_failures += 1;
            if self.consecutive_read_failures >= MAX_CONSECUTIVE_READ_FAILURES {
                self.consecutive_read_failures = 0;
                self.queue.push_back(Ev::Restart);
            }
        }
    }

    fn read_status(&mut self, env: &mut Env) -> bool {
        self.read_status_round(env, None)
    }

    fn read_status_round(&mut self, env: &mut Env, round: Option<u64>) -> bool {
        let ok = self.acquire_status(env, round);
        if !ok {
            self.admission.lock().unwrap().invalidate(self.index);
        }
        ok
    }

    fn acquire_status(&mut self, env: &mut Env, round: Option<u64>) -> bool {
        self.sync_now();
        self.last_state_decoded = false;
        if !self.tags_discovered
            && !self.discover_battery_tag(env) {
                return false;
            }
        self.sync_now();
        let acquisition_start = self.now;
        let s0 = match self.read_with_verification(ADDR_STATUS0, env) {
            Ok(v) => v,
            Err(e) => {
                self.note_comms_failure(env);
                self.handle_nfc_error(e, env);
                return false;
            }
        };
        self.sync_now();
        let acquisition_end = self.now;
        let s1 = match self.read_with_verification(ADDR_STATUS1, env) {
            Ok(v) => v,
            Err(e) => {
                self.note_comms_failure(env);
                self.handle_nfc_error(e, env);
                return false;
            }
        };
        let s2 = match self.read_with_verification(ADDR_STATUS2, env) {
            Ok(v) => v,
            Err(e) => {
                self.note_comms_failure(env);
                self.handle_nfc_error(e, env);
                return false;
            }
        };

        self.sync_now();
        let acquisition_complete = self.now;
        self.note_comms_success(env);

        let previous_state = self.data.state;
        if !decode_status_blocks(&mut self.data, &s0, &s1, &s2) {
            // Empty/zero data: report fault 33 and not-present.
            self.set_fault(FAULT_BMS_ZERO_DATA, true, env);
            self.admission.lock().unwrap().invalidate(self.index);
            return true;
        }
        // `parseStatusData` clears the zero-data fault on a decoded frame, and
        // reports whether the frame actually carried a state word.
        self.set_fault(FAULT_BMS_ZERO_DATA, false, env);
        self.last_state_decoded = s1.len() >= 16;
        if self.last_state_decoded && previous_state != self.data.state {
            log::info!("battery {}: pack state {:?} -> {:?}", self.index, previous_state, self.data.state);
        }

        // Admission sees only complete, raw NFC measurements. UI substitution
        // and the tag-freshness timeout must never manufacture safety evidence.
        if s0.len() >= 16 && s1.len() >= 16 && s2.len() >= 16 {
            self.admission.lock().unwrap().observe(
                self.index,
                self.data.clone(),
                acquisition_start,
                acquisition_end,
                acquisition_complete,
                round,
            );
        } else {
            self.admission.lock().unwrap().invalidate(self.index);
        }
        let mut artifacts = 0;
        let use_sensors01 = apply_sensors01_guard(
            &mut self.data,
            &mut self.last_good,
            self.last_good_time_ms,
            self.now,
            &mut artifacts,
        );
        if use_sensors01 {
            self.last_good_time_ms = self.now;
        }
        update_temperature_state(&mut self.data, use_sensors01);
        self.update_faults_from_battery_data(env);
        self.publish_status(env);
        true
    }

    fn read_fresh_off_state(&mut self, env: &mut Env) -> bool {
        // `ReadFreshOffState` refuses a frame whose state word did not decode
        // rather than judging the cached state.
        if !self.read_status(env) || !self.last_state_decoded {
            return false;
        }
        matches!(self.data.state, BmsState::Idle | BmsState::Asleep)
            && self.admission.lock().unwrap().off_confirmed(self.index)
    }

    fn write_command(&mut self, cmd: BmsCommand, env: &mut Env) -> Result<(), NfcError> {
        if !self.tags_discovered
            && !self.discover_battery_tag(env) {
                self.stop_discovery(env);
                return Err(NfcError::Transient);
            }
        // `writeCommand` brackets the write with the suspend inhibitor.
        self.take_inhibitor(env);
        let bytes = cmd.word().to_le_bytes();
        let mut last_err = None;
        for _ in 0..MAX_READ_RETRIES {
            self.sync_now();
            if cmd == BmsCommand::On {
                let maintaining = self.admission.lock().unwrap().maintaining(self.index);
                if !maintaining {
                    self.ensure_fresh_vehicle_evidence(env);
                }
                let decision = self.admission.lock().unwrap().request_on(
                    self.index,
                    self.now,
                    env.live.max_voltage_delta_mv,
                );
                if let Err(reason) = decision {
                    if self.logged_admission != Some(reason) {
                        log::info!("battery {}: ON admission deferred: {}", self.index, reason);
                        self.logged_admission = Some(reason);
                    }
                    self.stop_discovery(env);
                    self.release_inhibitor(env);
                    self.sync_now();
                    return Err(NfcError::Transient);
                }
                // PM must see the possible supply BEFORE the wire write. New
                // activation fails closed if that publication cannot complete;
                // established supplies still get heartbeats during bus loss.
                if !self.publish_power_state(env) && !maintaining {
                    if self.logged_admission != Some("power publication unavailable") {
                        log::warn!("battery {}: ON refused: power interlock publication unavailable", self.index);
                        self.logged_admission = Some("power publication unavailable");
                    }
                    self.stop_discovery(env);
                    self.release_inhibitor(env);
                    self.sync_now();
                    return Err(NfcError::Transient);
                }
            } else if cmd == BmsCommand::Off {
                self.admission
                    .lock()
                    .unwrap()
                    .off_attempt(self.index, self.now);
                self.publish_power_state(env);
            }
            if cmd == BmsCommand::On && self.logged_admission.take().is_some() {
                log::info!("battery {}: ON admission granted", self.index);
            }
            match env.dev.write_binary(self.index, ADDR_COMMAND, &bytes) {
                Ok(()) => {
                    self.sync_now();
                    log::debug!("battery {}: {:?} command accepted", self.index, cmd);
                    self.last_cmd_time_ms = self.now;
                    self.note_comms_success(env);
                    self.stop_discovery(env);
                    self.release_inhibitor(env);
                    self.sync_now();
                    return Ok(());
                }
                Err(NfcError::ArbiterBusy) => {
                    match env.dev.select_tag(self.index, 0) {
                        // A departure from `SelectTag` is the write's result.
                        Err(NfcError::TagDeparted) => {
                            last_err = Some(NfcError::TagDeparted);
                            break;
                        }
                        Err(_) => last_err = Some(NfcError::ArbiterBusy),
                        Ok(()) => {}
                    }
                    continue;
                }
                Err(e) => {
                    last_err = Some(e);
                    break;
                }
            }
        }
        let e = last_err.unwrap_or(NfcError::Transient);
        if self.comms_fault_count == 0 || self.comms_fault_count.is_power_of_two() {
            log::warn!("battery {}: {:?} command failed: {:?}", self.index, cmd, e);
        }
        self.note_comms_failure(env);
        self.handle_nfc_error(e, env);
        self.stop_discovery(env);
        self.release_inhibitor(env);
        self.sync_now();
        Err(e)
    }

    fn write_off_command(&mut self, env: &mut Env) -> Result<(), NfcError> {
        self.write_command(BmsCommand::Off, env)
    }

    fn handle_nfc_error(&mut self, err: NfcError, env: &mut Env) {
        self.admission.lock().unwrap().invalidate(self.index);
        if self.logged_nfc_error != Some(err) {
            if err != NfcError::TagDeparted { log::warn!("battery {}: NFC error {:?}", self.index, err); }
            self.logged_nfc_error = Some(err);
        }
        match err {
            NfcError::TagDeparted => {
                self.prev_tag_present = false;
                self.handle_departure(env);
                self.queue.push_back(Ev::TagDeparted);
            }
            NfcError::MultipleTags => {}
            NfcError::Hal => {
                self.queue.push_back(Ev::Reinit);
            }
            NfcError::ArbiterBusy | NfcError::Transient => {}
        }
    }

    fn note_comms_failure(&mut self, env: &mut Env) {
        self.comms_fault_count += 1;
        if self.comms_fault_count.is_power_of_two() {
            log::warn!("battery {}: comms failure {} (status/heartbeat unavailable)", self.index, self.comms_fault_count);
        }
        if self.comms_fault_count >= MAX_COMMS_FAILURE_BEFORE_FAULT {
            self.set_fault(FAULT_BMS_COMMS_ERROR, true, env);
        }
    }

    fn note_comms_success(&mut self, env: &mut Env) {
        if self.comms_fault_count > 0 {
            log::info!("battery {}: comms recovered", self.index);
        }
        self.comms_fault_count = 0;
        self.logged_nfc_error = None;
        self.set_fault(FAULT_BMS_COMMS_ERROR, false, env);
    }

    /// How long an empty slot waits before checking the reader again. It
    /// follows the controller's own discovery period: there is no point
    /// looking faster than the reader polls the field, and a tag arrival wakes
    /// the wait immediately.
    fn absent_wait_ms(&self) -> u64 {
        u64::from(self.discovery_period())
    }

    fn absent_poll(&mut self, env: &mut Env) {
        // Wait for a reader notification and read only if something is pending.
        // A quiet slot costs one `poll(2)` per window instead of a detect every
        // 100 ms.
        self.sync_now();
        let window = self.absent_wait_ms();
        let budget = self
            .next_deadline()
            .map(|due| due.saturating_sub(self.now))
            .unwrap_or(window)
            .clamp(1, window);
        match env.dev.wait_event(self.index, budget as u32) {
            Ok(true) => {}
            Ok(false) => {
                self.sync_now();
                self.set_timer(Tk::AbsentPoll, self.now + budget, None);
                return;
            }
            Err(e) => {
                self.admission.lock().unwrap().invalidate(self.index);
                if e.is_hal() {
                    self.queue.push_back(Ev::Reinit);
                    return;
                }
                self.sync_now();
                self.set_timer(Tk::AbsentPoll, self.now + budget, None);
                return;
            }
        }
        match env.dev.detect_tags(self.index) {
            Ok(tags) => {
                if !tags.is_empty() {
                    // A foreign or ambiguous tag is not an arrival; the FSM
                    // stays in its current state and discovery retries.
                    if tags.len() > 1 || !tags[0].t2t {
                        self.admission.lock().unwrap().invalidate(self.index);
                        self.sync_now();
                        self.set_timer(Tk::AbsentPoll, self.now + window, None);
                        return;
                    }
                    self.prev_tag_present = true;
                    self.tags_discovered = true;
                    self.note_tag_present(&tags[0].uid);
                    self.queue.push_back(Ev::TagArrived);
                    return;
                }
                self.sync_now();
                self.admission.lock().unwrap().absent(self.index, self.now);
                self.publish_power_state(env);
                self.set_timer(Tk::AbsentPoll, self.now + window, None);
            }
            Err(e) => {
                self.admission.lock().unwrap().invalidate(self.index);
                if e.is_hal() {
                    self.queue.push_back(Ev::Reinit);
                    return;
                }
                self.sync_now();
                self.set_timer(Tk::AbsentPoll, self.now + window, None);
            }
        }
    }

    fn presence_poll(&mut self, env: &mut Env) {
        // Protect every tag transaction with the suspend inhibitor; presence
        // retry reads run outside any holding state, so bracket them here.
        self.take_inhibitor(env);
        let ok = self.read_status(env);
        self.release_inhibitor(env);
        if ok {
            self.queue.push_back(Ev::CheckPresenceReady);
            return;
        }
        // Exponential backoff 100 → 200 → 400 → 800 → 1000 ms (capped): a full
        // frame with double-read verification per attempt is expensive on a tag
        // answering garbage, so the retry rate settles low.
        self.presence_backoff = (self.presence_backoff * 2).min(T_CHECK_PRESENCE_POLL_MAX);
        self.set_timer(Tk::PresencePoll, self.now + self.presence_backoff, None);
    }

    // --------------------------------------------------------------- faults

    fn set_fault(&mut self, f: Fault, present: bool, env: &mut Env) {
        let ev = self.faults.set(f, present, self.now);
        self.pump_fault_events(ev, env);
    }

    fn raise_nfc_reader_error(&mut self, env: &mut Env) {
        if self.nfc_reader_error_raised {
            return;
        }
        self.nfc_reader_error_raised = true;
        self.set_fault(FAULT_NFC_READER_ERROR, true, env);
    }

    fn clear_nfc_reader_error(&mut self, env: &mut Env) {
        if !self.nfc_reader_error_raised {
            return;
        }
        self.nfc_reader_error_raised = false;
        self.set_fault(FAULT_NFC_READER_ERROR, false, env);
    }

    fn pump_fault_events(&mut self, events: Vec<FaultEvent>, env: &mut Env) {
        for e in events {
            match e {
                FaultEvent::Activated(f) => {
                    // `activateFaultLocked` refuses a comms fault raised while
                    // the pack is not expected to be present; the fault is
                    // still latched so a later clear reports normally.
                    if f == FAULT_BMS_COMMS_ERROR && !self.in_state(St::TagPresent) {
                        continue;
                    }
                    if fault_is_critical(f) {
                        self.send_not_present(env);
                    }
                    self.report_fault(f, true, env);
                }
                FaultEvent::Deactivated(f) => self.report_fault(f, false, env),
            }
        }
    }

    fn report_fault(&mut self, f: Fault, present: bool, env: &mut Env) {
        let group = format!("battery:{}", self.index);
        let code = format!("{f}");
        let desc = fault_description(f);
        if present { log::warn!("battery {}: fault {} raised ({})", self.index, code, desc); }
        else { log::info!("battery {}: fault {} cleared ({})", self.index, code, desc); }
        let key = self.battery_key();
        if present {
            let _ = env.bus.fault_raise(&group, &code, desc);
            let _ = env
                .bus
                .state_push(key, &[("fault".to_string(), Val::Text(code))]);
        } else {
            let _ = env.bus.fault_clear(&group, &code);
            let _ = env
                .bus
                .state_push(key, &[("fault".to_string(), Val::Text(String::new()))]);
        }
    }

    fn update_faults_from_battery_data(&mut self, env: &mut Env) {
        // The pack cannot directly report a broken signal wire, but
        // simultaneous cell over- and under-voltage (faults 9 and 11) indicates
        // that condition: map it to fault 5 and suppress faults 9 and 11.
        let wire = |code: u16| fault_bit(code, 9) && fault_bit(code, 11);
        let present_of = |code: u16, fault: u8| match fault {
            5 => wire(code),
            9 | 11 => fault_bit(code, fault) && !wire(code),
            _ => fault_bit(code, fault),
        };
        let prev = self.prev_data.fault_code;
        let cur = self.data.fault_code;
        for bit in 0..FAULT_HW_COUNT {
            let fault = bit + 1;
            let present = present_of(cur, fault);
            if present != present_of(prev, fault) {
                self.set_fault(fault, present, env);
            }
        }
    }

    fn send_not_present(&mut self, env: &mut Env) {
        self.data = BmsData::default();
        self.publish_status(env);
    }

    fn handle_departure(&mut self, env: &mut Env) {
        if self.current_tag_uid.is_some() { log::info!("battery {}: pack departed", self.index); }
        self.logged_admission = None;
        self.sync_now();
        self.admission.lock().unwrap().absent(self.index, self.now);
        self.current_tag_uid = None;
        self.fresh = TagFreshness::default();
        self.data = BmsData::default();
        let ev = self.faults.clear_below(FAULT_NFC_READER_ERROR, self.now);
        self.pump_fault_events(ev, env);
        self.publish_status(env);
    }

    // -------------------------------------------------------------- publishing

    fn battery_key(&self) -> scootie_bus::state_keys_capnp::StateKey {
        if self.index == 0 {
            StateKey::Battery0
        } else {
            StateKey::Battery1
        }
    }

    fn note_frame_freshness(&mut self) {
        if !self.fresh.unconfirmed {
            return;
        }
        if !self.fresh.have_frame {
            self.fresh.frame = self.data.clone();
            self.fresh.have_frame = true;
            return;
        }
        if status_frame_changed(&self.data, &self.fresh.frame) {
            self.fresh.unconfirmed = false;
            self.clear_timer(Tk::Confirm);
            return;
        }
        if self.fresh.expired(self.now) {
            self.fresh.unconfirmed = false;
            self.clear_timer(Tk::Confirm);
            return;
        }
        self.arm_confirm_read();
    }

    fn publish_power_state(&mut self, env: &mut Env) -> bool {
        self.sync_now();
        let off = self
            .admission
            .lock()
            .unwrap()
            .power_confirmed_off(self.index, self.now);
        if self.published_generation != env.bus.generation() {
            self.published_power_off = None;
        }
        if self.published_power_off == Some(off) {
            return true;
        }
        if env
            .bus
            .state_push(
                self.battery_key(),
                &[("power-confirmed-off".into(), Val::Bool(off))],
            )
            .is_ok()
        {
            self.published_power_off = Some(off);
            self.published_generation = env.bus.generation();
            true
        } else {
            false
        }
    }

    /// The `battery:N` fields whose value changed since the last publish.
    /// Sending only changed fields avoids redundant IPC and allocations;
    /// `resync` forces a full push after a reconnect, where the broker's copy
    /// may predate this session.
    fn changed_fields(&self, prev: &BmsData, off: bool, resync: bool) -> Vec<(String, Val)> {
        let d = &self.data;
        let mut out: Vec<(String, Val)> = Vec::with_capacity(20);
        let text = |k: &str, v: String| (k.to_string(), Val::Text(v));
        if resync || d.present != prev.present {
            out.push(text("present", d.present.to_string()));
        }
        if resync || self.published_power_off != Some(off) {
            out.push(text("power-confirmed-off", off.to_string()));
        }
        if resync || d.state != prev.state {
            out.push(text("state", d.state.as_str().into()));
        }
        if resync || d.voltage != prev.voltage {
            out.push(text("voltage", d.voltage.to_string()));
        }
        if resync || d.current != prev.current {
            out.push(text("current", d.current.to_string()));
        }
        if resync || d.charge != prev.charge {
            out.push(text("charge", d.charge.to_string()));
        }
        if resync || d.temperature != prev.temperature {
            for i in 0..4 {
                out.push(text(
                    &format!("temperature:{i}"),
                    d.temperature[i].to_string(),
                ));
            }
        }
        if resync || d.temperature_state != prev.temperature_state {
            out.push(text(
                "temperature-state",
                d.temperature_state.as_str().into(),
            ));
        }
        if resync || d.cycle_count != prev.cycle_count {
            out.push(text("cycle-count", d.cycle_count.to_string()));
        }
        if resync || d.state_of_health != prev.state_of_health {
            out.push(text("state-of-health", d.state_of_health.to_string()));
        }
        if resync || d.remaining_capacity != prev.remaining_capacity {
            out.push(text("remaining-capacity", d.remaining_capacity.to_string()));
        }
        if resync || d.full_capacity != prev.full_capacity {
            out.push(text("full-capacity", d.full_capacity.to_string()));
        }
        if resync || d.fault_code != prev.fault_code {
            out.push(text("fault-code", d.fault_code.to_string()));
        }
        if resync || d.low_soc != prev.low_soc {
            out.push(text("low-soc", d.low_soc.to_string()));
        }
        if resync || d.serial_number != prev.serial_number {
            out.push(text("serial-number", d.serial_number.clone()));
        }
        if resync || d.manufacturing_date != prev.manufacturing_date {
            out.push(text("manufacturing-date", d.manufacturing_date.clone()));
        }
        if resync || d.fw_version != prev.fw_version {
            out.push(text("fw-version", d.fw_version.clone()));
        }
        out
    }

    fn publish_status(&mut self, env: &mut Env) {
        self.note_frame_freshness();
        // The shared admission coordinator gates BEFORE every ON. A cached bus
        // voltage must not turn off an established supply after activation.
        self.sync_now();
        let off = self
            .admission
            .lock()
            .unwrap()
            .power_confirmed_off(self.index, self.now);
        let resync =
            self.published_generation != env.bus.generation() || self.published_power_off.is_none();
        let payload = self.changed_fields(&self.prev_data, off, resync);
        if payload.is_empty() {
            // Nothing measured moved: no IPC at all, as `ipc_tx_send` did.
            self.prev_data = self.data.clone();
            return;
        }
        log::debug!(
            "battery {}: publish {} field(s) state={:?} soc={} voltage={}mV current={}mA temp={:?}",
            self.index,
            payload.len(),
            self.data.state,
            self.data.charge,
            self.data.voltage,
            self.data.current,
            self.data.temperature
        );
        if env.bus.state_push(self.battery_key(), &payload).is_ok() {
            self.published_power_off = Some(off);
            self.published_generation = env.bus.generation();
            self.prev_data = self.data.clone();
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/reader_clock_tests.rs"]
mod clock_tests;
