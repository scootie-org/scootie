//! Notification severity model and priority mapping for the attention card.

/// Notification severity kinds rendered by the attention card.
/// `kind` is the wire string; `priority` is the numeric priority for styling
/// and ordering.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Severity {
    #[default]
    Info,
    Success,
    Warning,
    Error,
    Critical,
    Debug,
}

impl Severity {
    /// Wire `kind` string.
    pub fn kind(self) -> &'static str {
        match self {
            Severity::Info => "info",
            Severity::Success => "success",
            Severity::Warning => "warning",
            Severity::Error => "error",
            Severity::Critical => "critical",
            Severity::Debug => "debug",
        }
    }

    /// `notificationPriority(priority, kind)` for the priority each simulated
    /// severity is published at (warning 2, error 2, critical 0).
    pub fn priority(self) -> i32 {
        notification_priority(self.natural_priority(), self.kind())
    }

    fn natural_priority(self) -> i32 {
        match self {
            Severity::Critical => 0,
            Severity::Debug => 5,
            _ => 2,
        }
    }
}

/// Map a raw priority and notification kind string to the normalized card priority (0..=5).
pub fn notification_priority(priority: i32, kind: &str) -> i32 {
    if priority == 0 || kind == "critical" || kind == "error" {
        return 0;
    }
    match kind {
        "warning" => 2,
        "success" => 3,
        "debug" => 5,
        "info" => 4,
        _ => priority.clamp(0, 5),
    }
}

#[cfg(test)]
#[path = "../tests/unit/notification.rs"]
mod tests;
