//! Minimal std-only HTTP/1.1 server for POST /route and POST /locate.
//!
//! Each TCP connection runs on its own bounded worker thread so slow or idle
//! keep-alive connections cannot monopolize a small fixed worker pool. Header
//! lines and total request time are bounded.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::engine::{ApiError, Engine};

pub const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
pub const IO_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_LINE_BYTES: usize = 8192;
const MAX_CONCURRENT_CONNECTIONS: usize = 32;
const CONNECTION_STACK_BYTES: usize = 256 * 1024;

struct HttpRequest {
    method: String,
    path: String,
    body: Vec<u8>,
    keep_alive: bool,
}

enum RequestError {
    Io,
    Bad(String),
    TooLarge(String),
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

fn error_body(status: u16, message: &str) -> Vec<u8> {
    let value = json!({
        "error_code": status,
        "error": message,
        "status_code": status,
        "status": reason_phrase(status),
    });
    serde_json::to_vec(&value)
        .unwrap_or_else(|_| b"{\"error\":\"internal error\",\"status_code\":500}".to_vec())
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    body: &[u8],
    keep_alive: bool,
) -> std::io::Result<()> {
    let connection = if keep_alive { "keep-alive" } else { "close" };
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: {}\r\n\r\n",
        status,
        reason_phrase(status),
        body.len(),
        connection
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

/// Read one CRLF/LF-terminated line without buffering an unbounded line. The
/// total request deadline is enforced even if the peer trickles bytes.
fn read_line_bounded(
    reader: &mut BufReader<TcpStream>,
    max_bytes: usize,
    deadline: Instant,
) -> Result<Option<Vec<u8>>, RequestError> {
    let mut out = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(RequestError::Io);
        }
        let _ = reader
            .get_mut()
            .set_read_timeout(Some(remaining.min(IO_TIMEOUT)));
        let mut consume_len;
        let mut found_newline = false;
        {
            let buf = reader.fill_buf().map_err(|_| RequestError::Io)?;
            if buf.is_empty() {
                return if out.is_empty() {
                    Ok(None)
                } else {
                    Err(RequestError::Bad("truncated request".to_string()))
                };
            }
            if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                consume_len = pos + 1;
                if out.len() + consume_len > max_bytes {
                    return Err(RequestError::Bad(
                        "request line or header line too long".to_string(),
                    ));
                }
                out.extend_from_slice(&buf[..consume_len]);
                found_newline = true;
            } else {
                consume_len = buf.len();
                if out.len() + consume_len > max_bytes {
                    return Err(RequestError::Bad(
                        "request line or header line too long".to_string(),
                    ));
                }
                out.extend_from_slice(buf);
            }
        }
        if consume_len == 0 {
            consume_len = 1; // defensive; fill_buf returned nonempty above
        }
        reader.consume(consume_len);
        if found_newline {
            return Ok(Some(out));
        }
    }
}

fn read_request(reader: &mut BufReader<TcpStream>) -> Result<Option<HttpRequest>, RequestError> {
    let deadline = Instant::now() + IO_TIMEOUT;
    let Some(first) = read_line_bounded(reader, MAX_LINE_BYTES, deadline)? else {
        return Ok(None);
    };
    let line = std::str::from_utf8(&first)
        .map_err(|_| RequestError::Bad("request line is not UTF-8".to_string()))?;
    let line = line.trim_end_matches(['\r', '\n']);
    if line.is_empty() {
        return Ok(None);
    }
    let mut parts = line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| RequestError::Bad("missing method".to_string()))?
        .to_string();
    let target = parts
        .next()
        .ok_or_else(|| RequestError::Bad("missing request target".to_string()))?
        .to_string();
    let version = parts
        .next()
        .ok_or_else(|| RequestError::Bad("missing HTTP version".to_string()))?
        .to_string();
    if parts.next().is_some() {
        return Err(RequestError::Bad("malformed request line".to_string()));
    }
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(RequestError::Bad("unsupported HTTP version".to_string()));
    }

    let mut content_length: Option<u64> = None;
    let mut transfer_encoding: Option<String> = None;
    let mut connection_header: Option<String> = None;
    let mut header_bytes = first.len();
    loop {
        let Some(line_buf) = read_line_bounded(reader, MAX_LINE_BYTES, deadline)? else {
            return Err(RequestError::Io);
        };
        header_bytes += line_buf.len();
        if header_bytes > MAX_HEADER_BYTES {
            return Err(RequestError::Bad("request headers too large".to_string()));
        }
        let line = std::str::from_utf8(&line_buf)
            .map_err(|_| RequestError::Bad("header is not UTF-8".to_string()))?;
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| RequestError::Bad("malformed header".to_string()))?;
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim().to_string();
        match name.as_str() {
            "content-length" => {
                let len = value
                    .parse::<u64>()
                    .map_err(|_| RequestError::Bad("invalid Content-Length".to_string()))?;
                if let Some(prev) = content_length {
                    if prev != len {
                        return Err(RequestError::Bad(
                            "conflicting Content-Length headers".to_string(),
                        ));
                    }
                }
                content_length = Some(len);
            }
            "transfer-encoding" => transfer_encoding = Some(value.to_ascii_lowercase()),
            "connection" => connection_header = Some(value.to_ascii_lowercase()),
            _ => {}
        }
    }

    if let Some(te) = &transfer_encoding {
        if !te.trim().is_empty() && te.trim() != "identity" {
            return Err(RequestError::Bad(
                "chunked or transfer-encoded request bodies are not supported".to_string(),
            ));
        }
    }
    let length = content_length.unwrap_or(0);
    if length > MAX_BODY_BYTES as u64 {
        return Err(RequestError::TooLarge(format!(
            "request body exceeds {} bytes",
            MAX_BODY_BYTES
        )));
    }
    let mut body = vec![0u8; length as usize];
    let mut filled = 0usize;
    while filled < body.len() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(RequestError::Io);
        }
        let _ = reader
            .get_mut()
            .set_read_timeout(Some(remaining.min(IO_TIMEOUT)));
        match reader.read(&mut body[filled..]) {
            Ok(0) => return Err(RequestError::Io),
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(RequestError::Io),
        }
    }

    let conn = connection_header.unwrap_or_default();
    let has_close = conn.split(',').any(|t| t.trim() == "close");
    let has_keep_alive = conn.split(',').any(|t| t.trim() == "keep-alive");
    let keep_alive = if version == "HTTP/1.1" {
        !has_close
    } else {
        has_keep_alive && !has_close
    };
    let path = target
        .split('?')
        .next()
        .unwrap_or(target.as_str())
        .to_string();
    Ok(Some(HttpRequest {
        method,
        path,
        body,
        keep_alive,
    }))
}

