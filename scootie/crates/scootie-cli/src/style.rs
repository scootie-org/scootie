//! ANSI color and visual formatting toolkit for `scootie-cli`.
//!
//! Uses only standard 16-color ANSI SGR escape sequences so output renders
//! cleanly over SSH, serial consoles, tmux, and both dark and light terminal
//! themes. When color is disabled (`NO_COLOR`, `CLICOLOR=0`, `--no-color`,
//! `--color=never`, or non-TTY stdout), every helper emits plain text with zero
//! escape sequences.

use std::io::IsTerminal;
use std::str::FromStr;

const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const RED: &str = "\x1b[31m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const CYAN: &str = "\x1b[36m";
const BOLD_RED: &str = "\x1b[1;31m";
const BOLD_GREEN: &str = "\x1b[1;32m";
const BOLD_YELLOW: &str = "\x1b[1;33m";
const BOLD_CYAN: &str = "\x1b[1;36m";

/// Default visible width for section header rules (fits 60-80 column consoles).
const SECTION_WIDTH: usize = 52;

/// User-requested color policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorMode {
    #[default]
    Auto,
    Always,
    Never,
}

impl FromStr for ColorMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "auto" => Ok(Self::Auto),
            "always" => Ok(Self::Always),
            "never" => Ok(Self::Never),
            other => Err(format!(
                "expected 'auto', 'always' or 'never', got {other:?}"
            )),
        }
    }
}

impl ColorMode {
    /// Resolve color output against `stdout().is_terminal()` and standard
    /// environment variables (`NO_COLOR`, `CLICOLOR`, `CLICOLOR_FORCE`).
    pub fn resolve(self) -> bool {
        let is_tty = std::io::stdout().is_terminal();
        let no_color = std::env::var("NO_COLOR").ok();
        let clicolor = std::env::var("CLICOLOR").ok();
        let clicolor_force = std::env::var("CLICOLOR_FORCE").ok();
        self.resolve_with(
            is_tty,
            no_color.as_deref(),
            clicolor.as_deref(),
            clicolor_force.as_deref(),
        )
    }

    /// Pure resolution helper for deterministic unit tests.
    pub fn resolve_with(
        self,
        is_tty: bool,
        no_color: Option<&str>,
        clicolor: Option<&str>,
        clicolor_force: Option<&str>,
    ) -> bool {
        match self {
            Self::Always => true,
            Self::Never => false,
            Self::Auto => {
                if no_color.is_some_and(|v| !v.is_empty()) {
                    return false;
                }
                if clicolor_force.is_some_and(|v| !v.is_empty() && v != "0") {
                    return true;
                }
                if clicolor == Some("0") {
                    return false;
                }
                is_tty
            }
        }
    }
}

/// Resolved terminal styling context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Style {
    color: bool,
}

impl Style {
    pub const fn new(color: bool) -> Self {
        Self { color }
    }

    pub const fn plain() -> Self {
        Self { color: false }
    }

    #[cfg(test)]
    pub const fn colored() -> Self {
        Self { color: true }
    }

    pub const fn is_colored(self) -> bool {
        self.color
    }

    fn wrap(self, code: &str, text: &str) -> String {
        if self.color && !text.is_empty() {
            format!("{code}{text}{RESET}")
        } else {
            text.to_string()
        }
    }

    pub fn bold(self, text: &str) -> String {
        self.wrap(BOLD, text)
    }

    pub fn dim(self, text: &str) -> String {
        self.wrap(DIM, text)
    }

    pub fn red(self, text: &str) -> String {
        self.wrap(RED, text)
    }

    pub fn red_bold(self, text: &str) -> String {
        self.wrap(BOLD_RED, text)
    }

    pub fn green(self, text: &str) -> String {
        self.wrap(GREEN, text)
    }

    pub fn green_bold(self, text: &str) -> String {
        self.wrap(BOLD_GREEN, text)
    }

    pub fn yellow(self, text: &str) -> String {
        self.wrap(YELLOW, text)
    }

    pub fn yellow_bold(self, text: &str) -> String {
        self.wrap(BOLD_YELLOW, text)
    }

