//! Loopback range server: HTTP/1.1 range semantics.
//!
//! The byte source here is a **fixture**, not acceptance evidence: this host has no
//! `zck`/`unzck` (`command -v zck` is empty) and no published
//! `scootie-<board>-<tag>.img.zck` exists under the tools' output, so the
//! zchunk asset cannot be produced. These tests prove the HTTP surface, byte
//! exactness, keep-alive, coalescing and the cache accounting against raw
//! fixture bytes. `published_zck_fixture_if_present` runs the same assertions
//! over a real asset when `SCOOTIE_ZCK_FIXTURE` names one.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use scootie_update::config::{Component, Method};
use scootie_update::range::{FetchPlan, FileSource, RangeServer, MAX_CONNECTIONS};
use scootie_update::swupdate::SourceKind;

// ---------------------------------------------------------------------------
// Raw HTTP client (std only, so the test has no client library to trust).

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Resp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

struct Client {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl Client {
    fn connect(addr: SocketAddr) -> Client {
        let stream = TcpStream::connect(addr).expect("connect to the range server");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        Client {
            stream,
            buf: Vec::new(),
        }
    }

    fn send(&mut self, raw: &str) {
        self.stream
            .write_all(raw.as_bytes())
            .expect("write request");
        self.stream.flush().expect("flush request");
    }

    fn request(&mut self, raw: &str, head_only: bool) -> Resp {
        self.send(raw);
        self.read_response(head_only)
    }

    fn read_response(&mut self, head_only: bool) -> Resp {
        let head_end = loop {
            if let Some(p) = find(&self.buf, b"\r\n\r\n") {
                break p;
            }
            self.fill();
        };
        let head = String::from_utf8(self.buf[..head_end].to_vec()).expect("utf-8 head");
        let mut lines = head.split("\r\n");
        let status_line = lines.next().expect("status line");
        let status: u16 = status_line
            .split(' ')
            .nth(1)
            .expect("status code")
            .parse()
            .expect("numeric status");
        let headers: Vec<(String, String)> = lines
            .filter_map(|l| {
                l.split_once(':')
                    .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
            })
            .collect();
        let len: usize = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .map(|(_, v)| v.parse().expect("numeric content-length"))
            .unwrap_or(0);
        let body_start = head_end + 4;
        if head_only {
            self.buf.drain(..body_start);
            return Resp {
                status,
                headers,
                body: Vec::new(),
            };
        }
        while self.buf.len() < body_start + len {
            self.fill();
        }
        let body = self.buf[body_start..body_start + len].to_vec();
        self.buf.drain(..body_start + len);
        Resp {
            status,
            headers,
            body,
        }
    }

