//! The BLE backend: a phone's range session as the install's byte source.
//!
//! bluetooth-service owns the wire (`RANGE_OPEN`/`RANGE_REQ`) and publishes the session
//! as `ota` hash fields; the receiver forwards each payload to
//! `scooter:ota:<component>:range` as `[offset u64 LE][payload]`, and
//! update-service asks for more ranges on `scooter:ota:<component>:req`. This
//! the first backend in the byte-source precedence, so an open, matching phone session
//! wins over the CDN and never has to wait for a network failure first.
//!
//! The session is *matched*, not merely present: a phone serving another tag,
//! another board's image or a different `.zck` is not a source for this plan,
//! and refusing it here keeps the precedence honest.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use scootie_bus::broker::Val;
use scootie_bus::client::Client;

use crate::config::Component;
use crate::range::Source;
use crate::swupdate::SourceKind;

/// The range-session fields on the `ota` hash (`bluetooth/ota/handoff.rs`).
pub const F_RANGE_SESSION: &str = "range-session";
pub const F_RANGE_TAG: &str = "range-tag";
pub const F_RANGE_IMAGE_SIZE: &str = "range-image-size";
pub const F_RANGE_ZCK_SHA256: &str = "range-zck-sha256";

/// One `RANGE_REQ` covers at most 1 MiB.
pub const MAX_REQUEST: u32 = 1_048_576;
/// Frames kept while waiting for the one a request wants.
const MAX_PENDING: usize = 256;

/// The phone's claim, as the `ota` hash carries it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub tag: String,
    pub image_size: u64,
    /// Lowercase hex of the `.zck` header digest.
    pub zck_sha256: String,
}

impl Session {
    /// Read the capability for `component`. `None` when no session is open.
    pub fn from_fields(component: Component, fields: &BTreeMap<String, Val>) -> Option<Session> {
        let text = |name: &str| -> Option<String> {
            match fields.get(&format!("{name}:{}", component.wire())) {
                Some(Val::Text(t)) => Some(t.clone()),
                Some(Val::Int(i)) => Some(i.to_string()),
                _ => None,
            }
        };
        if text(F_RANGE_SESSION)?.as_str() != "open" {
            return None;
        }
        Some(Session {
            tag: text(F_RANGE_TAG)?,
            image_size: text(F_RANGE_IMAGE_SIZE)?.parse().ok()?,
            zck_sha256: text(F_RANGE_ZCK_SHA256)?.to_ascii_lowercase(),
        })
    }

    /// Whether this session may serve the plan: same tag, and — when the plan
    /// knows them — the same image size and `.zck` digest.
    pub fn matches(&self, tag: &str, image_size: Option<u64>, zck_sha256: Option<&str>) -> bool {
        if !self.tag.is_empty() && !tag.is_empty() && self.tag != tag {
            return false;
        }
        if let Some(size) = image_size {
            if self.image_size != size {
                return false;
            }
        }
        if let Some(digest) = zck_sha256 {
            if !digest.is_empty() && self.zck_sha256 != digest.to_ascii_lowercase() {
                return false;
            }
        }
        true
    }
}

/// `scooter:ota:<component>:range` — the binary payload queue the receiver fills.
pub fn data_queue(component: Component) -> String {
    format!("scooter:ota:{}:range", component.wire())
}

/// `scooter:ota:<component>:req` — where this service asks `scootie-bluetooth` for ranges.
pub fn request_queue(component: Component) -> String {
    format!("scooter:ota:{}:req", component.wire())
}

/// `range-req:<offset>:<len>`, the wire request string.
pub fn request(offset: u64, len: u32) -> String {
    format!("range-req:{offset}:{len}")
}

/// `[offset u64 LE][payload]`, one forwarded range frame.
pub fn parse_frame(bytes: &[u8]) -> Option<(u64, &[u8])> {
    if bytes.len() < 8 {
        return None;
    }
    let offset = u64::from_le_bytes(bytes[..8].try_into().ok()?);
    Some((offset, &bytes[8..]))
}

/// Where a [`BleSource`] gets its frames. The on-target implementation is
/// [`BusFeed`]; tests drive a scripted one.
pub trait Feed: Send + Sync {
    /// Ask the phone for `[offset, offset+len)`.
    fn request(&self, offset: u64, len: u32) -> io::Result<()>;
    /// The next frame, waiting at most `timeout`. `None` = the wait expired.
    fn next(&self, timeout: Duration) -> io::Result<Option<(u64, Vec<u8>)>>;
}

/// The bus-backed feed: requests ride `scooter:ota:<component>:req` to
/// `scootie-bluetooth` and payloads arrive on `scooter:ota:<component>:range`.
/// It owns its own client connection so the loopback server's connection
/// threads can fetch without the service thread.
pub struct BusFeed {
    client: Mutex<Client>,
    request: String,
    data: String,
}

