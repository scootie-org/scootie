//! Pure hop-on / hop-off combination lock state machine.
//!
//! Supports learning mode, token capture, the 5 s idle commit, the ≥ 2-token
//! minimum, the 30 s lock backlight delay, and **full-sequence** matching (a
//! wrong leading press requires waiting out the idle timeout so suffixes cannot
//! be brute-forced).
//!
//! * [`HopOn::tick`] reads an [`Inputs`] snapshot and returns [`Action`]s for
//!   the effectful shell to perform (queue the command, write the setting,
//!   drive the backlight, show or hide the lock screen).
//! * Time is passed in (`now_ms`) so the 5 s and 30 s delays can be tested
//!   deterministically on a virtual clock with no sleeps.
//! * `scootie-vehicle` publishes the `hop-on` vehicle state directly, so
//!   [`Inputs::hop_on_active`] is `state == "hop-on"`.

use crate::consts::{
    COMBO_SEPARATOR, HOP_ON_BACKLIGHT_DELAY_MS, HOP_ON_IDLE_MS, HOP_ON_MIN_TOKENS,
};

/// One combo token with its persisted wire spelling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Token {
    LeftBrake,
    RightBrake,
    Horn,
    BlinkLeft,
    BlinkRight,
    Seatbox,
}

impl Token {
    pub fn wire(self) -> &'static str {
        match self {
            Token::LeftBrake => "LB",
            Token::RightBrake => "RB",
            Token::Horn => "HORN",
            Token::BlinkLeft => "BL",
            Token::BlinkRight => "BR",
            Token::Seatbox => "SBOX",
        }
    }

    pub fn parse(s: &str) -> Option<Token> {
        match s {
            "LB" => Some(Token::LeftBrake),
            "RB" => Some(Token::RightBrake),
            "HORN" => Some(Token::Horn),
            "BL" => Some(Token::BlinkLeft),
            "BR" => Some(Token::BlinkRight),
            "SBOX" => Some(Token::Seatbox),
            _ => None,
        }
    }
}

/// Parse the pipe-delimited combo field. Empty parts and unknown tokens are
/// dropped.
pub fn parse_combo(text: &str) -> Vec<Token> {
    text.split(COMBO_SEPARATOR)
        .filter_map(Token::parse)
        .collect()
}

/// Join tokens into the stored pipe-delimited form.
pub fn combo_wire(tokens: &[Token]) -> String {
    tokens
        .iter()
        .map(|t| t.wire())
        .collect::<Vec<_>>()
        .join(&COMBO_SEPARATOR.to_string())
}

/// The hop-on input snapshot, read from the `vehicle` hash each pump. Toggle
/// edges are `false → true`; the blinker is a tri-state where any change
/// *into* Left/Right produces a token.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Inputs {
    pub brake_left: bool,
    pub brake_right: bool,
    pub horn: bool,
    pub blinker_left: bool,
    pub blinker_right: bool,
    pub seatbox_button: bool,
    /// The at-rest family: parked + hop-on + hop-on-learning.
    pub parked: bool,
    /// `vehicle.state == "hop-on"`.
    pub hop_on_active: bool,
}

impl Inputs {
    /// The tokens produced by the transition `prev → self`.
    fn presses_from(self, prev: Inputs) -> Vec<Token> {
        let mut out = Vec::new();
        if !prev.brake_left && self.brake_left {
            out.push(Token::LeftBrake);
        }
        if !prev.brake_right && self.brake_right {
            out.push(Token::RightBrake);
        }
        if !prev.horn && self.horn {
            out.push(Token::Horn);
        }
        if !prev.seatbox_button && self.seatbox_button {
            out.push(Token::Seatbox);
        }
        if (self.blinker_left, self.blinker_right) != (prev.blinker_left, prev.blinker_right) {
            if self.blinker_left {
                out.push(Token::BlinkLeft);
            } else if self.blinker_right {
                out.push(Token::BlinkRight);
            }
        }
        out
    }
}

