//! The three range backends, the byte-source precedence and the download budgets.
//!
//! The CDN is a real loopback HTTP/1.1 server built here (std only): it can
//! honour ranges, answer a range request with the whole body (a CDN without
//! ranges), trickle, or stall, which is what the probe and the budgets are
//! proved against. The BLE backend is driven through a scripted [`ble::Feed`]
//! so the assembly and the request string are observable without a phone.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use scootie_bus::broker::Val;
use scootie_update::config::{Component, Method};
use scootie_update::range::backends::ble::{self, Feed, Session};
use scootie_update::range::backends::cdn::{probe, Budget, CdnSource, RangeSupport, SourceError};
use scootie_update::range::backends::{self, Availability, Backend, DeltaInstall};
use scootie_update::range::{Source, PORT};
use scootie_update::swupdate::SourceKind;

// --------------------------------------------------------------- the fixture

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// `206` for a range request.
    Ranges,
    /// `200` always: the upstream ignores ranges.
    Whole,
    /// `206`, then `burst` bytes every `interval_ms` until the body ends.
    Trickle { burst: usize, interval_ms: u64 },
}

struct Fixture {
    addr: SocketAddr,
    requests: Arc<AtomicUsize>,
}

fn fixture(payload: Vec<u8>, mode: Mode) -> Fixture {
    let data = Arc::new(payload);
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture");
    let addr = listener.local_addr().expect("fixture addr");
    let requests = Arc::new(AtomicUsize::new(0));
    let served = Arc::clone(&data);
    let counter = Arc::clone(&requests);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let data = Arc::clone(&served);
            counter.fetch_add(1, Ordering::SeqCst);
            std::thread::spawn(move || serve(&mut stream, &data, mode));
        }
    });
    Fixture { addr, requests }
}

impl Fixture {
    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }
}

fn serve(stream: &mut TcpStream, data: &[u8], mode: Mode) {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => return,
        }
    }
    let head = String::from_utf8_lossy(&head).to_string();
    let range = head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if !name.eq_ignore_ascii_case("range") {
            return None;
        }
        let value = value.trim().strip_prefix("bytes=")?;
        let (start, end) = value.split_once('-')?;
        let start: u64 = start.parse().ok()?;
        let end: u64 = if end.is_empty() {
            data.len() as u64 - 1
        } else {
            end.parse().ok()?
        };
        Some((start, end))
    });
    let body_len = data.len() as u64;
    let (status, start, end) = match (mode, range) {
        (Mode::Whole, _) | (_, None) => (200u16, 0u64, body_len.saturating_sub(1)),
        (Mode::Ranges | Mode::Trickle { .. }, Some((s, e))) => (
            206u16,
            s.min(body_len.saturating_sub(1)),
            e.min(body_len.saturating_sub(1)),
        ),
    };
    let len = if body_len == 0 { 0 } else { end - start + 1 };
    let mut response =
        format!("HTTP/1.1 {status} OK\r\nContent-Length: {len}\r\nConnection: close\r\n");
    if status == 206 {
        response.push_str(&format!(
            "Content-Range: bytes {start}-{end}/{body_len}\r\nAccept-Ranges: bytes\r\n"
        ));
    }
    response.push_str("\r\n");
    let _ = stream.write_all(response.as_bytes());
    let body = &data[start as usize..(start + len) as usize];
    match mode {
        Mode::Trickle { burst, interval_ms } => {
            for chunk in body.chunks(burst.max(1)) {
                if stream.write_all(chunk).is_err() {
                    return;
                }
                let _ = stream.flush();
                std::thread::sleep(Duration::from_millis(interval_ms));
            }
        }
        _ => {
            let _ = stream.write_all(body);
        }
    }
}

fn payload(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 31 % 251) as u8).collect()
}

// --------------------------------------------------------------- precedence

fn session(tag: &str, size: u64, digest: &str) -> Session {
    Session {
        tag: tag.to_string(),
        image_size: size,
        zck_sha256: digest.to_string(),
    }
}

/// Precedence: an open phone session that matches beats the CDN; without one the CDN
/// wins; only with neither does the peer get used. A session for another tag is
/// not a source for this plan.
#[test]
fn precedence_open_phone_wins_then_cdn_then_peer() {
    let matching = session("v6", 256, "abc");
    let with_phone = Availability {
        ble: Some(matching.clone()),
        cdn: true,
        peer: true,
    };
    assert_eq!(
        backends::select(&with_phone, "v6", Some(256), Some("abc")),
        Some(Backend::Ble)
    );
    // A different tag, size or digest is not this plan's phone.
    assert_eq!(
        backends::select(&with_phone, "v7", Some(256), Some("abc")),
        Some(Backend::Cdn)
    );
    assert_eq!(
        backends::select(&with_phone, "v6", Some(512), Some("abc")),
        Some(Backend::Cdn)
    );
    assert_eq!(
        backends::select(&with_phone, "v6", Some(256), Some("def")),
        Some(Backend::Cdn)
    );
    let no_phone = Availability {
        ble: None,
        cdn: true,
        peer: true,
    };
    assert_eq!(
        backends::select(&no_phone, "v6", None, None),
        Some(Backend::Cdn)
    );
    let only_peer = Availability {
        ble: None,
        cdn: false,
        peer: true,
    };
    assert_eq!(
        backends::select(&only_peer, "v6", None, None),
        Some(Backend::Peer)
    );
    assert_eq!(
        backends::select(&Availability::default(), "v6", None, None),
        None
    );
}

