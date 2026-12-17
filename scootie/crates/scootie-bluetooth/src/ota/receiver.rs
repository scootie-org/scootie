//! The scooter side of the BLE OTA transfer: a windowed, resumable,
//! integrity-checked receiver for update bundles pushed through the tunnel.
//!
//! [`Receiver::data`] and [`Receiver::control`] are called from the OTA
//! adapter in [`crate::bulk`]; every side effect goes through [`Host`], so the
//! state machine is host-testable against a fake bus and a temp staging dir.
//! Deadlines (idle timeout, install watchdog, ACK pacing) run on the service's
//! virtual clock through [`Receiver::poll`].

use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use super::handoff::{range_end_request, range_open_request, range_req_request};
use super::types::*;
use super::version::{same_version, version_from_bundle_id};
use crate::calendar::civil_from_days;
use crate::staging::{ResumeIdentity, Sidecar, Staging};

/// Chunks the phone may keep in flight (announced in START_ACK, ~15 KiB).
pub const WINDOW_CHUNKS: u16 = 64;
/// Cumulative ACK every N in-order chunks…
pub const ACK_EVERY: u8 = 16;
/// …or at least this often while data flows.
pub const ACK_INTERVAL_MS: u64 = 250;
/// Release the staging session and its inhibitor after this much silence.
pub const IDLE_TIMEOUT_MS: u64 = 10 * 60 * 1000;
/// Rate limit for the REWIND ACK a gap produces.
pub const REWIND_MIN_GAP_MS: u64 = 100;
/// The `power:inhibits` member held for the whole transfer and install.
pub const INHIBITOR_ID: &str = "ble-ota";
/// Safety release when no terminal install state ever arrives.
pub const INHIBITOR_TIMEOUT_MS: u64 = 30 * 60 * 1000;
/// Minimum spacing of INSTALL_PROGRESS notifications: the SoftDevice queue is
/// shallow.
pub const PROGRESS_MIN_GAP_MS: u64 = 100;

/// The `ota:ble` status snapshot handed to [`Host::publish_status`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub state: &'static str,
    pub component: Option<&'static str>,
    pub received_bytes: u64,
    pub total_bytes: u64,
}

impl Status {
    fn new(state: &'static str) -> Status {
        Status {
            state,
            component: None,
            received_bytes: 0,
            total_bytes: 0,
        }
    }
}

/// External effects of the receiver: the status payloads, the power inhibitor,
/// the installed version, and the install handoff.
pub trait Host {
    /// Emit one internal OTA status payload (consumed by the CBOR OTA adapter).
    fn send_status(&mut self, payload: &[u8]);
    fn set_inhibitor(&mut self);
    fn clear_inhibitor(&mut self);
    /// `version:<component>.version_id`, empty when unknown.
    fn installed_version(&mut self, component: Component) -> String;
    /// Whether an install backend exists for this component.
    fn supports_component(&mut self, component: Component) -> bool;
    /// Queue a verified bundle for installation.
    fn install(&mut self, component: Component, path: &Path) -> Result<(), String>;
    /// `ota.error-message:<component>`, the installer's own failure text.
    fn install_error(&mut self, component: Component) -> Option<String>;
    /// Publish the `ota:ble` transfer status.
    fn publish_status(&mut self, status: &Status);
    /// Whether a BULK file-transfer session owns the transfer slot.
    fn file_transfer_busy(&mut self) -> bool {
        false
    }
    /// The release tag update-service targets for `component`
    /// (`ota.update-version:<component>`), when a plan exists. A RANGE_OPEN
    /// naming a different tag is refused with [`RANGE_BAD_PARAMS`]. Map range
    /// sessions are driven by mapstore, not update-service, so the tag is not
    /// checked against a firmware update plan.
    fn expected_update_version(&mut self, _component: Component) -> Option<String> {
        None
    }
    /// Publish (or, with `None`, clear) the range-session capability so
    /// update-service sees whether an open phone session matches board/tag.
    fn publish_range_session(&mut self, _component: Component, _session: Option<&RangeOpen>) {}
    /// `(fetched, reused)` bytes update-service reports for the component's
    /// range session (`fetched:<c>` / `reused:<c>` on `StateKey::Ota`).
    fn range_stats(&mut self, _component: Component) -> (u64, u64) {
        (0, 0)
    }
    /// Wake update-service on `scooter:update:<component>`, modelled on the
    /// `update-from-file:` request.
    fn notify_range(&mut self, _component: Component, _request: &str) {}
    /// Hand one range payload to update-service, tagged with the absolute
    /// image offset it arrived at.
    fn range_data(&mut self, _component: Component, _offset: u64, _data: &[u8]) {}
    /// Clear every component's published range capability. Used when the
    /// receiver holds no session of its own: a restart must not inherit the
    /// previous process's advertised byte source.
    fn clear_range_capability(&mut self) {}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Idle,
    Receiving,
    Installing,
}

/// A typed control request from the CBOR OTA adapter. The receiver never sees
/// wire framing; the adapter in [`crate::bulk`] builds these values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Control {
    Start(Start),
    Complete,
    Abort,
    RangeOpen(RangeOpen),
    RangeReq(RangeReq),
    RangeEnd,
}

struct Session {
    start: Start,
    expected: u32,
    chunks_since_ack: u32,
    last_ack_ms: u64,
    last_rewind_ms: Option<u64>,
}