    fn fill(&mut self) {
        let mut chunk = [0u8; 8192];
        let n = self.stream.read(&mut chunk).expect("read response");
        assert!(
            n > 0,
            "server closed the connection before the response ended"
        );
        self.buf.extend_from_slice(&chunk[..n]);
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn get(path: &str, extra: &str) -> String {
    format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAccept: */*\r\n{extra}Connection: keep-alive\r\n\r\n"
    )
}

fn head(path: &str) -> String {
    format!("HEAD {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: keep-alive\r\n\r\n")
}

/// One multipart part: the header block text (without the leading `--b`) and
/// the exact payload bytes.
struct Part {
    headers: String,
    data: Vec<u8>,
}

fn multipart_parts(resp: &Resp) -> Vec<Part> {
    let ctype = resp.header("content-type").expect("content-type");
    assert!(
        ctype.starts_with("multipart/byteranges; boundary="),
        "unexpected content-type {ctype}"
    );
    let boundary = ctype.split("boundary=").nth(1).expect("boundary").trim();
    let delim = format!("--{boundary}");
    let mut out = Vec::new();
    let chunks: Vec<&[u8]> = split_all(&resp.body, delim.as_bytes());
    // The first chunk is the (empty) preamble; the last one is `--\r\n`.
    for chunk in chunks.iter().skip(1) {
        let mut part = *chunk;
        if part.starts_with(b"--") {
            break;
        }
        part = strip(part, b"\r\n");
        part = strip(part, b"\r\n");
        part = strip_tail(part, b"\r\n");
        let head_end = find(part, b"\r\n\r\n").expect("part header terminator");
        let headers = String::from_utf8(part[..head_end].to_vec()).expect("utf-8 part head");
        let data = part[head_end + 4..].to_vec();
        out.push(Part { headers, data });
    }
    out
}

fn strip<'a>(data: &'a [u8], prefix: &[u8]) -> &'a [u8] {
    if data.starts_with(prefix) {
        &data[prefix.len()..]
    } else {
        data
    }
}

fn strip_tail<'a>(data: &'a [u8], suffix: &[u8]) -> &'a [u8] {
    if data.ends_with(suffix) {
        &data[..data.len() - suffix.len()]
    } else {
        data
    }
}

fn split_all<'a>(data: &'a [u8], delim: &[u8]) -> Vec<&'a [u8]> {
    let mut out = Vec::new();
    let mut rest = data;
    while let Some(p) = find(rest, delim) {
        out.push(&rest[..p]);
        rest = &rest[p + delim.len()..];
    }
    out.push(rest);
    out
}

// ---------------------------------------------------------------------------
// Fixture + server harness.

const PATH: &str = "/current.zck";

fn fixture() -> Vec<u8> {
    (0..4096u32).map(|i| ((i * 7 + 13) % 251) as u8).collect()
}

struct Harness {
    server: RangeServer,
    body: Vec<u8>,
    _dir: tempfile::TempDir,
    addr: SocketAddr,
}

fn start(body: &[u8]) -> Harness {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("current.zck");
    std::fs::write(&path, body).expect("write fixture");
    let plan = FetchPlan::new(
        Arc::new(FileSource::open(&path).expect("open fixture")),
        Component::Mdb,
        dir.path().join("cache"),
    );
    let server = RangeServer::bind("127.0.0.1:0".parse().expect("loopback"), plan)
        .expect("bind range server");
    let addr = server.addr();
    Harness {
        server,
        body: body.to_vec(),
        _dir: dir,
        addr,
    }
}

fn start_path(path: &Path) -> Harness {
    let body = std::fs::read(path).expect("read fixture");
    start(&body)
}

// ---------------------------------------------------------------------------
// Tests.

#[test]
fn full_get_is_byte_exact_200() {
    let h = start(&fixture());
    let mut c = Client::connect(h.addr);
    let r = c.request(&get(PATH, ""), false);
    assert_eq!(r.status, 200);
    assert_eq!(r.header("accept-ranges"), Some("bytes"));
    assert_eq!(
        r.header("content-length"),
        Some(h.body.len().to_string().as_str())
    );
    assert_eq!(r.body, h.body, "200 body is the full resource");
    h.server.stop();
}

#[test]
fn single_range_is_206() {
    let h = start(&fixture());
    let mut c = Client::connect(h.addr);
    let r = c.request(&get(PATH, "Range: bytes=100-199\r\n"), false);
    assert_eq!(r.status, 206);
    assert_eq!(r.header("accept-ranges"), Some("bytes"));
    assert_eq!(r.header("content-range"), Some("bytes 100-199/4096"));
    assert_eq!(r.header("content-length"), Some("100"));
    assert_eq!(r.body, h.body[100..200], "206 body is byte-exact");
    h.server.stop();
}

#[test]
fn multipart_ranges_are_206() {
    let h = start(&fixture());
    let mut c = Client::connect(h.addr);
    let r = c.request(&get(PATH, "Range: bytes=0-9,2000-2009\r\n"), false);
    assert_eq!(r.status, 206);
    let parts = multipart_parts(&r);
    assert_eq!(parts.len(), 2, "two disjoint ranges are two parts");
    assert_eq!(
        parts[0].headers,
        "Content-Type: application/octet-stream\r\nContent-Range: bytes 0-9/4096"
    );
    assert_eq!(parts[0].data, h.body[0..10]);
    assert_eq!(
        parts[1].headers,
        "Content-Type: application/octet-stream\r\nContent-Range: bytes 2000-2009/4096"
    );
    assert_eq!(parts[1].data, h.body[2000..2010]);
    assert_eq!(
        r.body.len(),
        r.header("content-length")
            .expect("content-length")
            .parse::<usize>()
            .expect("numeric")
    );
    assert!(
        !strip_tail(&r.body, b"--\r\n").is_empty(),
        "closing delimiter"
    );
    h.server.stop();
}

#[test]
fn unsatisfiable_range_is_416() {
    let h = start(&fixture());
    let mut c = Client::connect(h.addr);
    let r = c.request(&get(PATH, "Range: bytes=5000-6000\r\n"), false);
    assert_eq!(r.status, 416);
    assert_eq!(r.header("content-range"), Some("bytes */4096"));
    assert_eq!(r.header("accept-ranges"), Some("bytes"));
    assert!(r.body.is_empty());
    h.server.stop();
}

#[test]
fn head_has_headers_and_no_body() {
    let h = start(&fixture());
    let mut c = Client::connect(h.addr);
    let r = c.request(&head(PATH), true);
    assert_eq!(r.status, 200);
    assert_eq!(r.header("accept-ranges"), Some("bytes"));
    assert_eq!(r.header("content-length"), Some("4096"));
    // No body followed: the next request on the same connection parses cleanly,
    // which would fail if the server had written body bytes for HEAD.
    let r2 = c.request(&get(PATH, ""), false);
    assert_eq!(r2.status, 200);
    assert_eq!(r2.body, h.body);
    h.server.stop();
}

#[test]
fn keep_alive_reuses_one_connection() {
    let h = start(&fixture());
    let mut c = Client::connect(h.addr);
    let r1 = c.request(&get(PATH, "Range: bytes=0-3\r\n"), false);
    assert_eq!(r1.status, 206);
    assert_eq!(r1.header("connection"), Some("keep-alive"));
    let r2 = c.request(&get(PATH, "Range: bytes=4-7\r\n"), false);
    assert_eq!(r2.status, 206);
    assert_eq!(r2.body, h.body[4..8]);
    let r3 = c.request(&get(PATH, ""), false);
    assert_eq!(r3.status, 200);
    assert_eq!(r3.body, h.body);
    h.server.stop();
}

#[test]
fn adjacent_ranges_coalesce_to_one_206() {
    let h = start(&fixture());
    let mut c = Client::connect(h.addr);
    let r = c.request(&get(PATH, "Range: bytes=0-99,100-199\r\n"), false);
    assert_eq!(r.status, 206);
    assert_eq!(r.header("content-range"), Some("bytes 0-199/4096"));
    assert!(
        !r.header("content-type")
            .unwrap_or("")
            .starts_with("multipart/"),
        "coalesced adjacent ranges are served as one part"
    );
    assert_eq!(r.body, h.body[0..200]);
    h.server.stop();
}

#[test]
fn overlapping_ranges_coalesce_to_one_206() {
    let h = start(&fixture());
    let mut c = Client::connect(h.addr);
    let r = c.request(&get(PATH, "Range: bytes=100-299,200-399\r\n"), false);
    assert_eq!(r.status, 206);
    assert_eq!(r.header("content-range"), Some("bytes 100-399/4096"));
    assert_eq!(r.body, h.body[100..400]);
    h.server.stop();
}

#[test]
fn suffix_and_open_ended_ranges() {
    let h = start(&fixture());
    let mut c = Client::connect(h.addr);
    let r = c.request(&get(PATH, "Range: bytes=-16\r\n"), false);
    assert_eq!(r.status, 206);
    assert_eq!(r.header("content-range"), Some("bytes 4080-4095/4096"));
    assert_eq!(r.body, h.body[4080..]);
    let r2 = c.request(&get(PATH, "Range: bytes=4090-\r\n"), false);
    assert_eq!(r2.status, 206);
    assert_eq!(r2.body, h.body[4090..]);
    h.server.stop();
}

#[test]
fn malformed_range_is_ignored_not_416() {
    let h = start(&fixture());
    let mut c = Client::connect(h.addr);
    let r = c.request(&get(PATH, "Range: bananas=0-1\r\n"), false);
    assert_eq!(r.status, 200);
    assert_eq!(r.body, h.body);
    h.server.stop();
}

#[test]
fn stats_count_fetched_total_and_cache_reuse() {
    let h = start(&fixture());
    let mut c = Client::connect(h.addr);
    let _ = c.request(&get(PATH, "Range: bytes=0-99\r\n"), false);
    let s = h.server.stats();
    assert_eq!(s.fetched, 100);
    assert_eq!(s.reused, 0);
    assert_eq!(s.total, 4096);
    assert_eq!(s.source, SourceKind::LocalFile);
    assert_eq!(s.method, Method::Delta);

    let r = c.request(&get(PATH, "Range: bytes=0-99\r\n"), false);
    assert_eq!(r.status, 206);
    let s = h.server.stats();
    assert_eq!(
        s.fetched, 100,
        "the second identical range comes from the cache"
    );
    assert_eq!(s.reused, 100);
    h.server.stop();
}

#[test]
fn progress_callback_advances_monotonically_and_caps_at_99() {
    let dir = std::env::temp_dir().join(format!("range-server-progress-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("progress dir");
    let file = dir.join("slot.zck");
    std::fs::write(&file, fixture()).expect("write fixture");
    let reported = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let reported_cb = Arc::clone(&reported);
    let source = Arc::new(FileSource::open(&file).expect("open"));
    let plan = FetchPlan::new(source, Component::Mdb, dir.join("cache"))
        .with_plan_total(4096)
        .with_slot_reused(3096)
        .with_progress(
            1000,
            Arc::new(move |pct| reported_cb.lock().unwrap().push(pct)),
        );
    let server = RangeServer::bind(SocketAddr::from(([127, 0, 0, 1], 0)), plan).expect("bind");
    let mut c = Client::connect(server.addr());
    let _ = c.request(&get(PATH, "Range: bytes=0-499\r\n"), false);
    let _ = c.request(&get(PATH, "Range: bytes=500-999\r\n"), false);
    let stats = server.stats();
    server.stop();
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(stats.fetched, 1000);
    assert_eq!(stats.reused, 3096);
    assert_eq!(stats.total, 4096);
    let pcts = reported.lock().unwrap().clone();
    assert_eq!(
        pcts,
        vec![49, 99],
        "expected 49% after 500/1000 B and 99% after 1000/1000 B"
    );
}

#[test]
fn unknown_path_is_404() {
    let h = start(&fixture());
    let mut c = Client::connect(h.addr);
    let r = c.request(&get("/other", ""), false);
    assert_eq!(r.status, 404);
    h.server.stop();
}

#[test]
fn stop_closes_the_listener() {
    let h = start(&fixture());
    let addr = h.addr;
    let mut c = Client::connect(addr);
    let r = c.request(&get(PATH, "Range: bytes=0-0\r\n"), false);
    assert_eq!(r.status, 206);
    drop(c);
    h.server.stop();
    let deadline = Instant::now() + Duration::from_secs(2);
    while TcpStream::connect(addr).is_ok() {
        assert!(
            Instant::now() < deadline,
            "listener still accepting after stop()"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Real published asset, when this host has one. The fixture-based tests above
/// cover the HTTP surface; this one only proves the same bytes flow for a real
/// `.zck` (chunked, much larger than a fixture). Skipped loudly, never faked,
/// when no asset exists — no `zck` binary and no tool output carries one here.
#[test]
fn published_zck_fixture_if_present() {
    let Ok(path) = std::env::var("SCOOTIE_ZCK_FIXTURE") else {
        eprintln!(
            "SKIP published_zck_fixture_if_present: no SCOOTIE_ZCK_FIXTURE; \
             `command -v zck` is empty and no scootie-<board>-<tag>.img.zck exists \
             under the tools output, so this is a fixture run, not acceptance evidence"
        );
        return;
    };
    let path = PathBuf::from(path);
    let h = start_path(&path);
    let mut c = Client::connect(h.addr);
    let r = c.request(&get(PATH, ""), false);
    assert_eq!(r.status, 200);
    assert_eq!(r.body, h.body, "full body is the published asset");
    let n = h.body.len();
    let r = c.request(&get(PATH, "Range: bytes=0-63\r\n"), false);
    assert_eq!(r.status, 206);
    assert_eq!(
        r.header("content-range"),
        Some(format!("bytes 0-63/{n}").as_str())
    );
    assert_eq!(r.body, h.body[..64]);
    h.server.stop();
}

// ---------------------------------------------------------------------------
// Concurrency bounds and teardown (a device service, not a spare-thread
// factory): the worker count is capped, refused clients get a defined answer,
// a trickling client is dropped by the request deadline, and stop() is prompt.

/// A client that connected and started a request but never finished the
/// header block: it holds a worker until the request deadline.
fn stall(addr: SocketAddr) -> TcpStream {
    let mut stream = TcpStream::connect(addr).expect("stall connect");
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.write_all(b"GET /current.zck HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Slow: ");
    stream
}

/// Threads of this test process whose `comm` is the server's own thread name
/// (`sr<port>`), so concurrent tests' servers never pollute the count.
fn server_threads(port: u16) -> usize {
    let want = format!("sr{port}");
    let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
        return 0;
    };
    tasks
        .filter_map(|entry| std::fs::read_to_string(entry.ok()?.path().join("comm")).ok())
        .filter(|name| name.trim() == want)
        .count()
}

#[test]
fn connection_cap_refuses_extra_clients() {
    let h = start(&fixture());
    let mut stalled = Vec::new();
    for _ in 0..MAX_CONNECTIONS {
        stalled.push(stall(h.addr));
    }
    // Every stalled client has been accepted and holds a worker slot.
    std::thread::sleep(Duration::from_millis(250));

    let mut extra = TcpStream::connect(h.addr).expect("extra connect");
    extra
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("timeout");
    let mut buf = Vec::new();
    let _ = extra.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    assert!(
        text.starts_with("HTTP/1.1 503"),
        "a client beyond the cap gets a defined refusal, got {text:?}"
    );
    h.server.stop();
}

#[test]
fn stalled_clients_do_not_grow_threads() {
    let h = start(&fixture());
    let port = h.addr.port();
    let base = server_threads(port);
    let mut stalled = Vec::new();
    for _ in 0..250 {
        stalled.push(stall(h.addr));
    }
    std::thread::sleep(Duration::from_millis(400));
    let peak = server_threads(port);
    assert!(
        peak <= base + MAX_CONNECTIONS + 2,
        "250 stalled clients left {peak} threads (base {base}, cap {MAX_CONNECTIONS})"
    );
    let hinted = Instant::now();
    h.server.stop();
    assert!(
        hinted.elapsed() < Duration::from_secs(1),
        "stop() took {:?} with stalled clients",
        hinted.elapsed()
    );
}

#[test]
fn trickling_client_is_dropped_at_the_request_deadline() {
    let h = start(&fixture());
    let mut stream = TcpStream::connect(h.addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("timeout");
    let request = b"GET /current.zck HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Slow: 0123456789\r\n\r\n";
    let started = Instant::now();
    let mut dropped = false;
    for byte in request.iter() {
        if started.elapsed() > Duration::from_secs(7) {
            break;
        }
        if stream.write_all(std::slice::from_ref(byte)).is_err() {
            dropped = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    if !dropped {
        let mut buf = [0u8; 16];
        match stream.read(&mut buf) {
            Ok(0) => dropped = true,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                panic!(
                    "trickling client still holds a worker after {:?}",
                    started.elapsed()
                )
            }
            Err(_) => dropped = true, // reset by the server
            Ok(n) => panic!("server answered a half-trickled request: {:?}", &buf[..n]),
        }
    }
    assert!(dropped, "trickling client was not dropped");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "drop took {:?}",
        started.elapsed()
    );
    h.server.stop();
}

#[test]
fn slow_consumer_backpressure_does_not_drop_response() {
    // Larger than typical Linux loopback TCP send+recv buffers so the server
    // blocks in write(2) while the reader pauses.
    let payload: Vec<u8> = (0..(8 * 1024 * 1024))
        .map(|i| ((i * 131 + 17) & 0xff) as u8)
        .collect();
    let h = start(&payload);
    let mut stream = TcpStream::connect(h.addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    stream
        .write_all(b"GET /current.zck HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .expect("send request");

    // Read just the initial chunk, then pause longer than WRITE_POLL_TIMEOUT
    // (2 s) to simulate SWUpdate decompressing and flushing to eMMC.
    let mut got = Vec::with_capacity(payload.len() + 512);
    let mut first = [0u8; 1024];
    let n = stream.read(&mut first).expect("initial read");
    assert!(n > 0);
    got.extend_from_slice(&first[..n]);

    std::thread::sleep(Duration::from_millis(2500));

    stream
        .read_to_end(&mut got)
        .expect("read remaining response");
    let sep = got
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP header separator");
    let head = std::str::from_utf8(&got[..sep]).expect("utf8 head");
    assert!(head.starts_with("HTTP/1.1 200 OK"), "head={head:?}");
    let body = &got[sep + 4..];
    assert_eq!(
        body.len(),
        payload.len(),
        "truncated response under backpressure"
    );
    assert_eq!(body, payload.as_slice());
    h.server.stop();
}
