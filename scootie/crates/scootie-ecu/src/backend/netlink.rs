//! rtnetlink reader for a CAN link (`canlink_netlink.go`).
//!
//! One `RTM_GETLINK` round-trip per sample feeds [`read_link`]; the reply is
//! decoded from the nested attributes into [`LinkSample`]. Hand-built replies
//! are decoded by the tests below, so the parser is exercised without a netlink
//! socket.

use std::ffi::CString;
use std::io;
use std::mem::size_of;

use crate::can::{BerrCounter, DeviceStats, LinkCounters, LinkSample, LinkState};

/// `struct nlmsghdr` (16) and `struct ifinfomsg` (16) lengths.
const NLMSGHDR_LEN: usize = 16;
const IFINFOMSG_LEN: usize = 16;

const RTM_NEWLINK: u16 = 16;
const RTM_GETLINK: u16 = 18;
const NLMSG_ERROR: u16 = 2;
const NLM_F_REQUEST: u16 = 1;

const IFLA_LINKINFO: u16 = 18;
const IFLA_STATS64: u16 = 23;
const IFLA_INFO_KIND: u16 = 1;
const IFLA_INFO_DATA: u16 = 2;
const IFLA_INFO_XSTATS: u16 = 3;
const IFLA_CAN_STATE: u16 = 4;
const IFLA_CAN_BERR_COUNTER: u16 = 8;

/// `NLA_F_NESTED | NLA_F_NET_BYTEORDER` stripped from the attribute type.
const TYPE_MASK: u16 = 0x3fff;

/// If a reply never arrives, fail instead of parking the caller forever
/// (`canLinkRecvTimeout`).
const RECV_TIMEOUT_SECS: i64 = 2;
/// One RTM_NEWLINK for a device without qdiscs is ~2 KB (`canLinkBufLen`).
const RECV_BUF_LEN: usize = 8192;

