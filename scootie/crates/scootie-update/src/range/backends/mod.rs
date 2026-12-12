//! The three range backends and the byte-source precedence.
//!
//! # Precedence
//!
//! An open phone range session that *matches this plan* wins, then the CDN,
//! then the peer (the DBC pulling the MDB's loopback server). Matching
//! is not just presence: the session must name the same tag, and — when the
//! plan knows them — the same image size and `.zck` digest. [`select`] is the
//! single place that order is written down.
//!
//! # No full-image fallback
//!
//! Releases publish the delta `.zck` + `.swu` only. A [`Trigger`] means the
//! delta cannot run (or stopped): the install is refused/failed, never replaced
//! by a separately downloaded full image.

pub mod ble;
pub mod cdn;
pub mod peer;

use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::config::Component;
use crate::device::DeviceError;
use crate::range::cache::RangeCache;
use crate::range::{default_bind, FetchPlan, RangeSet, RangeServer};
use crate::status::TransferStats;
use crate::swupdate::SourceKind;

use cdn::{Budget, CdnSource, RangeSupport};

/// Which backend a delta plan uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    Ble,
    Cdn,
    Peer,
}

impl Backend {
    pub fn kind(self) -> SourceKind {
        match self {
            Backend::Ble => SourceKind::Ble,
            Backend::Cdn => SourceKind::Cdn,
            Backend::Peer => SourceKind::Peer,
        }
    }
}

/// What the vehicle can offer right now.
#[derive(Clone, Debug, Default)]
pub struct Availability {
    /// The open phone session (`ota` hash), when any.
    pub ble: Option<ble::Session>,
    /// The published `.zck` is configured for this release.
    pub cdn: bool,
    /// The peer gate passed (DBC, loopback address, active DBC update).
    pub peer: bool,
}

/// Byte-source precedence: matching BLE session, then CDN, then peer.
pub fn select(
    availability: &Availability,
    tag: &str,
    image_size: Option<u64>,
    zck_sha256: Option<&str>,
) -> Option<Backend> {
    if let Some(session) = &availability.ble {
        if session.matches(tag, image_size, zck_sha256) {
            return Some(Backend::Ble);
        }
    }
    if availability.cdn {
        return Some(Backend::Cdn);
    }
    if availability.peer {
        return Some(Backend::Peer);
    }
    None
}

/// Why a delta install cannot be planned or continued. There is no full-image
/// fallback: a release publishes `.zck` + `.swu`, and a trigger is a refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    /// The release publishes no `.swu`/`.zck`.
    NoDeltaAssets,
    /// The board or app cannot serve ranges (no backend available).
    NoRangeCapability,
    /// `swupdate` failed for a reason that is not the transport.
    NonTransportDeltaFailure,
    /// The three install attempts are used up.
    RetryBudgetExhausted,
    /// The upstream answered `200` to a range request.
    CdnWithoutRange,
}

impl Trigger {
    pub fn wire(self) -> &'static str {
        match self {
            Trigger::NoDeltaAssets => "no-delta-assets",
            Trigger::NoRangeCapability => "no-range-capability",
            Trigger::NonTransportDeltaFailure => "delta-failed",
            Trigger::RetryBudgetExhausted => "retry-budget-exhausted",
            Trigger::CdnWithoutRange => "cdn-without-range",
        }
    }
}

/// The inputs [`plan`] decides from.
#[derive(Clone, Debug)]
pub struct Inputs {
    pub delta_published: bool,
    pub retry_budget_exhausted: bool,
    pub availability: Availability,
    pub tag: String,
    pub image_size: Option<u64>,
    pub zck_sha256: Option<String>,
}

/// The install cannot be planned: the trigger that refuses the delta.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unplannable(pub Trigger);

impl std::fmt::Display for Unplannable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no delta install possible: {}", self.0.wire())
    }
}

impl std::error::Error for Unplannable {}