fn dispatch(request: &HttpRequest, engine: &Engine) -> (u16, Vec<u8>) {
    match request.method.as_str() {
        "POST" => match request.path.as_str() {
            "/route" => match engine.route_body(&request.body) {
                Ok(body) => (200, body),
                Err(err) => (err.status, error_body(err.status, &err.message)),
            },
            "/locate" => match engine.locate_body(&request.body) {
                Ok(body) => (200, body),
                Err(err) => (err.status, error_body(err.status, &err.message)),
            },
            _ => (404, error_body(404, "not found")),
        },
        _ => match request.path.as_str() {
            "/route" | "/locate" => (405, error_body(405, "use POST for /route and /locate")),
            _ => (404, error_body(404, "not found")),
        },
    }
}

fn handle_connection(stream: TcpStream, engine: &Engine) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_nodelay(true);
    let mut reader = BufReader::new(stream);
    loop {
        match read_request(&mut reader) {
            Ok(Some(request)) => {
                let keep_alive = request.keep_alive;
                let (status, body) = dispatch(&request, engine);
                if write_response(reader.get_mut(), status, &body, keep_alive).is_err() {
                    break;
                }
                if !keep_alive {
                    break;
                }
            }
            Ok(None) => break,
            Err(RequestError::Bad(message)) => {
                let body = error_body(400, &message);
                let _ = write_response(reader.get_mut(), 400, &body, false);
                break;
            }
            Err(RequestError::TooLarge(message)) => {
                let body = error_body(413, &message);
                let _ = write_response(reader.get_mut(), 413, &body, false);
                break;
            }
            Err(RequestError::Io) => break,
        }
    }
}

/// Run the HTTP server on an already-bound listener until `shutdown` is set or
/// accept fails with a non-transient error. Connections run on bounded threads
/// so idle keep-alive or slow connections do not block new requests.
pub fn serve(
    listener: TcpListener,
    engine: Arc<Engine>,
    shutdown: Arc<AtomicBool>,
) -> std::io::Result<()> {
    listener.set_nonblocking(true)?;
    let active = Arc::new(AtomicUsize::new(0));
    loop {
        if shutdown.load(Ordering::Relaxed) {
            return Ok(());
        }
        match listener.accept() {
            Ok((stream, _peer)) => {
                if active.load(Ordering::Relaxed) >= MAX_CONCURRENT_CONNECTIONS {
                    let mut stream = stream;
                    let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
                    let body = error_body(503, "server busy");
                    let _ = write_response(&mut stream, 503, &body, false);
                    continue;
                }
                active.fetch_add(1, Ordering::Relaxed);
                let connection_engine = Arc::clone(&engine);
                let connection_active = Arc::clone(&active);
                let spawn = thread::Builder::new()
                    .name("scootie-router-conn".to_string())
                    .stack_size(CONNECTION_STACK_BYTES)
                    .spawn(move || {
                        handle_connection(stream, &connection_engine);
                        connection_active.fetch_sub(1, Ordering::Relaxed);
                    });
                if spawn.is_err() {
                    active.fetch_sub(1, Ordering::Relaxed);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

pub fn api_error_to_body(err: &ApiError) -> Vec<u8> {
    error_body(err.status, &err.message)
}