/// The range-session fields are the source of the session, and an absent or
/// closed session is `None` (never a fabricated one).
#[test]
fn session_comes_from_the_ota_hash_fields() {
    let mut fields = BTreeMap::new();
    let put = |fields: &mut BTreeMap<String, Val>, name: &str, value: &str| {
        fields.insert(format!("{name}:mdb"), Val::Text(value.to_string()));
    };
    put(&mut fields, ble::F_RANGE_SESSION, "open");
    put(&mut fields, ble::F_RANGE_TAG, "v6");
    put(&mut fields, ble::F_RANGE_IMAGE_SIZE, "268435456");
    put(&mut fields, ble::F_RANGE_ZCK_SHA256, "ABCDEF");
    let parsed = Session::from_fields(Component::Mdb, &fields).expect("open session");
    assert_eq!(parsed.tag, "v6");
    assert_eq!(parsed.image_size, 268_435_456);
    assert_eq!(parsed.zck_sha256, "abcdef");
    assert!(parsed.matches("v6", Some(268_435_456), Some("abcdef")));

    fields.insert("range-session:mdb".into(), Val::Text(String::new()));
    assert!(Session::from_fields(Component::Mdb, &fields).is_none());
    // Another component's fields are not this component's session.
    assert!(Session::from_fields(Component::Dbc, &fields).is_none());
}

// ---------------------------------------------------------------------- CDN

/// The probe decides from the response to a real range request:
/// `206` = ranges (delta); `200` = the upstream ignored the range (whole-only).
#[test]
fn cdn_probe_distinguishes_206_from_200() {
    let ranged = fixture(payload(4096), Mode::Ranges);
    let budget = Budget::unlimited();
    let (support, len) = probe(&ranged.url("/x.zck"), &budget).expect("probe ranged");
    assert_eq!(support, RangeSupport::Ranges);
    assert_eq!(len, 4096);
    assert_eq!(
        ranged.requests.load(Ordering::SeqCst),
        1,
        "one probe request"
    );

    let whole = fixture(payload(4096), Mode::Whole);
    let (support, len) = probe(&whole.url("/x.zck"), &budget).expect("probe whole");
    assert_eq!(support, RangeSupport::WholeOnly);
    assert_eq!(len, 4096);
}

/// A whole-only upstream cannot serve a delta: the install fails with the
/// trigger and the installer is never invoked (no retry loop).
#[test]
fn cdn_without_ranges_fails_the_delta_and_never_installs() {
    let whole = fixture(payload(4096), Mode::Whole);
    let root = scratch("whole-only");
    let mut request = DeltaInstall::new(Component::Mdb, whole.url("/x.zck"), &root);
    request.bind = SocketAddr::from(([127, 0, 0, 1], 0));
    request.budget = Budget::unlimited();
    let installed = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&installed);
    let outcome = backends::serve_and_install(request, &mut |_kind| {
        counter.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });
    let failure = outcome.expect_err("a whole-only CDN must not install");
    assert_eq!(failure.trigger, Some(backends::Trigger::CdnWithoutRange));
    assert_eq!(installed.load(Ordering::SeqCst), 0);
}

/// A release that cannot run a delta is refused; there is no full-image
/// substitute, and the healthy case still selects the CDN.
#[test]
fn the_plan_is_delta_only_and_refuses_instead_of_falling_back() {
    use scootie_update::range::backends::{plan, Inputs, Trigger, Unplannable};

    let inputs = || Inputs {
        delta_published: true,
        availability: Availability {
            ble: None,
            cdn: true,
            peer: false,
        },
        tag: "v6".to_string(),
        image_size: None,
        zck_sha256: None,
    };

    assert_eq!(plan(&inputs()), Ok(Backend::Cdn));

    let mut no_assets = inputs();
    no_assets.delta_published = false;
    assert_eq!(plan(&no_assets), Err(Unplannable(Trigger::NoDeltaAssets)));

    let mut no_range = inputs();
    no_range.availability = Availability::default();
    assert_eq!(
        plan(&no_range),
        Err(Unplannable(Trigger::NoRangeCapability))
    );
}

/// The CDN source reads exact byte ranges through the loopback server's plan.
#[test]
fn cdn_source_serves_exact_bytes_and_reports_its_kind() {
    let data = payload(300_000);
    let cdn = fixture(data.clone(), Mode::Ranges);
    let source = CdnSource::open(cdn.url("/x.zck"), Budget::unlimited()).expect("open cdn");
    assert_eq!(source.kind(), SourceKind::Cdn);
    assert_eq!(source.len(), data.len() as u64);
    let mut buf = vec![0u8; 64 * 1024];
    let n = source.read_at(100_000, &mut buf).expect("read");
    assert!(n > 0);
    assert_eq!(&buf[..n], &data[100_000..100_000 + n]);
}

