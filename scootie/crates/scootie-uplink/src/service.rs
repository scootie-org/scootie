//! The uplink service: connection ladder, telemetry collector/publisher,
//! offline buffers, and remote-command handler.
//!
//! Runs as one explicit, virtual-clock-driven state machine:
//!
//! * [`Service::pump`] drains the transport and polls the bus non-blockingly;
//! * [`Service::advance_to`] fires the timers: the reconnect ladder, the
//!   keepalive, the debounced telemetry flush, and the periodic snapshot.
//!
//! Event detectors diff the collected state in `pump`: battery
//! charge/present/temperature for both slots, cb-battery, power-manager
//! state/nRF reset, vehicle locks, engine-ECU temperature, OTA, and alarm.
//! External fault/update streams arrive through a bounded reconnecting reader;
//! broker socket waits never block the cloud/poll loop.

use scootie_bus::state_keys_capnp::StateKey;
use std::collections::BTreeMap;

use scootie_bus::broker::Val;

use crate::bus::{self, Bus, Priority};
use crate::device::CloudLink;
use crate::json::{Json, JsonObject};
use crate::protocol::{self, Inbound};

/// Bound a silent authentication peer without adding a user tuning knob.
const AUTH_TIMEOUT_MS: u64 = 10_000;

/// Runtime configuration for the uplink service.
#[derive(Clone, Debug)]
pub struct ServiceConfig {
    pub server_url: String,
    pub identifier: String,
    pub token: String,
    pub client_version: String,
    pub environment: String,
    /// Keepalive interval (default 5 min).
    pub keepalive_ms: u64,
    /// First reconnect delay.
    pub reconnect_initial_ms: u64,
    /// Reconnect cap (default 5 min).
    pub reconnect_max_ms: u64,
    /// Periodic snapshot/buffer-drain period (`telemetry.transmit-period`).
    pub transmit_ms: u64,
    /// Bounded offline telemetry buffer (`telemetry.buffer.max-size`).
    pub buffer_max: usize,
    /// A full snapshot every N flushes bounds server/client drift.
    pub full_resync_every: u32,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        ServiceConfig {
            server_url: String::new(),
            identifier: String::new(),
            token: String::new(),
            client_version: env!("CARGO_PKG_VERSION").to_string(),
            environment: "production".to_string(),
            keepalive_ms: 5 * 60_000,
            reconnect_initial_ms: 1_000,
            reconnect_max_ms: 5 * 60_000,
            transmit_ms: 5 * 60_000,
            buffer_max: 1000,
            full_resync_every: 20,
        }
    }
}

/// What the service says it did, so ordering claims are observable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub events_sent: u32,
}

const CONNECT_DEADLINE_MS: u64 = 15_000;
const FLUSH_DEADLINE_MS: u64 = 10_000;
const MAX_BATCH_SNAPSHOTS: usize = 50;
const MAX_BATCH_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Conn {
    Disconnected,
    Connecting,
    AwaitingAuth,
    Connected,
}

/// One buffered offline snapshot, keeping its collection timestamp for replay.
struct Buffered {
    data: Json,
    ts: String,
}

pub struct Service {
    cfg: ServiceConfig,
    now: u64,
    wall_ms: Option<u64>,
    conn: Conn,
    retry_ms: u64,
    next_attempt_at: u64,
    connect_deadline: Option<u64>,
    auth_deadline: Option<u64>,
    flush_deadline: Option<u64>,

    /// Last observed bus state, for change detection (the monitor's baseline).
    seen_flat: Option<BTreeMap<String, String>>,
    /// Mirror generation last processed by `start()` or `poll()`.
    last_polled_gen: Option<u64>,
    /// Last state the cloud acknowledged, for delta computation.
    sent_flat: Option<BTreeMap<String, String>>,
    last_vehicle_state: String,
    flushes_since_full: u32,
    buffer: Vec<Buffered>,
    /// The armed telemetry flush: the highest-priority pending change and its
    /// deadline. Later changes join it; it is never reset forward except by a
    /// higher-priority change arriving first.
    pending: Option<(Priority, u64)>,
    next_periodic_at: Option<u64>,
    next_keepalive_at: Option<u64>,

    event_baseline: BTreeMap<String, String>,
    event_buffer: Vec<String>,

    #[cfg(test)]
    journal: Vec<String>,
    stats: Stats,
}

macro_rules! note {
    ($self:expr, $($arg:tt)*) => {{
        #[cfg(test)]
        $self.note(format!($($arg)*));
        #[cfg(not(test))]
        let _ = (|| format!($($arg)*), &$self);
    }};
}

