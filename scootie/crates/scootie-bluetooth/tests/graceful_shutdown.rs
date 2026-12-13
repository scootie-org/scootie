//! Graceful shutdown: installs SIGINT/SIGTERM and `ShutdownNRF52` disables the
//! nRF data stream before restoring the 115200 boot baud, so a restart finds
//! the nRF at the rate the new process initialises with. These tests drive the
//! real `Service` against a recording wire and spawn the real binary against a
//! pty.

use std::collections::VecDeque;
use std::ffi::CStr;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use scootie_bluetooth::cbor::{self, Value};
use scootie_bluetooth::consts::*;
use scootie_bluetooth::link::{LinkError, NrfLink};
use scootie_bluetooth::usock::{self, Decoder};
use scootie_bluetooth::{Config, Service};
use scootie_bus::broker::{self, Broker};
use scootie_bus::client::Client;
use scootie_bus::settings::Schema;

// ------------------------------------------------------------------ test bus

struct TestBus {
    dir: PathBuf,
    socket: PathBuf,
}

impl TestBus {
    fn new(tag: &str) -> TestBus {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "scootie-bt-shutdown-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("bus.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let broker = Arc::new(Broker::new(Schema::load(), dir.join("settings.toml")));
        broker.seed_settings().unwrap();
        std::thread::spawn(move || {
            let _ = broker::serve(broker, listener);
        });
        TestBus { dir, socket }
    }
}

impl Drop for TestBus {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// ------------------------------------------------------------------ wire double

struct RecordingLink {
    written: Vec<(u64, u16, u16, Value)>,
    raw: Vec<Vec<u8>>,
    reopens: Vec<u32>,
    clock: u64,
    rx: VecDeque<Vec<u8>>,
}

impl RecordingLink {
    fn new() -> RecordingLink {
        RecordingLink {
            written: Vec::new(),
            raw: Vec::new(),
            reopens: Vec::new(),
            clock: 0,
            rx: VecDeque::new(),
        }
    }

