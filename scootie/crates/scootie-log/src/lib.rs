//! The process-wide leveled logger for the scootie services.
//!
//! Services use the standard [`log`] macros (`log::debug!`, `log::info!`, …);
//! the multicall binary initializes logging once via [`init_cli_from`] (and
//! standalone dev wrappers call [`init_cli`]). Output is one line per
//! record on stderr, which the s6 run scripts already route into their rings:
//!
//! ```text
//! DEBUG scootie_battery::reader: battery 0: standby -> discovery
//! ```
//!
//! The default level is `info`. A bounded writer queue keeps a slow log sink
//! off hardware/control threads; overflow is counted and reported on recovery.

use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, OnceLock};
use std::time::{Duration, Instant};

use log::{LevelFilter, Log, Metadata, Record};

/// The default log level (`-log 3` / `--log-level info`).
pub const DEFAULT: LevelFilter = LevelFilter::Info;

const QUEUE_CAPACITY: usize = 128;
const MAX_RECORD_BYTES: usize = 4096;
static OUTPUT: OnceLock<Option<mpsc::SyncSender<Output>>> = OnceLock::new();
static DROPPED: AtomicUsize = AtomicUsize::new(0);

enum Output {
    Line(String),
    Flush(mpsc::SyncSender<()>),
}

fn write_loop(mut sink: impl Write, receiver: mpsc::Receiver<Output>) {
    while let Ok(item) = receiver.recv() {
        let lost = DROPPED.swap(0, Ordering::Relaxed);
        if lost != 0 {
            let _ = writeln!(
                sink,
                "WARN scootie_log: dropped {lost} log records while the sink was slow"
            );
        }
        match item {
            Output::Line(line) => {
                let _ = writeln!(sink, "{line}");
            }
            Output::Flush(done) => {
                let _ = sink.flush();
                let _ = done.try_send(());
            }
        }
    }
}

