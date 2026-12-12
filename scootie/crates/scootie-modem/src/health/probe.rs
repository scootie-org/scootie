//! Remote reachability probing.
//!
//! Answers whether any target responds. Resolver-first: a UDP A query to each
//! network-assigned resolver, then a TCP dial to each configured `host:port`.
//! Both UDP queries and TCP fallback dials are bound to the modem interface.
//!
//! Hardware seams: [`Net`] is the socket factory. The real implementation
//! ([`RealNet`]) is the image seam; unit tests script a fake `Net`, and the
//! real one is exercised against loopback only.

use std::io;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::device::{NetProbe, ProbeOutcome};

pub mod dns;

/// DNS query wait (`DNSTimeout`).
pub const DNS_TIMEOUT: Duration = Duration::from_secs(2);
/// TCP dial wait (`DialTimeout`).
pub const DIAL_TIMEOUT: Duration = Duration::from_secs(2);

/// Fallback targets, used only when no network-assigned resolver answers
/// (`DefaultConnectivityTargets`).
pub const DEFAULT_TARGETS: [&str; 4] = [
    "8.8.8.8:53",
    "1.1.1.1:53",
    "9.9.9.9:53",
    "208.67.222.222:53",
];

/// A connected, timed-out datagram socket.
pub trait Datagram {
    fn send(&mut self, payload: &[u8]) -> io::Result<()>;
    fn recv(&mut self, buf: &mut [u8]) -> io::Result<usize>;
}

/// The socket seam: UDP for DNS, TCP for the fallback dials.
pub trait Net {
    fn udp(&mut self, addr: &str, iface: &str, timeout: Duration) -> io::Result<Box<dyn Datagram>>;
    fn tcp(&mut self, addr: &str, iface: &str, timeout: Duration) -> io::Result<()>;
}

/// The on-target socket factory.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealNet;

impl Net for RealNet {
    fn udp(&mut self, addr: &str, iface: &str, timeout: Duration) -> io::Result<Box<dyn Datagram>> {
        let sock = UdpSocket::bind("0.0.0.0:0")?;
        #[cfg(target_os = "linux")]
        if !iface.is_empty() {
            use std::os::fd::AsRawFd;
            bind_to_device(sock.as_raw_fd(), iface)?;
        }
        #[cfg(not(target_os = "linux"))]
        let _ = iface;
        sock.connect(addr)?;
        sock.set_read_timeout(Some(timeout))?;
        sock.set_write_timeout(Some(timeout))?;
        Ok(Box::new(sock))
    }

    fn tcp(&mut self, addr: &str, iface: &str, timeout: Duration) -> io::Result<()> {
        let target = addr
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no socket address"))?;
        #[cfg(target_os = "linux")]
        {
            tcp_connect_bound(target, iface, timeout)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = iface;
            std::net::TcpStream::connect_timeout(&target, timeout).map(|_| ())
        }
    }
}

/// Non-blocking TCP connect bound to `iface` via `SO_BINDTODEVICE` before
/// `connect(2)`, waiting for `POLLOUT` + `SO_ERROR` up to `timeout`.
#[cfg(target_os = "linux")]
fn tcp_connect_bound(target: SocketAddr, iface: &str, timeout: Duration) -> io::Result<()> {
    use std::mem::{size_of, zeroed};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let family = match target {
        SocketAddr::V4(_) => libc::AF_INET,
        SocketAddr::V6(_) => libc::AF_INET6,
    };
    // SAFETY: valid socket(2) call; returned fd is immediately wrapped in `OwnedFd`.
    let raw = unsafe {
        libc::socket(
            family,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a freshly created valid descriptor owned exclusively here.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };

    if !iface.is_empty() {
        bind_to_device(fd.as_raw_fd(), iface)?;
    }

    let rc = match target {
        SocketAddr::V4(v4) => {
            // SAFETY: `sockaddr_in` is a plain C struct; zero-init clears padding.
            let mut sa: libc::sockaddr_in = unsafe { zeroed() };
            sa.sin_family = libc::AF_INET as libc::sa_family_t;
            sa.sin_port = v4.port().to_be();
            sa.sin_addr = libc::in_addr {
                s_addr: u32::from_ne_bytes(v4.ip().octets()),
            };
            // SAFETY: `sa` outlives the connect(2) call with matching length.
            unsafe {
                libc::connect(
                    fd.as_raw_fd(),
                    (&sa as *const libc::sockaddr_in).cast::<libc::sockaddr>(),
                    size_of::<libc::sockaddr_in>() as libc::socklen_t,
                )
            }
        }
        SocketAddr::V6(v6) => {
            // SAFETY: `sockaddr_in6` is a plain C struct; zero-init clears padding.
            let mut sa: libc::sockaddr_in6 = unsafe { zeroed() };
            sa.sin6_family = libc::AF_INET6 as libc::sa_family_t;
            sa.sin6_port = v6.port().to_be();
            sa.sin6_flowinfo = v6.flowinfo();
            sa.sin6_addr = libc::in6_addr {
                s6_addr: v6.ip().octets(),
            };
            sa.sin6_scope_id = v6.scope_id();
            // SAFETY: `sa` outlives the connect(2) call with matching length.
            unsafe {
                libc::connect(
                    fd.as_raw_fd(),
                    (&sa as *const libc::sockaddr_in6).cast::<libc::sockaddr>(),
                    size_of::<libc::sockaddr_in6>() as libc::socklen_t,
                )
            }
        }
    };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() != Some(libc::EINPROGRESS) {
        return Err(err);
    }

    let deadline = Instant::now() + timeout;
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "tcp connect timed out",
            ));
        }
        let mut pfd = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        let ms = rem.as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
        // SAFETY: `pfd` is a valid single-element pollfd.
        let prc = unsafe { libc::poll(&mut pfd, 1, ms) };
        if prc < 0 {
            let perr = io::Error::last_os_error();
            if perr.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(perr);
        }
        if prc == 0 {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "tcp connect timed out",
            ));
        }
        let mut so_err: libc::c_int = 0;
        let mut len = size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: `so_err` and `len` are valid out-parameters for SO_ERROR.
        let grc = unsafe {
            libc::getsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                (&mut so_err as *mut libc::c_int).cast::<libc::c_void>(),
                &mut len,
            )
        };
        if grc != 0 {
            return Err(io::Error::last_os_error());
        }
        if so_err != 0 {
            return Err(io::Error::from_raw_os_error(so_err));
        }
        return Ok(());
    }
}

