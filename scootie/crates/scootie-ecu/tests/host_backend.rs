//! Host verification of the real SocketCAN backend against a `vcan` link.
//!
//! vcan is a kernel CAN interface with no controller: it proves the `AF_CAN`
//! socket ABI, the raw-frame conversion and the transmit gate, but not bit
//! timing, ACK, controller state or bus-off (which remain board-only). The
//! tests are `#[ignore]`d so they never make
//! `cargo test -p scootie-ecu` depend on host networking; run them on a machine
//! that can create the interface:
//!
//! ```text
//! sudo modprobe vcan
//! sudo ip link add dev vcan0 type vcan
//! sudo ip link set vcan0 up
//! cargo test -p scootie-ecu --test host_backend -- --ignored
//! ```
//!
//! The received frame is injected by a second, independent raw socket built
//! here from `linux/can.h` instead of through the crate's own encoders, so a
//! layout bug in either direction cannot cancel itself out.

use std::ffi::CString;
use std::io;
use std::mem::size_of;
use std::os::fd::RawFd;
use std::thread::sleep;
use std::time::{Duration, Instant};

use scootie_ecu::backend::socketcan::SocketCanDevice;
use scootie_ecu::can::{CanDevice, Frame, LinkSample, ID_STATUS1, TX_CONTROL, TX_EBS_SET};
use scootie_ecu::decode::{Ecu, PowerState};

/// The interface the tests require; named in every ignored reason.
const IFACE: &str = "vcan0";
/// `CAN_RAW` protocol number (`linux/can/raw.h`); `libc` does not export it.
const CAN_RAW: libc::c_int = 1;

/// `struct can_frame`, the classic 16-byte layout used by vcan.
#[repr(C, align(8))]
struct RawFrame {
    can_id: u32,
    can_dlc: u8,
    pad: u8,
    res0: u8,
    res1: u8,
    data: [u8; 8],
}

/// A second raw socket: frames it writes are looped back to every other local
/// socket on the interface, which is how the device under test receives them.
struct Injector {
    fd: RawFd,
}

impl Injector {
    fn open(ifname: &str) -> Injector {
        let name = CString::new(ifname).expect("interface name has no NUL");
        // SAFETY: `name` is a valid NUL-terminated string for the call.
        let ifindex = unsafe { libc::if_nametoindex(name.as_ptr()) };
        assert_ne!(
            ifindex, 0,
            "{ifname} is missing: sudo modprobe vcan && sudo ip link add dev {ifname} type vcan && sudo ip link set {ifname} up"
        );
        // SAFETY: plain socket(2); the fd is owned by the returned injector.
        let fd = unsafe { libc::socket(libc::AF_CAN, libc::SOCK_RAW, CAN_RAW) };
        assert!(fd >= 0, "socket(AF_CAN): {}", io::Error::last_os_error());

        #[repr(C)]
        struct SockaddrCan {
            can_family: libc::sa_family_t,
            can_ifindex: libc::c_int,
            can_addr: [u64; 2],
        }
        let addr = SockaddrCan {
            can_family: libc::AF_CAN as libc::sa_family_t,
            can_ifindex: ifindex as libc::c_int,
            can_addr: [0; 2],
        };
        // SAFETY: `addr` is a fully initialised `sockaddr_can` of exactly the
        // length passed, and it outlives the call.
        let rc = unsafe {
            libc::bind(
                fd,
                &addr as *const SockaddrCan as *const libc::sockaddr,
                size_of::<SockaddrCan>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            // SAFETY: `fd` was opened above and is not used after this.
            unsafe { libc::close(fd) };
            panic!("bind {ifname}: {}", io::Error::last_os_error());
        }
        Injector { fd }
    }

    /// Write one standard-ID data frame exactly as the kernel ABI expects it.
    fn send(&self, id: u32, bytes: &[u8]) {
        let mut raw = RawFrame {
            can_id: id,
            can_dlc: 0,
            pad: 0,
            res0: 0,
            res1: 0,
            data: [0; 8],
        };
        let n = bytes.len().min(raw.data.len());
        raw.can_dlc = n as u8;
        raw.data[..n].copy_from_slice(&bytes[..n]);
        // SAFETY: reading exactly `size_of::<RawFrame>()` bytes from `raw`,
        // which lives for the call.
        let written = unsafe {
            libc::write(
                self.fd,
                &raw as *const RawFrame as *const libc::c_void,
                size_of::<RawFrame>(),
            )
        };
        assert_eq!(
            written as usize,
            size_of::<RawFrame>(),
            "write to {IFACE}: {}",
            io::Error::last_os_error()
        );
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        // SAFETY: the fd was opened by `open` and is not used after this.
        unsafe { libc::close(self.fd) };
    }
}

/// The raw device under test, with the transmit count kept by this test.
struct RecordingDevice {
    inner: SocketCanDevice,
    sent: Vec<Frame>,
}

impl CanDevice for RecordingDevice {
    fn recv(&mut self) -> Option<Frame> {
        self.inner.recv()
    }

