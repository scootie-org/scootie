//! Local `.zck` installation: `scootie-update` serves a local `.zck` in place
//! and logs the download estimate before the install and actual transfer after.
//!
//! The evidence this file is the acceptance test for:
//!
//! * a local `.zck` is served through the loopback range server by the
//!   local-file source (`source=local-file`), read in place — never staged;
//! * the estimate line is emitted **before** the first byte is fetched and its
//!   total is the zchunk plan's body byte count (the header is not part of it,
//!   so it cannot be a file-size guess);
//! * the actual line is emitted after completion, success or terminal failure,
//!   and `fetched + reused == total` for both the estimate and the actual.
//!
//! The zchunk fixture is built here from the documented header framing
//! (`tools/release-publish.py` `parse_zck_header`): a `.zck` produced by
//! `zck -u --chunk-hash-type sha256` with no dictionary.

use std::cell::RefCell;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use scootie_bus::broker::{self, Broker, Val};
use scootie_bus::client::Client;
use scootie_bus::settings::Schema;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_update::bus::update_queue;
use scootie_update::config::{Component, ServiceConfig};
use scootie_update::device::{
    DeviceError, ProbeResult, ReleaseIndex, UpdateObservation, UpdateState, UpdateTransport,
};
use scootie_update::range::cache::RangeCache;
use scootie_update::range::RangeSet;
use scootie_update::service::RangeBackend;
use scootie_update::swupdate::SourceKind;
use scootie_update::Service;

// ------------------------------------------------------------------- logging

/// Every log record of the thread currently running a test. The service runs
/// synchronously on that thread, so this is the service's own log. The thread
/// changes between tests, so the filter is a mutex, not a one-time set.
struct Capture(Mutex<Vec<String>>, Mutex<Option<std::thread::ThreadId>>);

static CAPTURE: Capture = Capture(Mutex::new(Vec::new()), Mutex::new(None));

impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }
    fn log(&self, record: &log::Record<'_>) {
        let selected = *self.1.lock().unwrap_or_else(|e| e.into_inner());
        if selected == Some(std::thread::current().id()) {
            self.0
                .lock()
                .unwrap()
                .push(format!("{} {}", record.level(), record.args()));
        }
    }
    fn flush(&self) {}
}

/// The capturing tests share one buffer and one logger; serialise them.
static SERIAL: Mutex<()> = Mutex::new(());

fn capture() -> MutexGuard<'static, ()> {
    let guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    *CAPTURE.1.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::thread::current().id());
    let _ = log::set_logger(&CAPTURE);
    log::set_max_level(log::LevelFilter::Info);
    CAPTURE.0.lock().unwrap().clear();
    guard
}

fn lines() -> Vec<String> {
    CAPTURE.0.lock().unwrap().clone()
}

fn find(lines: &[String], needle: &str) -> Option<(usize, String)> {
    lines
        .iter()
        .enumerate()
        .find(|(_, line)| line.contains(needle))
        .map(|(at, line)| (at, line.clone()))
}

fn kv(line: &str, key: &str) -> u64 {
    let prefix = format!("{key}=");
    line.split_whitespace()
        .find_map(|token| token.strip_prefix(&prefix))
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| panic!("{key}= is not a number in {line:?}"))
}

// ---------------------------------------------------------- zchunk fixture

/// zchunk's compressed integer: 7 bits per byte, the top bit marks the last.
fn ci(value: u64, out: &mut Vec<u8>) {
    let mut value = value;
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte | 0x80);
            return;
        }
        out.push(byte);
    }
}

struct Fixture {
    bytes: Vec<u8>,
    /// The chunk body ranges of the file: `(start, len)`.
    body: Vec<(u64, u64)>,
    total: u64,
    header_len: u64,
}

/// One `.zck`: the documented header (`\0ZCK1`, sha256 chunk digests over the
/// uncompressed bytes — flag 4) followed by the chunk bodies.
fn fixture(chunks: &[&[u8]]) -> Fixture {
    let mut index = Vec::new();
    ci(1, &mut index); // chunk hash type: sha256
    ci(chunks.len() as u64, &mut index);
    for (number, chunk) in chunks.iter().enumerate() {
        index.extend_from_slice(&[number as u8; 32]); // chunk digest
        index.extend_from_slice(&[0xa0u8.wrapping_add(number as u8); 32]); // uncompressed
                                                                           // The first chunk of a dictionary-less .zck is the empty dictionary.
        let len = if number == 0 { 0 } else { chunk.len() as u64 };
        ci(len, &mut index); // compressed length
        ci(len, &mut index); // uncompressed length
    }
    // Everything after the header-size field: the two 32-byte checksums, the
    // flag/compression integers, the index size and the index.
    let mut tail = Vec::new();
    ci(4, &mut tail); // uncompressed-digest flag, no streams, no optional fields
    ci(2, &mut tail); // zstd
    ci(index.len() as u64, &mut tail);
    tail.extend_from_slice(&index);

    let mut header = Vec::new();
    header.extend_from_slice(b"\0ZCK1");
    ci(1, &mut header); // overall checksum: sha256
                        // The field excludes the header checksum that follows it, exactly as
                        // `tools/release-publish.py` reads it (cross-checked against real `zck`
                        // output in `tests/real_zck.rs`).
    ci(32 + tail.len() as u64, &mut header); // the header size field
    header.extend_from_slice(&[0u8; 32]); // header checksum
    header.extend_from_slice(&[0u8; 32]); // data checksum
    header.extend_from_slice(&tail);

    let header_len = header.len() as u64;
    let mut bytes = header;
    let mut body = Vec::new();
    let mut start = header_len;
    for (number, chunk) in chunks.iter().enumerate() {
        if number == 0 {
            continue;
        }
        bytes.extend_from_slice(chunk);
        body.push((start, chunk.len() as u64));
        start += chunk.len() as u64;
    }
    let total = start - header_len;
    Fixture {
        bytes,
        body,
        total,
        header_len,
    }
}

fn chunks() -> Vec<Vec<u8>> {
    // Index 0 is the empty dictionary chunk; the rest are the image bodies.
    vec![
        Vec::new(),
        vec![0x41; 1024],
        vec![0x42; 1024],
        vec![0x43; 1024],
    ]
}

// ------------------------------------------------------------------- the rig

const SWU_NAME: &str = "scootie-mdb-v6.swu";
const ZCK_NAME: &str = "scootie-mdb-v6.img.zck";

struct Rig {
    _broker: Arc<Broker>,
    client: RefCell<Client>,
    socket: PathBuf,
    dir: PathBuf,
}

impl Rig {
    fn new() -> Rig {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "local-zck-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("bus.sock");
        let broker = Arc::new(Broker::new(Schema::load(), dir.join("settings.toml")));
        broker.seed_settings().expect("seed settings");
        let listener = broker::bind(&path).expect("bind broker");
        let serving = Arc::clone(&broker);
        std::thread::spawn(move || {
            let _ = broker::serve(serving, listener);
        });
        let client = Client::connect(&path).expect("connect broker");
        Rig {
            _broker: broker,
            client: RefCell::new(client),
            socket: path,
            dir,
        }
    }

    fn bus(&self) -> std::cell::RefMut<'_, Client> {
        self.client.borrow_mut()
    }

    fn ota(&self, name: &str) -> Option<String> {
        self.bus()
            .state_get(StateKey::Ota)
            .ok()
            .and_then(|h| h.get(&format!("{name}:mdb")).map(text))
    }

    fn error(&self) -> Option<String> {
        self.ota("error")
    }

    fn send(&self, payload: &str) {
        self.bus()
            .queue_send(&update_queue(Component::Mdb), payload.as_bytes())
            .expect("queue ota-install");
    }
}