impl Session {
    fn component(&self) -> Component {
        self.start.component
    }

    fn bundle_id(&self) -> &str {
        &self.start.bundle_id
    }
}

/// One forwarded `RANGE_REQ` and how much of it has arrived. Requests are
/// never coalesced, so each keeps its own cursor; the phone may interleave
/// frames across the requests it has in flight.
struct RangeFeed {
    offset: u64,
    len: u32,
    delivered: u32,
}

pub struct Receiver {
    staging: Staging,
    state: State,
    sess: Option<Session>,
    /// The phone's open range session (RANGE_OPEN .. RANGE_END).
    range: Option<RangeOpen>,
    /// Component of the range session most recently retired by install
    /// completion, so a trailing `ota.range_end` from the phone can still
    /// report its `(fetched, reused)` accounting.
    last_range_component: Option<Component>,
    /// Ranges forwarded to update-service, in request order (≤ the window).
    range_feeds: Vec<RangeFeed>,
    range_last_rewind_ms: Option<u64>,
    range_chunks_since_ack: u32,
    range_last_ack_ms: u64,
    install_comp: Option<Component>,
    install_bundle_id: String,
    /// True once update-service has been observed in an active phase
    /// (`downloading`, `preparing`, `installing`, or `install-progress`) for
    /// the current install. Prevents a pre-install `status:<c> = "idle"` from
    /// being misread as "update-service cleared to idle" before it even
    /// dequeues `update-from-file:`.
    install_observed_active: bool,
    last_phase: u8,
    last_percent: u8,
    /// Install finished, still observing the component's status until it
    /// clears to idle (a DBC bundle applies on its next power-on).
    waiting_outcome: bool,
    idle_deadline_ms: Option<u64>,
    inhibitor_deadline_ms: Option<u64>,
    last_sent_ms: Option<u64>,
}

impl Receiver {
    pub fn new(staging_dir: impl Into<std::path::PathBuf>) -> Receiver {
        Receiver {
            staging: Staging::new(staging_dir),
            state: State::Idle,
            sess: None,
            range: None,
            last_range_component: None,
            range_feeds: Vec::new(),
            range_last_rewind_ms: None,
            range_chunks_since_ack: 0,
            range_last_ack_ms: 0,
            install_comp: None,
            install_bundle_id: String::new(),
            install_observed_active: false,
            last_phase: PHASE_IDLE,
            last_percent: 0,
            waiting_outcome: false,
            idle_deadline_ms: None,
            inhibitor_deadline_ms: None,
            last_sent_ms: None,
        }
    }

    pub fn state(&self) -> State {
        self.state
    }

    /// Another bulk transfer must not start while a session is live. An open
    /// range session owns the OTA channel too.
    pub fn busy(&self) -> bool {
        self.state != State::Idle || self.range.is_some()
    }

    pub fn last_phase(&self) -> u8 {
        self.last_phase
    }

    pub fn waiting_outcome(&self) -> bool {
        self.waiting_outcome
    }

    /// The phone's open range session, if any.
    pub fn range_session(&self) -> Option<&RangeOpen> {
        self.range.as_ref()
    }

    /// Free slots left under [`MAX_RANGES_IN_FLIGHT`] for the open range
    /// session (`0` when no range session is open).
    pub fn range_slots_available(&self) -> usize {
        if self.range.is_none() {
            return 0;
        }
        usize::from(MAX_RANGES_IN_FLIGHT).saturating_sub(self.range_feeds.len())
    }

    /// Validate and register one range request originating from
    /// `scootie-update` (`scooter:ota:<component>:req`). Returns `true` if
    /// accepted and registered in `range_feeds`.
    pub fn enqueue_range_req(&mut self, request: RangeReq) -> bool {
        self.register_range_req(request).is_some()
    }

    /// Drop the live session and release `ble-ota` (shutdown, dead link or a
    /// re-initialised link). The staging files stay, so the transfer resumes.
    pub fn disconnect(&mut self, host: &mut dyn Host) {
        // A dead link also ends the phone's range session: update-service must
        // fall back instead of waiting for a source that is gone.
        self.clear_range(host);
        self.last_range_component = None;
        if self.state == State::Idle
            && !self.waiting_outcome
            && self.inhibitor_deadline_ms.is_none()
        {
            return;
        }
        self.release(host);
    }

    // ------------------------------------------------------------ data path

    /// One data chunk at its absolute offset. Bulk chunks belong to a START
    /// session; when only a range session is open, the same offsets carry the
    /// phone's answer to a forwarded `RANGE_REQ`.
    pub fn data(&mut self, offset: u32, chunk: &[u8], now_ms: u64, host: &mut dyn Host) {
        if self.state == State::Receiving && self.sess.is_some() {
            self.handle_bulk_data(offset, chunk, now_ms, host);
        } else if let Some(component) = self.range.as_ref().map(|session| session.component) {
            self.handle_range_data(component, u64::from(offset), chunk, now_ms, host);
        }
    }

    /// One range DATA frame answering a forwarded range request, at its 64-bit
    /// absolute offset in the opened `.img.zck`.
    pub fn range_data(&mut self, offset: u64, chunk: &[u8], now_ms: u64, host: &mut dyn Host) {
        if let Some(component) = self.range.as_ref().map(|session| session.component) {
            self.handle_range_data(component, offset, chunk, now_ms, host);
        }
    }