fn enqueue(sender: &mpsc::SyncSender<Output>, line: String) {
    if sender.try_send(Output::Line(line)).is_err() {
        DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

/// Best-effort drain on orderly exit; a blocked sink cannot prevent shutdown.
fn flush() {
    if let Some(Some(sender)) = OUTPUT.get() {
        flush_sender(sender);
    }
}

fn flush_sender(sender: &mpsc::SyncSender<Output>) {
    let deadline = Instant::now() + Duration::from_millis(100);
    let (done, ack) = mpsc::sync_channel(1);
    let mut marker = Output::Flush(done);
    loop {
        match sender.try_send(marker) {
            Ok(()) => {
                let _ = ack.recv_timeout(deadline.saturating_duration_since(Instant::now()));
                return;
            }
            Err(mpsc::TrySendError::Disconnected(_)) => return,
            Err(mpsc::TrySendError::Full(returned)) => marker = returned,
        }
        if Instant::now() >= deadline {
            return;
        }
        // Only explicit flush/exit waits. Record producers always use try_send.
        std::thread::sleep(Duration::from_millis(1));
    }
}

extern "C" fn flush_at_exit() {
    flush();
}

struct StderrLogger;

/// Stop formatting as soon as the record fills. Large Display/Debug values
/// must not first allocate an unbounded intermediate String on a control loop.
struct Line(String);

impl std::fmt::Write for Line {
    fn write_str(&mut self, value: &str) -> std::fmt::Result {
        for ch in value.chars() {
            if self.0.len() + ch.len_utf8() > MAX_RECORD_BYTES - 3 {
                self.0.push_str("...");
                return Err(std::fmt::Error);
            }
            self.0
                .push(if matches!(ch, '\r' | '\n') { ' ' } else { ch });
        }
        Ok(())
    }
}

fn format_line(args: std::fmt::Arguments<'_>) -> String {
    let mut line = Line(String::with_capacity(256));
    let _ = std::fmt::write(&mut line, args);
    line.0
}

impl Log for StderrLogger {
    /// The `log` macros already gate on `log::max_level()`; re-checking it
    /// here would only duplicate that decision.
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let Some(Some(sender)) = OUTPUT.get() else {
            return;
        };
        // One event per line, even when an underlying error contains newlines.
        let line = format_line(format_args!(
            "{} {}: {}",
            record.level(),
            record.target(),
            record.args()
        ));
        enqueue(sender, line);
    }

    fn flush(&self) {
        flush();
    }
}

static LOGGER: StderrLogger = StderrLogger;

/// Install the stderr logger and set the process-wide maximum level.
///
/// Idempotent: a second call only changes the level. Tests and embedded
/// harnesses that never call this keep the `log` crate's no-op default.
fn init(level: LevelFilter) {
    OUTPUT.get_or_init(|| {
        let (sender, receiver) = mpsc::sync_channel(QUEUE_CAPACITY);
        match std::thread::Builder::new()
            .name("scootie-log".into())
            .stack_size(64 * 1024)
            .spawn(move || write_loop(std::io::stderr(), receiver))
        {
            Ok(_) => {
                // No file paths or logger ownership cross the C boundary.
                unsafe {
                    libc::atexit(flush_at_exit);
                }
                Some(sender)
            }
            Err(error) => {
                eprintln!("ERROR scootie_log: cannot start log writer: {error}");
                None
            }
        }
    });
    let _ = log::set_logger(&LOGGER);
    log::set_max_level(level);
}

/// Initialize logging and return argv with logging options removed (`argv[0]`
/// retained). Services keep their existing domain-specific argument parsing.
///
/// Reads the process arguments; the multicall binary calls [`init_cli_from`]
/// with an already-normalized vector instead.
pub fn init_cli() -> Vec<String> {
    init_cli_from(std::env::args().collect())
}

/// Initialize logging from `args` and return the arguments with log flags
/// removed. `args[0]` (the program name) is preserved at index 0, and every
/// non-log argument keeps its order; anything after `--` passes through
/// untouched. Exits the process with status 2 on an unknown level or a
/// missing `--log-level` value.
pub fn init_cli_from(args: Vec<String>) -> Vec<String> {
    match parse_cli(args) {
        Ok((level, args)) => {
            init(level);
            args
        }
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(2);
        }
    }
}

fn parse_cli(args: Vec<String>) -> Result<(LevelFilter, Vec<String>), String> {
    let mut level = DEFAULT;
    let mut remaining = Vec::new();
    let mut iter = args.into_iter();
    if let Some(program) = iter.next() {
        remaining.push(program);
    }
    while let Some(arg) = iter.next() {
        if arg == "--" {
            remaining.push(arg);
            remaining.extend(iter);
            break;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(f, v)| (f, Some(v)));
        if matches!(flag, "--log-level" | "--log" | "-log-level" | "-log" | "-l") {
            let value = inline
                .map(str::to_string)
                .or_else(|| iter.next())
                .ok_or_else(|| format!("{flag} requires off, error, warn, info, debug or trace"))?;
            level = parse(&value).ok_or_else(|| format!("invalid log level {value:?}"))?;
        } else {
            remaining.push(arg);
        }
    }
    Ok((level, remaining))
}

#[cfg(test)]
#[path = "../tests/unit/lib.rs"]
mod tests;

/// Parse a `--log-level` value. Accepts both the numeric scale
/// (`0=none … 5=trace`) and level names.
pub fn parse(value: &str) -> Option<LevelFilter> {
    match value.to_ascii_lowercase().as_str() {
        "off" | "none" | "0" => Some(LevelFilter::Off),
        "error" | "1" => Some(LevelFilter::Error),
        "warn" | "warning" | "2" => Some(LevelFilter::Warn),
        "info" | "3" => Some(LevelFilter::Info),
        "debug" | "4" => Some(LevelFilter::Debug),
        "trace" | "5" => Some(LevelFilter::Trace),
        _ => None,
    }
}
