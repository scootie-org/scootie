use super::*;
use std::collections::BTreeMap;
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

// ------------------------------------------------------------ test server

#[derive(Clone)]
struct Response {
    status: u16,
    body: Vec<u8>,
    ignore_range: bool,
    omit_length: bool,
}

impl Response {
    fn ok(body: Vec<u8>) -> Response {
        Response {
            status: 200,
            body,
            ignore_range: false,
            omit_length: false,
        }
    }

    fn failing(status: u16) -> Response {
        Response {
            status,
            body: Vec::new(),
            ignore_range: false,
            omit_length: false,
        }
    }

    fn ignoring_range(body: Vec<u8>) -> Response {
        Response {
            ignore_range: true,
            ..Response::ok(body)
        }
    }

    fn without_length(body: Vec<u8>) -> Response {
        Response {
            omit_length: true,
            ..Response::ok(body)
        }
    }
}

/// A loopback HTTP/1.1 server for fixture JSON and bytes. It supports
/// `Range: bytes=N-` so a resume is observable, and records every request
/// head so a test can prove the offset was requested.
struct TestServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<String>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl TestServer {
    fn start(routes: BTreeMap<String, Vec<u8>>) -> TestServer {
        Self::start_with(
            routes
                .into_iter()
                .map(|(path, body)| (path, Response::ok(body)))
                .collect(),
        )
    }

