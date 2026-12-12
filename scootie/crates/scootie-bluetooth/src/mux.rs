//! The BLE tunnel mux.
//!
//! One ATT write/notification carries exactly one fragment. This module is
//! symmetric: [`Mux::send`] fragments a reliable message and emits it under the
//! 4-message/8-credit windows, [`Mux::ingest`] reassembles up to four
//! interleaved messages per channel, ACKs what it delivers and returns credits
//! in batches. LINK frames are binary and stateless.

use std::collections::{BTreeMap, VecDeque};

use crate::consts::*;

/// The fixed fragment header: channel, flags, msg_id, frag_idx.
pub const FRAG_HEADER: usize = 6;
/// The largest fragment payload an ATT-247 link can carry.
pub const MAX_FRAGMENT: u16 = 244;
/// Fragment payload before the first `MTU_CHANGED` (MTU 23).
pub const DEFAULT_MAX_FRAGMENT: u16 = 20;
/// An assembled message is capped here.
pub const MESSAGE_MAX: usize = 8192;
/// CTRL messages have their own, smaller cap.
pub const CTRL_MAX: usize = 2048;
/// Unacked messages a reliable channel may keep in flight.
pub const WINDOW_MESSAGES: u16 = 4;
/// Fragment credits per channel and direction.
pub const FRAGMENT_CREDITS: u16 = 8;
/// Credits are returned in batches of at least this many.
pub const WINDOW_BATCH: u16 = 4;
/// Retransmit a reliable message after this long without an ACK.
pub const RETRANSMIT_MS: u64 = 500;
/// Transmissions before the session times out (6 × 500 ms = 3 s).
pub const MAX_ATTEMPTS: u8 = 6;
/// TELEM messages must fit one fragment: MTU ≥ 99 gives `max_fragment ≥ 96`.
pub const TELEM_MIN_FRAGMENT: u16 = 96;
/// The iMX pings every 5 s on LINK.
pub const PING_PERIOD_MS: u64 = 5_000;
/// Fifteen seconds of silence ends the session.
pub const SILENCE_TIMEOUT_MS: u64 = 15_000;

/// `max_fragment = min(mtu - 3, 244)`.
pub fn max_fragment(mtu: u16) -> u16 {
    mtu.saturating_sub(3).min(MAX_FRAGMENT)
}

/// A reliable channel is CTRL, BULK or OTA.
pub fn is_reliable(channel: u8) -> bool {
    matches!(channel, CH_CTRL | CH_BULK | CH_OTA)
}

/// The per-channel message cap.
pub fn message_cap(channel: u8) -> usize {
    if channel == CH_CTRL {
        CTRL_MAX
    } else {
        MESSAGE_MAX
    }
}

/// A decoded fragment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fragment {
    pub channel: u8,
    pub flags: u8,
    pub msg_id: u16,
    pub frag_idx: u16,
    pub payload: Vec<u8>,
}

impl Fragment {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(FRAG_HEADER + self.payload.len());
        out.push(self.channel);
        out.push(self.flags);
        out.extend_from_slice(&self.msg_id.to_le_bytes());
        out.extend_from_slice(&self.frag_idx.to_le_bytes());
        out.extend_from_slice(&self.payload);
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Fragment, MuxError> {
        if bytes.len() < FRAG_HEADER {
            return Err(MuxError::Truncated);
        }
        if bytes[0] > CH_OTA {
            return Err(MuxError::BadChannel(bytes[0]));
        }
        if bytes[1] & !(FRAG_FIRST | FRAG_LAST) != 0 {
            return Err(MuxError::BadFlags(bytes[1]));
        }
        Ok(Fragment {
            channel: bytes[0],
            flags: bytes[1],
            msg_id: u16::from_le_bytes([bytes[2], bytes[3]]),
            frag_idx: u16::from_le_bytes([bytes[4], bytes[5]]),
            payload: bytes[FRAG_HEADER..].to_vec(),
        })
    }
}

/// A LINK-channel frame. Binary, never CBOR.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkFrame {
    Ack {
        channel: u8,
        msg_id: u16,
    },
    Window {
        channel: u8,
        credits: u16,
    },
    Ping {
        nonce: u16,
    },
    Pong {
        nonce: u16,
    },
    Error {
        code: u8,
        channel: u8,
        msg_id: u16,
    },
    HostUnavailable {
        reason: u8,
    },
    Drop {
        channel: u8,
        msg_id: u16,
        reason: u8,
    },
}

impl LinkFrame {
    pub fn encode(&self) -> Vec<u8> {
        match self {
            LinkFrame::Ack { channel, msg_id } => {
                let mut v = vec![LINK_KIND_ACK, *channel];
                v.extend_from_slice(&msg_id.to_le_bytes());
                v
            }
            LinkFrame::Window { channel, credits } => {
                let mut v = vec![LINK_KIND_WINDOW, *channel];
                v.extend_from_slice(&credits.to_le_bytes());
                v
            }
            LinkFrame::Ping { nonce } => {
                let mut v = vec![LINK_KIND_PING];
                v.extend_from_slice(&nonce.to_le_bytes());
                v
            }
            LinkFrame::Pong { nonce } => {
                let mut v = vec![LINK_KIND_PONG];
                v.extend_from_slice(&nonce.to_le_bytes());
                v
            }
            LinkFrame::Error {
                code,
                channel,
                msg_id,
            } => {
                let mut v = vec![LINK_KIND_ERROR, *code, *channel];
                v.extend_from_slice(&msg_id.to_le_bytes());
                v
            }
            LinkFrame::HostUnavailable { reason } => vec![LINK_KIND_HOST_UNAVAILABLE, *reason],
            LinkFrame::Drop {
                channel,
                msg_id,
                reason,
            } => {
                let mut v = vec![LINK_KIND_DROP, *channel];
                v.extend_from_slice(&msg_id.to_le_bytes());
                v.push(*reason);
                v
            }
        }
    }