fn text(val: &Val) -> String {
    match val {
        Val::Text(t) => t.clone(),
        Val::Int(i) => i.to_string(),
        Val::Bool(b) => b.to_string(),
        Val::Absent => String::new(),
        Val::Float(f) => f.to_string(),
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A free loopback port for the service's range server (the shipped service
/// uses 9180; the test only needs *a* port the transport can reach).
fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
    listener.local_addr().expect("addr").port()
}

fn get(addr: SocketAddr, range: (u64, u64)) -> Vec<u8> {
    let mut stream = TcpStream::connect(addr).expect("connect range server");
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .expect("timeout");
    write!(
        stream,
        "GET /current.zck HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes={}-{}\r\nConnection: close\r\n\r\n",
        range.0, range.1
    )
    .expect("write request");
    let mut response = Vec::new();
    stream.read_to_end(&mut response).expect("read response");
    let split = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("response head");
    let head = String::from_utf8_lossy(&response[..split]).to_string();
    assert!(
        head.starts_with("HTTP/1.1 206"),
        "206 expected, got {head:?}"
    );
    response[split + 4..].to_vec()
}

// ------------------------------------------------------------- the transport

#[derive(Default)]
struct Model {
    /// Body ranges the installer asks the loopback server for.
    ranges: Vec<(u64, u64)>,
    /// Fail the install before this range index (`None` = succeed).
    fail_at: Option<usize>,
    /// The number of captured log lines when the install began.
    log_mark: Option<usize>,
    source: Option<SourceKind>,
    artifacts: Vec<String>,
    received: u64,
}

struct Scripted {
    model: RefCell<Model>,
    /// The loopback port the service bound (a free one in the test).
    port: u16,
}

impl Scripted {
    fn new(model: Model, port: u16) -> Scripted {
        Scripted {
            model: RefCell::new(model),
            port,
        }
    }
    fn borrow(&self) -> std::cell::RefMut<'_, Model> {
        self.model.borrow_mut()
    }
}

impl UpdateTransport for Scripted {
    fn release_index(&mut self) -> Result<ReleaseIndex, DeviceError> {
        Ok(ReleaseIndex::default())
    }
    fn local_file_size(&mut self, path: &str) -> Result<Option<u64>, DeviceError> {
        Ok(std::fs::metadata(path).ok().map(|m| m.len()))
    }
    fn download_open(&mut self, _u: &str, _d: &str, _r: u64) -> Result<u64, DeviceError> {
        Ok(15)
    }
    fn download_step(&mut self, _u: &str, _m: u64) -> Result<(u64, bool), DeviceError> {
        Ok((15, true))
    }
    fn verify_sha256(&mut self, path: &str, expected: &str) -> Result<(), DeviceError> {
        use sha2::{Digest, Sha256};
        let data = std::fs::read(path).map_err(|e| DeviceError::Missing(e.to_string()))?;
        let actual: String = Sha256::digest(&data)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let expected = expected.trim_start_matches("sha256:").to_ascii_lowercase();
        if actual == expected {
            Ok(())
        } else {
            Err(DeviceError::ChecksumMismatch(format!(
                "expected {expected}, got {actual}"
            )))
        }
    }
    fn install(&mut self, artifact: &str, source: SourceKind) -> Result<(), DeviceError> {
        let ranges = self.borrow().ranges.clone();
        {
            let mut model = self.borrow();
            model.artifacts.push(artifact.to_string());
            model.source = Some(source);
            model.log_mark = Some(lines().len());
        }
        assert_eq!(source, SourceKind::LocalFile, "a local .zck is local-file");
        let addr = SocketAddr::from(([127, 0, 0, 1], self.port));
        for (number, range) in ranges.iter().enumerate() {
            if self.borrow().fail_at == Some(number) {
                return Err(DeviceError::InstallFailed("scripted failure".into()));
            }
            let body = get(addr, *range);
            assert_eq!(
                body.len() as u64,
                range.1 - range.0 + 1,
                "the loopback server served the whole range"
            );
            self.borrow().received += body.len() as u64;
        }
        Ok(())
    }
    fn update_state(&mut self) -> Result<UpdateState, DeviceError> {
        Ok(UpdateState::default())
    }
    fn observe_install(&mut self) -> Result<UpdateObservation, DeviceError> {
        Ok(UpdateObservation::default())
    }
    fn commit(&mut self, _v: &str) -> Result<(), DeviceError> {
        Ok(())
    }
    fn rollback(&mut self) -> Result<(), DeviceError> {
        Ok(())
    }
    fn boot_up_to_date(&mut self) -> Result<bool, DeviceError> {
        Ok(true)
    }
    fn boot_write(&mut self) -> Result<(), DeviceError> {
        Ok(())
    }
    fn read_boot_id(&mut self) -> Result<String, DeviceError> {
        Ok(String::new())
    }
    fn list_staged(&mut self, _dir: &str) -> Result<Vec<String>, DeviceError> {
        Ok(Vec::new())
    }
    fn probe_gate(&mut self, _cfg: &ServiceConfig) -> Result<Vec<ProbeResult>, DeviceError> {
        Ok(scootie_update::gate::probe_set(|_| true))
    }
}

// ------------------------------------------------------------------- the env

struct Env {
    rig: Rig,
    dir: PathBuf,
    zck: PathBuf,
    swu: PathBuf,
    cache: PathBuf,
    port: u16,
    fixture: Fixture,
}

/// One newc cpio member: the same layout `tools/release-publish.py` writes.
fn newc(name: &str, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let field = |out: &mut Vec<u8>, value: usize| {
        out.extend_from_slice(format!("{value:08x}").as_bytes());
    };
    out.extend_from_slice(b"070701");
    for _ in 0..6 {
        field(&mut out, 0); // ino, mode, uid, gid, nlink, mtime
    }
    field(&mut out, data.len());
    for _ in 0..4 {
        field(&mut out, 0); // devmajor, devminor, rdevmajor, rdevminor
    }
    field(&mut out, name.len() + 1);
    field(&mut out, 0); // check
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    while out.len() % 4 != 0 {
        out.push(0);
    }
    out.extend_from_slice(data);
    while out.len() % 4 != 0 {
        out.push(0);
    }
    out
}

fn env_with(primed: Option<&[u8]>) -> Env {
    let rig = Rig::new();
    let dir = rig.dir.join("ota");
    std::fs::create_dir_all(&dir).expect("ota dir");
    let chunks = chunks();
    let refs: Vec<&[u8]> = chunks.iter().map(|c| c.as_slice()).collect();
    let fixture = fixture(&refs);
    let zck = dir.join(ZCK_NAME);
    std::fs::write(&zck, &fixture.bytes).expect("write zck");
    let swu = dir.join(SWU_NAME);
    // A real newc SWU with the `slot.ext4` member a delta carries: the service
    // reads that member as the written slot's zchunk header. The bytes are
    // opaque to this harness (SWUpdate is scripted), only the cpio member walk
    // is exercised.
    let header_bytes = [0x5Au8; 64];
    let mut swu_bytes = Vec::new();
    swu_bytes.extend_from_slice(&newc(
        "sw-description",
        b"software = { version = \"test\" };",
    ));
    swu_bytes.extend_from_slice(&newc("slot.ext4", &header_bytes));
    swu_bytes.extend_from_slice(&newc("TRAILER!!!", b""));
    std::fs::write(&swu, &swu_bytes).expect("write swu");
    let cache = rig.dir.join("cache");
    std::fs::create_dir_all(&cache).expect("cache root");
    if let Some(primed) = primed {
        // The first data chunk, exactly as a previous attempt left it.
        let (start, _len) = fixture.body[0];
        let mut cache = RangeCache::open(
            &cache,
            Component::Mdb,
            RangeSet::full(fixture.bytes.len() as u64),
        )
        .expect("open cache");
        cache.record(start, primed).expect("prime cache");
    }
    Env {
        port: free_port(),
        rig,
        dir,
        zck,
        swu,
        cache,
        fixture,
    }
}