    fn count(&self, msg_type: u16, subtype_abs: u16) -> usize {
        self.written
            .iter()
            .filter(|(_, ty, sub, _)| *ty == msg_type && *sub == subtype_abs)
            .count()
    }
}

fn decode_one(bytes: &[u8]) -> (u16, u16, Value) {
    let mut decoder = Decoder::new();
    let mut frames = Vec::new();
    decoder.push(bytes, &mut frames);
    let frame = frames.first().expect("a complete frame");
    let entries = cbor::decode(&frame.payload).expect("CBOR payload");
    let e = entries.first().expect("one entry");
    (e.msg_type, e.subtype, e.value.clone())
}

impl NrfLink for RecordingLink {
    fn open(&mut self) -> Result<(), LinkError> {
        Ok(())
    }
    fn close(&mut self) {}
    fn write(&mut self, bytes: &[u8]) -> Result<(), LinkError> {
        let (ty, sub, value) = decode_one(bytes);
        self.written.push((self.clock, ty, sub, value));
        self.raw.push(bytes.to_vec());
        Ok(())
    }
    fn read(&mut self) -> Result<Option<Vec<u8>>, LinkError> {
        Ok(self.rx.pop_front())
    }
    fn reopen_at_baud(&mut self, baud: u32) -> Result<(), LinkError> {
        self.reopens.push(baud);
        Ok(())
    }
    fn pace(&mut self, ms: u64) {
        self.clock += ms;
    }
}

/// Encode one decoded frame for the wire (the subtype is relative; the CBOR
/// encoder adds the message type).
fn frame(msg_type: u16, subtype: u16, value: &Value) -> Vec<u8> {
    let payload = cbor::encode(msg_type, subtype, value);
    usock::encode_frame((msg_type & 0xFF) as u8, &payload).unwrap()
}

/// Drive CAPS → BAUD_SET → reopen → PING to the verified 1 Mbaud keepalive.
fn negotiate(svc: &mut Service, bus: &mut Client, link: &mut RecordingLink) {
    svc.start(0, bus, link).unwrap();
    assert_eq!(svc.link_manager().current_baud(), LINK_BAUD_DEFAULT);

    link.rx.push_back(frame(
        T_LINK,
        S_LINK_CAPS,
        &Value::U64(LINK_CAP_BAUD_1M as u64),
    ));
    svc.pump(bus, link).unwrap();

    link.rx.push_back(frame(
        T_LINK,
        S_LINK_BAUD_SET,
        &Value::U64(LINK_BAUD_FAST as u64),
    ));
    svc.pump(bus, link).unwrap();
    assert_eq!(svc.link_manager().current_baud(), LINK_BAUD_FAST);

    let nonce = link
        .written
        .iter()
        .rev()
        .find(|(_, ty, sub, _)| *ty == T_LINK && *sub == T_LINK + S_LINK_PING)
        .and_then(|(_, _, _, v)| v.as_u64())
        .expect("the upshift sends a PING");
    link.rx
        .push_back(frame(T_LINK, S_LINK_PING, &Value::U64(nonce)));
    svc.pump(bus, link).unwrap();
}

// ------------------------------------------------------------------ shutdown

#[test]
fn shutdown_disables_stream_then_restores_boot_baud() {
    let bus = TestBus::new("order");
    let mut client = Client::connect(&bus.socket).unwrap();
    let mut svc = Service::new(Config::default());
    let mut link = RecordingLink::new();
    negotiate(&mut svc, &mut client, &mut link);
    assert_eq!(link.reopens, vec![LINK_BAUD_FAST]);

    let before = link.written.len();
    svc.shutdown(&mut client, &mut link);

    // Exactly two frames: the data-stream disable, then the boot-baud request.
    assert_eq!(
        link.written.len(),
        before + 2,
        "shutdown wrote {:?}",
        &link.written[before..]
    );
    let (disable_at, ty, sub, value) = &link.written[before];
    assert_eq!(
        (*ty, *sub),
        (T_DATA_STREAM, T_DATA_STREAM + S_DATA_STREAM_ENABLE)
    );
    assert_eq!(value.as_u64(), Some(0), "the data stream must be disabled");
    let (baud_at, ty, sub, value) = &link.written[before + 1];
    assert_eq!((*ty, *sub), (T_LINK, T_LINK + S_LINK_BAUD_SET));
    assert_eq!(value.as_u64(), Some(LINK_BAUD_DEFAULT as u64));

    // The BAUD_SET stays behind the stream-disable frame by the 50 ms pace.
    assert_eq!(*baud_at - *disable_at, INIT_FRAME_SPACING_MS);

    // Exact frame bytes, the same encoding the init sequence uses.
    let expect_disable = usock::try_encode_frame(
        T_DATA_STREAM as u8,
        &cbor::encode(T_DATA_STREAM, S_DATA_STREAM_ENABLE, &Value::U64(0)),
    )
    .unwrap();
    let expect_baud = usock::try_encode_frame(
        T_LINK as u8,
        &cbor::encode(
            T_LINK,
            S_LINK_BAUD_SET,
            &Value::U64(LINK_BAUD_DEFAULT as u64),
        ),
    )
    .unwrap();
    assert_eq!(link.raw[before], expect_disable);
    assert_eq!(link.raw[before + 1], expect_baud);

    // The port is reopened at the boot rate, wire-silently (no PING).
    assert_eq!(&link.reopens[1..], &[LINK_BAUD_DEFAULT]);
    assert_eq!(svc.link_manager().current_baud(), LINK_BAUD_DEFAULT);
    assert!(svc.link_manager().stopped());
    assert_eq!(
        link.count(T_LINK, T_LINK + S_LINK_PING),
        1,
        "no shutdown PING"
    );
}

#[test]
fn shutdown_is_idempotent_and_wire_silent_once_stopped() {
    let bus = TestBus::new("idempotent");
    let mut client = Client::connect(&bus.socket).unwrap();
    let mut svc = Service::new(Config::default());
    let mut link = RecordingLink::new();
    negotiate(&mut svc, &mut client, &mut link);

    svc.shutdown(&mut client, &mut link);
    let written = link.written.len();
    let raw = link.raw.len();
    let reopens = link.reopens.clone();

    svc.shutdown(&mut client, &mut link);
    svc.shutdown(&mut client, &mut link);
    assert_eq!(link.written.len(), written, "a stopped link stays silent");
    assert_eq!(link.raw.len(), raw);
    assert_eq!(link.reopens, reopens, "no second retune");
    assert!(svc.link_manager().stopped());
}

// ------------------------------------------------------------------ binary

/// `posix_openpt` pair: the binary's `/dev/ttymxc1` is this pty slave, and the
/// test reads the nRF side from the master.
fn open_pty() -> (libc::c_int, String) {
    let master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
    assert!(
        master >= 0,
        "posix_openpt: {}",
        std::io::Error::last_os_error()
    );
    assert_eq!(unsafe { libc::grantpt(master) }, 0);
    assert_eq!(unsafe { libc::unlockpt(master) }, 0);
    let name = unsafe { libc::ptsname(master) };
    assert!(!name.is_null(), "ptsname failed");
    let slave = unsafe { CStr::from_ptr(name) }
        .to_string_lossy()
        .into_owned();
    (master, slave)
}

fn set_nonblocking(fd: libc::c_int) {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    assert!(flags >= 0);
    assert_eq!(
        unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
        0
    );
}

/// Read whatever the binary wrote within `timeout_ms` (then whatever is
/// already buffered); empty on timeout/HUP.
fn read_frames(
    master: libc::c_int,
    decoder: &mut Decoder,
    buf: &mut [u8],
    timeout_ms: libc::c_int,
) -> Vec<(u16, u16, Value)> {
    let mut frames = Vec::new();
    let mut pfd = libc::pollfd {
        fd: master,
        events: libc::POLLIN,
        revents: 0,
    };
    let mut wait = timeout_ms;
    let mut wire = Vec::new();
    loop {
        let r = unsafe { libc::poll(&mut pfd, 1, wait) };
        if r <= 0 {
            break;
        }
        let n = unsafe { libc::read(master, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n <= 0 {
            break;
        }
        wire.clear();
        decoder.push(&buf[..n as usize], &mut wire);
        for f in &wire {
            let entries = cbor::decode(&f.payload).expect("CBOR payload");
            let e = entries.first().expect("one entry");
            frames.push((e.msg_type, e.subtype, e.value.clone()));
        }
        pfd.revents = 0;
        wait = 0;
    }
    frames
}

fn spawn_shutdown_child(socket: &std::path::Path, slave: &str, dir: &std::path::Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_scootie-bluetooth"))
        .args([
            "--socket",
            socket.to_str().unwrap(),
            "--serial",
            slave,
            "--baud",
            "115200",
            "--no-auto-update",
            "--firmware-dir",
            dir.to_str().unwrap(),
            "--ota-staging-dir",
            dir.to_str().unwrap(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn scootie-bluetooth")
}

#[test]
fn sigterm_runs_shutdown_and_exits_zero() {
    let bus = TestBus::new("sigterm");
    let (master, slave) = open_pty();
    set_nonblocking(master);
    let mut child = spawn_shutdown_child(&bus.socket, &slave, &bus.dir);
    let mut decoder = Decoder::new();
    let mut buf = [0u8; 4096];

    // Wait for the CAPS probe: by then the init sequence has left the wire, so
    // the signal cannot land in the middle of it.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut saw_caps = false;
    while Instant::now() < deadline {
        for (ty, sub, _) in read_frames(master, &mut decoder, &mut buf, 50) {
            if ty == T_LINK && sub == T_LINK + S_LINK_CAPS {
                saw_caps = true;
            }
        }
        if saw_caps {
            break;
        }
    }
    assert!(saw_caps, "the binary never probed LINK_CAPS");

    // Drain what is already on the wire; the probe retry is 300 ms away, so
    // no retry races the signal.
    let _ = read_frames(master, &mut decoder, &mut buf, 20);
    assert_eq!(
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) },
        0
    );

    let mut after: Vec<(u16, u16, Value)> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut status = None;
    let mut quiet_since: Option<Instant> = None;
    while Instant::now() < deadline {
        after.extend(read_frames(master, &mut decoder, &mut buf, 50));
        if status.is_none() {
            status = child.try_wait().unwrap();
        }
        if status.is_some() {
            match quiet_since {
                None => quiet_since = Some(Instant::now()),
                Some(t) if t.elapsed() >= Duration::from_millis(300) => break,
                _ => {}
            }
        }
    }
    let status = match status {
        Some(s) => s,
        None => child.wait().expect("wait for scootie-bluetooth"),
    };
    assert_eq!(status.code(), Some(0), "SIGTERM must exit cleanly");

    assert_eq!(after.len(), 1, "post-signal wire traffic: {after:?}");
    let (ty, sub, value) = &after[0];
    assert_eq!(
        (*ty, *sub),
        (T_DATA_STREAM, T_DATA_STREAM + S_DATA_STREAM_ENABLE)
    );
    assert_eq!(value.as_u64(), Some(0), "the data stream must be disabled");
}
