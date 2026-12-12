//! NFC HAL I/O, discovery, polling, command writes, and comms accounting.

use super::fsm::{Ev, St};
use super::{Env, Reader, Tk};
use crate::bus::{inhibitor_member, SET_POWER_INHIBITS};
use crate::consts::*;
use crate::data::{apply_sensors01_guard, decode_status_blocks, update_temperature_state};
use crate::device::NfcError;

impl Reader {
    /// `takeInhibitor`: hold this reader's member in pm's `power:inhibits`
    /// set for the NFC critical section. Bus operations have a bounded deadline;
    /// the independently published possible-supply interlock prevents suspend
    /// if an ON may have reached the pack. New ON requires that publication.
    pub(super) fn take_inhibitor(&mut self, env: &mut Env) {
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
    pub(super) fn release_inhibitor(&mut self, env: &mut Env) {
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
    pub(super) fn start_discovery(&mut self, env: &mut Env) -> Result<(), NfcError> {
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

    pub(super) fn stop_discovery(&mut self, env: &mut Env) {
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
            self.admission.lock().absent(self.index, self.now);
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
        self.admission.lock().tag(self.index, uid);
        log::info!("battery {}: pack detected", self.index);
        self.current_tag_uid = Some(uid.to_vec());
        self.fresh.mark(self.now);
        self.arm_confirm_read();
    }

    pub(super) fn arm_confirm_read(&mut self) {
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

    pub(super) fn read_status_action(&mut self, env: &mut Env) {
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

    pub(super) fn read_status(&mut self, env: &mut Env) -> bool {
        self.read_status_round(env, None)
    }

    pub(super) fn read_status_round(&mut self, env: &mut Env, round: Option<u64>) -> bool {
        let ok = self.acquire_status(env, round);
        if !ok {
            self.admission.lock().invalidate(self.index);
        }
        ok
    }

    fn acquire_status(&mut self, env: &mut Env, round: Option<u64>) -> bool {
        self.sync_now();
        self.last_state_decoded = false;
        if !self.tags_discovered && !self.discover_battery_tag(env) {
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
            self.admission.lock().invalidate(self.index);
            return true;
        }
        // `parseStatusData` clears the zero-data fault on a decoded frame, and
        // reports whether the frame actually carried a state word.
        self.set_fault(FAULT_BMS_ZERO_DATA, false, env);
        self.last_state_decoded = s1.len() >= 16;
        if self.last_state_decoded && previous_state != self.data.state {
            log::info!(
                "battery {}: pack state {:?} -> {:?}",
                self.index,
                previous_state,
                self.data.state
            );
        }

        // Admission sees only complete, raw NFC measurements. UI substitution
        // and the tag-freshness timeout must never manufacture safety evidence.
        if s0.len() >= 16 && s1.len() >= 16 && s2.len() >= 16 {
            self.admission.lock().observe(
                self.index,
                self.data.clone(),
                acquisition_start,
                acquisition_end,
                acquisition_complete,
                round,
            );
        } else {
            self.admission.lock().invalidate(self.index);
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

    pub(super) fn read_fresh_off_state(&mut self, env: &mut Env) -> bool {
        // `ReadFreshOffState` refuses a frame whose state word did not decode
        // rather than judging the cached state.
        if !self.read_status(env) || !self.last_state_decoded {
            return false;
        }
        matches!(self.data.state, BmsState::Idle | BmsState::Asleep)
            && self.admission.lock().off_confirmed(self.index)
    }

    pub(super) fn write_command(&mut self, cmd: BmsCommand, env: &mut Env) -> Result<(), NfcError> {
        if !self.tags_discovered && !self.discover_battery_tag(env) {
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
                let maintaining = self.admission.lock().maintaining(self.index);
                if !maintaining {
                    self.ensure_fresh_vehicle_evidence(env);
                }
                let decision = self.admission.lock().request_on(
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
                        log::warn!(
                            "battery {}: ON refused: power interlock publication unavailable",
                            self.index
                        );
                        self.logged_admission = Some("power publication unavailable");
                    }
                    self.stop_discovery(env);
                    self.release_inhibitor(env);
                    self.sync_now();
                    return Err(NfcError::Transient);
                }
            } else if cmd == BmsCommand::Off {
                self.admission.lock().off_attempt(self.index, self.now);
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

    pub(super) fn write_off_command(&mut self, env: &mut Env) -> Result<(), NfcError> {
        self.write_command(BmsCommand::Off, env)
    }

    fn handle_nfc_error(&mut self, err: NfcError, env: &mut Env) {
        self.admission.lock().invalidate(self.index);
        if self.logged_nfc_error != Some(err) {
            if err != NfcError::TagDeparted {
                log::warn!("battery {}: NFC error {:?}", self.index, err);
            }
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
            log::warn!(
                "battery {}: comms failure {} (status/heartbeat unavailable)",
                self.index,
                self.comms_fault_count
            );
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
    pub(super) fn absent_wait_ms(&self) -> u64 {
        u64::from(self.discovery_period())
    }

    pub(super) fn absent_poll(&mut self, env: &mut Env) {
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
                self.admission.lock().invalidate(self.index);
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
                        self.admission.lock().invalidate(self.index);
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
                self.admission.lock().absent(self.index, self.now);
                self.publish_power_state(env);
                self.set_timer(Tk::AbsentPoll, self.now + window, None);
            }
            Err(e) => {
                self.admission.lock().invalidate(self.index);
                if e.is_hal() {
                    self.queue.push_back(Ev::Reinit);
                    return;
                }
                self.sync_now();
                self.set_timer(Tk::AbsentPoll, self.now + window, None);
            }
        }
    }

    pub(super) fn presence_poll(&mut self, env: &mut Env) {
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
}