fn env() -> Env {
    env_with(None)
}

fn service(env: &Env) -> Service {
    // Keep the source index inside the test's scratch tree: the service must
    // never touch `/data/ota` (or `/dev/slot_*`) under test.
    let mut cfg = ServiceConfig::new(Component::Mdb);
    cfg.index_path = env.dir.join("source.zhr");
    Service::new(cfg).with_range_backend(RangeBackend {
        cache_root: env.cache.clone(),
        bus_socket: env.rig.socket.clone(),
        peer: false,
        bind: SocketAddr::from(([127, 0, 0, 1], env.port)),
        link_bind: None,
    })
}

fn model(env: &Env, fail_at: Option<usize>) -> Model {
    Model {
        // The plan's chunks as the inclusive byte ranges SWUpdate requests.
        ranges: env
            .fixture
            .body
            .iter()
            .map(|&(start, len)| (start, start + len - 1))
            .collect(),
        fail_at,
        ..Default::default()
    }
}

/// Queue the command and run one service step.
fn run(svc: &mut Service, rig: &Rig, dev: &mut Scripted, payload: &str) {
    rig.send(payload);
    let mut bus = rig.bus();
    svc.advance_to(1_000, &mut *bus, dev);
}

// -------------------------------------------------------------------- tests

/// A local `.zck` with a chunk already in the range cache: the estimate says
/// how much is reused and how much must be fetched, and the actual transfer
/// matches it byte for byte.
#[test]
fn local_zck_with_reuse_estimates_then_reports_the_same_numbers() {
    let _serial = capture();
    let env = env_with(Some(&[0x41u8; 1024]));
    let mut dev = Scripted::new(model(&env, None), env.port);
    let mut svc = service(&env);
    {
        let mut bus = env.rig.bus();
        svc.start(&mut *bus, &mut dev);
    }

    run(
        &mut svc,
        &env.rig,
        &mut dev,
        &format!("ota-install:{}\n{}", env.zck.display(), env.swu.display()),
    );

    let total = env.fixture.total;
    let log = lines();
    let (estimate_at, estimate) = find(&log, "transfer estimate").expect("estimate line");
    assert_eq!(
        kv(&estimate, "total"),
        total,
        "plan body bytes, not the file size"
    );
    assert_eq!(kv(&estimate, "reused"), 1024);
    assert_eq!(kv(&estimate, "fetch"), total - 1024);
    assert_eq!(
        kv(&estimate, "reused") + kv(&estimate, "fetch"),
        total,
        "the estimate must account for the whole plan"
    );
    assert!(estimate.contains("source=local-file"), "{estimate}");
    assert!(estimate.contains("method=delta"), "{estimate}");

    let mark = dev.borrow().log_mark.expect("the install ran");
    assert!(
        estimate_at < mark,
        "the estimate must be logged before the first fetch (line {estimate_at} of {mark})"
    );

    let (_, actual) = find(&log, "transfer actual").expect("actual line");
    assert_eq!(kv(&actual, "fetched"), total - 1024);
    assert_eq!(kv(&actual, "reused"), 1024);
    assert_eq!(kv(&actual, "total"), total);
    assert_eq!(
        kv(&actual, "fetched") + kv(&actual, "reused"),
        total,
        "fetched + reused must equal the plan total"
    );
    assert!(actual.contains("source=local-file"), "{actual}");
    assert!(actual.contains("method=delta"), "{actual}");

    // The loopback server, not the file path, was the byte source, and the
    // staged delta SWU was the artifact installed.
    assert_eq!(dev.borrow().source, Some(SourceKind::LocalFile));
    assert_eq!(
        dev.borrow().received,
        total,
        "all plan bytes, reused ones included"
    );
    assert_eq!(dev.borrow().artifacts, vec![env.swu.display().to_string()]);
    // The slot just written is not running yet: the install must not publish a
    // source index for it. Writing it here made the next install reuse chunks
    // from the wrong slot (observed on hardware: fetch=0 + whole-slot hash
    // mismatch). It is published at the commit instead.
    assert!(
        !env.dir.join("source.zhr").exists(),
        "a successful install must not leave a source index: the slot is not active yet"
    );
    // ...and the guard is meaningful: this SWU carries a slot.ext4 header that
    // must only be published at commit time, not at install time.
    assert!(
        scootie_update::sourceindex::header_from_swu(&env.swu)
            .expect("parse the swu")
            .is_some(),
        "the fixture must carry a slot.ext4 header, or this test proves nothing"
    );

    // And the status carries the same accounting.
    assert_eq!(env.rig.ota("source").as_deref(), Some("local-file"));
    assert_eq!(env.rig.ota("update-method").as_deref(), Some("delta"));
    assert_eq!(env.rig.ota("total"), Some(total.to_string()));
    assert_eq!(env.rig.ota("reused"), Some("1024".to_string()));
    assert_eq!(env.rig.ota("fetched"), Some((total - 1024).to_string()));
    assert_eq!(env.rig.ota("status").as_deref(), Some("pending-reboot"));
}

/// A first install has nothing to reuse: every plan byte is fetched, and the
/// estimate says exactly that.
#[test]
fn local_zck_without_reuse_fetches_the_whole_plan() {
    let _serial = capture();
    let env = env();
    let mut dev = Scripted::new(model(&env, None), env.port);
    let mut svc = service(&env);
    {
        let mut bus = env.rig.bus();
        svc.start(&mut *bus, &mut dev);
    }

    run(
        &mut svc,
        &env.rig,
        &mut dev,
        &format!("ota-install:{}\n{}", env.zck.display(), env.swu.display()),
    );

    let total = env.fixture.total;
    let log = lines();
    let (_, estimate) = find(&log, "transfer estimate").expect("estimate line");
    assert_eq!(kv(&estimate, "total"), total);
    assert_eq!(kv(&estimate, "reused"), 0);
    assert_eq!(kv(&estimate, "fetch"), total);
    let (_, actual) = find(&log, "transfer actual").expect("actual line");
    assert_eq!(kv(&actual, "fetched"), total);
    assert_eq!(kv(&actual, "reused"), 0);
    assert_eq!(kv(&actual, "total"), total);
    assert_eq!(kv(&actual, "fetched") + kv(&actual, "reused"), total);
    assert_eq!(dev.borrow().received, total);
}

/// A terminal failure still reports what actually moved, and the update ends in
/// the error state with the failing reason.
#[test]
fn failed_local_zck_install_logs_the_actual_transfer_and_fails() {
    let _serial = capture();
    let env = env();
    // Fail before the second range: the first chunk was already served.
    let mut dev = Scripted::new(model(&env, Some(1)), env.port);
    let mut svc = service(&env);
    {
        let mut bus = env.rig.bus();
        svc.start(&mut *bus, &mut dev);
    }

    run(
        &mut svc,
        &env.rig,
        &mut dev,
        &format!("ota-install:{}\n{}", env.zck.display(), env.swu.display()),
    );

    let total = env.fixture.total;
    let log = lines();
    let (estimate_at, estimate) = find(&log, "transfer estimate").expect("estimate line");
    assert_eq!(kv(&estimate, "fetch"), total);
    let (actual_at, actual) = find(&log, "transfer actual").expect("actual line");
    assert!(estimate_at < actual_at, "estimate precedes the actual");
    assert_eq!(
        kv(&actual, "fetched"),
        1024,
        "only the first range was served"
    );
    assert_eq!(kv(&actual, "reused"), 0);
    assert_eq!(kv(&actual, "total"), total);
    assert_eq!(
        env.rig.ota("status").as_deref(),
        Some("error"),
        "the failure is published"
    );
    assert_eq!(env.rig.error().as_deref(), Some("install-failed"));
}