/// What the hop-on machine is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HopOnMode {
    Idle,
    Learning,
    Locked,
}

/// The last completed hop-on action, surfaced for UI status feedback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HopOnResult {
    None,
    Saved,
    Aborted,
    Unlocked,
}

/// The effectful step the shell must take. The machine itself touches nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Send this payload to the `scooter:hop-on` queue (`engage`,
    /// `engage-learning`, `release`).
    HopOn(&'static str),
    /// Write `dashboard.hop-on-combo` (empty clears it).
    PersistCombo(String),
    /// `dashboard.backlight-enabled`.
    Backlight(bool),
    /// Show the hop-on lock screen.
    EnterLock,
    /// Drop the hop-on lock screen.
    ExitLock,
}

/// The pure hop-on machine.
pub struct HopOn {
    mode: HopOnMode,
    buffer: Vec<Token>,
    combo: Vec<Token>,
    last_result: HopOnResult,
    idle_deadline_ms: Option<u64>,
    backlight_deadline_ms: Option<u64>,
    prev: Inputs,
}

impl HopOn {
    pub fn new() -> HopOn {
        HopOn {
            mode: HopOnMode::Idle,
            buffer: Vec::new(),
            combo: Vec::new(),
            last_result: HopOnResult::None,
            idle_deadline_ms: None,
            backlight_deadline_ms: None,
            // Edge-detection state initialised to the "nothing pressed" baseline
            // so the first observed signal is not treated as a press.
            prev: Inputs::default(),
        }
    }

    pub fn mode(&self) -> HopOnMode {
        self.mode
    }

    pub fn last_result(&self) -> HopOnResult {
        self.last_result
    }

    pub fn captured(&self) -> &[Token] {
        &self.buffer
    }

    pub fn combo(&self) -> &[Token] {
        &self.combo
    }

    pub fn has_combo(&self) -> bool {
        !self.combo.is_empty()
    }

    /// Milliseconds until the idle timeout fires (0 when no timer runs).
    pub fn idle_remaining_ms(&self, now_ms: u64) -> u64 {
        self.idle_deadline_ms
            .map(|d| d.saturating_sub(now_ms))
            .unwrap_or(0)
    }