    fn handle_bulk_data(&mut self, offset: u32, chunk: &[u8], now_ms: u64, host: &mut dyn Host) {
        let Some(sess) = self.sess.as_mut() else {
            return;
        };
        if offset != sess.expected {
            // Gap or duplicate: go back to where the file actually ends.
            let cooled = sess
                .last_rewind_ms
                .is_none_or(|last| now_ms.saturating_sub(last) >= REWIND_MIN_GAP_MS);
            if cooled {
                sess.last_rewind_ms = Some(now_ms);
                log::debug!(
                    "OTA: offset gap (got {offset}, expected {}), requesting rewind",
                    sess.expected
                );
                host.send_status(&status_ack(ACK_FLAG_REWIND, sess.expected));
            }
            return;
        }

        let expected = sess.expected;
        let remaining = sess.start.total_size.saturating_sub(expected);
        if chunk.len() as u32 > remaining {
            log::warn!(
                "OTA: chunk overruns declared total (len={}, remaining={remaining})",
                chunk.len()
            );
            host.send_status(&status_error(ERR_INTERNAL, "chunk overruns total"));
            return;
        }

        let written = self.staging.append(
            sess.component().name(),
            sess.bundle_id(),
            u64::from(expected),
            chunk,
        );
        if let Err(e) = written {
            log::error!("OTA: staging write failed: {e}");
            host.send_status(&status_error(ERR_WRITE_FAILED, "staging write failed"));
            self.abort_session(true, host);
            return;
        }

        self.touch_idle(now_ms);
        let Some(sess) = self.sess.as_mut() else {
            return;
        };
        sess.expected += chunk.len() as u32;
        sess.chunks_since_ack += 1;

        let final_chunk = sess.expected == sess.start.total_size;
        if final_chunk
            || sess.chunks_since_ack >= u32::from(ACK_EVERY)
            || now_ms.saturating_sub(sess.last_ack_ms) >= ACK_INTERVAL_MS
        {
            sess.chunks_since_ack = 0;
            sess.last_ack_ms = now_ms;
            let expected = sess.expected;
            host.send_status(&status_ack(0, expected));
            self.publish_status("receiving", host);
        }
    }

    /// One DATA frame answering a forwarded range: hand the bytes to
    /// update-service at their absolute image offset and acknowledge them, so
    /// the phone's window and rewind work exactly as they do for bulk chunks.
    fn handle_range_data(
        &mut self,
        component: Component,
        offset: u64,
        chunk: &[u8],
        now_ms: u64,
        host: &mut dyn Host,
    ) {
        // A frame continues exactly one outstanding request when it starts at
        // that request's cursor; requests in flight may interleave.
        let Some(index) = self
            .range_feeds
            .iter()
            .position(|feed| feed.offset + u64::from(feed.delivered) == offset)
        else {
            self.range_rewind(now_ms, host);
            return;
        };

        let (take, done, acked) = {
            let feed = &mut self.range_feeds[index];
            let remaining = usize::try_from(u64::from(feed.len - feed.delivered)).unwrap_or(0);
            let take = chunk.len().min(remaining);
            if take < chunk.len() {
                log::warn!(
                    "OTA: range frame overruns its {}-byte request; {} bytes dropped",
                    feed.len,
                    chunk.len() - take
                );
            }
            feed.delivered += take as u32;
            (take, feed.delivered == feed.len, offset + take as u64)
        };
        if done {
            self.range_feeds.remove(index);
        }

        host.range_data(component, offset, &chunk[..take]);

        self.range_chunks_since_ack += 1;
        if done
            || self.range_chunks_since_ack >= u32::from(ACK_EVERY)
            || now_ms.saturating_sub(self.range_last_ack_ms) >= ACK_INTERVAL_MS
        {
            self.range_chunks_since_ack = 0;
            self.range_last_ack_ms = now_ms;
            // `OP_ACK`'s offset field is u32 on the frozen wire; the 256 MiB
            // slot image (and every request inside it) stays well below that.
            host.send_status(&status_ack(0, acked as u32));
        }
    }

    /// Ask the phone to resume the first incomplete range at its cursor.
    fn range_rewind(&mut self, now_ms: u64, host: &mut dyn Host) {
        let Some(feed) = self.range_feeds.first() else {
            log::warn!("OTA: range DATA frame belongs to no outstanding request");
            return;
        };
        let expected = feed.offset + u64::from(feed.delivered);
        let cooled = self
            .range_last_rewind_ms
            .is_none_or(|last| now_ms.saturating_sub(last) >= REWIND_MIN_GAP_MS);
        if cooled {
            self.range_last_rewind_ms = Some(now_ms);
            log::debug!("OTA: range gap, requesting rewind to {expected}");
            host.send_status(&status_ack(ACK_FLAG_REWIND, expected as u32));
        }
    }

    // -------------------------------------------------------- control path

    /// One typed control request: START / COMPLETE / ABORT / RANGE_*. The CBOR
    /// adapter in [`crate::bulk`] builds these values; no wire framing is
    /// parsed here.
    pub fn control(&mut self, control: Control, now_ms: u64, host: &mut dyn Host) {
        match control {
            Control::Start(start) => self.handle_start(start, now_ms, host),
            Control::Complete => self.handle_complete(now_ms, host),
            Control::Abort => self.handle_abort(host),
            Control::RangeOpen(open) => self.handle_range_open(open, host),
            Control::RangeReq(request) => self.handle_range_req(request, host),
            Control::RangeEnd => self.handle_range_end(host),
        }
    }