/// The one libc wrapper: pins a live socket to `iface` so probe traffic cannot
/// leave through another uplink (`bindToDevice`).
#[cfg(target_os = "linux")]
fn bind_to_device(fd: std::os::fd::RawFd, iface: &str) -> io::Result<()> {
    let name = std::ffi::CString::new(iface)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid interface name"))?;
    // SAFETY: `fd` is a live socket owned by the caller; `name` is a valid
    // NUL-terminated string and the length includes that terminator.
    let rc = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_BINDTODEVICE,
            name.as_ptr() as *const libc::c_void,
            name.as_bytes_with_nul().len() as libc::socklen_t,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl Datagram for UdpSocket {
    fn send(&mut self, payload: &[u8]) -> io::Result<()> {
        UdpSocket::send(self, payload).map(|_| ())
    }

    fn recv(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        UdpSocket::recv(self, buf)
    }
}

/// Answers a reachability check against resolvers and TCP fallback targets.
pub struct Prober {
    net: Box<dyn Net>,
    iface: String,
    targets: Vec<String>,
    cancel: Option<Arc<AtomicBool>>,
}

impl Prober {
    pub fn new(targets: Vec<String>, iface: impl Into<String>) -> Prober {
        Prober::with_net(Box::new(RealNet), targets, iface)
    }

    /// Attach a cancellation flag checked before each resolver/TCP attempt.
    pub fn set_cancel(&mut self, cancel: Option<Arc<AtomicBool>>) {
        self.cancel = cancel;
    }

    fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
    }

    fn with_net(net: Box<dyn Net>, targets: Vec<String>, iface: impl Into<String>) -> Prober {
        let targets = if targets.is_empty() {
            DEFAULT_TARGETS.iter().map(|t| t.to_string()).collect()
        } else {
            targets
        };
        Prober {
            net,
            iface: iface.into(),
            targets,
            cancel: None,
        }
    }

    /// One A query: any well-formed response with a matching id and the QR bit
    /// counts, whatever the rcode (`dnsQuery`).
    fn dns_query(&mut self, addr: &str) -> io::Result<()> {
        let query = dns::build_query(dns::new_id(), dns::PROBE_NAME, dns::TYPE_A)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let id = u16::from_be_bytes([query[0], query[1]]);
        let mut sock = self.net.udp(addr, &self.iface, DNS_TIMEOUT)?;
        sock.send(&query)?;
        let mut buf = [0u8; 512];
        loop {
            let n = sock.recv(&mut buf)?;
            if n < 12 {
                continue;
            }
            if u16::from_be_bytes([buf[0], buf[1]]) != id {
                continue; // stale or spoofed, keep waiting until the deadline
            }
            if buf[2] & 0x80 == 0 {
                continue; // not a response
            }
            return Ok(()); // any rcode counts
        }
    }
}

impl NetProbe for Prober {
    fn probe(&mut self, resolvers: &[String]) -> ProbeOutcome {
        let mut tried = Vec::new();
        for resolver in resolvers {
            if self.is_cancelled() {
                return ProbeOutcome::unreachable("probe cancelled");
            }
            let addr = dns::with_default_port(resolver);
            match self.dns_query(&addr) {
                Ok(()) => {
                    return ProbeOutcome {
                        reachable: true,
                        detail: format!("dns {addr} answered"),
                    }
                }
                Err(err) => tried.push(format!("dns {addr}: {err}")),
            }
        }
        for target in self.targets.clone() {
            if self.is_cancelled() {
                return ProbeOutcome::unreachable("probe cancelled");
            }
            match self.net.tcp(&target, &self.iface, DIAL_TIMEOUT) {
                Ok(()) => {
                    return ProbeOutcome {
                        reachable: true,
                        detail: format!("tcp {target} open"),
                    }
                }
                Err(err) => tried.push(format!("tcp {target}: {err}")),
            }
        }
        ProbeOutcome::unreachable(format!("no target answered: {}", tried.join("; ")))
    }
}

#[cfg(test)]
#[path = "../../tests/unit/health/probe.rs"]
mod tests;
