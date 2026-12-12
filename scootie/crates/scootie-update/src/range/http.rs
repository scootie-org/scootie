//! HTTP/1.1 over std `TcpStream`: the wire SWUpdate's delta handler speaks.
//!
//! One request per line, headers, no body (GET/HEAD only). `Content-Length` is
//! always sent, so keep-alive connection reuse is unambiguous; the listener
//! hands every connection its own thread and the request loop ends on
//! `Connection: close`, a 6 s idle timeout (`REQUEST_DEADLINE`), or
//! [`RangeServer::stop`].
//!
//! [`RangeServer::stop`]: super::RangeServer::stop
//!
//! Range semantics follow RFC 9110 closely enough for libcurl:
//! * no `Range` → `200` with the full body and `Accept-Ranges: bytes`;
//! * one (or coalesced) range → `206` + `Content-Range`;
//! * several disjoint ranges → `206 multipart/byteranges`;
//! * a syntactically invalid `Range` is ignored (`200`, as the RFC permits);
//! * a valid but unsatisfiable one → `416` + `Content-Range: bytes */total`.
//!
//! Adjacent/overlapping ranges are coalesced before answering so the common
//! zchunk pattern of consecutive chunks becomes a single-part `206`, while
//! disjoint multi-range requests (`max-ranges="8"`) are answered as
//! `206 multipart/byteranges`.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::{Range, RangeSet, Shared, BLOCK};

const PATH: &str = "/current.zck";
const MAX_HEAD: usize = 16 * 1024;
/// Deadline for a whole request header and the idle keep-alive read timeout.
/// A loopback request is under 200 B, so 6 s is generous; a trickling or
/// stalled client is dropped instead of pinning a worker.
const REQUEST_DEADLINE: Duration = Duration::from_secs(6);
/// Per-`write(2)` poll slice so response writes notice `stop` promptly without
/// misinterpreting consumer backpressure as a dead client.
const WRITE_POLL_TIMEOUT: Duration = Duration::from_secs(2);
/// Maximum time a response write may make zero forward progress before the
/// connection is dropped. SWUpdate decompresses and writes large zchunk ranges
/// straight to eMMC inside libcurl's receive callback, so multi-second pauses
/// are normal and must not sever a `multipart/byteranges` stream.
const WRITE_INACTIVITY_TIMEOUT: Duration = Duration::from_secs(120);
const BOUNDARY: &str = "scootie-range-boundary";
const OCTET: &str = "application/octet-stream";

/// Serve one keep-alive connection until it closes or the server stops.
pub(crate) fn serve(mut stream: TcpStream, shared: &Shared, stop: &AtomicBool) -> io::Result<()> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(REQUEST_DEADLINE));
    let _ = stream.set_write_timeout(Some(WRITE_POLL_TIMEOUT));
    let mut buf: Vec<u8> = Vec::new();
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let Some(req) = read_request(&mut stream, &mut buf)? else {
            return Ok(());
        };
        let keep_alive = req.keep_alive();
        handle(&mut stream, shared, &req, keep_alive, stop)?;
        stream.flush()?;
        if !keep_alive {
            return Ok(());
        }
    }
}

struct Request {
    method: String,
    target: String,
    version: String,
    headers: Vec<(String, String)>,
}

impl Request {
    fn parse(head: &str) -> Option<Request> {
        let mut lines = head.split("\r\n");
        let mut first = lines.next()?.split(' ');
        let method = first.next()?.to_string();
        let target = first.next()?.to_string();
        let version = first.next().unwrap_or("HTTP/1.1").to_string();
        let headers = lines
            .filter_map(|l| {
                l.split_once(':')
                    .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
            })
            .collect();
        Some(Request {
            method,
            target,
            version,
            headers,
        })
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn keep_alive(&self) -> bool {
        match self.header("connection").map(|v| v.to_ascii_lowercase()) {
            Some(v) if v.contains("close") => false,
            Some(v) if v.contains("keep-alive") => true,
            _ => self.version != "HTTP/1.0",
        }
    }
}

fn read_request(stream: &mut TcpStream, buf: &mut Vec<u8>) -> io::Result<Option<Request>> {
    let started = Instant::now();
    loop {
        if let Some(end) = find(buf, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).into_owned();
            buf.drain(..end + 4);
            return Ok(Request::parse(&head));
        }
        // A client that trickles a byte at a time never trips the socket
        // timeout; the whole-header deadline is what drops it.
        if buf.len() > MAX_HEAD || started.elapsed() > REQUEST_DEADLINE {
            return Ok(None);
        }
        let mut chunk = [0u8; 4096];
        match stream.read(&mut chunk) {
            Ok(0) => return Ok(None),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            // An idle keep-alive connection: close it, the next request opens
            // a new one. Also the read timeout firing during `stop()`.
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Ok(None)
            }
            Err(e) => return Err(e),
        }
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn handle(
    stream: &mut TcpStream,
    shared: &Shared,
    req: &Request,
    keep_alive: bool,
    stop: &AtomicBool,
) -> io::Result<()> {
    let total = shared.plan.total;
    let conn = if keep_alive { "keep-alive" } else { "close" };
    if req.target != PATH {
        return status(stream, 404, "Not Found", conn, stop);
    }
    let head_only = req.method == "HEAD";
    if req.method != "GET" && !head_only {
        return status(stream, 405, "Method Not Allowed", conn, stop);
    }
    let ranges = match req.header("range") {
        None => None,
        Some(value) => match parse_ranges(value, total) {
            Ranges::Invalid => None,
            Ranges::Unsatisfiable => return unsatisfiable(stream, total, conn, stop),
            Ranges::Ok(list) => Some(list),
        },
    };
    match ranges {
        None => full(stream, shared, total, head_only, conn, stop),
        Some(list) if list.len() == 1 => {
            single(stream, shared, list[0], total, head_only, conn, stop)
        }
        Some(list) => multipart(stream, shared, &list, total, head_only, conn, stop),
    }
}

fn status(
    stream: &mut TcpStream,
    code: u16,
    reason: &str,
    conn: &str,
    stop: &AtomicBool,
) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 {code} {reason}\r\nAccept-Ranges: bytes\r\nContent-Length: 0\r\nConnection: {conn}\r\n\r\n"
    );
    write_all_checked(stream, head.as_bytes(), stop)
}

