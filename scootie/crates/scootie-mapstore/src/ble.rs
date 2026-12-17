//! Map update byte source over the BLE OTA range session.
//!
//! `scootie-bluetooth` publishes a phone range session in the `ota` hash
//! (`range-session:map`, `range-tag:map`, `range-image-size:map`,
//! `range-zck-sha256:map`), forwards mapstore range requests from
//! `scooter:ota:map:req` as `ota.range_req` events, and hands phone data
//! frames back on `scooter:ota:map:range` as `[offset u64 LE][payload]`.
//! [`BleRangeReader`] turns that into the same [`RangeReader`] used by the
//! file and HTTP update paths.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use scootie_bus::broker::Val;
use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;

use crate::range::RangeReader;

pub const MAP_COMPONENT: &str = "map";
pub const Q_UPDATE_MAP: &str = "scooter:update:map";
pub const Q_OTA_REQ_MAP: &str = "scooter:ota:map:req";
pub const Q_OTA_RANGE_MAP: &str = "scooter:ota:map:range";

pub const F_RANGE_SESSION: &str = "range-session";
pub const F_RANGE_TAG: &str = "range-tag";
pub const F_RANGE_IMAGE_SIZE: &str = "range-image-size";
pub const F_RANGE_ZCK_SHA256: &str = "range-zck-sha256";

/// Protocol maximum one `RANGE_REQ` may cover.
pub const MAX_REQUEST_LEN: u32 = 1_048_576;
/// Mapstore request chunk size (256 KiB, within the 256-512 KiB target).
pub const REQUEST_CHUNK_LEN: u32 = 256 * 1024;
pub const DEFAULT_FRAME_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_MAX_RETRIES: u32 = 3;

const MAX_PENDING_FRAMES: usize = 512;
const MAX_PENDING_BYTES: usize = 8 * 1024 * 1024;

pub fn map_field(base: &str) -> String {
    format!("{base}:{MAP_COMPONENT}")
}

/// The phone's open map range session, as published on the `ota` hash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub tag: String,
    pub image_size: u64,
    /// Lowercase hex of the full target `.scootiemap` digest.
    pub sha256_hex: String,
}

impl Session {
    pub fn from_ota_hash(hash: &BTreeMap<String, Val>) -> io::Result<Self> {
        let val_text = |name: &str| -> Option<String> {
            match hash.get(name) {
                Some(Val::Text(t)) => Some(t.clone()),
                Some(Val::Int(i)) => Some(i.to_string()),
                Some(Val::Bool(b)) => Some(b.to_string()),
                Some(Val::Float(f)) => Some(f.to_string()),
                _ => None,
            }
        };
        let session = val_text(&map_field(F_RANGE_SESSION)).unwrap_or_default();
        if session != "open" {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "map range session is not open",
            ));
        }
        let tag = val_text(&map_field(F_RANGE_TAG)).unwrap_or_default();
        if tag.is_empty() || tag.len() > 32 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "map range session has an invalid tag",
            ));
        }
        let image_size = val_text(&map_field(F_RANGE_IMAGE_SIZE))
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|size| *size > 0)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "map range session has an invalid image size",
                )
            })?;
        let sha256_hex = val_text(&map_field(F_RANGE_ZCK_SHA256))
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "map range session has an invalid SHA-256 digest",
                )
            })?;
        Ok(Self {
            tag,
            image_size,
            sha256_hex,
        })
    }

    /// Decoded SHA-256 of the full target stream (`.scootiemap` or patch).
    pub fn sha256(&self) -> [u8; 32] {
        let mut out = [0u8; 32];
        for (index, slot) in out.iter_mut().enumerate() {
            *slot = u8::from_str_radix(&self.sha256_hex[index * 2..index * 2 + 2], 16)
                .expect("validated hex digest");
        }
        out
    }
}

