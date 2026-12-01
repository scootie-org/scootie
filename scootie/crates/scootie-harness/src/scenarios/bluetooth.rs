//! BLE-01…BLE-10 — the bluetooth service over the mux tunnel.
//!
//! The unit under test is `scootie_bluetooth::Service`, driven in-process
//! against the real `scootie-broker` process (with its own bus client), with a
//! scripted nRF52 peer behind the harness `Devices` facade and the harness
//! virtual clock standing in for time.
//!
//! The nRF is a byte relay, exactly as in the firmware (§1.2): the scenario
//! scripts the frames it would relay from the phone — `0xB6` (one ATT write),
//! `0xB8` (a link event) — and reads back every `0xB7` (one notification) the
//! service emitted. Above the fragment header the phone is a real peer: it
//! reassembles CTRL messages, ACKs them, honours the credit windows, and PONGs
//! the keepalive. Nothing about the system under test is mocked; the tunnel
//! protocol is spoken on both sides of the scripted wire.
//!
//! The physical half — the `/dev/ttymxc1` termios setup, the real nRF52840, the
//! DFU serial probe and the flashing itself — is the H3 row set in
//! `HARDWARE-CHECKLIST.md`, deferred.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use sha2::{Digest, Sha256};

use scootie_bluetooth::ble_cbor::{self as bc, Value as BVal};
use scootie_bluetooth::bulk;
use scootie_bluetooth::cbor;
use scootie_bluetooth::consts::*;
use scootie_bluetooth::link::{LinkError, NrfLink};
use scootie_bluetooth::mux::{self, Fragment, LinkFrame, Role};
use scootie_bluetooth::usock::{self, Decoder};
use scootie_bluetooth::{Config, Service};
use scootie_bus::broker::Val;
use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;

use crate::check;
use crate::devices::Devices;
use crate::scenario::{Ctx, Fail, Hw, Layer, Scenario};

// ------------------------------------------------------------------ hex helpers

fn hexb(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap_or(0))
        .collect()
}

/// Script the nRF to deliver `frames`. The sequence **appends** to whatever is
/// still pending, so a scenario that injects twice does not rewind the peer's
/// read cursor (the stub consumes one chunk per `read`).
fn inject(dev: &Devices, frames: &[Vec<u8>]) {
    let mut seq = dev.input("nrf:rx").unwrap_or_default();
    for f in frames {
        if !seq.is_empty() {
            seq.push(',');
        }
        seq.push_str(&hexb(f));
    }
    dev.inject("nrf:rx", &seq);
}

/// A CBOR USOCK frame (`TypeBLE…`), encoded exactly as the firmware does.
fn usock_cbor(msg_type: u16, subtype: u16, value: cbor::Value) -> Vec<u8> {
    usock::encode_frame(
        (msg_type & 0xFF) as u8,
        &cbor::encode(msg_type, subtype, &value),
    )
}

/// A binary USOCK frame (`0xB6`/`0xB7`/`0xB8`), whose payload is not CBOR.
fn raw_frame(id: u8, payload: &[u8]) -> Vec<u8> {
    usock::encode_frame(id, payload)
}

/// One ATT write, as the nRF relays it: `[path][fragment]`.
fn tunnel_in(path: u8, fragment: &Fragment) -> Vec<u8> {
    let mut payload = Vec::with_capacity(1 + mux::FRAG_HEADER + fragment.payload.len());
    payload.push(path);
    payload.extend_from_slice(&fragment.encode());
    raw_frame(T_BLE_TUNNEL_IN, &payload)
}

/// One `0xB8` link event: `[event][rest…]`.
fn link_event(event: u8, rest: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(1 + rest.len());
    payload.push(event);
    payload.extend_from_slice(rest);
    raw_frame(T_BLE_LINK, &payload)
}

// ------------------------------------------------------------------ digests
//
// The file and share oracles use the harness's own SHA-256/HMAC rather than
// `scootie_bluetooth::shares::proof`: comparing the service against its own
// helper would still pass if that helper were wrong. `sha2` is already a
// harness dependency; HMAC is three lines over it.

fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().into()
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > block.len() {
        block[..32].copy_from_slice(&sha256(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    let mut outer = Sha256::new();
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= block[i];
        opad[i] ^= block[i];
    }
    inner.update(ipad);
    inner.update(message);
    let digest: [u8; 32] = inner.finalize().into();
    outer.update(opad);
    outer.update(digest);
    outer.finalize().into()
}

/// A known-answer check so the proof oracle cannot itself be silently wrong.
fn verify_hmac_oracle() -> Result<(), Fail> {
    // RFC 4231 test case 1.
    let mac = hmac_sha256(&[0x0b; 20], b"Hi There");
    check!(
        hexb(&mac) == "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7",
        "the harness HMAC-SHA256 oracle is wrong: {}",
        hexb(&mac)
    );
    Ok(())
}

// ------------------------------------------------------------------ scripted nRF

/// The nRF52 peer over the harness `Devices` stub: frames it is scripted to send
/// come out of `read`, and every byte the service writes is recorded (decoded
/// back into a frame, so the assertions are about the protocol, not the
/// framing).
struct ScriptedNrf<'a> {
    dev: &'a Devices,
    cursor: Cell<usize>,
    decoder: RefCell<Decoder>,
}

impl<'a> ScriptedNrf<'a> {
    fn new(dev: &'a Devices) -> ScriptedNrf<'a> {
        ScriptedNrf {
            dev,
            cursor: Cell::new(0),
            decoder: RefCell::new(Decoder::new()),
        }
    }

    fn dev(&self) -> &'a Devices {
        self.dev
    }
}

impl NrfLink for ScriptedNrf<'_> {
    fn open(&mut self) -> Result<(), LinkError> {
        self.dev.record("nrf:open", "");
        Ok(())
    }

    fn close(&mut self) {
        self.dev.record("nrf:close", "");
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), LinkError> {
        let mut frames = Vec::new();
        self.decoder.borrow_mut().push(bytes, &mut frames);
        if frames.is_empty() {
            // A frame the codec cannot recover is recorded as such, so the
            // scenario fails loudly instead of silently seeing nothing.
            self.dev.record("nrf:tx", &format!("bad:{}", hexb(bytes)));
        } else {
            for f in frames {
                self.dev
                    .record("nrf:tx", &format!("{:02x}:{}", f.id, hexb(&f.payload)));
            }
        }
        Ok(())
    }

    /// The init sequence's 50 ms gaps are virtual: the harness clock moves, the
    /// test does not sleep. The real UART backend takes the trait default.
    fn pace(&mut self, _ms: u64) {}

    fn read(&mut self) -> Result<Option<Vec<u8>>, LinkError> {
        let seq = self.dev.input("nrf:rx").unwrap_or_default();
        let toks: Vec<&str> = seq.split(',').filter(|s| !s.is_empty()).collect();
        let at = self.cursor.get();
        if at >= toks.len() {
            return Ok(None);
        }
        self.cursor.set(at + 1);
        Ok(Some(unhex(toks[at])))
    }
}

// ------------------------------------------------------------------ the phone

/// A completed CTRL message the service sent (request answer or event).
#[derive(Clone, Debug)]
struct CtrlMsg {
    msg_id: u16,
    value: BVal,
}

/// One outbound CTRL/BULK/OTA fragment, accumulated across pumps.
#[derive(Clone, Debug)]
struct OutFrame {
    frag: Fragment,
}

/// The phone half of the tunnel: message ids, credits, and the messages it has
/// received. It ACKs every CTRL message it completes and PONGs every PING, so
/// the service's reliable channels behave as they would against a real phone.
#[derive(Default)]
struct Phone {
    next_msg: BTreeMap<u8, u16>,
    credits: BTreeMap<u8, u16>,
    acked: Vec<(u8, u16)>,
    seen_tx: usize,
    frames: Vec<OutFrame>,
    links: Vec<LinkFrame>,
    telem: Vec<BVal>,
}

impl Phone {
    fn new() -> Phone {
        let mut phone = Phone::default();
        phone.reset_session();
        phone
    }

    /// A new connection: the mux sequence restarts at zero on both sides.
    fn reset_session(&mut self) {
        self.next_msg.clear();
        self.acked.clear();
        self.frames.clear();
        self.telem.clear();
        self.links.clear();
        self.credits.clear();
        for channel in [CH_CTRL, CH_BULK, CH_OTA] {
            self.credits.insert(channel, mux::FRAGMENT_CREDITS);
        }
    }

    fn credits_of(&self, channel: u8) -> u16 {
        self.credits.get(&channel).copied().unwrap_or(0)
    }

    fn inject_link(&self, dev: &Devices, frame: LinkFrame) {
        let fragment = Fragment {
            channel: CH_LINK,
            flags: FRAG_FIRST | FRAG_LAST,
            msg_id: 0,
            frag_idx: 0,
            payload: frame.encode(),
        };
        inject(dev, &[tunnel_in(PATH_OWNER, &fragment)]);
    }

