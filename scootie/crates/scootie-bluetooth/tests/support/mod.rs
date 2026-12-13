//! Shared harness for the tunnel integration tests: a real in-process broker,
//! a recording USOCK link and helpers that speak the `0xB6`/`0xB7`/`0xB8`
//! framing the nRF relays.
#![allow(dead_code)]

use std::collections::VecDeque;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use scootie_bluetooth::ble_cbor::{self, Value};
use scootie_bluetooth::consts::*;
use scootie_bluetooth::link::{LinkError, NrfLink};
use scootie_bluetooth::mux::Fragment;
use scootie_bluetooth::usock::{self, Decoder};
use scootie_bluetooth::{Config, Service};
use scootie_bus::broker::Broker;
use scootie_bus::client::Client;
use scootie_bus::settings::Schema;

static SEQ: AtomicU32 = AtomicU32::new(0);

pub struct TestBus {
    pub client: Client,
    pub dir: PathBuf,
    broker: Arc<Broker>,
}

impl TestBus {
    pub fn new(tag: &str) -> TestBus {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("scootie-tunnel-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("bus.sock");
        let listener = UnixListener::bind(&socket).expect("bind bus socket");
        let broker = Arc::new(Broker::new(Schema::load(), dir.join("settings.toml")));
        let served = Arc::clone(&broker);
        std::thread::spawn(move || {
            let _ = scootie_bus::broker::serve(served, listener);
        });
        let client = Client::connect(&socket).expect("connect broker");
        TestBus {
            client,
            dir,
            broker,
        }
    }
}

impl TestBus {
    /// Publish the settings schema defaults; the keycard lists read them.
    pub fn seed_settings(&self) {
        self.broker.seed_settings().expect("seed settings");
    }
}

impl Drop for TestBus {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[derive(Default)]
pub struct WireLink {
    pub frames: Vec<(u8, Vec<u8>)>,
    pub rx: VecDeque<Vec<u8>>,
    /// The next msg_id this side assigns, per channel (one direction).
    pub next_msg: std::collections::BTreeMap<u8, u16>,
    /// Service msg_ids this peer has already ACKed.
    pub acked: std::collections::BTreeSet<(u8, u16)>,
    /// Fragments seen per `(channel, msg_id)` and the message's last index.
    pub parts: std::collections::BTreeMap<(u8, u16), std::collections::BTreeSet<u16>>,
    pub last_idx: std::collections::BTreeMap<(u8, u16), u16>,
}

impl NrfLink for WireLink {
    fn open(&mut self) -> Result<(), LinkError> {
        Ok(())
    }
    fn close(&mut self) {}
    fn write(&mut self, bytes: &[u8]) -> Result<(), LinkError> {
        let mut decoder = Decoder::new();
        let mut frames = Vec::new();
        decoder.push(bytes, &mut frames);
        for frame in frames {
            self.frames.push((frame.id, frame.payload));
        }
        Ok(())
    }
    fn read(&mut self) -> Result<Option<Vec<u8>>, LinkError> {
        Ok(self.rx.pop_front())
    }
    fn reopen_at_baud(&mut self, _baud: u32) -> Result<(), LinkError> {
        Ok(())
    }
    fn pace(&mut self, _ms: u64) {}
}

impl WireLink {
    pub fn of(&self, id: u8) -> Vec<Vec<u8>> {
        self.frames
            .iter()
            .filter(|(f, _)| *f == id)
            .map(|(_, p)| p.clone())
            .collect()
    }

