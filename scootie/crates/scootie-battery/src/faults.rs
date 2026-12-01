//! The fault manager: a debounced, change-detecting mirror of
//! `battery-service/battery/fault.go`. Pure — it returns the activation /
//! deactivation events and lets the reader do the bus side effects.

use std::collections::BTreeMap;

use crate::consts::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultEvent {
    Activated(Fault),
    Deactivated(Fault),
}

#[derive(Clone, Debug, Default)]
struct State {
    present: bool,
    pending_set: bool,
    pending_reset: bool,
    set_at: Option<u64>,
    reset_at: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct FaultManager {
    st: BTreeMap<Fault, State>,
}

impl Default for FaultManager {
    fn default() -> Self {
        FaultManager::new()
    }
}

impl FaultManager {
    pub fn new() -> FaultManager {
        let mut st = BTreeMap::new();
        for f in 1..=FAULT_HW_COUNT {
            st.insert(f, State::default());
        }
        for f in [
            FAULT_BMS_NOT_FOLLOWING_CMD,
            FAULT_BMS_ZERO_DATA,
            FAULT_BMS_COMMS_ERROR,
            FAULT_NFC_READER_ERROR,
        ] {
            st.insert(f, State::default());
        }
        FaultManager { st }
    }

    pub fn is_present(&self, f: Fault) -> bool {
        self.st.get(&f).map(|s| s.present).unwrap_or(false)
    }

    /// `setFault` — request a fault's presence, honouring the debounce.
    pub fn set(&mut self, f: Fault, present: bool, now: u64) -> Vec<FaultEvent> {
        let mut out = Vec::new();
        self.set_one(f, present, now, &mut out);
        out
    }

    fn set_one(&mut self, f: Fault, present: bool, now: u64, out: &mut Vec<FaultEvent>) {
        let (ds, dr) = fault_debounce(f);
        let s = self.st.entry(f).or_default();
        if s.present == present && !s.pending_set && !s.pending_reset {
            return;
        }
        // A fresh request cancels whichever debounce was pending.
        s.pending_set = false;
        s.set_at = None;
        s.pending_reset = false;
        s.reset_at = None;

        if present {
            if ds == 0 {
                self.activate(f, now, out);
            } else {
                s.pending_set = true;
                s.set_at = Some(now + ds);
            }
        } else {
            if !s.present {
                return;
            }
            if dr == 0 {
                self.deactivate(f, out);
            } else {
                s.pending_reset = true;
                s.reset_at = Some(now + dr);
            }
        }
    }

    fn activate(&mut self, f: Fault, now: u64, out: &mut Vec<FaultEvent>) {
        if fault_is_critical(f) {
            let lesser: Vec<Fault> = self
                .st
                .iter()
                .filter(|(g, s)| **g < f && s.present)
                .map(|(g, _)| *g)
                .collect();
            for g in lesser {
                self.set_one(g, false, now, out);
            }
        }
        if let Some(s) = self.st.get_mut(&f) {
            s.present = true;
            s.pending_set = false;
            s.set_at = None;
        }
        out.push(FaultEvent::Activated(f));
    }

    fn deactivate(&mut self, f: Fault, out: &mut Vec<FaultEvent>) {
        if let Some(s) = self.st.get_mut(&f) {
            s.present = false;
            s.pending_reset = false;
            s.reset_at = None;
        }
        out.push(FaultEvent::Deactivated(f));
    }

    /// Fire whatever debounce has elapsed by `now`, in fault order.
    pub fn tick(&mut self, now: u64) -> Vec<FaultEvent> {
        let due: Vec<(Fault, bool)> = self
            .st
            .iter()
            .filter_map(|(f, s)| {
                if s.pending_set && s.set_at.is_some_and(|d| d <= now) {
                    Some((*f, true))
                } else if s.pending_reset && s.reset_at.is_some_and(|d| d <= now) {
                    Some((*f, false))
                } else {
                    None
                }
            })
            .collect();
        let mut out = Vec::new();
        for (f, present) in due {
            if present {
                self.activate(f, now, &mut out);
            } else {
                self.deactivate(f, &mut out);
            }
        }
        out
    }

    pub fn next_deadline(&self) -> Option<u64> {
        self.st
            .values()
            .filter_map(|s| {
                let a = if s.pending_set { s.set_at } else { None };
                let b = if s.pending_reset { s.reset_at } else { None };
                match (a, b) {
                    (Some(x), Some(y)) => Some(x.min(y)),
                    (Some(x), None) => Some(x),
                    (None, Some(y)) => Some(y),
                    (None, None) => None,
                }
            })
            .min()
    }

    /// Cancel all pending debounce timers without changing presence or
    /// already-published faults, so no pending activation can fire after stop.
    pub fn cancel_pending(&mut self) {
        for s in self.st.values_mut() {
            s.pending_set = false;
            s.pending_reset = false;
            s.set_at = None;
            s.reset_at = None;
        }
    }

    /// Clear every fault below `f` (used on tag departure, which clears
    /// pack-reported faults but leaves the reader-error fault alone).
    pub fn clear_below(&mut self, f: Fault, now: u64) -> Vec<FaultEvent> {
        let targets: Vec<Fault> = self
            .st
            .iter()
            .filter(|(g, _)| **g < f)
            .map(|(g, _)| *g)
            .collect();
        let mut out = Vec::new();
        for g in targets {
            self.set_one(g, false, now, &mut out);
        }
        out
    }
}