    /// Split one message into fragments at `max_fragment` and inject it.
    fn send(
        &mut self,
        dev: &Devices,
        path: u8,
        channel: u8,
        max_fragment: u16,
        data: &[u8],
    ) -> Result<u16, Fail> {
        let chunk = (max_fragment as usize).saturating_sub(mux::FRAG_HEADER);
        check!(chunk > 0, "max_fragment {max_fragment} leaves no payload");
        let count = data.len().div_ceil(chunk).max(1) as u16;
        let credits = self.credits_of(channel);
        check!(
            credits >= count,
            "channel {channel:#04x}: {credits} credits, message needs {count}"
        );
        *self.credits.entry(channel).or_insert(0) = credits - count;

        let msg_id = {
            let next = self.next_msg.entry(channel).or_insert(0);
            let id = *next;
            *next = next.wrapping_add(1);
            id
        };
        let mut frames = Vec::with_capacity(count as usize);
        for idx in 0..count {
            let start = idx as usize * chunk;
            let end = (start + chunk).min(data.len());
            let flags = (if idx == 0 { FRAG_FIRST } else { 0 })
                | (if idx + 1 == count { FRAG_LAST } else { 0 });
            let fragment = Fragment {
                channel,
                flags,
                msg_id,
                frag_idx: idx,
                payload: data[start..end].to_vec(),
            };
            frames.push(tunnel_in(path, &fragment));
        }
        inject(dev, &frames);
        Ok(msg_id)
    }

    /// Consume newly recorded frames, track credits, ACK completed CTRL
    /// messages and PONG the keepalive.
    fn drain(&mut self, dev: &Devices) -> Result<(), Fail> {
        let records = dev.recorded();
        while self.seen_tx < records.len() {
            let action = &records[self.seen_tx];
            self.seen_tx += 1;
            let Some((id_hex, payload_hex)) = action.value.split_once(':') else {
                continue;
            };
            let id = u8::from_str_radix(id_hex, 16).unwrap_or(0xff);
            if id != T_BLE_TUNNEL_OUT {
                continue;
            }
            let bytes = unhex(payload_hex);
            let Some((_, rest)) = bytes.split_first() else {
                continue;
            };
            let frag = Fragment::decode(rest)
                .map_err(|e| Fail::new(format!("tunnel-out fragment: {e}")))?;
            match frag.channel {
                CH_LINK => {
                    let link = LinkFrame::decode(&frag.payload)
                        .map_err(|e| Fail::new(format!("tunnel-out LINK frame: {e}")))?;
                    match &link {
                        LinkFrame::Window { channel, credits } => {
                            let held = self.credits_of(*channel);
                            self.credits
                                .insert(*channel, (held + credits).min(mux::FRAGMENT_CREDITS));
                        }
                        LinkFrame::Ping { nonce } => {
                            self.inject_link(dev, LinkFrame::Pong { nonce: *nonce });
                        }
                        _ => {}
                    }
                    self.links.push(link);
                }
                CH_TELEM => {
                    let value = bc::decode(&frag.payload)
                        .map_err(|e| Fail::new(format!("TELEM payload: {e}")))?;
                    self.telem.push(value);
                }
                _ => self.frames.push(OutFrame { frag }),
            }
        }
        // A completed CTRL message is acknowledged (cumulative), which is what
        // lets the service retire it from its four-message window.
        for msg in self.ctrl_messages()? {
            if !self.acked.contains(&(CH_CTRL, msg.msg_id)) {
                self.acked.push((CH_CTRL, msg.msg_id));
                self.inject_link(
                    dev,
                    LinkFrame::Ack {
                        channel: CH_CTRL,
                        msg_id: msg.msg_id,
                    },
                );
            }
        }
        Ok(())
    }

    /// Reassemble every complete CTRL message the service sent.
    fn ctrl_messages(&self) -> Result<Vec<CtrlMsg>, Fail> {
        let mut parts: BTreeMap<u16, BTreeMap<u16, Vec<u8>>> = BTreeMap::new();
        let mut last: BTreeMap<u16, u16> = BTreeMap::new();
        for out in self.frames.iter().filter(|o| o.frag.channel == CH_CTRL) {
            let id = out.frag.msg_id;
            parts
                .entry(id)
                .or_default()
                .insert(out.frag.frag_idx, out.frag.payload.clone());
            if out.frag.flags & FRAG_LAST != 0 {
                last.insert(id, out.frag.frag_idx);
            }
        }
        let mut messages = Vec::new();
        for (msg_id, last_idx) in last {
            let Some(map) = parts.get(&msg_id) else {
                continue;
            };
            if !(0..=last_idx).all(|i| map.contains_key(&i)) {
                continue;
            }
            let mut bytes = Vec::new();
            for i in 0..=last_idx {
                bytes.extend_from_slice(&map[&i]);
            }
            let value = bc::decode(&bytes)
                .map_err(|e| Fail::new(format!("CTRL message {msg_id} is not CBOR: {e}")))?;
            messages.push(CtrlMsg { msg_id, value });
        }
        Ok(messages)
    }

    fn windows(&self, channel: u8, credits: u16) -> usize {
        self.links
            .iter()
            .filter(|f| {
                matches!(
                    f,
                    LinkFrame::Window { channel: c, credits: n }
                        if *c == channel && *n == credits
                )
            })
            .count()
    }

    fn telemetry_values(&self) -> BTreeMap<u64, BVal> {
        telemetry_values_of(&self.telem)
    }

    /// Values carried by TELEM messages received since `from`.
    fn telemetry_values_since(&self, from: usize) -> BTreeMap<u64, BVal> {
        telemetry_values_of(&self.telem[from.min(self.telem.len())..])
    }

    fn telemetry_full(&self) -> bool {
        self.telem.iter().any(|m| m.bool_field("f") == Some(true))
    }
}

/// Fold the `v` maps of a run of TELEM messages into one id→value map.
fn telemetry_values_of(messages: &[BVal]) -> BTreeMap<u64, BVal> {
    let mut values = BTreeMap::new();
    for message in messages {
        if let Some(BVal::Map(entries)) = message.get("v") {
            for (id, value) in entries {
                if let Some(id) = id.as_u64() {
                    values.insert(id, value.clone());
                }
            }
        }
    }
    values
}

// ------------------------------------------------------------------ tunnel driving

fn failed(why: impl std::fmt::Display) -> Fail {
    Fail::new(why.to_string())
}

fn pump(svc: &mut Service, bus: &mut Client, nrf: &mut ScriptedNrf<'_>) -> Result<(), Fail> {
    svc.pump(bus, nrf).map_err(failed)
}

fn advance(
    svc: &mut Service,
    bus: &mut Client,
    nrf: &mut ScriptedNrf<'_>,
    phone: &mut Phone,
    now_ms: u64,
) -> Result<(), Fail> {
    svc.advance_to(now_ms, bus, nrf);
    phone.drain(nrf.dev())
}

/// Advance the service clock by `delta` from its current reading.
fn advance_by(
    svc: &mut Service,
    bus: &mut Client,
    nrf: &mut ScriptedNrf<'_>,
    phone: &mut Phone,
    delta: u64,
) -> Result<(), Fail> {
    let now = svc.now_ms() + delta;
    advance(svc, bus, nrf, phone, now)
}

/// Bring the tunnel up: caps gate, connection, MTU, TX_READY — in the order the
/// firmware emits them (`CONNECTED` always carries MTU 23 and security level 1).
fn open_tunnel(
    svc: &mut Service,
    bus: &mut Client,
    nrf: &mut ScriptedNrf<'_>,
    phone: &mut Phone,
    path: u8,
    mtu: u16,
    sec: Option<(u8, u8, u8)>,
) -> Result<(), Fail> {
    if !svc.tunnel_ready() {
        // LINK_CAPS: tunnel bit plus the non-baud bits the shipped firmware has.
        inject(
            nrf.dev(),
            &[usock_cbor(
                T_LINK,
                S_LINK_CAPS,
                cbor::Value::U64((LINK_CAP_TUNNEL | 0x08) as u64),
            )],
        );
        pump(svc, bus, nrf)?;
        phone.drain(nrf.dev())?;
        check!(
            svc.tunnel_ready(),
            "LINK_CAPS without the tunnel bit did not open the tunnel"
        );
    }

    let mut connected = vec![23, 0];
    connected.extend_from_slice(&[0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0x01, 1, 0, 0, 0]);
    inject(nrf.dev(), &[link_event(LINK_EV_CONNECTED, &connected)]);
    pump(svc, bus, nrf)?;

    if let Some((sm, lv, bonded)) = sec {
        inject(
            nrf.dev(),
            &[link_event(LINK_EV_SEC_CHANGED, &[sm, lv, bonded])],
        );
        pump(svc, bus, nrf)?;
    }

    if mtu != 23 {
        inject(
            nrf.dev(),
            &[link_event(LINK_EV_MTU_CHANGED, &mtu.to_le_bytes())],
        );
        pump(svc, bus, nrf)?;
    }

    let mut ready = vec![path];
    ready.extend_from_slice(&mtu.to_le_bytes());
    inject(nrf.dev(), &[link_event(LINK_EV_TX_READY, &ready)]);
    pump(svc, bus, nrf)?;
    phone.drain(nrf.dev())?;

    check!(
        svc.session().path == path,
        "session path {:#04x}, want {path:#04x}",
        svc.session().path
    );
    check!(
        svc.session().mtu == mtu,
        "session MTU {}, want {mtu}",
        svc.session().mtu
    );
    check!(
        svc.mux().max_fragment() == mux::max_fragment(mtu),
        "mux max_fragment {}, want {}",
        svc.mux().max_fragment(),
        mux::max_fragment(mtu)
    );
    Ok(())
}