impl Service {
    pub fn new(cfg: ServiceConfig) -> Service {
        let retry_ms = cfg.reconnect_initial_ms;
        Service {
            cfg,
            now: 0,
            wall_ms: None,
            conn: Conn::Disconnected,
            retry_ms,
            next_attempt_at: 0,
            connect_deadline: None,
            auth_deadline: None,
            flush_deadline: None,
            seen_flat: None,
            last_polled_gen: None,
            sent_flat: None,
            last_vehicle_state: String::new(),
            flushes_since_full: 0,
            buffer: Vec::new(),
            pending: None,
            next_periodic_at: None,
            next_keepalive_at: None,
            event_baseline: BTreeMap::new(),
            event_buffer: Vec::new(),
            #[cfg(test)]
            journal: Vec::new(),
            stats: Stats::default(),
        }
    }

    // --------------------------------------------------------------- accessors

    pub fn connected(&self) -> bool {
        self.conn == Conn::Connected
    }
    #[cfg(test)]
    pub fn journal(&self) -> &[String] {
        &self.journal
    }
    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// Update the wall-clock Unix epoch timestamp (milliseconds) emitted in
    /// outbound protocol frames without disturbing the monotonic timer clock.
    pub fn set_wall_ms(&mut self, wall_ms: u64) {
        self.wall_ms = Some(wall_ms);
    }

    fn frame_timestamp_ms(&self) -> u64 {
        self.wall_ms.unwrap_or(self.now)
    }

    /// Earliest armed monotonic timer deadline (ms) for `poll(2)` scheduling.
    pub fn next_deadline(&self) -> Option<u64> {
        let mut due: Option<u64> = self.next_periodic_at;
        let mut consider = |t: Option<u64>| {
            if let Some(v) = t {
                due = Some(due.map_or(v, |cur| cur.min(v)));
            }
        };
        match self.conn {
            Conn::Disconnected => consider(Some(self.next_attempt_at)),
            Conn::Connecting => consider(self.connect_deadline),
            Conn::AwaitingAuth => {
                consider(self.auth_deadline);
                consider(self.flush_deadline);
            }
            Conn::Connected => {
                consider(self.next_keepalive_at);
                consider(self.pending.map(|(_, d)| d));
                consider(self.flush_deadline);
            }
        }
        due
    }

    #[cfg(test)]
    fn note(&mut self, what: impl Into<String>) {
        const CAP: usize = 4096;
        if self.journal.len() >= CAP {
            self.journal.drain(..CAP / 2);
        }
        self.journal.push(format!("{}@{}", what.into(), self.now));
    }

    // ------------------------------------------------------------------- start

    /// Cold start. Reads settings through the broker's state-ready barrier
    /// and baselines the event detector so the first poll emits no event.
    pub fn start(&mut self, bus: &mut impl Bus) -> Result<u32, String> {
        let (ready, seeded) = bus.status()?;
        if !ready {
            return Err("broker settings capability not ready".to_string());
        }
        log::info!(
            "cloud bridge starting; endpoint configured={}, credentials configured={}",
            !self.cfg.server_url.is_empty(),
            !self.cfg.token.is_empty()
        );
        self.now = 0;
        self.publish_status(bus, false);
        let _ = bus.take_dirty_states();
        let gen = bus.mirror_generation();
        let st = self.collect(bus);
        self.baseline_events(&st);
        self.seen_flat = Some(flat_quantized(&st));
        self.last_polled_gen = (gen != 0).then_some(gen);
        self.next_attempt_at = 0;
        self.next_periodic_at = Some(self.now + self.cfg.transmit_ms);
        note!(self, "barrier:settings-ready seeded={seeded}");
        Ok(seeded)
    }

    /// Graceful stop (SIGTERM/SIGINT): close the cloud link and mark the
    /// connection down.
    ///
    /// The offline telemetry buffer is **in-memory** (`buffer: Vec<Buffered>`),
    /// so there is nothing durable to persist; anything collected while offline
    /// is discarded on shutdown. Flushing it here would turn a signal into an
    /// unbounded network operation.
    pub fn stop(&mut self, link: &mut dyn CloudLink) {
        link.close();
        self.conn = Conn::Disconnected;
        self.connect_deadline = None;
        self.auth_deadline = None;
        self.flush_deadline = None;
        note!(self, "service:stop (link closed)");
    }

    /// Reflect cloud connectivity on `remote-access.uplink-service` and
    /// `internet.unu-cloud`.
    fn publish_status(&mut self, bus: &mut impl Bus, connected: bool) {
        let status = if connected {
            "connected"
        } else {
            "disconnected"
        };
        let _ = bus.state_push(
            StateKey::RemoteAccess,
            &[(bus::F_UPLINK.to_string(), Val::Text(status.to_string()))],
        );
        let _ = bus.state_push(
            StateKey::Internet,
            &[(bus::F_UNU_CLOUD.to_string(), Val::Text(status.to_string()))],
        );
    }

    // -------------------------------------------------------------------- pump