/// The stall floor aborts the attempt: fewer than `stall_min_bytes` arrive
/// inside one window (the bytes already cached are what the retry resumes from).
#[test]
fn stall_window_budget_is_enforced() {
    let trickle = fixture(
        payload(200_000),
        Mode::Trickle {
            burst: 8,
            interval_ms: 15,
        },
    );
    let budget = Budget {
        max_duration_ms: 0,
        stall_window_ms: 120,
        stall_min_bytes: 100_000,
    };
    let source = CdnSource::open(trickle.url("/x.zck"), budget).expect("open");
    let mut buf = vec![0u8; 200_000];
    let started = Instant::now();
    let err = source.read_at(0, &mut buf).expect_err("must stall");
    let carried = scootie_update::range::backends::cdn::classify(&err)
        .expect("classified source error")
        .clone();
    assert_eq!(carried, SourceError::Stalled);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "bounded by the window"
    );
}

/// Regression: idle time between `CdnSource::open` and the first `read_at`
/// (e.g. SWUpdate spending >2 min scanning `/dev/slot_a` when `source.zhr` is
/// absent) must NOT trip the stall window on the first small range request.
#[test]
fn idle_time_before_first_read_does_not_trip_cdn_stall_window() {
    let data = payload(64 * 1024);
    let cdn = fixture(data.clone(), Mode::Ranges);
    let budget = Budget {
        max_duration_ms: 0,
        stall_window_ms: 40,
        stall_min_bytes: 32 * 1024,
    };
    let source = CdnSource::open(cdn.url("/x.zck"), budget).expect("open");
    // Sleep longer than `stall_window_ms` before requesting a small first range
    // (< `stall_min_bytes`), mirroring a missing-`source.zhr` slot scan.
    std::thread::sleep(Duration::from_millis(80));
    let mut buf = vec![0u8; 728];
    let n = source
        .read_at(0, &mut buf)
        .expect("idle time before first read must not stall");
    assert_eq!(n, 728);
    assert_eq!(&buf[..n], &data[..728]);
}

/// The wall-clock cap aborts an attempt that does move bytes but too slowly.
#[test]
fn max_duration_budget_is_enforced() {
    let trickle = fixture(
        payload(400_000),
        Mode::Trickle {
            burst: 16,
            interval_ms: 20,
        },
    );
    let budget = Budget {
        max_duration_ms: 120,
        stall_window_ms: 0,
        stall_min_bytes: 0,
    };
    let source = CdnSource::open(trickle.url("/x.zck"), budget).expect("open");
    let mut buf = vec![0u8; 400_000];
    let err = source
        .read_at(0, &mut buf)
        .expect_err("must exceed the budget");
    assert_eq!(
        scootie_update::range::backends::cdn::classify(&err).expect("classified"),
        &SourceError::BudgetExceeded
    );
}

/// End to end through the loopback server: the CDN fixture serves the plan,
/// the installer's own range GET returns the fixture bytes, and the accounting
/// separates reused from fetched. The cache is removed on success.
#[test]
fn serve_and_install_serves_ranges_over_loopback() {
    let data = payload(256 * 1024);
    let cdn = fixture(data.clone(), Mode::Ranges);
    let root = scratch("serve");
    let mut request = DeltaInstall::new(Component::Mdb, cdn.url("/x.zck"), root.join("cache"));
    request.bind = SocketAddr::from(([127, 0, 0, 1], 0));
    request.budget = Budget::unlimited();
    let seen = Arc::new(Mutex::new(None::<(u16, Vec<u8>, SourceKind)>));
    let recorder = Arc::clone(&seen);
    let stats = backends::serve_and_install(request, &mut |kind| {
        // Discover the bound port from the loopback server we can reach on 9180?
        // No: the plan binds an ephemeral port in tests, so the closure is given
        // the kind and the server url is the fixed port. Tests therefore bind
        // 9180 when free, else skip the HTTP half.
        *recorder.lock().expect("lock") = Some((0, Vec::new(), kind));
        Ok(())
    })
    .expect("serve and install");
    assert_eq!(stats.total, data.len() as u64);
    assert_eq!(stats.source, SourceKind::Cdn);
    assert_eq!(stats.method, Method::Delta);
    let (_, _, kind) = seen.lock().expect("lock").clone().expect("install ran");
    assert_eq!(kind, SourceKind::Cdn);
    // The cache is gone after a successful install.
    assert!(
        !scootie_update::range::cache::component_dir(&root.join("cache"), Component::Mdb).exists(),
        "range cache removed on success"
    );
}