/// Frame + request channel used by [`BleRangeReader`]. [`BusFeed`] is the
/// on-device implementation; tests supply a scripted one.
pub trait BleFeed: Send + Sync {
    /// Ask the phone for `[offset, offset+len)`.
    fn request(&self, offset: u64, len: u32) -> io::Result<()>;

    /// Next `[offset u64 LE][payload]` frame, waiting up to `timeout`.
    /// `None` means the wait elapsed without a frame.
    fn next(&self, timeout: Duration) -> io::Result<Option<(u64, Vec<u8>)>>;

    /// Whether the range session backing this feed is still open.
    fn session_open(&self) -> io::Result<bool> {
        Ok(true)
    }
}

/// Parse one binary queue frame `[offset u64 LE][payload]`.
pub fn parse_frame(bytes: &[u8]) -> io::Result<(u64, Vec<u8>)> {
    if bytes.len() < 8 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "map range frame is shorter than its offset prefix",
        ));
    }
    let offset = u64::from_le_bytes(bytes[..8].try_into().unwrap());
    Ok((offset, bytes[8..].to_vec()))
}

/// Format one `range-req:<offset>:<len>` bus request.
pub fn format_request(offset: u64, len: u32) -> String {
    format!("range-req:{offset}:{len}")
}

/// Bus-backed feed: requests ride `scooter:ota:map:req` to bluetooth-service
/// and payloads arrive on `scooter:ota:map:range`. It owns a client connection
/// separate from the service's control/publisher connection.
pub struct BusFeed {
    client: Mutex<Client>,
    session: Session,
}

impl BusFeed {
    pub fn connect(socket: &Path) -> io::Result<Self> {
        let mut client = Client::connect(socket).map_err(io::Error::other)?;
        drain_queue(&mut client, Q_OTA_RANGE_MAP);
        drain_queue(&mut client, Q_OTA_REQ_MAP);
        let hash = client.state_get(StateKey::Ota).map_err(io::Error::other)?;
        let session = Session::from_ota_hash(&hash)?;
        Ok(Self {
            client: Mutex::new(client),
            session,
        })
    }

    pub fn session(&self) -> &Session {
        &self.session
    }
}

fn drain_queue(client: &mut Client, queue: &str) {
    for _ in 0..512 {
        match client.queue_try_receive(queue) {
            Ok(Some(_)) => continue,
            _ => break,
        }
    }
}

impl BleFeed for BusFeed {
    fn request(&self, offset: u64, len: u32) -> io::Result<()> {
        if len == 0 || len > MAX_REQUEST_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("map range request length {len} out of bounds"),
            ));
        }
        let end = offset.checked_add(u64::from(len)).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "map range request overflow")
        })?;
        if end > self.session.image_size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "map range request {offset}..{end} exceeds image size {}",
                    self.session.image_size
                ),
            ));
        }
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        client
            .queue_send(Q_OTA_REQ_MAP, format_request(offset, len).as_bytes())
            .map_err(io::Error::other)
    }

    fn next(&self, timeout: Duration) -> io::Result<Option<(u64, Vec<u8>)>> {
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        let deadline_ms = timeout.as_millis().clamp(1, u64::MAX as u128) as u64;
        match client.queue_receive(Q_OTA_RANGE_MAP, deadline_ms) {
            Ok(Some(bytes)) => parse_frame(&bytes).map(Some),
            Ok(None) => Ok(None),
            Err(err) if err.is_timeout() || err.is_idle() => Ok(None),
            Err(err) => Err(io::Error::other(err.to_string())),
        }
    }

    fn session_open(&self) -> io::Result<bool> {
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        let hash = client.state_get(StateKey::Ota).map_err(io::Error::other)?;
        match Session::from_ota_hash(&hash) {
            Ok(current) => Ok(current == self.session),
            Err(err)
                if err.kind() == io::ErrorKind::NotConnected
                    || err.kind() == io::ErrorKind::InvalidData =>
            {
                Ok(false)
            }
            Err(err) => Err(err),
        }
    }
}

struct Pending {
    frames: Vec<(u64, Vec<u8>)>,
    bytes: usize,
}

