//! The loopback range source: an HTTP/1.1 server on `127.0.0.1:9180`
//! that serves `/current.zck` to SWUpdate, plus the append-only range cache
//! under `/data/ota/<component>/ranges/`.
//!
//! SWUpdate's delta handler is given one fixed url
//! (`http://127.0.0.1:9180/current.zck`, §1.2) and asks for zchunk chunk
//! ranges. This module answers those requests from a [`FetchPlan`] [`Source`]:
//! [`backends::ble::BleSource`] (phone BLE range session),
//! [`backends::cdn::CdnSource`] (CDN HTTPS ranges and, opened with
//! [`SourceKind::Peer`], the DBC pulling from the MDB's peer listener), and
//! [`FileSource`] (a local `.zck` already on `/data`).
//!
//! Two pieces of accounting are the whole point of the design:
//! every byte that is served from the cache is *reused*, every byte read from
//! the source is *fetched*, and the cache survives a killed install so the
//! retry fetches strictly fewer bytes.
//!
//! ```text
//! let plan = FetchPlan::new(Arc::new(FileSource::open(zck)?), Component::Mdb, "/data/ota");
//! let server = RangeServer::bind(default_bind(), plan)?;
//! … swupdate -i swu -e stable,copy1 -v -l 4 …
//! server.stop();
//! ```

pub mod backends;
pub mod cache;
pub mod http;

use std::io;
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::config::{Component, Method};
use crate::status::TransferStats;
use crate::swupdate::SourceKind;

use cache::RangeCache;

/// The port of the fixed loopback url in `sw-description` (§1.2).
pub const PORT: u16 = 9180;
/// The read size of one source/cache block.
pub const BLOCK: u64 = 64 * 1024;
/// How many connection workers may run at once. A further client is answered
/// with `503` and closed, so a stalled or trickling peer cannot pin unbounded
/// threads and sockets (the bounded-RAM rule applies to the server too).
pub const MAX_CONNECTIONS: usize = 16;

/// The fixed loopback address SWUpdate's `url` points at.
pub fn default_bind() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], PORT))
}

/// A link-facing listener for the board-to-board transfer.
///
/// It exists only while the MDB is serving a DBC update, and it accepts
/// **only** [`allow`](LinkAccess::allow): the DBC's link address. Any other
/// peer is closed without reading or answering, so the range endpoint is not
/// reachable from the vehicle network at large.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkAccess {
    /// The address the listener binds (the MDB's own link address).
    pub bind: SocketAddr,
    /// The one peer address allowed to connect.
    pub allow: IpAddr,
}

/// One inclusive byte range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    pub start: u64,
    pub end: u64,
}

impl Range {
    /// The number of bytes in the range.
    pub fn len(&self) -> u64 {
        self.end - self.start + 1
    }

    /// Whether the range contains no bytes.
    pub fn is_empty(&self) -> bool {
        self.start > self.end
    }

    /// Whether `[start, start+len)` lies inside this range.
    pub fn contains(&self, start: u64, len: u64) -> bool {
        if len == 0 {
            return start >= self.start && start <= self.end.saturating_add(1);
        }
        match start.checked_add(len - 1) {
            Some(end) => start >= self.start && end <= self.end,
            None => false,
        }
    }
}

/// A sorted, non-overlapping, coalesced set of byte ranges.
///
/// The server coalesces adjacent and overlapping requested ranges before it
/// answers (so the common zchunk pattern of consecutive chunks becomes one
/// `206` part), and the cache uses the set as its hard bound: a byte outside
/// the plan's missing set is never stored.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RangeSet {
    ranges: Vec<Range>,
}

impl RangeSet {
    /// Sort, merge overlapping and adjacent ranges.
    pub fn new(ranges: impl IntoIterator<Item = Range>) -> RangeSet {
        let mut sorted: Vec<Range> = ranges.into_iter().filter(|r| r.start <= r.end).collect();
        sorted.sort_by_key(|r| r.start);
        let mut merged: Vec<Range> = Vec::with_capacity(sorted.len());
        for r in sorted {
            match merged.last_mut() {
                Some(last) if r.start <= last.end.saturating_add(1) => {
                    last.end = last.end.max(r.end);
                }
                _ => merged.push(r),
            }
        }
        RangeSet { ranges: merged }
    }

    pub fn empty() -> RangeSet {
        RangeSet::default()
    }

    /// The whole resource, or the empty set for a zero-length one.
    pub fn full(total: u64) -> RangeSet {
        if total == 0 {
            RangeSet::empty()
        } else {
            RangeSet::new([Range {
                start: 0,
                end: total - 1,
            }])
        }
    }