/// Pick the delta backend. `Err` is an honest refusal: there is no full-image
/// fallback, and a full `.swu` is only ever a file the operator installs by
/// name (`ota install <source>`).
pub fn plan(inputs: &Inputs) -> Result<Backend, Unplannable> {
    let cause = if !inputs.delta_published {
        Some(Trigger::NoDeltaAssets)
    } else if inputs.retry_budget_exhausted {
        Some(Trigger::RetryBudgetExhausted)
    } else {
        None
    };
    if let Some(trigger) = cause {
        return Err(Unplannable(trigger));
    }
    select(
        &inputs.availability,
        &inputs.tag,
        inputs.image_size,
        inputs.zck_sha256.as_deref(),
    )
    .ok_or(Unplannable(Trigger::NoRangeCapability))
}

// --------------------------------------------------- serving one delta install

/// The one success hook for **either** install method. A successful local full
/// `.swu` install proves the device no longer needs the abandoned delta, so the
/// persisted retry budget is cleared exactly as a delta success clears it. A
/// failed install never calls this.
pub fn install_succeeded(cache_root: &Path, component: Component) -> io::Result<()> {
    let mut cache = RangeCache::open(cache_root, component, RangeSet::full(0))?;
    cache.install_succeeded()
}

/// Everything one delta install needs to serve its `.zck`.
pub struct DeltaInstall {
    pub component: Component,
    pub zck_url: String,
    pub cache_root: PathBuf,
    pub budget: Budget,
    /// The loopback address to bind (port 0 in tests).
    pub bind: SocketAddr,
    /// The MDB's link listener (accepts only the DBC), only while a DBC update
    /// is active. `None` on the DBC and in tests.
    pub link: Option<crate::range::LinkAccess>,
    /// The open phone session's feed, when the phone is the source.
    pub ble: Option<Box<dyn ble::Feed>>,
    /// The phone's claimed image size (the plan's total when BLE serves).
    pub ble_len: u64,
    /// The gate-passed peer url, when the DBC may pull the MDB.
    pub peer_url: Option<String>,
    /// A `.zck` already on disk: served through
    /// [`FileSource`](crate::range::FileSource), never staged.
    pub local_zck: Option<PathBuf>,
    /// Optional detached zchunk header (`slot.ext4` from the staged `.swu`),
    /// avoiding an unnecessary ~90 KiB header fetch over BLE/CDN before
    /// SWUpdate runs.
    pub swu_header: Option<Vec<u8>>,
    /// Optional path to the active slot's precomputed source index
    /// (`source.zhr`) so the delta estimate and stats reflect slot reuse.
    pub source_index: Option<PathBuf>,
    /// Optional live install progress callback (`1..=99`) invoked as the
    /// range server serves delta bytes to SWUpdate.
    pub on_progress: Option<Arc<dyn Fn(u8) + Send + Sync>>,
}

impl DeltaInstall {
    pub fn new(
        component: Component,
        zck_url: impl Into<String>,
        cache_root: impl Into<PathBuf>,
    ) -> DeltaInstall {
        DeltaInstall {
            component,
            zck_url: zck_url.into(),
            cache_root: cache_root.into(),
            budget: Budget::default(),
            bind: default_bind(),
            link: None,
            ble: None,
            ble_len: 0,
            peer_url: None,
            local_zck: None,
            swu_header: None,
            source_index: None,
            on_progress: None,
        }
    }

    /// Serve a local `.zck` in place through the local-file source. Its plan
    /// is read from the header like any other source's.
    pub fn with_local_zck(mut self, path: impl Into<PathBuf>) -> DeltaInstall {
        self.local_zck = Some(path.into());
        self
    }
}

/// Why a delta install did not produce an install.
#[derive(Debug)]
pub struct DeltaFailure {
    /// The refusal cause, for the error report. There is no full-image
    /// fallback to select.
    pub trigger: Option<Trigger>,
    pub message: String,
    /// What the server actually moved before the failure, when it was serving
    /// (A4's "actual after a terminal failure"). `None` = the transfer never
    /// started.
    pub stats: Option<TransferStats>,
}

impl DeltaFailure {
    fn refused(trigger: Trigger, message: impl Into<String>) -> DeltaFailure {
        DeltaFailure {
            trigger: Some(trigger),
            message: message.into(),
            stats: None,
        }
    }