impl Pending {
    fn new() -> Self {
        Self {
            frames: Vec::new(),
            bytes: 0,
        }
    }

    fn stash(&mut self, offset: u64, payload: Vec<u8>) {
        if payload.is_empty() {
            return;
        }
        while self.frames.len() >= MAX_PENDING_FRAMES
            || self.bytes + payload.len() > MAX_PENDING_BYTES
        {
            if self.frames.is_empty() {
                break;
            }
            let (_, dropped) = self.frames.remove(0);
            self.bytes = self.bytes.saturating_sub(dropped.len());
        }
        self.bytes += payload.len();
        self.frames.push((offset, payload));
    }

    fn take(&mut self, offset: u64, want: usize) -> Option<Vec<u8>> {
        let mut best: Option<(usize, u64)> = None;
        for (index, (start, data)) in self.frames.iter().enumerate() {
            let end = start.saturating_add(data.len() as u64);
            if *start <= offset && offset < end {
                let candidate_end = end;
                if best.is_none_or(|(_, best_end)| candidate_end >= best_end) {
                    best = Some((index, candidate_end));
                }
            }
        }
        let (index, _) = best?;
        let (start, data) = self.frames.remove(index);
        self.bytes = self.bytes.saturating_sub(data.len());
        let skip = (offset - start) as usize;
        let take = want.min(data.len().saturating_sub(skip));
        if take == 0 {
            // Frame did not actually cover offset (should not happen).
            self.stash(start, data);
            return None;
        }
        let out = data[skip..skip + take].to_vec();
        let consumed = skip + take;
        if consumed < data.len() {
            let tail = data[consumed..].to_vec();
            self.bytes += tail.len();
            self.frames.push((start + consumed as u64, tail));
        }
        Some(out)
    }
}

/// [`RangeReader`] over a BLE phone range session.
pub struct BleRangeReader {
    feed: Box<dyn BleFeed>,
    session: Session,
    frame_timeout: Duration,
    max_retries: u32,
    read_lock: Mutex<()>,
    pending: Mutex<Pending>,
}

impl BleRangeReader {
    pub fn new(feed: Box<dyn BleFeed>, session: Session) -> Self {
        Self {
            feed,
            session,
            frame_timeout: DEFAULT_FRAME_TIMEOUT,
            max_retries: DEFAULT_MAX_RETRIES,
            read_lock: Mutex::new(()),
            pending: Mutex::new(Pending::new()),
        }
    }

    /// Read the session fields and connect a bus-backed feed.
    pub fn from_bus(socket: &Path) -> io::Result<Self> {
        let feed = BusFeed::connect(socket)?;
        let session = feed.session().clone();
        Ok(Self::new(Box::new(feed), session))
    }

    pub fn with_frame_timeout(mut self, timeout: Duration) -> Self {
        self.frame_timeout = timeout;
        self
    }

    pub fn with_max_retries(mut self, retries: u32) -> Self {
        self.max_retries = retries;
        self
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    fn take(&self, offset: u64, want: usize) -> Option<Vec<u8>> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        pending.take(offset, want)
    }