    fn send(&mut self, frame: &Frame) {
        // The write is the backend's real path: a gate-open frame must be
        // accepted by the kernel, not just recorded. (`CanDevice::send`
        // swallows errors, so assert on the typed write.)
        self.inner
            .write_frame(frame)
            .unwrap_or_else(|e| panic!("{IFACE} rejected control frame: {e}"));
        self.sent.push(*frame);
    }

    fn link_sample(&mut self) -> Option<LinkSample> {
        self.inner.link_sample()
    }
}

/// `Status1` payload: 48.00 V, 5.00 A, 3000 rpm, raw speed 45, flags 0x03.
fn status1_data() -> [u8; 8] {
    let mut d = [0u8; 8];
    d[0..2].copy_from_slice(&4800u16.to_be_bytes());
    d[2..4].copy_from_slice(&(500i16 as u16).to_be_bytes());
    d[4..6].copy_from_slice(&3000u16.to_be_bytes());
    d[6] = 45;
    d[7] = 0x03;
    d
}

/// Receive until `id` arrives (vcan delivery is asynchronous), or fail.
fn recv_matching(dev: &mut dyn CanDevice, id: u32) -> Frame {
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        while let Some(frame) = dev.recv() {
            if frame.id == id {
                return frame;
            }
        }
        sleep(Duration::from_millis(2));
    }
    panic!("no 0x{id:03X} frame arrived on {IFACE} within 2 s");
}

fn require_vcan() -> (SocketCanDevice, Injector) {
    let dev = SocketCanDevice::open(IFACE).unwrap_or_else(|e| {
        panic!(
            "{IFACE} is not openable ({e}): sudo modprobe vcan && sudo ip link add dev {IFACE} type vcan && sudo ip link set {IFACE} up"
        )
    });
    let injector = Injector::open(IFACE);
    (dev, injector)
}

#[test]
#[ignore = "requires vcan0 on the host: sudo modprobe vcan && sudo ip link add dev vcan0 type vcan && sudo ip link set vcan0 up"]
fn vcan_status1_is_received_and_decoded() {
    let (mut dev, injector) = require_vcan();
    injector.send(ID_STATUS1, &status1_data());

    let frame = recv_matching(&mut dev, ID_STATUS1);
    assert_eq!(frame.len, 8);
    assert_eq!(frame.bytes(), &status1_data(), "socket ABI round trip");

    let mut ecu = Ecu::new(Vec::new());
    assert!(
        ecu.handle_frame(&frame, 1_000, &mut dev),
        "a well-formed Status1 is recognised liveness"
    );
    assert_eq!(ecu.voltage(), 48_000);
    assert_eq!(ecu.current(), 5_000);
    assert_eq!(ecu.rpm(), 3_000);
    assert_eq!(ecu.raw_speed(), 45);
    assert!(ecu.throttle_on() && ecu.brake_on());
    assert!(ecu.saw_frame());
    assert_eq!(ecu.last_frame_ms(), Some(1_000));
}

#[test]
#[ignore = "requires vcan0 on the host: sudo modprobe vcan && sudo ip link add dev vcan0 type vcan && sudo ip link set vcan0 up"]
fn vcan_power_gate_drops_transmit_and_frame_arrival_does_not_reopen_it() {
    let (inner, injector) = require_vcan();
    let mut dev = RecordingDevice {
        inner,
        sent: Vec::new(),
    };
    let mut ecu = Ecu::new(Vec::new());

    // Rail on: the gate opens and the control frames reach the real socket.
    ecu.set_powered(PowerState::On, 5_000);
    ecu.set_kers_enabled(true, 5_000, &mut dev);
    assert_eq!(
        dev.sent.iter().map(|f| f.id).collect::<Vec<_>>(),
        vec![TX_EBS_SET, TX_CONTROL],
        "gate open writes both commanded-state frames to {IFACE}"
    );
    assert!(dev.sent.iter().all(|f| f.id <= 0x7FF), "only standard IDs");

    // Rail off: commands and probes are dropped before the socket.
    ecu.set_powered(PowerState::Off, 5_001);
    let gate_closed = dev.sent.len();
    ecu.set_kers_enabled(false, 5_002, &mut dev);
    ecu.request_status(5_002, &mut dev);
    assert_eq!(
        dev.sent.len(),
        gate_closed,
        "power-observed-off drops every transmit"
    );

    // An arriving frame is liveness but not permission: the observed rail
    // still forbids TX, so nothing reaches the socket after the receive.
    injector.send(ID_STATUS1, &status1_data());
    let frame = recv_matching(&mut dev, ID_STATUS1);
    assert!(ecu.handle_frame(&frame, 5_003, &mut dev));
    ecu.request_status(5_004, &mut dev);
    assert_eq!(
        dev.sent.len(),
        gate_closed,
        "a received frame must not reopen a rail-off gate"
    );
}