    /// Drain inbound frames, flush pending outbound writes, and poll bus state
    /// for telemetry changes and events (including offline event buffering).
    pub fn pump(&mut self, bus: &mut impl Bus, link: &mut dyn CloudLink) {
        if self.conn == Conn::Connecting {
            self.poll_connecting(link);
        }
        if matches!(self.conn, Conn::AwaitingAuth | Conn::Connected) && link.wants_flush() {
            if let Err(e) = link.flush() {
                self.on_disconnect(bus, link, &e.to_string());
            } else {
                self.sync_flush_deadline(link);
            }
        }
        if matches!(self.conn, Conn::AwaitingAuth | Conn::Connected) {
            self.drain_inbound(bus, link);
            self.sync_flush_deadline(link);
        }
        self.poll(bus, link);
    }

    fn sync_flush_deadline(&mut self, link: &dyn CloudLink) {
        if link.wants_flush() {
            if self.flush_deadline.is_none() {
                self.flush_deadline = Some(self.now.saturating_add(FLUSH_DEADLINE_MS));
            }
        } else {
            self.flush_deadline = None;
        }
    }

    fn drain_inbound(&mut self, bus: &mut impl Bus, link: &mut dyn CloudLink) {
        loop {
            match link.recv() {
                Ok(Some(frame)) => {
                    self.on_frame(bus, link, &frame);
                    if self.conn == Conn::Disconnected {
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    self.on_disconnect(bus, link, &e.to_string());
                    break;
                }
            }
        }
    }

    fn on_frame(&mut self, bus: &mut impl Bus, link: &mut dyn CloudLink, frame: &str) {
        match protocol::parse_inbound(frame) {
            Err(e) => {
                log::warn!("invalid cloud protocol frame");
                note!(self, "bad-frame:{e}");
            }
            Ok(Inbound::AuthResponse { status, error }) => {
                if self.conn != Conn::AwaitingAuth {
                    return;
                }
                if status == "success" {
                    self.on_connected(bus, link);
                } else {
                    log::warn!(
                        "cloud authentication rejected; retry in {} ms",
                        self.retry_ms
                    );
                    note!(self, "auth-rejected:{error}");
                    self.on_disconnect(bus, link, "authentication rejected");
                }
            }
            Ok(Inbound::Command {
                request_id,
                command,
                ..
            }) => {
                if self.conn == Conn::Connected {
                    self.dispatch(bus, link, &request_id, &command);
                }
            }
            Ok(Inbound::Keepalive) => note!(self, "keepalive-recv"),
            Ok(Inbound::ConfigUpdate { deltas, restart }) => {
                if self.conn == Conn::Connected {
                    // Provisioning credentials, endpoint and environment remain
                    // local. Never imply that an ignored update was applied or
                    // let a cloud message enable development-only commands.
                    log::warn!("remote configuration update rejected: local provisioning required");
                    note!(
                        self,
                        "config-update:rejected deltas={} restart={restart}",
                        deltas.len()
                    );
                    let ts = self.frame_timestamp_ms();
                    if let Err(e) = self.send(
                        link,
                        &protocol::command_response(
                            "config_update",
                            "error",
                            Some("remote configuration is unsupported; provision the local uplink configuration file"),
                            ts,
                        ),
                    ) {
                        self.on_disconnect(bus, link, &e.to_string());
                    }
                }
            }
            Ok(Inbound::Unknown(t)) => note!(self, "unknown-frame:{t}"),
        }
    }

    fn on_connected(&mut self, bus: &mut impl Bus, link: &mut dyn CloudLink) {
        self.conn = Conn::Connected;
        self.auth_deadline = None;
        self.retry_ms = self.cfg.reconnect_initial_ms;
        self.publish_status(bus, true);
        // A fresh connection has no acknowledged baseline: the next flush is a
        // full state snapshot.
        self.sent_flat = None;
        self.flushes_since_full = 0;
        self.next_keepalive_at = Some(self.now + self.cfg.keepalive_ms);
        self.next_periodic_at = Some(self.now + self.cfg.transmit_ms);
        log::info!("cloud connected and authenticated");
        note!(self, "connected");
        self.flush(bus, link, true);
        self.flush_buffered(bus, link);
        self.flush_events(bus, link);
    }

    fn on_disconnect(&mut self, bus: &mut impl Bus, link: &mut dyn CloudLink, why: &str) {
        if self.conn != Conn::Disconnected {
            self.conn = Conn::Disconnected;
            self.publish_status(bus, false);
            log::warn!("cloud connection lost; retry in {} ms", self.retry_ms);
            note!(self, "disconnected:{why}");
        }
        self.sent_flat = None;
        self.pending = None;
        self.next_keepalive_at = None;
        self.backoff_link(link);
    }

    /// Schedule the next dial with capped binary backoff.
    fn backoff_link(&mut self, link: &mut dyn CloudLink) {
        link.close();
        self.conn = Conn::Disconnected;
        self.connect_deadline = None;
        self.auth_deadline = None;
        self.flush_deadline = None;
        self.next_attempt_at = self.now + self.retry_ms;
        self.retry_ms = (self.retry_ms * 2).min(self.cfg.reconnect_max_ms);
    }

    fn send_auth(&mut self, link: &mut dyn CloudLink) {
        let auth = protocol::auth(
            &self.cfg.identifier,
            &self.cfg.token,
            &self.cfg.client_version,
            self.frame_timestamp_ms(),
        );
        match link.send(&auth) {
            Ok(()) => {
                self.conn = Conn::AwaitingAuth;
                self.connect_deadline = None;
                self.auth_deadline = Some(self.now.saturating_add(AUTH_TIMEOUT_MS));
                self.sync_flush_deadline(link);
                log::debug!("cloud transport connected; authentication sent");
                note!(self, "dial+auth");
            }
            Err(e) => self.backoff_link_str(link, &e.to_string()),
        }
    }

    fn poll_connecting(&mut self, link: &mut dyn CloudLink) {
        match link.poll_connect() {
            crate::device::ConnectPoll::Ready => self.send_auth(link),
            crate::device::ConnectPoll::Failed(e) => self.backoff_link_str(link, &e.to_string()),
            crate::device::ConnectPoll::Pending => {
                if self.connect_deadline.is_some_and(|d| self.now >= d) {
                    self.backoff_link_str(link, "connect timed out");
                }
            }
        }
    }

    fn try_connect(&mut self, link: &mut dyn CloudLink) {
        match link.start_connect(&self.cfg.server_url) {
            crate::device::ConnectPoll::Ready => self.send_auth(link),
            crate::device::ConnectPoll::Pending => {
                self.conn = Conn::Connecting;
                self.connect_deadline = Some(self.now.saturating_add(CONNECT_DEADLINE_MS));
            }
            crate::device::ConnectPoll::Failed(e) => self.backoff_link_str(link, &e.to_string()),
        }
    }

    fn backoff_link_str(&mut self, link: &mut dyn CloudLink, why: &str) {
        log::warn!(
            "cloud connection attempt failed ({}); retry in {} ms",
            connection_failure_class(why),
            self.retry_ms
        );
        note!(self, "dial-failed:{why}");
        self.backoff_link(link);
    }

    // ------------------------------------------------------------------ timers

    /// Advance the service to `now` and fire the time-driven work: the reconnect
    /// ladder, the periodic snapshot (which buffers while offline), the keepalive
    /// and the debounced flush.
    pub fn advance_to(&mut self, now: u64, bus: &mut impl Bus, link: &mut dyn CloudLink) {
        self.now = now;
        if self.conn == Conn::Connecting {
            self.poll_connecting(link);
        }
        if matches!(self.conn, Conn::AwaitingAuth | Conn::Connected)
            && self.flush_deadline.is_some_and(|d| now >= d)
        {
            if let Err(e) = link.flush() {
                self.on_disconnect(bus, link, &e.to_string());
            } else if link.wants_flush() {
                self.on_disconnect(bus, link, "websocket flush timed out");
            } else {
                self.flush_deadline = None;
            }
        }
        if self.conn == Conn::AwaitingAuth
            && self.auth_deadline.is_some_and(|deadline| now >= deadline)
        {
            log::warn!("cloud authentication deadline exceeded");
            self.on_disconnect(bus, link, "authentication timeout");
        }
        if self.conn == Conn::Disconnected && now >= self.next_attempt_at {
            self.try_connect(link);
        }
        // The periodic snapshot runs regardless of the connection: while offline
        // it is what fills the offline buffer.
        if let Some(t) = self.next_periodic_at {
            if now >= t {
                self.next_periodic_at = Some(now + self.cfg.transmit_ms);
                self.flush(bus, link, false);
            }
        }
        if self.conn != Conn::Connected {
            return;
        }
        if let Some(t) = self.next_keepalive_at {
            if now >= t {
                let ts = self.frame_timestamp_ms();
                match self.send(link, &protocol::keepalive(ts)) {
                    Ok(()) => {
                        self.next_keepalive_at = Some(now + self.cfg.keepalive_ms);
                        note!(self, "keepalive-sent");
                    }
                    Err(e) => {
                        self.on_disconnect(bus, link, &e.to_string());
                        return;
                    }
                }
            }
        }
        if let Some((_, deadline)) = self.pending {
            if now >= deadline {
                self.pending = None;
                self.flush(bus, link, false);
            }
        }
    }

    // ------------------------------------------------------------- collection

    /// Read every collected hash, filter `settings` through its allowlist,
    /// cloudify the vehicle state and augment with `meta`.
    fn collect(&mut self, bus: &mut impl Bus) -> Json {
        let mut root = Json::obj();
        for src in bus::COLLECTED {
            let Ok(h) = bus.state_get(src.key) else {
                continue;
            };
            let mut key = Json::obj();
            for (field, val) in h.iter() {
                if src.wire == "settings" && !bus::settings_field_allowed(field) {
                    continue;
                }
                let mut text = val.to_string();
                if src.wire == "vehicle" && field == "state" {
                    text = bus::cloudify_vehicle_state(&text).to_string();
                }
                key = key.set(field, Json::str(text));
            }
            if let Json::Object(m) = &key {
                if m.is_empty() {
                    continue;
                }
            }
            root = root.set(src.wire, key);
        }
        let meta = Json::obj()
            .set("build-version", Json::str(self.cfg.client_version.clone()))
            .set("navigation-route-api", Json::str("1"))
            .set("environment", Json::str(self.cfg.environment.clone()))
            .set("identifier", Json::str(self.cfg.identifier.clone()));
        root.set("meta", meta)
    }

    // -------------------------------------------------------------- telemetry

    /// One telemetry flush. While offline the full
    /// snapshot is buffered (bounded); connected, a full snapshot is sent when
    /// forced, on a baseline reset, on a vehicle-state change or every
    /// `full_resync_every` flushes, otherwise a delta.
    fn flush(&mut self, bus: &mut impl Bus, link: &mut dyn CloudLink, force_full: bool) {
        let st = self.collect(bus);
        if self.conn != Conn::Connected {
            self.buffer_snapshot(st);
            self.sent_flat = None;
            return;
        }
        let flat = flat_quantized(&st);
        let vehicle_state = st
            .get("vehicle")
            .and_then(|v| v.get("state"))
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_string();
        let full = force_full
            || self.sent_flat.is_none()
            || vehicle_state != self.last_vehicle_state
            || self.flushes_since_full >= self.cfg.full_resync_every;
        if full {
            let ts = self.frame_timestamp_ms();
            if let Err(e) = self.send(link, &protocol::state(st, ts)) {
                self.on_disconnect(bus, link, &e.to_string());
                return;
            }
            self.sent_flat = Some(flat);
            self.last_vehicle_state = vehicle_state;
            self.flushes_since_full = 0;
            note!(self, "state-sent");
            return;
        }
        let Some(prev) = self.sent_flat.as_ref() else {
            return;
        };
        let (changed, removed) = diff(prev, &flat);
        if changed.is_empty() && removed.is_empty() {
            return;
        }
        let frame = protocol::telemetry_delta(nest(&changed), &removed, self.frame_timestamp_ms());
        if let Err(e) = self.send(link, &frame) {
            self.on_disconnect(bus, link, &e.to_string());
            return;
        }
        self.sent_flat = Some(flat);
        self.last_vehicle_state = vehicle_state;
        self.flushes_since_full += 1;
        note!(self, "delta-sent:{}", changed.len() + removed.len());
    }

    fn buffer_snapshot(&mut self, data: Json) {
        // Deliberately RAM-only. Bound memory even if a caller supplies zero;
        // historical telemetry durability is not part of the retained product.
        self.buffer.push(Buffered {
            data,
            ts: protocol::timestamp(self.frame_timestamp_ms()),
        });
        let cap = self.cfg.buffer_max.clamp(1, 1000);
        if self.buffer.len() > cap {
            self.buffer = subsample(std::mem::take(&mut self.buffer));
            if self.buffer.len() > cap {
                self.buffer.drain(..self.buffer.len() - cap);
            }
        }
    }

    /// Drain the offline buffer in bounded `telemetry_batch` chunks.
    fn flush_buffered(&mut self, bus: &mut impl Bus, link: &mut dyn CloudLink) {
        while !self.buffer.is_empty() && self.conn == Conn::Connected {
            let mut snaps: Vec<(Json, String)> = Vec::new();
            let mut est_bytes = 128usize;
            for b in self.buffer.iter().take(MAX_BATCH_SNAPSHOTS) {
                let item_bytes = b.data.to_string().len() + b.ts.len() + 32;
                if !snaps.is_empty() && est_bytes + item_bytes > MAX_BATCH_BYTES {
                    break;
                }
                est_bytes += item_bytes;
                snaps.push((b.data.clone(), b.ts.clone()));
            }
            let count = snaps.len();
            let frame = protocol::telemetry_batch(&snaps, self.frame_timestamp_ms());
            if let Err(e) = self.send(link, &frame) {
                self.on_disconnect(bus, link, &e.to_string());
                return;
            }
            note!(self, "batch-sent:{count}");
            self.buffer.drain(..count);
        }
    }

    /// Poll the bus: arm a priority flush for a changed field when connected,
    /// and detect/buffer state-derived events regardless of connection state.
    fn poll(&mut self, bus: &mut impl Bus, link: &mut dyn CloudLink) {
        let dirty = bus.take_dirty_states();
        let gen = bus.mirror_generation();
        let connected_gen = dirty.as_ref().and_then(|_| (gen != 0).then_some(gen));
        if connected_gen.is_some()
            && connected_gen == self.last_polled_gen
            && dirty
                .as_ref()
                .is_some_and(std::collections::BTreeSet::is_empty)
        {
            self.flush_events(bus, link);
            return;
        }
        let st = self.collect(bus);
        let flat = flat_quantized(&st);
        if self.conn == Conn::Connected {
            if let Some(prev) = &self.seen_flat {
                let mut best: Option<Priority> = None;
                for (path, val) in &flat {
                    if prev.get(path) == Some(val) {
                        continue;
                    }
                    let (wire, field) = split_path(path);
                    if bus::is_noisy(wire, field) {
                        continue;
                    }
                    let p = bus::priority_for(wire, field);
                    best = Some(best.map_or(p, |b| b.min(p)));
                }
                if let Some(p) = best {
                    // A later change never resets an armed deadline, unless it is a
                    // more urgent bucket than the one already pending.
                    match self.pending {
                        Some((cur, t)) if cur <= p => self.pending = Some((cur, t)),
                        _ => self.pending = Some((p, self.now + p.deadline_ms())),
                    }
                }
            }
        }
        self.last_polled_gen = connected_gen;
        self.seen_flat = Some(flat);
        self.detect_events(&st);
        // Events flow as soon as they are detected; the queue only holds them
        // across an offline gap.
        self.flush_events(bus, link);
    }

    /// State-change event detectors. Every detector emits a flat `data` payload
    /// and only fires after the baseline has been seeded, so a cold start emits
    /// no event.
    fn detect_events(&mut self, st: &Json) {
        if let Some((_, v)) = self.change(st, "internet", "status") {
            let name = if v == "connected" {
                "connectivity_regained"
            } else {
                "connectivity_lost"
            };
            self.emit(name, Json::obj().set("status", Json::str(v)));
        }

        if let Some((_, v)) = self.change(st, "gps", "state") {
            let name = if v == "fix-established" || v == "fix-3d" || v == "fix-2d" {
                "gps_fix_regained"
            } else {
                "gps_fix_lost"
            };
            self.emit(name, Json::obj().set("state", Json::str(v)));
        }

        // Battery slots: `present` is state the charge detector reads, not an
        // event of its own.
        for battery in ["battery:0", "battery:1"] {
            let present = self.current(st, battery, "present").unwrap_or_default();
            self.track(st, battery, "present");

            if let Some((_, v)) = self.change(st, battery, "charge") {
                let charge = int_value(&v);
                if present == "true" && charge <= 10 {
                    self.emit(
                        "battery_critical",
                        Json::obj()
                            .set("battery", Json::str(battery))
                            .set("charge", Json::from(charge)),
                    );
                }
            }

            if let Some((_, v)) = self.change(st, battery, "temperature") {
                let temperature = int_value(&v);
                if temperature > 60 {
                    self.emit(
                        "temperature_warning",
                        Json::obj()
                            .set("component", Json::str(battery))
                            .set("temperature", Json::from(temperature)),
                    );
                }
            }
        }

        if let Some((_, v)) = self.change(st, "cb-battery", "charge") {
            let charge = int_value(&v);
            if charge <= 10 {
                self.emit(
                    "cb_battery_critical",
                    Json::obj()
                        .set("battery", Json::str("cb-battery"))
                        .set("charge", Json::from(charge)),
                );
            }
        }

        if let Some((from, to)) = self.change(st, "power-manager", "state") {
            self.emit(
                "power_state_change",
                Json::obj()
                    .set("from", Json::str(from))
                    .set("to", Json::str(to)),
            );
        }

        if let Some((_, v)) = self.change(st, "power-manager", "nrf-reset-reason") {
            let reason = int_value(&v);
            let count = self
                .current(st, "power-manager", "nrf-reset-count")
                .map(|c| int_value(&c))
                .unwrap_or(0);
            self.emit(
                "nrf_reset",
                Json::obj()
                    .set("reason", Json::str(format!("0x{reason:x}")))
                    .set("count", Json::from(count)),
            );
        }

        if let Some((_, v)) = self.change(st, "vehicle", "handlebar:lock-sensor") {
            self.emit(
                "lock_state_change",
                Json::obj()
                    .set("lock", Json::str("handlebar"))
                    .set("state", Json::str(v)),
            );
        }
        if let Some((_, v)) = self.change(st, "vehicle", "seatbox:lock") {
            self.emit(
                "lock_state_change",
                Json::obj()
                    .set("lock", Json::str("seatbox"))
                    .set("state", Json::str(v)),
            );
        }

        if let Some((_, v)) = self.change(st, "engine-ecu", "temperature") {
            let temperature = int_value(&v);
            if temperature > 80 {
                self.emit(
                    "temperature_warning",
                    Json::obj()
                        .set("component", Json::str("engine-ecu"))
                        .set("temperature", Json::from(temperature)),
                );
            }
        }

        if let Some((from, to)) = self.change(st, "ota", "status") {
            self.emit(
                "ota_status_change",
                Json::obj()
                    .set("from", Json::str(from))
                    .set("to", Json::str(to)),
            );
        }

        if let Some((from, to)) = self.change(st, "alarm", "status") {
            self.emit(
                "alarm_state_change",
                Json::obj()
                    .set("from", Json::str(from))
                    .set("to", Json::str(to)),
            );
        }

        if let Some((_, v)) = self.change(st, "alarm", "alarm-active") {
            let name = if v == "true" || v == "1" {
                "alarm_triggered"
            } else {
                "alarm_cleared"
            };
            self.emit(name, Json::obj().set("active", Json::str(v)));
        }
    }

    /// Read one collected field as text.
    fn current(&self, st: &Json, wire: &str, field: &str) -> Option<String> {
        st.get(wire)
            .and_then(|h| h.get(field))
            .and_then(Json::as_str)
            .map(str::to_string)
    }

    /// Record a field without emitting anything (e.g. `battery:present`).
    fn track(&mut self, st: &Json, wire: &str, field: &str) {
        if let Some(v) = self.current(st, wire, field) {
            self.event_baseline.insert(format!("{wire}.{field}"), v);
        }
    }

    /// Return `(previous, current)` when a field changed since the last sample.
    /// The first observation has no previous value and never emits.
    fn change(&mut self, st: &Json, wire: &str, field: &str) -> Option<(String, String)> {
        let value = self.current(st, wire, field)?;
        let key = format!("{wire}.{field}");
        match self.event_baseline.insert(key, value.clone()) {
            Some(prev) if prev != value => Some((prev, value)),
            _ => None,
        }
    }

    /// Translate the typed broker payloads into the existing cloud event names.
    /// Malformed/irrelevant entries are ignored, never interpreted as commands.
    pub fn topic_event(&mut self, topic: &str, payload: &[u8]) {
        if payload.len() > 8192 {
            return;
        }
        let Ok(text) = std::str::from_utf8(payload) else {
            return;
        };
        match topic {
            "events:faults" => {
                let mut fields = text.splitn(3, '\t');
                let (Some(action), Some(code), Some(group)) =
                    (fields.next(), fields.next(), fields.next())
                else {
                    return;
                };
                let Ok(code) = code.parse::<i64>() else {
                    return;
                };
                if !matches!(action, "+" | "-") || group.is_empty() {
                    return;
                }
                self.emit(
                    "fault",
                    Json::obj()
                        .set("group", Json::str(group))
                        .set("code", Json::from(code))
                        .set("active", Json::Bool(action == "+")),
                );
            }
            "ota:errors" => {
                let Ok(data) = crate::json::parse(text) else {
                    return;
                };
                if data.get("event").and_then(Json::as_str) != Some("error") {
                    return;
                }
                let mut event = Json::obj();
                for key in ["component", "code", "message"] {
                    let Some(value) = data.get(key).and_then(Json::as_str) else {
                        return;
                    };
                    event = event.set(key, Json::str(value));
                }
                self.emit("ota_error", event);
            }
            _ => {}
        }
    }

    fn emit(&mut self, name: &str, data: Json) {
        note!(self, "event:{name}");
        // A disconnected server cannot cause unbounded memory growth.
        let cap = self.cfg.buffer_max.clamp(1, 1000);
        if self.event_buffer.len() >= cap {
            self.event_buffer.remove(0);
        }
        self.event_buffer
            .push(protocol::event(name, data, self.frame_timestamp_ms()));
    }

    /// Seed every collected string field into the event baseline so a cold
    /// start emits no spurious change events.
    fn baseline_events(&mut self, st: &Json) {
        if let Json::Object(wires) = st {
            for (wire, hash) in wires {
                if let Json::Object(fields) = hash {
                    for (field, value) in fields {
                        if let Some(v) = value.as_str() {
                            self.event_baseline
                                .insert(format!("{wire}.{field}"), v.to_string());
                        }
                    }
                }
            }
        }
    }

    /// Send every queued event frame (live send and offline replay).
    fn flush_events(&mut self, bus: &mut impl Bus, link: &mut dyn CloudLink) {
        if self.conn != Conn::Connected {
            return;
        }
        // Retain the first failed event and everything after it for retry.
        while let Some(frame) = self.event_buffer.first() {
            if let Err(e) = link.send(frame) {
                log::warn!("cloud event send failed; retaining buffered events");
                note!(self, "event-send-failed:{e}");
                self.on_disconnect(bus, link, &e.to_string());
                return;
            }
            self.event_buffer.remove(0);
            self.stats.events_sent += 1;
        }
    }

    // --------------------------------------------------------------- commands

    /// Dispatch a remote command to its owning queue and answer with a
    /// `command_response`.
    fn dispatch(
        &mut self,
        bus: &mut impl Bus,
        link: &mut dyn CloudLink,
        request_id: &str,
        command: &str,
    ) {
        note!(self, "command:{command}");
        match command {
            "ping" => {
                self.respond(bus, link, request_id, "success", None);
            }
            "get_state" => {
                let st = self.collect(bus);
                let ts = self.frame_timestamp_ms();
                if let Err(e) = self.send(link, &protocol::state(st, ts)) {
                    self.on_disconnect(bus, link, &e.to_string());
                    return;
                }
                self.respond(bus, link, request_id, "success", None);
            }
            other => match bus::command_target(other) {
                Some((queue, payload)) => match bus.queue_send(queue, payload.as_bytes()) {
                    Ok(()) => self.respond(bus, link, request_id, "success", None),
                    Err(e) => self.respond(bus, link, request_id, "failed", Some(&e.to_string())),
                },
                None => self.respond(
                    bus,
                    link,
                    request_id,
                    "failed",
                    Some("command not supported"),
                ),
            },
        }
    }

    fn respond(
        &mut self,
        bus: &mut impl Bus,
        link: &mut dyn CloudLink,
        request_id: &str,
        status: &str,
        error: Option<&str>,
    ) {
        let frame =
            protocol::command_response(request_id, status, error, self.frame_timestamp_ms());
        if let Err(e) = self.send(link, &frame) {
            self.on_disconnect(bus, link, &e.to_string());
        }
    }

    // ---------------------------------------------------------------- plumbing

    fn send(
        &mut self,
        link: &mut dyn CloudLink,
        frame: &str,
    ) -> Result<(), crate::device::LinkError> {
        if let Err(e) = link.send(frame) {
            log::warn!("cloud frame send failed");
            note!(self, "send-failed:{e}");
            return Err(e);
        }
        self.sync_flush_deadline(link);
        Ok(())
    }
}

/// Log an operation category, never URL/userinfo/token or a remote error body.
fn connection_failure_class(reason: &str) -> &'static str {
    let lower = reason.to_ascii_lowercase();
    if lower.contains("resolve") {
        "DNS resolution"
    } else if lower.contains("tls") || lower.contains("certificate") {
        "TLS handshake"
    } else if lower.contains("url") {
        "endpoint configuration"
    } else if lower.contains("dial") || lower.contains("connect") {
        "TCP connection"
    } else if lower.contains("handshake") {
        "WebSocket handshake"
    } else {
        "transport/authentication send"
    }
}

