//! The USOCK frame layer (`nrf/UART.md`).
//!
//! Wire format: `sync(2) | id(1) | len(2 LE) | headerCRC(2 LE) | payload | payloadCRC(2 LE)`.
//! Both checksums are CRC-16/ARC over the bytes they cover (the header CRC over
//! sync+id+len, the payload CRC over the payload). The decoder is the same
//! byte-wise hound: hunt the sync sequence, validate the header CRC, collect the
//! payload, validate the payload CRC, and drop anything that fails without
//! stalling.

use std::io;
use std::os::fd::RawFd;
use std::time::{Duration, Instant};

use crate::consts::{MAX_PAYLOAD, SYNC1, SYNC2};

/// CRC-16/ARC: polynomial 0x8005 reflected, init 0, refin/refout.
pub fn crc16_arc(data: &[u8]) -> u16 {
    let mut crc: u16 = 0;
    for &b in data {
        crc ^= b as u16;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xA001;
            } else {
                crc >>= 1;
            }
        }
    }
    crc
}

/// A validated frame delivered to the dispatcher.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub id: u8,
    pub payload: Vec<u8>,
}

/// Cumulative link-quality counters, since the port was opened.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub sync_discards: u64,
    pub header_crc_fails: u64,
    pub payload_crc_fails: u64,
}

/// A payload the wire cannot carry: the nRF accepts at most [`MAX_PAYLOAD`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PayloadTooLarge(pub usize);

impl std::fmt::Display for PayloadTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "payload size {} exceeds the maximum of {MAX_PAYLOAD} bytes",
            self.0
        )
    }
}

impl std::error::Error for PayloadTooLarge {}

/// Encode one USOCK frame, rejecting payloads exceeding [`MAX_PAYLOAD_LEN`].
/// [`MAX_PAYLOAD`].
pub fn encode_frame(id: u8, payload: &[u8]) -> Result<Vec<u8>, PayloadTooLarge> {
    try_encode_frame(id, payload)
}

/// Encode one frame, rejecting a payload the nRF cannot accept.
pub fn try_encode_frame(id: u8, payload: &[u8]) -> Result<Vec<u8>, PayloadTooLarge> {
    if payload.len() > MAX_PAYLOAD {
        return Err(PayloadTooLarge(payload.len()));
    }
    let mut header = Vec::with_capacity(5);
    header.extend_from_slice(&[SYNC1, SYNC2, id]);
    header.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    let header_crc = crc16_arc(&header);
    let payload_crc = crc16_arc(payload);

    let mut out = Vec::with_capacity(7 + payload.len() + 2);
    out.extend_from_slice(&header);
    out.extend_from_slice(&header_crc.to_le_bytes());
    out.extend_from_slice(payload);
    out.extend_from_slice(&payload_crc.to_le_bytes());
    Ok(out)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Sync1,
    Sync2,
    Id,
    Len1,
    Len2,
    HeaderCrc1,
    HeaderCrc2,
    Payload,
    PayloadCrc1,
    PayloadCrc2,
}

/// The byte-wise frame state machine. Fed 4 KiB chunks off a 1 Mbaud link, it
/// emits every complete, CRC-valid frame in order and counts the rest.
pub struct Decoder {
    state: State,
    id: u8,
    payload_len: u16,
    header: Vec<u8>,
    header_crc: u16,
    payload: Vec<u8>,
    payload_crc: u16,
    stats: Stats,
}

impl Default for Decoder {
    fn default() -> Self {
        Decoder::new()
    }
}