fn unsatisfiable(
    stream: &mut TcpStream,
    total: u64,
    conn: &str,
    stop: &AtomicBool,
) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 416 Range Not Satisfiable\r\nAccept-Ranges: bytes\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: {conn}\r\n\r\n"
    );
    write_all_checked(stream, head.as_bytes(), stop)
}

fn full(
    stream: &mut TcpStream,
    shared: &Shared,
    total: u64,
    head_only: bool,
    conn: &str,
    stop: &AtomicBool,
) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Type: {OCTET}\r\nContent-Length: {total}\r\nConnection: {conn}\r\n\r\n"
    );
    write_all_checked(stream, head.as_bytes(), stop)?;
    if head_only {
        return Ok(());
    }
    let mut offset = 0;
    while offset < total {
        let len = BLOCK.min(total - offset);
        write_all_checked(stream, &shared.block(offset, len)?, stop)?;
        offset += len;
    }
    Ok(())
}

fn single(
    stream: &mut TcpStream,
    shared: &Shared,
    range: Range,
    total: u64,
    head_only: bool,
    conn: &str,
    stop: &AtomicBool,
) -> io::Result<()> {
    let first = if head_only {
        None
    } else {
        let len = BLOCK.min(range.len());
        match shared.block(range.start, len) {
            Ok(bytes) => Some(bytes),
            Err(e) => {
                log::warn!("range server upstream read failed: {e}");
                let _ = status(stream, 502, "Bad Gateway", "close", stop);
                return Err(e);
            }
        }
    };
    let head = format!(
        "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Type: {OCTET}\r\nContent-Range: bytes {}-{}/{total}\r\nContent-Length: {}\r\nConnection: {conn}\r\n\r\n",
        range.start,
        range.end,
        range.len()
    );
    write_all_checked(stream, head.as_bytes(), stop)?;
    let Some(first) = first else {
        return Ok(());
    };
    write_all_checked(stream, &first, stop)?;
    let next = range.start + first.len() as u64;
    if next <= range.end {
        write_range(
            stream,
            shared,
            Range {
                start: next,
                end: range.end,
            },
            stop,
        )?;
    }
    Ok(())
}

fn multipart(
    stream: &mut TcpStream,
    shared: &Shared,
    ranges: &[Range],
    total: u64,
    head_only: bool,
    conn: &str,
    stop: &AtomicBool,
) -> io::Result<()> {
    // Prefetch the first block before committing to `206 Partial Content` so
    // an immediate upstream failure returns a clean `502 Bad Gateway` instead
    // of a truncated multipart stream that confuses SWUpdate's zstd decoder.
    let first = if head_only || ranges.is_empty() {
        None
    } else {
        let len = BLOCK.min(ranges[0].len());
        match shared.block(ranges[0].start, len) {
            Ok(bytes) => Some(bytes),
            Err(e) => {
                log::warn!("range server upstream read failed: {e}");
                let _ = status(stream, 502, "Bad Gateway", "close", stop);
                return Err(e);
            }
        }
    };
    let mut heads = Vec::with_capacity(ranges.len());
    let mut body_len: u64 = 0;
    for r in ranges {
        let head = format!(
            "--{BOUNDARY}\r\nContent-Type: {OCTET}\r\nContent-Range: bytes {}-{}/{total}\r\n\r\n",
            r.start, r.end
        );
        body_len += head.len() as u64 + r.len() + 2;
        heads.push(head);
    }
    let closing = format!("--{BOUNDARY}--\r\n");
    body_len += closing.len() as u64;
    let head = format!(
        "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Type: multipart/byteranges; boundary={BOUNDARY}\r\nContent-Length: {body_len}\r\nConnection: {conn}\r\n\r\n"
    );
    write_all_checked(stream, head.as_bytes(), stop)?;
    if head_only {
        return Ok(());
    }
    for (idx, (head, range)) in heads.iter().zip(ranges).enumerate() {
        write_all_checked(stream, head.as_bytes(), stop)?;
        if idx == 0 {
            if let Some(ref bytes) = first {
                write_all_checked(stream, bytes, stop)?;
                let next = range.start + bytes.len() as u64;
                if next <= range.end {
                    write_range(
                        stream,
                        shared,
                        Range {
                            start: next,
                            end: range.end,
                        },
                        stop,
                    )?;
                }
            }
        } else {
            write_range(stream, shared, *range, stop)?;
        }
        write_all_checked(stream, b"\r\n", stop)?;
    }
    write_all_checked(stream, closing.as_bytes(), stop)
}

