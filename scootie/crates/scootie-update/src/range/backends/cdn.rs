//! The CDN backend: HTTPS range reads against the published `.zck`.
//!
//! The loopback server asks for one block at a time; this source turns each
//! block into one `Range: bytes=<off>-<end>` request. A block that fails is a
//! failed *attempt*: the bytes already in the range cache survive, so the next
//! attempt asks for strictly fewer of them.
//!
//! # The `Accept-Ranges`/206 probe
//!
//! [`probe`] issues one real range request (`bytes=0-0`) and decides from the
//! **response status**, never from the `Accept-Ranges` header: the header is
//! optional for a server that does support ranges, and a proxy that advertises
//! it and still answers 200 would turn a delta plan into a silent full-body
//! fetch. `206` means ranges; `200` means the upstream ignored the range and
//! the caller refuses the delta install. The probe is deliberately
//! outside the download budgets: it moves one byte, has its own connect/read
//! timeouts, and a probe that stalls is reported as unreachable rather than as
//! a stalled transfer, because no partial exists to resume and the attempt
//! budget (three attempts) is meant for image bytes.
//!
//! # Budgets
//!
//! [`Budget`] configures `--download-max-duration`, `--download-stall-window`,
//! and `--download-stall-min-bytes`: a wall-clock cap on one attempt and a
//! throughput floor measured per window. Both are checked against the same
//! attempt, and both are resumable — the cache, not the connection, is what
//! makes the retry cheaper.

use std::io;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::range::Source;
use crate::swupdate::SourceKind;

/// The most one `read_at` asks the upstream for.
pub const MAX_READ: u64 = 1 << 20;
/// The probe asks for exactly one byte.
pub const PROBE_RANGE: &str = "bytes=0-0";

/// One download attempt's limits. A zero field disables that limit (`0` = no
/// cap / no floor).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    /// Wall-clock cap on the whole attempt.
    pub max_duration_ms: u64,
    /// The rolling window the throughput floor is measured over.
    pub stall_window_ms: u64,
    /// Bytes that must arrive within each stall window.
    pub stall_min_bytes: u64,
}

impl Default for Budget {
    fn default() -> Budget {
        Budget {
            max_duration_ms: 60 * 60_000,
            stall_window_ms: 2 * 60_000,
            stall_min_bytes: 64 * 1024,
        }
    }
}

impl Budget {
    /// No limits (all fields zero).
    pub fn unlimited() -> Budget {
        Budget {
            max_duration_ms: 0,
            stall_window_ms: 0,
            stall_min_bytes: 0,
        }
    }

    fn stall_enabled(&self) -> bool {
        self.stall_window_ms > 0 && self.stall_min_bytes > 0
    }
}

/// What the upstream did with a range request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeSupport {
    /// `206` + `Content-Range`: a delta plan can fetch chunks.
    Ranges,
    /// `200`: the whole body came back for a range request — refuses the delta.
    WholeOnly,
}

/// Why a CDN read or probe failed. These are attempt failures, not corruption:
/// the caller retries (cache resumes) up to the retry budget before refusing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceError {
    /// Connect/TLS/HTTP-level failure.
    Unreachable(String),
    /// The upstream answered `200` to a range request mid-transfer.
    NoRangeSupport,
    /// The attempt ran past [`Budget::max_duration_ms`].
    BudgetExceeded,
    /// Fewer than [`Budget::stall_min_bytes`] arrived inside one stall window.
    Stalled,
    /// A body ended before the requested span was covered.
    ShortBody { wanted: u64, got: u64 },
    /// A `206` answered a different span than the one requested.
    BadRange(String),
    /// An unexpected status.
    Status(u16),
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SourceError::Unreachable(m) => write!(f, "unreachable: {m}"),
            SourceError::NoRangeSupport => write!(f, "upstream answered 200 to a range request"),
            SourceError::BudgetExceeded => write!(f, "download budget exceeded"),
            SourceError::Stalled => write!(f, "download stalled"),
            SourceError::ShortBody { wanted, got } => {
                write!(f, "short body: wanted {wanted} bytes, got {got}")
            }
            SourceError::BadRange(m) => write!(f, "bad content-range: {m}"),
            SourceError::Status(code) => write!(f, "unexpected HTTP {code}"),
        }
    }
}