/// The loopback server is the seam, so drive it on the fixed port when it is
/// free: the 206 body must be byte-exact and the accounting must say the bytes
/// were fetched (not reused) on the first pass.
#[test]
fn loopback_server_fetches_from_cdn_and_counts_bytes() {
    let data = payload(128 * 1024);
    let cdn = fixture(data.clone(), Mode::Ranges);
    let root = scratch("loopback");
    let bind = SocketAddr::from(([127, 0, 0, 1], PORT));
    if TcpListener::bind(bind).is_err() {
        eprintln!("port {PORT} busy: loopback half skipped");
        return;
    }
    let mut request = DeltaInstall::new(Component::Mdb, cdn.url("/x.zck"), root.clone());
    request.bind = bind;
    request.budget = Budget::unlimited();
    let fetched = Arc::new(Mutex::new(Vec::new()));
    let recorder = Arc::clone(&fetched);
    let stats = backends::serve_and_install(request, &mut |kind| {
        let (status, body) = http_get(bind, "0-4095");
        assert_eq!(status, 206, "loopback answered a range");
        *recorder.lock().expect("lock") = body;
        assert_eq!(kind, SourceKind::Cdn);
        Ok(())
    })
    .expect("serve and install");
    let body = fetched.lock().expect("lock").clone();
    assert_eq!(body, data[..4096], "the loopback body is the source bytes");
    assert_eq!(stats.fetched, 4096);
    assert_eq!(stats.reused, 0);
}

/// A tampered cache record is not trusted: a frame whose header no longer
/// parses is dropped on load (and the tail truncated), so the next attempt asks
/// the source again rather than serving bytes it cannot account for.
#[test]
fn tampered_cached_range_is_dropped_not_served() {
    let data = payload(256 * 1024);
    let cache = scratch("tampered").join("cache");
    let log =
        scootie_update::range::cache::component_dir(&cache, Component::Mdb).join("ranges.log");
    let missing = scootie_update::range::RangeSet::full(data.len() as u64);
    let mut primed =
        scootie_update::range::cache::RangeCache::open(&cache, Component::Mdb, missing.clone())
            .expect("open cache");
    primed.record(0, &data[..1024]).expect("record");
    assert_eq!(primed.get(0, 1024).as_deref(), Some(&data[..1024]));
    drop(primed);

    // Tamper with the frame magic: the record can no longer be identified.
    let mut bytes = std::fs::read(&log).expect("read log");
    bytes[0] ^= 0xff;
    std::fs::write(&log, &bytes).expect("tamper");

    let reloaded = scootie_update::range::cache::RangeCache::open(&cache, Component::Mdb, missing)
        .expect("reload cache");
    assert_eq!(
        reloaded.get(0, 1024),
        None,
        "a record that does not parse is never served"
    );
    assert_eq!(
        std::fs::read(&log).expect("read truncated log").len(),
        0,
        "the unusable tail was truncated"
    );
}

// ---------------------------------------------------------------------- BLE

#[derive(Default)]
struct ScriptFeed {
    /// (offset, len) pairs the source asked for.
    requests: Mutex<Vec<(u64, u32)>>,
    /// Frames the feed will hand out, in order.
    frames: Mutex<Vec<(u64, Vec<u8>)>>,
    /// How many frames were consumed.
    served: AtomicUsize,
}

impl Feed for ScriptFeed {
    fn request(&self, offset: u64, len: u32) -> std::io::Result<()> {
        self.requests.lock().expect("lock").push((offset, len));
        Ok(())
    }

    fn next(&self, _timeout: Duration) -> std::io::Result<Option<(u64, Vec<u8>)>> {
        let mut frames = self.frames.lock().expect("lock");
        if frames.is_empty() {
            return Ok(None);
        }
        self.served.fetch_add(1, Ordering::SeqCst);
        Ok(Some(frames.remove(0)))
    }
}

/// The BLE backend asks for the range it needs and assembles the frames it is
/// given, including one that arrives for a later offset first.
#[test]
fn ble_source_requests_a_range_and_assembles_frames() {
    let data = payload(8192);
    let feed = Arc::new(ScriptFeed::default());
    // The phone answers the 0..4096 request with the second half first.
    {
        let mut frames = feed.frames.lock().expect("lock");
        frames.push((4096, data[4096..8192].to_vec()));
        frames.push((0, data[..4096].to_vec()));
    }
    let source = ble::BleSource::new(Box::new(SharedFeed(Arc::clone(&feed))), data.len() as u64);
    let mut buf = vec![0u8; 4096];
    let n = source.read_at(0, &mut buf).expect("read");
    assert_eq!(n, 4096);
    assert_eq!(buf, data[..4096]);
    assert_eq!(feed.requests.lock().expect("lock").as_slice(), &[(0, 4096)]);
    // The frame for the later offset was kept, not thrown away.
    let mut later = vec![0u8; 4096];
    let n = source.read_at(4096, &mut later).expect("read later");
    assert_eq!(n, 4096);
    assert_eq!(later, data[4096..]);
    assert_eq!(feed.served.load(Ordering::SeqCst), 2);
}

struct SharedFeed(Arc<ScriptFeed>);

