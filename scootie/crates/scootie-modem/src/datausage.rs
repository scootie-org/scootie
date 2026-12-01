//! Monotonic per-connection data totals from the data session's byte counters.
//!
//! The counters key on **connection identity**, not on the bearer's raw value.
//! A reset zeroes the counters, so a reading that goes backwards — or arrives
//! under a different session id — is counted in full rather than as a negative
//! delta. ModemManager provides a bearer identity
//! ([`crate::device::BearerUsage::session`]), keeping totals accurate across
//! resets.
//!
//! Persistence uses a simple line-based `key value` file.

use std::fs;
use std::path::{Path, PathBuf};

use crate::device::BearerUsage;

/// Limits loss on a hard power cut without writing eMMC on every poll; normal
/// persistence happens at power transitions and shutdown.
pub const BACKSTOP_INTERVAL_MS: u64 = 6 * 60 * 60 * 1000;

/// The persisted, never-decreasing totals. The roaming figures are a subset of
/// rx/tx, not a separate pot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub rx_bytes_roaming: u64,
    pub tx_bytes_roaming: u64,
    /// When counting started (ms since the epoch). It changes only when the
    /// stored file is missing or unreadable, which is how a consumer that
    /// differences totals across time can tell its baseline was thrown away.
    pub since_ms: u64,
}

/// One reading of the live session's counters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sample {
    pub session: String,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub roaming: bool,
}

impl Sample {
    pub fn from_usage(u: &BearerUsage) -> Sample {
        Sample {
            session: u.session.clone(),
            rx_bytes: u.rx_bytes,
            tx_bytes: u.tx_bytes,
            roaming: u.roaming,
        }
    }
}

/// Accumulates samples. An empty path disables persistence entirely.
#[derive(Clone, Debug)]
pub struct Counter {
    path: PathBuf,
    totals: Totals,
    have_last: bool,
    last_session: String,
    last_rx: u64,
    last_tx: u64,
    dirty: bool,
    last_flush_ms: u64,
}

impl Counter {
    /// Prime from `path`. A missing or unreadable file is not an error: counting
    /// starts from zero with a fresh `since`, because a total that refuses to run
    /// without its history is worse than one that admits it lost it.
    pub fn new(path: impl Into<PathBuf>, now_ms: u64) -> Counter {
        let mut c = Counter {
            path: path.into(),
            totals: Totals::default(),
            have_last: false,
            last_session: String::new(),
            last_rx: 0,
            last_tx: 0,
            dirty: false,
            last_flush_ms: now_ms,
        };
        c.load(now_ms);
        c
    }

    fn load(&mut self, now_ms: u64) {
        self.totals = Totals {
            since_ms: now_ms,
            ..Totals::default()
        };
        if self.path.as_os_str().is_empty() {
            return;
        }
        let Ok(text) = fs::read_to_string(&self.path) else {
            return;
        };
        let Some(p) = decode(&text) else {
            return;
        };
        self.totals = p.totals;
        if !p.last_session.is_empty() {
            self.have_last = true;
            self.last_session = p.last_session;
            self.last_rx = p.last_rx;
            self.last_tx = p.last_tx;
        }
    }

    /// Fold one live reading into the totals. Call this only with a reading that
    /// was actually taken: a failed read passed in as zeroes would look like a
    /// reset and double-count the session so far on the next successful poll.
    pub fn observe(&mut self, s: &Sample) {
        let mut rx = s.rx_bytes;
        let mut tx = s.tx_bytes;
        let continuing = self.have_last
            && s.session == self.last_session
            && s.rx_bytes >= self.last_rx
            && s.tx_bytes >= self.last_tx;
        if continuing {
            rx -= self.last_rx;
            tx -= self.last_tx;
        }

        // A zero-byte reset still changes the baseline needed after a restart.
        if !self.have_last
            || self.last_session != s.session
            || self.last_rx != s.rx_bytes
            || self.last_tx != s.tx_bytes
        {
            self.dirty = true;
        }
        self.have_last = true;
        self.last_session = s.session.clone();
        self.last_rx = s.rx_bytes;
        self.last_tx = s.tx_bytes;

        if rx == 0 && tx == 0 {
            return;
        }
        self.totals.rx_bytes += rx;
        self.totals.tx_bytes += tx;
        if s.roaming {
            self.totals.rx_bytes_roaming += rx;
            self.totals.tx_bytes_roaming += tx;
        }
    }

    pub fn totals(&self) -> Totals {
        self.totals.clone()
    }

    /// Persist dirty totals after the backstop interval.
    pub fn backstop(&mut self, now_ms: u64) {
        if !self.dirty || now_ms.saturating_sub(self.last_flush_ms) < BACKSTOP_INTERVAL_MS {
            return;
        }
        let _ = self.flush(now_ms);
    }

    /// Persist unconditionally, if there is anything new to write. Call at power
    /// transitions and on shutdown — those are the intended write points.
    pub fn flush(&mut self, now_ms: u64) -> std::io::Result<()> {
        if self.path.as_os_str().is_empty() || !self.dirty {
            return Ok(());
        }
        self.write_atomic()?;
        self.dirty = false;
        self.last_flush_ms = now_ms;
        Ok(())
    }

    /// Write via temp file and rename, so a power cut mid-write leaves either
    /// the old file or the new one, never a half-written total.
    fn write_atomic(&self) -> std::io::Result<()> {
        let dir = self.path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(dir)?;
        // Different counters in the same process/directory must not rename
        // each other's temporary file (including parallel host fixtures).
        let mut name = self
            .path
            .file_name()
            .unwrap_or(std::ffi::OsStr::new("data-usage"))
            .to_os_string();
        name.push(format!(".tmp-{}", std::process::id()));
        let tmp = dir.join(name);
        fs::write(&tmp, self.encode())?;
        fs::rename(&tmp, &self.path)
    }

    fn encode(&self) -> String {
        format!(
            "rx-bytes {}\ntx-bytes {}\nrx-bytes-roaming {}\ntx-bytes-roaming {}\nsince-ms {}\nlast-session {}\nlast-rx {}\nlast-tx {}\n",
            self.totals.rx_bytes,
            self.totals.tx_bytes,
            self.totals.rx_bytes_roaming,
            self.totals.tx_bytes_roaming,
            self.totals.since_ms,
            self.last_session,
            self.last_rx,
            self.last_tx
        )
    }
}

struct Persisted {
    totals: Totals,
    last_session: String,
    last_rx: u64,
    last_tx: u64,
}

fn decode(text: &str) -> Option<Persisted> {
    let mut p = Persisted {
        totals: Totals::default(),
        last_session: String::new(),
        last_rx: 0,
        last_tx: 0,
    };
    for line in text.lines() {
        let Some((k, v)) = line.split_once(' ') else {
            continue;
        };
        match k {
            "rx-bytes" => p.totals.rx_bytes = v.parse().ok()?,
            "tx-bytes" => p.totals.tx_bytes = v.parse().ok()?,
            "rx-bytes-roaming" => p.totals.rx_bytes_roaming = v.parse().ok()?,
            "tx-bytes-roaming" => p.totals.tx_bytes_roaming = v.parse().ok()?,
            "since-ms" => p.totals.since_ms = v.parse().ok()?,
            "last-session" => p.last_session = v.to_string(),
            "last-rx" => p.last_rx = v.parse().ok()?,
            "last-tx" => p.last_tx = v.parse().ok()?,
            _ => {}
        }
    }
    Some(p)
}