    fn failed(message: impl Into<String>) -> DeltaFailure {
        DeltaFailure {
            trigger: None,
            message: message.into(),
            stats: None,
        }
    }
}

/// Bind the loopback server over the precedence-selected backend, run
/// `install`, stop the server and report the transfer accounting.
///
/// The cache's attempt counter is incremented first: the three-attempt budget
/// is what turns "retried forever" into [`Trigger::RetryBudgetExhausted`]. The
/// cache is removed only after a successful install.
pub fn serve_and_install(
    mut request: DeltaInstall,
    install: &mut dyn FnMut(SourceKind) -> Result<(), DeviceError>,
) -> Result<TransferStats, DeltaFailure> {
    // A3: a local `.zck` is the byte source itself, read in place. No network
    // backend is opened and nothing is staged.
    if let Some(path) = request.local_zck.take() {
        let source = match crate::range::FileSource::open(&path) {
            Ok(source) => source,
            Err(e) => {
                return Err(DeltaFailure::failed(format!(
                    "open {}: {e}",
                    path.display()
                )))
            }
        };
        return serve(request, Box::new(source), SourceKind::LocalFile, install);
    }
    // Byte-source precedence: the phone first, then the CDN, then the peer.
    let ble = request.ble.take();
    let (source, kind): (Box<dyn crate::range::Source>, SourceKind) =
        if let Some(feed) = ble {
            if request.ble_len == 0 {
                return Err(DeltaFailure::failed("BLE session claims no image size"));
            }
            (Box::new(ble::BleSource::new(feed, request.ble_len)), SourceKind::Ble)
        } else if request.zck_url.is_empty() {
            match &request.peer_url {
                Some(url) => match CdnSource::open_as(url.clone(), request.budget, SourceKind::Peer)
                {
                    Ok(peer) => (Box::new(peer), SourceKind::Peer),
                    Err(peer_error) => {
                        return Err(DeltaFailure::failed(format!("peer {url}: {peer_error}")))
                    }
                },
                None => {
                    return Err(DeltaFailure::refused(
                        Trigger::NoRangeCapability,
                        "no BLE session, CDN .zck URL, or peer range server available",
                    ))
                }
            }
        } else {
            match CdnSource::open(&request.zck_url, request.budget) {
                Ok(cdn) => {
                    // The probe already ran; a WholeOnly result can never serve
                    // a delta, so refuse the install rather than pulling a full
                    // image.
                    if cdn.support() == RangeSupport::WholeOnly {
                        return Err(DeltaFailure::refused(
                            Trigger::CdnWithoutRange,
                            format!("{} answers 200 to a range request", request.zck_url),
                        ));
                    }
                    (Box::new(cdn), SourceKind::Cdn)
                }
                Err(e) => match &request.peer_url {
                    Some(url) => match CdnSource::open_as(url.clone(), request.budget, SourceKind::Peer)
                    {
                        Ok(peer) => (Box::new(peer), SourceKind::Peer),
                        Err(peer_error) => {
                            return Err(DeltaFailure::failed(format!(
                                "{}: {e}; peer {url}: {peer_error}",
                                request.zck_url
                            )))
                        }
                    },
                    None => {
                        return Err(DeltaFailure::failed(format!("{}: {e}", request.zck_url)))
                    }
                },
            }
        };
    serve(request, source, kind, install)
}