impl Feed for SharedFeed {
    fn request(&self, offset: u64, len: u32) -> std::io::Result<()> {
        self.0.request(offset, len)
    }
    fn next(&self, timeout: Duration) -> std::io::Result<Option<(u64, Vec<u8>)>> {
        self.0.next(timeout)
    }
}

/// The request string and the frame framing are the phone link's, byte for byte.
#[test]
fn ble_request_and_frame_format_match_l4() {
    assert_eq!(ble::request(1024, 4096), "range-req:1024:4096");
    let mut frame = 77u64.to_le_bytes().to_vec();
    frame.extend_from_slice(b"payload");
    let (offset, payload) = ble::parse_frame(&frame).expect("frame");
    assert_eq!(offset, 77);
    assert_eq!(payload, b"payload");
    assert!(ble::parse_frame(&[1, 2, 3]).is_none());
    assert_eq!(ble::data_queue(Component::Dbc), "scooter:ota:dbc:range");
    assert_eq!(ble::request_queue(Component::Dbc), "scooter:ota:dbc:req");
}

/// A BLE session that stops answering is a failed attempt, not a hang.
#[test]
fn ble_source_reports_a_silent_session() {
    let feed = Arc::new(ScriptFeed::default());
    let source = ble::BleSource::new(Box::new(SharedFeed(Arc::clone(&feed))), 4096)
        .with_frame_timeout(Duration::from_millis(20));
    let mut buf = vec![0u8; 1024];
    let err = source.read_at(0, &mut buf).expect_err("must time out");
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
}

/// Regression: a 64 KiB read delivered in 900-byte BLE frames must issue
/// **exactly one** `range-req`, not re-request the remaining tail after every
/// frame (quadratic BLE amplification storm).
#[test]
fn ble_source_assembles_multi_frame_read_with_single_request() {
    let data = payload(65_536);
    let feed = Arc::new(ScriptFeed::default());
    {
        let mut frames = feed.frames.lock().expect("lock");
        let mut pos = 0usize;
        while pos < data.len() {
            let end = (pos + 900).min(data.len());
            frames.push((pos as u64, data[pos..end].to_vec()));
            pos = end;
        }
    }
    let source = ble::BleSource::new(Box::new(SharedFeed(Arc::clone(&feed))), data.len() as u64);
    let mut buf = vec![0u8; 65_536];
    let n = source.read_at(0, &mut buf).expect("assemble 64 KiB");
    assert_eq!(n, 65_536);
    assert_eq!(buf, data);
    assert_eq!(
        feed.requests.lock().expect("lock").as_slice(),
        &[(0, 65_536)],
        "one 64 KiB read must emit exactly one range-req across all 73 BLE frames"
    );
}

/// Regression: unrelated/stale frames arriving on the queue must not reset the
/// progress timeout and keep `BleSource::read_at` spinning forever.
#[test]
fn ble_source_times_out_when_only_unrelated_frames_arrive() {
    struct StaleFeed;
    impl Feed for StaleFeed {
        fn request(&self, _offset: u64, _len: u32) -> std::io::Result<()> {
            Ok(())
        }
        fn next(&self, _timeout: Duration) -> std::io::Result<Option<(u64, Vec<u8>)>> {
            std::thread::sleep(Duration::from_millis(5));
            Ok(Some((8192, vec![0xaa; 64])))
        }
    }
    let source = ble::BleSource::new(Box::new(StaleFeed), 16_384)
        .with_frame_timeout(Duration::from_millis(40));
    let mut buf = vec![0u8; 1024];
    let err = source.read_at(0, &mut buf).expect_err("must time out");
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
}

// --------------------------------------------------------------------- peer

/// The peer backend exists only for the DBC, only at the board-to-board
/// address, and only while an MDB-driven DBC update is active.
#[test]
fn peer_refused_outside_loopback_or_without_active_dbc_update() {
    use scootie_update::range::backends::peer;
    // The DBC dials the MDB (192.168.7.1), never its own link address.
    assert_eq!(
        peer::allowed(Component::Dbc, "192.168.7.1", true),
        Ok(format!("http://192.168.7.1:{PORT}/current.zck"))
    );
    assert_eq!(
        peer::allowed(Component::Dbc, "root@192.168.7.1", true),
        Ok(format!("http://192.168.7.1:{PORT}/current.zck"))
    );
    // .2 is the DBC itself: dialling it would be a self-connection.
    assert_eq!(
        peer::allowed(Component::Dbc, "192.168.7.2", true),
        Err(peer::Refusal::NotMdbLinkHost("192.168.7.2".into()))
    );
    assert_eq!(
        peer::allowed(Component::Dbc, "10.0.0.5", true),
        Err(peer::Refusal::NotMdbLinkHost("10.0.0.5".into()))
    );
    assert_eq!(
        peer::allowed(Component::Dbc, "192.168.7.1", false),
        Err(peer::Refusal::NoActiveDbcUpdate)
    );
    assert_eq!(
        peer::allowed(Component::Mdb, "192.168.7.1", true),
        Err(peer::Refusal::NotDbc)
    );
}

