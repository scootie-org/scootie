//! Byte-range sources for `.scootiemap` targets: local files and HTTP(S).
//!
//! The update engine reads the target header, bucket tables, and missing
//! payloads through [`RangeReader`], never by loading the whole target file.

use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::time::Duration;

use crate::error::{MapstoreError, Result};

/// A random-access byte source of known length.
pub trait RangeReader: Send + Sync {
    /// Total length of the resource in bytes.
    fn len(&self) -> u64;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Read up to `buf.len()` bytes at absolute `offset`. A short read is
    /// allowed only at EOF; callers that need a full range use [`read_exact_at`].
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;
}

/// Read exactly `buf.len()` bytes at `offset`, rejecting short reads.
pub fn read_exact_at(reader: &dyn RangeReader, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    let mut done = 0usize;
    while done < buf.len() {
        let at = offset
            .checked_add(done as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "range offset overflow"))?;
        let n = reader.read_at(at, &mut buf[done..])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!(
                    "short range read at offset {at}: wanted {} bytes",
                    buf.len() - done
                ),
            ));
        }
        done += n;
    }
    Ok(())
}

/// Allocate and read a bounded range from a source.
pub fn read_range(
    reader: &dyn RangeReader,
    offset: u64,
    len: u64,
    max_len: u64,
    what: &str,
) -> Result<Vec<u8>> {
    if len > max_len {
        return Err(MapstoreError::new(format!(
            "{what} range length {len} exceeds bound {max_len}"
        )));
    }
    let end = offset
        .checked_add(len)
        .ok_or_else(|| MapstoreError::new(format!("{what} range offset overflow")))?;
    if end > reader.len() {
        return Err(MapstoreError::new(format!(
            "{what} range {offset}+{len} exceeds source length {}",
            reader.len()
        )));
    }
    let len_usize = usize::try_from(len).map_err(|_| {
        MapstoreError::new(format!("{what} range length {len} does not fit memory"))
    })?;
    let mut buf = vec![0u8; len_usize];
    read_exact_at(reader, offset, &mut buf)
        .map_err(|err| MapstoreError::new(format!("read {what} range at {offset}: {err}")))?;
    Ok(buf)
}

/// A local file range source.
pub struct FileRangeReader {
    file: File,
    len: u64,
}

impl FileRangeReader {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        Ok(Self { file, len })
    }
}

impl RangeReader for FileRangeReader {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if offset >= self.len {
            return Ok(0);
        }
        let max = (self.len - offset).min(buf.len() as u64) as usize;
        self.file.read_at(&mut buf[..max], offset)
    }
}

/// Parse an HTTP `Content-Range: bytes start-end/total` header.
fn parse_content_range(value: &str) -> Option<(u64, u64, Option<u64>)> {
    let value = value.trim();
    let rest = value.strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    let end: u64 = end.trim().parse().ok()?;
    if end < start {
        return None;
    }
    let total = if total.trim() == "*" {
        None
    } else {
        Some(total.trim().parse::<u64>().ok()?)
    };
    if let Some(total) = total {
        if end >= total {
            return None;
        }
    }
    Some((start, end, total))
}

/// HTTP(S) range source built on `ureq` with bounded reads and timeouts.
///
/// Servers that answer a Range request with `200 OK` are handled by streaming
/// from the start and slicing the requested range; the full body is never
/// buffered. Redirects are capped by ureq's agent configuration (no
/// credentials are sent because none are configured).
pub struct HttpRangeReader {
    url: String,
    agent: ureq::Agent,
    len: u64,
}

/// How many bytes a range request may cover in one call.
pub const MAX_HTTP_RANGE: u64 = 64 * 1024 * 1024;