/// Deliver one message on `channel`, honouring the credit window the service
/// returns, and pump the result back.
fn deliver(
    svc: &mut Service,
    bus: &mut Client,
    nrf: &mut ScriptedNrf<'_>,
    phone: &mut Phone,
    channel: u8,
    data: &[u8],
) -> Result<u16, Fail> {
    let max_fragment = svc.session().max_fragment();
    let chunk = (max_fragment as usize).saturating_sub(mux::FRAG_HEADER);
    let needed = data.len().div_ceil(chunk).max(1) as u16;
    if phone.credits_of(channel) < needed {
        // The service returns credit in batches as it reassembles; one pump
        // ingests what it has and its WINDOW follows.
        pump(svc, bus, nrf)?;
        phone.drain(nrf.dev())?;
    }
    check!(
        phone.credits_of(channel) >= needed,
        "channel {channel:#04x}: {} credits for a {needed}-fragment message",
        phone.credits_of(channel)
    );
    let path = svc.session().path;
    let msg_id = phone.send(nrf.dev(), path, channel, max_fragment, data)?;
    pump(svc, bus, nrf)?;
    phone.drain(nrf.dev())?;
    Ok(msg_id)
}

fn request(
    svc: &mut Service,
    bus: &mut Client,
    nrf: &mut ScriptedNrf<'_>,
    phone: &mut Phone,
    method: u16,
    req_id: u32,
    p: BVal,
) -> Result<BVal, Fail> {
    let request = bc::map([
        ("m", BVal::U64(method as u64)),
        ("i", BVal::U64(req_id as u64)),
        ("p", p),
    ]);
    let bytes = bc::encode(&request);
    check!(
        bytes.len() <= mux::CTRL_MAX,
        "CTRL request of method {method:#06x} is {} bytes",
        bytes.len()
    );
    deliver(svc, bus, nrf, phone, CH_CTRL, &bytes)?;
    phone
        .ctrl_messages()?
        .into_iter()
        .rev()
        .find(|m| m.value.u64_field("i") == Some(req_id as u64))
        .map(|m| m.value)
        .ok_or_else(|| {
            Fail::new(format!(
                "no response to request {req_id} (method {method:#06x})"
            ))
        })
}

fn request_ok(
    svc: &mut Service,
    bus: &mut Client,
    nrf: &mut ScriptedNrf<'_>,
    phone: &mut Phone,
    method: u16,
    req_id: u32,
    p: BVal,
) -> Result<BVal, Fail> {
    let answer = request(svc, bus, nrf, phone, method, req_id, p)?;
    check!(
        answer.bool_field("o") == Some(true),
        "method {method:#06x} failed: {answer:?}"
    );
    Ok(answer.get("p").cloned().unwrap_or(BVal::Null))
}

fn request_err(
    svc: &mut Service,
    bus: &mut Client,
    nrf: &mut ScriptedNrf<'_>,
    phone: &mut Phone,
    method: u16,
    req_id: u32,
    p: BVal,
) -> Result<u16, Fail> {
    let answer = request(svc, bus, nrf, phone, method, req_id, p)?;
    check!(
        answer.bool_field("o") == Some(false),
        "method {method:#06x} should have been refused: {answer:?}"
    );
    answer
        .u16_field("e")
        .ok_or_else(|| Fail::new(format!("error code missing: {answer:?}")))
}

fn hello(
    svc: &mut Service,
    bus: &mut Client,
    nrf: &mut ScriptedNrf<'_>,
    phone: &mut Phone,
    req_id: u32,
) -> Result<BVal, Fail> {
    let p = bc::map([
        ("ver", BVal::U64(PROTO_VERSION as u64)),
        ("app", BVal::Text("scootie-harness".into())),
        ("appver", BVal::Text("1".into())),
        ("features", BVal::Array(Vec::new())),
    ]);
    request_ok(svc, bus, nrf, phone, M_SESSION_HELLO, req_id, p)
}

fn empty() -> BVal {
    bc::map([])
}

fn empty_map(v: &BVal) -> bool {
    matches!(v, BVal::Map(entries) if entries.is_empty())
}

fn no_fragment_exceeds(phone: &Phone, max_fragment: u16, what: &str) -> Result<(), Fail> {
    for out in &phone.frames {
        check!(
            out.frag.payload.len() + mux::FRAG_HEADER <= max_fragment as usize,
            "{what}: channel {:#04x} msg {} fragment {} is {} bytes, max_fragment {max_fragment}",
            out.frag.channel,
            out.frag.msg_id,
            out.frag.frag_idx,
            out.frag.payload.len() + mux::FRAG_HEADER
        );
    }
    // TELEM is one fragment per message; the recorded value is the decoded
    // message, and the canonical encoder reproduces the wire bytes.
    for message in &phone.telem {
        let len = bc::encode(message).len();
        check!(
            len + mux::FRAG_HEADER <= max_fragment as usize,
            "{what}: TELEM message is {} bytes, max_fragment {max_fragment}",
            len + mux::FRAG_HEADER
        );
    }
    Ok(())
}

fn tunnel_out_count(dev: &Devices) -> usize {
    dev.recorded()
        .iter()
        .filter(|a| a.value.starts_with("b7:"))
        .count()
}

// ------------------------------------------------------------------ bus helpers

fn connect(socket: &Path) -> Result<Client, Fail> {
    Client::connect(socket).map_err(|e| Fail::new(format!("service bus connect: {e}")))
}

fn push(bus: &mut Client, key: StateKey, fields: &[(&str, &str)]) -> Result<(), Fail> {
    let owned: Vec<(String, Val)> = fields
        .iter()
        .map(|(k, v)| ((*k).to_string(), Val::Text((*v).to_string())))
        .collect();
    bus.state_push(key, &owned)
        .map(|_| ())
        .map_err(|e| Fail::new(format!("push {key:?} {fields:?}: {e}")))
}

fn queue(bus: &mut Client, name: &str) -> Result<Option<String>, Fail> {
    bus.queue_receive_tagged(name, NO_WAIT_MS)
        .map(|item| item.map(|(_, b)| String::from_utf8_lossy(&b).into_owned()))
        .map_err(|e| Fail::new(format!("queue_receive {name}: {e}")))
}

/// The broker's `Queue.receive` treats `deadline_ms == 0` as *infinite*, so a
/// scenario asking "is the queue empty?" with 0 would block forever. One
/// millisecond is enough: a non-empty queue answers immediately, an empty one
/// returns after the deadline, and every push the scenario cares about already
/// happened synchronously before the call.
const NO_WAIT_MS: u64 = 1;

fn svc_cfg(dir: &Path) -> Config {
    Config {
        auto_update: false,
        firmware_dir: dir.join("nrf-fw"),
        staging_dir: dir.join("ota"),
        log_bundles_dir: dir.join("log-bundles"),
        ble_inbox_dir: dir.join("ble-files/inbox"),
        data_dir: dir.join("ble"),
        ..Config::default()
    }
}

fn seed_state(bus: &mut Client) -> Result<(), Fail> {
    push(
        bus,
        StateKey::Vehicle,
        &[
            ("state", "parked"),
            ("seatbox:lock", "closed"),
            ("handlebar:lock-sensor", "locked"),
        ],
    )?;
    push(bus, StateKey::EngineEcu, &[("odometer", "12500")])?;
    push(
        bus,
        StateKey::Battery0,
        &[
            ("state", "active"),
            ("present", "true"),
            ("charge", "87"),
            ("cycle-count", "12"),
        ],
    )?;
    push(
        bus,
        StateKey::Battery1,
        &[("state", "idle"), ("present", "true"), ("charge", "10")],
    )?;
    push(bus, StateKey::PowerManager, &[("state", "running")])?;
    Ok(())
}

// ------------------------------------------------------------------ BLE-01