    pub fn decode(payload: &[u8]) -> Result<LinkFrame, MuxError> {
        let kind = *payload.first().ok_or(MuxError::Truncated)?;
        let need = |n: usize| {
            if payload.len() == n {
                Ok(())
            } else {
                Err(MuxError::BadLinkFrame)
            }
        };
        Ok(match kind {
            LINK_KIND_ACK => {
                need(4)?;
                LinkFrame::Ack {
                    channel: payload[1],
                    msg_id: u16::from_le_bytes([payload[2], payload[3]]),
                }
            }
            LINK_KIND_WINDOW => {
                need(4)?;
                LinkFrame::Window {
                    channel: payload[1],
                    credits: u16::from_le_bytes([payload[2], payload[3]]),
                }
            }
            LINK_KIND_PING => {
                need(3)?;
                LinkFrame::Ping {
                    nonce: u16::from_le_bytes([payload[1], payload[2]]),
                }
            }
            LINK_KIND_PONG => {
                need(3)?;
                LinkFrame::Pong {
                    nonce: u16::from_le_bytes([payload[1], payload[2]]),
                }
            }
            LINK_KIND_ERROR => {
                need(5)?;
                LinkFrame::Error {
                    code: payload[1],
                    channel: payload[2],
                    msg_id: u16::from_le_bytes([payload[3], payload[4]]),
                }
            }
            LINK_KIND_HOST_UNAVAILABLE => {
                need(2)?;
                LinkFrame::HostUnavailable { reason: payload[1] }
            }
            LINK_KIND_DROP => {
                need(5)?;
                LinkFrame::Drop {
                    channel: payload[1],
                    msg_id: u16::from_le_bytes([payload[2], payload[3]]),
                    reason: payload[4],
                }
            }
            _ => return Err(MuxError::BadLinkFrame),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MuxError {
    Truncated,
    BadChannel(u8),
    BadFlags(u8),
    BadLinkFrame,
    UnknownChannel(u8),
    MessageTooLarge {
        channel: u8,
        len: usize,
    },
    /// The reliable channel's send backlog overflowed.
    BacklogFull,
}

impl std::fmt::Display for MuxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MuxError::Truncated => f.write_str("fragment shorter than its header"),
            MuxError::BadChannel(c) => write!(f, "unknown channel {c:#04x}"),
            MuxError::BadFlags(f2) => write!(f, "reserved fragment flag bits set: {f2:#04x}"),
            MuxError::BadLinkFrame => f.write_str("malformed LINK frame"),
            MuxError::UnknownChannel(c) => write!(f, "channel {c:#04x} is not reliable"),
            MuxError::MessageTooLarge { channel, len } => {
                write!(
                    f,
                    "channel {channel:#04x} message of {len} bytes is too large"
                )
            }
            MuxError::BacklogFull => f.write_str("reliable send backlog is full"),
        }
    }
}

impl std::error::Error for MuxError {}

/// What [`Mux::ingest`] produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Inbound {
    /// A complete message, in order and duplicate-free.
    Message { channel: u8, payload: Vec<u8> },
    /// A LINK frame the service must act on (PONG and drop reports are handled
    /// inside the mux, so only PING/ERROR/HOST_UNAVAILABLE/DROP surface).
    Link(LinkFrame),
    /// Six transmissions of one message went unanswered.
    Timeout { channel: u8, msg_id: u16 },
    /// Fifteen seconds of silence: the session is gone.
    Silence,
}

/// Who the peer is. A bond is ownership; guests redeem a grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Owner,
    Guest,
    Anonymous,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Owner => "owner",
            Role::Guest => "guest",
            Role::Anonymous => "anonymous",
        }
    }

    /// The on-wire role code: the tag byte of a remote command.
    pub fn code(self) -> u8 {
        match self {
            Role::Owner => 1,
            Role::Guest => 2,
            Role::Anonymous => 3,
        }
    }
}

/// The session state the tunnel carries. Owned by `service.rs`; `mux` reads the
/// path and MTU, `rpc` reads/writes role and scopes.
#[derive(Clone, Debug)]
pub struct Session {
    /// `PATH_OWNER` or `PATH_SHARE`.
    pub path: u8,
    pub role: Role,
    pub scopes: u16,
    pub scooter_id: String,
    pub peer: String,
    pub mtu: u16,
    /// Fresh per share session; `access.redeem` must echo a proof over it.
    pub challenge: Option<[u8; 32]>,
    pub hello_received: bool,
    /// When HELLO arrived, for the 30 s redeem window.
    pub hello_ms: u64,
    /// The grant id a successful redeem is acting under.
    pub grant: Option<[u8; 8]>,
    /// Failed `access.redeem` calls; the fifth ends the session.
    pub redeem_failures: scootie_access::FailureCounter,
}

impl Session {
    pub fn new(path: u8, scooter_id: impl Into<String>, mtu: u16) -> Session {
        Session {
            path,
            role: Role::Anonymous,
            scopes: 0,
            scooter_id: scooter_id.into(),
            peer: String::new(),
            mtu,
            challenge: None,
            hello_received: false,
            hello_ms: 0,
            grant: None,
            redeem_failures: scootie_access::FailureCounter::new(
                scootie_access::MAX_REDEEM_FAILURES,
            ),
        }
    }

    pub fn max_fragment(&self) -> u16 {
        max_fragment(self.mtu)
    }

    /// TELEM needs one whole message inside one fragment.
    pub fn telemetry_enabled(&self) -> bool {
        self.max_fragment() >= TELEM_MIN_FRAGMENT
    }

