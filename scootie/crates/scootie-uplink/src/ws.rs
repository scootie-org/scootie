//! The on-target `CloudLink`: RFC6455 client over std TCP (`ws://`) or rustls
//! + webpki roots (`wss://`).
//!
//! Established connections run with `set_nonblocking(true)` so `recv()`,
//! `send()`, and `flush()` never block the main loop; buffered outbound writes
//! are drained via `POLLOUT` in the service's `poll(2)` loop. Dialing (DNS,
//! TCP, TLS, and WebSocket handshake) runs off-thread via `start_connect()` /
//! `poll_connect()` bounded by `CONNECT_TIMEOUT`.

use std::io::{self, ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::io::{AsRawFd, RawFd};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tungstenite::client::IntoClientRequest;
use tungstenite::protocol::WebSocketConfig;
use tungstenite::{Error as WsError, Message, WebSocket};
use url::Url;

use crate::device::{CloudLink, ConnectPoll, Frame, LinkError};

/// Bound the TCP dial + TLS/websocket handshake.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Cap inbound WebSocket messages and frames so a malicious or misbehaving
/// peer cannot exhaust the service cgroup (tungstenite defaults to 64 MiB).
const MAX_WS_MESSAGE_SIZE: usize = 1024 * 1024;
const MAX_WS_FRAME_SIZE: usize = 256 * 1024;
/// Linux TCP_USER_TIMEOUT: drop a connection whose unacknowledged data stalls.
#[cfg(target_os = "linux")]
const TCP_USER_TIMEOUT_MS: libc::c_uint = 30_000;

/// Subject markers for compromised eMudhra / emSign root CAs explicitly
/// excluded from the trust store (matched ASCII case-insensitively on raw DER
/// subject bytes).
const COMPROMISED_ROOT_MARKERS: &[&[u8]] = &[b"emsign", b"emudhra", b"aaa certificate services"];

fn contains_ascii_case_insensitive(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

fn is_compromised_root(anchor: &rustls::pki_types::TrustAnchor<'_>) -> bool {
    let subject = anchor.subject.as_ref();
    COMPROMISED_ROOT_MARKERS
        .iter()
        .any(|marker| contains_ascii_case_insensitive(subject, marker))
}

/// Build the rustls root store from `webpki_roots::TLS_SERVER_ROOTS` with
/// compromised eMudhra / emSign / AAA Certificate Services anchors stripped.
pub(crate) fn filtered_root_cert_store() -> rustls::RootCertStore {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(
        webpki_roots::TLS_SERVER_ROOTS
            .iter()
            .filter(|anchor| !is_compromised_root(anchor))
            .cloned(),
    );
    roots
}

enum WsStream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl WsStream {
    fn raw_fd(&self) -> RawFd {
        match self {
            WsStream::Plain(s) => s.as_raw_fd(),
            WsStream::Tls(s) => s.get_ref().as_raw_fd(),
        }
    }
}

impl Read for WsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            WsStream::Plain(s) => s.read(buf),
            WsStream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for WsStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            WsStream::Plain(s) => s.write(buf),
            WsStream::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            WsStream::Plain(s) => s.flush(),
            WsStream::Tls(s) => s.flush(),
        }
    }
}

type DialResult = Result<WebSocket<WsStream>, LinkError>;
type DialSlot = Arc<Mutex<Option<(u64, DialResult)>>>;

struct PendingDial {
    gen: u64,
    slot: DialSlot,
}

/// A client WebSocket to `uplink-server`.
pub struct WsCloud {
    socket: Option<WebSocket<WsStream>>,
    connect_timeout: Duration,
    wants_flush: bool,
    flush_since: Option<Instant>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
    dial_gen: u64,
    pending_dial: Option<PendingDial>,
    /// One rustls config for the process lifetime so TLS session resumption
    /// works across reconnects.
    tls_config: Option<Arc<rustls::ClientConfig>>,
    last_inbound: Option<Instant>,
    inbound_activity: bool,
}