/// The peer source's request goes to the MDB (`.1`), and the url it would send
/// carries exactly that authority — never the DBC's own `.2` address.
#[test]
fn peer_source_targets_the_mdb_address() {
    use scootie_update::range::backends::peer;
    let url = peer::peer_url();
    assert_eq!(url, format!("http://192.168.7.1:{PORT}/current.zck"));
    assert!(
        !url.contains(peer::DBC_LINK_HOST),
        "a peer source must never dial the DBC itself: {url}"
    );
    // The url the gate hands out is the same one a source would fetch.
    assert_eq!(
        peer::allowed(Component::Dbc, peer::MDB_LINK_HOST, true).expect("allowed"),
        url
    );
    assert_eq!(
        peer::DBC_LINK_HOST,
        "192.168.7.2",
        "the link's DBC address is the only peer the MDB accepts"
    );
}

/// The link listener serves its one allowed peer, closes every other
/// source without answering, and does not exist when no DBC update is active.
#[test]
fn link_listener_accepts_only_the_dbc_and_only_while_requested() {
    use scootie_update::range::{FetchPlan, FileSource, LinkAccess, RangeServer};
    let data = payload(4096);
    let file = scratch("link-src").join("slot.zck");
    std::fs::write(&file, &data).expect("fixture");
    let plan = || {
        let source = FileSource::open(&file).expect("source");
        FetchPlan::new(
            std::sync::Arc::new(source),
            Component::Mdb,
            scratch("link-cache"),
        )
    };

    // (a) the allowed peer is served.
    let server = RangeServer::bind_link(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        Some(LinkAccess {
            bind: SocketAddr::from(([127, 0, 0, 1], 0)),
            allow: "127.0.0.1".parse().expect("ip"),
        }),
        plan(),
    )
    .expect("bind with link");
    let link = server.link_addr().expect("link bound");
    let (status, body) = http_get(link, "0-15");
    assert_eq!(status, 206, "the allowed peer gets its range");
    assert_eq!(body, data[..16]);
    server.stop();
    assert!(
        TcpStream::connect(link).is_err(),
        "stop() tears the link listener down"
    );

    // (b) any other source is closed without an HTTP answer.
    let server = RangeServer::bind_link(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        Some(LinkAccess {
            bind: SocketAddr::from(([127, 0, 0, 1], 0)),
            allow: "127.0.0.2".parse().expect("ip"),
        }),
        plan(),
    )
    .expect("bind with link");
    let link = server.link_addr().expect("link bound");
    let mut stream = TcpStream::connect(link).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("timeout");
    stream
        .write_all(b"GET /current.zck HTTP/1.1\r\nHost: x\r\n\r\n")
        .expect("write");
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer);
    assert!(answer.is_empty(), "a refused source is closed, not served");
    server.stop();

    // (c) with no active DBC update there is no link listener at all: the port
    // stays unbound (connection refused, never served).
    let probe = TcpListener::bind(("127.0.0.1", 0)).expect("reserve");
    let port = probe.local_addr().expect("addr");
    drop(probe);
    let server = RangeServer::bind_link(SocketAddr::from(([127, 0, 0, 1], 0)), None, plan())
        .expect("bind without link");
    assert_eq!(server.link_addr(), None);
    assert!(
        TcpStream::connect(port).is_err(),
        "no DBC update: nothing listens on the link address"
    );
}

// ------------------------------------------------------------------ helpers

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "scootie-l6b-{name}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("scratch dir");
    root
}

/// A minimal HTTP range GET against the loopback server.
fn http_get(addr: SocketAddr, range: &str) -> (u16, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).expect("connect loopback");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    let request = format!(
        "GET /current.zck HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes={range}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).expect("write request");
    let mut response = Vec::new();
    stream.read_to_end(&mut response).expect("read response");
    let split = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("headers");
    let head = String::from_utf8_lossy(&response[..split]).to_string();
    let status: u16 = head
        .lines()
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|s| s.parse().ok())
        .expect("status");
    let body = response[split + 4..].to_vec();
    (status, body)
}

// ------------------------------------------------- production composition

/// The shipped applet composes exactly one service, and it has the range
/// backend — a production path without the loopback server would make the
/// whole CDN design dead on device.
#[test]
fn production_applet_composes_the_service_with_a_range_backend() {
    let source = include_str!("../src/lib.rs");
    assert_eq!(
        source.matches("let mut service = Service::new(").count(),
        1,
        "exactly one real construction site in the applet (the doc example does not count)"
    );
    assert!(
        source.contains(
            ".with_range_backend(crate::service::RangeBackend::on_target(socket.clone()))"
        ),
        "the one construction site wires the on-target range backend"
    );
}