    pub fn has_scope(&self, scope: u16) -> bool {
        self.scopes & scope == scope
    }

    pub fn set_mtu(&mut self, mtu: u16) {
        self.mtu = mtu;
    }

    /// `DISCONNECTED`: every session-scoped thing is dropped.
    pub fn reset(&mut self) {
        self.role = Role::Anonymous;
        self.scopes = 0;
        self.hello_received = false;
        self.challenge = None;
        self.hello_ms = 0;
        self.grant = None;
        self.redeem_failures.reset();
    }

    /// The authority this session's requests carry. The session already
    /// holds Peer Manager's verdict — `Role::Owner` is only ever set by HELLO
    /// on an authenticated owner-path link — so no bond id is needed.
    pub fn principal(&self) -> scootie_access::Principal {
        use scootie_access::Role as AccessRole;
        let role = match self.role {
            Role::Owner => AccessRole::Owner,
            Role::Guest => AccessRole::Guest,
            Role::Anonymous => AccessRole::Anonymous,
        };
        match (self.path, self.role) {
            (PATH_OWNER, Role::Owner) => scootie_access::Principal::owner_path(),
            _ => scootie_access::Principal::share_path(role, self.scopes),
        }
    }
}

// ------------------------------------------------------------------ internals

#[derive(Default)]
struct TxMessage {
    msg_id: u16,
    data: Vec<u8>,
    frag_count: u16,
    next_frag: u16,
    attempts: u8,
    last_send_ms: u64,
}

struct Reliable {
    next_msg_id: u16,
    inflight: VecDeque<TxMessage>,
    backlog: VecDeque<Vec<u8>>,
    credits: u16,
}

impl Reliable {
    fn new() -> Reliable {
        Reliable {
            next_msg_id: 0,
            inflight: VecDeque::new(),
            backlog: VecDeque::new(),
            credits: FRAGMENT_CREDITS,
        }
    }
}

struct Reassembly {
    parts: BTreeMap<u16, Vec<u8>>,
    last_idx: Option<u16>,
    total: usize,
}

/// The tunnel mux. One per connection.
pub struct Mux {
    mtu: u16,
    out: VecDeque<Vec<u8>>,
    reliable: BTreeMap<u8, Reliable>,
    reassembly: BTreeMap<u8, Vec<(u16, Reassembly)>>,
    /// Complete messages held until the in-order neighbour arrives.
    ready: BTreeMap<u8, BTreeMap<u16, Vec<u8>>>,
    next_expected: BTreeMap<u8, u16>,
    credit_pending: BTreeMap<u8, u16>,
    telem_seq: u16,
    ping_nonce: u16,
    last_rx_ms: u64,
    last_ping_ms: u64,
    started: bool,
    dead: bool,
    /// A peer fragment named a msg_id outside the window.
    pub drops: Vec<(u8, u16)>,
}

impl Default for Mux {
    fn default() -> Self {
        Mux::new()
    }
}

impl Mux {
    pub fn new() -> Mux {
        Mux {
            mtu: 23,
            out: VecDeque::new(),
            reliable: BTreeMap::new(),
            reassembly: BTreeMap::new(),
            ready: BTreeMap::new(),
            next_expected: BTreeMap::new(),
            credit_pending: BTreeMap::new(),
            telem_seq: 0,
            ping_nonce: 0,
            last_rx_ms: 0,
            last_ping_ms: 0,
            started: false,
            dead: false,
            drops: Vec::new(),
        }
    }

    pub fn max_fragment(&self) -> u16 {
        max_fragment(self.mtu)
    }

    /// Number of reliable messages currently in flight or backlogged on `channel`.
    pub fn queued(&self, channel: u8) -> usize {
        self.reliable
            .get(&channel)
            .map(|rel| rel.inflight.len() + rel.backlog.len())
            .unwrap_or(0)
    }

    /// `CONNECTED`/`MTU_CHANGED`: the fragment size the service must respect.
    pub fn set_mtu(&mut self, mtu: u16) {
        self.mtu = mtu;
    }

    /// `TX_READY`: the tunnel becomes usable and both sides open their windows.
    pub fn on_tx_ready(&mut self, mtu: u16) {
        self.mtu = mtu;
        if self.started {
            return;
        }
        self.started = true;
        for channel in [CH_CTRL, CH_BULK, CH_OTA] {
            self.out.push_back(self.link_fragment(&LinkFrame::Window {
                channel,
                credits: FRAGMENT_CREDITS,
            }));
        }
    }

    /// `DISCONNECTED`: queues and sequence state cleared.
    pub fn on_disconnect(&mut self) {
        self.out.clear();
        self.reliable.clear();
        self.reassembly.clear();
        self.ready.clear();
        self.next_expected.clear();
        self.credit_pending.clear();
        self.telem_seq = 0;
        self.ping_nonce = 0;
        self.last_rx_ms = 0;
        self.last_ping_ms = 0;
        self.started = false;
        self.dead = false;
        self.drops.clear();
    }

    pub fn take_outbound(&mut self) -> Vec<Vec<u8>> {
        self.out.drain(..).collect()
    }

    /// Queue a reliable message. Split into fragments at flush time.
    pub fn send(&mut self, channel: u8, data: &[u8]) -> Result<(), MuxError> {
        if !is_reliable(channel) {
            return Err(MuxError::UnknownChannel(channel));
        }
        if data.len() > message_cap(channel) {
            return Err(MuxError::MessageTooLarge {
                channel,
                len: data.len(),
            });
        }
        let rel = self.reliable.entry(channel).or_insert_with(Reliable::new);
        if rel.inflight.len() < WINDOW_MESSAGES as usize {
            let msg_id = rel.next_msg_id;
            rel.next_msg_id = rel.next_msg_id.wrapping_add(1);
            rel.inflight.push_back(TxMessage {
                msg_id,
                data: data.to_vec(),
                frag_count: 0,
                next_frag: 0,
                attempts: 0,
                last_send_ms: 0,
            });
        } else {
            if rel.backlog.len() >= 16 {
                return Err(MuxError::BacklogFull);
            }
            rel.backlog.push_back(data.to_vec());
        }
        Ok(())
    }