    fn handle_start(&mut self, start: Start, now_ms: u64, host: &mut dyn Host) {
        let bad = |host: &mut dyn Host| {
            host.send_status(&status_start_ack(
                START_BAD_PARAMS,
                0,
                WINDOW_CHUNKS,
                ACK_EVERY,
                MAX_CHUNK_SIZE,
            ))
        };

        // A BULK file-transfer session holds the transfer slot; answer busy
        // before accepting a new OTA transfer.
        if host.file_transfer_busy() {
            host.send_status(&status_start_ack(START_BUSY, 0, 0, 0, MAX_CHUNK_SIZE));
            return;
        }

        // A phone range session may stay open while its matching `.swu` is
        // transferred so `update-service` can pull missing delta chunks right
        // after `handle_complete`; reject only a different component or an
        // active range stream already in flight.
        if let Some(range) = &self.range {
            if range.component != start.component || !self.range_feeds.is_empty() {
                host.send_status(&status_start_ack(START_BUSY, 0, 0, 0, MAX_CHUNK_SIZE));
                return;
            }
        }

        if self.state == State::Installing {
            host.send_status(&status_start_ack(
                START_INSTALLING,
                0,
                WINDOW_CHUNKS,
                ACK_EVERY,
                MAX_CHUNK_SIZE,
            ));
            return;
        }

        if start.version != 1
            || start.chunk_size == 0
            || start.chunk_size > MAX_CHUNK_SIZE
            || start.total_size == 0
            || !host.supports_component(start.component)
        {
            log::warn!(
                "OTA: unsupported START (ver={} comp={} chunk={} total={})",
                start.version,
                start.component.name(),
                start.chunk_size,
                start.total_size
            );
            return bad(host);
        }

        // Refuse a bundle for the version the board already runs: one round
        // trip instead of a whole transfer the installer would refuse anyway.
        // A full SWU keeps its `.swu` suffix in the bundle id.
        let target = version_from_bundle_id(
            start
                .bundle_id
                .strip_suffix(".swu")
                .unwrap_or(&start.bundle_id),
        );
        if !target.is_empty() && same_version(&target, &host.installed_version(start.component)) {
            log::warn!(
                "OTA: {target} is already installed on {}, refusing START",
                start.component.name()
            );
            host.send_status(&status_start_ack(
                START_ALREADY_INSTALLED,
                0,
                WINDOW_CHUNKS,
                ACK_EVERY,
                MAX_CHUNK_SIZE,
            ));
            return;
        }

        // A START while receiving replaces the session: a reconnect resumes
        // the same bundle, a different one restarts.
        if let Some(sess) = self.sess.take() {
            log::info!(
                "OTA: new START while receiving {}; closing old session",
                sess.bundle_id()
            );
        }
        // An accepted START ends observation of a previous install's outcome.
        self.waiting_outcome = false;
        self.last_phase = PHASE_IDLE;
        self.last_percent = 0;

        let identity = ResumeIdentity {
            sha256: &hex(&start.sha256),
            total_size: start.total_size,
            chunk_size: start.chunk_size,
        };
        let resume =
            self.staging
                .resume_offset(start.component.name(), &start.bundle_id, &identity);
        let resume = u32::try_from(resume).unwrap_or(0);

        if resume == 0 {
            let need = u64::from(start.total_size);
            if !self.space_for(need) {
                self.staging.cleanup_stale();
                if !self.space_for(need) {
                    log::warn!(
                        "OTA: not enough staging space for {} bytes",
                        start.total_size
                    );
                    host.send_status(&status_start_ack(
                        START_NO_SPACE,
                        0,
                        WINDOW_CHUNKS,
                        ACK_EVERY,
                        MAX_CHUNK_SIZE,
                    ));
                    return;
                }
            }
            let sidecar = Sidecar {
                bundle_id: start.bundle_id.clone(),
                component: start.component.name().to_owned(),
                total_size: start.total_size,
                sha256: hex(&start.sha256),
                chunk_size: start.chunk_size,
                created_at: rfc3339_now(),
            };
            if let Err(e) = self.staging.write_sidecar(start.component.name(), &sidecar) {
                log::error!("OTA: sidecar write failed: {e}");
                return bad(host);
            }
        }

        // Drop any torn tail: only whole chunks resume after a hard reboot.
        let part = self
            .staging
            .part_path(start.component.name(), &start.bundle_id);
        let truncate = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&part)
            .and_then(|f| f.set_len(u64::from(resume)));
        if let Err(e) = truncate {
            log::error!("OTA: preparing staging file failed: {e}");
            return bad(host);
        }

        let status = if resume > 0 { START_RESUME } else { START_NEW };
        self.sess = Some(Session {
            start: start.clone(),
            expected: resume,
            chunks_since_ack: 0,
            last_ack_ms: now_ms,
            last_rewind_ms: None,
        });
        self.state = State::Receiving;
        host.set_inhibitor();
        self.touch_idle(now_ms);
        self.publish_status("receiving", host);