fn write_range(
    stream: &mut TcpStream,
    shared: &Shared,
    range: Range,
    stop: &AtomicBool,
) -> io::Result<()> {
    let mut offset = range.start;
    while offset <= range.end {
        let len = BLOCK.min(range.end - offset + 1);
        write_all_checked(stream, &shared.block(offset, len)?, stop)?;
        offset += len;
    }
    Ok(())
}

/// Write `data` to `stream`, tolerating consumer backpressure up to
/// [`WRITE_INACTIVITY_TIMEOUT`] of zero forward progress while still exiting
/// within [`WRITE_POLL_TIMEOUT`] when `stop` is raised.
fn write_all_checked(stream: &mut TcpStream, mut data: &[u8], stop: &AtomicBool) -> io::Result<()> {
    let mut last_progress = Instant::now();
    while !data.is_empty() {
        if stop.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "range server stopping",
            ));
        }
        match stream.write(data) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write response bytes",
                ))
            }
            Ok(n) => {
                data = &data[n..];
                last_progress = Instant::now();
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if last_progress.elapsed() >= WRITE_INACTIVITY_TIMEOUT {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

enum Ranges {
    /// Syntax error: the header is ignored and the full body is served.
    Invalid,
    /// Valid syntax, nothing satisfiable: `416`.
    Unsatisfiable,
    /// Satisfiable, sorted and coalesced.
    Ok(Vec<Range>),
}

fn parse_ranges(value: &str, total: u64) -> Ranges {
    let prefix = value.get(..6).unwrap_or("");
    if !prefix.eq_ignore_ascii_case("bytes=") {
        return Ranges::Invalid;
    }
    let mut parsed_any = false;
    let mut out: Vec<Range> = Vec::new();
    for spec in value[6..].split(',') {
        let spec = spec.trim();
        if spec.is_empty() {
            continue;
        }
        let Some((start, end)) = spec.split_once('-') else {
            return Ranges::Invalid;
        };
        match (start.trim(), end.trim()) {
            ("", "") => return Ranges::Invalid,
            ("", suffix) => {
                let Ok(n) = suffix.parse::<u64>() else {
                    return Ranges::Invalid;
                };
                parsed_any = true;
                if n == 0 || total == 0 {
                    continue;
                }
                out.push(Range {
                    start: total.saturating_sub(n),
                    end: total - 1,
                });
            }
            (start, "") => {
                let Ok(s) = start.parse::<u64>() else {
                    return Ranges::Invalid;
                };
                parsed_any = true;
                if s >= total {
                    continue;
                }
                out.push(Range {
                    start: s,
                    end: total - 1,
                });
            }
            (start, end) => {
                let (Ok(s), Ok(e)) = (start.parse::<u64>(), end.parse::<u64>()) else {
                    return Ranges::Invalid;
                };
                parsed_any = true;
                if s > e || s >= total {
                    continue;
                }
                out.push(Range {
                    start: s,
                    end: e.min(total - 1),
                });
            }
        }
    }
    if !parsed_any {
        return Ranges::Invalid;
    }
    if out.is_empty() {
        return Ranges::Unsatisfiable;
    }
    Ranges::Ok(RangeSet::new(out).ranges().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_parsing_covers_the_rfc_forms() {
        let Ranges::Ok(r) = parse_ranges("bytes=0-99", 4096) else {
            panic!("single range")
        };
        assert_eq!(r, vec![Range { start: 0, end: 99 }]);
        let Ranges::Ok(r) = parse_ranges("bytes=0-9,10-19", 4096) else {
            panic!("coalesced")
        };
        assert_eq!(r, vec![Range { start: 0, end: 19 }]);
        assert!(
            matches!(parse_ranges("bytes=9-2", 4096), Ranges::Unsatisfiable),
            "an inverted range is unsatisfiable, not invalid"
        );
        assert!(
            matches!(parse_ranges("bytes=-0", 4096), Ranges::Unsatisfiable),
            "a zero suffix is unsatisfiable"
        );
        assert!(
            matches!(parse_ranges("lines=0-1", 4096), Ranges::Invalid),
            "another unit is ignored"
        );
    }
}
