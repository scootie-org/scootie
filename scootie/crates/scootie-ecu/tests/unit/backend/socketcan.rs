use super::*;

fn raw(can_id: u32, dlc: u8, data: [u8; 8]) -> RawFrame {
    RawFrame {
        can_id,
        can_dlc: dlc,
        _pad: 0,
        _res0: 0,
        _res1: 0,
        data,
    }
}

#[test]
fn can_frame_layout_is_16_bytes() {
    assert_eq!(size_of::<RawFrame>(), 16);
}

#[test]
fn sff_id_is_preserved() {
    let f = SocketCanDevice::frame_from_raw(&raw(0x4E0, 2, [1, 2, 0, 0, 0, 0, 0, 0]))
        .expect("standard data frame");
    assert_eq!(f.id, 0x4E0);
}

#[test]
fn extended_id_is_unflagged() {
    let f = SocketCanDevice::frame_from_raw(&raw(
        CAN_EFF_FLAG | 0x1ABC_DEF0,
        1,
        [7, 0, 0, 0, 0, 0, 0, 0],
    ))
    .expect("extended data frame");
    assert_eq!(f.id, 0x1ABC_DEF0);
}

#[test]
fn dlc_zero_through_eight_maps_to_len() {
    for dlc in 0..=8u8 {
        let payload = [dlc, 2, 3, 4, 5, 6, 7, 8];
        let f = SocketCanDevice::frame_from_raw(&raw(0x7E0, dlc, payload))
            .expect("standard data frame");
        assert_eq!(f.len, dlc, "dlc {dlc}");
        assert_eq!(f.bytes(), &payload[..dlc as usize], "dlc {dlc}");
    }
}

#[test]
fn dlc_above_eight_is_capped() {
    let f = SocketCanDevice::frame_from_raw(&raw(0x7E0, 12, [1, 2, 3, 4, 5, 6, 7, 8]))
        .expect("standard data frame");
    assert_eq!(f.len, 8);
    assert_eq!(f.bytes(), &[1, 2, 3, 4, 5, 6, 7, 8]);
}

#[test]
fn error_frames_are_excluded() {
    let f = SocketCanDevice::frame_from_raw(&raw(CAN_ERR_FLAG, 4, [0; 8]));
    assert!(f.is_none());
}

#[test]
fn rtr_frames_are_excluded() {
    let f = SocketCanDevice::frame_from_raw(&raw(CAN_RTR_FLAG | 0x7E0, 0, [0; 8]));
    assert!(f.is_none());
}

#[test]
fn frame_bytes_round_trip() {
    let frame = Frame::new(0x4E1, &[0xAA, 0x55, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06]);
    let raw = SocketCanDevice::raw_from_frame(&frame);
    assert_eq!(raw.can_id, 0x4E1);
    assert_eq!(raw.can_dlc, 8);
    assert_eq!(raw.data, frame.data);

    let back = SocketCanDevice::frame_from_raw(&raw).expect("data frame");
    assert_eq!(back, frame);
}

#[test]
fn short_frame_round_trip() {
    let frame = Frame::new(0x7E0, &[0x11, 0x22]);
    let back = SocketCanDevice::frame_from_raw(&SocketCanDevice::raw_from_frame(&frame))
        .expect("data frame");
    assert_eq!(back, frame);
    assert_eq!(back.len, 2);
}

#[test]
fn open_unknown_interface_errors_without_panic() {
    assert!(SocketCanDevice::open("no-such-if").is_err());
}

#[test]
fn read_frame_skips_error_and_rtr_frames_in_batch() {
    use std::mem::size_of;
    let mut fds = [-1i32; 2];
    let rc = unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_NONBLOCK,
            0,
            fds.as_mut_ptr(),
        )
    };
    assert_eq!(rc, 0);
    let mut dev = SocketCanDevice {
        fd: fds[0],
        ifname: "test0".into(),
        netlink: NetlinkReader::new("test0"),
    };
    let write_raw = |r: RawFrame| {
        let n = unsafe {
            libc::write(
                fds[1],
                &r as *const RawFrame as *const libc::c_void,
                size_of::<RawFrame>(),
            )
        };
        assert_eq!(n as usize, size_of::<RawFrame>());
    };
    write_raw(raw(CAN_ERR_FLAG, 4, [0; 8]));
    write_raw(raw(CAN_RTR_FLAG | 0x7E0, 0, [0; 8]));
    write_raw(raw(0x7E0, 2, [0xAB, 0xCD, 0, 0, 0, 0, 0, 0]));

    let frame = dev
        .read_frame()
        .unwrap()
        .expect("data frame after error/RTR frames must not be aborted");
    assert_eq!(frame.id, 0x7E0);
    assert_eq!(frame.bytes(), &[0xAB, 0xCD]);
    assert!(dev.read_frame().unwrap().is_none());
    unsafe {
        libc::close(fds[1]);
    }
}
