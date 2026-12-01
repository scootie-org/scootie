//! Bounded Unix socket connect and readiness, without another runtime/thread.
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::{ffi::OsStrExt, net::UnixStream};
use std::path::Path;
use std::time::{Duration, Instant};

pub(crate) fn connect(path: &Path, timeout: Duration) -> io::Result<UnixStream> {
    let bytes = path.as_os_str().as_bytes();
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= address.sun_path.len() || bytes.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid broker socket path"));
    }
    address.sun_family = libc::AF_UNIX as _;
    for (out, b) in address.sun_path.iter_mut().zip(bytes) { *out = *b as _; }
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 { return Err(io::Error::last_os_error()); }
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    let rc = unsafe { libc::connect(fd, &address as *const _ as *const libc::sockaddr, std::mem::size_of_val(&address) as _) };
    if rc < 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EINPROGRESS) { return Err(e); }
        wait(&stream, libc::POLLOUT, timeout)?;
        if let Some(e) = stream.take_error()? { return Err(e); }
    }
    stream.set_nonblocking(false)?;
    Ok(stream)
}

pub(crate) fn wait_readable(stream: &UnixStream, timeout: Duration) -> Result<(), String> {
    wait(stream, libc::POLLIN, timeout).map_err(|e|e.to_string())
}

fn wait(stream: &UnixStream, events: i16, timeout: Duration) -> io::Result<()> {
    let deadline=Instant::now()+timeout;
    loop {
        let left=deadline.saturating_duration_since(Instant::now());
        if left.is_zero() { return Err(io::Error::new(io::ErrorKind::TimedOut,"broker idle")); }
        let mut fd=libc::pollfd {fd:stream.as_raw_fd(), events, revents:0};
        let rc=unsafe {libc::poll(&mut fd,1,left.as_millis().clamp(1,i32::MAX as u128) as i32)};
        if rc>0 { return Ok(()); } // EOF/HUP is decoded by the next read.
        if rc<0 && io::Error::last_os_error().kind()!=io::ErrorKind::Interrupted { return Err(io::Error::last_os_error()); }
    }
}

/// Total length of a standard Cap'n Proto stream frame once its segment table
/// is present. Retaining bytes until this length is available lets a hardware
/// scheduling slice end without losing a partially read frame.
pub(crate) fn frame_size(bytes: &[u8]) -> Result<Option<usize>, String> {
    if bytes.len() < 8 { return Ok(None); }
    let count = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as u64 + 1;
    if count >= 512 { return Err("invalid broker segment count".into()); }
    let table = ((count as usize + 2) & !1) * 4;
    if bytes.len() < table { return Ok(None); }
    let mut size = table;
    for entry in bytes[4..4 + count as usize * 4].as_chunks::<4>().0 {
        let words = u32::from_le_bytes(*entry) as u64;
        let next = size as u64 + words * 8;
        // Broker's outbound queue has the same 8MiB ceiling.
        if next > 8 * 1024 * 1024 { return Err("broker frame exceeds 8MiB".into()); }
        size = next as usize;
    }
    Ok(Some(size))
}

#[cfg(test)]
#[path = "../tests/unit/connection_frame_tests.rs"]
mod frame_tests;