fn ble_01(ctx: &mut Ctx) -> Result<(), Fail> {
    let mut steps: Vec<String> = Vec::new();
    let mut observed: Vec<(&str, &str, String)> = Vec::new();
    {
        let mut bus = connect(&ctx.socket)?;
        seed_state(&mut bus)?;

        let mut nrf = ScriptedNrf::new(&ctx.devices);
        let mut phone = Phone::new();
        let mut svc = Service::new(svc_cfg(&ctx.dir));
        svc.set_boot_ms(0);
        svc.start(0, &mut bus, &mut nrf).map_err(failed)?;

        open_tunnel(
            &mut svc, &mut bus, &mut nrf, &mut phone, PATH_SHARE, 247, None,
        )?;
        steps.push("tunnel open on the SHARE path at MTU 247".into());

        let p = hello(&mut svc, &mut bus, &mut nrf, &mut phone, 1)?;
        check!(
            p.u16_field("ver") == Some(PROTO_VERSION),
            "hello ver: {p:?}"
        );
        check!(p.text_field("path") == Some("share"), "hello path: {p:?}");
        check!(
            p.text_field("role") == Some("anonymous"),
            "hello role: {p:?}"
        );
        check!(
            p.u16_field("scopes") == Some(SCOPE_VIEW),
            "anonymous scopes: {p:?}"
        );
        check!(p.u16_field("mtu") == Some(247), "hello mtu: {p:?}");
        check!(
            p.u16_field("max_fragment") == Some(244),
            "hello max_fragment: {p:?}"
        );
        check!(
            p.text_field("scooter").is_some_and(|s| !s.is_empty()),
            "hello carries a scooter id: {p:?}"
        );
        let challenge = p
            .get("challenge")
            .and_then(|c| c.as_bytes())
            .ok_or_else(|| Fail::new(format!("share hello without a challenge: {p:?}")))?;
        check!(
            challenge.len() == 32,
            "challenge is {} bytes, want 32",
            challenge.len()
        );
        check!(
            svc.session().role == Role::Anonymous && svc.session().scopes == SCOPE_VIEW,
            "session is not anonymous/VIEW: {:?} {:#x}",
            svc.session().role,
            svc.session().scopes
        );
        check!(
            challenge
                == svc
                    .session()
                    .challenge
                    .as_ref()
                    .map(|c| c.as_slice())
                    .unwrap_or(&[]),
            "the challenge on the wire is not the session's"
        );
        steps.push("anonymous HELLO answered with 32-byte challenge".into());

        // The registry's defaults follow the HELLO on TELEM.
        let now = svc.now_ms() + 100;
        advance(&mut svc, &mut bus, &mut nrf, &mut phone, now)?;
        check!(
            !phone.telem.is_empty(),
            "no TELEM snapshot followed the HELLO"
        );
        check!(
            phone.telemetry_full(),
            "the first TELEM batch is not a full snapshot"
        );
        let values = phone.telemetry_values();
        check!(
            values.get(&0x0101) == Some(&BVal::Text("parked".into())),
            "snapshot vehicle.state: {:?}",
            values.get(&0x0101)
        );
        no_fragment_exceeds(&phone, 244, "BLE-01")?;
        steps.push("default telemetry snapshot (f=true) followed on TELEM".into());
        observed.push(("ble", "hello", "share/anonymous".into()));
    }
    for step in steps {
        ctx.step(step);
    }
    for (key, field, value) in observed {
        ctx.observe_state(key, field, &value);
    }
    Ok(())
}

// ------------------------------------------------------------------ BLE-02

fn ble_02(ctx: &mut Ctx) -> Result<(), Fail> {
    let mut steps: Vec<String> = Vec::new();
    let mut observed: Vec<(&str, &str, String)> = Vec::new();
    {
        let mut bus = connect(&ctx.socket)?;
        push(
            &mut bus,
            StateKey::PowerManager,
            &[("nrf-reset-reason", "4"), ("nrf-reset-count", "7")],
        )?;

        let mut nrf = ScriptedNrf::new(&ctx.devices);
        let mut phone = Phone::new();
        let mut svc = Service::new(svc_cfg(&ctx.dir));
        svc.set_boot_ms(0);
        svc.start(0, &mut bus, &mut nrf).map_err(failed)?;

        open_tunnel(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            PATH_OWNER,
            247,
            Some((1, 4, 1)),
        )?;
        let p = hello(&mut svc, &mut bus, &mut nrf, &mut phone, 1)?;
        check!(
            p.text_field("path") == Some("owner") && p.text_field("role") == Some("owner"),
            "bonded hello: {p:?}"
        );
        check!(
            p.u16_field("scopes") == Some(SCOPE_ALL),
            "owner scopes: {p:?}"
        );
        check!(
            p.get("challenge").is_none(),
            "owner hello carried a challenge: {p:?}"
        );
        check!(
            svc.session().role == Role::Owner && svc.session().scopes == SCOPE_ALL,
            "session is not owner/ALL"
        );
        steps.push("bonded owner HELLO: role=owner, scopes=0xffff, no challenge".into());

        // One method from each scope class is accepted.
        let info = request_ok(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            M_SYSTEM_RESET_INFO,
            2,
            empty(),
        )?;
        check!(
            info.u64_field("reason") == Some(4) && info.u64_field("count") == Some(7),
            "DIAG system.reset_info: {info:?}"
        );
        request_ok(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            M_SETTINGS_GET,
            3,
            bc::map([(
                "keys",
                BVal::Array(vec![BVal::Text("scooter.auto-standby-seconds".into())]),
            )]),
        )?;
        request_ok(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            M_VEHICLE_LOCK,
            4,
            empty(),
        )?;
        check!(
            queue(&mut bus, Q_STATE)?.as_deref() == Some("lock"),
            "RIDE vehicle.lock did not queue scooter:state lock"
        );
        let grants = request_ok(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            M_ACCESS_GRANT_LIST,
            5,
            empty(),
        )?;
        check!(
            matches!(grants.get("grants"), Some(BVal::Array(items)) if items.is_empty()),
            "MANAGE access.grant_list: {grants:?}"
        );
        request_ok(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            M_VEHICLE_REBOOT,
            6,
            empty(),
        )?;
        check!(
            queue(&mut bus, Q_POWER)?.as_deref() == Some("reboot"),
            "CONTROL vehicle.reboot did not reach scooter:power"
        );
        steps.push("DIAG/VIEW/RIDE/MANAGE/CONTROL methods accepted".into());

        // A non-bonded peer on the OWNER path is denied and the session ends.
        inject(nrf.dev(), &[link_event(LINK_EV_DISCONNECTED, &[])]);
        pump(&mut svc, &mut bus, &mut nrf)?;
        phone.reset_session();
        open_tunnel(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            PATH_OWNER,
            247,
            Some((0, 1, 0)),
        )?;
        let p = bc::map([
            ("ver", BVal::U64(PROTO_VERSION as u64)),
            ("app", BVal::Text("scootie-harness".into())),
            ("appver", BVal::Text("1".into())),
            ("features", BVal::Array(Vec::new())),
        ]);
        let code = request_err(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            M_SESSION_HELLO,
            7,
            p,
        )?;
        check!(
            code == E_DENIED,
            "unbonded owner hello error {code}, want {E_DENIED}"
        );
        check!(
            !svc.session().hello_received && svc.session().role == Role::Anonymous,
            "a denied HELLO did not end the session"
        );
        steps.push("unbonded OWNER HELLO → e=3 denied; session ended".into());
        observed.push(("ble", "owner-hello", "owner/0xffff".into()));
    }
    for step in steps {
        ctx.step(step);
    }
    for (key, field, value) in observed {
        ctx.observe_state(key, field, &value);
    }
    Ok(())
}

// ------------------------------------------------------------------ BLE-03