impl std::error::Error for SourceError {}

impl From<SourceError> for io::Error {
    fn from(e: SourceError) -> io::Error {
        io::Error::other(e)
    }
}

/// Recover the CDN failure a [`Source::read_at`] error carries, if any.
pub fn classify(err: &io::Error) -> Option<&SourceError> {
    err.get_ref()?.downcast_ref::<SourceError>()
}

/// The published `.zck` that belongs to a `.swu` asset: publisher names them
/// `scootie-<board>-<tag>.swu` and `scootie-<board>-<tag>.img.zck`.
pub fn zck_url(swu_url: &str) -> Option<String> {
    let base = swu_url.strip_suffix(".swu")?;
    Some(format!("{base}.img.zck"))
}

fn agent(budget: &Budget) -> ureq::Agent {
    let read = if budget.stall_window_ms > 0 {
        Duration::from_millis(budget.stall_window_ms)
    } else {
        Duration::from_secs(30)
    };
    ureq::AgentBuilder::new()
        .tls_config(crate::http::tls_client_config())
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(read)
        .timeout_write(Duration::from_secs(30))
        .build()
}

/// Parse `bytes <start>-<end>/<total>` (or `*` for the total).
fn content_range(value: &str) -> Option<(u64, u64, Option<u64>)> {
    let rest = value.trim().strip_prefix("bytes")?.trim();
    let (span, total) = rest.split_once('/')?;
    let (start, end) = span.split_once('-')?;
    Some((
        start.trim().parse().ok()?,
        end.trim().parse().ok()?,
        total.trim().parse().ok(),
    ))
}

/// The `Accept-Ranges`/206 probe. Returns the upstream's range behaviour and
/// the resource length.
pub fn probe(url: &str, budget: &Budget) -> Result<(RangeSupport, u64), SourceError> {
    let response = agent(budget)
        .get(url)
        .set("Range", PROBE_RANGE)
        .call()
        .map_err(|e| unreachable(url, e))?;
    match response.status() {
        206 => {
            let header = response
                .header("Content-Range")
                .ok_or_else(|| SourceError::BadRange("206 with no Content-Range".into()))?;
            let (start, _end, total) =
                content_range(header).ok_or_else(|| SourceError::BadRange(header.to_string()))?;
            if start != 0 {
                return Err(SourceError::BadRange(header.to_string()));
            }
            let total = total.ok_or_else(|| SourceError::BadRange(header.to_string()))?;
            // Read the one byte so a lying 206 with an empty body is caught
            // here, before any plan is built.
            let mut one = [0u8; 1];
            let mut reader = response.into_reader();
            use std::io::Read;
            reader
                .read_exact(&mut one)
                .map_err(|_| SourceError::ShortBody { wanted: 1, got: 0 })?;
            Ok((RangeSupport::Ranges, total))
        }
        200 => {
            let total = response
                .header("Content-Length")
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            // Dropping the response closes the body; the caller only needs the
            // verdict, never the full body the upstream insisted on sending.
            drop(response);
            Ok((RangeSupport::WholeOnly, total))
        }
        other => Err(SourceError::Status(other)),
    }
}

fn unreachable(url: &str, err: ureq::Error) -> SourceError {
    match err {
        ureq::Error::Status(code, _) => SourceError::Status(code),
        ureq::Error::Transport(t) => SourceError::Unreachable(format!("{url}: {t}")),
    }
}

/// A `.zck` fetched by byte range from the published origin.
pub struct CdnSource {
    url: String,
    len: u64,
    support: RangeSupport,
    budget: Budget,
    agent: ureq::Agent,
    started: Instant,
    /// What the plan's status reports for this source.
    kind: SourceKind,
    /// Active download time and bytes accumulated in the current stall window.
    /// Tracking active I/O time (rather than wall time since `open`) prevents
    /// SWUpdate's local `/dev/slot_a` indexing (which can take >2 min when
    /// `source.zhr` is missing) from tripping the stall floor on the very first
    /// byte requested.
    window: Mutex<(u64, Duration)>,
}