    pub fn ranges(&self) -> &[Range] {
        &self.ranges
    }

    /// Whether `[start, start+len)` is wholly inside one range of the set.
    pub fn contains(&self, start: u64, len: u64) -> bool {
        if len == 0 {
            return true;
        }
        self.ranges.iter().any(|r| r.contains(start, len))
    }
}

/// Where the range bytes come from and how they are counted.
///
/// Implemented by [`backends::ble::BleSource`], [`backends::cdn::CdnSource`]
/// (both CDN and peer), and [`FileSource`] (local `.zck` files and tests).
pub trait Source: Send + Sync {
    fn kind(&self) -> SourceKind;
    fn len(&self) -> u64;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Read into `buf` at `offset`; a short read is fine, the caller loops.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;
}

/// A `.zck` already on disk (local staged asset or test fixture).
pub struct FileSource {
    file: std::fs::File,
    len: u64,
}

impl FileSource {
    pub fn open(path: impl AsRef<Path>) -> io::Result<FileSource> {
        let file = std::fs::File::open(path)?;
        let len = file.metadata()?.len();
        Ok(FileSource { file, len })
    }
}

impl Source for FileSource {
    fn kind(&self) -> SourceKind {
        SourceKind::LocalFile
    }

    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        use std::os::unix::fs::FileExt;
        self.file.read_at(buf, offset)
    }
}

/// What the server is asked to serve. `missing` is the plan's missing-byte
/// set (zchunk's chunk list after reuse); nothing outside it is ever fetched
/// into the cache.
pub struct FetchPlan {
    pub source: Arc<dyn Source>,
    /// The resource length: the bounds every served range is clamped to.
    pub total: u64,
    /// The plan's byte total, reported by [`RangeServer::stats`].
    /// It is the source length unless the caller has a chunk plan: a `.zck`'s
    /// header is not part of the transfer, so counting the file would report
    /// bytes nobody fetches.
    pub plan_total: u64,
    /// Compressed body bytes already present in the active slot (`source.zhr`),
    /// which SWUpdate copies locally without requesting from this server.
    pub slot_reused: u64,
    /// Expected bytes this server will serve to SWUpdate (plan body minus
    /// `slot_reused`), used to compute live install progress (`1..=99%`).
    pub expected_transfer: u64,
    /// Optional live install progress callback (`1..=99`), invoked strictly
    /// when the integer percentage increases.
    pub on_progress: Option<Arc<dyn Fn(u8) + Send + Sync>>,
    pub missing: RangeSet,
    pub component: Component,
    pub method: Method,
    /// `/data/ota` on target; a temp dir in tests.
    pub cache_root: PathBuf,
}

impl FetchPlan {
    pub fn new(
        source: Arc<dyn Source>,
        component: Component,
        cache_root: impl Into<PathBuf>,
    ) -> FetchPlan {
        let total = source.len();
        FetchPlan {
            source,
            total,
            plan_total: total,
            slot_reused: 0,
            expected_transfer: total,
            on_progress: None,
            missing: RangeSet::full(total),
            component,
            method: Method::Delta,
            cache_root: cache_root.into(),
        }
    }

    pub fn with_missing(mut self, missing: RangeSet) -> FetchPlan {
        self.missing = missing;
        self
    }

    /// The chunk plan's byte total (a `.zck` body, header excluded).
    pub fn with_plan_total(mut self, plan_total: u64) -> FetchPlan {
        self.plan_total = plan_total;
        self.expected_transfer = plan_total.saturating_sub(self.slot_reused);
        self
    }

    /// Compressed body bytes already satisfied by the active slot (`source.zhr`).
    pub fn with_slot_reused(mut self, slot_reused: u64) -> FetchPlan {
        self.slot_reused = slot_reused;
        self.expected_transfer = self.plan_total.saturating_sub(slot_reused);
        self
    }

    /// Wire a live install-progress callback (`1..=99`).
    pub fn with_progress(
        mut self,
        expected_transfer: u64,
        on_progress: Arc<dyn Fn(u8) + Send + Sync>,
    ) -> FetchPlan {
        self.expected_transfer = expected_transfer;
        self.on_progress = Some(on_progress);
        self
    }
}

/// Server state shared by every connection thread.
pub(crate) struct Shared {
    pub(crate) plan: FetchPlan,
    cache: Mutex<RangeCache>,
    reused: AtomicU64,
    fetched: AtomicU64,
    last_progress_pct: AtomicU8,
}