fn ble_03(ctx: &mut Ctx) -> Result<(), Fail> {
    let mut steps: Vec<String> = Vec::new();
    let mut observed: Vec<(&str, &str, String)> = Vec::new();
    {
        let mut bus = connect(&ctx.socket)?;
        seed_state(&mut bus)?;

        let mut nrf = ScriptedNrf::new(&ctx.devices);
        let mut phone = Phone::new();
        let mut svc = Service::new(svc_cfg(&ctx.dir));
        svc.set_boot_ms(0);
        svc.start(0, &mut bus, &mut nrf).map_err(failed)?;
        open_tunnel(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            PATH_OWNER,
            247,
            Some((1, 4, 1)),
        )?;
        hello(&mut svc, &mut bus, &mut nrf, &mut phone, 1)?;

        let now = svc.now_ms() + 100;
        advance(&mut svc, &mut bus, &mut nrf, &mut phone, now)?;
        check!(
            phone.telemetry_full(),
            "HELLO did not produce a full snapshot"
        );
        let values = phone.telemetry_values();
        for (id, want) in [
            (0x0101u64, BVal::Text("parked".into())),
            (0x0102, BVal::U64(0)),     // seatbox closed
            (0x0103, BVal::U64(0)),     // handlebar locked
            (0x0302, BVal::U64(87)),    // battery:0 charge, text "87" → int
            (0x0303, BVal::Bool(true)), // battery:0 present, text "true"
            (0x0601, BVal::Text("running".into())),
        ] {
            check!(
                values.get(&id) == Some(&want),
                "default signal {id:#06x}: {:?}, want {want:?}",
                values.get(&id)
            );
        }
        check!(
            !values.contains_key(&0x020A),
            "odometer (default_hz 0) rode the default snapshot: {:?}",
            values.get(&0x020A)
        );
        steps.push("every default_hz>0 row present; the hz=0 odometer absent".into());

        // An explicit subscribe replaces the set, primes from the bus and
        // ignores hz=0 rows.
        let signals = bc::map([(
            "signals",
            BVal::Map(vec![
                (BVal::U64(0x020A), BVal::U64(1)),
                (BVal::U64(0x0101), BVal::U64(0)),
            ]),
        )]);
        request_ok(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            M_TELEMETRY_SUBSCRIBE,
            2,
            signals,
        )?;
        let before = phone.telem.len();
        advance(&mut svc, &mut bus, &mut nrf, &mut phone, now + 1100)?;
        check!(
            phone.telemetry_full(),
            "the subscribe did not re-send a full snapshot"
        );
        let values = phone.telemetry_values_since(before);
        check!(
            values.get(&0x020A) == Some(&BVal::U64(12_500)),
            "subscribed odometer: {:?}",
            values.get(&0x020A)
        );
        check!(
            !values.contains_key(&0x0101),
            "hz=0 removed vehicle.state from the set but it was still sent"
        );
        no_fragment_exceeds(&phone, 244, "BLE-03")?;
        steps.push(
            "subscribe{odometer:1, vehicle.state:0} → snapshot with only the odometer".into(),
        );
        observed.push(("ble", "telemetry", "defaults".into()));
    }
    for step in steps {
        ctx.step(step);
    }
    for (key, field, value) in observed {
        ctx.observe_state(key, field, &value);
    }
    Ok(())
}

// ------------------------------------------------------------------ BLE-04

fn ble_04(ctx: &mut Ctx) -> Result<(), Fail> {
    let mut steps: Vec<String> = Vec::new();
    let mut observed: Vec<(&str, &str, String)> = Vec::new();
    {
        let mut bus = connect(&ctx.socket)?;
        push(&mut bus, StateKey::Vehicle, &[("state", "locked")])?;

        let mut nrf = ScriptedNrf::new(&ctx.devices);
        let mut phone = Phone::new();
        let mut svc = Service::new(svc_cfg(&ctx.dir));
        svc.set_boot_ms(0);
        svc.start(0, &mut bus, &mut nrf).map_err(failed)?;
        open_tunnel(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            PATH_OWNER,
            247,
            Some((1, 4, 1)),
        )?;
        hello(&mut svc, &mut bus, &mut nrf, &mut phone, 1)?;

        let answer = request_ok(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            M_VEHICLE_UNLOCK,
            2,
            empty(),
        )?;
        check!(
            empty_map(&answer),
            "vehicle.unlock answer is not {{}}: {answer:?}"
        );
        check!(
            queue(&mut bus, Q_STATE)?.as_deref() == Some("unlock"),
            "vehicle.unlock did not queue scooter:state unlock"
        );
        steps.push("vehicle.unlock → scooter:state ← unlock, {{}} answer".into());

        // The resulting state is observed over telemetry, never taken from the
        // ack: the bus reports the new state, and a fresh subscribe re-primes
        // the snapshot source.
        push(&mut bus, StateKey::Vehicle, &[("state", "unlocked")])?;
        let signals = bc::map([(
            "signals",
            BVal::Map(vec![(BVal::U64(0x0101), BVal::U64(1))]),
        )]);
        request_ok(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            M_TELEMETRY_SUBSCRIBE,
            3,
            signals,
        )?;
        let now = svc.now_ms() + 100;
        advance(&mut svc, &mut bus, &mut nrf, &mut phone, now)?;
        let values = phone.telemetry_values();
        check!(
            values.get(&0x0101) == Some(&BVal::Text("unlocked".into())),
            "telemetry vehicle.state after unlock: {:?}",
            values.get(&0x0101)
        );
        steps.push("telemetry reports vehicle.state=unlocked after the RPC".into());
        observed.push(("scooter", "state", "unlocked".into()));
    }
    for step in steps {
        ctx.step(step);
    }
    for (key, field, value) in observed {
        ctx.observe_state(key, field, &value);
    }
    Ok(())
}

// ------------------------------------------------------------------ BLE-05

fn share_proof(secret: &[u8], scooter: &str, id: &[u8], challenge: &[u8]) -> Vec<u8> {
    let mut message = SHARE_DOMAIN_PREFIX.to_vec();
    message.extend_from_slice(scooter.as_bytes());
    message.extend_from_slice(id);
    message.extend_from_slice(challenge);
    hmac_sha256(secret, &message).to_vec()
}

fn ble_05(ctx: &mut Ctx) -> Result<(), Fail> {
    let mut steps: Vec<String> = Vec::new();
    let mut observed: Vec<(&str, &str, String)> = Vec::new();
    {
        verify_hmac_oracle()?;
        let mut bus = connect(&ctx.socket)?;
        let grants_file = ctx.dir.join("ble").join(GRANTS_FILE);

        let mut nrf = ScriptedNrf::new(&ctx.devices);
        let mut phone = Phone::new();
        let mut svc = Service::new(svc_cfg(&ctx.dir));
        svc.set_boot_ms(0);
        svc.start(0, &mut bus, &mut nrf).map_err(failed)?;
        open_tunnel(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            PATH_OWNER,
            247,
            Some((1, 4, 1)),
        )?;
        hello(&mut svc, &mut bus, &mut nrf, &mut phone, 1)?;

        let mut create = |scope: u16, label: &str, req: u32| {
            request_ok(
                &mut svc,
                &mut bus,
                &mut nrf,
                &mut phone,
                M_ACCESS_GRANT_CREATE,
                req,
                bc::map([
                    ("scope", BVal::U64(scope as u64)),
                    ("ttl_s", BVal::U64(60)),
                    ("label", BVal::Text(label.into())),
                ]),
            )
        };
        let revoked = create(SCOPE_RIDE, "revoked", 2)?;
        let live = create(SCOPE_RIDE, "harness", 3)?;
        let revoked_id = revoked
            .get("id")
            .and_then(|v| v.as_bytes())
            .ok_or_else(|| Fail::new(format!("grant_create without id: {revoked:?}")))?
            .to_vec();
        let live_id = live
            .get("id")
            .and_then(|v| v.as_bytes())
            .ok_or_else(|| Fail::new(format!("grant_create without id: {live:?}")))?
            .to_vec();
        let live_secret = live
            .get("secret")
            .and_then(|v| v.as_bytes())
            .ok_or_else(|| Fail::new(format!("grant_create without secret: {live:?}")))?
            .to_vec();
        check!(
            revoked_id.len() == 8 && live_secret.len() == 32,
            "grant shapes"
        );
        check!(
            revoked.u64_field("scope") == Some(SCOPE_RIDE as u64),
            "grant scope"
        );
        let mode = std::fs::metadata(&grants_file)
            .map_err(|e| Fail::new(format!("grants file {}: {e}", grants_file.display())))?
            .permissions()
            .mode()
            & 0o777;
        check!(mode == 0o600, "grants file mode {mode:o}, want 600");
        request_ok(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            M_ACCESS_GRANT_REVOKE,
            4,
            bc::map([("id", BVal::Text(hexb(&revoked_id)))]),
        )?;
        steps.push("owner minted two RIDE grants and revoked one (file 0600)".into());

        // New connection, SHARE path, unbonded.
        inject(nrf.dev(), &[link_event(LINK_EV_DISCONNECTED, &[])]);
        pump(&mut svc, &mut bus, &mut nrf)?;
        phone.reset_session();
        open_tunnel(
            &mut svc, &mut bus, &mut nrf, &mut phone, PATH_SHARE, 247, None,
        )?;
        let p = hello(&mut svc, &mut bus, &mut nrf, &mut phone, 5)?;
        let challenge = p
            .get("challenge")
            .and_then(|c| c.as_bytes())
            .ok_or_else(|| Fail::new(format!("share hello without challenge: {p:?}")))?
            .to_vec();
        let scooter = p
            .text_field("scooter")
            .ok_or_else(|| Fail::new(format!("hello without scooter id: {p:?}")))?
            .to_string();

        let redeem = |id: Vec<u8>, proof: Vec<u8>| {
            bc::map([("id", BVal::Bytes(id)), ("proof", BVal::Bytes(proof))])
        };
        // A revoked grant is denied even with the right proof.
        let revoked_proof = share_proof(
            revoked
                .get("secret")
                .and_then(|v| v.as_bytes())
                .unwrap_or(&[]),
            &scooter,
            &revoked_id,
            &challenge,
        );
        let code = request_err(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            M_ACCESS_REDEEM,
            6,
            redeem(revoked_id.clone(), revoked_proof),
        )?;
        check!(
            code == E_DENIED,
            "revoked grant redeem error {code}, want {E_DENIED}"
        );
        // A wrong proof is denied and leaves the session anonymous.
        let mut wrong = share_proof(&live_secret, &scooter, &live_id, &challenge);
        wrong[0] ^= 0xff;
        let code = request_err(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            M_ACCESS_REDEEM,
            7,
            redeem(live_id.clone(), wrong),
        )?;
        check!(
            code == E_DENIED,
            "bad proof redeem error {code}, want {E_DENIED}"
        );
        check!(
            svc.session().role == Role::Anonymous && svc.session().scopes == SCOPE_VIEW,
            "a failed redeem changed the session"
        );

        let proof = share_proof(&live_secret, &scooter, &live_id, &challenge);
        let guest = request_ok(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            M_ACCESS_REDEEM,
            8,
            redeem(live_id, proof),
        )?;
        check!(
            guest.text_field("role") == Some("guest"),
            "redeem role: {guest:?}"
        );
        check!(
            guest.u16_field("scopes") == Some(SCOPE_VIEW | SCOPE_RIDE),
            "guest scopes: {guest:?}"
        );
        check!(
            svc.session().role == Role::Guest && svc.session().scopes == SCOPE_VIEW | SCOPE_RIDE,
            "session did not become VIEW|RIDE"
        );

        // GUEST RIDE is allowed; CONTROL is denied.
        request_ok(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            M_VEHICLE_UNLOCK,
            9,
            empty(),
        )?;
        check!(
            queue(&mut bus, Q_STATE)?.as_deref() == Some("unlock"),
            "guest RIDE unlock was not queued"
        );
        let code = request_err(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            M_SETTINGS_SET,
            10,
            bc::map([
                ("key", BVal::Text("scooter.auto-standby-seconds".into())),
                ("value", BVal::Text("600".into())),
            ]),
        )?;
        check!(
            code == E_DENIED,
            "guest CONTROL error {code}, want {E_DENIED}"
        );
        steps.push("revoked/wrong proof denied; guest redeem → VIEW|RIDE; CONTROL denied".into());
        observed.push(("ble", "redeem", "guest".into()));
    }
    for step in steps {
        ctx.step(step);
    }
    for (key, field, value) in observed {
        ctx.observe_state(key, field, &value);
    }
    Ok(())
}