        log::info!(
            "OTA: transfer of {} ({}, {} bytes) starting at offset {resume}",
            start.bundle_id,
            start.component.name(),
            start.total_size
        );
        host.send_status(&status_start_ack(
            status,
            resume,
            WINDOW_CHUNKS,
            ACK_EVERY,
            MAX_CHUNK_SIZE,
        ));
    }

    fn handle_complete(&mut self, now_ms: u64, host: &mut dyn Host) {
        let Some(sess) = self.sess.as_ref() else {
            host.send_status(&status_error(ERR_NO_SESSION, "no active transfer"));
            return;
        };
        if self.state != State::Receiving {
            host.send_status(&status_error(ERR_NO_SESSION, "no active transfer"));
            return;
        }

        if sess.expected != sess.start.total_size {
            log::warn!(
                "OTA: COMPLETE at {} of {} bytes",
                sess.expected,
                sess.start.total_size
            );
            host.send_status(&status_complete_ack(COMPLETE_SIZE_MISMATCH));
            return;
        }

        let start = sess.start.clone();
        self.last_phase = PHASE_VERIFYING;
        host.send_status(&status_progress(PHASE_VERIFYING, 0, "verifying sha256"));

        let part = self
            .staging
            .part_path(start.component.name(), &start.bundle_id);
        match hash_file(&part) {
            Ok(sum) if sum == hex(&start.sha256) => {}
            Ok(_) => {
                log::warn!("OTA: SHA-256 mismatch");
                host.send_status(&status_complete_ack(COMPLETE_SHA_MISMATCH));
                self.abort_session(true, host);
                return;
            }
            Err(e) => {
                log::error!("OTA: hashing staged bundle failed: {e}");
                host.send_status(&status_complete_ack(COMPLETE_SHA_MISMATCH));
                self.abort_session(true, host);
                return;
            }
        }

        self.sess = None;
        let final_path = match self
            .staging
            .complete(start.component.name(), &start.bundle_id)
        {
            Ok(path) => path,
            Err(e) => {
                log::error!("OTA: renaming staged bundle failed: {e}");
                host.send_status(&status_complete_ack(COMPLETE_QUEUE_FAILED));
                self.release(host);
                return;
            }
        };

        if let Err(e) = host.install(start.component, &final_path) {
            log::error!("OTA: queueing install failed: {e}");
            host.send_status(&status_complete_ack(COMPLETE_QUEUE_FAILED));
            self.release(host);
            return;
        }

        log::info!("OTA: {} verified and queued for install", start.bundle_id);
        // Keep any open phone range session alive across the `.swu` handoff:
        // `update-service` needs that session immediately to fetch delta chunks.
        // It is cleared on `ota.range_end`, install completion, abort, or disconnect.
        self.state = State::Installing;
        self.install_comp = Some(start.component);
        self.install_bundle_id = start.bundle_id;
        self.install_observed_active = false;
        self.last_phase = PHASE_INSTALLING;
        self.last_percent = 0;
        self.publish_status("installing", host);
        self.inhibitor_deadline_ms = Some(now_ms.saturating_add(INHIBITOR_TIMEOUT_MS));
        host.send_status(&status_complete_ack(COMPLETE_OK));
    }

    fn handle_abort(&mut self, host: &mut dyn Host) {
        if self.state == State::Receiving {
            log::info!("OTA: transfer aborted by phone");
            // Keep the partial file and its sidecar: the user may resume.
            self.abort_session(false, host);
        }
        // Abort is terminal for whatever session the phone holds.
        self.clear_range(host);
        host.send_status(&status_abort_ack());
    }

    // ----------------------------------------------------------- range path

    fn handle_range_open(&mut self, open: RangeOpen, host: &mut dyn Host) {
        let ack = |status: u8| {
            status_range_open_ack(RangeOpenAck {
                status,
                max_in_flight: MAX_RANGES_IN_FLIGHT,
            })
        };
        if open.tag.is_empty() || open.tag.len() > MAX_TAG_LEN {
            log::warn!("OTA: bad RANGE_OPEN tag {:?}", open.tag);
            host.send_status(&ack(RANGE_BAD_PARAMS));
            return;
        }

        // An active install owns the board: no byte source can be swapped under it.
        if self.state == State::Installing {
            host.send_status(&ack(RANGE_INSTALLING));
            return;
        }
        // One bulk session at a time, sharing the slot with START/file
        // transfer (the nRF tunnel has one queue).
        if self.state == State::Receiving || host.file_transfer_busy() {
            host.send_status(&ack(RANGE_BUSY));
            return;
        }

        // A second open must name the same board, tag and image; anything else
        // is a phone claiming another board/tag.
        if let Some(current) = &self.range {
            if *current != open {
                log::warn!(
                    "OTA: RANGE_OPEN does not match the open session ({} {} vs {} {})",
                    current.component.name(),
                    current.tag,
                    open.component.name(),
                    open.tag
                );
                host.send_status(&ack(RANGE_BAD_PARAMS));
                return;
            }
            host.send_status(&ack(RANGE_OK));
            return;
        }

        // Refuse a release the update service is not preparing for. Map
        // sessions have no firmware update plan; mapstore consumes the tag.
        if open.component != Component::Map {
            if let Some(expected) = host.expected_update_version(open.component) {
                if expected != open.tag {
                    log::warn!(
                        "OTA: RANGE_OPEN tag {} does not match the target {expected}",
                        open.tag
                    );
                    host.send_status(&ack(RANGE_BAD_PARAMS));
                    return;
                }
            }
        }
        // Refuse the version the board already runs, like START does. Map tags
        // are arbitrary release labels, so compare them verbatim.
        let installed = host.installed_version(open.component);
        let already_installed = if open.component == Component::Map {
            !installed.is_empty() && installed == open.tag
        } else {
            same_version(&open.tag, &installed)
        };
        if already_installed {
            log::info!(
                "OTA: {} is already installed on {}, refusing the range session",
                open.tag,
                open.component.name()
            );
            host.send_status(&ack(RANGE_ALREADY_INSTALLED));
            return;
        }

        // The session is a byte source update-service writes into its range
        // cache: reserve the declared image's worst case before accepting it.
        if !self.space_for(open.image_size) {
            log::warn!(
                "OTA: no staging space for the {}-byte range image",
                open.image_size
            );
            host.send_status(&ack(RANGE_NO_SPACE));
            return;
        }

        // An accepted RANGE_OPEN ends observation of a previous install's outcome
        // (for example, a DBC bundle waiting in pending-reboot before MDB updates).
        self.waiting_outcome = false;
        self.last_phase = PHASE_IDLE;
        self.last_percent = 0;

        host.publish_range_session(open.component, Some(&open));
        host.notify_range(open.component, &range_open_request(&open.tag));
        log::info!(
            "OTA: range session for {} {} ({} bytes)",
            open.component.name(),
            open.tag,
            open.image_size
        );
        self.range_feeds.clear();
        self.range_chunks_since_ack = 0;
        self.range_last_rewind_ms = None;
        self.last_range_component = None;
        self.range = Some(open);
        host.send_status(&ack(RANGE_OK));
    }

    fn register_range_req(&mut self, request: RangeReq) -> Option<Component> {
        let Some(session) = self.range.as_ref() else {
            log::warn!("OTA: RANGE_REQ without an open session");
            return None;
        };
        if request.len == 0 || request.len > MAX_RANGE_LEN {
            log::warn!("OTA: bad RANGE_REQ length {}", request.len);
            return None;
        }
        // Ranges are addressed in the image the phone opened; a request that
        // ends past it is malformed, not a short read.
        let end = request.offset.checked_add(u64::from(request.len));
        if end.is_none_or(|end| end > session.image_size) {
            log::warn!(
                "OTA: RANGE_REQ {}..+{} is outside the {}-byte image",
                request.offset,
                request.len,
                session.image_size
            );
            return None;
        }
        let component = session.component;
        if self.range_feeds.len() >= usize::from(MAX_RANGES_IN_FLIGHT) {
            // Defined refusal: the request is not forwarded and the session
            // stays open. RANGE_OPEN_ACK announced the same cap, so a compliant
            // phone retries once a delivered range frees its slot; the frozen
            // wire has no request-level status frame.
            log::warn!(
                "OTA: refusing RANGE_REQ {}..+{}: {} ranges already in flight",
                request.offset,
                request.len,
                self.range_feeds.len()
            );
            return None;
        }
        self.range_feeds.push(RangeFeed {
            offset: request.offset,
            len: request.len,
            delivered: 0,
        });
        Some(component)
    }

    fn handle_range_req(&mut self, request: RangeReq, host: &mut dyn Host) {
        if let Some(component) = self.register_range_req(request) {
            host.notify_range(component, &range_req_request(&request));
        }
    }

    fn handle_range_end(&mut self, host: &mut dyn Host) {
        let Some((component, tag)) = self
            .range
            .as_ref()
            .map(|session| (session.component, session.tag.clone()))
        else {
            let (fetched, reused) = self
                .last_range_component
                .take()
                .map(|c| host.range_stats(c))
                .unwrap_or((0, 0));
            // No local session, but the broker may still hold a previous
            // instance's fields: RANGE_END always retires them.
            self.clear_range(host);
            host.send_status(&status_range_end_ack(RangeEndAck { fetched, reused }));
            return;
        };
        self.last_range_component = None;
        let (fetched, reused) = host.range_stats(component);
        self.clear_range(host);
        log::info!(
            "OTA: range session for {} {tag} closed (fetched {fetched}, reused {reused})",
            component.name()
        );
        host.send_status(&status_range_end_ack(RangeEndAck { fetched, reused }));
    }

    /// Drop the phone's range session and its feed, and clear the published
    /// capability so the byte-source precedence never advertises a stale source. Called on
    /// RANGE_END, a link drop, an abort and every terminal transition.
    ///
    /// Idempotent: with no session of its own the receiver still clears every
    /// component's retained fields, because the broker outlives this process
    /// and a restart must not inherit the previous instance's open session.
    fn clear_range(&mut self, host: &mut dyn Host) {
        self.range_feeds.clear();
        self.range_chunks_since_ack = 0;
        self.range_last_rewind_ms = None;
        let Some(session) = self.range.take() else {
            host.clear_range_capability();
            return;
        };
        host.publish_range_session(session.component, None);
        host.notify_range(session.component, &range_end_request());
        log::info!(
            "OTA: range session for {} ({}) cleared",
            session.component.name(),
            session.tag
        );
    }

    // ------------------------------------------------------------- lifetime

    /// Fire the idle and install-watchdog deadlines. Called from the service's
    /// clock advance.
    pub fn poll(&mut self, now_ms: u64, host: &mut dyn Host) {
        if self.state == State::Receiving {
            if let Some(deadline) = self.idle_deadline_ms {
                if now_ms >= deadline {
                    log::info!("OTA: transfer idle; releasing resources (staging kept)");
                    self.abort_session(false, host);
                }
            }
        }
        if self.state == State::Installing {
            if let Some(deadline) = self.inhibitor_deadline_ms {
                if now_ms >= deadline {
                    log::warn!("OTA: no install feedback; releasing inhibitor");
                    self.finish_install(host);
                }
            }
        }
    }

    fn touch_idle(&mut self, now_ms: u64) {
        self.idle_deadline_ms = Some(now_ms.saturating_add(IDLE_TIMEOUT_MS));
    }

    fn space_for(&self, need: u64) -> bool {
        self.staging.has_space(need)
    }

    /// Tear down a receiving session; `discard` removes the staging.
    fn abort_session(&mut self, discard: bool, host: &mut dyn Host) {
        if let Some(sess) = self.sess.take() {
            if discard {
                self.staging
                    .discard(sess.component().name(), sess.bundle_id());
            }
        }
        self.release(host);
    }

    /// Return to idle: drop the session, the range source, the inhibitor and
    /// the idle timer.
    fn release(&mut self, host: &mut dyn Host) {
        self.sess = None;
        self.clear_range(host);
        self.last_range_component = None;
        self.state = State::Idle;
        self.install_observed_active = false;
        self.last_phase = PHASE_IDLE;
        self.last_percent = 0;
        self.idle_deadline_ms = None;
        host.clear_inhibitor();
        self.publish_status("idle", host);
        // Emit an idle progress payload so observers clear any previous phase.
        host.send_status(&status_progress(PHASE_IDLE, 0, ""));
    }

    // -------------------------------------------------------- install relay

    /// One changed field of the `ota` status hash, relayed to the phone.
    pub fn on_install_field(
        &mut self,
        now_ms: u64,
        component: &str,
        field: &str,
        value: &str,
        host: &mut dyn Host,
    ) {
        if self.state != State::Installing && !self.waiting_outcome {
            return;
        }
        let comp = self.install_comp;
        let Some(comp) = comp else {
            return;
        };
        if comp.name() != component {
            return;
        }
        let name = comp.name();

        if field == format!("install-progress:{name}") {
            if self.waiting_outcome {
                return;
            }
            if let Ok(pct) = value.parse::<i64>() {
                if (0..=100).contains(&pct) {
                    self.install_observed_active = true;
                    self.last_phase = PHASE_INSTALLING;
                    self.last_percent = pct as u8;
                    self.send_progress_paced(now_ms, "", host);
                }
            }
            return;
        }
        if field != format!("status:{name}") {
            return;
        }

        match value {
            "downloading" | "preparing" | "installing" => {
                if self.waiting_outcome {
                    return;
                }
                self.install_observed_active = true;
                self.last_phase = if value == "preparing" {
                    PHASE_VERIFYING
                } else {
                    PHASE_INSTALLING
                };
                self.send_progress_paced(now_ms, value, host);
            }
            "pending-reboot" => {
                self.last_phase = PHASE_PENDING_REBOOT;
                self.last_percent = 100;
                let msg = if comp == Component::Dbc {
                    "applies on next power-on"
                } else {
                    "reboots 10 s after lock"
                };
                host.send_status(&status_progress(self.last_phase, self.last_percent, msg));
                // update-service owns reboot coordination from here.
                self.finish_install(host);
            }
            "complete" | "installed" | "success" => {
                self.last_phase = PHASE_SUCCESS;
                self.last_percent = 100;
                host.send_status(&status_progress(PHASE_SUCCESS, 100, ""));
                self.finish_install(host);
            }
            "idle" => {
                if !self.waiting_outcome {
                    // update-service cleared to idle without a terminal
                    // outcome; staying in `Installing` would block every new
                    // START and latch a stale phase. Only act on `idle` after
                    // update-service was actually seen entering the install;
                    // otherwise a pre-install `idle` before update-service
                    // dequeues `update-from-file:` would discard the staged
                    // `.swu` right out from under it.
                    if self.state == State::Installing && self.install_observed_active {
                        self.finish_install(host);
                    }
                    return;
                }
                // The target applied the bundle and cleared its status.
                self.last_phase = PHASE_IDLE;
                self.last_percent = 0;
                self.waiting_outcome = false;
                host.send_status(&status_progress(PHASE_IDLE, 0, ""));
            }
            "error" => {
                self.last_phase = PHASE_FAILURE;
                let msg = host.install_error(comp).unwrap_or_default();
                host.send_status(&status_progress(PHASE_FAILURE, 0, &msg));
                self.finish_install(host);
            }
            _ => {}
        }
    }

    /// End the install phase. The terminal phase is kept only for a successful
    /// install, so a reconnecting phone still gets its outcome.
    fn finish_install(&mut self, host: &mut dyn Host) {
        let phase = self.last_phase;
        let installed = phase == PHASE_PENDING_REBOOT || phase == PHASE_SUCCESS;
        // A terminal install transition leaves no byte source behind; remember
        // its component so a trailing `ota.range_end` still reports stats.
        if let Some(component) = self.range.as_ref().map(|session| session.component) {
            self.last_range_component = Some(component);
        }
        self.clear_range(host);
        let (Some(comp), bundle_id) = (self.install_comp, self.install_bundle_id.clone()) else {
            self.release(host);
            return;
        };

        // A successfully installed MDB full image stays: it is update-service's
        // delta base. Failures and DBC bundles are consumed/discarded. (The
        // removed Mender/delta artifact types no longer reach this path.)
        if installed && comp == Component::Mdb {
            self.staging.forget(comp.name(), &bundle_id);
        } else {
            self.staging.discard(comp.name(), &bundle_id);
        }
        self.install_bundle_id.clear();
        self.install_observed_active = false;
        self.inhibitor_deadline_ms = None;

        self.state = State::Idle;
        self.sess = None;
        host.clear_inhibitor();
        self.publish_status("idle", host);

        if installed {
            // A DBC bundle applies on its next power-on, which is not a reboot
            // of this service: keep the phase until the target clears it.
            self.waiting_outcome = true;
        } else {
            // Do not latch a failure on the characteristic.
            self.last_phase = PHASE_IDLE;
            self.last_percent = 0;
            self.waiting_outcome = false;
            host.send_status(&status_progress(PHASE_IDLE, 0, ""));
        }
    }

    fn send_progress_paced(&mut self, now_ms: u64, msg: &str, host: &mut dyn Host) {
        if let Some(last) = self.last_sent_ms {
            if now_ms.saturating_sub(last) < PROGRESS_MIN_GAP_MS {
                return;
            }
        }
        self.last_sent_ms = Some(now_ms);
        let (phase, percent) = (self.last_phase, self.last_percent);
        host.send_status(&status_progress(phase, percent, msg));
    }

    fn publish_status(&mut self, state: &'static str, host: &mut dyn Host) {
        let mut status = Status::new(state);
        if let Some(sess) = self.sess.as_ref() {
            status.component = Some(sess.component().name());
            status.received_bytes = u64::from(sess.expected);
            status.total_bytes = u64::from(sess.start.total_size);
        }
        host.publish_status(&status);
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// SHA-256 of a staged file, read from the beginning.
fn hash_file(path: &Path) -> std::io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex(&hasher.finalize()))
}