/// A `…full.swu` is the explicit fallback and carries its own image: even with
/// the release's `.zck` sitting beside it, installing the full file must stay a
/// full install — no delta plan, no estimate, no loopback range server, and
/// `method=full` in the status.
#[test]
fn a_full_swu_is_never_paired_with_the_sibling_zck() {
    let _serial = capture();
    let env = env();
    let full = env.dir.join("scootie-mdb-v6.full.swu");
    std::fs::write(&full, b"full swu bytes").expect("write full swu");
    // A full install asks the range server for nothing, so the scripted model
    // carries no ranges at all: any request would be a bug, not a fixture gap.
    let mut dev = Scripted::new(Model::default(), env.port);
    let mut svc = service(&env);
    {
        let mut bus = env.rig.bus();
        svc.start(&mut *bus, &mut dev);
    }

    run(
        &mut svc,
        &env.rig,
        &mut dev,
        &format!("ota-install:{}", full.display()),
    );

    let log = lines();
    assert!(
        find(&log, "transfer estimate").is_none(),
        "the full path has no delta plan to estimate: {log:?}"
    );
    assert_eq!(env.rig.ota("update-method").as_deref(), Some("full"));
    assert_eq!(
        dev.borrow().received,
        0,
        "the range server must not serve anything"
    );
    assert_eq!(dev.borrow().artifacts, vec![full.display().to_string()]);
}

/// The explicit rejections all publish a reason and install nothing.
#[test]
fn local_zck_rejections_publish_a_reason_and_install_nothing() {
    let _serial = capture();
    let env = env();
    let missing = env.dir.join("gone.img.zck");
    let no_swu = env.dir.join("scootie-mdb-v7.img.zck");
    std::fs::write(&no_swu, &env.fixture.bytes).expect("write zck");
    let other_board = env.dir.join("scootie-dbc-v6.img.zck");
    std::fs::write(&other_board, &env.fixture.bytes).expect("write zck");

    let cases = [
        (
            "missing file",
            format!("ota-install:{}", missing.display()),
            "file-not-found",
        ),
        (
            "no staged swu",
            format!("ota-install:{}", no_swu.display()),
            "no-staged-swu",
        ),
        (
            "board mismatch",
            format!(
                "ota-install:{}\n{}",
                other_board.display(),
                env.swu.display()
            ),
            "board-mismatch",
        ),
        (
            "tag mismatch",
            format!("ota-install:{}\n{}", no_swu.display(), env.swu.display()),
            "tag-mismatch",
        ),
        (
            "digest mismatch",
            format!(
                "ota-install:{}#sha256={}\n{}",
                env.zck.display(),
                "00".repeat(32),
                env.swu.display()
            ),
            "checksum-mismatch",
        ),
        (
            "unsupported type",
            format!(
                "ota-install:{}\n{}",
                env.dir.join("image.img").display(),
                env.swu.display()
            ),
            "invalid-file",
        ),
    ];

    let mut dev = Scripted::new(model(&env, None), env.port);
    let mut svc = service(&env);
    {
        let mut bus = env.rig.bus();
        svc.start(&mut *bus, &mut dev);
    }
    for (label, payload, code) in cases {
        run(&mut svc, &env.rig, &mut dev, &payload);
        assert_eq!(
            env.rig.error().as_deref(),
            Some(code),
            "case {label}: {payload}"
        );
    }
    assert!(
        dev.borrow().artifacts.is_empty(),
        "a rejected source never reaches the installer"
    );
}

/// A `file://` URL is the same local install.
#[test]
fn file_url_source_is_the_same_local_install() {
    let _serial = capture();
    let env = env();
    let mut dev = Scripted::new(model(&env, None), env.port);
    let mut svc = service(&env);
    {
        let mut bus = env.rig.bus();
        svc.start(&mut *bus, &mut dev);
    }

    run(
        &mut svc,
        &env.rig,
        &mut dev,
        &format!(
            "ota-install:file://{}\n{}",
            env.zck.display(),
            env.swu.display()
        ),
    );

    assert_eq!(dev.borrow().source, Some(SourceKind::LocalFile));
    assert!(find(&lines(), "transfer actual").is_some());
}

/// The hand-rolled fixture is not a second convention: the publisher's own
/// parser (`tools/release-publish.py` `parse_zck_header`) reads it to the same
/// header extent, body size and chunk starts the test computed. A drift from
/// the real zchunk framing therefore fails here, not silently in a test that
/// only agrees with itself.
#[test]
fn hand_rolled_fixture_agrees_with_the_reference_parser() {
    let env = env();
    let bytes = std::fs::read(&env.zck).expect("read fixture");
    assert_eq!(
        bytes.len() as u64,
        env.fixture.header_len + env.fixture.total
    );

    let script = "import importlib.util, json, sys\n\
         spec = importlib.util.spec_from_file_location('rp', sys.argv[1])\n\
         rp = importlib.util.module_from_spec(spec); spec.loader.exec_module(rp)\n\
         h = rp.parse_zck_header(open(sys.argv[2], 'rb').read())\n\
         print(json.dumps({'header_length': h['header_length'], 'body_size': h['body_size'],\n\
         'starts': [c['start'] for c in h['chunks']],\n\
         'comps': [c['comp_size'] for c in h['chunks']]}))\n";
    let reference = std::process::Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../../tools/release-publish.py")
                .canonicalize()
                .unwrap_or_else(|e| panic!("SKIP-REASON: tools/release-publish.py: {e}")),
        )
        .arg(&env.zck)
        .output()
        .unwrap_or_else(|e| panic!("SKIP-REASON: cannot run python3: {e}"));
    assert!(
        reference.status.success(),
        "reference parser failed: {}",
        String::from_utf8_lossy(&reference.stderr)
    );
    let reference: serde_json::Value =
        serde_json::from_slice(&reference.stdout).expect("reference parser JSON");
    assert_eq!(
        reference["header_length"].as_u64(),
        Some(env.fixture.header_len)
    );
    assert_eq!(reference["body_size"].as_u64(), Some(env.fixture.total));
    let starts: Vec<u64> = reference["starts"]
        .as_array()
        .expect("starts")
        .iter()
        .map(|v| v.as_u64().expect("start"))
        .collect();
    // The parser reports every chunk (the empty dictionary included, at the
    // header extent); the fixture's `body` holds only the data chunks.
    let mut expected = vec![env.fixture.header_len];
    expected.extend(env.fixture.body.iter().map(|&(start, _)| start));
    assert_eq!(
        starts, expected,
        "chunk starts agree with the publisher's parser"
    );
}

/// The identity may come from the `.zck`'s name **or** the `.swu` it pairs
/// with. An anonymously named `.zck` with an explicitly named delta `.swu`
/// installs cleanly.
#[test]
fn anonymous_zck_takes_its_identity_from_the_paired_swu_and_installs() {
    let _serial = capture();
    let env = env();
    let anonymous = env.dir.join("anonymous.img.zck");
    std::fs::write(&anonymous, &env.fixture.bytes).expect("write anonymous zck");

    let mut dev = Scripted::new(model(&env, None), env.port);
    let mut svc = service(&env);
    {
        let mut bus = env.rig.bus();
        svc.start(&mut *bus, &mut dev);
    }
    run(
        &mut svc,
        &env.rig,
        &mut dev,
        &format!("ota-install:{}\n{}", anonymous.display(), env.swu.display()),
    );

    assert_eq!(
        env.rig.ota("status").as_deref(),
        Some("pending-reboot"),
        "the pair installs: {:?}",
        env.rig.error()
    );
    assert_eq!(env.rig.ota("source").as_deref(), Some("local-file"));
    assert_eq!(env.rig.ota("update-method").as_deref(), Some("delta"));
    assert_eq!(
        dev.borrow().artifacts,
        vec![env.swu.display().to_string()],
        "the named delta SWU is what the installer opens"
    );
    assert!(find(&lines(), "transfer actual").is_some());
}

