//! The `scooter:trip` request, ported from `app.handleCommand`'s
//! `counterCommand`. The deadline rules are the durable-command contract: a
//! stale attempt is dropped silently so a retry may reuse its id with a fresh
//! deadline, and anything outside the one-minute window is a timeout.

use serde::Deserialize;

/// The only command the queue accepts.
pub const OP_COUNTER_RESET: &str = "counter.reset";
/// `app.validCommandDeadline`: at most one minute in the future. The Bluetooth
/// bridge asks for 15 s; the margin allows clock skew between the two clocks.
pub const COMMAND_WINDOW_MS: i64 = 60_000;
/// `publishers.publishCommandResult` truncates the message.
pub const RESULT_ERROR_MAX_CHARS: usize = 256;

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct ResetRequest {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub op: String,
    #[serde(default, rename = "expires-at")]
    pub expires_at: i64,
}

/// A timed-out retry may reuse the same id with a fresh deadline; the stale
/// attempt must not race it.
pub fn expired_command_deadline(expires_at: i64, now_ms: i64) -> bool {
    expires_at > 0 && expires_at <= now_ms
}

pub fn valid_command_deadline(expires_at: i64, now_ms: i64) -> bool {
    expires_at > now_ms && expires_at <= now_ms + COMMAND_WINDOW_MS
}

/// Bound error strings to 256 characters on a valid UTF-8 boundary.
pub fn bounded_error(message: &str) -> String {
    message.chars().take(RESULT_ERROR_MAX_CHARS).collect()
}
