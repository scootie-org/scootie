//! The telemetry service: connection ladder, offline history recorder, telemetry collector/publisher,
//! acknowledged event queue, and remote-command handler.
//!
//! Runs as one explicit, virtual-clock-driven state machine:
//!
//! * [`Service::pump`] drains the transport and polls the bus non-blockingly;
//! * [`Service::advance_to`] fires the timers: the reconnect ladder, the
//!   liveness watchdog, the keepalive, the debounced telemetry flush, and the
//!   periodic snapshot.
//!
//! Event detectors diff the collected state in `pump`: battery
//! charge/present/temperature for both slots, cb-battery, power-manager
//! state/nRF reset, vehicle locks, engine-ECU temperature, OTA, and alarm.
//! External fault/update streams arrive through a bounded reconnecting reader;
//! broker socket waits never block the cloud/poll loop.

use scootie_bus::state_keys_capnp::StateKey;
use std::collections::BTreeMap;
use std::time::Duration;

use scootie_bus::broker::Val;

use crate::bus::{self, Bus, Priority};
use crate::codec;
use crate::device::{CloudLink, Frame};
use crate::history::{self, History, HistoryConfig, HistorySample};
use crate::json::{Json, JsonObject};
use crate::protocol::{self, Inbound};

/// Bound a silent authentication peer without adding a user tuning knob.
const AUTH_TIMEOUT_MS: u64 = 10_000;
/// Disconnect when no inbound frame or ping/pong arrives for this long.
const LIVENESS_TIMEOUT_MS: u64 = 120_000;
/// A connection must stay authenticated this long before backoff resets.
const STABLE_CONNECTION_MS: u64 = 60_000;

/// Runtime configuration for the telemetry service.
#[derive(Clone, Debug)]
pub struct ServiceConfig {
    /// When false the service stays idle: no dial, no retry until reconfigured.
    pub enabled: bool,
    pub server_url: String,
    pub identifier: String,
    pub token: String,
    pub client_version: String,
    pub environment: String,
    /// Keepalive interval (default 5 min).
    pub keepalive_ms: u64,
    /// First reconnect delay.
    pub reconnect_initial_ms: u64,
    /// Reconnect backoff cap (default 60 s).
    pub reconnect_max_ms: u64,
    /// Periodic drift-guard snapshot period (`telemetry.transmit-period`).
    pub transmit_ms: u64,
    /// Bounded event queue kept until server ACK (`telemetry.buffer.max-size`).
    pub buffer_max: usize,
    /// A full snapshot every N flushes bounds server/client drift.
    pub full_resync_every: u32,
    /// Local history ring configuration; `None` disables offline history.
    pub history: Option<HistoryConfig>,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        ServiceConfig {
            enabled: true,
            server_url: String::new(),
            identifier: String::new(),
            token: String::new(),
            client_version: env!("CARGO_PKG_VERSION").to_string(),
            environment: "production".to_string(),
            keepalive_ms: 5 * 60_000,
            reconnect_initial_ms: 1_000,
            reconnect_max_ms: 60_000,
            transmit_ms: 5 * 60_000,
            buffer_max: 1000,
            full_resync_every: 20,
            history: None,
        }
    }
}

impl ServiceConfig {
    /// True when dialing is enabled and every required endpoint field is set.
    pub fn endpoint_ready(&self) -> bool {
        self.enabled
            && !self.server_url.is_empty()
            && !self.identifier.is_empty()
            && !self.token.is_empty()
    }
}

/// What the service says it did, so ordering claims are observable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub events_sent: u32,
}

const CONNECT_DEADLINE_MS: u64 = 15_000;
const FLUSH_DEADLINE_MS: u64 = 10_000;
/// Keep offline event bursts inside one WebSocket frame and well below the
/// 1 MiB server read limit.
const MAX_EVENT_BATCH_EVENTS: usize = 64;
const MAX_EVENT_BATCH_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Conn {
    Disconnected,
    Connecting,
    AwaitingAuth,
    Connected,
}

/// One event retained until the server acknowledges its id.
#[derive(Clone, Debug, PartialEq)]
struct PendingEvent {
    id: u64,
    name: String,
    data: Json,
    ts_ms: u64,
}

pub struct Service {
    cfg: ServiceConfig,
    now: u64,
    wall_ms: Option<u64>,
    conn: Conn,
    /// Protocol version requested in the next/auth frame: 1 by default, 0 after
    /// the server rejected v1 with `unsupported_protocol_version`.
    protocol_version: u32,
    /// Version negotiated for the current connection: 1 switches app frames
    /// to binary, 0 keeps legacy JSON.
    negotiated_version: u32,
    retry_ms: u64,
    backoff_attempt: u32,
    next_attempt_at: u64,
    connect_deadline: Option<u64>,
    auth_deadline: Option<u64>,
    flush_deadline: Option<u64>,
    liveness_deadline: Option<u64>,
    connected_since: Option<u64>,
    stable_reset_done: bool,
    force_retry: bool,

    /// Last observed bus state, for change detection (the monitor's baseline).
    seen_flat: Option<BTreeMap<String, String>>,
    /// Mirror generation last processed by `start()` or `poll()`.
    last_polled_gen: Option<u64>,
    /// Last state the cloud acknowledged, for delta computation.
    sent_flat: Option<BTreeMap<String, String>>,
    flushes_since_full: u32,
    /// The armed telemetry flush: the highest-priority pending change and its
    /// deadline. Later changes join it; it is never reset forward except by a
    /// higher-priority change arriving first.
    pending: Option<(Priority, u64)>,
    next_periodic_at: Option<u64>,
    next_keepalive_at: Option<u64>,

    event_baseline: BTreeMap<String, String>,
    event_buffer: Vec<PendingEvent>,
    next_event_id: u64,
    /// Highest event id sent on the current connection; reset on reconnect so
    /// unacknowledged events are resent.
    event_sent_up_to: u64,
    history: Option<History>,
    /// Next history cursor to send over the current cloud connection; reset to
    /// `cloud_ack` on every connect so unacked batches are resent.
    history_sent_cursor: Option<u64>,
    boottime_ms: u64,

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
            protocol_version: protocol::DEFAULT_PROTOCOL_VERSION,
            negotiated_version: 0,
            retry_ms,
            backoff_attempt: 0,
            next_attempt_at: 0,
            connect_deadline: None,
            auth_deadline: None,
            flush_deadline: None,
            liveness_deadline: None,
            connected_since: None,
            stable_reset_done: false,
            force_retry: false,
            seen_flat: None,
            last_polled_gen: None,
            sent_flat: None,
            flushes_since_full: 0,
            pending: None,
            next_periodic_at: None,
            next_keepalive_at: None,
            event_baseline: BTreeMap::new(),
            event_buffer: Vec::new(),
            next_event_id: 1,
            event_sent_up_to: 0,
            history: None,
            history_sent_cursor: None,
            boottime_ms: 0,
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