// ------------------------------------------------------------------ BLE-06

fn ble_06(ctx: &mut Ctx) -> Result<(), Fail> {
    let mut steps: Vec<String> = Vec::new();
    let mut observed: Vec<(&str, &str, String)> = Vec::new();
    {
        let inbox = ctx.dir.join("ble-files/inbox");
        std::fs::create_dir_all(&inbox).map_err(|e| Fail::new(format!("mkdir inbox: {e}")))?;

        let mut bus = connect(&ctx.socket)?;
        let mut nrf = ScriptedNrf::new(&ctx.devices);
        let mut phone = Phone::new();
        let mut svc = Service::new(svc_cfg(&ctx.dir));
        svc.set_boot_ms(0);
        svc.start(0, &mut bus, &mut nrf).map_err(failed)?;
        open_tunnel(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            PATH_OWNER,
            247,
            Some((1, 4, 1)),
        )?;
        hello(&mut svc, &mut bus, &mut nrf, &mut phone, 1)?;

        let chunk = svc.bulk().chunk() as usize;
        check!(
            chunk == 232,
            "bulk chunk {chunk}, want max_fragment-12 = 232 at MTU 247"
        );
        check!(
            phone.windows(CH_BULK, mux::FRAGMENT_CREDITS) == 1,
            "TX_READY did not open the BULK window once"
        );

        let payload: Vec<u8> = (0..5 * chunk).map(|i| (i * 7 % 251) as u8).collect();
        let digest = sha256(&payload);
        let open = |path: &str, size: u64, sha: [u8; 32]| {
            bc::map([
                ("root", BVal::Text("inbox".into())),
                ("path", BVal::Text(path.into())),
                ("size", BVal::U64(size)),
                ("sha256", BVal::Bytes(sha.to_vec())),
                ("intent", BVal::Text("create".into())),
            ])
        };

        let first = request_ok(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            M_FILES_OPEN_WRITE,
            2,
            open("upload.bin", payload.len() as u64, digest),
        )?;
        let session = first
            .u32_field("session")
            .ok_or_else(|| Fail::new(format!("open_write without session: {first:?}")))?;
        check!(
            first.u64_field("offset") == Some(0),
            "fresh open offset: {first:?}"
        );
        check!(
            first.u16_field("chunk") == Some(chunk as u16),
            "open_write chunk: {first:?}"
        );

        // Two chunks, then resume from the part's end.
        for offset in [0usize, chunk] {
            deliver(
                &mut svc,
                &mut bus,
                &mut nrf,
                &mut phone,
                CH_BULK,
                &bulk::encode_data_frame(session, offset as u64, &payload[offset..offset + chunk]),
            )?;
        }
        let resumed = request_ok(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            M_FILES_OPEN_WRITE,
            3,
            open("upload.bin", payload.len() as u64, digest),
        )?;
        let session = resumed
            .u32_field("session")
            .ok_or_else(|| Fail::new(format!("resume without session: {resumed:?}")))?;
        check!(
            resumed.u64_field("offset") == Some(2 * chunk as u64),
            "resume offset {:?}, want {}",
            resumed.get("offset"),
            2 * chunk
        );
        steps.push(format!("open_write → resume at {} bytes", 2 * chunk));

        for offset in [2 * chunk, 3 * chunk, 4 * chunk] {
            deliver(
                &mut svc,
                &mut bus,
                &mut nrf,
                &mut phone,
                CH_BULK,
                &bulk::encode_data_frame(session, offset as u64, &payload[offset..offset + chunk]),
            )?;
        }
        // Each data frame is 12+232 = 244 bytes, so every BULK message is two
        // fragments; ten fragments must produce two batched credit returns and
        // never a per-fragment WINDOW.
        let bulk_windows: Vec<u16> = phone
            .links
            .iter()
            .filter_map(|f| match f {
                LinkFrame::Window { channel, credits } if *channel == CH_BULK => Some(*credits),
                _ => None,
            })
            .collect();
        check!(
            bulk_windows.iter().filter(|c| **c == 4).count() == 2,
            "expected two batched WINDOW{{bulk,4}}, got {bulk_windows:?}"
        );
        check!(
            bulk_windows.iter().all(|credits| *credits >= 4),
            "an unbatched credit return was sent: {bulk_windows:?}"
        );
        steps.push("ten BULK fragments, two batched WINDOW{bulk,4} credit returns".into());

        let closed = request_ok(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            M_FILES_CLOSE,
            4,
            bc::map([("session", BVal::U64(session as u64))]),
        )?;
        check!(
            closed.get("sha256").and_then(|v| v.as_bytes()) == Some(&digest[..]),
            "files.close digest: {closed:?}"
        );
        let final_path = inbox.join("upload.bin");
        let on_disk = std::fs::read(&final_path)
            .map_err(|e| Fail::new(format!("read {}: {e}", final_path.display())))?;
        check!(
            on_disk == payload,
            "published file differs from the payload"
        );
        check!(
            !inbox.join("upload.bin.part").exists(),
            "the .part survived a successful close"
        );
        steps.push("close verified SHA-256 and published the file".into());

        // Abort discards the part.
        let gone = request_ok(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            M_FILES_OPEN_WRITE,
            5,
            open("discard.bin", 10, sha256(b"0123456789")),
        )?;
        let gone_session = gone
            .u32_field("session")
            .ok_or_else(|| Fail::new(format!("open_write without session: {gone:?}")))?;
        deliver(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            CH_BULK,
            &bulk::encode_data_frame(gone_session, 0, b"01234"),
        )?;
        request_ok(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            M_FILES_ABORT,
            6,
            bc::map([("session", BVal::U64(gone_session as u64))]),
        )?;
        for path in ["discard.bin", "discard.bin.part", "discard.bin.part.json"] {
            check!(!inbox.join(path).exists(), "{path} survived files.abort");
        }
        steps.push("files.abort discarded the partial".into());
        observed.push(("ble", "file", "upload.bin".into()));
    }
    for step in steps {
        ctx.step(step);
    }
    for (key, field, value) in observed {
        ctx.observe_state(key, field, &value);
    }
    Ok(())
}