impl CdnSource {
    /// Probe the url and open a source over it. A [`RangeSupport::WholeOnly`]
    /// result is returned to the caller *and* kept on the source, so a caller
    /// that ignores it cannot fetch a delta through it.
    pub fn open(url: impl Into<String>, budget: Budget) -> Result<CdnSource, SourceError> {
        CdnSource::open_as(url, budget, SourceKind::Cdn)
    }

    /// The same source for another reported kind (`peer`: the DBC reading the
    /// MDB's loopback server, which is the same HTTP range protocol).
    pub fn open_as(
        url: impl Into<String>,
        budget: Budget,
        kind: SourceKind,
    ) -> Result<CdnSource, SourceError> {
        let url = url.into();
        let (support, len) = probe(&url, &budget)?;
        let started = Instant::now();
        Ok(CdnSource {
            agent: agent(&budget),
            url,
            len,
            support,
            budget,
            started,
            kind,
            window: Mutex::new((0, Duration::ZERO)),
        })
    }

    pub fn support(&self) -> RangeSupport {
        self.support
    }

    fn check_duration(&self) -> Result<(), SourceError> {
        if self.budget.max_duration_ms > 0
            && self.started.elapsed() >= Duration::from_millis(self.budget.max_duration_ms)
        {
            return Err(SourceError::BudgetExceeded);
        }
        Ok(())
    }

    /// Account one arriving read step against the throughput floor.
    fn account(&self, n: u64, elapsed: Duration) -> Result<(), SourceError> {
        if !self.budget.stall_enabled() {
            return Ok(());
        }
        let mut window = self.window.lock().unwrap_or_else(|e| e.into_inner());
        window.0 += n;
        window.1 = window.1.saturating_add(elapsed);
        if window.0 >= self.budget.stall_min_bytes {
            window.0 = 0;
            window.1 = Duration::ZERO;
            return Ok(());
        }
        if window.1 >= Duration::from_millis(self.budget.stall_window_ms) {
            return Err(SourceError::Stalled);
        }
        Ok(())
    }

    fn fetch(&self, offset: u64, len: u64) -> Result<Vec<u8>, SourceError> {
        use std::io::Read;
        self.check_duration()?;
        if self.support == RangeSupport::WholeOnly {
            return Err(SourceError::NoRangeSupport);
        }
        let end = offset + len - 1;
        let call_start = Instant::now();
        let response = self
            .agent
            .get(&self.url)
            .set("Range", &format!("bytes={offset}-{end}"))
            .call()
            .map_err(|e| match e {
                ureq::Error::Status(416, _) if offset >= self.len => SourceError::ShortBody {
                    wanted: len,
                    got: 0,
                },
                e => unreachable(&self.url, e),
            })?;
        self.account(0, call_start.elapsed())?;
        match response.status() {
            206 => {
                let header = response
                    .header("Content-Range")
                    .ok_or_else(|| SourceError::BadRange("206 with no Content-Range".into()))?;
                let (start, _, _) = content_range(header)
                    .ok_or_else(|| SourceError::BadRange(header.to_string()))?;
                if start != offset {
                    return Err(SourceError::BadRange(header.to_string()));
                }
            }
            200 => return Err(SourceError::NoRangeSupport),
            other => return Err(SourceError::Status(other)),
        }
        let mut buf = vec![0u8; len as usize];
        let mut got = 0usize;
        let mut reader = response.into_reader();
        while got < buf.len() {
            self.check_duration()?;
            let read_start = Instant::now();
            match reader.read(&mut buf[got..]) {
                Ok(0) => break,
                Ok(n) => {
                    got += n;
                    self.account(n as u64, read_start.elapsed())?;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(SourceError::Unreachable(format!("{}: {e}", self.url))),
            }
        }
        if got < buf.len() {
            return Err(SourceError::ShortBody {
                wanted: len,
                got: got as u64,
            });
        }
        Ok(buf)
    }
}

impl Source for CdnSource {
    fn kind(&self) -> SourceKind {
        self.kind
    }

    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || offset >= self.len {
            return Ok(0);
        }
        let len = (buf.len() as u64).min(self.len - offset).min(MAX_READ);
        let data = self.fetch(offset, len)?;
        buf[..data.len()].copy_from_slice(&data);
        Ok(data.len())
    }
}