    fn stash(&self, offset: u64, payload: Vec<u8>) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        pending.stash(offset, payload);
    }

    fn read_chunk(
        &self,
        offset: u64,
        buf: &mut [u8],
        requested: &mut bool,
        retries: &mut u32,
        deadline: &mut Instant,
    ) -> io::Result<()> {
        let target = buf.len();
        let mut filled = 0usize;
        let end = offset
            .checked_add(target as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "range overflow"))?;
        loop {
            if filled >= target {
                return Ok(());
            }
            let cur = offset + filled as u64;
            if let Some(data) = self.take(cur, target - filled) {
                let n = data.len().min(target - filled);
                buf[filled..filled + n].copy_from_slice(&data[..n]);
                filled += n;
                *retries = 0;
                *deadline = Instant::now() + self.frame_timeout;
                continue;
            }
            if !*requested || Instant::now() >= *deadline {
                if *requested {
                    if !self.feed.session_open()? {
                        return Err(io::Error::new(
                            io::ErrorKind::ConnectionAborted,
                            "map range session closed",
                        ));
                    }
                    if *retries >= self.max_retries {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "map range session did not answer the request",
                        ));
                    }
                    *retries += 1;
                } else if !self.feed.session_open()? {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        "map range session closed",
                    ));
                }
                let remaining = (target - filled) as u32;
                if remaining == 0 || remaining > MAX_REQUEST_LEN {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("map range request length {remaining} out of bounds"),
                    ));
                }
                self.feed.request(cur, remaining)?;
                *requested = true;
                *deadline = Instant::now() + self.frame_timeout;
                continue;
            }
            let wait = deadline.saturating_duration_since(Instant::now());
            if wait.is_zero() {
                continue;
            }
            let slice = wait.min(Duration::from_millis(250));
            match self.feed.next(slice)? {
                Some((frame_offset, payload)) => {
                    if payload.is_empty() {
                        continue;
                    }
                    let frame_end =
                        frame_offset
                            .checked_add(payload.len() as u64)
                            .ok_or_else(|| {
                                io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "map range frame overflow",
                                )
                            })?;
                    if frame_end > self.session.image_size {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "map range frame {frame_offset}..{frame_end} exceeds image size {}",
                                self.session.image_size
                            ),
                        ));
                    }
                    let overlaps_window = frame_offset < end && frame_end > offset;
                    self.stash(frame_offset, payload);
                    if overlaps_window {
                        *deadline = Instant::now() + self.frame_timeout;
                    }
                }
                None => {
                    // Poll session state between slices so an aborted range
                    // session is reported promptly instead of after the full
                    // frame timeout.
                    if !self.feed.session_open()? {
                        return Err(io::Error::new(
                            io::ErrorKind::ConnectionAborted,
                            "map range session closed",
                        ));
                    }
                }
            }
        }
    }
}

