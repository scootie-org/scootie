//! Conservative two-pack admission. This mutex protects decisions only: never
//! hold it across NFC, bus or filesystem I/O. A failed ON may still energize a
//! pack, so its reservation survives errors, lost tags and changed UIDs until
//! a genuinely changed frame positively confirms OFF.
use parking_lot::Mutex;
use std::sync::Arc;

use crate::{
    consts::BmsState,
    data::{is_battery_empty, status_frame_changed, BmsData},
    reader::VehicleState,
};

pub const POLL_MS: u64 = 3_000;
const MAX_AGE: u64 = 10_000;
const STABLE_MS: u64 = 6_000;
const ON_SETTLE: u64 = 10_000;
const FRAME_LIMIT: u64 = 2_000;
const ACQUISITION_SKEW: u64 = 1_000;

pub type SharedAdmission = Arc<Mutex<Admission>>;

#[derive(Default)]
struct Slot {
    monitored: bool,
    eligible: bool,
    uid: Vec<u8>,
    frame: Option<BmsData>,
    written: Option<u64>,
    observed: u64,
    valid: bool,
    absent: bool,
    held: bool,
    active: bool,
    on_at: u64,
    off_at: Option<u64>,
    history: Vec<(u64, BmsData)>,
    round: u64,
    want_on: bool,
}
impl Slot {
    fn fresh(&self, now: u64) -> bool {
        self.valid
            && now.saturating_sub(self.observed) <= MAX_AGE
            && self
                .written
                .is_some_and(|t| now.saturating_sub(t) <= MAX_AGE)
    }
    fn usable(&self) -> bool {
        self.eligible
            && self
                .frame
                .as_ref()
                .is_some_and(|d| d.fault_code == 0 && !is_battery_empty(d))
    }
    fn append(&mut self, at: u64, data: BmsData) {
        if self
            .history
            .last()
            .is_some_and(|(t, _)| at.saturating_sub(*t) > MAX_AGE)
        {
            self.history.clear();
        }
        self.history.push((at, data));
        while self.history.len() > 3 && at.saturating_sub(self.history[1].0) >= STABLE_MS {
            self.history.remove(0);
        }
    }
    fn stable(&self, now: u64) -> bool {
        let (Some(first), Some(last)) = (self.history.first(), self.history.last()) else {
            return false;
        };
        if !self.fresh(now) || self.history.len() < 3 || last.0.saturating_sub(first.0) < STABLE_MS
        {
            return false;
        }
        let mut lo = u64::MAX;
        let mut hi = 0;
        for (_, d) in &self.history {
            if !(-1000..=1000).contains(&d.current) {
                return false;
            }
            lo = lo.min(d.voltage);
            hi = hi.max(d.voltage);
        }
        hi - lo <= 100
    }
}
#[derive(Clone)]
struct Acquisition {
    start: u64,
    end: u64,
    complete: u64,
    data: BmsData,
}
struct Round {
    id: u64,
    opened: u64,
    claimed: [bool; 2],
    samples: [Option<Acquisition>; 2],
}