    /// Fragments sent over `0xB7`, as `[path][fragment]` payloads.
    pub fn tunnel_out(&self) -> Vec<Vec<u8>> {
        self.of(T_BLE_TUNNEL_OUT)
    }
}

/// A started service with the tunnel gate open.
pub fn start_service(tag: &str) -> (TestBus, Service, WireLink) {
    let mut bus = TestBus::new(tag);
    let dir = bus.dir.clone();
    let mut svc = Service::new(Config {
        staging_dir: dir.join("ota"),
        log_bundles_dir: dir.join("logs"),
        ble_inbox_dir: dir.join("inbox"),
        data_dir: dir.join("ble"),
        root_password: scootie_bluetooth::root_password::RootPasswordPaths {
            hash_path: dir.join("root-password.hash"),
            shadow_template: dir.join("shadow.default"),
            runtime_shadow: dir.join("shadow"),
            restart_ssh: false,
        },
        ..Config::default()
    });
    std::fs::create_dir_all(dir.join("logs")).unwrap();
    std::fs::create_dir_all(dir.join("inbox")).unwrap();
    std::fs::create_dir_all(dir.join("ble")).unwrap();
    let mut link = WireLink::default();
    svc.start(0, &mut bus.client, &mut link).unwrap();
    enable_tunnel(&mut svc, &mut bus.client, &mut link);
    (bus, svc, link)
}

/// Answer the caps probe with `LINK_CAP_TUNNEL` so the 0xB6/0xB7 gate opens.
pub fn enable_tunnel(svc: &mut Service, bus: &mut Client, link: &mut WireLink) {
    let frame = usock::encode_frame(
        T_LINK as u8,
        &scootie_bluetooth::cbor::encode(
            T_LINK,
            S_LINK_CAPS,
            &scootie_bluetooth::cbor::Value::U64((LINK_CAP_TUNNEL) as u64),
        ),
    )
    .unwrap();
    link.rx.push_back(frame);
    svc.pump(bus, link).unwrap();
    assert!(svc.tunnel_ready(), "the caps gate must open");
}

/// Feed one `0xB8` link event and let the service apply it.
pub fn link_event(svc: &mut Service, bus: &mut Client, link: &mut WireLink, payload: &[u8]) {
    svc.handle_frame(T_BLE_LINK, payload, bus, link).unwrap();
}

pub fn connected(mtu: u16) -> Vec<u8> {
    let mut v = vec![LINK_EV_CONNECTED];
    v.extend_from_slice(&mtu.to_le_bytes());
    v.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
    v.extend_from_slice(&[1, 1, 1, 1]);
    v
}

pub fn tx_ready(path: u8, mtu: u16) -> Vec<u8> {
    let mut v = vec![LINK_EV_TX_READY, path];
    v.extend_from_slice(&mtu.to_le_bytes());
    v
}

pub fn sec_changed(sm: u8, lv: u8, bonded: u8) -> Vec<u8> {
    vec![LINK_EV_SEC_CHANGED, sm, lv, bonded]
}

pub fn mtu_changed(mtu: u16) -> Vec<u8> {
    let mut v = vec![LINK_EV_MTU_CHANGED];
    v.extend_from_slice(&mtu.to_le_bytes());
    v
}

/// Send one already-encoded fragment over `0xB6`.
pub fn write_fragment(
    svc: &mut Service,
    bus: &mut Client,
    link: &mut WireLink,
    path: u8,
    fragment: &[u8],
) {
    let mut payload = vec![path];
    payload.extend_from_slice(fragment);
    svc.handle_frame(T_BLE_TUNNEL_IN, &payload, bus, link)
        .unwrap();
}

/// ACK every reliable message the service has sent and return credits, as the
/// real peer does; without it the service's 4-message window fills up.
pub fn peer_ack(svc: &mut Service, bus: &mut Client, link: &mut WireLink) {
    peer_ack_on(svc, bus, link, PATH_OWNER);
}

pub fn peer_ack_on(svc: &mut Service, bus: &mut Client, link: &mut WireLink, path: u8) {
    let mut pending: Vec<(u8, u16)> = Vec::new();
    for payload in link.tunnel_out() {
        let Some((&p, fragment)) = payload.split_first() else {
            continue;
        };
        if p != path {
            continue;
        }
        let Ok(fragment) = Fragment::decode(fragment) else {
            continue;
        };
        if !matches!(fragment.channel, CH_CTRL | CH_BULK | CH_OTA) {
            continue;
        }
        let key = (fragment.channel, fragment.msg_id);
        link.parts.entry(key).or_default().insert(fragment.frag_idx);
        if fragment.flags & FRAG_LAST != 0 {
            link.last_idx.insert(key, fragment.frag_idx);
        }
        // A real peer ACKs a message only once it is whole; ACKing early
        // retires the sender's in-flight copy mid-message.
        let complete = link
            .last_idx
            .get(&key)
            .is_some_and(|last| (0..=*last).all(|i| link.parts[&key].contains(&i)));
        if complete && link.acked.insert(key) {
            pending.push(key);
        }
    }
    for (channel, msg_id) in pending {
        let ack = scootie_bluetooth::mux::LinkFrame::Ack { channel, msg_id };
        let fragment = Fragment {
            channel: CH_LINK,
            flags: FRAG_FIRST | FRAG_LAST,
            msg_id: 0,
            frag_idx: 0,
            payload: ack.encode(),
        };
        write_fragment(svc, bus, link, path, &fragment.encode());
    }
    // Restore credits in one window per reliable channel.
    for channel in [CH_CTRL, CH_BULK, CH_OTA] {
        let window = scootie_bluetooth::mux::LinkFrame::Window {
            channel,
            credits: scootie_bluetooth::mux::FRAGMENT_CREDITS,
        };
        let fragment = Fragment {
            channel: CH_LINK,
            flags: FRAG_FIRST | FRAG_LAST,
            msg_id: 0,
            frag_idx: 0,
            payload: window.encode(),
        };
        write_fragment(svc, bus, link, path, &fragment.encode());
    }
}

pub fn send_message(
    svc: &mut Service,
    bus: &mut Client,
    link: &mut WireLink,
    path: u8,
    channel: u8,
    bytes: &[u8],
) {
    let counter = link.next_msg.entry(channel).or_insert(0);
    let msg_id = *counter;
    *counter = counter.wrapping_add(1);
    let fragment = Fragment {
        channel,
        flags: FRAG_FIRST | FRAG_LAST,
        msg_id,
        frag_idx: 0,
        payload: bytes.to_vec(),
    };
    write_fragment(svc, bus, link, path, &fragment.encode());
}

/// Every complete CTRL message the service wrote, reassembled in order.
pub fn ctrl_responses(link: &WireLink) -> Vec<Value> {
    let mut out: Vec<(u16, Vec<u8>)> = Vec::new();
    for payload in link.tunnel_out() {
        let Some((_, fragment)) = payload.split_first() else {
            continue;
        };
        let Ok(fragment) = Fragment::decode(fragment) else {
            continue;
        };
        if fragment.channel != CH_CTRL || fragment.flags & FRAG_LAST == 0 && fragment.frag_idx > 0 {
            continue;
        }
        match out.iter_mut().find(|(id, _)| *id == fragment.msg_id) {
            Some((_, body)) => body.extend_from_slice(&fragment.payload),
            None => out.push((fragment.msg_id, fragment.payload)),
        }
    }
    out.into_iter()
        .filter_map(|(_, body)| ble_cbor::decode(&body).ok())
        .collect()
}

/// Split a long CTRL reply into its fragments (for the `halves` assertions).
pub fn ctrl_fragment_lengths(link: &WireLink) -> Vec<usize> {
    link.tunnel_out()
        .into_iter()
        .filter_map(|payload| {
            let (_, fragment) = payload.split_first()?;
            let fragment = Fragment::decode(fragment).ok()?;
            (fragment.channel == CH_CTRL).then_some(fragment.payload.len())
        })
        .collect()
}

/// Send one CBOR request and pump; returns the decoded response envelope.
pub fn rpc(
    svc: &mut Service,
    bus: &mut Client,
    link: &mut WireLink,
    path: u8,
    method: u16,
    req_id: u32,
    p: Value,
) -> Value {
    let request = ble_cbor::map([
        ("m", Value::U64(method as u64)),
        ("i", Value::U64(req_id as u64)),
        ("p", p),
    ]);
    let bytes = ble_cbor::encode(&request);
    let before = link.frames.len();
    send_message(svc, bus, link, path, CH_CTRL, &bytes);
    svc.pump(bus, link).unwrap();
    // Let the peer ACK and window, which releases a response split across
    // several credit windows (a large reply at a small MTU).
    for _ in 0..16 {
        peer_ack_on(svc, bus, link, path);
        svc.pump(bus, link).unwrap();
    }
    // Decode only the frames this call produced.
    let saved = std::mem::take(&mut link.frames);
    let produced: Vec<(u8, Vec<u8>)> = saved[before.min(saved.len())..].to_vec();
    link.frames = saved;
    // Reassemble every complete CTRL message this call produced.
    let mut bodies: Vec<(u16, Vec<u8>)> = Vec::new();
    for (_, payload) in produced.iter().filter(|(id, _)| *id == T_BLE_TUNNEL_OUT) {
        let Some((_path, fragment)) = payload.split_first() else {
            continue;
        };
        let Ok(fragment) = Fragment::decode(fragment) else {
            continue;
        };
        if fragment.channel != CH_CTRL {
            continue;
        }
        match bodies.iter_mut().find(|(id, _)| *id == fragment.msg_id) {
            Some((_, body)) => body.extend_from_slice(&fragment.payload),
            None => bodies.push((fragment.msg_id, fragment.payload)),
        }
    }
    let response = bodies
        .into_iter()
        .filter_map(|(_, body)| ble_cbor::decode(&body).ok())
        .find(|value| value.u64_field("i") == Some(req_id as u64))
        .unwrap_or(Value::Null);
    if response == Value::Null {
        let ids: Vec<(usize, u8, u8, u16, Option<u16>)> = produced
            .iter()
            .filter(|(id, _)| *id == T_BLE_TUNNEL_OUT)
            .filter_map(|(_, payload)| {
                let (path, fragment) = payload.split_first()?;
                let f = Fragment::decode(fragment).ok()?;
                let i = ble_cbor::decode(&f.payload)
                    .ok()
                    .and_then(|v| v.u64_field("i"))
                    .map(|v| v as u16);
                Some((payload.len(), *path, f.channel, f.msg_id, i))
            })
            .collect();
        eprintln!("no response for req {req_id}; produced {ids:?}");
        eprintln!("fragment lengths: {:?}", ctrl_fragment_lengths(link));
    }
    response
}

pub fn path_of(dir: &Path, child: &str) -> PathBuf {
    dir.join(child)
}