impl Decoder {
    pub fn new() -> Decoder {
        Decoder {
            state: State::Sync1,
            id: 0,
            payload_len: 0,
            header: Vec::with_capacity(5),
            header_crc: 0,
            payload: Vec::with_capacity(MAX_PAYLOAD),
            payload_crc: 0,
            stats: Stats::default(),
        }
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// Feed a chunk; append every frame it completes to `out`.
    pub fn push(&mut self, bytes: &[u8], out: &mut Vec<Frame>) {
        for &b in bytes {
            self.byte(b, out);
        }
    }

    fn byte(&mut self, b: u8, out: &mut Vec<Frame>) {
        match self.state {
            State::Sync1 => {
                if b == SYNC1 {
                    self.header.clear();
                    self.header.push(b);
                    self.state = State::Sync2;
                } else {
                    self.stats.sync_discards += 1;
                }
            }
            State::Sync2 => {
                if b == SYNC2 {
                    self.header.push(b);
                    self.state = State::Id;
                } else {
                    self.stats.sync_discards += 1;
                    self.state = State::Sync1;
                    // A leading SYNC1 may start the next frame right here.
                    if b == SYNC1 {
                        self.header.clear();
                        self.header.push(b);
                        self.state = State::Sync2;
                    }
                }
            }
            State::Id => {
                self.id = b;
                self.header.push(b);
                self.state = State::Len1;
            }
            State::Len1 => {
                self.payload_len = b as u16;
                self.header.push(b);
                self.state = State::Len2;
            }
            State::Len2 => {
                self.payload_len |= (b as u16) << 8;
                self.header.push(b);
                self.state = State::HeaderCrc1;
            }
            State::HeaderCrc1 => {
                self.header_crc = b as u16;
                self.state = State::HeaderCrc2;
            }
            State::HeaderCrc2 => {
                self.header_crc |= (b as u16) << 8;
                if crc16_arc(&self.header) != self.header_crc {
                    self.stats.header_crc_fails += 1;
                    self.state = State::Sync1;
                    return;
                }
                if self.payload_len as usize > MAX_PAYLOAD {
                    self.stats.header_crc_fails += 1;
                    self.state = State::Sync1;
                    return;
                }
                self.payload.clear();
                if self.payload_len == 0 {
                    self.state = State::PayloadCrc1;
                } else {
                    self.state = State::Payload;
                }
            }
            State::Payload => {
                self.payload.push(b);
                if self.payload.len() == self.payload_len as usize {
                    self.state = State::PayloadCrc1;
                }
            }
            State::PayloadCrc1 => {
                self.payload_crc = b as u16;
                self.state = State::PayloadCrc2;
            }
            State::PayloadCrc2 => {
                self.payload_crc |= (b as u16) << 8;
                if crc16_arc(&self.payload) != self.payload_crc {
                    self.stats.payload_crc_fails += 1;
                } else {
                    out.push(Frame {
                        id: self.id,
                        payload: self.payload.clone(),
                    });
                }
                self.state = State::Sync1;
            }
        }
    }
}

// ------------------------------------------------------------------ raw UART I/O

/// True when `revents` reports a dead port rather than pending traffic.
pub fn poll_link_failure(revents: libc::c_short) -> bool {
    revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
}

/// One non-blocking read from an open UART fd. `None` means idle.
///
/// A hangup (`POLLHUP`) or a zero-byte read is a link failure: the peer is
/// gone, not quiet, and swallowing it would leave the service talking to a
/// dead port.
pub fn read_nonblocking(fd: RawFd) -> io::Result<Option<Vec<u8>>> {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let r = loop {
        pfd.revents = 0;
        let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
        if rc < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        break rc;
    };
    if r == 0 {
        return Ok(None);
    }
    if poll_link_failure(pfd.revents) && pfd.revents & libc::POLLIN == 0 {
        return Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "USOCK port hung up",
        ));
    }
    let mut buf = [0u8; 4096];
    let n = loop {
        let rc = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if rc < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if e.kind() == io::ErrorKind::WouldBlock {
                return Ok(None);
            }
            return Err(e);
        }
        break rc;
    };
    if n > 0 {
        return Ok(Some(buf[..n as usize].to_vec()));
    }
    if poll_link_failure(pfd.revents) {
        return Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "USOCK port hung up",
        ));
    }
    Err(io::Error::new(
        io::ErrorKind::BrokenPipe,
        "USOCK port closed",
    ))
}

/// Deadline for one complete frame's write.
pub const WRITE_DEADLINE_MS: u64 = 1_000;

/// A non-blocking byte sink: the UART fd on target, a scripted writer in tests.
pub trait RawWriter {
    /// Write some bytes; `WouldBlock` when the hardware buffer is full.
    fn write_some(&mut self, bytes: &[u8]) -> io::Result<usize>;
    /// Wait up to `timeout_ms` for writability. `false` = timed out.
    fn wait_writable(&mut self, timeout_ms: i32) -> io::Result<bool>;
}

/// Write every byte or fail: a short write or a POLLOUT timeout retries the
/// unwritten remainder under one bounded deadline, so a frame is never
/// truncated onto the wire.
pub fn write_all_bounded<W: RawWriter + ?Sized>(w: &mut W, bytes: &[u8]) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_millis(WRITE_DEADLINE_MS);
    let mut off = 0;
    while off < bytes.len() {
        match w.write_some(&bytes[off..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "USOCK write made no progress",
                ))
            }
            Ok(n) => off += n.min(bytes.len() - off),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "USOCK write timed out",
                    ));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "USOCK write timed out",
                    ));
                }
                let wait_ms = left.as_millis().clamp(1, i32::MAX as u128) as i32;
                match w.wait_writable(wait_ms) {
                    Ok(true) => break,
                    Ok(false) => continue,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            },
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EintrWriter {
        remaining_write_eintrs: usize,
        remaining_would_block: usize,
        remaining_wait_eintrs: usize,
        written: Vec<u8>,
    }

    impl RawWriter for EintrWriter {
        fn write_some(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.remaining_write_eintrs > 0 {
                self.remaining_write_eintrs -= 1;
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            if self.remaining_would_block > 0 {
                self.remaining_would_block -= 1;
                return Err(io::Error::from(io::ErrorKind::WouldBlock));
            }
            let n = bytes.len().min(2);
            self.written.extend_from_slice(&bytes[..n]);
            Ok(n)
        }

        fn wait_writable(&mut self, timeout_ms: i32) -> io::Result<bool> {
            assert!(timeout_ms > 0);
            if self.remaining_wait_eintrs > 0 {
                self.remaining_wait_eintrs -= 1;
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            Ok(true)
        }
    }

    #[test]
    fn write_all_bounded_retries_eintr_on_write_and_wait() {
        let mut w = EintrWriter {
            remaining_write_eintrs: 2,
            remaining_would_block: 1,
            remaining_wait_eintrs: 2,
            written: Vec::new(),
        };
        write_all_bounded(&mut w, b"hello").unwrap();
        assert_eq!(w.written, b"hello");
    }
}
