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
use std::sync::Arc;
use std::time::Duration;

use tungstenite::client::IntoClientRequest;
use tungstenite::protocol::WebSocketConfig;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Error as WsError, Message, WebSocket};
use url::Url;

use crate::device::{CloudLink, LinkError};

/// Bound the TCP dial + TLS/websocket handshake.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long one `recv` may wait for bytes before reporting "none pending".
const READ_TIMEOUT: Duration = Duration::from_millis(20);
/// Cap inbound WebSocket messages and frames so a malicious or misbehaving
/// peer cannot exhaust the service cgroup (tungstenite defaults to 64 MiB).
const MAX_WS_MESSAGE_SIZE: usize = 1024 * 1024;
const MAX_WS_FRAME_SIZE: usize = 256 * 1024;

/// A client WebSocket to `uplink-server`.
pub struct WsCloud {
    socket: Option<WebSocket<MaybeTlsStream<TcpStream>>>,
    connect_timeout: Duration,
    read_timeout: Duration,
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
            read_timeout: READ_TIMEOUT,
        }
    }

    /// Test/dev seam: shorten both timeouts so a loopback test is quick.
    pub fn with_timeouts(connect: Duration, read: Duration) -> WsCloud {
        WsCloud {
            socket: None,
            connect_timeout: connect,
            read_timeout: read,
        }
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
        // The clone shares socket options with the plain/TLS transport.
        // Only an established session uses the short nonblocking poll budget.
        timeout_socket
            .set_read_timeout(Some(self.read_timeout))
            .map_err(|e| LinkError::Offline(format!("read timeout: {e}")))?;
        self.socket = Some(socket);
        Ok(())
    }

    fn send(&mut self, frame: &str) -> Result<(), LinkError> {
        let socket = self
            .socket
            .as_mut()
            .ok_or_else(|| LinkError::Offline("no cloud connection".to_string()))?;
        socket
            .send(Message::Text(frame.to_string().into()))
            .map_err(|e| LinkError::Io(format!("websocket send: {e}")))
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