impl BusFeed {
    pub fn connect(socket: &Path, component: Component) -> io::Result<BusFeed> {
        let mut client = Client::connect(socket).map_err(io::Error::other)?;
        let data = data_queue(component);
        // Drain any stale frames left over from a previous aborted/failed
        // install before this session sends its first range request.
        for _ in 0..512 {
            match client.queue_receive(&data, 1) {
                Ok(Some(_)) => continue,
                _ => break,
            }
        }
        Ok(BusFeed {
            client: Mutex::new(client),
            request: request_queue(component),
            data,
        })
    }
}

impl Feed for BusFeed {
    fn request(&self, offset: u64, len: u32) -> io::Result<()> {
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        client
            .queue_send(&self.request, request(offset, len).as_bytes())
            .map_err(io::Error::other)
    }

    fn next(&self, timeout: Duration) -> io::Result<Option<(u64, Vec<u8>)>> {
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        let deadline_ms = timeout.as_millis().clamp(1, u64::MAX as u128) as u64;
        let payload = client
            .queue_receive(&self.data, deadline_ms)
            .map_err(io::Error::other)?;
        match payload {
            Some(bytes) => Ok(parse_frame(&bytes).map(|(offset, data)| (offset, data.to_vec()))),
            None => Ok(None),
        }
    }
}

/// A `.zck` pulled range-by-range from the phone.
pub struct BleSource {
    feed: Box<dyn Feed>,
    len: u64,
    frame_timeout: Duration,
    read_lock: Mutex<()>,
    pending: Mutex<BTreeMap<u64, Vec<u8>>>,
}

impl BleSource {
    pub fn new(feed: Box<dyn Feed>, len: u64) -> BleSource {
        BleSource {
            feed,
            len,
            frame_timeout: Duration::from_secs(10),
            read_lock: Mutex::new(()),
            pending: Mutex::new(BTreeMap::new()),
        }
    }

    /// A tighter frame wait (tests, a slow phone defeated by the budget).
    pub fn with_frame_timeout(mut self, timeout: Duration) -> BleSource {
        self.frame_timeout = timeout;
        self
    }

    /// Copy the bytes a pending frame holds for `[offset, offset+want)`.
    fn take(&self, offset: u64, want: usize) -> Option<Vec<u8>> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let start = {
            let (start, data) = pending.range(..=offset).next_back()?;
            let skip = (offset - *start) as usize;
            if skip >= data.len() {
                return None;
            }
            *start
        };
        let rest = pending.remove(&start)?;
        let skip = (offset - start) as usize;
        let take = want.min(rest.len() - skip);
        let out = rest[skip..skip + take].to_vec();
        let consumed = skip + take;
        if rest.len() > consumed {
            // Re-key the remaining tail at its true offset.
            pending.insert(start + consumed as u64, rest[consumed..].to_vec());
        }
        Some(out)
    }

    fn stash(&self, offset: u64, payload: Vec<u8>) {
        if payload.is_empty() {
            return;
        }
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        // A phone may answer with a range this plan already has; never grow
        // without bound when it does.
        if pending.len() >= MAX_PENDING {
            if let Some(first) = pending.keys().next().copied() {
                pending.remove(&first);
            }
        }
        pending.insert(offset, payload);
    }
}

impl Source for BleSource {
    fn kind(&self) -> SourceKind {
        SourceKind::Ble
    }

    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || offset >= self.len {
            return Ok(0);
        }
        let _guard = self.read_lock.lock().unwrap_or_else(|e| e.into_inner());
        let want = (buf.len() as u64).min(self.len - offset) as usize;
        let target = want.min(MAX_REQUEST as usize);
        let mut filled = 0usize;
        while filled < target {
            let cur = offset + filled as u64;
            let rem = target - filled;
            let Some(data) = self.take(cur, rem) else {
                break;
            };
            buf[filled..filled + data.len()].copy_from_slice(&data);
            filled += data.len();
        }
        if filled == target {
            return Ok(filled);
        }
        // Send ONE range request for the remaining bytes and collect all of its
        // BLE frames before returning. Returning after the first ~900-byte BLE
        // frame caused callers (`read_exact_at`, `read_header`) to re-request
        // the entire remaining tail on every single frame (quadratic storm).
        let req_offset = offset + filled as u64;
        let req_len = (target - filled) as u32;
        self.feed.request(req_offset, req_len)?;
        let mut last_progress = Instant::now();
        while filled < target {
            let cur = offset + filled as u64;
            let rem = target - filled;
            if let Some(data) = self.take(cur, rem) {
                buf[filled..filled + data.len()].copy_from_slice(&data);
                filled += data.len();
                last_progress = Instant::now();
                continue;
            }
            let Some(remaining_timeout) = self.frame_timeout.checked_sub(last_progress.elapsed())
            else {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "BLE range session did not answer the request",
                ));
            };
            if remaining_timeout.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "BLE range session did not answer the request",
                ));
            }
            let Some((frame_offset, payload)) = self.feed.next(remaining_timeout)? else {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "BLE range session did not answer the request",
                ));
            };
            if frame_offset.saturating_add(payload.len() as u64) > self.len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "BLE range frame lies outside the image",
                ));
            }
            self.stash(frame_offset, payload);
        }
        Ok(filled)
    }
}
