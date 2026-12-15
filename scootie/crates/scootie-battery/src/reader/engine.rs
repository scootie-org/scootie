//! Hierarchical state machine execution engine.

use super::fsm::{default_child, parent, state_timeout, table, Ev, St, TrAct};
use super::{Env, Reader, Tk};
use crate::consts::{
    BmsCommand, BmsState, MAX_CLOSED_CMD_RETRIES, T_CHECK_PRESENCE_POLL_MIN,
    T_CLOSED_WAKE_FOLLOWUP, T_CMD,
};

impl Reader {
    pub(super) fn in_state(&self, s: St) -> bool {
        let mut cur = Some(self.st);
        while let Some(c) = cur {
            if c == s {
                return true;
            }
            cur = parent(c);
        }
        false
    }

    pub(super) fn send(&mut self, ev: Ev, env: &mut Env) {
        self.queue.push_back(ev);
        self.drain(env);
    }

    pub(super) fn drain(&mut self, env: &mut Env) {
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
            TrAct::RestartDiscovery if self.start_discovery(env).is_err() => {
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
                    let Some(p) = parent(s) else {
                        break;
                    };
                    s = p;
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
                        let Some(p) = parent(t) else {
                            break;
                        };
                        t = p;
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
                    if self.just_inserted
                        && matches!(self.data.state, BmsState::Asleep | BmsState::Unknown)
                    {
                        self.closed_wake_followup = true;
                    }
                    self.just_inserted = false;
                    Some(St::Heartbeat)
                } else {
                    self.closed_wake_followup = false;
                    Some(St::CondJustInserted)
                }
            }
            St::CondStateOk => {
                // Gate the state-mismatch fault off while trying to switch on
                // into a low-SOC or already-faulted pack, or when the frame
                // carried no data.
                let correct = self.check_state_correct_with_fault(env);
                if correct {
                    if !self.closed_cmd_ok && self.closed_cmd_retries < MAX_CLOSED_CMD_RETRIES {
                        self.closed_cmd_retries += 1;
                        Some(St::SendClosed)
                    } else {
                        Some(St::WaitUpdate)
                    }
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
                // Clear the reader fault only when HAL initialization succeeds;
                // a failed attempt leaves the 30 s debounce armed.
                match env.dev.initialize(self.index) {
                    Ok(()) => {
                        log::info!("battery {}: NFC reader initialized", self.index);
                        self.clear_nfc_reader_error(env);
                    }
                    Err(error) => {
                        if !self.nfc_reader_error_raised {
                            log::error!(
                                "battery {}: NFC reader initialization failed: {:?}",
                                self.index,
                                error
                            );
                        }
                        self.queue.push_back(Ev::Reinit);
                    }
                }
            }
            St::WaitArrival => {
                self.take_inhibitor(env);
                if self.start_discovery(env).is_err() {
                    // Discovery start failure is logged and left to the timeout.
                }
                // Wait on the reader descriptor so a tag arrival wakes the
                // slot immediately rather than waiting out the departure window.
                self.set_timer(Tk::AbsentPoll, self.now + self.absent_wait_ms(), None);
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
                self.closed_wake_followup = true;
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
                self.set_timer(
                    Tk::Heartbeat,
                    self.now + interval,
                    Some(Ev::HeartbeatTimeout),
                );
            }
            St::HeartbeatActions => {
                self.take_inhibitor(env);
                self.closed_cmd_ok = false;
                self.closed_cmd_retries = 0;
            }
            St::SendClosed => {
                if self.write_command(BmsCommand::SeatboxClosed, env).is_ok() {
                    self.closed_cmd_ok = true;
                    self.closed_cmd_retries = 0;
                } else {
                    self.closed_cmd_ok = false;
                }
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
                if self.closed_wake_followup {
                    self.closed_wake_followup = false;
                    let interval = self.get_heartbeat_interval(env).min(T_CLOSED_WAKE_FOLLOWUP);
                    self.set_timer(
                        Tk::Heartbeat,
                        self.now + interval,
                        Some(Ev::HeartbeatTimeout),
                    );
                }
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
                self.closed_wake_followup = false;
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
}