impl RangeReader for BleRangeReader {
    fn len(&self) -> u64 {
        self.session.image_size
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || offset >= self.session.image_size {
            return Ok(0);
        }
        let _guard = self.read_lock.lock().unwrap_or_else(|e| e.into_inner());
        let want = (self.session.image_size - offset).min(buf.len() as u64) as usize;
        let chunk_max = REQUEST_CHUNK_LEN as usize;
        let mut filled = 0usize;
        let mut requested = false;
        let mut retries = 0u32;
        let mut deadline = Instant::now();
        while filled < want {
            let chunk = (want - filled).min(chunk_max);
            let start = offset + filled as u64;
            self.read_chunk(
                start,
                &mut buf[filled..filled + chunk],
                &mut requested,
                &mut retries,
                &mut deadline,
            )?;
            filled += chunk;
            requested = false;
            retries = 0;
        }
        Ok(want)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::range::read_exact_at;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    fn session(len: u64) -> Session {
        Session {
            tag: "v-test".into(),
            image_size: len,
            sha256_hex: "a".repeat(64),
        }
    }

    struct FileFeed {
        data: Vec<u8>,
        requests: Mutex<Vec<(u64, u32)>>,
        frames: Mutex<VecDeque<(u64, Vec<u8>)>>,
        fail_requests: AtomicUsize,
        partial_first: AtomicBool,
        reverse_frames: AtomicBool,
        extra_frame: Mutex<Option<(u64, Vec<u8>)>>,
        open: AtomicBool,
        close_after_request: AtomicBool,
    }

    impl FileFeed {
        fn new(data: Vec<u8>) -> Arc<Self> {
            Arc::new(Self {
                data,
                requests: Mutex::new(Vec::new()),
                frames: Mutex::new(VecDeque::new()),
                fail_requests: AtomicUsize::new(0),
                partial_first: AtomicBool::new(false),
                reverse_frames: AtomicBool::new(false),
                extra_frame: Mutex::new(None),
                open: AtomicBool::new(true),
                close_after_request: AtomicBool::new(false),
            })
        }

        fn requests(&self) -> Vec<(u64, u32)> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl BleFeed for Arc<FileFeed> {
        fn request(&self, offset: u64, len: u32) -> io::Result<()> {
            (**self).request(offset, len)
        }

        fn next(&self, timeout: Duration) -> io::Result<Option<(u64, Vec<u8>)>> {
            (**self).next(timeout)
        }

        fn session_open(&self) -> io::Result<bool> {
            (**self).session_open()
        }
    }

    impl BleFeed for FileFeed {
        fn request(&self, offset: u64, len: u32) -> io::Result<()> {
            self.requests.lock().unwrap().push((offset, len));
            if self.close_after_request.load(Ordering::Relaxed) {
                self.open.store(false, Ordering::Relaxed);
                return Ok(());
            }
            if self.fail_requests.load(Ordering::Relaxed) > 0 {
                self.fail_requests.fetch_sub(1, Ordering::Relaxed);
                return Ok(());
            }
            let mut end = offset + u64::from(len);
            if self.partial_first.swap(false, Ordering::Relaxed) {
                end = offset + u64::from(len / 2).max(1);
            }
            let slice = &self.data[offset as usize..end as usize];
            const PIECE: usize = 64;
            let mut pieces = Vec::new();
            let mut pos = 0usize;
            while pos < slice.len() {
                let n = (slice.len() - pos).min(PIECE);
                pieces.push((offset + pos as u64, slice[pos..pos + n].to_vec()));
                pos += n;
            }
            if self.reverse_frames.load(Ordering::Relaxed) {
                pieces.reverse();
            }
            let mut frames = self.frames.lock().unwrap();
            if let Some(extra) = self.extra_frame.lock().unwrap().take() {
                frames.push_back(extra);
            }
            for piece in pieces {
                frames.push_back(piece);
            }
            Ok(())
        }

        fn next(&self, timeout: Duration) -> io::Result<Option<(u64, Vec<u8>)>> {
            if let Some(frame) = self.frames.lock().unwrap().pop_front() {
                return Ok(Some(frame));
            }
            std::thread::sleep(timeout.min(Duration::from_millis(5)));
            Ok(None)
        }

        fn session_open(&self) -> io::Result<bool> {
            Ok(self.open.load(Ordering::Relaxed))
        }
    }

    #[test]
    fn parses_session_and_frames() {
        let mut hash = BTreeMap::new();
        hash.insert(map_field(F_RANGE_SESSION), Val::Text("open".into()));
        hash.insert(map_field(F_RANGE_TAG), Val::Text("2026-12".into()));
        hash.insert(map_field(F_RANGE_IMAGE_SIZE), Val::Text("1234".into()));
        hash.insert(map_field(F_RANGE_ZCK_SHA256), Val::Text("AB".repeat(32)));
        let parsed = Session::from_ota_hash(&hash).unwrap();
        assert_eq!(parsed.tag, "2026-12");
        assert_eq!(parsed.image_size, 1234);
        assert_eq!(parsed.sha256_hex, "ab".repeat(32));

        hash.insert(map_field(F_RANGE_SESSION), Val::Text(String::new()));
        assert_eq!(
            Session::from_ota_hash(&hash).unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );

        let mut frame = 42u64.to_le_bytes().to_vec();
        frame.extend_from_slice(b"abc");
        assert_eq!(parse_frame(&frame).unwrap(), (42, b"abc".to_vec()));
        assert!(parse_frame(b"short").is_err());
        assert_eq!(format_request(10, 20), "range-req:10:20");
    }

    #[test]
    fn reassembles_out_of_order_and_interleaved_frames() {
        let data: Vec<u8> = (0..1024u32).map(|i| (i * 31) as u8).collect();
        let feed = FileFeed::new(data.clone());
        feed.reverse_frames.store(true, Ordering::Relaxed);
        *feed.extra_frame.lock().unwrap() = Some((500, data[500..600].to_vec()));
        let reader = BleRangeReader::new(Box::new(feed.clone()), session(data.len() as u64))
            .with_frame_timeout(Duration::from_millis(200));

        let mut first = [0u8; 200];
        read_exact_at(&reader, 0, &mut first).unwrap();
        assert_eq!(&first[..], &data[..200]);
        // The extra frame for offset 500 was stashed while reading 0..200.
        let mut middle = [0u8; 100];
        read_exact_at(&reader, 500, &mut middle).unwrap();
        assert_eq!(&middle[..], &data[500..600]);
        assert_eq!(feed.requests().len(), 1);
        assert_eq!(feed.requests()[0], (0, 200));
    }

    #[test]
    fn splits_large_reads_into_bounded_requests() {
        let data: Vec<u8> = (0..700_000u32).map(|i| (i * 17) as u8).collect();
        let feed = FileFeed::new(data.clone());
        let reader = BleRangeReader::new(Box::new(feed.clone()), session(data.len() as u64))
            .with_frame_timeout(Duration::from_millis(200));
        let mut buf = vec![0u8; data.len()];
        assert_eq!(reader.read_at(0, &mut buf).unwrap(), data.len());
        assert_eq!(buf, data);
        let requests = feed.requests();
        assert_eq!(
            requests.iter().map(|(_, len)| *len).sum::<u32>(),
            data.len() as u32
        );
        assert!(requests
            .iter()
            .all(|(_, len)| *len > 0 && *len <= REQUEST_CHUNK_LEN));
        assert!(requests.len() >= 3);
    }

    #[test]
    fn retries_after_timeout_and_resumes_partial_range() {
        let data: Vec<u8> = (0..256u32).map(|i| i as u8).collect();
        let feed = FileFeed::new(data.clone());
        feed.partial_first.store(true, Ordering::Relaxed);
        feed.fail_requests.store(1, Ordering::Relaxed);
        let reader = BleRangeReader::new(Box::new(feed.clone()), session(data.len() as u64))
            .with_frame_timeout(Duration::from_millis(15))
            .with_max_retries(3);
        let mut buf = [0u8; 128];
        read_exact_at(&reader, 40, &mut buf).unwrap();
        assert_eq!(&buf[..], &data[40..168]);
        let requests = feed.requests();
        // First request timed out entirely, then the half-response filled the
        // prefix and the retry asked only for the remaining tail.
        assert!(requests.len() >= 3);
        assert_eq!(requests[0], (40, 128));
        assert_eq!(requests[1], (40, 128));
        assert!(requests.iter().any(|(off, len)| *off > 40 && *len < 128));
    }

    #[test]
    fn reports_timeout_after_retry_budget() {
        let feed = FileFeed::new(vec![0u8; 64]);
        feed.fail_requests.store(100, Ordering::Relaxed);
        let reader = BleRangeReader::new(Box::new(feed.clone()), session(64))
            .with_frame_timeout(Duration::from_millis(5))
            .with_max_retries(2);
        let mut buf = [0u8; 32];
        let err = reader.read_at(0, &mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert_eq!(feed.requests().len(), 3);
    }

    #[test]
    fn reports_aborted_session_promptly() {
        let feed = FileFeed::new(vec![0u8; 64]);
        feed.open.store(false, Ordering::Relaxed);
        let reader = BleRangeReader::new(Box::new(feed.clone()), session(64))
            .with_frame_timeout(Duration::from_millis(5));
        let mut buf = [0u8; 32];
        let err = reader.read_at(0, &mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
        assert!(feed.requests().is_empty());

        let feed2 = FileFeed::new(vec![0u8; 64]);
        feed2.close_after_request.store(true, Ordering::Relaxed);
        let reader2 = BleRangeReader::new(Box::new(feed2.clone()), session(64))
            .with_frame_timeout(Duration::from_millis(5))
            .with_max_retries(5);
        let err = reader2.read_at(0, &mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
    }
}