impl HttpRangeReader {
    pub fn open(url: &str) -> Result<Self> {
        let lower = url.to_ascii_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://")) {
            return Err(MapstoreError::new(format!(
                "unsupported URL scheme in {url:?}: expected http:// or https://"
            )));
        }
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(30))
            .timeout_write(Duration::from_secs(30))
            .redirects(5)
            .https_only(lower.starts_with("https://"))
            .try_proxy_from_env(false)
            .build();
        let reader = Self {
            url: url.to_string(),
            agent,
            len: 0,
        };
        let len = reader.probe_len()?;
        Ok(Self { len, ..reader })
    }

    fn get(&self, range: Option<(u64, u64)>) -> Result<ureq::Response> {
        let mut request = self.agent.get(&self.url).set("Accept-Encoding", "identity");
        if let Some((start, end)) = range {
            request = request.set("Range", &format!("bytes={start}-{end}"));
        }
        match request.call() {
            Ok(response) => Ok(response),
            Err(ureq::Error::Status(code, response)) => {
                let status_text = response.status_text().to_string();
                Err(MapstoreError::new(format!(
                    "HTTP {code} {status_text} for {}",
                    self.url
                )))
            }
            Err(ureq::Error::Transport(err)) => Err(MapstoreError::new(format!(
                "HTTP transport error for {}: {err}",
                self.url
            ))),
        }
    }

    fn probe_len(&self) -> Result<u64> {
        let response = self.get(Some((0, 0)))?;
        match response.status() {
            206 => {
                let header = response
                    .header("Content-Range")
                    .ok_or_else(|| MapstoreError::new("206 response missing Content-Range"))?;
                let (start, end, total) = parse_content_range(header).ok_or_else(|| {
                    MapstoreError::new(format!("invalid Content-Range {header:?}"))
                })?;
                if start != 0 || end != 0 {
                    return Err(MapstoreError::new(format!(
                        "unexpected Content-Range {header:?} for bytes=0-0"
                    )));
                }
                total.ok_or_else(|| MapstoreError::new("Content-Range has unknown total length"))
            }
            200 => {
                // Server ignored Range. Prefer Content-Length; otherwise count
                // the streamed body once without buffering it.
                if let Some(len) = response
                    .header("Content-Length")
                    .and_then(|v| v.trim().parse::<u64>().ok())
                {
                    return Ok(len);
                }
                let mut reader = response.into_reader();
                let mut scratch = [0u8; 8192];
                let mut total = 0u64;
                loop {
                    let n = reader.read(&mut scratch).map_err(|err| {
                        MapstoreError::new(format!("HTTP probe body read error: {err}"))
                    })?;
                    if n == 0 {
                        break;
                    }
                    total = total
                        .checked_add(n as u64)
                        .ok_or_else(|| MapstoreError::new("HTTP resource length overflow"))?;
                }
                Ok(total)
            }
            other => Err(MapstoreError::new(format!(
                "unexpected HTTP status {other} while probing {}",
                self.url
            ))),
        }
    }

    fn read_slice_from_200(
        &self,
        response: ureq::Response,
        offset: u64,
        buf: &mut [u8],
    ) -> io::Result<()> {
        if let Some(content_length) = response
            .header("Content-Length")
            .and_then(|v| v.trim().parse::<u64>().ok())
        {
            let needed = offset
                .checked_add(buf.len() as u64)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "range overflow"))?;
            if content_length < needed {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!(
                        "200 response length {content_length} is shorter than range end {needed}"
                    ),
                ));
            }
        }
        let mut reader = response.into_reader();
        let mut remaining = offset;
        let mut scratch = [0u8; 8192];
        while remaining > 0 {
            let take = remaining.min(scratch.len() as u64) as usize;
            reader.read_exact(&mut scratch[..take])?;
            remaining -= take as u64;
        }
        reader.read_exact(buf)
    }
}

impl RangeReader for HttpRangeReader {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || offset >= self.len {
            return Ok(0);
        }
        let want = (self.len - offset).min(buf.len() as u64);
        if want > MAX_HTTP_RANGE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("HTTP range read of {want} bytes exceeds {MAX_HTTP_RANGE}"),
            ));
        }
        let end = offset + want - 1;
        let response = self
            .get(Some((offset, end)))
            .map_err(|err| io::Error::other(err.to_string()))?;
        let expected = want as usize;
        match response.status() {
            206 => {
                let header = response
                    .header("Content-Range")
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "206 missing Content-Range")
                    })?
                    .to_string();
                let (start, got_end, total) = parse_content_range(&header).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("invalid Content-Range {header:?}"),
                    )
                })?;
                if start != offset || got_end != end {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("server returned range {start}-{got_end}, wanted {offset}-{end}"),
                    ));
                }
                if let Some(total) = total {
                    if total != self.len {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("target length changed from {} to {total}", self.len),
                        ));
                    }
                }
                let mut reader = response.into_reader();
                reader.read_exact(&mut buf[..expected])?;
                Ok(expected)
            }
            200 => {
                self.read_slice_from_200(response, offset, &mut buf[..expected])?;
                Ok(expected)
            }
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected HTTP status {other} for range request"),
            )),
        }
    }
}