/// The negative half: nothing in the pair names a board and tag, so the
/// identity cannot be resolved and the install never starts.
#[test]
fn an_anonymous_zck_without_a_named_swu_is_refused() {
    let _serial = capture();
    let env = env();
    let anonymous = env.dir.join("anonymous.img.zck");
    std::fs::write(&anonymous, &env.fixture.bytes).expect("write anonymous zck");

    let mut dev = Scripted::new(model(&env, None), env.port);
    let mut svc = service(&env);
    {
        let mut bus = env.rig.bus();
        svc.start(&mut *bus, &mut dev);
    }
    // No `.swu` at all: its sibling name names no board/tag either.
    run(
        &mut svc,
        &env.rig,
        &mut dev,
        &format!("ota-install:{}", anonymous.display()),
    );
    assert_eq!(env.rig.error().as_deref(), Some("invalid-file"));

    // An anonymous `.swu` beside it is no better.
    std::fs::write(env.dir.join("anonymous.swu"), b"delta swu").expect("write swu");
    run(
        &mut svc,
        &env.rig,
        &mut dev,
        &format!("ota-install:{}", anonymous.display()),
    );
    assert_eq!(env.rig.error().as_deref(), Some("invalid-file"));
    assert!(dev.borrow().artifacts.is_empty(), "nothing was installed");
}

// ------------------------------------------------------- integration tests

#[derive(Default)]
struct IntegrationModel {
    ranges: Vec<(u64, u64)>,
    artifacts: Vec<String>,
    sources: Vec<SourceKind>,
    releases_urls: Vec<String>,
    staged: Vec<String>,
    running_version: String,
    pending_commit: Option<(String, String)>,
    committed: Option<(String, String)>,
    download_payload: Option<Vec<u8>>,
    download_dest: String,
}

struct IntegrationDev {
    model: RefCell<IntegrationModel>,
    port: u16,
}

impl IntegrationDev {
    fn new(model: IntegrationModel, port: u16) -> Self {
        Self {
            model: RefCell::new(model),
            port,
        }
    }
}

impl UpdateTransport for IntegrationDev {
    fn release_index(&mut self) -> Result<ReleaseIndex, DeviceError> {
        Ok(ReleaseIndex::default())
    }
    fn set_releases_url(&mut self, url: &str) {
        self.model.borrow_mut().releases_urls.push(url.to_string());
    }
    fn local_file_size(&mut self, path: &str) -> Result<Option<u64>, DeviceError> {
        Ok(std::fs::metadata(path).ok().map(|m| m.len()))
    }
    fn download_open(&mut self, _u: &str, dest: &str, _r: u64) -> Result<u64, DeviceError> {
        let mut m = self.model.borrow_mut();
        m.download_dest = dest.to_string();
        if let Some(bytes) = m.download_payload.clone() {
            if let Some(parent) = std::path::Path::new(dest).parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::write(dest, &bytes).map_err(|e| DeviceError::Network(e.to_string()))?;
            Ok(bytes.len() as u64)
        } else {
            Ok(0)
        }
    }
    fn download_step(&mut self, _u: &str, _max: u64) -> Result<(u64, bool), DeviceError> {
        let len = self
            .model
            .borrow()
            .download_payload
            .as_ref()
            .map_or(0, |b| b.len() as u64);
        Ok((len, true))
    }
    fn verify_sha256(&mut self, _p: &str, _e: &str) -> Result<(), DeviceError> {
        Ok(())
    }
    fn install(&mut self, artifact: &str, source: SourceKind) -> Result<(), DeviceError> {
        let ranges = self.model.borrow().ranges.clone();
        {
            let mut m = self.model.borrow_mut();
            m.artifacts.push(artifact.to_string());
            m.sources.push(source);
        }
        let addr = SocketAddr::from(([127, 0, 0, 1], self.port));
        for range in ranges {
            let body = get(addr, range);
            assert_eq!(body.len() as u64, range.1 - range.0 + 1);
        }
        Ok(())
    }
    fn update_state(&mut self) -> Result<UpdateState, DeviceError> {
        let obs = self.observe_install()?;
        let running = self.model.borrow().running_version.clone();
        Ok(UpdateState::from_observation(&obs, &running))
    }
    fn running_version(&mut self) -> Result<String, DeviceError> {
        Ok(self.model.borrow().running_version.clone())
    }
    fn observe_install(&mut self) -> Result<UpdateObservation, DeviceError> {
        let m = self.model.borrow();
        let (phase, pending_artifact, pending_version) = match &m.pending_commit {
            Some((a, v)) => (
                scootie_update::device::UpdatePhase::NeedsCommit,
                a.clone(),
                v.clone(),
            ),
            None => (
                scootie_update::device::UpdatePhase::NoUpdate,
                String::new(),
                String::new(),
            ),
        };
        let (committed_artifact, committed_version) = match &m.committed {
            Some((a, v)) => (a.clone(), v.clone()),
            None => (String::new(), String::new()),
        };
        Ok(UpdateObservation {
            phase,
            committed_artifact,
            committed_version,
            pending_artifact,
            pending_version,
        })
    }
    fn commit(&mut self, version: &str) -> Result<(), DeviceError> {
        let mut m = self.model.borrow_mut();
        if let Some((a, v)) = m.pending_commit.take() {
            assert_eq!(v, version);
            m.committed = Some((a, v));
        }
        Ok(())
    }
    fn rollback(&mut self) -> Result<(), DeviceError> {
        Ok(())
    }
    fn boot_up_to_date(&mut self) -> Result<bool, DeviceError> {
        Ok(true)
    }
    fn boot_write(&mut self) -> Result<(), DeviceError> {
        Ok(())
    }
    fn read_boot_id(&mut self) -> Result<String, DeviceError> {
        Ok("boot-test".to_string())
    }
    fn list_staged(&mut self, _dir: &str) -> Result<Vec<String>, DeviceError> {
        Ok(self.model.borrow().staged.clone())
    }
    fn probe_gate(&mut self, _cfg: &ServiceConfig) -> Result<Vec<ProbeResult>, DeviceError> {
        Ok(scootie_update::gate::probe_set(|_| true))
    }
}

fn delta_swu_bytes(header: &[u8]) -> Vec<u8> {
    let desc = b"software = {\n  images: ({ type = \"delta\"; url = \"http://127.0.0.1:9180/current.zck\"; });\n};\n";
    let mut out = Vec::new();
    out.extend_from_slice(&newc("sw-description", desc));
    out.extend_from_slice(&newc("slot.ext4", header));
    out.extend_from_slice(&newc("TRAILER!!!", b""));
    out
}

fn spawn_range_http(
    zck_bytes: Vec<u8>,
) -> (SocketAddr, std::sync::Arc<std::sync::atomic::AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind http");
    listener.set_nonblocking(true).expect("nonblocking");
    let addr = listener.local_addr().expect("addr");
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_bg = std::sync::Arc::clone(&stop);
    std::thread::spawn(move || {
        while !stop_bg.load(std::sync::atomic::Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        match stream.read(&mut byte) {
                            Ok(1) => head.push(byte[0]),
                            _ => break,
                        }
                    }
                    let text = String::from_utf8_lossy(&head);
                    let range = text.lines().find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        if !k.eq_ignore_ascii_case("range") {
                            return None;
                        }
                        let (s, e) = v.trim().strip_prefix("bytes=")?.split_once('-')?;
                        let s: u64 = s.parse().ok()?;
                        let e: u64 = if e.is_empty() {
                            zck_bytes.len() as u64 - 1
                        } else {
                            e.parse().ok()?
                        };
                        Some((s, e.min(zck_bytes.len() as u64 - 1)))
                    });
                    if let Some((s, e)) = range {
                        let body = &zck_bytes[s as usize..=e as usize];
                        let resp = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {s}-{e}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            zck_bytes.len(),
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.write_all(body);
                    } else {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            zck_bytes.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.write_all(&zck_bytes);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
    });
    (addr, stop)
}