/// Parse an integer telemetry field, treating unparsable text as zero.
fn int_value(text: &str) -> i64 {
    text.trim().parse().unwrap_or(0)
}

/// Split a dotted telemetry path `wire.field` (wire names carry `:`/`-`, never a
/// leading dot, so the first `.` is unambiguous).
fn split_path(path: &str) -> (&str, &str) {
    match path.find('.') {
        Some(i) => (&path[..i], &path[i + 1..]),
        None => (path, ""),
    }
}

/// Flatten the collected object into `wire.field` → value, quantised so a
/// sub-threshold sensor change does not schedule a flush.
fn flat_quantized(st: &Json) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Json::Object(keys) = st {
        for (wire, v) in keys {
            if let Json::Object(fields) = v {
                for (field, val) in fields {
                    let text = val.as_str().unwrap_or("").to_string();
                    out.insert(format!("{wire}.{field}"), bus::quantize(wire, field, &text));
                }
            }
        }
    }
    out
}

/// Changed paths and removed paths between the last sent baseline and now.
fn diff(
    old: &BTreeMap<String, String>,
    current: &BTreeMap<String, String>,
) -> (BTreeMap<String, String>, Vec<String>) {
    let mut changed = BTreeMap::new();
    for (k, v) in current {
        if old.get(k) != Some(v) {
            changed.insert(k.clone(), v.clone());
        }
    }
    let removed = old
        .keys()
        .filter(|k| !current.contains_key(*k))
        .cloned()
        .collect();
    (changed, removed)
}