    pub fn cyan(self, text: &str) -> String {
        self.wrap(CYAN, text)
    }

    pub fn cyan_bold(self, text: &str) -> String {
        self.wrap(BOLD_CYAN, text)
    }

    /// Standard placeholder for missing or unknown values.
    pub fn missing(self) -> String {
        self.dim("—")
    }

    /// Healthy/active indicator badge: `● label`.
    pub fn badge_ok(self, label: &str) -> String {
        format!("{} {}", self.green("●"), self.green_bold(label))
    }

    /// Warning/transitional indicator badge: `● label`.
    pub fn badge_warn(self, label: &str) -> String {
        format!("{} {}", self.yellow("●"), self.yellow_bold(label))
    }

    /// Fault/error indicator badge: `● label`.
    pub fn badge_err(self, label: &str) -> String {
        format!("{} {}", self.red("●"), self.red_bold(label))
    }

    /// Classify a general status string into a semantic colored badge.
    pub fn status(self, val: &str) -> String {
        match classify_status(val) {
            Tone::Ok => self.badge_ok(val),
            Tone::Warn => self.badge_warn(val),
            Tone::Err => self.badge_err(val),
            Tone::Dim => self.dim(val),
            Tone::Neutral => val.to_string(),
        }
    }

    /// Classify a status string with semantic coloring, without a leading dot.
    pub fn status_text(self, val: &str) -> String {
        match classify_status(val) {
            Tone::Ok => self.green_bold(val),
            Tone::Warn => self.yellow_bold(val),
            Tone::Err => self.red_bold(val),
            Tone::Dim => self.dim(val),
            Tone::Neutral => val.to_string(),
        }
    }

    /// Style a boolean state (`true`/`false`), highlighting `false` as either
    /// dim (normal absence) or red (safety/alert condition).
    pub fn bool_status(self, val: Option<&str>, false_is_alert: bool) -> String {
        match val {
            Some("true") => self.green_bold("true"),
            Some("false") if false_is_alert => self.red_bold("false"),
            Some("false") => self.dim("false"),
            Some(other) => self.status_text(other),
            None => self.missing(),
        }
    }

    /// Style a percentage value (`72%`) with battery/link-quality thresholds.
    pub fn percent_colored(self, pct: f64, warn_below: f64, err_below: f64) -> String {
        let label = format_percent(pct);
        if pct < err_below {
            self.red_bold(&label)
        } else if pct < warn_below {
            self.yellow_bold(&label)
        } else {
            self.green_bold(&label)
        }
    }

    /// Compact 10-cell charge bar: `[███████░░░] 72%`.
    /// Green when >= 30%, yellow when 15-29%, red when < 15%.
    pub fn charge_bar(self, pct: f64) -> String {
        let clamped = pct.clamp(0.0, 100.0);
        let filled = ((clamped / 10.0).round() as usize).min(10);
        let empty = 10 - filled;
        let fill_str = "█".repeat(filled);
        let empty_str = "░".repeat(empty);
        let pct_str = format_percent(pct);

        let (colored_fill, colored_pct) = if pct < 15.0 {
            (self.red(&fill_str), self.red_bold(&pct_str))
        } else if pct < 30.0 {
            (self.yellow(&fill_str), self.yellow_bold(&pct_str))
        } else {
            (self.green(&fill_str), self.green_bold(&pct_str))
        };

        format!(
            "{}{}{}{} {}",
            self.dim("["),
            colored_fill,
            self.dim(&empty_str),
            self.dim("]"),
            colored_pct
        )
    }

    /// Styled section header: `── Title ──────────────────────────`
    /// or `── Title  subtitle ────────────────────`.
    pub fn section_header(self, title: &str, subtitle: Option<&str>) -> String {
        let mut prefix = format!("{} {}", self.dim("──"), self.cyan_bold(title));
        if let Some(sub) = subtitle.filter(|s| !s.is_empty()) {
            prefix.push_str("  ");
            prefix.push_str(sub);
        }
        let used = visible_len(&prefix);
        let rule_len = SECTION_WIDTH.saturating_sub(used + 1).max(2);
        let rule = "─".repeat(rule_len);
        format!("{prefix} {}", self.dim(&rule))
    }