#[test]
fn update_from_file_and_apply_staged_delta_swu_serve_loopback_ranges() {
    let _serial = capture();
    // 1. update-from-file:<delta.swu> with sibling .img.zck
    let env = env();
    std::fs::write(&env.swu, delta_swu_bytes(&[0x5Au8; 64])).unwrap();
    let ranges: Vec<(u64, u64)> = env
        .fixture
        .body
        .iter()
        .map(|&(s, l)| (s, s + l - 1))
        .collect();
    let mut dev = IntegrationDev::new(
        IntegrationModel {
            ranges: ranges.clone(),
            running_version: "v5".to_string(),
            ..Default::default()
        },
        env.port,
    );
    let mut svc = service(&env);
    {
        let mut bus = env.rig.bus();
        svc.start(&mut *bus, &mut dev);
    }
    env.rig
        .send(&format!("update-from-file:{}", env.swu.display()));
    {
        let mut bus = env.rig.bus();
        svc.advance_to(1_000, &mut *bus, &mut dev);
    }
    assert_eq!(env.rig.ota("status").as_deref(), Some("pending-reboot"));
    assert_eq!(env.rig.ota("update-method").as_deref(), Some("delta"));
    assert_eq!(dev.model.borrow().sources, vec![SourceKind::LocalFile]);

    // 2. apply-staged-updates with delta .swu + sibling .img.zck
    let env2 = env_with(None);
    std::fs::write(&env2.swu, delta_swu_bytes(&[0x5Au8; 64])).unwrap();
    let mut dev2 = IntegrationDev::new(
        IntegrationModel {
            ranges,
            staged: vec![env2.swu.display().to_string()],
            running_version: "v5".to_string(),
            ..Default::default()
        },
        env2.port,
    );
    let mut svc2 = service(&env2);
    {
        let mut bus = env2.rig.bus();
        svc2.start(&mut *bus, &mut dev2);
    }
    env2.rig.send("apply-staged-updates");
    {
        let mut bus = env2.rig.bus();
        svc2.advance_to(1_000, &mut *bus, &mut dev2);
    }
    assert_eq!(env2.rig.ota("status").as_deref(), Some("pending-reboot"));
    assert_eq!(env2.rig.ota("update-method").as_deref(), Some("delta"));
    assert_eq!(dev2.model.borrow().sources, vec![SourceKind::LocalFile]);
}

#[test]
fn update_from_url_delta_swu_upgrades_to_delta_and_serves_cdn_zck() {
    let _serial = capture();
    let env = env();
    let (http_addr, stop) = spawn_range_http(env.fixture.bytes.clone());
    let ranges: Vec<(u64, u64)> = env
        .fixture
        .body
        .iter()
        .map(|&(s, l)| (s, s + l - 1))
        .collect();
    let mut dev = IntegrationDev::new(
        IntegrationModel {
            ranges,
            running_version: "v5".to_string(),
            download_payload: Some(delta_swu_bytes(&[0x6Bu8; 64])),
            ..Default::default()
        },
        env.port,
    );
    let mut svc = service(&env);
    svc.cfg.download_dir = env.dir.display().to_string();
    {
        let mut bus = env.rig.bus();
        svc.start(&mut *bus, &mut dev);
    }
    let url = format!("http://{http_addr}/scootie-mdb-v6.swu");
    env.rig.send(&format!("update-from-url:{url}"));
    {
        let mut bus = env.rig.bus();
        svc.advance_to(1_000, &mut *bus, &mut dev);
        svc.advance_to(2_000, &mut *bus, &mut dev);
    }
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        env.rig.ota("status").as_deref(),
        Some("pending-reboot"),
        "error={:?}",
        env.rig.error()
    );
    assert_eq!(env.rig.ota("update-method").as_deref(), Some("delta"));
    assert_eq!(dev.model.borrow().sources, vec![SourceKind::Cdn]);
}