/// Open a target given as a local path or an `http(s)://` URL.
pub fn open_target(spec: &str) -> Result<Box<dyn RangeReader>> {
    let lower = spec.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        Ok(Box::new(HttpRangeReader::open(spec)?))
    } else {
        let path = spec.strip_prefix("file://").unwrap_or(spec);
        let reader = FileRangeReader::open(path)
            .map_err(|err| MapstoreError::new(format!("open target {path}: {err}")))?;
        Ok(Box::new(reader))
    }
}

/// A wrapper that accumulates bytes read from an inner source.
pub struct CountingReader<R: RangeReader> {
    inner: R,
    bytes_read: std::sync::atomic::AtomicU64,
}

impl<R: RangeReader> CountingReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            bytes_read: std::sync::atomic::AtomicU64::new(0),
        }
    }

    pub fn bytes_read(&self) -> u64 {
        self.bytes_read.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl<R: RangeReader> RangeReader for CountingReader<R> {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read_at(offset, buf)?;
        self.bytes_read
            .fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::thread;

    const BODY: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";

    fn spawn_server(ignore_range: bool, log: Arc<std::sync::Mutex<Vec<String>>>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let log = log.clone();
                thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]).to_string();
                    let range = request
                        .lines()
                        .find_map(|line| line.strip_prefix("Range: ").map(str::to_string));
                    log.lock().unwrap().push(format!("{range:?}"));
                    let (start, end, status) = if ignore_range || range.is_none() {
                        (0u64, (BODY.len() - 1) as u64, 200u16)
                    } else {
                        let spec = range.as_deref().unwrap();
                        let spec = spec.strip_prefix("bytes=").unwrap();
                        let (s, e) = spec.split_once('-').unwrap();
                        let s: u64 = s.parse().unwrap();
                        let e: u64 = e.parse().unwrap();
                        (s, e, 206u16)
                    };
                    let slice = &BODY[start as usize..=end.min((BODY.len() - 1) as u64) as usize];
                    let header = if status == 206 {
                        format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            BODY.len(),
                            slice.len()
                        )
                    } else {
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            BODY.len()
                        )
                    };
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(slice);
                    let _ = stream.flush();
                });
            }
        });
        let addr = addr.to_string();
        format!("http://{addr}/target")
    }

    #[test]
    fn file_reader_reads_ranges_and_rejects_short_allocations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("target");
        std::fs::write(&path, BODY).unwrap();
        let reader = FileRangeReader::open(&path).unwrap();
        assert_eq!(reader.len(), BODY.len() as u64);
        let mut buf = [0u8; 5];
        read_exact_at(&reader, 30, &mut buf).unwrap();
        assert_eq!(&buf, b"uvwxy");
        assert_eq!(read_range(&reader, 30, 5, 8, "test").unwrap(), b"uvwxy");
        assert!(read_range(&reader, 30, 5, 4, "test").is_err());
        assert!(read_range(&reader, 30, 100, 200, "test").is_err());
    }

    #[test]
    fn http_reader_uses_range_and_slices_200_fallback() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let url = spawn_server(false, log.clone());
        let reader = HttpRangeReader::open(&url).unwrap();
        assert_eq!(reader.len(), BODY.len() as u64);
        let mut buf = [0u8; 6];
        read_exact_at(&reader, 10, &mut buf).unwrap();
        assert_eq!(&buf, b"abcdef");
        let requests = log.lock().unwrap().clone();
        assert!(requests.iter().any(|r| r.contains("bytes=10-15")));

        let log2 = Arc::new(std::sync::Mutex::new(Vec::new()));
        let url2 = spawn_server(true, log2.clone());
        let reader2 = HttpRangeReader::open(&url2).unwrap();
        assert_eq!(reader2.len(), BODY.len() as u64);
        let mut buf2 = [0u8; 6];
        read_exact_at(&reader2, 10, &mut buf2).unwrap();
        assert_eq!(&buf2, b"abcdef");
    }
}