/// Read the CAN link state and counters for `ifname` with one `RTM_GETLINK`
/// round-trip (`canlink_netlink.go`).
pub fn read_link(ifname: &str) -> io::Result<LinkSample> {
    let name = CString::new(ifname)
        .map_err(|_| invalid(format!("interface name {ifname:?} contains a NUL")))?;
    // SAFETY: `name` is a valid NUL-terminated string for the call's duration.
    let ifindex = unsafe { libc::if_nametoindex(name.as_ptr()) };
    if ifindex == 0 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: plain socket(2); the returned fd is owned by `Fd`.
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            libc::NETLINK_ROUTE,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let _fd = Fd(fd);

    // `time_t` is i32 on the 32-bit target and i64 on the host.
    let timeout = libc::timeval {
        tv_sec: RECV_TIMEOUT_SECS as libc::time_t,
        tv_usec: 0,
    };
    // SAFETY: `timeout` outlives the call; SO_RCVTIMEO copies it into the socket.
    let rc = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            &timeout as *const libc::timeval as *const libc::c_void,
            size_of::<libc::timeval>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }

    // nlmsghdr { len, type, flags, seq, pid } then ifinfomsg with the index set.
    let seq = 1u32;
    let mut req = [0u8; NLMSGHDR_LEN + IFINFOMSG_LEN];
    let req_len = req.len() as u32;
    req[0..4].copy_from_slice(&req_len.to_ne_bytes());
    req[4..6].copy_from_slice(&RTM_GETLINK.to_ne_bytes());
    req[6..8].copy_from_slice(&NLM_F_REQUEST.to_ne_bytes());
    req[8..12].copy_from_slice(&seq.to_ne_bytes());
    // ifinfomsg: family AF_UNSPEC (0), then the device index at offset 4.
    req[NLMSGHDR_LEN + 4..NLMSGHDR_LEN + 8].copy_from_slice(&ifindex.to_ne_bytes());

    // SAFETY: `sockaddr_nl` is a plain C struct; zero is a valid all-pad value.
    let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    addr.nl_family = libc::AF_NETLINK as u16;
    // SAFETY: `req` and `addr` are valid for the call; kernel copies the buffer.
    let sent = unsafe {
        libc::sendto(
            fd,
            req.as_ptr() as *const libc::c_void,
            req.len(),
            0,
            &addr as *const libc::sockaddr_nl as *const libc::sockaddr,
            size_of::<libc::sockaddr_nl>() as libc::socklen_t,
        )
    };
    if sent < 0 {
        return Err(io::Error::last_os_error());
    }

    let mut buf = [0u8; RECV_BUF_LEN];
    // SAFETY: `buf` is writable for its full length; no source address wanted.
    let n = unsafe {
        libc::recvfrom(
            fd,
            buf.as_mut_ptr() as *mut libc::c_void,
            buf.len(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    parse_reply(&buf[..n as usize], seq, ifname)
}

/// Owned netlink fd: closed however `read_link` returns.
struct Fd(libc::c_int);

impl Drop for Fd {
    fn drop(&mut self) {
        // SAFETY: the fd was returned by socket(2) and is closed exactly once.
        unsafe {
            libc::close(self.0);
        }
    }
}

fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Decode one netlink reply: header validation, then `NLMSG_ERROR` or
/// `RTM_NEWLINK` (`parseCANLinkReply`).
fn parse_reply(buf: &[u8], seq: u32, ifname: &str) -> io::Result<LinkSample> {
    if buf.len() < NLMSGHDR_LEN {
        return Err(invalid(format!("netlink reply too short ({} bytes)", buf.len())));
    }
    let msg_len = u32::from_ne_bytes(buf[0..4].try_into().expect("4 bytes")) as usize;
    if msg_len < NLMSGHDR_LEN || msg_len > buf.len() {
        return Err(invalid(format!(
            "netlink reply has bad length {msg_len} (buffer {})",
            buf.len()
        )));
    }
    let msg_type = u16::from_ne_bytes(buf[4..6].try_into().expect("2 bytes"));
    let got_seq = u32::from_ne_bytes(buf[8..12].try_into().expect("4 bytes"));
    if got_seq != seq {
        return Err(invalid(format!("netlink reply seq {got_seq}, want {seq}")));
    }
    let payload = &buf[NLMSGHDR_LEN..msg_len];
    match msg_type {
        NLMSG_ERROR => {
            if payload.len() < 4 {
                return Err(invalid("short NLMSG_ERROR reply".to_string()));
            }
            let errno = i32::from_ne_bytes(payload[0..4].try_into().expect("4 bytes"));
            if errno != 0 {
                return Err(io::Error::from_raw_os_error(-errno));
            }
            Err(invalid(format!("RTM_GETLINK {ifname}: empty reply")))
        }
        RTM_NEWLINK => parse_newlink(payload, ifname),
        other => Err(invalid(format!("unexpected netlink message type {other}"))),
    }
}

/// Decode `ifinfomsg` plus the nested attributes a CAN link carries.
fn parse_newlink(payload: &[u8], ifname: &str) -> io::Result<LinkSample> {
    if payload.len() < IFINFOMSG_LEN {
        return Err(invalid(format!("short ifinfomsg ({} bytes)", payload.len())));
    }
    let mut kind: Option<String> = None;
    let mut state: Option<u32> = None;
    let mut stats: Option<DeviceStats> = None;
    let mut berr: Option<BerrCounter> = None;
    let mut counters = LinkCounters::default();

    walk_attrs(&payload[IFINFOMSG_LEN..], |atype, value| match atype {
        IFLA_LINKINFO => walk_attrs(value, |atype, value| {
            match atype {
                IFLA_INFO_KIND => {
                    let end = value.iter().position(|b| *b == 0).unwrap_or(value.len());
                    kind = Some(String::from_utf8_lossy(&value[..end]).into_owned());
                }
                IFLA_INFO_DATA => walk_attrs(value, |atype, value| match atype {
                    IFLA_CAN_STATE => state = fixed_uint(value),
                    IFLA_CAN_BERR_COUNTER if value.len() >= 4 => {
                        berr = Some(BerrCounter {
                            tx: u16::from_ne_bytes(value[0..2].try_into().expect("2 bytes")),
                            rx: u16::from_ne_bytes(value[2..4].try_into().expect("2 bytes")),
                        });
                    }
                    _ => {}
                }),
                // struct can_device_stats: six u32 in uapi order.
                IFLA_INFO_XSTATS if value.len() >= 24 => {
                    let word = |at: usize| {
                        u32::from_ne_bytes(value[at..at + 4].try_into().expect("4 bytes"))
                    };
                    stats = Some(DeviceStats {
                        bus_error: word(0),
                        error_warning: word(4),
                        error_passive: word(8),
                        bus_off: word(12),
                        arbitration_lost: word(16),
                        restarts: word(20),
                    });
                }
                _ => {}
            }
        }),
        // struct rtnl_link_stats64: rx_errors=4, tx_errors=5, rx_dropped=7,
        // tx_dropped=8.
        IFLA_STATS64 if value.len() >= 9 * 8 => {
            let word = |at: usize| {
                u64::from_ne_bytes(value[at * 8..at * 8 + 8].try_into().expect("8 bytes"))
            };
            counters.rx_errors = word(4);
            counters.tx_errors = word(5);
            counters.rx_dropped = word(7);
            counters.tx_dropped = word(8);
        }
        _ => {}
    });

    match kind.as_deref() {
        Some("can") => {}
        Some(other) => {
            return Err(invalid(format!("{ifname} is a {other:?} link, not CAN")));
        }
        None => return Err(invalid(format!("no link kind attribute on {ifname}"))),
    }
    let state = state.ok_or_else(|| invalid(format!("no CAN state attribute on {ifname}")))?;
    counters.stats = stats;
    counters.berr = berr;
    Ok(LinkSample { state: state_name(state), counters: Some(counters) })
}

/// Iterate rtattr records (also the layout of nested attributes), stripping
/// `NLA_F_NESTED`/`NLA_F_NET_BYTEORDER`; a malformed tail ends the walk.
fn walk_attrs(mut b: &[u8], mut f: impl FnMut(u16, &[u8])) {
    while b.len() >= 4 {
        let len = u16::from_ne_bytes(b[0..2].try_into().expect("2 bytes")) as usize;
        if len < 4 || len > b.len() {
            return;
        }
        let atype = u16::from_ne_bytes(b[2..4].try_into().expect("2 bytes")) & TYPE_MASK;
        f(atype, &b[4..len]);
        let advance = (len + 3) & !3;
        if advance > b.len() {
            return;
        }
        b = &b[advance..];
    }
}

/// `IFLA_CAN_STATE` is a u8 today; a u32 payload must not be truncated if that
/// changes (`fixedUint`).
fn fixed_uint(value: &[u8]) -> Option<u32> {
    match value.len() {
        1 => Some(value[0] as u32),
        4 => Some(u32::from_ne_bytes(value.try_into().expect("4 bytes"))),
        _ => None,
    }
}

/// `enum can_state`, spelled as iproute2 prints it (`canStateName`).
fn state_name(value: u32) -> LinkState {
    match value {
        0 => LinkState::ErrorActive,
        1 => LinkState::ErrorWarning,
        2 => LinkState::ErrorPassive,
        3 => LinkState::BusOff,
        4 => LinkState::Stopped,
        5 => LinkState::Sleeping,
        other => LinkState::Other(other),
    }
}

#[cfg(test)]
#[path = "../../tests/unit/backend/netlink.rs"]
mod tests;