#[test]
fn update_from_file_delta_swu_over_ble_uses_req_and_range_queues() {
    use scootie_bus::broker::Val;
    use scootie_bus::state_keys_capnp::StateKey;

    let _serial = capture();
    let env = env();
    // Remove the sibling .img.zck so BLE is the ONLY delta byte source.
    std::fs::remove_file(&env.zck).unwrap();
    std::fs::write(&env.swu, delta_swu_bytes(&[0x7Cu8; 64])).unwrap();
    let zck_bytes = env.fixture.bytes.clone();
    let zck_len = zck_bytes.len() as u64;
    let ranges: Vec<(u64, u64)> = env
        .fixture
        .body
        .iter()
        .map(|&(s, l)| (s, s + l - 1))
        .collect();

    // Open BLE range session on `ota` hash.
    {
        let mut bus = env.rig.bus();
        bus.state_push(
            StateKey::Ota,
            &[
                ("range-session:mdb".to_string(), Val::Text("open".into())),
                ("range-tag:mdb".to_string(), Val::Text("v6".into())),
                (
                    "range-image-size:mdb".to_string(),
                    Val::Text(zck_len.to_string()),
                ),
                ("range-zck-sha256:mdb".to_string(), Val::Text(String::new())),
            ],
        )
        .unwrap();
    }

    // Background responder acting as `scootie-bluetooth` per Contract 1:
    // reads `scooter:ota:mdb:req`, replies on `scooter:ota:mdb:range`.
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_bg = std::sync::Arc::clone(&stop);
    let sock = env.rig.socket.clone();
    let req_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let req_count_bg = std::sync::Arc::clone(&req_count);
    let responder = std::thread::spawn(move || {
        let mut c = scootie_bus::client::Client::connect(&sock).expect("ble responder connect");
        while !stop_bg.load(std::sync::atomic::Ordering::SeqCst) {
            if let Ok(Some(payload)) = c.queue_receive("scooter:ota:mdb:req", 20) {
                let text = String::from_utf8_lossy(&payload);
                if let Some(rest) = text.strip_prefix("range-req:") {
                    if let Some((off_s, len_s)) = rest.split_once(':') {
                        let off: u64 = off_s.parse().unwrap();
                        let len: usize = len_s.parse().unwrap();
                        let end = (off as usize + len).min(zck_bytes.len());
                        let mut frame = Vec::with_capacity(8 + (end - off as usize));
                        frame.extend_from_slice(&off.to_le_bytes());
                        frame.extend_from_slice(&zck_bytes[off as usize..end]);
                        c.queue_send("scooter:ota:mdb:range", &frame).unwrap();
                        req_count_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                }
            }
        }
    });

    let mut dev = IntegrationDev::new(
        IntegrationModel {
            ranges,
            running_version: "v5".to_string(),
            ..Default::default()
        },
        env.port,
    );
    let mut svc = service(&env);
    {
        let mut bus = env.rig.bus();
        svc.start(&mut *bus, &mut dev);
    }
    env.rig
        .send(&format!("update-from-file:{}", env.swu.display()));
    {
        let mut bus = env.rig.bus();
        svc.advance_to(1_000, &mut *bus, &mut dev);
    }
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    responder.join().unwrap();

    assert_eq!(
        env.rig.ota("status").as_deref(),
        Some("pending-reboot"),
        "error={:?}",
        env.rig.error()
    );
    assert_eq!(env.rig.ota("update-method").as_deref(), Some("delta"));
    assert_eq!(dev.model.borrow().sources, vec![SourceKind::Ble]);
    assert!(
        req_count.load(std::sync::atomic::Ordering::SeqCst) > 0,
        "BLE range requests must flow over scooter:ota:mdb:req"
    );
}

/// Regression: BLE delta with an active-slot `source.zhr` and 900-byte BLE
/// frames must:
/// 1. reuse the `.swu`'s embedded `slot.ext4` header instead of fetching the
///    zchunk header over BLE;
/// 2. estimate `reused` / `fetch` accurately against `source.zhr` (matching
///    SWUpdate's real download size instead of claiming the full compressed body);
/// 3. issue no overlapping/amplified BLE requests when responses are chunked
///    into 900-byte frames;
/// 4. report live `install-progress:mdb` and final `fetched + reused == total`.
#[test]
fn ble_delta_with_source_index_skips_header_fetch_estimates_slot_reuse_and_reports_progress() {
    let _serial = capture();
    // Build a target `.zck` with two reusable chunks (1024 B + 1024 B) and one
    // large missing chunk (4096 B, > 4 BLE frames of 900 B).
    let target_chunks: Vec<Vec<u8>> = vec![
        Vec::new(),
        vec![0x41; 1024],
        vec![0x42; 1024],
        vec![0x43; 4096],
    ];
    let target_refs: Vec<&[u8]> = target_chunks.iter().map(Vec::as_slice).collect();
    let target_fix = fixture(&target_refs);
    let target_header = &target_fix.bytes[..target_fix.header_len as usize];
    let mut target_zhr = target_header.to_vec();
    target_zhr[..5].copy_from_slice(b"\0ZHR1");

    // Source index (`source.zhr`) carries chunks 1 and 2 (same uncompressed
    // digests `[0xa1; 32]` and `[0xa2; 32]`), but NOT chunk 3 (`[0xa3; 32]`).
    let src_chunks: Vec<Vec<u8>> = vec![Vec::new(), vec![0x41; 1024], vec![0x42; 1024]];
    let src_refs: Vec<&[u8]> = src_chunks.iter().map(Vec::as_slice).collect();
    let src_fix = fixture(&src_refs);
    let mut source_zhr = src_fix.bytes[..src_fix.header_len as usize].to_vec();
    source_zhr[..5].copy_from_slice(b"\0ZHR1");

    let env = env();
    // Replace `env.swu` with our 3-chunk target `.swu` (no sibling `.img.zck`).
    std::fs::remove_file(&env.zck).unwrap();
    let swu_bytes = delta_swu_bytes(&target_zhr);
    std::fs::write(&env.swu, &swu_bytes).unwrap();
    // Pre-populate active slot's `source.zhr`.
    std::fs::write(env.dir.join("source.zhr"), &source_zhr).unwrap();

    let zck_bytes = target_fix.bytes.clone();
    let zck_len = zck_bytes.len() as u64;
    let missing_chunk = target_fix.body[2]; // 4096-byte chunk 3
    assert_eq!(missing_chunk.1, 4096);

    // Advertise an open BLE range session for `v6`.
    {
        let mut bus = env.rig.bus();
        bus.state_push(
            StateKey::Ota,
            &[
                ("range-session:mdb".to_string(), Val::Text("open".into())),
                ("range-tag:mdb".to_string(), Val::Text("v6".into())),
                (
                    "range-image-size:mdb".to_string(),
                    Val::Text(zck_len.to_string()),
                ),
                ("range-zck-sha256:mdb".to_string(), Val::Text(String::new())),
            ],
        )
        .unwrap();
    }

    // Responder that chunks every response into 900-byte BLE frames (matching
    // `scootie_c_api.cpp`) and records every `(offset, len)` request.
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_bg = std::sync::Arc::clone(&stop);
    let sock = env.rig.socket.clone();
    let seen_reqs: Arc<Mutex<Vec<(u64, u32)>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_reqs_bg = Arc::clone(&seen_reqs);
    let responder = std::thread::spawn(move || {
        let mut c = scootie_bus::client::Client::connect(&sock).expect("ble responder connect");
        while !stop_bg.load(std::sync::atomic::Ordering::SeqCst) {
            if let Ok(Some(payload)) = c.queue_receive("scooter:ota:mdb:req", 20) {
                let text = String::from_utf8_lossy(&payload);
                if let Some(rest) = text.strip_prefix("range-req:") {
                    if let Some((off_s, len_s)) = rest.split_once(':') {
                        let off: u64 = off_s.parse().unwrap();
                        let len: u32 = len_s.parse().unwrap();
                        seen_reqs_bg.lock().unwrap().push((off, len));
                        let mut pos = 0usize;
                        while pos < len as usize {
                            let piece = 900.min(len as usize - pos);
                            let cur = off + pos as u64;
                            let mut frame = Vec::with_capacity(8 + piece);
                            frame.extend_from_slice(&cur.to_le_bytes());
                            frame.extend_from_slice(&zck_bytes[cur as usize..cur as usize + piece]);
                            c.queue_send("scooter:ota:mdb:range", &frame).unwrap();
                            pos += piece;
                        }
                    }
                }
            }
        }
    });

    // SWUpdate only requests the 1 missing chunk (4096 B), since chunks 1 & 2
    // are reused from the active slot via `source.zhr`.
    // Note: `IntegrationModel::ranges` takes inclusive `(start, end)` HTTP byte ranges.
    let mut dev = IntegrationDev::new(
        IntegrationModel {
            ranges: vec![(missing_chunk.0, missing_chunk.0 + missing_chunk.1 - 1)],
            running_version: "v5".to_string(),
            ..Default::default()
        },
        env.port,
    );
    let mut svc = service(&env);
    {
        let mut bus = env.rig.bus();
        svc.start(&mut *bus, &mut dev);
    }
    env.rig
        .send(&format!("update-from-file:{}", env.swu.display()));
    {
        let mut bus = env.rig.bus();
        svc.advance_to(1_000, &mut *bus, &mut dev);
    }
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    responder.join().unwrap();

    assert_eq!(env.rig.ota("status").as_deref(), Some("pending-reboot"));
    let reqs = seen_reqs.lock().unwrap().clone();
    assert_eq!(
        reqs,
        vec![(missing_chunk.0, missing_chunk.1 as u32)],
        "BLE must fetch ONLY the 1 missing chunk in ONE request (zero header fetch, zero amplification)"
    );

    let log = lines();
    let (_, estimate) = find(&log, "transfer estimate").expect("estimate line");
    assert_eq!(kv(&estimate, "total"), target_fix.total);
    assert_eq!(kv(&estimate, "reused"), 2048);
    assert_eq!(kv(&estimate, "fetch"), 4096);

    let (_, actual) = find(&log, "transfer actual").expect("actual line");
    assert_eq!(kv(&actual, "fetched"), 4096);
    assert_eq!(kv(&actual, "reused"), 2048);
    assert_eq!(kv(&actual, "total"), target_fix.total);
    assert_eq!(
        kv(&actual, "fetched") + kv(&actual, "reused"),
        target_fix.total
    );

    assert_eq!(env.rig.ota("fetched").as_deref(), Some("4096"));
    assert_eq!(env.rig.ota("reused").as_deref(), Some("2048"));
    assert_eq!(
        env.rig.ota("total").as_deref(),
        Some(target_fix.total.to_string().as_str())
    );
}

#[test]
fn live_releases_url_setting_applies_to_transport() {
    use scootie_bus::broker::Val;
    use scootie_bus::state_keys_capnp::StateKey;

    let _serial = capture();
    let env = env();
    let mut dev = IntegrationDev::new(
        IntegrationModel {
            running_version: "v1.0.0".to_string(),
            ..Default::default()
        },
        env.port,
    );
    let mut svc = service(&env);
    {
        let mut bus = env.rig.bus();
        svc.start(&mut *bus, &mut dev);
        bus.state_push(
            StateKey::Settings,
            &[(
                "updates.mdb.releases-url".to_string(),
                Val::Text("https://custom.example/ota/mdb".to_string()),
            )],
        )
        .unwrap();
    }
    env.rig.send("check-now");
    {
        let mut bus = env.rig.bus();
        svc.advance_to(1_000, &mut *bus, &mut dev);
    }
    assert!(
        dev.model
            .borrow()
            .releases_urls
            .iter()
            .any(|u| u == "https://custom.example/ota/mdb"),
        "live releases-url setting must reach transport: {:?}",
        dev.model.borrow().releases_urls
    );
}

#[test]
fn mdb_hosts_staged_dbc_zck_only_while_dbc_updating() {
    use scootie_bus::broker::Val;
    use scootie_bus::state_keys_capnp::StateKey;

    let _serial = capture();
    let env = env();
    // Stage a DBC `.img.zck` under `<cache_root>/dbc/`.
    let dbc_dir = env.cache.join("dbc");
    std::fs::create_dir_all(&dbc_dir).unwrap();
    std::fs::write(dbc_dir.join("scootie-dbc-v6.img.zck"), &env.fixture.bytes).unwrap();

    let mut cfg = ServiceConfig::new(Component::Mdb);
    cfg.index_path = env.dir.join("source.zhr");
    let mut svc = Service::new(cfg).with_range_backend(RangeBackend {
        cache_root: env.cache.clone(),
        bus_socket: env.rig.socket.clone(),
        peer: true,
        bind: SocketAddr::from(([127, 0, 0, 1], env.port)),
        link_bind: Some(SocketAddr::from(([127, 0, 0, 1], 0))),
    });
    let mut dev = IntegrationDev::new(IntegrationModel::default(), env.port);
    {
        let mut bus = env.rig.bus();
        svc.start(&mut *bus, &mut dev);
    }
    assert!(
        svc.dbc_peer_server_addr().is_none(),
        "peer listener must not bind while dbc-updating is false"
    );

    // Flip vehicle.dbc-updating = true -> MDB opens peer range server for DBC.
    {
        let mut bus = env.rig.bus();
        bus.state_push(
            StateKey::Vehicle,
            &[("dbc-updating".to_string(), Val::Bool(true))],
        )
        .unwrap();
        svc.advance_to(1_000, &mut *bus, &mut dev);
    }
    assert!(
        svc.dbc_peer_server_addr().is_some(),
        "MDB must bind DBC peer server when dbc-updating is true and DBC .img.zck is staged"
    );

    // Flip vehicle.dbc-updating = false -> MDB tears down peer listener immediately.
    {
        let mut bus = env.rig.bus();
        bus.state_push(
            StateKey::Vehicle,
            &[("dbc-updating".to_string(), Val::Bool(false))],
        )
        .unwrap();
        svc.advance_to(2_000, &mut *bus, &mut dev);
    }
    assert!(
        svc.dbc_peer_server_addr().is_none(),
        "MDB must tear down DBC peer server as soon as dbc-updating clears"
    );
}

#[test]
fn pending_source_index_survives_restart_and_startup_clears_orphan_inhibits() {
    use scootie_update::bus::{inhibit_member, SET_POWER_INHIBITS};

    let _serial = capture();
    let env = env();
    let header = b"\0ZHR1survives-reboot-header";
    std::fs::write(&env.swu, delta_swu_bytes(header)).unwrap();
    let ranges: Vec<(u64, u64)> = env
        .fixture
        .body
        .iter()
        .map(|&(s, l)| (s, s + l - 1))
        .collect();

    // Seed crash-orphaned MDB inhibitors AND unrelated inhibitors.
    {
        let mut bus = env.rig.bus();
        for phase in ["download", "preparing", "install", "boot"] {
            bus.set_add(SET_POWER_INHIBITS, &inhibit_member(Component::Mdb, phase))
                .unwrap();
        }
        bus.set_add(
            SET_POWER_INHIBITS,
            &inhibit_member(Component::Dbc, "install"),
        )
        .unwrap();
        bus.set_add(SET_POWER_INHIBITS, "scootie-modem").unwrap();
    }

    let mut dev = IntegrationDev::new(
        IntegrationModel {
            ranges,
            running_version: "v5".to_string(),
            ..Default::default()
        },
        env.port,
    );
    let mut svc = service(&env);
    let index_path = svc.cfg.index_path();
    {
        let mut bus = env.rig.bus();
        svc.start(&mut *bus, &mut dev);
        for phase in ["download", "preparing", "install", "boot"] {
            assert!(
                !bus.set_has(SET_POWER_INHIBITS, &inhibit_member(Component::Mdb, phase))
                    .unwrap(),
                "startup must clear crash-orphaned MDB inhibitor for phase={phase}"
            );
        }
        assert!(
            bus.set_has(
                SET_POWER_INHIBITS,
                &inhibit_member(Component::Dbc, "install")
            )
            .unwrap(),
            "MDB startup must not clear DBC's install:dbc inhibitor"
        );
        assert!(
            bus.set_has(SET_POWER_INHIBITS, "scootie-modem").unwrap(),
            "startup must not clear other services' inhibitors"
        );
    }

    // Install writes `source.zhr.pending` on disk (not `source.zhr`).
    env.rig
        .send(&format!("update-from-file:{}", env.swu.display()));
    {
        let mut bus = env.rig.bus();
        svc.advance_to(1_000, &mut *bus, &mut dev);
    }
    assert!(
        !index_path.exists(),
        "source.zhr must not be written before commit"
    );
    let pending = scootie_update::sourceindex::pending_path(&index_path);
    assert_eq!(std::fs::read(&pending).unwrap(), header);

    // Simulate reboot: a brand-new `Service` (empty in-memory `pending_index`)
    // starts on the new slot (`v6`) and commits -> promotes `source.zhr.pending`
    // directly to `source.zhr`.
    drop(svc);
    let mut dev_reboot = IntegrationDev::new(
        IntegrationModel {
            running_version: "v6".to_string(),
            pending_commit: Some((SWU_NAME.to_string(), "v6".to_string())),
            committed: Some(("scootie-mdb-v5.swu".to_string(), "v5".to_string())),
            ..Default::default()
        },
        env.port,
    );
    let mut svc_reboot = service(&env);
    {
        let mut bus = env.rig.bus();
        svc_reboot.start(&mut *bus, &mut dev_reboot);
    }
    assert!(
        !pending.exists(),
        "source.zhr.pending must be moved on commit"
    );
    assert_eq!(
        std::fs::read(&index_path).unwrap(),
        header,
        "persisted pending source index must be promoted to source.zhr across reboot"
    );
}

#[test]
fn range_failure_early_return_resets_install_active_flag() {
    let _serial = capture();
    let env = env();
    // Remove sibling .img.zck and leave no BLE/CDN/peer source so serve_delta
    // fails with `range_failure` early return.
    std::fs::remove_file(&env.zck).unwrap();
    std::fs::write(&env.swu, delta_swu_bytes(&[0x33u8; 64])).unwrap();

    let mut dev = IntegrationDev::new(
        IntegrationModel {
            running_version: "v5".to_string(),
            ..Default::default()
        },
        env.port,
    );
    let mut svc = service(&env);
    {
        let mut bus = env.rig.bus();
        svc.start(&mut *bus, &mut dev);
    }
    env.rig
        .send(&format!("update-from-file:{}", env.swu.display()));
    {
        let mut bus = env.rig.bus();
        svc.advance_to(1_000, &mut *bus, &mut dev);
    }
    assert_eq!(env.rig.error().as_deref(), Some("install-failed"));
    assert!(
        !svc.is_install_active(),
        "install_active must be reset to false on range_failure early return"
    );
}