// ------------------------------------------------------------------ BLE-07

fn ble_07(ctx: &mut Ctx) -> Result<(), Fail> {
    let mut steps: Vec<String> = Vec::new();
    let mut observed: Vec<(&str, &str, String)> = Vec::new();
    {
        let staging = ctx.dir.join("ota");
        std::fs::create_dir_all(&staging).map_err(|e| Fail::new(format!("mkdir ota: {e}")))?;

        let mut bus = connect(&ctx.socket)?;
        let mut nrf = ScriptedNrf::new(&ctx.devices);
        let mut phone = Phone::new();
        let mut svc = Service::new(svc_cfg(&ctx.dir));
        svc.set_boot_ms(0);
        svc.start(0, &mut bus, &mut nrf).map_err(failed)?;
        open_tunnel(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            PATH_OWNER,
            247,
            Some((1, 4, 1)),
        )?;
        hello(&mut svc, &mut bus, &mut nrf, &mut phone, 1)?;

        let image: Vec<u8> = (0..600).map(|i| (i * 13 % 253) as u8).collect();
        let digest = sha256(&image);
        let start = request_ok(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            M_OTA_START,
            2,
            bc::map([
                ("component", BVal::Text("mdb".into())),
                ("bundle_id", BVal::Text("mdb-v9.9.9".into())),
                ("size", BVal::U64(image.len() as u64)),
                ("sha256", BVal::Bytes(digest.to_vec())),
            ]),
        )?;
        let session = start
            .u32_field("session")
            .ok_or_else(|| Fail::new(format!("ota.start without session: {start:?}")))?;
        check!(
            start.u64_field("offset") == Some(0),
            "ota.start offset: {start:?}"
        );
        let chunk = start
            .u16_field("chunk")
            .ok_or_else(|| Fail::new(format!("ota.start without chunk: {start:?}")))?
            as usize;
        steps.push(format!("ota.start mdb → session {session}, chunk {chunk}"));

        for (offset, len) in [(0usize, 240usize), (240, 240), (480, 120)] {
            check!(
                len <= chunk,
                "test chunk {len} exceeds the negotiated {chunk}"
            );
            deliver(
                &mut svc,
                &mut bus,
                &mut nrf,
                &mut phone,
                CH_OTA,
                &bulk::encode_data_frame(session, offset as u64, &image[offset..offset + len]),
            )?;
        }
        steps.push("600 image bytes streamed on the OTA channel".into());

        let complete = request_ok(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            M_OTA_COMPLETE,
            3,
            bc::map([("session", BVal::U64(session as u64))]),
        )?;
        check!(
            complete.text_field("status") == Some("installing"),
            "ota.complete status: {complete:?}"
        );

        let queued = queue(&mut bus, "scooter:update:mdb")?
            .ok_or_else(|| Fail::new("ota.complete did not queue the bundle for mdb"))?;
        let path = queued
            .strip_prefix("update-from-file:")
            .ok_or_else(|| Fail::new(format!("unexpected update request {queued:?}")))?;
        let staged =
            std::fs::read(path).map_err(|e| Fail::new(format!("staged bundle {path}: {e}")))?;
        check!(staged == image, "the staged bundle differs from the image");
        check!(
            sha256(&staged) == digest,
            "the staged bundle's SHA-256 differs from the declared digest"
        );
        steps.push(format!("verified bundle queued: {queued}"));

        // Progress rides CTRL events, and ota.status mirrors it.
        let events: Vec<BVal> = phone
            .ctrl_messages()?
            .into_iter()
            .map(|m| m.value)
            .filter(|v| v.text_field("ev") == Some("ota.progress"))
            .collect();
        check!(!events.is_empty(), "no ota.progress CTRL event was sent");
        let progress = events
            .last()
            .unwrap()
            .get("p")
            .cloned()
            .unwrap_or(BVal::Null);
        check!(
            progress.get("phase").and_then(|v| v.as_text()).is_some(),
            "ota.progress without a phase: {progress:?}"
        );
        let status = request_ok(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            M_OTA_STATUS,
            4,
            empty(),
        )?;
        check!(
            status.text_field("phase") == Some("installing"),
            "ota.status phase: {status:?}"
        );
        steps.push("ota.progress events and ota.status report installing".into());
        observed.push(("ble", "ota", "installing".into()));
    }
    for step in steps {
        ctx.step(step);
    }
    for (key, field, value) in observed {
        ctx.observe_state(key, field, &value);
    }
    Ok(())
}

// ------------------------------------------------------------------ BLE-08

fn ble_08(ctx: &mut Ctx) -> Result<(), Fail> {
    let mut steps: Vec<String> = Vec::new();
    let mut observed: Vec<(&str, &str, String)> = Vec::new();
    {
        let mut bus = connect(&ctx.socket)?;
        seed_state(&mut bus)?;

        let mut nrf = ScriptedNrf::new(&ctx.devices);
        let mut phone = Phone::new();
        let mut svc = Service::new(svc_cfg(&ctx.dir));
        svc.set_boot_ms(0);
        svc.start(0, &mut bus, &mut nrf).map_err(failed)?;

        // A connection at the pre-exchange MTU: 20-byte fragments, no TELEM.
        open_tunnel(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            PATH_OWNER,
            23,
            Some((1, 4, 1)),
        )?;
        check!(
            svc.session().max_fragment() == 20,
            "MTU 23 max_fragment {}",
            svc.session().max_fragment()
        );
        check!(
            !svc.session().telemetry_enabled(),
            "telemetry enabled below max_fragment 96"
        );
        let emitted = phone.telem.len();
        advance_by(&mut svc, &mut bus, &mut nrf, &mut phone, 100)?;
        check!(
            phone.telem.len() == emitted,
            "TELEM below max_fragment 96: {} message(s)",
            phone.telem.len() - emitted
        );
        steps.push("MTU 23: max_fragment 20, TELEM suppressed".into());

        // The exchange to 247.
        inject(
            nrf.dev(),
            &[link_event(LINK_EV_MTU_CHANGED, &247u16.to_le_bytes())],
        );
        pump(&mut svc, &mut bus, &mut nrf)?;
        check!(
            svc.session().max_fragment() == 244,
            "MTU 247 max_fragment {}",
            svc.session().max_fragment()
        );
        check!(
            svc.session().telemetry_enabled(),
            "telemetry off at MTU 247"
        );

        let p = hello(&mut svc, &mut bus, &mut nrf, &mut phone, 1)?;
        check!(
            p.u16_field("max_fragment") == Some(244),
            "hello max_fragment: {p:?}"
        );
        no_fragment_exceeds(&phone, 244, "BLE-08 at MTU 247")?;

        advance_by(&mut svc, &mut bus, &mut nrf, &mut phone, 100)?;
        check!(!phone.telem.is_empty(), "no TELEM at MTU 247");
        no_fragment_exceeds(&phone, 244, "BLE-08 TELEM")?;
        steps.push("MTU 247: fragments ≤ 244 in both directions, TELEM flows".into());

        // Back down: TELEM stops and no fragment exceeds the new limit.
        inject(
            nrf.dev(),
            &[link_event(LINK_EV_MTU_CHANGED, &23u16.to_le_bytes())],
        );
        pump(&mut svc, &mut bus, &mut nrf)?;
        check!(
            svc.session().max_fragment() == 20,
            "downshift max_fragment {}",
            svc.session().max_fragment()
        );
        check!(
            !svc.session().telemetry_enabled(),
            "telemetry enabled after downshift"
        );
        let before = phone.frames.len();
        let emitted = phone.telem.len();
        request_ok(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            M_ACCESS_LOGOUT,
            2,
            empty(),
        )?;
        let new_frames = &phone.frames[before..];
        check!(
            !new_frames.is_empty(),
            "logout produced no answer at MTU 23"
        );
        for out in new_frames {
            check!(
                out.frag.payload.len() + mux::FRAG_HEADER <= 20,
                "downshifted fragment is {} bytes",
                out.frag.payload.len() + mux::FRAG_HEADER
            );
        }
        advance_by(&mut svc, &mut bus, &mut nrf, &mut phone, 100)?;
        check!(
            phone.telem.len() == emitted,
            "TELEM continued after the MTU drop"
        );
        steps.push("MTU 23 again: no TELEM, every fragment ≤ 20 bytes".into());
        observed.push(("ble", "mtu", "247".into()));
    }
    for step in steps {
        ctx.step(step);
    }
    for (key, field, value) in observed {
        ctx.observe_state(key, field, &value);
    }
    Ok(())
}

// ------------------------------------------------------------------ BLE-09