/// `created_at` in the sidecar's RFC3339 UTC form.
fn rfc3339_now() -> String {
    let secs = unix_now() as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

// ------------------------------------------------------------ status output
//
// The receiver reports through [`Host::send_status`]; these private builders
// are the only encoders left, and they describe status values only. The raw
// request framing (`encode_data`/`decode_data` and the `0xB0..0xB2` frame ids)
// is gone: requests arrive as typed [`Control`] values.

/// `[op][status][resume_offset:u32][window_chunks:u16][ack_every][max_chunk:u16]`.
fn status_start_ack(
    status: u8,
    resume_offset: u32,
    window_chunks: u16,
    ack_every: u8,
    max_chunk: u16,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(11);
    out.push(OP_START_ACK);
    out.push(status);
    out.extend_from_slice(&resume_offset.to_le_bytes());
    out.extend_from_slice(&window_chunks.to_le_bytes());
    out.push(ack_every);
    out.extend_from_slice(&max_chunk.to_le_bytes());
    out
}

/// `[op][flags][acked_offset:u32]`.
fn status_ack(flags: u8, offset: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(6);
    out.extend_from_slice(&[OP_ACK, flags]);
    out.extend_from_slice(&offset.to_le_bytes());
    out
}

/// `[op][status]`.
fn status_complete_ack(status: u8) -> Vec<u8> {
    vec![OP_COMPLETE_ACK, status]
}

/// `[op][phase][percent][msg_len][msg]`, message cut to 60 bytes.
fn status_progress(phase: u8, percent: u8, msg: &str) -> Vec<u8> {
    let bytes = msg.as_bytes();
    let msg = &bytes[..bytes.len().min(60)];
    let mut out = Vec::with_capacity(4 + msg.len());
    out.extend_from_slice(&[OP_INSTALL_PROGRESS, phase, percent, msg.len() as u8]);
    out.extend_from_slice(msg);
    out
}

/// `[op][code][msg_len][msg]`.
fn status_error(code: u8, msg: &str) -> Vec<u8> {
    let bytes = msg.as_bytes();
    let msg = &bytes[..bytes.len().min(60)];
    let mut out = Vec::with_capacity(3 + msg.len());
    out.extend_from_slice(&[OP_ERROR, code, msg.len() as u8]);
    out.extend_from_slice(msg);
    out
}

/// `[op]`.
fn status_abort_ack() -> Vec<u8> {
    vec![OP_ABORT_ACK]
}

/// `[op][status][max_in_flight]`.
fn status_range_open_ack(ack: RangeOpenAck) -> Vec<u8> {
    vec![OP_RANGE_OPEN_ACK, ack.status, ack.max_in_flight]
}

/// `[op][fetched:u64][reused:u64]`.
fn status_range_end_ack(ack: RangeEndAck) -> Vec<u8> {
    let mut out = Vec::with_capacity(17);
    out.push(OP_RANGE_END_ACK);
    out.extend_from_slice(&ack.fetched.to_le_bytes());
    out.extend_from_slice(&ack.reused.to_le_bytes());
    out
}