    /// A TELEM message: one fragment, dropped entirely below MTU 99.
    pub fn send_telem(&mut self, payload: &[u8]) -> bool {
        let max = self.max_fragment();
        if max < TELEM_MIN_FRAGMENT || payload.len() + FRAG_HEADER > max as usize {
            return false;
        }
        let fragment = Fragment {
            channel: CH_TELEM,
            flags: FRAG_FIRST | FRAG_LAST,
            msg_id: self.telem_seq,
            frag_idx: 0,
            payload: payload.to_vec(),
        };
        self.telem_seq = self.telem_seq.wrapping_add(1);
        self.out.push_back(fragment.encode());
        true
    }

    pub fn send_link(&mut self, frame: &LinkFrame) {
        self.queue_link(frame.clone());
    }

    fn link_fragment(&self, frame: &LinkFrame) -> Vec<u8> {
        Fragment {
            channel: CH_LINK,
            flags: FRAG_FIRST | FRAG_LAST,
            msg_id: 0,
            frag_idx: 0,
            payload: frame.encode(),
        }
        .encode()
    }

    /// Emit whatever the credit/window state permits right now (the service
    /// calls this before draining `take_outbound`).
    pub fn flush(&mut self, now_ms: u64) {
        let mut events = Vec::new();
        self.flush_tx(now_ms, &mut events);
    }

    /// Emit whatever the credit/window state permits, and retransmit/keepalive
    /// on the clock.
    pub fn tick(&mut self, now_ms: u64) -> Vec<Inbound> {
        let mut events = Vec::new();
        if self.dead {
            return events;
        }
        self.flush_tx(now_ms, &mut events);
        // Keepalive: one PING per period once the tunnel is up.
        if self.started && now_ms.saturating_sub(self.last_ping_ms) >= PING_PERIOD_MS {
            self.last_ping_ms = now_ms;
            self.ping_nonce = self.ping_nonce.wrapping_add(1);
            let nonce = self.ping_nonce;
            self.send_link(&LinkFrame::Ping { nonce });
        }
        // Idle credit return.
        let idle: Vec<u8> = self
            .credit_pending
            .iter()
            .filter(|(_, pending)| **pending > 0)
            .map(|(channel, _)| *channel)
            .collect();
        for channel in idle {
            self.return_credits(channel);
        }
        if self.started
            && self.last_rx_ms != 0
            && now_ms.saturating_sub(self.last_rx_ms) >= SILENCE_TIMEOUT_MS
        {
            self.dead = true;
            events.push(Inbound::Silence);
        }
        events
    }

    /// The next moment [`Mux::tick`] has work: retransmit, ping, credit flush
    /// or the silence deadline.
    pub fn next_deadline(&self) -> Option<u64> {
        if !self.started || self.dead {
            return None;
        }
        let mut deadlines = Vec::new();
        for rel in self.reliable.values() {
            if let Some(msg) = rel.inflight.front() {
                if msg.attempts > 0 {
                    deadlines.push(msg.last_send_ms + RETRANSMIT_MS);
                }
            }
        }
        deadlines.push(self.last_ping_ms + PING_PERIOD_MS);
        if self.last_rx_ms != 0 {
            deadlines.push(self.last_rx_ms + SILENCE_TIMEOUT_MS);
        }
        deadlines.into_iter().min()
    }

    fn flush_tx(&mut self, now_ms: u64, events: &mut Vec<Inbound>) {
        let max = self.max_fragment();
        let channels: Vec<u8> = self.reliable.keys().copied().collect();
        for channel in channels {
            let Some(rel) = self.reliable.get_mut(&channel) else {
                continue;
            };
            // Admit backlog while the window has room.
            while rel.inflight.len() < WINDOW_MESSAGES as usize {
                let Some(data) = rel.backlog.pop_front() else {
                    break;
                };
                let msg_id = rel.next_msg_id;
                rel.next_msg_id = rel.next_msg_id.wrapping_add(1);
                rel.inflight.push_back(TxMessage {
                    msg_id,
                    data,
                    frag_count: 0,
                    next_frag: 0,
                    attempts: 0,
                    last_send_ms: 0,
                });
            }
            if max <= FRAG_HEADER as u16 {
                continue;
            }
            let chunk = (max - FRAG_HEADER as u16) as usize;
            let mut timed_out: Vec<u16> = Vec::new();
            let Reliable {
                inflight, credits, ..
            } = rel;
            for msg in inflight.iter_mut() {
                if msg.frag_count == 0 {
                    msg.frag_count = msg.data.len().div_ceil(chunk).max(1) as u16;
                }
                // Awaiting an ACK: retransmit on the timeout, else leave it.
                if msg.next_frag >= msg.frag_count && msg.attempts > 0 {
                    if now_ms.saturating_sub(msg.last_send_ms) < RETRANSMIT_MS {
                        continue;
                    }
                    if msg.attempts >= MAX_ATTEMPTS {
                        timed_out.push(msg.msg_id);
                        continue;
                    }
                    msg.next_frag = 0;
                    msg.sent_mark(now_ms);
                }
                // Emit what credits allow, in order, without exceeding them.
                while *credits > 0 && msg.next_frag < msg.frag_count {
                    if msg.attempts == 0 {
                        msg.sent_mark(now_ms);
                    }
                    let idx = msg.next_frag;
                    let start = idx as usize * chunk;
                    let end = (start + chunk).min(msg.data.len());
                    let flags = (if idx == 0 { FRAG_FIRST } else { 0 })
                        | (if idx + 1 == msg.frag_count {
                            FRAG_LAST
                        } else {
                            0
                        });
                    let fragment = Fragment {
                        channel,
                        flags,
                        msg_id: msg.msg_id,
                        frag_idx: idx,
                        payload: msg.data[start..end].to_vec(),
                    };
                    self.out.push_back(fragment.encode());
                    msg.next_frag += 1;
                    *credits -= 1;
                }
            }
            for msg_id in timed_out {
                if let Some(pos) = inflight.iter().position(|m| m.msg_id == msg_id) {
                    inflight.remove(pos);
                    events.push(Inbound::Timeout { channel, msg_id });
                }
            }
        }
    }