fn ble_09(ctx: &mut Ctx) -> Result<(), Fail> {
    let mut steps: Vec<String> = Vec::new();
    let mut observed: Vec<(&str, &str, String)> = Vec::new();
    {
        let inbox = ctx.dir.join("ble-files/inbox");
        std::fs::create_dir_all(&inbox).map_err(|e| Fail::new(format!("mkdir inbox: {e}")))?;
        let mut bus = connect(&ctx.socket)?;
        seed_state(&mut bus)?;

        let mut nrf = ScriptedNrf::new(&ctx.devices);
        let mut phone = Phone::new();
        let mut svc = Service::new(svc_cfg(&ctx.dir));
        svc.set_boot_ms(0);
        svc.start(0, &mut bus, &mut nrf).map_err(failed)?;
        open_tunnel(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            PATH_OWNER,
            247,
            Some((1, 4, 1)),
        )?;
        hello(&mut svc, &mut bus, &mut nrf, &mut phone, 1)?;
        advance_by(&mut svc, &mut bus, &mut nrf, &mut phone, 100)?;
        check!(
            !phone.telem.is_empty(),
            "no telemetry before the disconnect"
        );

        // A live BULK write session.
        let digest = sha256(b"pending-bytes");
        let opened = request_ok(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            M_FILES_OPEN_WRITE,
            2,
            bc::map([
                ("root", BVal::Text("inbox".into())),
                ("path", BVal::Text("pending.bin".into())),
                ("size", BVal::U64(13)),
                ("sha256", BVal::Bytes(digest.to_vec())),
                ("intent", BVal::Text("create".into())),
            ]),
        )?;
        let session = opened
            .u32_field("session")
            .ok_or_else(|| Fail::new(format!("open_write without session: {opened:?}")))?;
        deliver(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            CH_BULK,
            &bulk::encode_data_frame(session, 0, b"pending"),
        )?;
        check!(svc.bulk().busy(), "the BULK session is not live");

        // Leave one CTRL answer unacknowledged: a live mux would retransmit it
        // at +500 ms, which is exactly what the disconnect must stop.
        let caps = bc::encode(&bc::map([
            ("m", BVal::U64(M_SESSION_CAPABILITIES as u64)),
            ("i", BVal::U64(900)),
            ("p", empty()),
        ]));
        phone.send(
            nrf.dev(),
            svc.session().path,
            CH_CTRL,
            svc.session().max_fragment(),
            &caps,
        )?;
        pump(&mut svc, &mut bus, &mut nrf)?;
        let before = tunnel_out_count(nrf.dev());
        inject(nrf.dev(), &[link_event(LINK_EV_DISCONNECTED, &[])]);
        pump(&mut svc, &mut bus, &mut nrf)?;
        check!(
            !svc.session().hello_received,
            "DISCONNECTED left the session established"
        );
        check!(
            svc.session().role == Role::Anonymous && svc.session().scopes == SCOPE_VIEW,
            "DISCONNECTED left the session scoped"
        );
        check!(
            svc.session().challenge.is_none(),
            "challenge survived the disconnect"
        );
        check!(!svc.bulk().busy(), "BULK sessions survived the disconnect");
        check!(
            svc.mux().next_deadline().is_none(),
            "the mux still has a live deadline after DISCONNECTED"
        );
        let now = svc.now_ms() + 1_000;
        svc.advance_to(now, &mut bus, &mut nrf);
        check!(
            tunnel_out_count(nrf.dev()) == before,
            "a tunnel frame was emitted after DISCONNECTED"
        );
        steps.push("DISCONNECTED dropped session/bulk/mux; nothing retransmitted".into());

        // A new connection is a new session.
        phone.reset_session();
        open_tunnel(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            PATH_OWNER,
            247,
            Some((1, 4, 1)),
        )?;
        hello(&mut svc, &mut bus, &mut nrf, &mut phone, 1)?;
        check!(
            svc.session().role == Role::Owner && svc.session().hello_received,
            "the new connection did not start a fresh owner session"
        );
        advance_by(&mut svc, &mut bus, &mut nrf, &mut phone, 100)?;
        let first = phone.telemetry_values();
        check!(!first.is_empty(), "no telemetry in the new session");
        let seq = phone.telem.first().and_then(|m| m.u64_field("s"));
        check!(
            seq == Some(0),
            "telemetry sequence did not restart: {seq:?}"
        );
        steps.push("reconnect: new owner session, TELEM sequence restarts at 0".into());
        observed.push(("ble", "session", "reset".into()));
    }
    for step in steps {
        ctx.step(step);
    }
    for (key, field, value) in observed {
        ctx.observe_state(key, field, &value);
    }
    Ok(())
}

// ------------------------------------------------------------------ BLE-10

fn ble_10(ctx: &mut Ctx) -> Result<(), Fail> {
    let mut steps: Vec<String> = Vec::new();
    let mut observed: Vec<(&str, &str, String)> = Vec::new();
    {
        let mut bus = connect(&ctx.socket)?;
        let mut nrf = ScriptedNrf::new(&ctx.devices);
        let mut phone = Phone::new();
        let mut svc = Service::new(svc_cfg(&ctx.dir));
        svc.set_boot_ms(0);
        svc.start(0, &mut bus, &mut nrf).map_err(failed)?;
        open_tunnel(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            PATH_OWNER,
            247,
            Some((1, 4, 1)),
        )?;
        hello(&mut svc, &mut bus, &mut nrf, &mut phone, 1)?;

        request_ok(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            M_VEHICLE_REBOOT,
            2,
            empty(),
        )?;
        check!(
            queue(&mut bus, Q_POWER)?.as_deref() == Some("reboot"),
            "vehicle.reboot did not queue scooter:power reboot"
        );
        steps.push("vehicle.reboot → scooter:power ← reboot (Linux reboot)".into());

        request_ok(
            &mut svc,
            &mut bus,
            &mut nrf,
            &mut phone,
            M_VEHICLE_HARD_REBOOT,
            3,
            empty(),
        )?;
        check!(
            queue(&mut bus, Q_POWER)?.as_deref() == Some("hard-reboot"),
            "vehicle.hard_reboot did not queue scooter:power hard-reboot"
        );
        check!(
            queue(&mut bus, Q_POWER)?.is_none(),
            "a power command appeared with no request behind it"
        );
        // The rail cut itself is the nRF's (H3): no in-harness stimulus or
        // observable exists for it, and the scenario does not fabricate one.
        steps.push("vehicle.hard_reboot → scooter:power ← hard-reboot (rail cut is H3)".into());
        observed.push(("power-manager", "reboot", "soft+hard".into()));
    }
    for step in steps {
        ctx.step(step);
    }
    for (key, field, value) in observed {
        ctx.observe_state(key, field, &value);
    }
    Ok(())
}

// ------------------------------------------------------------------ registry

fn settings_empty() -> String {
    String::new()
}

pub static SCENARIOS: &[Scenario] = &[
    Scenario {
        id: "BLE-01",
        title: "fresh SHARE connection: anonymous HELLO with a challenge, then the default telemetry snapshot",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: settings_empty,
        run: ble_01,
    },
    Scenario {
        id: "BLE-02",
        title: "bonded OWNER HELLO grants 0xffff; every scope class is accepted; an unbonded peer is e=3 denied",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: settings_empty,
        run: ble_02,
    },
    Scenario {
        id: "BLE-03",
        title: "default telemetry set: f=true snapshot at HELLO, hz=0 rows silent, subscribe replaces the set",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: settings_empty,
        run: ble_03,
    },
    Scenario {
        id: "BLE-04",
        title: "vehicle.unlock queues scooter:state unlock and answers {}; the state is read back over telemetry",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: settings_empty,
        run: ble_04,
    },
    Scenario {
        id: "BLE-05",
        title: "share redeem: HMAC proof over the challenge, revoked/wrong proofs denied, guest scopes VIEW|RIDE",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: settings_empty,
        run: ble_05,
    },
    Scenario {
        id: "BLE-06",
        title: "file round-trip: BULK chunks under the credit window, SHA-verified publish, resume and abort",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: settings_empty,
        run: ble_06,
    },
    Scenario {
        id: "BLE-07",
        title: "OTA mdb: start → OTA chunks → complete verifies SHA-256, emits ota.progress and queues the bundle",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: settings_empty,
        run: ble_07,
    },
    Scenario {
        id: "BLE-08",
        title: "MTU 247: fragments ≤ min(mtu-3,244) both ways; TELEM suppressed below max_fragment 96",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: settings_empty,
        run: ble_08,
    },
    Scenario {
        id: "BLE-09",
        title: "DISCONNECTED drops session/bulk/telemetry and retransmissions; a new connection starts fresh",
        layer: Layer::H2,
        hw: Hw::N,
        corpus: true,
        settings_toml: settings_empty,
        run: ble_09,
    },
    Scenario {
        id: "BLE-10",
        title: "power control: vehicle.reboot/hard_reboot queue scooter:power; the rail cut is the nRF's",
        layer: Layer::H2,
        hw: Hw::Y,
        corpus: true,
        settings_toml: settings_empty,
        run: ble_10,
    },
];