/// Nest a flat `wire.field` map into the `{wire: {field: value}}` wire shape.
fn nest(flat: &BTreeMap<String, String>) -> Json {
    let mut out = Json::obj();
    for (path, val) in flat {
        let (wire, field) = split_path(path);
        if field.is_empty() {
            continue;
        }
        let inner = match out.get(wire) {
            Some(Json::Object(m)) => Json::Object(m.clone()),
            _ => Json::obj(),
        };
        out = out.set(wire, inner.set(field, Json::str(val.clone())));
    }
    out
}

/// Keep both endpoints when the offline buffer overflows, so the extent of the
/// gap survives (`subsample`).
fn subsample(items: Vec<Buffered>) -> Vec<Buffered> {
    if items.len() < 3 {
        return items;
    }
    let n = items.len();
    let mut out = Vec::with_capacity(n / 2 + 2);
    let mut i = 0;
    while i < n {
        out.push(Buffered {
            data: items[i].data.clone(),
            ts: items[i].ts.clone(),
        });
        i += 2;
    }
    if n.is_multiple_of(2) {
        if let Some(last) = items.last() {
            out.push(Buffered {
                data: last.data.clone(),
                ts: last.ts.clone(),
            });
        }
    }
    out
}

#[cfg(test)]
#[path = "../tests/unit/service.rs"]
mod tests;