    /// Lightly styled `key=value` for `get` on an interactive TTY; strictly
    /// raw `key=value` with zero escape codes when color is disabled.
    pub fn kv_raw(self, key: &str, value: &str) -> String {
        if !self.color {
            return format!("{key}={value}");
        }
        let val = if value.is_empty() || value == "<deleted>" {
            self.dim(value)
        } else {
            value.to_string()
        };
        format!("{}{}{}", self.cyan(key), self.dim("="), val)
    }

    /// Styled `key=value` delta pair for `watch`.
    pub fn kv_delta(self, key: &str, value: &str) -> String {
        if !self.color {
            return format!("{key}={value}");
        }
        let val = if value == "<deleted>" || value.is_empty() {
            self.dim(value)
        } else {
            self.bold(value)
        };
        format!("{}{}{}", self.cyan(key), self.dim("="), val)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tone {
    Ok,
    Warn,
    Err,
    Dim,
    Neutral,
}

fn classify_status(val: &str) -> Tone {
    let lower = val.to_ascii_lowercase();
    match lower.as_str() {
        "ok" | "active" | "connected" | "online" | "parked" | "ready" | "ready-to-drive"
        | "locked" | "2d" | "3d" | "fix-established" | "enabled" | "home" | "healthy" | "ideal"
        | "idle" | "up-to-date" | "succeeded" | "complete" | "present" | "closed" | "on"
        | "no faults" => Tone::Ok,

        "warning" | "degraded" | "hibernating" | "standby" | "charging" | "queued"
        | "in-progress" | "checking" | "downloading" | "installing" | "verifying" | "applying"
        | "flashing" | "updating" | "unlocked" | "opening" | "open" | "roaming" | "connecting"
        | "disconnecting" | "searching" | "pending" | "pin" | "puk" | "cold" | "hot"
        | "rebooting" => Tone::Warn,

        "fault" | "error" | "disconnected" | "offline" | "failed" | "critical" | "alarm"
        | "sim-locked" | "over-temperature" | "under-temperature" | "over-voltage"
        | "under-voltage" => Tone::Err,

        "" | "unknown" | "none" | "—" | "off" | "inactive" | "not present" => Tone::Dim,

        _ if lower.starts_with("failed:") || lower.starts_with("error:") => Tone::Err,
        _ => Tone::Neutral,
    }
}

/// Format a percentage without a space before `%` (`72%` or `72.5%`).
pub fn format_percent(pct: f64) -> String {
    if (pct - pct.round()).abs() < 0.05 {
        format!("{:.0}%", pct.round())
    } else {
        format!("{pct:.1}%")
    }
}

/// Format a temperature in degrees Celsius (`24 °C` or `24.5 °C`).
pub fn format_temp(celsius: f64) -> String {
    if (celsius - celsius.round()).abs() < 0.05 {
        format!("{:.0} °C", celsius.round())
    } else {
        format!("{celsius:.1} °C")
    }
}

/// Format a bare temperature scalar (`24` or `24.5`) for lists like `[23, 24, 25, 25]`.
pub fn format_temp_num(celsius: f64) -> String {
    if (celsius - celsius.round()).abs() < 0.05 {
        format!("{:.0}", celsius.round())
    } else {
        format!("{celsius:.1}")
    }
}

/// Visible display width of `s`, ignoring ANSI CSI escape sequences.
pub fn visible_len(s: &str) -> usize {
    let mut len = 0;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if let Some(next) = chars.next() {
                if next == '[' {
                    for seq in chars.by_ref() {
                        if ('@'..='~').contains(&seq) {
                            break;
                        }
                    }
                }
            }
        } else {
            len += 1;
        }
    }
    len
}