    /// Feed one ATT payload (fragment bytes).
    pub fn ingest(&mut self, bytes: &[u8], now_ms: u64) -> Result<Vec<Inbound>, MuxError> {
        let fragment = Fragment::decode(bytes)?;
        self.last_rx_ms = now_ms;
        let mut events = Vec::new();
        match fragment.channel {
            CH_LINK => {
                let frame = LinkFrame::decode(&fragment.payload)?;
                match &frame {
                    LinkFrame::Ack { channel, msg_id } => {
                        self.on_ack(*channel, *msg_id, now_ms, &mut events)
                    }
                    LinkFrame::Window { channel, credits } => {
                        if let Some(rel) = self.reliable.get_mut(channel) {
                            rel.credits = (rel.credits + credits).min(FRAGMENT_CREDITS);
                        }
                        self.flush_tx(now_ms, &mut events);
                    }
                    LinkFrame::Pong { .. } => {}
                    _ => events.push(Inbound::Link(frame.clone())),
                }
            }
            CH_TELEM => {
                // TELEM is unreliable: no ACK, no credit, no reassembly.
                events.push(Inbound::Message {
                    channel: CH_TELEM,
                    payload: fragment.payload,
                });
            }
            channel if is_reliable(channel) => {
                self.ingest_reliable(channel, fragment, &mut events);
            }
            other => return Err(MuxError::BadChannel(other)),
        }
        Ok(events)
    }

    fn on_ack(&mut self, channel: u8, msg_id: u16, now_ms: u64, events: &mut Vec<Inbound>) {
        let Some(rel) = self.reliable.get_mut(&channel) else {
            return;
        };
        rel.inflight.retain(|msg| !serial_le(msg.msg_id, msg_id));
        self.flush_tx(now_ms, events);
    }

    fn ingest_reliable(&mut self, channel: u8, fragment: Fragment, events: &mut Vec<Inbound>) {
        // Every received fragment returns a credit (batched).
        let pending = self.credit_pending.entry(channel).or_insert(0);
        *pending += 1;
        if *pending >= WINDOW_BATCH {
            self.return_credits(channel);
        }

        let expected = *self.next_expected.entry(channel).or_insert(0);
        if !serial_ge(fragment.msg_id, expected) {
            // Already delivered: ACK once on the final fragment (not once per
            // fragment, which would flood the nRF52's 16-slot TX queue during
            // multi-fragment retransmits) and discard.
            if fragment.flags & FRAG_LAST != 0 {
                self.queue_link(LinkFrame::Ack {
                    channel,
                    msg_id: fragment.msg_id,
                });
            }
            return;
        }
        let window_end = expected.wrapping_add(WINDOW_MESSAGES - 1);
        if serial_gt(fragment.msg_id, window_end) {
            self.drops.push((channel, fragment.msg_id));
            self.queue_link(LinkFrame::Drop {
                channel,
                msg_id: fragment.msg_id,
                reason: DROP_BAD_FRAME,
            });
            return;
        }
        if self
            .ready
            .get(&channel)
            .is_some_and(|m| m.contains_key(&fragment.msg_id))
        {
            // Already completely reassembled and waiting for an earlier gap:
            // ignore duplicate fragments and re-ACK cumulatively once on LAST.
            if fragment.flags & FRAG_LAST != 0 {
                self.queue_link(LinkFrame::Ack {
                    channel,
                    msg_id: expected.wrapping_sub(1),
                });
            }
            return;
        }

        let cap = message_cap(channel);
        let entries = self.reassembly.entry(channel).or_default();
        let slot = match entries.iter().position(|(id, _)| *id == fragment.msg_id) {
            Some(i) => i,
            None => {
                if entries.len() >= WINDOW_MESSAGES as usize {
                    self.queue_link(LinkFrame::Drop {
                        channel,
                        msg_id: fragment.msg_id,
                        reason: DROP_TOO_LARGE,
                    });
                    return;
                }
                entries.push((
                    fragment.msg_id,
                    Reassembly {
                        parts: BTreeMap::new(),
                        last_idx: None,
                        total: 0,
                    },
                ));
                entries.len() - 1
            }
        };
        let payload = {
            let (_, reassembly) = &mut entries[slot];
            if reassembly.parts.contains_key(&fragment.frag_idx) {
                // Whole-message retransmission legitimately resends fragments
                // already buffered in this reassembly slot; silently discard
                // instead of emitting DROP frames that crowd out ACK/WINDOW on
                // the nRF52's 16-packet TX ring.
                return;
            }
            reassembly.total += fragment.payload.len();
            if reassembly.total > cap {
                entries.remove(slot);
                self.queue_link(LinkFrame::Drop {
                    channel,
                    msg_id: fragment.msg_id,
                    reason: DROP_TOO_LARGE,
                });
                return;
            }
            if fragment.flags & FRAG_LAST != 0 {
                reassembly.last_idx = Some(fragment.frag_idx);
            }
            reassembly.parts.insert(fragment.frag_idx, fragment.payload);
            let Some(last) = reassembly.last_idx else {
                return;
            };
            if !(0..=last).all(|i| reassembly.parts.contains_key(&i)) {
                return;
            }
            let mut payload = Vec::with_capacity(reassembly.total);
            for i in 0..=last {
                payload.extend_from_slice(&reassembly.parts[&i]);
            }
            entries.remove(slot);
            payload
        };
        self.ready
            .entry(channel)
            .or_default()
            .insert(fragment.msg_id, payload);

        // Deliver everything that is now in order, one ACK per drained run.
        let mut drained = None;
        loop {
            let next = *self.next_expected.entry(channel).or_insert(0);
            let Some(payload) = self.ready.get_mut(&channel).and_then(|m| m.remove(&next)) else {
                break;
            };
            drained = Some(next);
            self.next_expected.insert(channel, next.wrapping_add(1));
            events.push(Inbound::Message { channel, payload });
        }
        match drained {
            Some(msg_id) => self.queue_link(LinkFrame::Ack { channel, msg_id }),
            None => {
                // Buffered out of order: acknowledge cumulatively.
                let next = *self.next_expected.entry(channel).or_insert(0);
                self.queue_link(LinkFrame::Ack {
                    channel,
                    msg_id: next.wrapping_sub(1),
                });
            }
        }
    }