impl Shared {
    fn cache(&self) -> MutexGuard<'_, RangeCache> {
        // A poisoned lock means one connection panicked; the cache file is
        // still consistent (records are whole frames), so keep serving.
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn report_progress(&self) {
        let Some(cb) = self.plan.on_progress.as_ref() else {
            return;
        };
        let expected = self.plan.expected_transfer;
        if expected == 0 {
            return;
        }
        let served = self
            .fetched
            .load(Ordering::Relaxed)
            .saturating_add(self.reused.load(Ordering::Relaxed));
        let pct = (served.saturating_mul(99) / expected).min(99) as u8;
        if pct == 0 {
            return;
        }
        let prev = self.last_progress_pct.fetch_max(pct, Ordering::Relaxed);
        if pct > prev {
            cb(pct);
        }
    }

    /// The exact bytes of `[start, start+len)` from the cache or the source.
    /// Bytes inside the plan's missing set are appended to the cache.
    pub(crate) fn block(&self, start: u64, len: u64) -> io::Result<Vec<u8>> {
        if len == 0 || start >= self.plan.total {
            return Ok(Vec::new());
        }
        let len = len.min(self.plan.total - start);
        let hit = self.cache().get(start, len);
        if let Some(hit) = hit {
            self.reused.fetch_add(len, Ordering::Relaxed);
            self.report_progress();
            return Ok(hit);
        }
        let mut buf = vec![0u8; len as usize];
        read_exact_at(self.plan.source.as_ref(), start, &mut buf)?;
        self.fetched.fetch_add(len, Ordering::Relaxed);
        // Best effort: a full `/data` ceiling must not fail the transfer, the
        // bytes are already in hand and the next attempt simply refetches.
        let _ = self.cache().record(start, &buf);
        self.report_progress();
        Ok(buf)
    }
}