impl Default for WsCloud {
    fn default() -> Self {
        WsCloud::new()
    }
}

impl WsCloud {
    pub fn new() -> WsCloud {
        WsCloud {
            socket: None,
            connect_timeout: CONNECT_TIMEOUT,
            wants_flush: false,
            flush_since: None,
            wake: None,
            dial_gen: 0,
            pending_dial: None,
            tls_config: None,
            last_inbound: None,
            inbound_activity: false,
        }
    }

    pub fn with_wake(wake: Arc<dyn Fn() + Send + Sync>) -> WsCloud {
        WsCloud {
            wake: Some(wake),
            ..WsCloud::new()
        }
    }

    /// Test/dev seam: shorten the connect timeout so a loopback test is quick.
    pub fn with_timeouts(connect: Duration, _read: Duration) -> WsCloud {
        WsCloud {
            connect_timeout: connect,
            ..WsCloud::new()
        }
    }

    /// Raw file descriptor of the connected WebSocket TCP stream for `poll(2)`.
    pub fn raw_fd(&self) -> Option<RawFd> {
        self.socket
            .as_ref()
            .map(|ws| ws.get_ref().raw_fd())
            .filter(|&fd| fd >= 0)
    }

    fn server_url_ok(url: &Url) -> Result<(), LinkError> {
        match url.scheme() {
            "ws" | "wss" => Ok(()),
            other => Err(LinkError::Offline(format!(
                "unsupported cloud URL scheme {other:?} (want ws or wss)"
            ))),
        }
    }

    fn dial_tcp(url: &Url, host: &str, connect_timeout: Duration) -> Result<TcpStream, LinkError> {
        let port = url.port_or_known_default().ok_or_else(|| {
            LinkError::Offline(format!("cloud URL has no port: {}", url.as_str()))
        })?;
        let mut addrs = (host, port)
            .to_socket_addrs()
            .map_err(|e| LinkError::Offline(format!("resolve {host}:{port}: {e}")))?;
        let addr = addrs
            .next()
            .ok_or_else(|| LinkError::Offline(format!("no address for {host}:{port}")))?;
        let stream = TcpStream::connect_timeout(&addr, connect_timeout)
            .map_err(|e| LinkError::Offline(format!("dial {host}:{port}: {e}")))?;
        // Handshake runs blocking with bounded read/write timeouts before switching to non-blocking.
        stream
            .set_read_timeout(Some(connect_timeout))
            .map_err(|e| LinkError::Offline(format!("read timeout: {e}")))?;
        stream
            .set_write_timeout(Some(connect_timeout))
            .map_err(|e| LinkError::Offline(format!("write timeout: {e}")))?;
        let _ = stream.set_nodelay(true);
        Self::apply_tcp_user_timeout(&stream);
        Ok(stream)
    }

