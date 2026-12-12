//! The on-target `CloudLink`: a blocking RFC6455 client with non-blocking
//! reads over std TCP (plain `ws://`) or rustls + the webpki roots (`wss://`).
//!
//! The service's loop calls [`CloudLink::recv`] once per pump and expects it
//! never to block. That is achieved with a short socket read timeout: a
//! `WouldBlock`/`TimedOut` is "no frame right now", not a link failure, and the
//! next call resumes the same WebSocket. The dial itself is bounded by
//! `CONNECT_TIMEOUT`; the service's reconnect ladder owns retries.

use std::io::ErrorKind;
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::io::{AsRawFd, RawFd};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tungstenite::client::IntoClientRequest;
use tungstenite::protocol::WebSocketConfig;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Error as WsError, Message, WebSocket};
use url::Url;

use crate::device::{CloudLink, LinkError};

/// Bound the TCP dial + TLS/websocket handshake.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Cap inbound WebSocket messages and frames so a malicious or misbehaving
/// peer cannot exhaust the service cgroup (tungstenite defaults to 64 MiB).
const MAX_WS_MESSAGE_SIZE: usize = 1024 * 1024;
const MAX_WS_FRAME_SIZE: usize = 256 * 1024;

/// A client WebSocket to `uplink-server`.
pub struct WsCloud {
    socket: Option<WebSocket<MaybeTlsStream<TcpStream>>>,
    connect_timeout: Duration,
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
        }
    }

    /// Test/dev seam: shorten the connect timeout so a loopback test is quick.
    pub fn with_timeouts(connect: Duration, _read: Duration) -> WsCloud {
        WsCloud {
            socket: None,
            connect_timeout: connect,
        }
    }

    /// Raw file descriptor of the connected WebSocket TCP stream for `poll(2)`.
    pub fn raw_fd(&self) -> Option<RawFd> {
        self.socket
            .as_ref()
            .map(|ws| match ws.get_ref() {
                MaybeTlsStream::Plain(s) => s.as_raw_fd(),
                MaybeTlsStream::Rustls(s) => s.get_ref().as_raw_fd(),
                _ => -1,
            })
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

    fn dial(&self, url: &Url, host: &str) -> Result<TcpStream, LinkError> {
        let port = url.port_or_known_default().ok_or_else(|| {
            LinkError::Offline(format!("cloud URL has no port: {}", url.as_str()))
        })?;
        let mut addrs = (host, port)
            .to_socket_addrs()
            .map_err(|e| LinkError::Offline(format!("resolve {host}:{port}: {e}")))?;
        let addr = addrs
            .next()
            .ok_or_else(|| LinkError::Offline(format!("no address for {host}:{port}")))?;
        let stream = TcpStream::connect_timeout(&addr, self.connect_timeout)
            .map_err(|e| LinkError::Offline(format!("dial {host}:{port}: {e}")))?;
        // TLS/WebSocket setup spans network round trips. The short steady-state
        // poll timeout would abort ordinary cellular-latency handshakes.
        stream
            .set_read_timeout(Some(self.connect_timeout))
            .map_err(|e| LinkError::Offline(format!("read timeout: {e}")))?;
        stream
            .set_write_timeout(Some(self.connect_timeout))
            .map_err(|e| LinkError::Offline(format!("write timeout: {e}")))?;
        let _ = stream.set_nodelay(true);
        Ok(stream)
    }

    fn tls_stream(
        &self,
        stream: TcpStream,
        host: &str,
    ) -> Result<MaybeTlsStream<TcpStream>, LinkError> {
        // Multiple crates in the workspace may build rustls with different
        // providers; installing the ring provider here is idempotent.
        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let config = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let server_name = rustls::pki_types::ServerName::try_from(host.to_string())
            .map_err(|e| LinkError::Offline(format!("invalid TLS server name {host:?}: {e}")))?;
        let conn = rustls::ClientConnection::new(Arc::new(config), server_name)
            .map_err(|e| LinkError::Offline(format!("TLS client: {e}")))?;
        Ok(MaybeTlsStream::Rustls(rustls::StreamOwned::new(
            conn, stream,
        )))
    }
}

impl CloudLink for WsCloud {
    fn connect(&mut self, server_url: &str) -> Result<(), LinkError> {
        self.close();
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
        let stream = self.dial(&url, &host)?;
        let timeout_socket = stream
            .try_clone()
            .map_err(|e| LinkError::Offline(format!("socket timeout handle: {e}")))?;
        let stream = if url.scheme() == "wss" {
            self.tls_stream(stream, &host)?
        } else {
            MaybeTlsStream::Plain(stream)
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
        // Switch the established session to non-blocking mode so `recv()`
        // drains immediately and the main loop can wait in `poll(2)`.
        timeout_socket
            .set_nonblocking(true)
            .map_err(|e| LinkError::Offline(format!("set_nonblocking: {e}")))?;
        self.socket = Some(socket);
        Ok(())
    }

    fn send(&mut self, frame: &str) -> Result<(), LinkError> {
        let fd = self.raw_fd();
        let socket = self
            .socket
            .as_mut()
            .ok_or_else(|| LinkError::Offline("no cloud connection".to_string()))?;
        let deadline = Instant::now() + self.connect_timeout;
        match socket.send(Message::Text(frame.to_string().into())) {
            Ok(()) => Ok(()),
            Err(WsError::Io(ref e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
            {
                // Flush the partially buffered write with bounded POLLOUT waits.
                loop {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Err(LinkError::Io("websocket send timed out".to_string()));
                    }
                    if let Some(raw_fd) = fd {
                        let mut pfd = libc::pollfd {
                            fd: raw_fd,
                            events: libc::POLLOUT,
                            revents: 0,
                        };
                        let ms = rem.as_millis().min(i32::MAX as u128) as libc::c_int;
                        // SAFETY: `pfd` is a valid single-element pollfd.
                        let _ = unsafe { libc::poll(&mut pfd, 1, ms) };
                    }
                    match socket.flush() {
                        Ok(()) => return Ok(()),
                        Err(WsError::Io(ref e))
                            if matches!(
                                e.kind(),
                                ErrorKind::WouldBlock | ErrorKind::Interrupted
                            ) =>
                        {
                            continue
                        }
                        Err(e) => return Err(LinkError::Io(format!("websocket send: {e}"))),
                    }
                }
            }
            Err(e) => Err(LinkError::Io(format!("websocket send: {e}"))),
        }
    }

    fn recv(&mut self) -> Result<Option<String>, LinkError> {
        let Some(mut socket) = self.socket.take() else {
            return Ok(None);
        };
        let result = loop {
            match socket.read() {
                Ok(Message::Text(text)) => break Ok(Some(text.as_str().to_string())),
                // The protocol is text-only; decode a binary frame for
                // tolerance rather than dropping a server reply.
                Ok(Message::Binary(bytes)) => {
                    break Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
                }
                Ok(Message::Ping(payload)) => {
                    // tungstenite queues the pong; flush it before reading on.
                    if let Err(e) = socket.send(Message::Pong(payload)) {
                        break Err(LinkError::Io(format!("websocket pong: {e}")));
                    }
                }
                Ok(Message::Pong(_)) => continue,
                Ok(Message::Close(_)) => {
                    break Err(LinkError::Offline(
                        "server closed the websocket".to_string(),
                    ))
                }
                Ok(Message::Frame(_)) => continue,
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
        if result.is_ok() {
            self.socket = Some(socket);
        }
        result
    }

    fn close(&mut self) {
        if let Some(mut socket) = self.socket.take() {
            let _ = socket.close(None);
            let _ = socket.flush();
        }
    }
}