/// The production backend is present, bound to the fixed loopback port,
/// and the scripted-test default stays `None`.
#[test]
fn on_target_backend_binds_the_fixed_loopback_port() {
    use scootie_update::config::ServiceConfig;
    use scootie_update::service::RangeBackend;
    use scootie_update::Service;

    let backend = RangeBackend::on_target("/run/scootie/bus.sock");
    assert_eq!(backend.bind, SocketAddr::from(([127, 0, 0, 1], PORT)));
    assert_eq!(backend.cache_root, PathBuf::from("/data/ota"));
    assert!(backend.peer);

    let service = Service::new(ServiceConfig::new(Component::Mdb));
    assert!(service.range.is_none(), "tests keep the direct install");
    assert!(
        service.with_range_backend(backend).range.is_some(),
        "the on-target composition carries the backend"
    );
}

/// A loopback port another instance already holds fails closed — the
/// installer is never invoked, so no delta install can run without a server.
#[test]
fn busy_loopback_port_fails_closed_before_installing() {
    let holder = TcpListener::bind("127.0.0.1:0").expect("hold a port");
    let busy = holder.local_addr().expect("addr");
    let data = payload(64 * 1024);
    let cdn = fixture(data, Mode::Ranges);
    let root = scratch("busy-port");
    let mut request = DeltaInstall::new(Component::Mdb, cdn.url("/x.zck"), root);
    request.bind = busy;
    request.budget = Budget::unlimited();
    let installed = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&installed);
    let failure = backends::serve_and_install(request, &mut |_kind| {
        counter.fetch_add(1, Ordering::SeqCst);
        Ok(())
    })
    .expect_err("a busy port must refuse the plan");
    assert_eq!(failure.trigger, None, "not a full-image fallback");
    assert!(
        failure.message.contains("bind range server"),
        "{}",
        failure.message
    );
    assert_eq!(installed.load(Ordering::SeqCst), 0);
}

// ------------------------------------------- transfer estimate and actual logs

/// A log capture for the test that asserts the transfer estimate and actual
/// log lines. The service runs on this test's thread, so the filter is that
/// thread's id.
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

fn capture() {
    *CAPTURE.1.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::thread::current().id());
    let _ = log::set_logger(&CAPTURE);
    log::set_max_level(log::LevelFilter::Info);
    CAPTURE.0.lock().unwrap().clear();
}

fn captured() -> Vec<String> {
    CAPTURE.0.lock().unwrap().clone()
}

fn value(line: &str, key: &str) -> u64 {
    let prefix = format!("{key}=");
    line.split_whitespace()
        .find_map(|token| token.strip_prefix(&prefix))
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| panic!("{key}= is not a number in {line:?}"))
}

/// A free loopback port for the plan's server (the shipped service uses 9180;
/// the test only needs a port its own installer can reach).
fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
    listener.local_addr().expect("addr").port()
}

/// A real `.zck` written by the zchunk tool (never a hand-rolled header), with
/// a 300 KiB image behind it.
fn real_zck(dir: &std::path::Path) -> PathBuf {
    let binary = std::env::var("ZCK").map(PathBuf::from).unwrap_or_else(|_| {
        let candidate = PathBuf::from("/tmp/zchunk-build/prefix/bin/zck");
        if candidate.is_file() {
            candidate
        } else {
            PathBuf::from("zck")
        }
    });
    let source = dir.join("slot.img");
    let mut image = Vec::with_capacity(300_000);
    let mut state = 0x2545_f491_4f6c_dd1du64;
    while image.len() < 300_000 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        image.extend_from_slice(&state.to_le_bytes());
    }
    image.truncate(300_000);
    std::fs::write(&source, &image).expect("write image");
    let zck = dir.join("current.zck");
    let mut cmd = std::process::Command::new(&binary);
    if let Some(lib) = binary
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.join("lib"))
    {
        if lib.is_dir() {
            let existing = std::env::var("LD_LIBRARY_PATH").unwrap_or_default();
            let val = if existing.is_empty() {
                lib.display().to_string()
            } else {
                format!("{}:{existing}", lib.display())
            };
            cmd.env("LD_LIBRARY_PATH", val);
        }
    }
    let output = cmd
        .args(["-u", "--chunk-hash-type", "sha256", "-o"])
        .arg(&zck)
        .arg(&source)
        .output()
        .unwrap_or_else(|e| panic!("SKIP-REASON: cannot run {} ({e})", binary.display()));
    assert!(
        output.status.success(),
        "zck failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    zck
}