    #[cfg(target_os = "linux")]
    fn apply_tcp_user_timeout(stream: &TcpStream) {
        let value = TCP_USER_TIMEOUT_MS;
        let rc = unsafe {
            libc::setsockopt(
                stream.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_USER_TIMEOUT,
                &value as *const libc::c_uint as *const libc::c_void,
                std::mem::size_of_val(&value) as libc::socklen_t,
            )
        };
        if rc != 0 {
            log::warn!(
                "cannot set TCP_USER_TIMEOUT: {}",
                io::Error::last_os_error()
            );
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn apply_tcp_user_timeout(_stream: &TcpStream) {}

    fn build_tls_config() -> Arc<rustls::ClientConfig> {
        // Multiple crates in the workspace may build rustls with different
        // providers; installing the ring provider here is idempotent.
        let _ = rustls::crypto::ring::default_provider().install_default();
        let roots = filtered_root_cert_store();
        let mut config = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.resumption = rustls::client::Resumption::in_memory_sessions(256);
        Arc::new(config)
    }

    /// Return the cached TLS client config, building it on first use. The same
    /// `Arc` is reused across reconnects for session resumption.
    fn cached_tls_config(&mut self) -> Arc<rustls::ClientConfig> {
        self.tls_config
            .get_or_insert_with(Self::build_tls_config)
            .clone()
    }

    fn tls_stream(
        stream: TcpStream,
        host: &str,
        config: Arc<rustls::ClientConfig>,
    ) -> Result<WsStream, LinkError> {
        let server_name = rustls::pki_types::ServerName::try_from(host.to_string())
            .map_err(|e| LinkError::Offline(format!("invalid TLS server name {host:?}: {e}")))?;
        let conn = rustls::ClientConnection::new(config, server_name)
            .map_err(|e| LinkError::Offline(format!("TLS client: {e}")))?;
        Ok(WsStream::Tls(Box::new(rustls::StreamOwned::new(
            conn, stream,
        ))))
    }

    fn establish_socket(
        server_url: &str,
        connect_timeout: Duration,
        tls_config: Arc<rustls::ClientConfig>,
    ) -> Result<WebSocket<WsStream>, LinkError> {
        if server_url.trim().is_empty() {
            return Err(LinkError::Offline("cloud URL is empty".to_string()));
        }
        let url = Url::parse(server_url)
            .map_err(|e| LinkError::Offline(format!("bad cloud URL {server_url:?}: {e}")))?;
        Self::server_url_ok(&url)?;
        let host = url
            .host_str()
            .ok_or_else(|| LinkError::Offline(format!("cloud URL has no host: {server_url}")))?
            .to_string();
        let stream = Self::dial_tcp(&url, &host, connect_timeout)?;
        let nonblock_handle = stream
            .try_clone()
            .map_err(|e| LinkError::Offline(format!("socket handle: {e}")))?;
        let stream = if url.scheme() == "wss" {
            Self::tls_stream(stream, &host, tls_config)?
        } else {
            WsStream::Plain(stream)
        };
        let request = server_url
            .into_client_request()
            .map_err(|e| LinkError::Offline(format!("websocket request: {e}")))?;
        let ws_config = WebSocketConfig::default()
            .max_message_size(Some(MAX_WS_MESSAGE_SIZE))
            .max_frame_size(Some(MAX_WS_FRAME_SIZE));
        let (socket, _response) =
            tungstenite::client::client_with_config(request, stream, Some(ws_config))
                .map_err(|e| LinkError::Offline(format!("websocket handshake: {e}")))?;
        nonblock_handle
            .set_nonblocking(true)
            .map_err(|e| LinkError::Offline(format!("set_nonblocking: {e}")))?;
        Ok(socket)
    }
}

fn flush_once<S: Read + Write>(
    socket: &mut WebSocket<S>,
    wants_flush: &mut bool,
    flush_since: &mut Option<Instant>,
    timeout: Duration,
    op: &str,
) -> Result<(), LinkError> {
    match socket.flush() {
        Ok(()) => {
            *wants_flush = false;
            *flush_since = None;
            Ok(())
        }
        Err(WsError::Io(ref e))
            if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
        {
            *wants_flush = true;
            let since = *flush_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= timeout {
                return Err(LinkError::Io(format!("websocket {op} timed out")));
            }
            Ok(())
        }
        Err(e) => Err(LinkError::Io(format!("websocket {op}: {e}"))),
    }
}

impl CloudLink for WsCloud {
    fn connect(&mut self, server_url: &str) -> Result<(), LinkError> {
        self.close();
        let tls_config = self.cached_tls_config();
        let socket = Self::establish_socket(server_url, self.connect_timeout, tls_config)?;
        self.socket = Some(socket);
        self.wants_flush = false;
        self.flush_since = None;
        self.last_inbound = Some(Instant::now());
        self.inbound_activity = false;
        Ok(())
    }

    fn start_connect(&mut self, server_url: &str) -> ConnectPoll {
        self.close();
        if server_url.trim().is_empty() {
            return ConnectPoll::Failed(LinkError::Offline("cloud URL is empty".to_string()));
        }
        let url = match Url::parse(server_url) {
            Ok(u) => u,
            Err(e) => {
                return ConnectPoll::Failed(LinkError::Offline(format!(
                    "bad cloud URL {server_url:?}: {e}"
                )))
            }
        };
        if let Err(e) = Self::server_url_ok(&url) {
            return ConnectPoll::Failed(e);
        }
        if url.host_str().is_none() {
            return ConnectPoll::Failed(LinkError::Offline(format!(
                "cloud URL has no host: {server_url}"
            )));
        }

        self.dial_gen = self.dial_gen.wrapping_add(1);
        let gen = self.dial_gen;
        let slot = Arc::new(Mutex::new(None));
        let worker_slot = Arc::clone(&slot);
        let url_owned = server_url.to_string();
        let timeout = self.connect_timeout;
        let wake = self.wake.clone();
        let tls_config = self.cached_tls_config();
        match std::thread::Builder::new()
            .name("uplink-dial".into())
            .spawn(move || {
                let res = Self::establish_socket(&url_owned, timeout, tls_config);
                {
                    let mut guard = worker_slot.lock().unwrap_or_else(|e| e.into_inner());
                    *guard = Some((gen, res));
                }
                if let Some(cb) = wake {
                    cb();
                }
            }) {
            Ok(_) => {
                self.pending_dial = Some(PendingDial { gen, slot });
                ConnectPoll::Pending
            }
            Err(e) => ConnectPoll::Failed(LinkError::Offline(format!("spawning dial worker: {e}"))),
        }
    }

    fn poll_connect(&mut self) -> ConnectPoll {
        let Some(pending) = self.pending_dial.as_ref() else {
            return ConnectPoll::Pending;
        };
        let done = {
            let mut guard = pending.slot.lock().unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        let Some((gen, res)) = done else {
            return ConnectPoll::Pending;
        };
        if gen != pending.gen {
            return ConnectPoll::Pending;
        }
        self.pending_dial = None;
        match res {
            Ok(socket) => {
                self.socket = Some(socket);
                self.wants_flush = false;
                self.flush_since = None;
                self.last_inbound = Some(Instant::now());
                self.inbound_activity = false;
                ConnectPoll::Ready
            }
            Err(e) => ConnectPoll::Failed(e),
        }
    }

    fn send(&mut self, frame: Frame) -> Result<(), LinkError> {
        let timeout = self.connect_timeout;
        let message = match frame {
            Frame::Text(text) => Message::Text(text.into()),
            Frame::Binary(bytes) => Message::Binary(bytes.into()),
        };
        let socket = self
            .socket
            .as_mut()
            .ok_or_else(|| LinkError::Offline("no cloud connection".to_string()))?;
        match socket.write(message) {
            Ok(()) => {}
            Err(WsError::Io(ref e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
            Err(e) => return Err(LinkError::Io(format!("websocket send: {e}"))),
        }
        flush_once(
            socket,
            &mut self.wants_flush,
            &mut self.flush_since,
            timeout,
            "send",
        )
    }

    fn wants_flush(&self) -> bool {
        self.wants_flush
    }

    fn flush(&mut self) -> Result<(), LinkError> {
        let timeout = self.connect_timeout;
        let Some(socket) = self.socket.as_mut() else {
            self.wants_flush = false;
            self.flush_since = None;
            return Ok(());
        };
        flush_once(
            socket,
            &mut self.wants_flush,
            &mut self.flush_since,
            timeout,
            "flush",
        )
    }

    fn recv(&mut self) -> Result<Option<Frame>, LinkError> {
        let Some(mut socket) = self.socket.take() else {
            return Ok(None);
        };
        let timeout = self.connect_timeout;
        let mut wants_flush = self.wants_flush;
        let mut flush_since = self.flush_since;
        let mut activity = false;
        let result = loop {
            match socket.read() {
                Ok(message) => {
                    // Any decoded WebSocket message, including control frames,
                    // proves the peer is alive.
                    self.last_inbound = Some(Instant::now());
                    activity = true;
                    match message {
                        Message::Text(text) => {
                            break Ok(Some(Frame::Text(text.as_str().to_string())))
                        }
                        Message::Binary(bytes) => {
                            break Ok(Some(Frame::Binary(bytes.to_vec())))
                        }
                        Message::Ping(_) => {
                            // tungstenite auto-queues the Pong in `read()`; attempt one
                            // non-blocking flush and leave remainder for POLLOUT.
                            if let Err(e) = flush_once(
                                &mut socket,
                                &mut wants_flush,
                                &mut flush_since,
                                timeout,
                                "pong",
                            ) {
                                break Err(e);
                            }
                            continue;
                        }
                        Message::Pong(_) => continue,
                        Message::Close(_) => {
                            break Err(LinkError::Offline(
                                "server closed the websocket".to_string(),
                            ))
                        }
                        Message::Frame(_) => continue,
                    }
                }
                Err(WsError::Io(e))
                    if matches!(
                        e.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                    ) =>
                {
                    break Ok(None)
                }
                Err(WsError::ConnectionClosed | WsError::AlreadyClosed) => {
                    break Err(LinkError::Offline("websocket closed".to_string()))
                }
                Err(e) => break Err(LinkError::Offline(format!("websocket read: {e}"))),
            }
        };
        self.wants_flush = wants_flush;
        self.flush_since = flush_since;
        self.inbound_activity |= activity;
        if result.is_ok() {
            self.socket = Some(socket);
        }
        result
    }

    fn take_inbound_activity(&mut self) -> bool {
        std::mem::take(&mut self.inbound_activity)
    }

    fn stale(&self, timeout: Duration) -> bool {
        self.last_inbound
            .is_none_or(|at| at.elapsed() >= timeout)
    }

    fn close(&mut self) {
        self.pending_dial = None;
        self.wants_flush = false;
        self.flush_since = None;
        self.last_inbound = None;
        self.inbound_activity = false;
        if let Some(mut socket) = self.socket.take() {
            let _ = socket.close(None);
            let _ = socket.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filtered_root_cert_store_strips_compromised_emudhra_anchors() {
        let total = webpki_roots::TLS_SERVER_ROOTS.len();
        let stripped: Vec<_> = webpki_roots::TLS_SERVER_ROOTS
            .iter()
            .filter(|a| is_compromised_root(a))
            .collect();
        let kept: Vec<_> = webpki_roots::TLS_SERVER_ROOTS
            .iter()
            .filter(|a| !is_compromised_root(a))
            .collect();

        assert!(
            stripped.len() >= 3,
            "expected at least 3 compromised eMudhra/emSign/AAA anchors stripped, got {}",
            stripped.len()
        );
        assert!(
            kept.iter().all(|a| !is_compromised_root(a)),
            "kept roots must contain zero compromised eMudhra/emSign/AAA anchors"
        );
        // Standard roots (e.g. ISRG Root X1 / DigiCert) remain intact.
        assert!(
            kept.iter()
                .any(|a| contains_ascii_case_insensitive(a.subject.as_ref(), b"isrg root")),
            "standard ISRG root must be preserved"
        );
        let store = filtered_root_cert_store();
        assert_eq!(store.len(), total - stripped.len());
    }

    #[test]
    fn pong_flush_retries_would_block_without_duplicating_pong() {
        use std::io::Cursor;
        use tungstenite::protocol::Role;

        struct FlakyWriteStream {
            rx: Cursor<Vec<u8>>,
            tx: Vec<u8>,
            would_block_remaining: usize,
            interrupted_remaining: usize,
        }

        impl Read for FlakyWriteStream {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.rx.read(buf)
            }
        }

        impl Write for FlakyWriteStream {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if self.would_block_remaining > 0 {
                    self.would_block_remaining -= 1;
                    return Err(io::Error::from(ErrorKind::WouldBlock));
                }
                if self.interrupted_remaining > 0 {
                    self.interrupted_remaining -= 1;
                    return Err(io::Error::from(ErrorKind::Interrupted));
                }
                self.tx.extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        // Unmasked server Ping frame with payload [0xCA, 0xFE].
        let ping_frame = vec![0x89, 0x02, 0xCA, 0xFE];
        let stream = FlakyWriteStream {
            rx: Cursor::new(ping_frame),
            tx: Vec::new(),
            would_block_remaining: 2,
            interrupted_remaining: 1,
        };
        let mut ws = WebSocket::from_raw_socket(stream, Role::Client, None);

        // Reading Ping auto-queues exactly one Pong; non-blocking flush_once
        // leaves wants_flush armed across WouldBlock/Interrupted until flushed.
        assert_eq!(
            ws.read().expect("read ping"),
            Message::Ping(vec![0xCA, 0xFE].into())
        );
        let mut wants_flush = false;
        let mut flush_since = None;
        for _ in 0..3 {
            flush_once(
                &mut ws,
                &mut wants_flush,
                &mut flush_since,
                Duration::from_millis(200),
                "pong",
            )
            .expect("non-blocking flush must not fail on WouldBlock");
            assert!(wants_flush);
        }
        flush_once(
            &mut ws,
            &mut wants_flush,
            &mut flush_since,
            Duration::from_millis(200),
            "pong",
        )
        .expect("pong flush must succeed once writable");
        assert!(!wants_flush);

        // Verify the client emitted exactly one masked Pong frame (opcode 0x8A,
        // 2-byte masked header + 4-byte mask + 2-byte payload = 8 bytes).
        let written = &ws.get_ref().tx;
        assert_eq!(
            written.len(),
            8,
            "expected single pong frame, got {written:02X?}"
        );
        assert_eq!(written[0], 0x8A);
        assert_eq!(written[1], 0x82);
    }

    #[test]
    fn tls_client_config_is_cached_across_calls() {
        let mut cloud = WsCloud::new();
        let first = cloud.cached_tls_config();
        let second = cloud.cached_tls_config();
        assert!(
            Arc::ptr_eq(&first, &second),
            "TLS resumption requires reusing one ClientConfig Arc"
        );
        assert!(cloud.tls_config.is_some());
    }

    #[test]
    fn stale_tracks_inbound_liveness() {
        let mut cloud = WsCloud::new();
        assert!(cloud.stale(Duration::from_millis(1)));
        cloud.last_inbound = Some(Instant::now());
        assert!(!cloud.stale(Duration::from_secs(30)));
        cloud.inbound_activity = true;
        assert!(cloud.take_inbound_activity());
        assert!(!cloud.take_inbound_activity());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_socket_gets_tcp_user_timeout_and_nodelay() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || listener.accept().unwrap().0);
        let stream = TcpStream::connect(addr).unwrap();
        let _peer = handle.join().unwrap();
        let _ = stream.set_nodelay(true);
        WsCloud::apply_tcp_user_timeout(&stream);

        let mut value: libc::c_uint = 0;
        let mut len = std::mem::size_of_val(&value) as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_USER_TIMEOUT,
                &mut value as *mut libc::c_uint as *mut libc::c_void,
                &mut len,
            )
        };
        assert_eq!(rc, 0);
        assert_eq!(value, TCP_USER_TIMEOUT_MS);
        let mut nodelay: libc::c_int = 0;
        let mut len = std::mem::size_of_val(&nodelay) as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_NODELAY,
                &mut nodelay as *mut libc::c_int as *mut libc::c_void,
                &mut len,
            )
        };
        assert_eq!(rc, 0);
        assert_ne!(nodelay, 0);
    }
}