fn read_exact_at(source: &dyn Source, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        match source.read_at(offset, buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "range source ended before the plan's total",
                ))
            }
            Ok(n) => {
                offset += n as u64;
                let (_, rest) = buf.split_at_mut(n);
                buf = rest;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// The loopback HTTP server. Bound on `bind`, stopped with [`stop`].
///
/// [`stop`]: RangeServer::stop
pub struct RangeServer {
    addr: SocketAddr,
    link_addr: Option<SocketAddr>,
    stop: Arc<AtomicBool>,
    shared: Arc<Shared>,
    accept: Mutex<Option<JoinHandle<()>>>,
}

impl RangeServer {
    /// Bind and serve. The listener thread polls a non-blocking socket, so it
    /// needs no wake connection and [`stop`](RangeServer::stop) lands in a few
    /// milliseconds.
    pub fn bind(bind: SocketAddr, plan: FetchPlan) -> io::Result<RangeServer> {
        RangeServer::bind_link(bind, None, plan)
    }

    /// Bind the loopback server and, when the MDB is serving a DBC update, the
    /// link listener that accepts only [`LinkAccess::allow`]. Both
    /// listeners live and die with this server: there is no detached one.
    pub fn bind_link(
        bind: SocketAddr,
        link: Option<LinkAccess>,
        plan: FetchPlan,
    ) -> io::Result<RangeServer> {
        let cache = RangeCache::open(&plan.cache_root, plan.component, plan.missing.clone())?;
        let listener = TcpListener::bind(bind)?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let mut listeners = vec![(listener, None)];
        let mut link_addr = None;
        if let Some(access) = link {
            let link_listener = TcpListener::bind(access.bind)?;
            link_listener.set_nonblocking(true)?;
            link_addr = Some(link_listener.local_addr()?);
            listeners.push((link_listener, Some(access.allow)));
        }
        Self::spawn_server(addr, link_addr, listeners, plan, cache)
    }

    /// Bind ONLY the link-facing listener (accepting only [`LinkAccess::allow`])
    /// without occupying `127.0.0.1:9180`. Used by the MDB to serve a staged DBC
    /// `.img.zck` to the DBC while `vehicle.dbc-updating` is active.
    pub fn bind_peer_only(link: LinkAccess, plan: FetchPlan) -> io::Result<RangeServer> {
        let cache = RangeCache::open(&plan.cache_root, plan.component, plan.missing.clone())?;
        let link_listener = TcpListener::bind(link.bind)?;
        link_listener.set_nonblocking(true)?;
        let link_addr = link_listener.local_addr()?;
        let listeners = vec![(link_listener, Some(link.allow))];
        Self::spawn_server(link_addr, Some(link_addr), listeners, plan, cache)
    }

    fn spawn_server(
        addr: SocketAddr,
        link_addr: Option<SocketAddr>,
        listeners: Vec<(TcpListener, Option<IpAddr>)>,
        plan: FetchPlan,
        cache: RangeCache,
    ) -> io::Result<RangeServer> {
        let shared = Arc::new(Shared {
            plan,
            cache: Mutex::new(cache),
            reused: AtomicU64::new(0),
            fetched: AtomicU64::new(0),
            last_progress_pct: AtomicU8::new(0),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let active = Arc::new(AtomicUsize::new(0));
        // Thread names are unique per server, so an operator (and the test
        // that counts workers) can attribute them to this listener.
        let name = format!("sr{}", addr.port());
        let accept = thread::Builder::new().name(name.clone()).spawn({
            let shared = Arc::clone(&shared);
            let stop = Arc::clone(&stop);
            move || accept_loop(listeners, shared, stop, active, name)
        })?;
        Ok(RangeServer {
            addr,
            link_addr,
            stop,
            shared,
            accept: Mutex::new(Some(accept)),
        })
    }

    /// The bound address (`127.0.0.1:9180` on target, port 0 in tests).
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The link listener's bound address, when one was requested.
    pub fn link_addr(&self) -> Option<SocketAddr> {
        self.link_addr
    }

    /// Close the listener and wait for the accept thread.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let handle = {
            let mut guard = self.accept.lock().unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }

    /// What this transfer moved: the server's reused/fetched counters (plus
    /// slot-reused chunks from `source.zhr`) and the plan's total/source/method.
    pub fn stats(&self) -> TransferStats {
        let fetched = self.shared.fetched.load(Ordering::Relaxed);
        let cache_reused = self.shared.reused.load(Ordering::Relaxed);
        let slot_reused = self.shared.plan.slot_reused.min(
            self.shared
                .plan
                .plan_total
                .saturating_sub(fetched.saturating_add(cache_reused)),
        );
        TransferStats {
            reused: cache_reused.saturating_add(slot_reused),
            fetched,
            total: self.shared.plan.plan_total,
            source: self.shared.plan.source.kind(),
            method: self.shared.plan.method,
        }
    }
}

impl Drop for RangeServer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A worker slot: dropping it frees capacity for the next client.
struct Slot(Arc<AtomicUsize>);

impl Slot {
    fn acquire(active: &Arc<AtomicUsize>) -> Option<Slot> {
        let mut current = active.load(Ordering::SeqCst);
        loop {
            if current >= MAX_CONNECTIONS {
                return None;
            }
            match active.compare_exchange(current, current + 1, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return Some(Slot(Arc::clone(active))),
                Err(actual) => current = actual,
            }
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Drop a client beyond [`MAX_CONNECTIONS`] with a defined answer instead of
/// spawning a thread for it. The 503 is tiny, so it fits the socket buffer and
/// never blocks the accept loop.
fn refuse(mut stream: TcpStream) {
    use std::io::Write;
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
    let _ = stream.write_all(
        b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    );
}

fn accept_loop(
    listeners: Vec<(TcpListener, Option<IpAddr>)>,
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    active: Arc<AtomicUsize>,
    name: String,
) {
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let mut idle = true;
        for (listener, allow) in &listeners {
            loop {
                match listener.accept() {
                    Ok((stream, peer)) => {
                        idle = false;
                        // The link listener serves its one allowed peer
                        // and closes every other source without reading it.
                        if allow.is_some_and(|allow| peer.ip() != allow) {
                            drop(stream);
                            continue;
                        }
                        // Capacity is reserved before a thread exists, so 250
                        // stalled clients cost 250 sockets and one 503 each,
                        // not 250 threads.
                        let Some(slot) = Slot::acquire(&active) else {
                            refuse(stream);
                            continue;
                        };
                        // A connection thread is never joined: it ends on its
                        // request deadline or the stop flag, and never holds
                        // the listener.
                        let shared = Arc::clone(&shared);
                        let stop = Arc::clone(&stop);
                        let name = name.clone();
                        let _ = thread::Builder::new().name(name).spawn(move || {
                            let _slot = slot;
                            let _ = http::serve(stream, &shared, &stop);
                        });
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    // One listener failing never takes the other down.
                    Err(_) => break,
                }
            }
        }
        // 2 ms poll instead of a self-connect wake-up: low overhead while
        // serving, and stop() returns promptly.
        if idle {
            thread::sleep(Duration::from_millis(2));
        }
    }
}