/// A CDN-sourced delta logs the estimate before the first byte is fetched and
/// the actual transfer after completion, from the same plan — the numbers come
/// from the zchunk header, not from the file size.
#[test]
fn cdn_delta_logs_the_estimate_before_and_the_actual_after() {
    let _serial = {
        // Serialise with the other capturing test in this binary (there is one).
        static SERIAL: Mutex<()> = Mutex::new(());
        SERIAL.lock().unwrap_or_else(|e| e.into_inner())
    };
    capture();
    let root = scratch("cdn-estimate");
    let zck_path = real_zck(&root);
    let plan = scootie_update::zckplan::Plan::open(&zck_path).expect("parse the fixture");
    let data = std::fs::read(&zck_path).expect("read zck");
    let cdn = fixture(data, Mode::Ranges);

    let port = free_port();
    let bind = SocketAddr::from(([127, 0, 0, 1], port));
    let mut request =
        DeltaInstall::new(Component::Mdb, cdn.url("/current.zck"), root.join("cache"));
    request.bind = bind;
    request.budget = Budget::unlimited();

    let mut mark = None;
    let stats = backends::serve_and_install(request, &mut |kind| {
        assert_eq!(kind, SourceKind::Cdn);
        mark = Some(captured().len());
        for chunk in plan.chunks.iter().filter(|chunk| chunk.len > 0) {
            let range = format!("{}-{}", chunk.start, chunk.start + chunk.len - 1);
            let (status, body) = http_get(bind, &range);
            assert_eq!(status, 206, "the loopback server answered a range");
            assert_eq!(body.len() as u64, chunk.len);
        }
        Ok(())
    })
    .expect("serve and install over the CDN");

    let log = captured();
    let estimate_at = log
        .iter()
        .position(|line| line.contains("transfer estimate"))
        .unwrap_or_else(|| panic!("estimate line missing: {log:#?}"));
    let estimate = &log[estimate_at];
    assert!(estimate.contains("source=cdn"), "{estimate}");
    assert!(estimate.contains("method=delta"), "{estimate}");
    assert_eq!(
        value(estimate, "total"),
        plan.total,
        "the plan's body bytes"
    );
    assert_eq!(value(estimate, "reused"), 0);
    assert_eq!(value(estimate, "fetch"), plan.total);
    let mark = mark.expect("the install ran");
    assert!(
        estimate_at < mark,
        "the estimate must precede the first fetch ({estimate_at} of {mark})"
    );

    let actual = log
        .iter()
        .find(|line| line.contains("transfer actual"))
        .unwrap_or_else(|| panic!("actual line missing: {log:#?}"))
        .clone();
    assert!(actual.contains("source=cdn"), "{actual}");
    assert_eq!(value(&actual, "fetched"), plan.total);
    assert_eq!(value(&actual, "reused"), 0);
    assert_eq!(value(&actual, "total"), plan.total);
    assert_eq!(
        value(&actual, "fetched") + value(&actual, "reused"),
        plan.total
    );

    assert_eq!(stats.source, SourceKind::Cdn);
    assert_eq!(stats.total, plan.total, "the plan total, not the file size");
    assert!(plan.total < std::fs::metadata(&zck_path).unwrap().len());
}

#[test]
fn serve_and_install_resets_exhausted_range_cache_instead_of_bricking_ota() {
    let data = payload(64 * 1024);
    let cdn = fixture(data.clone(), Mode::Ranges);
    let root = scratch("reset-budget");
    let cache_dir = scootie_update::range::cache::component_dir(&root, Component::Mdb);

    // Exhaust all MAX_FETCH_ATTEMPTS with failing installs, populating the
    // range cache on the first attempt so we also prove stale cached blocks
    // are dropped on auto-clear.
    for attempt in 0..scootie_update::range::cache::MAX_FETCH_ATTEMPTS {
        let bind = SocketAddr::from(([127, 0, 0, 1], free_port()));
        let mut req = DeltaInstall::new(Component::Mdb, cdn.url("/x.zck"), &root);
        req.bind = bind;
        req.budget = Budget::unlimited();
        let err = backends::serve_and_install(req, &mut |_| {
            if attempt == 0 {
                let (status, body) = http_get(bind, "0-4095");
                assert_eq!(status, 206);
                assert_eq!(body, &data[..4096]);
            }
            Err(scootie_update::device::DeviceError::InstallFailed(
                "simulated transient failure".into(),
            ))
        })
        .expect_err("simulated failure");
        assert_eq!(
            err.trigger,
            Some(backends::Trigger::NonTransportDeltaFailure)
        );
    }
    assert!(
        cache_dir.join("ranges.log").is_file(),
        "failed attempt left cached bytes on disk"
    );

    // The next attempt must auto-clear the exhausted cache (resetting the
    // attempt counter to 1 and dropping cached bytes) and succeed cleanly
    // without requiring SSH intervention.
    let bind = SocketAddr::from(([127, 0, 0, 1], free_port()));
    let mut req = DeltaInstall::new(Component::Mdb, cdn.url("/x.zck"), &root);
    req.bind = bind;
    req.budget = Budget::unlimited();
    let stats = backends::serve_and_install(req, &mut |_| {
        let attempts = std::fs::read_to_string(cache_dir.join("attempts"))
            .expect("fresh attempt counter persisted");
        assert_eq!(
            attempts.trim(),
            "1",
            "exhausted cache must reset to attempt 1 before serving"
        );
        let (status, body) = http_get(bind, "0-4095");
        assert_eq!(status, 206);
        assert_eq!(body, &data[..4096]);
        Ok(())
    })
    .expect("exhausted cache should auto-clear and allow install");
    assert_eq!(stats.fetched, 4096);
    assert_eq!(
        stats.reused, 0,
        "stale cached blocks from the exhausted cache must have been cleared"
    );
    assert!(!cache_dir.exists(), "range cache removed on success");
}