    /// Supply the suspend-inclusive boot clock (ms) recorded in history
    /// samples. The applet updates it from `CLOCK_BOOTTIME`; tests may inject a
    /// virtual value.
    pub fn set_boottime_ms(&mut self, boottime_ms: u64) {
        self.boottime_ms = boottime_ms;
    }

    /// Seed event IDs with a per-boot nonce so a reboot cannot collide with
    /// events already recorded by the server, even when the wall clock is unset.
    pub fn set_boot_nonce(&mut self, nonce: u32) {
        let first = (((nonce & 0x7fff_ffff) as u64) << 32) | 1;
        if first > self.next_event_id {
            self.next_event_id = first;
        }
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
        if let Some(history) = &self.history {
            consider(history.next_deadline());
            if self.conn == Conn::Connected && self.negotiated_version == 1 {
                let sent = self
                    .history_sent_cursor
                    .unwrap_or_else(|| history.cloud_ack());
                if sent < history.head() {
                    consider(Some(self.now));
                }
            }
        }
        match self.conn {
            Conn::Disconnected => {
                if self.cfg.endpoint_ready() {
                    consider(Some(self.next_attempt_at));
                }
            }
            Conn::Connecting => consider(self.connect_deadline),
            Conn::AwaitingAuth => {
                consider(self.auth_deadline);
                consider(self.flush_deadline);
            }
            Conn::Connected => {
                consider(self.next_keepalive_at);
                consider(self.pending.map(|(_, d)| d));
                consider(self.flush_deadline);
                consider(self.liveness_deadline);
                if !self.stable_reset_done {
                    consider(
                        self.connected_since
                            .map(|t| t.saturating_add(STABLE_CONNECTION_MS)),
                    );
                }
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
        for method in history::RPC_METHODS {
            if let Err(e) = bus.rpc_register(method) {
                log::warn!("registering bus rpc {method} failed: {e}");
            }
        }
        if self.history.is_none() {
            if let Some(history_cfg) = self.cfg.history.clone() {
                match History::open(history_cfg) {
                    Ok(history) => self.history = Some(history),
                    Err(e) => log::error!("history store unavailable: {e}"),
                }
            }
        }
        self.now = 0;
        self.publish_status(bus, false);
        let _ = bus.take_dirty_states();
        let gen = bus.mirror_generation();
        let st = self.collect(bus);
        self.baseline_events(&st);
        self.seen_flat = Some(flat_quantized(&st));
        self.last_polled_gen = (gen != 0).then_some(gen);
        self.observe_history(bus, &st);
        let ready = self.cfg.endpoint_ready();
        self.next_attempt_at = if ready { 0 } else { u64::MAX };
        self.next_periodic_at = ready.then_some(self.now + self.cfg.transmit_ms);
        note!(self, "barrier:settings-ready seeded={seeded}");
        Ok(seeded)
    }

    /// Apply a new endpoint configuration. Disabling closes the link, publishes
    /// disconnected and stops dialing; enabling or changing endpoint closes the
    /// current link, resets connection timers and backoff, clears the sent
    /// baseline and schedules an immediate dial. The event buffer and preferred
    /// protocol version survive.
    pub fn reconfigure(
        &mut self,
        cfg: ServiceConfig,
        bus: &mut impl Bus,
        link: &mut dyn CloudLink,
    ) {
        let old_active = self.cfg.endpoint_ready();
        let new_active = cfg.endpoint_ready();
        let changed = old_active != new_active
            || (new_active
                && (self.cfg.server_url != cfg.server_url
                    || self.cfg.identifier != cfg.identifier
                    || self.cfg.token != cfg.token));
        if !changed {
            return;
        }
        self.cfg = cfg;
        link.close();
        self.conn = Conn::Disconnected;
        self.publish_status(bus, false);
        self.negotiated_version = 0;
        self.connect_deadline = None;
        self.auth_deadline = None;
        self.flush_deadline = None;
        self.liveness_deadline = None;
        self.connected_since = None;
        self.next_keepalive_at = None;
        self.stable_reset_done = false;
        self.sent_flat = None;
        self.flushes_since_full = 0;
        self.pending = None;
        self.event_sent_up_to = 0;
        self.history_sent_cursor = None;
        self.force_retry = false;
        self.retry_ms = self.cfg.reconnect_initial_ms;
        self.backoff_attempt = 0;
        if new_active {
            self.next_periodic_at = Some(self.now.saturating_add(self.cfg.transmit_ms));
            self.next_attempt_at = self.now;
            log::info!("cloud endpoint reconfigured; dialing immediately");
            note!(self, "reconfigure:enabled");
        } else {
            self.next_periodic_at = None;
            self.next_attempt_at = u64::MAX;
            log::info!("cloud connection disabled by configuration");
            note!(self, "reconfigure:disabled");
        }
    }

    /// Graceful stop (SIGTERM/SIGINT): close the cloud link and mark the
    /// connection down. No offline telemetry snapshots are buffered, so the
    /// stop path touches only the link and timers.
    pub fn stop(&mut self, link: &mut dyn CloudLink) {
        if let Some(history) = self.history.as_mut() {
            if let Err(e) = history.flush(self.now) {
                log::warn!("history flush on shutdown failed: {e}");
            }
        }
        self.history_sent_cursor = None;
        link.close();
        self.conn = Conn::Disconnected;
        self.negotiated_version = 0;
        self.connect_deadline = None;
        self.auth_deadline = None;
        self.flush_deadline = None;
        self.liveness_deadline = None;
        self.connected_since = None;
        note!(self, "service:stop (link closed)");
    }

    /// Reflect cloud connectivity on `remote-access.telemetry-service` and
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
    /// for telemetry changes and events (events stay queued while offline).
    pub fn pump(&mut self, bus: &mut impl Bus, link: &mut dyn CloudLink) {
        self.drain_bus_rpcs(bus);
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
            if self.conn == Conn::Connected && link.take_inbound_activity() {
                self.liveness_deadline = Some(self.now.saturating_add(LIVENESS_TIMEOUT_MS));
            }
            if self.conn == Conn::Connected
                && (self.liveness_deadline.is_some_and(|d| self.now >= d)
                    || link.stale(Duration::from_millis(LIVENESS_TIMEOUT_MS)))
            {
                log::warn!("cloud inbound liveness timeout");
                self.on_disconnect(bus, link, "liveness timeout");
            }
        }
        self.poll(bus, link);
        if self.conn == Conn::Connected {
            self.send_pending_history(bus, link);
        }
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
                    if self.conn == Conn::Connected {
                        self.liveness_deadline = Some(self.now.saturating_add(LIVENESS_TIMEOUT_MS));
                    }
                    self.on_frame(bus, link, frame);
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

    fn on_frame(&mut self, bus: &mut impl Bus, link: &mut dyn CloudLink, frame: Frame) {
        let inbound = match frame {
            Frame::Text(text) => {
                if self.negotiated_version == 1 && self.conn == Conn::Connected {
                    log::warn!("unexpected text cloud frame on binary-v1 connection");
                    note!(self, "bad-frame:text-on-binary");
                    return;
                }
                match protocol::parse_inbound(&text) {
                    Ok(inbound) => inbound,
                    Err(e) => {
                        log::warn!("invalid cloud protocol frame");
                        note!(self, "bad-frame:{e}");
                        return;
                    }
                }
            }
            Frame::Binary(bytes) => {
                if self.negotiated_version != 1 {
                    log::warn!("unexpected binary cloud frame on legacy connection");
                    note!(self, "bad-frame:binary-on-json");
                    return;
                }
                match protocol::parse_binary(&bytes) {
                    Ok(inbound) => inbound,
                    Err(e) => {
                        log::warn!("invalid binary cloud protocol frame");
                        note!(self, "bad-frame:{e}");
                        return;
                    }
                }
            }
        };
        self.handle_inbound(bus, link, inbound);
    }

    fn handle_inbound(&mut self, bus: &mut impl Bus, link: &mut dyn CloudLink, inbound: Inbound) {
        match inbound {
            Inbound::AuthResponse {
                status,
                error,
                protocol_version,
            } => {
                if self.conn != Conn::AwaitingAuth {
                    return;
                }
                if status == "success" {
                    self.negotiated_version = if self.protocol_version == 1 && protocol_version == 1
                    {
                        1
                    } else {
                        0
                    };
                    self.on_connected(bus, link);
                } else {
                    if error == "unsupported_protocol_version" && self.protocol_version != 0 {
                        self.protocol_version = 0;
                        note!(self, "protocol-fallback:v0");
                        log::warn!(
                            "cloud rejected protocol v1; falling back to legacy JSON v0 for this process"
                        );
                    }
                    log::warn!(
                        "cloud authentication rejected; retry in {} ms",
                        self.retry_ms
                    );
                    note!(self, "auth-rejected:{error}");
                    self.on_disconnect(bus, link, "authentication rejected");
                }
            }
            Inbound::Command {
                request_id,
                command,
                params,
            } => {
                if self.conn == Conn::Connected {
                    self.dispatch(bus, link, &request_id, &command, &params);
                }
            }
            Inbound::Keepalive => note!(self, "keepalive-recv"),
            Inbound::Ack { ack } => {
                if self.conn == Conn::Connected {
                    self.ack_events(ack);
                }
            }
            Inbound::HistoryAck { end_cursor } => {
                if self.conn == Conn::Connected && self.negotiated_version == 1 {
                    let now = self.now;
                    if let Some(history) = self.history.as_mut() {
                        if let Err(e) = history.ack_cloud(end_cursor, now) {
                            log::warn!("history cloud ack persist failed: {e}");
                        }
                    }
                    let cloud_ack = self.history.as_ref().map(History::cloud_ack);
                    if let Some(cloud_ack) = cloud_ack {
                        if self
                            .history_sent_cursor
                            .is_some_and(|sent| sent < cloud_ack)
                        {
                            self.history_sent_cursor = Some(cloud_ack);
                        }
                    }
                    self.send_pending_history(bus, link);
                } else {
                    note!(self, "history-ack-ignored:{end_cursor}");
                }
            }
            Inbound::HistoryBatch {
                start_cursor,
                records,
            } => {
                note!(
                    self,
                    "history-batch-ignored:start={start_cursor} bytes={}",
                    records.len()
                );
            }
            Inbound::ConfigUpdate { deltas, restart } => {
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
                    if self
                        .send_command_response(
                            link,
                            "config_update",
                            "error",
                            Some("remote configuration is unsupported; provision local cloud.* bus settings"),
                            None,
                        )
                        .is_err()
                    {
                        self.on_disconnect(bus, link, "command response send failed");
                    }
                }
            }
            Inbound::Unknown(t) => note!(self, "unknown-frame:{t}"),
        }
    }

    fn on_connected(&mut self, bus: &mut impl Bus, link: &mut dyn CloudLink) {
        self.conn = Conn::Connected;
        self.auth_deadline = None;
        // Backoff resets only after a connection has been stable for 60 s.
        self.publish_status(bus, true);
        // A fresh connection has no acknowledged baseline: the next flush is a
        // full state snapshot.
        self.sent_flat = None;
        self.flushes_since_full = 0;
        self.connected_since = Some(self.now);
        self.stable_reset_done = false;
        self.liveness_deadline = Some(self.now.saturating_add(LIVENESS_TIMEOUT_MS));
        self.event_sent_up_to = 0;
        self.history_sent_cursor = self.history.as_ref().map(|history| history.cloud_ack());
        self.next_keepalive_at = Some(self.now + self.cfg.keepalive_ms);
        self.next_periodic_at = Some(self.now + self.cfg.transmit_ms);
        log::info!(
            "cloud connected and authenticated (protocol v{})",
            self.negotiated_version
        );
        note!(self, "connected");
        self.flush(bus, link, true);
        self.flush_events(bus, link);
        self.send_pending_history(bus, link);
    }

    fn on_disconnect(&mut self, bus: &mut impl Bus, link: &mut dyn CloudLink, why: &str) {
        if self.conn != Conn::Disconnected {
            self.conn = Conn::Disconnected;
            self.publish_status(bus, false);
            log::warn!("cloud connection lost; retry in {} ms", self.retry_ms);
            note!(self, "disconnected:{why}");
        }
        self.reset_backoff_if_stable();
        self.sent_flat = None;
        self.pending = None;
        self.next_keepalive_at = None;
        self.liveness_deadline = None;
        self.connected_since = None;
        self.history_sent_cursor = None;
        self.backoff_link(link);
    }

    fn reset_backoff_if_stable(&mut self) {
        if !self.stable_reset_done
            && self
                .connected_since
                .is_some_and(|t| self.now.saturating_sub(t) >= STABLE_CONNECTION_MS)
        {
            self.retry_ms = self.cfg.reconnect_initial_ms;
            self.backoff_attempt = 0;
            self.stable_reset_done = true;
            note!(self, "stable-reset");
        }
    }

    /// Schedule the next dial with capped exponential backoff plus deterministic
    /// +/-25% jitter.
    fn backoff_link(&mut self, link: &mut dyn CloudLink) {
        link.close();
        self.conn = Conn::Disconnected;
        self.negotiated_version = 0;
        self.connect_deadline = None;
        self.auth_deadline = None;
        self.flush_deadline = None;
        self.liveness_deadline = None;
        let delay = jittered_delay(self.retry_ms, self.backoff_attempt);
        self.next_attempt_at = self.now.saturating_add(delay);
        self.retry_ms = self
            .retry_ms
            .saturating_mul(2)
            .min(self.cfg.reconnect_max_ms);
        self.backoff_attempt = self.backoff_attempt.saturating_add(1);
    }

    fn send_auth(&mut self, link: &mut dyn CloudLink) {
        let auth = protocol::auth(
            &self.cfg.identifier,
            &self.cfg.token,
            &self.cfg.client_version,
            self.protocol_version,
            self.frame_timestamp_ms(),
        );
        match link.send(Frame::Text(auth)) {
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
        if !self.cfg.endpoint_ready() {
            self.conn = Conn::Disconnected;
            self.next_attempt_at = u64::MAX;
            return;
        }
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
    /// ladder, the liveness watchdog, the periodic drift-guard snapshot, the
    /// keepalive and the debounced flush.
    pub fn advance_to(&mut self, now: u64, bus: &mut impl Bus, link: &mut dyn CloudLink) {
        self.now = now;
        self.tick_history(now, bus);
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
        if self.conn == Conn::Disconnected
            && self.cfg.endpoint_ready()
            && now >= self.next_attempt_at
        {
            self.try_connect(link);
        }
        // Liveness is evaluated in `pump` after draining readable frames so a
        // ping already waiting on the socket can refresh the deadline first.
        // Offline periodic snapshots are discarded; only a connected service
        // sends the periodic drift-guard flush.
        if let Some(t) = self.next_periodic_at {
            if now >= t {
                self.next_periodic_at = Some(now + self.cfg.transmit_ms);
                if self.conn == Conn::Connected {
                    self.flush(bus, link, false);
                }
            }
        }
        if self.conn != Conn::Connected {
            return;
        }
        self.reset_backoff_if_stable();
        if let Some(t) = self.next_keepalive_at {
            if now >= t {
                let sent = if self.negotiated_version == 1 {
                    let frame = protocol::keepalive_binary(self.frame_timestamp_ms());
                    self.send(link, Frame::Binary(frame))
                } else {
                    let frame = protocol::keepalive(self.frame_timestamp_ms());
                    self.send(link, Frame::Text(frame))
                };
                match sent {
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
        self.send_pending_history(bus, link);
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

    /// One telemetry flush. Offline flushes discard the snapshot: a fresh
    /// snapshot after authentication is authoritative. Connected, a full
    /// snapshot is sent when forced, on a baseline reset, or every
    /// `full_resync_every` flushes, otherwise a delta. A `vehicle.state` change
    /// is an ordinary delta field.
    fn flush(&mut self, bus: &mut impl Bus, link: &mut dyn CloudLink, force_full: bool) {
        if self.conn != Conn::Connected {
            self.sent_flat = None;
            return;
        }
        let st = self.collect(bus);
        let flat = flat_quantized(&st);
        let full = force_full
            || self.sent_flat.is_none()
            || self.flushes_since_full >= self.cfg.full_resync_every;
        if full {
            if let Err(e) = self.send_state(link, &st) {
                self.on_disconnect(bus, link, &e.to_string());
                return;
            }
            self.sent_flat = Some(flat);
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
        if let Err(e) = self.send_delta(link, &nest(&changed), &removed) {
            self.on_disconnect(bus, link, &e.to_string());
            return;
        }
        self.sent_flat = Some(flat);
        self.flushes_since_full += 1;
        note!(self, "delta-sent:{}", changed.len() + removed.len());
    }

    /// Poll the bus: arm a priority flush for a changed field when connected,
    /// and detect/queue state-derived events regardless of connection state.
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
        self.observe_history(bus, &st);
        self.detect_events(&st);
        if self.force_retry {
            self.force_retry = false;
            if self.conn != Conn::Connected && self.cfg.endpoint_ready() {
                self.next_attempt_at = self.now;
                self.try_connect(link);
            }
        }
        // Events flow as soon as they are detected; the queue holds them until
        // the server acknowledges their ids.
        self.flush_events(bus, link);
    }

    /// State-change event detectors. Every detector emits a flat `data` payload
    /// and only fires after the baseline has been seeded, so a cold start emits
    /// no event.
    fn detect_events(&mut self, st: &Json) {
        if let Some((_, v)) = self.change(st, "internet", "status") {
            let is_connected = v == "connected";
            if is_connected && self.conn != Conn::Connected {
                self.force_retry = true;
            }
            let name = if is_connected {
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

    fn allocate_event_id(&mut self) -> u64 {
        let id = self.next_event_id.max(1);
        self.next_event_id = id.saturating_add(1).min(i64::MAX as u64);
        id
    }

    fn emit(&mut self, name: &str, data: Json) {
        let id = self.allocate_event_id();
        note!(self, "event:{name}");
        // Keep the newest events when the bounded queue overflows.
        let cap = self.cfg.buffer_max.clamp(1, 1000);
        if self.event_buffer.len() >= cap {
            self.event_buffer.remove(0);
        }
        self.event_buffer.push(PendingEvent {
            id,
            name: name.to_string(),
            data,
            ts_ms: self.frame_timestamp_ms(),
        });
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

    /// Send queued events. Version 1 batches unacknowledged events into one
    /// binary frame and keeps them until the server ACKs; version 0 keeps the
    /// legacy fire-and-forget JSON event frames.
    fn flush_events(&mut self, bus: &mut impl Bus, link: &mut dyn CloudLink) {
        if self.conn != Conn::Connected {
            return;
        }
        if self.negotiated_version != 1 {
            while let Some(event) = self.event_buffer.first().cloned() {
                let frame = protocol::event(&event.name, event.data, event.ts_ms);
                if let Err(e) = self.send(link, Frame::Text(frame)) {
                    log::warn!("cloud event send failed; retaining buffered events");
                    note!(self, "event-send-failed:{e}");
                    self.on_disconnect(bus, link, &e.to_string());
                    return;
                }
                self.event_buffer.remove(0);
                self.stats.events_sent = self.stats.events_sent.saturating_add(1);
            }
            return;
        }
        loop {
            let mut pending: Vec<codec::Event> = Vec::new();
            let mut est_bytes = 64usize;
            for event in self
                .event_buffer
                .iter()
                .filter(|event| event.id > self.event_sent_up_to)
            {
                let fields = protocol::json_to_fields(&event.data);
                let item_bytes = event.name.len()
                    + 32
                    + fields
                        .iter()
                        .map(|field| field.key.len() + field.value.len() + 8)
                        .sum::<usize>();
                if !pending.is_empty()
                    && (pending.len() >= MAX_EVENT_BATCH_EVENTS
                        || est_bytes.saturating_add(item_bytes) > MAX_EVENT_BATCH_BYTES)
                {
                    break;
                }
                est_bytes = est_bytes.saturating_add(item_bytes);
                pending.push(codec::Event {
                    id: event.id,
                    name: event.name.clone(),
                    data: fields,
                    ts_ms: event.ts_ms,
                });
                if pending.len() >= MAX_EVENT_BATCH_EVENTS {
                    break;
                }
            }
            let Some(last) = pending.last() else {
                return;
            };
            let last_id = last.id;
            let count = pending.len();
            let frame = protocol::event_batch_binary(&pending, self.frame_timestamp_ms());
            if let Err(e) = self.send(link, Frame::Binary(frame)) {
                log::warn!("cloud event batch send failed; retaining unacknowledged events");
                note!(self, "event-send-failed:{e}");
                self.on_disconnect(bus, link, &e.to_string());
                return;
            }
            self.event_sent_up_to = last_id;
            self.stats.events_sent = self.stats.events_sent.saturating_add(count as u32);
            note!(self, "event-batch-sent:{count}");
            if link.wants_flush() {
                return;
            }
        }
    }

    /// Prune acknowledged events; events above a partial ACK stay queued and
    /// become eligible to resend so a gap can never be pruned unprocessed.
    fn ack_events(&mut self, ack: u64) {
        let before = self.event_buffer.len();
        self.event_buffer.retain(|event| event.id > ack);
        self.event_sent_up_to = self.event_sent_up_to.min(ack);
        note!(
            self,
            "event-ack:{ack} pruned={}",
            before - self.event_buffer.len()
        );
    }

    // ---------------------------------------------------------------- history

    fn observe_history(&mut self, bus: &mut impl Bus, st: &Json) {
        let Some(history) = self.history.as_ref() else {
            return;
        };
        // `collect` cloudifies hop-on states for the wire, but the history
        // record keeps the real vehicle state enum and raw transition string.
        let raw_state = bus
            .state_get(StateKey::Vehicle)
            .ok()
            .and_then(|hash| hash.get("state").map(ToString::to_string))
            .unwrap_or_default();
        if history.sample_due(self.now, &raw_state).is_none() {
            return;
        }
        let clock_trusted = bus
            .state_get(StateKey::Clock)
            .ok()
            .map(|hash| {
                let source = hash.get("source").map(ToString::to_string);
                let synced_at = hash.get("synced-at").map(ToString::to_string);
                history::clock_trusted(source.as_deref(), synced_at.as_deref())
            })
            .unwrap_or(false)
            || st
                .get("gps")
                .and_then(|gps| gps.get("active"))
                .and_then(Json::as_str)
                == Some("true");
        let wall_ms = self.wall_ms.unwrap_or(self.now) as i64;
        let boottime_ms = self.boottime_ms;
        let sample = HistorySample::from_collected(st, clock_trusted, wall_ms, boottime_ms);
        if let Some(history) = self.history.as_mut() {
            if let Err(e) =
                history.record_sample(self.now, &raw_state, sample, wall_ms, boottime_ms)
            {
                log::warn!("history record failed: {e}");
            }
        }
    }

    fn tick_history(&mut self, now: u64, bus: &mut impl Bus) {
        let due = self
            .history
            .as_ref()
            .and_then(History::next_deadline)
            .is_some_and(|deadline| now >= deadline);
        if !due {
            return;
        }
        let st = self.collect(bus);
        self.observe_history(bus, &st);
        if let Some(history) = self.history.as_mut() {
            if history.flush_due(now) {
                if let Err(e) = history.flush(now) {
                    log::warn!("history periodic flush failed: {e}");
                }
            }
        }
    }

    fn send_pending_history(&mut self, bus: &mut impl Bus, link: &mut dyn CloudLink) {
        if self.conn != Conn::Connected || self.negotiated_version != 1 {
            return;
        }
        let Some(history) = self.history.as_ref() else {
            return;
        };
        let head = history.head();
        let mut cursor = self
            .history_sent_cursor
            .unwrap_or_else(|| history.cloud_ack());
        let now = self.now;
        while cursor < head {
            if link.wants_flush() {
                break;
            }
            let page = {
                let Some(history) = self.history.as_mut() else {
                    return;
                };
                match history.read_page(cursor, 128, now) {
                    Ok(page) => page,
                    Err(e) => {
                        log::warn!("history cloud read failed: {e}");
                        return;
                    }
                }
            };
            let start = page.cursor;
            if page.records.is_empty() {
                cursor = page.head.max(start);
                break;
            }
            let count = page.records.len() / history::RECORD_LEN;
            let ts = self.frame_timestamp_ms();
            let frame = protocol::history_batch_binary(start, &page.records, ts);
            match self.send(link, Frame::Binary(frame)) {
                Ok(()) => {
                    cursor = page.next;
                    self.history_sent_cursor = Some(cursor);
                    note!(self, "history-batch-sent:{count}");
                }
                Err(e) => {
                    self.on_disconnect(bus, link, &e.to_string());
                    return;
                }
            }
        }
        self.history_sent_cursor = Some(cursor);
    }

    // ------------------------------------------------------------ bus RPCs

    fn drain_bus_rpcs(&mut self, bus: &mut impl Bus) {
        loop {
            match bus.try_next_invoke() {
                Ok(Some(invoke)) => {
                    let (payload, error) =
                        match self.handle_bus_rpc(&invoke.method, &invoke.payload) {
                            Ok(reply) => (reply, String::new()),
                            Err(error) => (Vec::new(), error),
                        };
                    if let Err(e) = bus.rpc_reply(invoke.call_id, &payload, &error) {
                        log::debug!("telemetry rpc reply for {} failed: {e}", invoke.method);
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    if !e.is_idle() {
                        log::debug!("telemetry rpc poll stopped: {e}");
                    }
                    break;
                }
            }
        }
    }

    fn handle_bus_rpc(&mut self, method: &str, payload: &[u8]) -> Result<Vec<u8>, String> {
        let now = self.now;
        match method {
            history::RPC_STATUS => {
                let history = self
                    .history
                    .as_mut()
                    .ok_or_else(|| "history unavailable".to_string())?;
                history
                    .flush(now)
                    .map_err(|e| format!("history flush failed: {e}"))?;
                Ok(history::encode_status(&history.status()))
            }
            history::RPC_READ => {
                let (cursor, limit) = history::decode_read_request(payload)?;
                if limit > history::BLE_READ_LIMIT_MAX {
                    return Err(format!(
                        "history read limit {limit} exceeds {}",
                        history::BLE_READ_LIMIT_MAX
                    ));
                }
                let history = self
                    .history
                    .as_mut()
                    .ok_or_else(|| "history unavailable".to_string())?;
                let page = history
                    .read_page(cursor, limit, now)
                    .map_err(|e| format!("history read failed: {e}"))?;
                Ok(history::encode_read_response(&page))
            }
            history::RPC_ACK => {
                let cursor = history::decode_cursor(payload)?;
                let history = self
                    .history
                    .as_mut()
                    .ok_or_else(|| "history unavailable".to_string())?;
                history
                    .ack_phone(cursor, now)
                    .map_err(|e| format!("history ack failed: {e}"))?;
                Ok(Vec::new())
            }
            history::RPC_FLUSH => {
                let history = self
                    .history
                    .as_mut()
                    .ok_or_else(|| "history unavailable".to_string())?;
                history
                    .flush(now)
                    .map_err(|e| format!("history flush failed: {e}"))?;
                Ok(Vec::new())
            }
            _ => Err(format!("unknown method {method}")),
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
        params: &Json,
    ) {
        note!(self, "command:{command}");
        match command {
            "ping" => {
                self.respond(bus, link, request_id, "success", None, None);
            }
            "get_state" => {
                let st = self.collect(bus);
                if let Err(e) = self.send_state(link, &st) {
                    self.on_disconnect(bus, link, &e.to_string());
                    return;
                }
                self.respond(bus, link, request_id, "success", None, None);
            }
            "alarm_enable" | "alarm_disable" => {
                let value = if command == "alarm_enable" {
                    "true"
                } else {
                    "false"
                };
                let fields = [("alarm.enabled".to_string(), Val::Text(value.to_string()))];
                match bus.state_push(StateKey::Settings, &fields) {
                    Ok(_) => self.respond(bus, link, request_id, "success", None, None),
                    Err(e) => {
                        self.respond(bus, link, request_id, "failed", Some(&e.to_string()), None)
                    }
                }
            }
            "setting_set" => {
                let result = cmd_setting_set(bus, params);
                self.respond_result(bus, link, request_id, result);
            }
            "sleep_schedule_set" => {
                let result = cmd_sleep_schedule_set(bus, params);
                self.respond_result(bus, link, request_id, result);
            }
            "set_destination" => {
                let result = cmd_set_destination(bus, params);
                self.respond_result(bus, link, request_id, result);
            }
            "clear_destination" => {
                let result = cmd_clear_destination(bus, params);
                self.respond_result(bus, link, request_id, result);
            }
            "save_place" => {
                let result = cmd_save_place(bus, params);
                self.respond_result(bus, link, request_id, result);
            }
            "delete_place" => {
                let result = cmd_delete_place(bus, params);
                self.respond_result(bus, link, request_id, result);
            }
            "create_guest_pass" => {
                let result = cmd_create_guest_pass(bus, params);
                self.respond_result(bus, link, request_id, result);
            }
            "revoke_guest_pass" => {
                let result = cmd_revoke_guest_pass(bus, params);
                self.respond_result(bus, link, request_id, result);
            }
            "keycard_add" => {
                let result = cmd_keycard(bus, params, "add");
                self.respond_result(bus, link, request_id, result);
            }
            "keycard_remove" => {
                let result = cmd_keycard(bus, params, "remove");
                self.respond_result(bus, link, request_id, result);
            }
            "keycard_label_set" => {
                let result = cmd_keycard_label_set(bus, params);
                self.respond_result(bus, link, request_id, result);
            }
            other => match bus::command_target(other) {
                Some((queue, payload)) => match bus.queue_send(queue, payload.as_bytes()) {
                    Ok(()) => self.respond(bus, link, request_id, "success", None, None),
                    Err(e) => {
                        self.respond(bus, link, request_id, "failed", Some(&e.to_string()), None)
                    }
                },
                None => self.respond(
                    bus,
                    link,
                    request_id,
                    "failed",
                    Some("command not supported"),
                    None,
                ),
            },
        }
    }

    fn respond_result(
        &mut self,
        bus: &mut impl Bus,
        link: &mut dyn CloudLink,
        request_id: &str,
        result: Result<Option<Json>, String>,
    ) {
        match result {
            Ok(data) => self.respond(bus, link, request_id, "success", None, data.as_ref()),
            Err(error) => self.respond(bus, link, request_id, "failed", Some(&error), None),
        }
    }

    fn respond(
        &mut self,
        bus: &mut impl Bus,
        link: &mut dyn CloudLink,
        request_id: &str,
        status: &str,
        error: Option<&str>,
        data: Option<&Json>,
    ) {
        if let Err(e) = self.send_command_response(link, request_id, status, error, data) {
            self.on_disconnect(bus, link, &e.to_string());
        }
    }

    fn send_command_response(
        &mut self,
        link: &mut dyn CloudLink,
        request_id: &str,
        status: &str,
        error: Option<&str>,
        data: Option<&Json>,
    ) -> Result<(), crate::device::LinkError> {
        let ts = self.frame_timestamp_ms();
        if self.negotiated_version == 1 {
            let frame = protocol::command_response_binary(request_id, status, error, data, ts);
            self.send(link, Frame::Binary(frame))
        } else {
            let frame = protocol::command_response(request_id, status, error, data, ts);
            self.send(link, Frame::Text(frame))
        }
    }

    fn send_state(
        &mut self,
        link: &mut dyn CloudLink,
        data: &Json,
    ) -> Result<(), crate::device::LinkError> {
        let ts = self.frame_timestamp_ms();
        if self.negotiated_version == 1 {
            let frame = protocol::state_binary(data, ts);
            self.send(link, Frame::Binary(frame))
        } else {
            let frame = protocol::state(data.clone(), ts);
            self.send(link, Frame::Text(frame))
        }
    }

    fn send_delta(
        &mut self,
        link: &mut dyn CloudLink,
        changes: &Json,
        removed: &[String],
    ) -> Result<(), crate::device::LinkError> {
        let ts = self.frame_timestamp_ms();
        if self.negotiated_version == 1 {
            let frame = protocol::telemetry_delta_binary(changes, removed, ts);
            self.send(link, Frame::Binary(frame))
        } else {
            let frame = protocol::telemetry_delta(changes.clone(), removed, ts);
            self.send(link, Frame::Text(frame))
        }
    }

    // ---------------------------------------------------------------- plumbing

    fn send(
        &mut self,
        link: &mut dyn CloudLink,
        frame: Frame,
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

const NAV_DEST_SET: &str = "navigation.destination.set";
const NAV_DEST_CLEAR: &str = "navigation.destination.clear";
const DEST_SAVE: &str = "settings:destinations.destination.save";
const DEST_DELETE: &str = "settings:destinations.destination.delete";
const GUEST_PASS_CREATE: &str = "cloud.guest_pass.create";
const GUEST_PASS_REVOKE: &str = "cloud.guest_pass.revoke";
const RPC_DEADLINE_MS: u64 = 3_000;

fn rpc_json(
    bus: &mut impl Bus,
    method: &str,
    body: &Json,
    deadline_ms: u64,
) -> Result<Vec<u8>, String> {
    let payload = serde_json::to_vec(body).map_err(|e| e.to_string())?;
    bus.rpc_call(method, &payload, deadline_ms)
        .map_err(|e| e.to_string())
}

fn cmd_setting_set(bus: &mut impl Bus, params: &Json) -> Result<Option<Json>, String> {
    let key = params
        .get("key")
        .and_then(Json::as_str)
        .ok_or_else(|| "invalid key".to_string())?;
    let value = params
        .get("value")
        .and_then(Json::as_str)
        .ok_or_else(|| "invalid value".to_string())?;
    if !bus::remote_setting_writable(key) {
        return Err("setting not writable".to_string());
    }
    bus.state_push(
        StateKey::Settings,
        &[(key.to_string(), Val::Text(value.to_string()))],
    )
    .map_err(|e| e.to_string())?;
    Ok(None)
}

fn valid_cron(cron: &str) -> bool {
    let fields: Vec<&str> = cron.split_whitespace().collect();
    if fields.len() != 5 || fields[2] != "*" || fields[3] != "*" {
        return false;
    }
    let bounded = |value: &str, max: u32| -> bool {
        !value.is_empty()
            && value.bytes().all(|b| b.is_ascii_digit())
            && value
                .parse::<u32>()
                .ok()
                .is_some_and(|number| number <= max)
    };
    if !bounded(fields[0], 59) || !bounded(fields[1], 23) {
        return false;
    }
    fields[4] == "*" || (!fields[4].is_empty() && fields[4].split(',').all(|day| bounded(day, 6)))
}

fn cmd_sleep_schedule_set(bus: &mut impl Bus, params: &Json) -> Result<Option<Json>, String> {
    let enabled = params
        .get("enabled")
        .and_then(Json::as_bool)
        .ok_or_else(|| "invalid enabled".to_string())?;
    let cron = params
        .get("cron")
        .and_then(Json::as_str)
        .ok_or_else(|| "invalid cron".to_string())?;
    if !valid_cron(cron) {
        return Err("invalid cron".to_string());
    }
    let duration = params
        .get("duration")
        .and_then(Json::as_str)
        .ok_or_else(|| "invalid duration".to_string())?;
    if duration.trim().is_empty() {
        return Err("invalid duration".to_string());
    }
    bus.state_push(
        StateKey::Settings,
        &[
            (
                "pm.scheduled-hibernate-enabled".to_string(),
                Val::Text(if enabled { "true" } else { "false" }.to_string()),
            ),
            (
                "pm.scheduled-hibernate-cron".to_string(),
                Val::Text(cron.to_string()),
            ),
            (
                "pm.scheduled-hibernate-duration".to_string(),
                Val::Text(duration.to_string()),
            ),
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(None)
}

fn parse_coords(params: &Json) -> Result<(f64, f64), String> {
    let lat = params
        .get("lat")
        .and_then(Json::as_f64)
        .ok_or_else(|| "invalid lat".to_string())?;
    let lon = params
        .get("lon")
        .and_then(Json::as_f64)
        .ok_or_else(|| "invalid lon".to_string())?;
    if !lat.is_finite() || !(-90.0..=90.0).contains(&lat) {
        return Err("invalid lat".to_string());
    }
    if !lon.is_finite() || !(-180.0..=180.0).contains(&lon) {
        return Err("invalid lon".to_string());
    }
    Ok((lat, lon))
}

fn parse_label(params: &Json, default: &str, max_chars: usize) -> Result<String, String> {
    let label = match params.get("label") {
        None | Some(Json::Null) => default.to_string(),
        Some(Json::String(value)) => value.clone(),
        Some(_) => return Err("invalid label".to_string()),
    };
    if label.chars().count() > max_chars {
        return Err("label too long".to_string());
    }
    Ok(label)
}

fn parse_guest_label(params: &Json) -> Result<String, String> {
    let label = match params.get("label") {
        None | Some(Json::Null) => "Guest Pass".to_string(),
        Some(Json::String(value)) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return Err("invalid label".to_string());
            }
            trimmed.to_string()
        }
        Some(_) => return Err("invalid label".to_string()),
    };
    if label.chars().count() > 80 {
        return Err("label too long".to_string());
    }
    Ok(label)
}

fn cmd_set_destination(bus: &mut impl Bus, params: &Json) -> Result<Option<Json>, String> {
    let (lat, lon) = parse_coords(params)?;
    let label = parse_label(params, "", 100)?;
    let body = Json::obj()
        .set("lat", Json::from(lat))
        .set("lon", Json::from(lon))
        .set("label", Json::str(label));
    rpc_json(bus, NAV_DEST_SET, &body, RPC_DEADLINE_MS)?;
    Ok(None)
}

fn cmd_clear_destination(bus: &mut impl Bus, params: &Json) -> Result<Option<Json>, String> {
    if !params.is_object() {
        return Err("invalid params".to_string());
    }
    rpc_json(bus, NAV_DEST_CLEAR, &Json::obj(), RPC_DEADLINE_MS)?;
    Ok(None)
}

fn cmd_save_place(bus: &mut impl Bus, params: &Json) -> Result<Option<Json>, String> {
    let (lat, lon) = parse_coords(params)?;
    let label = parse_label(params, "", 80)?;
    let body = Json::obj()
        .set("latitude", Json::from(lat))
        .set("longitude", Json::from(lon))
        .set("label", Json::str(label));
    rpc_json(bus, DEST_SAVE, &body, RPC_DEADLINE_MS)?;
    Ok(None)
}

fn cmd_delete_place(bus: &mut impl Bus, params: &Json) -> Result<Option<Json>, String> {
    let id = params
        .get("id")
        .and_then(Json::as_str)
        .ok_or_else(|| "invalid id".to_string())?;
    let settings = bus
        .state_get(StateKey::Settings)
        .map_err(|e| e.to_string())?;
    let slot = (0..30usize)
        .find(|slot| {
            let key = format!("dashboard.saved-locations.{slot}.uuid");
            settings
                .get(&key)
                .is_some_and(|value| value.to_string().eq_ignore_ascii_case(id))
        })
        .ok_or_else(|| "location not found".to_string())?;
    let body = Json::obj().set("id", Json::from(slot as u64));
    rpc_json(bus, DEST_DELETE, &body, RPC_DEADLINE_MS)?;
    Ok(None)
}

fn cmd_create_guest_pass(bus: &mut impl Bus, params: &Json) -> Result<Option<Json>, String> {
    let label = parse_guest_label(params)?;
    let scope = params
        .get("scope")
        .and_then(Json::as_u64)
        .ok_or_else(|| "invalid scope".to_string())?;
    if scope == 0 || scope & !0x6 != 0 || scope > u16::MAX as u64 {
        return Err("invalid scope".to_string());
    }
    let ttl_s = params
        .get("ttl_s")
        .and_then(Json::as_u64)
        .ok_or_else(|| "invalid ttl_s".to_string())?;
    if !(60..=2_592_000).contains(&ttl_s) {
        return Err("invalid ttl_s".to_string());
    }
    let body = Json::obj()
        .set("scope", Json::from(scope))
        .set("ttl_s", Json::from(ttl_s))
        .set("label", Json::str(label));
    let reply = rpc_json(bus, GUEST_PASS_CREATE, &body, 5_000)?;
    let data: Json =
        serde_json::from_slice(&reply).map_err(|_| "invalid guest pass response".to_string())?;
    if !data.is_object() || data.get("grant").is_none() || data.get("code").is_none() {
        return Err("invalid guest pass response".to_string());
    }
    Ok(Some(data))
}

fn cmd_revoke_guest_pass(bus: &mut impl Bus, params: &Json) -> Result<Option<Json>, String> {
    let id = params
        .get("id")
        .and_then(Json::as_str)
        .ok_or_else(|| "invalid id".to_string())?;
    if id.len() != 16 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid id".to_string());
    }
    let body = Json::obj().set("id", Json::str(id.to_ascii_lowercase()));
    rpc_json(bus, GUEST_PASS_REVOKE, &body, 5_000)?;
    Ok(None)
}

fn normalize_keycard_uid(raw: &str) -> Result<String, String> {
    let uid: String = raw
        .chars()
        .filter(|c| !matches!(c, ':' | '-' | '.' | ' '))
        .collect::<String>()
        .to_ascii_uppercase();
    if uid.len() < 2
        || uid.len() > 20
        || !uid.len().is_multiple_of(2)
        || !uid.bytes().all(|b| b.is_ascii_hexdigit())
        || uid == "NONE"
    {
        return Err("invalid uid".to_string());
    }
    Ok(uid)
}

fn parse_keycard_label(params: &Json) -> Result<Option<String>, String> {
    let Some(value) = params.get("label") else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let raw = value
        .as_str()
        .ok_or_else(|| "invalid label".to_string())?
        .trim();
    if raw.chars().count() > 60 || raw.chars().any(|c| c.is_control()) {
        return Err("invalid label".to_string());
    }
    Ok(Some(raw.to_string()))
}

fn read_keycard_labels(bus: &mut impl Bus) -> Result<serde_json::Map<String, Json>, String> {
    let settings = bus
        .state_get(StateKey::Settings)
        .map_err(|e| e.to_string())?;
    let raw = settings
        .get("keycard.labels")
        .map(|value| value.to_string())
        .unwrap_or_default();
    if raw.trim().is_empty() {
        return Ok(serde_json::Map::new());
    }
    match serde_json::from_str::<Json>(&raw) {
        Ok(Json::Object(map)) => Ok(map),
        _ => Ok(serde_json::Map::new()),
    }
}

fn write_keycard_labels(
    bus: &mut impl Bus,
    labels: serde_json::Map<String, Json>,
) -> Result<(), String> {
    let normalized: serde_json::Map<String, Json> = labels
        .into_iter()
        .filter_map(|(uid, value)| {
            let uid = normalize_keycard_uid(&uid).ok()?;
            let label = value.as_str()?.trim();
            (!label.is_empty()).then(|| (uid, Json::str(label)))
        })
        .collect();
    let encoded = serde_json::to_string(&Json::Object(normalized)).map_err(|e| e.to_string())?;
    bus.state_push(
        StateKey::Settings,
        &[("keycard.labels".to_string(), Val::Text(encoded))],
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

fn keycard_authorized(bus: &mut impl Bus, uid: &str) -> Result<bool, String> {
    let settings = bus
        .state_get(StateKey::Settings)
        .map_err(|e| e.to_string())?;
    let raw = settings
        .get("keycard.authorized")
        .map(|value| value.to_string())
        .unwrap_or_default();
    Ok(raw
        .split(',')
        .map(|entry| entry.trim().to_ascii_uppercase())
        .any(|entry| entry == uid))
}

fn set_keycard_label(bus: &mut impl Bus, uid: &str, label: Option<&str>) -> Result<(), String> {
    let mut labels = read_keycard_labels(bus)?;
    match label.map(str::trim).filter(|value| !value.is_empty()) {
        Some(name) => {
            labels.insert(uid.to_string(), Json::str(name));
        }
        None => {
            labels.remove(uid);
        }
    }
    write_keycard_labels(bus, labels)
}

fn cmd_keycard(bus: &mut impl Bus, params: &Json, verb: &str) -> Result<Option<Json>, String> {
    let raw = params
        .get("uid")
        .and_then(Json::as_str)
        .ok_or_else(|| "invalid uid".to_string())?;
    let uid = normalize_keycard_uid(raw)?;
    let label = parse_keycard_label(params)?;
    let payload = format!("{verb}:{uid}");
    bus.queue_send("scooter:keycard", payload.as_bytes())
        .map_err(|e| e.to_string())?;
    match verb {
        "add" => {
            if let Some(name) = label.as_deref() {
                set_keycard_label(bus, &uid, Some(name))?;
            }
        }
        "remove" => {
            set_keycard_label(bus, &uid, None)?;
        }
        _ => {}
    }
    Ok(None)
}

fn cmd_keycard_label_set(bus: &mut impl Bus, params: &Json) -> Result<Option<Json>, String> {
    let raw = params
        .get("uid")
        .and_then(Json::as_str)
        .ok_or_else(|| "invalid uid".to_string())?;
    let uid = normalize_keycard_uid(raw)?;
    let label = parse_keycard_label(params)?;
    if !keycard_authorized(bus, &uid)? {
        return Err("keycard not found".to_string());
    }
    set_keycard_label(bus, &uid, label.as_deref())?;
    Ok(None)
}

/// Deterministic reconnect jitter within +/-25% of `base`, varying with the
/// attempt number so repeated failures do not synchronize across vehicles.
fn jittered_delay(base: u64, attempt: u32) -> u64 {
    if base == 0 {
        return 0;
    }
    let mut x = base
        ^ (attempt as u64)
            .wrapping_add(1)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    let span = base / 4;
    if span == 0 {
        return base;
    }
    let offset = x % (span.saturating_mul(2).saturating_add(1));
    base.saturating_sub(span).saturating_add(offset)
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

#[cfg(test)]
#[path = "../tests/unit/service.rs"]
mod tests;