pub struct Admission {
    slots: [Slot; 2],
    coordinated: bool,
    vehicle: VehicleState,
    vehicle_observed: Option<u64>,
    round: Option<Round>,
    next_id: u64,
    next_poll: u64,
    paired: Option<(u64, u64)>,
    wake_cb: Option<Arc<dyn Fn() + Send + Sync>>,
}
impl Admission {
    pub fn new() -> SharedAdmission {
        Arc::new(Mutex::new(Self {
            slots: [Slot::default(), Slot::default()],
            coordinated: false,
            vehicle: VehicleState::Other,
            vehicle_observed: None,
            round: None,
            next_id: 0,
            next_poll: 0,
            paired: None,
            wake_cb: None,
        }))
    }
    pub fn set_wake(&mut self, cb: Arc<dyn Fn() + Send + Sync>) {
        self.wake_cb = Some(cb);
    }
    pub fn set_want_on(&mut self, index: usize, want: bool) -> Option<Arc<dyn Fn() + Send + Sync>> {
        let prev = self.slots[index].want_on;
        self.slots[index].want_on = want;
        if want && !prev {
            self.wake_cb.clone()
        } else {
            None
        }
    }
    pub fn poll_needed(&self, index: usize) -> bool {
        self.coordinated
            && self.slots.iter().all(|s| s.eligible)
            && (self.slots.iter().any(|s| s.want_on)
                || self.round.as_ref().is_some_and(|r| !r.claimed[index]))
    }
    pub fn configure(&mut self, index: usize, eligible: bool) {
        let changed = !self.slots[index].monitored || self.slots[index].eligible != eligible;
        self.slots[index].monitored = true;
        self.slots[index].eligible = eligible;
        self.coordinated |= self.slots.iter().all(|s| s.eligible);
        if changed {
            self.invalidate_pair();
        }
    }
    pub fn dual(&mut self, enabled: bool) {
        if self.slots[1].monitored {
            self.configure(1, enabled);
        }
    }
    /// Both slots are eligible, so admission runs coordinated rounds. The
    /// flag deliberately latches: a role change must not forget a supply that
    /// may be live, and the single-pack path is the one that needs no tick.
    pub fn coordinated(&self) -> bool {
        self.coordinated
    }
    pub fn vehicle(&mut self, state: VehicleState, now: u64) {
        if self.vehicle != state {
            self.invalidate_pair();
        }
        self.vehicle = state;
        self.vehicle_observed = Some(now);
    }
    pub fn vehicle_unavailable(&mut self) {
        self.vehicle = VehicleState::Other;
        self.vehicle_observed = None;
        self.invalidate_pair();
    }
    fn invalidate_pair(&mut self) {
        self.round = None;
        self.paired = None;
        for s in &mut self.slots {
            s.history.clear();
        }
    }
    pub fn tag(&mut self, index: usize, uid: &[u8]) {
        if self.slots[index].uid == uid {
            return;
        }
        self.invalidate_pair();
        let s = &mut self.slots[index];
        // Even a different UID is not evidence that the old supply stopped.
        s.uid = uid.to_vec();
        s.frame = None;
        s.written = None;
        s.valid = false;
        s.absent = false;
    }
    pub fn invalidate(&mut self, index: usize) {
        self.slots[index].valid = false;
        self.slots[index].absent = false;
        self.invalidate_pair();
    }
    pub fn absent(&mut self, index: usize, now: u64) {
        self.invalidate(index);
        let s = &mut self.slots[index];
        s.absent = !s.held;
        s.observed = now;
    }
    pub fn claim(&mut self, index: usize, now: u64) -> Option<u64> {
        if !self.coordinated || !self.slots.iter().all(|s| s.eligible) {
            return None;
        }
        if self
            .round
            .as_ref()
            .is_some_and(|r| now.saturating_sub(r.opened) > MAX_AGE)
        {
            self.invalidate_pair();
        }
        let mut opened_new = false;
        if self.round.is_none() && now >= self.next_poll {
            self.next_id += 1;
            self.next_poll = now + POLL_MS;
            self.round = Some(Round {
                id: self.next_id,
                opened: now,
                claimed: [false; 2],
                samples: [None, None],
            });
            opened_new = true;
        }
        let r = self.round.as_mut()?;
        if r.claimed[index] {
            return None;
        }
        r.claimed[index] = true;
        let id = r.id;
        if opened_new {
            if let Some(cb) = &self.wake_cb {
                cb();
            }
        }
        Some(id)
    }
    pub fn observe(
        &mut self,
        index: usize,
        data: BmsData,
        start: u64,
        end: u64,
        complete: u64,
        round: Option<u64>,
    ) {
        let s = &mut self.slots[index];
        if s.frame
            .as_ref()
            .is_some_and(|old| status_frame_changed(old, &data))
        {
            s.written = Some(complete);
        }
        s.observed = complete;
        s.absent = false;
        s.round = round.unwrap_or(0);
        s.valid = data.present
            && data.voltage > 0
            && matches!(
                data.state,
                BmsState::Active | BmsState::Idle | BmsState::Asleep
            )
            && s.written
                .is_some_and(|at| complete.saturating_sub(at) <= MAX_AGE);
        s.frame = Some(data.clone());
        if s.valid {
            if data.state == BmsState::Active {
                s.held = true;
                s.active = true;
            } else if s
                .off_at
                .is_some_and(|off| s.written.is_some_and(|at| at > off))
                || (s.off_at.is_none()
                    && (s.active || complete.saturating_sub(s.on_at) >= ON_SETTLE))
            {
                let released = s.held;
                s.held = false;
                s.active = false;
                s.off_at = None;
                if released {
                    self.invalidate_pair();
                }
            }
        }
        if !self.coordinated {
            return;
        }
        let Some(id) = round else {
            self.invalidate_pair();
            return;
        };
        let valid = self.slots[index].fresh(complete);
        let Some(r) = self.round.as_mut() else {
            return;
        };
        if r.id != id
            || !r.claimed[index]
            || start < r.opened
            || end < start
            || complete < end
            || complete.saturating_sub(start) > FRAME_LIMIT
            || complete.saturating_sub(r.opened) > MAX_AGE
            || !valid
        {
            self.invalidate_pair();
            return;
        }
        r.samples[index] = Some(Acquisition {
            start,
            end,
            complete,
            data,
        });
        let [Some(a), Some(b)] = &r.samples else {
            return;
        };
        let first = a.start.min(b.start);
        if a.end.max(b.end).saturating_sub(first) > ACQUISITION_SKEW
            || !self.slots.iter().all(|s| s.fresh(complete))
            || self.slots[0].observed != a.complete
            || self.slots[1].observed != b.complete
        {
            self.invalidate_pair();
            return;
        }
        let samples = [a.clone(), b.clone()];
        for (s, a) in self.slots.iter_mut().zip(samples) {
            s.append(a.start, a.data);
        }
        self.paired = Some((id, first));
        self.round = None;
    }
    pub fn vehicle_fresh(&self, now: u64) -> bool {
        self.vehicle_observed
            .is_some_and(|at| now.saturating_sub(at) <= MAX_AGE)
    }
    pub fn check_on(&self, index: usize, now: u64, max_delta: u64) -> Result<(), &'static str> {
        let s = &self.slots[index];
        let peer = &self.slots[1 - index];
        if !s.eligible {
            return Err("inactive role");
        }
        if s.off_at.is_some() {
            return Err("waiting for fresh OFF confirmation");
        }
        // Preserve an established supply even if the bus is unavailable or the
        // scooter has entered drive. Unknown peers must never evict it.
        if s.held && s.active {
            return Ok(());
        }
        if !self.vehicle_fresh(now)
            || !matches!(
                self.vehicle,
                VehicleState::Parked | VehicleState::Standby | VehicleState::WaitingSeatbox
            )
        {
            return Err("waiting for fresh parked vehicle state");
        }
        if self.coordinated {
            if s.held {
                return if now.saturating_sub(s.on_at) <= ON_SETTLE {
                    Ok(())
                } else {
                    Err("waiting for ON confirmation")
                };
            }
            if !s.fresh(now) || !s.usable() {
                return Err("waiting for fresh usable pack");
            }
            if peer.monitored {
                let absent = peer.absent && now.saturating_sub(peer.observed) <= MAX_AGE;
                if !absent && !peer.fresh(now) {
                    return Err("waiting for fresh peer");
                }
                if peer.held {
                    if !peer.active || peer.off_at.is_some() {
                        return Err("waiting for peer power confirmation");
                    }
                    if peer
                        .frame
                        .as_ref()
                        .is_some_and(|d| d.fault_code != 0 || is_battery_empty(d))
                    {
                        return Err("peer empty or faulted");
                    }
                    if self.vehicle != VehicleState::Parked {
                        return Err("second supply requires parked");
                    }
                    if !self.paired.is_some_and(|(id, at)| {
                        now.saturating_sub(at) <= MAX_AGE && s.round == id && peer.round == id
                    }) || !s.stable(now)
                        || !peer.stable(now)
                    {
                        return Err("waiting for paired stable low-load readings");
                    }
                    // A zero setting cannot disable an electrical safety guard.
                    let delta = if max_delta == 0 {
                        1_000
                    } else {
                        max_delta.min(1_000)
                    };
                    let limit = delta - 100.min(delta / 10);
                    if s.history.iter().any(|(_, a)| {
                        peer.history
                            .iter()
                            .any(|(_, b)| a.voltage.abs_diff(b.voltage) > limit)
                    }) {
                        return Err("voltage difference too large");
                    }
                } else if !absent && peer.usable() {
                    if let (Some(a), Some(b)) = (s.frame.as_ref(), peer.frame.as_ref()) {
                        if b.voltage > a.voltage
                            || (b.voltage == a.voltage && b.charge > a.charge)
                            || (b.voltage == a.voltage && b.charge == a.charge && index > 0)
                        {
                            return Err("higher-voltage pack selected");
                        }
                    }
                }
            }
        }
        Ok(())
    }
    pub fn request_on(
        &mut self,
        index: usize,
        now: u64,
        max_delta: u64,
    ) -> Result<(), &'static str> {
        self.check_on(index, now, max_delta)?;
        if !self.slots[index].held {
            self.invalidate_pair();
            let s = &mut self.slots[index];
            s.held = true;
            s.active = false;
            s.on_at = now;
        }
        Ok(())
    }
    pub fn off_attempt(&mut self, index: usize, now: u64) {
        self.invalidate_pair();
        let s = &mut self.slots[index];
        if s.held && s.off_at.is_none() {
            s.off_at = Some(now);
        }
    }
    pub fn waiting(&self, index: usize, state: BmsState) -> bool {
        let s = &self.slots[index];
        self.coordinated
            && !s.held
            && s.off_at.is_none()
            && matches!(state, BmsState::Idle | BmsState::Asleep)
    }
    pub fn off_confirmed(&self, index: usize) -> bool {
        !self.slots[index].held && self.slots[index].off_at.is_none()
    }
    pub fn maintaining(&self, index: usize) -> bool {
        self.slots[index].held && self.slots[index].active
    }
    pub fn power_confirmed_off(&self, index: usize, now: u64) -> bool {
        let s = &self.slots[index];
        self.off_confirmed(index)
            && ((s.absent && now.saturating_sub(s.observed) <= MAX_AGE)
                || (s.fresh(now)
                    && s.frame
                        .as_ref()
                        .is_some_and(|d| matches!(d.state, BmsState::Idle | BmsState::Asleep))))
    }
}

#[cfg(test)]
#[path = "../tests/unit/admission.rs"]
mod tests;