fn serve(
    request: DeltaInstall,
    source: Box<dyn crate::range::Source>,
    kind: SourceKind,
    install: &mut dyn FnMut(SourceKind) -> Result<(), DeviceError>,
) -> Result<TransferStats, DeltaFailure> {
    let total = source.len();
    // A4: the plan is the served object's zchunk header. Prefer the detached
    // header already carried inside the staged `.swu` (`slot.ext4`) so BLE/CDN
    // installs never burn ~90 KiB of wire traffic just to compute the estimate,
    // falling back to reading the header from the byte source when no `.swu`
    // header was supplied (e.g. direct source tests).
    let plan = request
        .swu_header
        .as_deref()
        .and_then(|hdr| crate::zckplan::Plan::from_header(hdr, total).ok())
        .or_else(|| crate::zckplan::Plan::read_from(source.as_ref()).ok());
    let missing = match &plan {
        Some(plan) => plan.body(),
        None => RangeSet::full(total),
    };
    let plan_total = plan.as_ref().map_or(total, |plan| plan.total);
    let source_digests = request
        .source_index
        .as_deref()
        .and_then(|path| crate::zckplan::read_source_digests(path).ok());
    let slot_reused = match (&plan, &source_digests) {
        (Some(plan), Some(digests)) => plan.slot_reused(digests),
        _ => 0,
    };
    // Count the attempt before any byte moves, so a crashed retry still counts.
    let mut cache = match RangeCache::open(&request.cache_root, request.component, missing.clone())
    {
        Ok(cache) => cache,
        Err(e) => return Err(DeltaFailure::failed(format!("range cache: {e}"))),
    };
    match cache.begin_attempt() {
        Ok(_) => {}
        Err(crate::range::cache::CacheError::BudgetExhausted { attempts }) => {
            // There is no full-image fallback and an end user must never need
            // SSH to recover from failed OTA attempts. Clear the range cache
            // (dropping any stale/corrupt blocks and resetting the counter)
            // and continue cleanly instead of locking out future installs.
            log::warn!(
                "OTA {} range cache exceeded retry budget ({attempts} attempts); clearing cache and starting fresh",
                request.component.wire()
            );
            if let Err(e) = cache.clear() {
                return Err(DeltaFailure::failed(format!("range cache clear: {e}")));
            }
            if let Err(e) = cache.begin_attempt() {
                return Err(DeltaFailure::failed(format!("range cache: {e}")));
            }
        }
        Err(e) => return Err(DeltaFailure::failed(format!("range cache: {e}"))),
    }
    let estimate = plan
        .as_ref()
        .map(|plan| plan.estimate_with_source(&cache, source_digests.as_ref()));
    drop(cache);
    match &estimate {
        Some(estimate) => log::info!(
            "OTA {} transfer estimate total={} reused={} fetch={} source={} method={}",
            request.component.wire(),
            estimate.total,
            estimate.reused,
            estimate.fetch,
            kind.wire(),
            crate::config::Method::Delta.wire()
        ),
        None => log::info!(
            "OTA {} transfer estimate unavailable reason=not-a-zchunk source={} method={}",
            request.component.wire(),
            kind.wire(),
            crate::config::Method::Delta.wire()
        ),
    }
    debug_assert_eq!(kind, source.kind());
    let expected_transfer = plan_total.saturating_sub(slot_reused);
    let mut fetch_plan = FetchPlan::new(Arc::from(source), request.component, request.cache_root.clone())
        .with_missing(missing)
        .with_plan_total(plan_total)
        .with_slot_reused(slot_reused);
    if let Some(cb) = request.on_progress {
        fetch_plan = fetch_plan.with_progress(expected_transfer, cb);
    }
    let server = match RangeServer::bind_link(request.bind, request.link, fetch_plan) {
        Ok(server) => server,
        // Fail closed: if another process holds the loopback port, refuse the
        // delta install instead of running SWUpdate without a byte source.
        Err(e) => return Err(DeltaFailure::failed(format!("bind range server: {e}"))),
    };
    let result = install(kind);
    server.stop();
    let stats = server.stats();
    // A4: the actual transfer, after completion, success or terminal failure.
    log::info!(
        "OTA {} transfer actual fetched={} reused={} total={} source={} method={}",
        request.component.wire(),
        stats.fetched,
        stats.reused,
        stats.total,
        stats.source.wire(),
        stats.method.wire()
    );
    match result {
        Ok(()) => {
            // The install succeeded: the cached bytes are dead weight and the
            // abandoned-delta retry budget is proven no longer needed.
            if let Ok(mut cache) =
                RangeCache::open(&request.cache_root, request.component, RangeSet::full(total))
            {
                let _ = cache.install_succeeded();
            }
            Ok(stats)
        }
        Err(e) => {
            let mut failure = DeltaFailure::refused(
                Trigger::NonTransportDeltaFailure,
                format!("install: {e}"),
            );
            failure.stats = Some(stats);
            Err(failure)
        }
    }
}