/// Remove all ANSI CSI escape sequences from `s`.
#[cfg(test)]
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if let Some(next) = chars.next() {
                if next == '[' {
                    for seq in chars.by_ref() {
                        if ('@'..='~').contains(&seq) {
                            break;
                        }
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_mode_resolution_respects_flags_env_and_tty() {
        // Explicit flags override everything.
        assert!(ColorMode::Always.resolve_with(false, Some("1"), Some("0"), None));
        assert!(!ColorMode::Never.resolve_with(true, None, None, Some("1")));

        // Auto: NO_COLOR non-empty disables even on TTY and CLICOLOR_FORCE.
        assert!(!ColorMode::Auto.resolve_with(true, Some("1"), None, Some("1")));
        // Empty NO_COLOR does NOT disable (per no-color.org spec).
        assert!(ColorMode::Auto.resolve_with(true, Some(""), None, None));

        // CLICOLOR_FORCE=1 enables on non-TTY when NO_COLOR is unset.
        assert!(ColorMode::Auto.resolve_with(false, None, Some("0"), Some("1")));
        assert!(!ColorMode::Auto.resolve_with(false, None, None, Some("0")));

        // CLICOLOR=0 disables on TTY.
        assert!(!ColorMode::Auto.resolve_with(true, None, Some("0"), None));

        // Default follows TTY.
        assert!(ColorMode::Auto.resolve_with(true, None, None, None));
        assert!(!ColorMode::Auto.resolve_with(false, None, None, None));
    }

    #[test]
    fn visible_len_and_strip_ansi_match_plain_width() {
        let plain = Style::plain().badge_ok("parked");
        let colored = Style::colored().badge_ok("parked");
        assert_eq!(plain, "● parked");
        assert!(colored.contains("\x1b["));
        assert_eq!(strip_ansi(&colored), plain);
        assert_eq!(visible_len(&colored), visible_len(&plain));
        assert_eq!(visible_len(&colored), 8);
    }

    #[test]
    fn charge_bar_renders_cells_and_semantic_thresholds() {
        assert_eq!(Style::plain().charge_bar(72.0), "[███████░░░] 72%");
        assert_eq!(Style::plain().charge_bar(0.0), "[░░░░░░░░░░] 0%");
        assert_eq!(Style::plain().charge_bar(100.0), "[██████████] 100%");
        assert_eq!(Style::plain().charge_bar(14.5), "[█░░░░░░░░░] 14.5%");

        let hi = Style::colored().charge_bar(72.0);
        let mid = Style::colored().charge_bar(20.0);
        let low = Style::colored().charge_bar(10.0);
        assert!(hi.contains(GREEN));
        assert!(mid.contains(YELLOW));
        assert!(low.contains(RED));
        assert_eq!(visible_len(&hi), visible_len("[███████░░░] 72%"));
    }

    #[test]
    fn section_header_has_identical_visible_width_with_or_without_color() {
        let plain = Style::plain().section_header("Vehicle", None);
        let colored = Style::colored().section_header("Vehicle", None);
        assert_eq!(strip_ansi(&colored), plain);
        assert_eq!(visible_len(&plain), SECTION_WIDTH);
        assert_eq!(visible_len(&colored), SECTION_WIDTH);

        let with_sub_p =
            Style::plain().section_header("Battery 0", Some(&Style::plain().badge_ok("active")));
        let with_sub_c = Style::colored()
            .section_header("Battery 0", Some(&Style::colored().badge_ok("active")));
        assert_eq!(strip_ansi(&with_sub_c), with_sub_p);
        assert_eq!(visible_len(&with_sub_c), SECTION_WIDTH);
    }

    #[test]
    fn units_format_consistently() {
        assert_eq!(format_percent(72.0), "72%");
        assert_eq!(format_percent(72.4), "72.4%");
        assert_eq!(format_temp(24.0), "24 °C");
        assert_eq!(format_temp(24.5), "24.5 °C");
    }

    #[test]
    fn kv_raw_is_strictly_plain_when_color_disabled() {
        assert_eq!(
            Style::plain().kv_raw("usb0-gate", "allow"),
            "usb0-gate=allow"
        );
        let colored = Style::colored().kv_raw("usb0-gate", "allow");
        assert!(colored.contains("\x1b["));
        assert_eq!(strip_ansi(&colored), "usb0-gate=allow");
    }
}