    /// The next virtual-clock deadline this machine needs, if any.
    pub fn next_deadline(&self) -> Option<u64> {
        match (self.idle_deadline_ms, self.backlight_deadline_ms) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    /// The settings value arrived or changed: adopt it, and take the lock if
    /// `scootie-vehicle` already has hop-on engaged (the combo can land after
    /// the vehicle state).
    pub fn set_combo(
        &mut self,
        now_ms: u64,
        text: &str,
        hop_on_active: bool,
        parked: bool,
    ) -> Vec<Action> {
        self.combo = parse_combo(text);
        self.try_restore_locked(now_ms, hop_on_active, parked)
    }

    /// Enter learning mode. Refused unless the scooter is at rest.
    pub fn start_learning(&mut self, now_ms: u64, parked: bool) -> Vec<Action> {
        if !parked {
            return Vec::new();
        }
        self.buffer.clear();
        self.last_result = HopOnResult::None;
        self.mode = HopOnMode::Learning;
        self.idle_deadline_ms = Some(now_ms + HOP_ON_IDLE_MS);
        vec![Action::HopOn("engage-learning")]
    }

    /// Engage the lock. Refused unless at rest with a combo defined.
    pub fn activate(&mut self, now_ms: u64, parked: bool) -> Vec<Action> {
        if !parked || self.combo.is_empty() {
            return Vec::new();
        }
        self.buffer.clear();
        self.mode = HopOnMode::Locked;
        self.idle_deadline_ms = Some(now_ms + HOP_ON_IDLE_MS);
        self.backlight_deadline_ms = Some(now_ms + HOP_ON_BACKLIGHT_DELAY_MS);
        vec![
            Action::EnterLock,
            Action::HopOn("engage"),
            Action::Backlight(true),
        ]
    }

    /// One virtual-clock step: consume input edges, then fire any deadline.
    pub fn tick(&mut self, now_ms: u64, cur: Inputs) -> Vec<Action> {
        let mut out = Vec::new();

        // Left the at-rest family while learning/locked: drop everything and
        // release the FSM.
        if self.mode != HopOnMode::Idle && !cur.parked {
            out.push(Action::HopOn("release"));
            if self.mode == HopOnMode::Locked {
                self.backlight_deadline_ms = None;
                out.push(Action::Backlight(true));
                out.push(Action::ExitLock);
            }
            self.cancel_timers();
            self.buffer.clear();
            self.mode = HopOnMode::Idle;
            self.prev = cur;
            return out;
        }

        if self.mode == HopOnMode::Idle {
            // A dashboard that came up while `scootie-vehicle` already holds the
            // lock restores the lock screen.
            out.extend(self.try_restore_locked(now_ms, cur.hop_on_active, cur.parked));
            self.prev = cur;
            return out;
        }

        // Input edges → tokens.
        for token in cur.presses_from(self.prev) {
            self.buffer.push(token);
            self.idle_deadline_ms = Some(now_ms + HOP_ON_IDLE_MS);
            if self.mode == HopOnMode::Locked && self.buffer == self.combo {
                out.extend(self.unlock());
                self.prev = cur;
                return out;
            }
        }
        self.prev = cur;

        // Idle timeout: commit a learned combo, or clear a locked buffer.
        if let Some(d) = self.idle_deadline_ms {
            if now_ms >= d {
                self.idle_deadline_ms = None;
                match self.mode {
                    HopOnMode::Learning => {
                        if self.buffer.len() >= HOP_ON_MIN_TOKENS {
                            let joined = combo_wire(&self.buffer);
                            self.combo = self.buffer.clone();
                            self.last_result = HopOnResult::Saved;
                            out.push(Action::PersistCombo(joined));
                        } else {
                            self.last_result = HopOnResult::Aborted;
                        }
                        out.push(Action::HopOn("release"));
                        self.buffer.clear();
                        self.mode = HopOnMode::Idle;
                    }
                    HopOnMode::Locked | HopOnMode::Idle => self.buffer.clear(),
                }
            }
        }

        // The lock screen's backlight delay.
        if let Some(d) = self.backlight_deadline_ms {
            if now_ms >= d {
                self.backlight_deadline_ms = None;
                if self.mode == HopOnMode::Locked {
                    out.push(Action::Backlight(false));
                }
            }
        }

        out
    }

    /// Release the lock and drop the lock screen.
    fn unlock(&mut self) -> Vec<Action> {
        self.cancel_timers();
        self.buffer.clear();
        self.last_result = HopOnResult::Unlocked;
        self.mode = HopOnMode::Idle;
        vec![
            Action::HopOn("release"),
            Action::Backlight(true),
            Action::ExitLock,
        ]
    }

    /// Restore `Locked` when the vehicle service still holds hop-on.
    fn try_restore_locked(
        &mut self,
        now_ms: u64,
        hop_on_active: bool,
        parked: bool,
    ) -> Vec<Action> {
        if self.mode != HopOnMode::Idle || !hop_on_active || !parked || self.combo.is_empty() {
            return Vec::new();
        }
        self.buffer.clear();
        self.mode = HopOnMode::Locked;
        self.idle_deadline_ms = Some(now_ms + HOP_ON_IDLE_MS);
        self.backlight_deadline_ms = Some(now_ms + HOP_ON_BACKLIGHT_DELAY_MS);
        vec![Action::Backlight(true), Action::EnterLock]
    }

    fn cancel_timers(&mut self) {
        self.idle_deadline_ms = None;
        self.backlight_deadline_ms = None;
    }
}

impl Default for HopOn {
    fn default() -> HopOn {
        HopOn::new()
    }
}