    fn start_with(routes: BTreeMap<String, Response>) -> TestServer {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&requests);
        let stop = Arc::clone(&shutdown);
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else { continue };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&buf).to_string();
                seen.lock().expect("requests").push(head.clone());
                let target = head
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .to_string();
                let path = target.split('?').next().unwrap_or("/").to_string();
                let range = head.lines().find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    if name.eq_ignore_ascii_case("range") {
                        Some(value.trim().to_string())
                    } else {
                        None
                    }
                });
                let routed = routes.get(&path).cloned();
                let from = range.as_deref().and_then(parse_range);
                let (status, payload, extra, length) = match routed {
                    None => ("404 Not Found".to_string(), Vec::new(), String::new(), true),
                    Some(response) if response.status != 200 => (
                        status_text(response.status),
                        response.body,
                        String::new(),
                        true,
                    ),
                    Some(response) if response.ignore_range => {
                        ("200 OK".to_string(), response.body, String::new(), true)
                    }
                    Some(response) => {
                        let body = response.body;
                        match from {
                            Some(start) if start < body.len() as u64 => {
                                let start = start as usize;
                                (
                                    "206 Partial Content".to_string(),
                                    body[start..].to_vec(),
                                    format!(
                                        "Content-Range: bytes {start}-{}/{}\r\n",
                                        body.len() - 1,
                                        body.len()
                                    ),
                                    !response.omit_length,
                                )
                            }
                            Some(_) => (
                                "416 Range Not Satisfiable".to_string(),
                                Vec::new(),
                                String::new(),
                                true,
                            ),
                            None => (
                                "200 OK".to_string(),
                                body,
                                String::new(),
                                !response.omit_length,
                            ),
                        }
                    }
                };
                let length = if length {
                    format!("Content-Length: {}\r\n", payload.len())
                } else {
                    String::new()
                };
                let response =
                    format!("HTTP/1.1 {status}\r\n{length}{extra}Connection: close\r\n\r\n");
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.write_all(&payload);
                let _ = stream.flush();
            }
        });
        TestServer {
            addr,
            requests,
            shutdown,
            handle: Some(handle),
        }
    }

    fn base(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().expect("requests").clone()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn parse_range(value: &str) -> Option<u64> {
    value
        .strip_prefix("bytes=")?
        .split('-')
        .next()?
        .parse()
        .ok()
}

fn status_text(code: u16) -> String {
    match code {
        500 => "500 Internal Server Error".to_string(),
        other => format!("{other} Test Status"),
    }
}

/// A test-owned directory (the shared `/tmp` is full on the build host, so
/// the run sets `TMPDIR`; `temp_dir` honours it).
struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "scootie-http-{}-{}-{}",
            std::process::id(),
            name,
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        TempDir(dir)
    }

    fn path(&self, name: &str) -> String {
        self.0.join(name).to_string_lossy().into_owned()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ---------------------------------------------------------------- fixtures

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn release_json(tag: &str, variant: &str, base: &str) -> String {
    format!(
        r#"{{"tag_name":"{tag}","name":"{tag}","published_at":"2026-01-01T00:00:00Z","prerelease":false,"assets":[{{"name":"scootie-{variant}-{tag}.swu","size":10,"url":"{base}/{variant}-{tag}.swu","sha256":"abc123"}}]}}"#
    )
}

fn index_fixture(base: &str) -> BTreeMap<String, Vec<u8>> {
    let stable = release_json("v1.2.0", "mdb", base);
    let nightly = release_json("nightly-20260201-bbb", "mdb", base);
    let older = release_json("nightly-20251201-aaa", "mdb", base);
    let foreign = release_json("nightly-20251101-zzz", "dbc", base);
    let mut routes = BTreeMap::new();
    routes.insert(
        "/latest.json".to_string(),
        format!(r#"{{"stable":{stable},"nightly":{nightly}}}"#).into_bytes(),
    );
    routes.insert(
        "/nightly.json".to_string(),
        format!("[{older},{foreign},{nightly}]").into_bytes(),
    );
    routes
}

// ------------------------------------------------------------------- tests

#[test]
fn http_index_parses_channel_json() {
    let server = TestServer::start(index_fixture("http://fixture.invalid"));
    let mut transport = HttpTransport::new(server.base(), "mdb");

    let index = transport.release_index().expect("index");

    assert_eq!(index.latest.len(), 2);
    let stable = index.latest_for("stable").expect("stable release");
    assert_eq!(stable.tag, "v1.2.0");
    assert_eq!(stable.variant, "mdb");
    assert_eq!(stable.asset_name, "scootie-mdb-v1.2.0.swu");
    assert_eq!(stable.asset_url, "http://fixture.invalid/mdb-v1.2.0.swu");
    assert_eq!(stable.size, 10);
    assert_eq!(stable.sha256, "abc123");
    assert_eq!(
        index.latest_for("nightly").map(|r| r.tag.as_str()),
        Some("nightly-20260201-bbb")
    );
    assert!(index.latest_for("stable").is_some());

    let nightly = index.per_channel.get("nightly").expect("nightly list");
    assert_eq!(nightly.len(), 2, "the dbc-only release is not an mdb asset");
    assert_eq!(nightly[0].tag, "nightly-20251201-aaa");
    assert_eq!(nightly[1].tag, "nightly-20260201-bbb");
    assert_eq!(
        nightly[1].asset_name,
        "scootie-mdb-nightly-20260201-bbb.swu"
    );
    assert!(
        !index.per_channel.contains_key("stable"),
        "a 404 channel document carries no list"
    );

    let requests = server.requests();
    assert!(requests.iter().any(|r| r.starts_with("GET /latest.json")));
    assert!(requests.iter().any(|r| r.starts_with("GET /nightly.json")));
}

#[test]
fn http_index_mdb_collects_dbc_peer_releases_from_shared_manifest() {
    let mut routes = BTreeMap::new();
    let nightly = r#"{
        "tag_name": "nightly-20261214-bbb",
        "assets": [
            {"name": "scootie-mdb-nightly-20261214-bbb.swu", "size": 100, "url": "http://fixture.invalid/mdb.swu", "sha256": "aaa"},
            {"name": "scootie-dbc-nightly-20261214-bbb.swu", "size": 200, "url": "http://fixture.invalid/dbc.swu", "sha256": "bbb"}
        ]
    }"#;
    routes.insert(
        "/latest.json".to_string(),
        format!(r#"{{"nightly":{nightly}}}"#).into_bytes(),
    );
    let server = TestServer::start(routes);
    let mut transport = HttpTransport::new(server.base(), "mdb");

    let index = transport.release_index().expect("index");
    assert_eq!(index.latest.len(), 1);
    assert_eq!(
        index.latest_for("nightly").map(|r| r.variant.as_str()),
        Some("mdb")
    );
    let dbc = index.dbc_latest_for("nightly").expect("dbc peer release");
    assert_eq!(dbc.tag, "nightly-20261214-bbb");
    assert_eq!(dbc.variant, "dbc");
    assert_eq!(dbc.asset_name, "scootie-dbc-nightly-20261214-bbb.swu");
    assert!(index.has_channel("nightly"));
    assert!(!index.has_channel("stable"));
}

#[test]
fn http_download_resumes_and_verifies() {
    let body = b"0123456789".to_vec();
    let mut routes = BTreeMap::new();
    routes.insert("/a.swu".to_string(), body.clone());
    let server = TestServer::start(routes);
    let dir = TempDir::new("steps");
    let dest = dir.path("a.swu");
    let url = format!("{}/a.swu", server.base());

    let mut transport = HttpTransport::new(server.base(), "mdb");
    assert_eq!(transport.download_open(&url, &dest, 0).expect("open"), 10);
    assert_eq!(transport.download_step(&url, 4).expect("step"), (4, false));
    assert_eq!(transport.download_step(&url, 4).expect("step"), (8, false));
    assert_eq!(transport.download_step(&url, 4).expect("step"), (10, true));
    transport
        .verify_sha256(&dest, &format!("sha256:{}", sha256_hex(&body)))
        .expect("digest");
    assert_eq!(std::fs::read(&dest).expect("artifact"), body);
    assert!(!Path::new(&format!("{dest}.part")).exists());
}

#[test]
fn http_download_resumes_from_partial() {
    let body = b"0123456789".to_vec();
    let mut routes = BTreeMap::new();
    routes.insert("/a.swu".to_string(), body.clone());
    let server = TestServer::start(routes);
    let dir = TempDir::new("resume");
    let dest = dir.path("a.swu");
    let url = format!("{}/a.swu", server.base());
    std::fs::write(format!("{dest}.part"), &body[..6]).expect("partial");

    let mut transport = HttpTransport::new(server.base(), "mdb");
    // The service always opens at zero; the transport discovers the partial.
    assert_eq!(transport.download_open(&url, &dest, 0).expect("open"), 10);
    assert_eq!(transport.download_step(&url, 8).expect("step"), (10, true));
    transport
        .verify_sha256(&dest, &sha256_hex(&body))
        .expect("digest");
    assert_eq!(std::fs::read(&dest).expect("artifact"), body);
    let requests = server.requests();
    let first = requests.first().expect("request");
    assert!(
        first.to_ascii_lowercase().contains("range: bytes=6-"),
        "resume did not request the partial offset: {first:?}"
    );
}

#[test]
fn http_download_checksum_mismatch_discards() {
    let body = b"0123456789".to_vec();
    let mut routes = BTreeMap::new();
    routes.insert("/a.swu".to_string(), body);
    let server = TestServer::start(routes);
    let dir = TempDir::new("mismatch");
    let dest = dir.path("a.swu");
    let url = format!("{}/a.swu", server.base());

    let mut transport = HttpTransport::new(server.base(), "mdb");
    transport.download_open(&url, &dest, 0).expect("open");
    assert_eq!(
        transport.download_step(&url, 1024).expect("step"),
        (10, true)
    );
    let err = transport
        .verify_sha256(&dest, &format!("sha256:{}", "0".repeat(64)))
        .expect_err("digest must not match");
    assert!(
        matches!(err, DeviceError::ChecksumMismatch(_)),
        "want ChecksumMismatch, got {err:?}"
    );
    assert!(
        !Path::new(&dest).exists(),
        "a mismatched artifact is discarded"
    );
}

#[test]
fn http_resume_416_finalizes_and_mismatch_discards() {
    let body = b"0123456789".to_vec();
    let mut routes = BTreeMap::new();
    routes.insert("/a.swu".to_string(), body.clone());
    let server = TestServer::start(routes);
    let dir = TempDir::new("finalize");
    let dest = dir.path("a.swu");
    let url = format!("{}/a.swu", server.base());
    // A partial already at the asset length: the server answers 416 and the
    // transport finalizes it as a completed download.
    std::fs::write(format!("{dest}.part"), &body).expect("partial");

    let mut transport = HttpTransport::new(server.base(), "mdb");
    assert_eq!(transport.download_open(&url, &dest, 0).expect("open"), 10);
    assert!(Path::new(&dest).exists(), "the 416 path did not finalize");
    assert_eq!(
        transport.download_step(&url, 1024).expect("step"),
        (10, true)
    );
    let requests = server.requests();
    let first = requests.first().expect("request");
    assert!(
        first.to_ascii_lowercase().contains("range: bytes=10-"),
        "no range was sent for the whole partial: {first:?}"
    );

    let err = transport
        .verify_sha256(&dest, &format!("sha256:{}", "0".repeat(64)))
        .expect_err("digest must not match");
    assert!(
        matches!(err, DeviceError::ChecksumMismatch(_)),
        "want ChecksumMismatch, got {err:?}"
    );
    assert!(
        !Path::new(&dest).exists(),
        "a mismatched 416-finalized artifact is discarded"
    );
}

#[test]
fn asset_selection_rejects_bootstrap_sibling() {
    // `scootie-<variant>-bootstrap-<tag>.swu` also contains the loose
    // marker `-<variant>-`; only the exact image name may be selected.
    let mut routes = BTreeMap::new();
    // Bootstrap sibling first (a name mismatch), then an asset without a
    // name, then the exact image.
    let both = r#"{"tag_name":"nightly-20260201-bbb","name":"b","published_at":"2026-01-01T00:00:00Z","prerelease":true,"assets":[{"name":"scootie-scootie-mdb-bootstrap-nightly-20260201-bbb.swu","size":1,"url":"http://fixture.invalid/boot.swu","sha256":"boot"},{"size":1},{"name":"scootie-scootie-mdb-nightly-20260201-bbb.swu","size":10,"url":"http://fixture.invalid/exact.swu","sha256":"exact"}]}"#;
    // The exact name exists but has no URL, and there is no other asset: a
    // release with an unusable asset is not a candidate either.
    let bootstrap_only = r#"{"tag_name":"nightly-20260201-ccc","name":"c","published_at":"2026-01-01T00:00:00Z","prerelease":true,"assets":[{"name":"scootie-scootie-mdb-nightly-20260201-ccc.swu","size":4},{"name":"scootie-scootie-mdb-bootstrap-nightly-20260201-ccc.swu","size":1,"url":"http://fixture.invalid/boot2.swu","sha256":"boot"}]}"#;
    routes.insert(
        "/latest.json".to_string(),
        format!(r#"{{"nightly":{both},"stable":{bootstrap_only}}}"#).into_bytes(),
    );
    let server = TestServer::start(routes);
    let mut transport = HttpTransport::new(server.base(), "scootie-mdb");

    let index = transport.release_index().expect("index");

    let nightly = index.latest_for("nightly").expect("nightly release");
    assert_eq!(
        nightly.asset_name, "scootie-scootie-mdb-nightly-20260201-bbb.swu",
        "selected {} instead of the exact image",
        nightly.asset_name
    );
    assert_eq!(nightly.asset_url, "http://fixture.invalid/exact.swu");
    assert!(
        index.latest_for("stable").is_none(),
        "a release with no usable exact asset (bootstrap sibling / URL-less name) \
             must not be an update candidate"
    );
}

#[test]
fn http_download_404_is_missing() {
    let server = TestServer::start(BTreeMap::new());
    let dir = TempDir::new("missing");
    let dest = dir.path("gone.swu");
    let url = format!("{}/gone.swu", server.base());

    let mut transport = HttpTransport::new(server.base(), "mdb");
    let err = transport.download_open(&url, &dest, 0).expect_err("404");
    assert!(
        matches!(err, DeviceError::Missing(_)),
        "want Missing for a 404, got {err:?}"
    );
}

#[test]
fn http_index_rejects_malformed_documents() {
    let mut routes = BTreeMap::new();
    routes.insert("/latest.json".to_string(), b"[]".to_vec());
    let server = TestServer::start(routes);
    let mut transport = HttpTransport::new(server.base(), "mdb");
    assert!(matches!(
        transport.release_index(),
        Err(DeviceError::Network(_))
    ));
    drop(server);

    let release = release_json("v1.0.0", "mdb", "http://fixture.invalid");
    let mut routes = BTreeMap::new();
    routes.insert(
        "/latest.json".to_string(),
        format!(r#"{{"stable":{release}}}"#).into_bytes(),
    );
    routes.insert("/stable.json".to_string(), b"{}".to_vec());
    let server = TestServer::start(routes);
    let mut transport = HttpTransport::new(server.base(), "mdb");
    assert!(matches!(
        transport.release_index(),
        Err(DeviceError::Network(_))
    ));
    drop(server);

    // A channel document that cannot be parsed is an index failure, not a
    // silently empty list.
    let mut routes = BTreeMap::new();
    routes.insert(
        "/latest.json".to_string(),
        format!(r#"{{"stable":{release}}}"#).into_bytes(),
    );
    routes.insert("/stable.json".to_string(), b"not json".to_vec());
    let server = TestServer::start(routes);
    let mut transport = HttpTransport::new(server.base(), "mdb");
    assert!(matches!(
        transport.release_index(),
        Err(DeviceError::Network(_))
    ));
}

#[test]
fn http_download_open_edges() {
    let body = b"0123456789".to_vec();
    let mut routes = BTreeMap::new();
    routes.insert("/a.swu".to_string(), Response::ok(body.clone()));
    routes.insert(
        "/ignore.swu".to_string(),
        Response::ignoring_range(body.clone()),
    );
    routes.insert(
        "/nolength.swu".to_string(),
        Response::without_length(body.clone()),
    );
    routes.insert("/e500.swu".to_string(), Response::failing(500));
    let server = TestServer::start_with(routes);
    let url = format!("{}/a.swu", server.base());
    let dir = TempDir::new("edges");
    let mut transport = HttpTransport::new(server.base(), "mdb");

    // An explicit resume with no partial cannot invent bytes: restart at 0.
    let dest = dir.path("explicit.swu");
    assert_eq!(transport.download_open(&url, &dest, 5).expect("open"), 10);
    assert_eq!(transport.download_step(&url, 10).expect("step"), (10, true));
    assert_eq!(std::fs::read(&dest).expect("artifact"), body);

    // No transfer open, and a step for a different URL than the open one.
    assert!(matches!(
        transport.download_step(&url, 1),
        Err(DeviceError::Network(_))
    ));
    let other = dir.path("other.swu");
    transport.download_open(&url, &other, 0).expect("open");
    assert!(matches!(
        transport.download_step("http://other.invalid/x", 1),
        Err(DeviceError::Network(_))
    ));
    assert_eq!(
        transport.download_step(&url, 1024).expect("step"),
        (10, true)
    );

    // A partial already at the asset length gets 416 and is finalized.
    let whole = dir.path("whole.swu");
    std::fs::write(format!("{whole}.part"), &body).expect("partial");
    assert_eq!(transport.download_open(&url, &whole, 0).expect("open"), 10);
    assert_eq!(
        transport.download_step(&url, 1024).expect("step"),
        (10, true)
    );
    assert_eq!(std::fs::read(&whole).expect("artifact"), body);

    // A server that ignores Range must restart, never append.
    let ignore = format!("{}/ignore.swu", server.base());
    let ignored = dir.path("ignore.swu");
    std::fs::write(format!("{ignored}.part"), &body[..6]).expect("partial");
    assert_eq!(
        transport.download_open(&ignore, &ignored, 0).expect("open"),
        10
    );
    assert_eq!(
        transport.download_step(&ignore, 1024).expect("step"),
        (10, true)
    );
    assert_eq!(std::fs::read(&ignored).expect("artifact"), body);

    // No Content-Length: a short read is EOF.
    let nolength = format!("{}/nolength.swu", server.base());
    let unknown = dir.path("nolength.swu");
    assert_eq!(
        transport
            .download_open(&nolength, &unknown, 0)
            .expect("open"),
        0
    );
    assert_eq!(
        transport.download_step(&nolength, 1024).expect("step"),
        (10, true)
    );
    assert_eq!(std::fs::read(&unknown).expect("artifact"), body);

    // A 5xx and a refused connection are network failures.
    let err = transport
        .download_open(
            &format!("{}/e500.swu", server.base()),
            &dir.path("e500.swu"),
            0,
        )
        .expect_err("500");
    assert!(matches!(err, DeviceError::Network(_)));
    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let closed = probe.local_addr().expect("addr");
    drop(probe);
    let err = transport
        .download_open(
            &format!("http://{closed}/x.swu"),
            &dir.path("refused.swu"),
            0,
        )
        .expect_err("refused");
    assert!(matches!(err, DeviceError::Network(_)));
}

#[test]
fn http_verify_missing_and_unreadable() {
    let server = TestServer::start(BTreeMap::new());
    let dir = TempDir::new("verify");
    let mut transport = HttpTransport::new(server.base(), "mdb");

    let err = transport
        .verify_sha256(&dir.path("absent.swu"), "sha256:00")
        .expect_err("missing");
    assert!(matches!(err, DeviceError::Missing(_)));

    let path = dir.path("unreadable.swu");
    std::fs::write(&path, b"x").expect("file");
    let mut permissions = std::fs::metadata(&path).expect("meta").permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o000);
    std::fs::set_permissions(&path, permissions).expect("chmod");
    let err = transport
        .verify_sha256(&path, "sha256:00")
        .expect_err("unreadable");
    assert!(matches!(err, DeviceError::Network(_)), "got {err:?}");
    let mut permissions = std::fs::metadata(&path).expect("meta").permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o644);
    std::fs::set_permissions(&path, permissions).expect("chmod");
}

#[test]
fn http_index_parses_release_publish_schema_with_relative_urls() {
    let mut routes = BTreeMap::new();
    let testing = r#"{
        "version": "testing-20261129T092415",
        "board": "mdb",
        "assets": {
            "swu": {
                "url": "scootie-mdb-testing-20261129T092415.swu",
                "size": 195584,
                "sha256": "deadbeef"
            },
            "zck": {
                "url": "scootie-mdb-testing-20261129T092415.img.zck",
                "size": 40384893,
                "sha256": "cafebabe"
            }
        }
    }"#;
    let nightly = r#"{
        "version": "nightly-20261130-abc",
        "board": "mdb",
        "assets": {
            "swu": {
                "url": "/ota/mdb/scootie-mdb-nightly-20261130-abc.swu",
                "size": 200000,
                "sha256": "01234567"
            }
        }
    }"#;
    routes.insert(
        "/ota/mdb/latest.json".to_string(),
        testing.as_bytes().to_vec(),
    );
    routes.insert(
        "/ota/mdb/testing.json".to_string(),
        testing.as_bytes().to_vec(),
    );
    routes.insert(
        "/ota/mdb/nightly.json".to_string(),
        nightly.as_bytes().to_vec(),
    );
    let server = TestServer::start(routes);

    // Start with a wrong URL, then update via set_base_url (C7b).
    let mut transport = HttpTransport::new("http://127.0.0.1:1/wrong", "scootie-mdb");
    let base = format!("{}/ota/mdb", server.base());
    transport.set_base_url(&base);
    assert_eq!(transport.base_url(), base);

    let index = transport.release_index().expect("publisher index");
    let rel = index.latest_for("testing").expect("testing release");
    assert_eq!(rel.tag, "testing-20261129T092415");
    assert_eq!(rel.variant, "mdb");
    assert_eq!(rel.asset_name, "scootie-mdb-testing-20261129T092415.swu");
    assert_eq!(
        rel.asset_url,
        format!("{base}/scootie-mdb-testing-20261129T092415.swu")
    );
    assert_eq!(rel.size, 195584);
    assert_eq!(rel.sha256, "deadbeef");

    let nrel = index.latest_for("nightly").expect("nightly release");
    assert_eq!(nrel.tag, "nightly-20261130-abc");
    assert_eq!(
        nrel.asset_url,
        format!(
            "{}/ota/mdb/scootie-mdb-nightly-20261130-abc.swu",
            server.base()
        )
    );

    // Wrong board must not match.
    let mut dbc_transport = HttpTransport::new(&base, "dbc");
    let dbc_index = dbc_transport.release_index().expect("dbc index");
    assert!(dbc_index.latest_for("testing").is_none());
}

#[test]
fn tls_root_store_strips_compromised_emudhra_cas_and_keeps_standard_roots() {
    let total = webpki_roots::TLS_SERVER_ROOTS.len();
    let kept: Vec<_> = webpki_roots::TLS_SERVER_ROOTS
        .iter()
        .filter(|anchor| !is_excluded_root(&anchor.subject))
        .collect();
    let removed = total - kept.len();
    assert!(
        removed >= 3,
        "expected >= 3 compromised eMudhra/emSign/AAA roots stripped, got {removed}"
    );
    for anchor in &kept {
        for forbidden in [
            b"emsign".as_slice(),
            b"emudhra".as_slice(),
            b"aaa certificate services".as_slice(),
        ] {
            assert!(
                !contains_ascii_case_insensitive(&anchor.subject, forbidden),
                "excluded root token {:?} remained in filtered trust store",
                String::from_utf8_lossy(forbidden)
            );
        }
    }
    assert!(
        kept.iter()
            .any(|anchor| contains_ascii_case_insensitive(&anchor.subject, b"isrg root")),
        "standard roots (e.g. ISRG Root) must remain trusted"
    );
    let store = filtered_root_store();
    assert_eq!(store.len(), kept.len());
    let _cfg = tls_client_config();
}