    fn queue_link(&mut self, frame: LinkFrame) {
        self.out.push_back(self.link_fragment(&frame));
    }

    fn return_credits(&mut self, channel: u8) {
        let pending = self.credit_pending.entry(channel).or_insert(0);
        if *pending == 0 {
            return;
        }
        let n = *pending;
        *pending = 0;
        self.queue_link(LinkFrame::Window {
            channel,
            credits: n,
        });
    }
}

impl TxMessage {
    fn sent_mark(&mut self, now_ms: u64) {
        self.last_send_ms = now_ms;
        self.attempts += 1;
    }
}

/// RFC 1982 serial comparison: `a` is at or after `b`.
fn serial_ge(a: u16, b: u16) -> bool {
    (a.wrapping_sub(b) as i16) >= 0
}

/// RFC 1982 serial comparison: `a` is strictly after `b`.
fn serial_gt(a: u16, b: u16) -> bool {
    (a.wrapping_sub(b) as i16) > 0
}

/// RFC 1982 serial comparison: `a` is at or before `b`.
fn serial_le(a: u16, b: u16) -> bool {
    (a.wrapping_sub(b) as i16) <= 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frag(channel: u8, flags: u8, msg_id: u16, idx: u16, payload: &[u8]) -> Vec<u8> {
        Fragment {
            channel,
            flags,
            msg_id,
            frag_idx: idx,
            payload: payload.to_vec(),
        }
        .encode()
    }

    fn messages(events: &[Inbound]) -> Vec<(u8, Vec<u8>)> {
        events
            .iter()
            .filter_map(|e| match e {
                Inbound::Message { channel, payload } => Some((*channel, payload.clone())),
                _ => None,
            })
            .collect()
    }

    fn links(bytes: &[Vec<u8>]) -> Vec<LinkFrame> {
        bytes
            .iter()
            .filter_map(|b| {
                let f = Fragment::decode(b).ok()?;
                (f.channel == CH_LINK).then(|| LinkFrame::decode(&f.payload).ok())?
            })
            .collect()
    }

    #[test]
    fn mux_fragments() {
        let mut mux = Mux::new();
        mux.set_mtu(247);
        // Two CTRL messages interleaved, two fragments each.
        let a = frag(CH_CTRL, FRAG_FIRST, 0, 0, b"hello ");
        let b = frag(CH_CTRL, FRAG_FIRST, 1, 0, b"world ");
        let a2 = frag(CH_CTRL, FRAG_FIRST | FRAG_LAST, 0, 1, b"there");
        let b2 = frag(CH_CTRL, FRAG_FIRST | FRAG_LAST, 1, 1, b"again");
        assert!(mux.ingest(&a, 0).unwrap().is_empty());
        assert!(mux.ingest(&b, 0).unwrap().is_empty());
        let first = mux.ingest(&a2, 0).unwrap();
        let second = mux.ingest(&b2, 0).unwrap();
        assert_eq!(
            messages(&first),
            vec![(CH_CTRL, b"hello there".to_vec())],
            "message 0 reassembles independently"
        );
        assert_eq!(
            messages(&second),
            vec![(CH_CTRL, b"world again".to_vec())],
            "message 1 reassembles independently"
        );
        let acks: Vec<LinkFrame> = links(&mux.take_outbound())
            .into_iter()
            .filter(|f| matches!(f, LinkFrame::Ack { .. }))
            .collect();
        assert_eq!(
            acks,
            vec![
                LinkFrame::Ack {
                    channel: CH_CTRL,
                    msg_id: 0
                },
                LinkFrame::Ack {
                    channel: CH_CTRL,
                    msg_id: 1
                },
            ]
        );

        // A duplicate msg_id yields one message and two ACKs.
        let dup = frag(CH_CTRL, FRAG_FIRST | FRAG_LAST, 0, 1, b"there");
        let dup_events = mux.ingest(&dup, 0).unwrap();
        assert!(messages(&dup_events).is_empty(), "duplicate is discarded");
        let acks: Vec<LinkFrame> = links(&mux.take_outbound())
            .into_iter()
            .filter(|f| matches!(f, LinkFrame::Ack { .. }))
            .collect();
        assert_eq!(
            acks,
            vec![LinkFrame::Ack {
                channel: CH_CTRL,
                msg_id: 0
            }]
        );

        // A msg_id outside the window is dropped with DROP[2].
        let far = frag(CH_CTRL, FRAG_FIRST | FRAG_LAST, 9, 0, b"far");
        let ev = mux.ingest(&far, 0).unwrap();
        assert!(messages(&ev).is_empty());
        let out = links(&mux.take_outbound());
        assert!(
            out.iter().any(|f| matches!(
                f,
                LinkFrame::Drop {
                    reason: DROP_BAD_FRAME,
                    ..
                }
            )),
            "out-of-window fragment must be DROP[2], got {out:?}"
        );
        assert_eq!(mux.drops, vec![(CH_CTRL, 9)]);
    }

    #[test]
    fn mux_retransmit() {
        let mut sender = Mux::new();
        sender.set_mtu(247);
        sender.on_tx_ready(247);
        let _ = sender.take_outbound(); // WINDOW bootstrap
        sender.send(CH_CTRL, b"the message").unwrap();
        sender.tick(0);
        let first = sender.take_outbound();
        assert_eq!(first.len(), 1, "one fragment for a short CTRL message");
        let mut receiver = Mux::new();
        receiver.set_mtu(247);
        receiver.on_tx_ready(247);
        let _ = receiver.take_outbound();
        let delivered = receiver.ingest(&first[0], 0).unwrap();
        assert_eq!(
            messages(&delivered),
            vec![(CH_CTRL, b"the message".to_vec())]
        );
        let ack = receiver.take_outbound();
        assert!(links(&ack).iter().any(|f| matches!(
            f,
            LinkFrame::Ack {
                channel: CH_CTRL,
                msg_id: 0
            }
        )));

        // The ACK is lost: exactly one retransmit at 500 ms.
        assert!(sender.tick(499).is_empty());
        assert!(sender.take_outbound().is_empty(), "nothing before 500 ms");
        sender.tick(500);
        let resend = sender.take_outbound();
        assert_eq!(resend.len(), 1, "exactly one retransmit");
        assert_eq!(resend[0], first[0], "same fragment bytes");
        assert!(sender.tick(700).is_empty());
        assert!(
            sender.take_outbound().is_empty(),
            "one retransmit per timeout"
        );

        // The duplicate is still delivered exactly once.
        let again = receiver.ingest(&resend[0], 500).unwrap();
        assert!(
            messages(&again).is_empty(),
            "duplicate must not be delivered twice"
        );

        // A later ACK retires the message.
        let all_acks = receiver.take_outbound();
        sender.ingest(&all_acks[0], 520).unwrap();
        sender.tick(521);
        assert!(sender.take_outbound().is_empty());
    }

    #[test]
    fn mux_credits() {
        let mut sender = Mux::new();
        // max_fragment 30 → 24 payload bytes per fragment.
        sender.set_mtu(33);
        sender.on_tx_ready(33);
        let _ = sender.take_outbound();
        assert_eq!(sender.max_fragment(), 30);
        // 20 fragments of 24 bytes.
        sender.send(CH_CTRL, &vec![7u8; 24 * 20]).unwrap();
        sender.tick(0);
        let mut sent = sender.take_outbound();
        assert_eq!(
            sent.len(),
            FRAGMENT_CREDITS as usize,
            "credits bound the burst"
        );
        let mut uncredited = sent.len() as u32;

        let mut total = sent.len();
        let mut rounds = 0;
        while total < 20 && rounds < 10 {
            // WINDOW in 4-fragment batches only.
            sender
                .ingest(
                    &frag(
                        CH_LINK,
                        FRAG_FIRST | FRAG_LAST,
                        0,
                        0,
                        &LinkFrame::Window {
                            channel: CH_CTRL,
                            credits: 4,
                        }
                        .encode(),
                    ),
                    1,
                )
                .unwrap();
            let mut batch = sender.take_outbound();
            assert!(batch.len() <= 4, "never more than the returned credits");
            uncredited += batch.len() as u32;
            total += batch.len();
            sent.append(&mut batch);
            rounds += 1;
        }
        assert_eq!(total, 20, "all 20 fragments eventually go out");
        assert!(uncredited <= 20);
        // Every fragment is distinct and in order.
        let decoded: Vec<Fragment> = sent.iter().map(|b| Fragment::decode(b).unwrap()).collect();
        for (i, f) in decoded.iter().enumerate() {
            assert_eq!(f.frag_idx as usize, i);
        }
        assert_eq!(decoded[19].flags & FRAG_LAST, FRAG_LAST);
    }

    #[test]
    fn credits_are_returned_in_batches_of_four() {
        let mut mux = Mux::new();
        mux.set_mtu(63);
        for i in 0..3 {
            mux.ingest(&frag(CH_CTRL, FRAG_FIRST | FRAG_LAST, i, 0, b"x"), 0)
                .unwrap();
        }
        let out = mux.take_outbound();
        // Three messages → three ACKs and no WINDOW yet.
        assert!(
            !links(&out)
                .iter()
                .any(|f| matches!(f, LinkFrame::Window { .. })),
            "credits wait for a batch of four"
        );
        mux.ingest(&frag(CH_CTRL, FRAG_FIRST | FRAG_LAST, 3, 0, b"x"), 0)
            .unwrap();
        let out = links(&mux.take_outbound());
        assert!(
            out.iter().any(|f| matches!(
                f,
                LinkFrame::Window {
                    channel: CH_CTRL,
                    credits: 4
                }
            )),
            "fourth fragment flushes one WINDOW{{4}}, got {out:?}"
        );
    }

    #[test]
    fn telemetry_is_suppressed_below_mtu_99() {
        let mut mux = Mux::new();
        mux.set_mtu(23);
        assert!(!mux.send_telem(b"telem"));
        assert!(mux.take_outbound().is_empty());
        mux.set_mtu(99);
        assert_eq!(mux.max_fragment(), 96);
        assert!(mux.send_telem(b"telem"));
        let out = mux.take_outbound();
        assert_eq!(out.len(), 1);
        let f = Fragment::decode(&out[0]).unwrap();
        assert_eq!(f.channel, CH_TELEM);
        assert_eq!(f.flags, FRAG_FIRST | FRAG_LAST);
    }

    #[test]
    fn link_frames_round_trip() {
        for frame in [
            LinkFrame::Ack {
                channel: CH_CTRL,
                msg_id: 300,
            },
            LinkFrame::Window {
                channel: CH_BULK,
                credits: 8,
            },
            LinkFrame::Ping { nonce: 9 },
            LinkFrame::Pong { nonce: 9 },
            LinkFrame::Error {
                code: E_TIMEOUT as u8,
                channel: CH_OTA,
                msg_id: 1,
            },
            LinkFrame::HostUnavailable {
                reason: HOST_HIBERNATING,
            },
            LinkFrame::Drop {
                channel: CH_BULK,
                msg_id: 2,
                reason: DROP_TX_FULL,
            },
        ] {
            let bytes = frame.encode();
            assert_eq!(LinkFrame::decode(&bytes).unwrap(), frame);
        }
    }

    #[test]
    fn session_gates_telemetry_and_scopes() {
        let mut s = Session::new(PATH_SHARE, "0123456789abcdef", 247);
        assert_eq!(s.max_fragment(), 244);
        assert!(s.telemetry_enabled());
        assert!(!s.has_scope(SCOPE_VIEW));
        assert!(!s.has_scope(SCOPE_RIDE));
        s.set_mtu(23);
        assert!(!s.telemetry_enabled());
        s.scopes = SCOPE_ALL;
        assert!(s.has_scope(SCOPE_MANAGE));
        s.challenge = Some([1; 32]);
        s.hello_received = true;
        s.reset();
        assert_eq!(s.role, Role::Anonymous);
        assert_eq!(s.scopes, 0);
        assert!(s.challenge.is_none());
        assert!(!s.hello_received);
    }

    #[test]
    fn retransmit_duplicates_do_not_spam_drops_or_acks() {
        let mut mux = Mux::new();
        mux.set_mtu(247);

        // Message 0 loses its last fragment (frag 1); message 1 arrives in full.
        assert!(mux
            .ingest(&frag(CH_OTA, FRAG_FIRST, 0, 0, b"part0-"), 0)
            .unwrap()
            .is_empty());
        assert!(mux
            .ingest(&frag(CH_OTA, FRAG_FIRST, 1, 0, b"next0-"), 0)
            .unwrap()
            .is_empty());
        assert!(mux
            .ingest(&frag(CH_OTA, FRAG_LAST, 1, 1, b"next1"), 0)
            .unwrap()
            .is_empty());
        let _ = mux.take_outbound();

        // Retransmitting already-buffered frag 0 of msg 0 must not emit DROP.
        assert!(mux
            .ingest(&frag(CH_OTA, FRAG_FIRST, 0, 0, b"part0-"), 500)
            .unwrap()
            .is_empty());
        let out = links(&mux.take_outbound());
        assert!(
            !out.iter().any(|f| matches!(f, LinkFrame::Drop { .. })),
            "duplicate in-flight fragment must not emit DROP, got {out:?}"
        );

        // Retransmitting already-ready msg 1 must not re-reassemble or emit ACK on non-LAST.
        assert!(mux
            .ingest(&frag(CH_OTA, FRAG_FIRST, 1, 0, b"next0-"), 500)
            .unwrap()
            .is_empty());
        assert!(
            !links(&mux.take_outbound())
                .iter()
                .any(|f| matches!(f, LinkFrame::Ack { .. })),
            "non-LAST duplicate of ready message should not spam ACK"
        );
        assert!(mux
            .ingest(&frag(CH_OTA, FRAG_LAST, 1, 1, b"next1"), 500)
            .unwrap()
            .is_empty());
        let ready_acks: Vec<LinkFrame> = links(&mux.take_outbound())
            .into_iter()
            .filter(|f| matches!(f, LinkFrame::Ack { .. }))
            .collect();
        assert_eq!(ready_acks.len(), 1);

        // Delivering missing frag 1 of msg 0 drains both msg 0 and msg 1 in order.
        let ev = mux
            .ingest(&frag(CH_OTA, FRAG_LAST, 0, 1, b"part1"), 500)
            .unwrap();
        assert_eq!(
            messages(&ev),
            vec![
                (CH_OTA, b"part0-part1".to_vec()),
                (CH_OTA, b"next0-next1".to_vec()),
            ]
        );
        let _ = mux.take_outbound();

        // Retransmitting already-delivered 2-frag msg 0 emits ACK only once (on LAST).
        assert!(mux
            .ingest(&frag(CH_OTA, FRAG_FIRST, 0, 0, b"part0-"), 600)
            .unwrap()
            .is_empty());
        assert!(
            !links(&mux.take_outbound())
                .iter()
                .any(|f| matches!(f, LinkFrame::Ack { .. })),
            "non-LAST duplicate of delivered message should not emit ACK"
        );
        assert!(mux
            .ingest(&frag(CH_OTA, FRAG_LAST, 0, 1, b"part1"), 600)
            .unwrap()
            .is_empty());
        let dup_acks: Vec<LinkFrame> = links(&mux.take_outbound())
            .into_iter()
            .filter(|f| matches!(f, LinkFrame::Ack { .. }))
            .collect();
        assert_eq!(
            dup_acks,
            vec![LinkFrame::Ack {
                channel: CH_OTA,
                msg_id: 0
            }]
        );
    }
}
