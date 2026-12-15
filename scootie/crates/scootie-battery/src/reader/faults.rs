//! Fault management and pack departure handling.

use super::fsm::St;
use super::{Env, Reader};
use crate::consts::*;
use crate::data::{BmsData, TagFreshness};
use crate::faults::FaultEvent;
use scootie_bus::broker::Val;

impl Reader {
    pub(super) fn set_fault(&mut self, f: Fault, present: bool, env: &mut Env) {
        let ev = self.faults.set(f, present, self.now);
        self.pump_fault_events(ev, env);
    }

    pub(super) fn raise_nfc_reader_error(&mut self, env: &mut Env) {
        if self.nfc_reader_error_raised {
            return;
        }
        self.nfc_reader_error_raised = true;
        self.set_fault(FAULT_NFC_READER_ERROR, true, env);
    }

    pub(super) fn clear_nfc_reader_error(&mut self, env: &mut Env) {
        if !self.nfc_reader_error_raised {
            return;
        }
        self.nfc_reader_error_raised = false;
        self.set_fault(FAULT_NFC_READER_ERROR, false, env);
    }

    pub(super) fn pump_fault_events(&mut self, events: Vec<FaultEvent>, env: &mut Env) {
        for e in events {
            match e {
                FaultEvent::Activated(f) => {
                    // Ignore a comms fault raised while the pack is not
                    // expected to be present; the fault stays latched so a
                    // later clear reports normally.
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
        if present {
            log::warn!("battery {}: fault {} raised ({})", self.index, code, desc);
        } else {
            log::info!("battery {}: fault {} cleared ({})", self.index, code, desc);
        }
        let key = self.battery_key();
        if present {
            let _ = env.bus.fault_raise(&group, &code);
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

    pub(super) fn update_faults_from_battery_data(&mut self, env: &mut Env) {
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

    pub(super) fn handle_departure(&mut self, env: &mut Env) {
        if self.current_tag_uid.is_some() {
            log::info!("battery {}: pack departed", self.index);
        }
        self.logged_admission = None;
        self.closed_cmd_ok = false;
        self.closed_cmd_retries = 0;
        self.closed_wake_followup = false;
        self.sync_now();
        self.admission.lock().absent(self.index, self.now);
        self.current_tag_uid = None;
        self.fresh = TagFreshness::default();
        self.data = BmsData::default();
        let ev = self.faults.clear_below(FAULT_NFC_READER_ERROR, self.now);
        self.pump_fault_events(ev, env);
        self.publish_status(env);
    }
}
