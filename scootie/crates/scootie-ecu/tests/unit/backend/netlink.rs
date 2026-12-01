use super::*;
use crate::can::{BerrCounter, DeviceStats, LinkCounters, LinkState};

const RTM_NEWLINK: u16 = 16;
const NLMSG_ERROR: u16 = 2;

const IFLA_LINKINFO: u16 = 18;
const IFLA_INFO_KIND: u16 = 1;
const IFLA_INFO_DATA: u16 = 2;
const IFLA_INFO_XSTATS: u16 = 3;
const IFLA_STATS64: u16 = 23;
const IFLA_CAN_STATE: u16 = 4;
const IFLA_CAN_BERR_COUNTER: u16 = 8;

fn u32s(vals: &[u32]) -> Vec<u8> {
    vals.iter().flat_map(|v| v.to_ne_bytes()).collect()
}

fn u64s(vals: &[u64]) -> Vec<u8> {
    vals.iter().flat_map(|v| v.to_ne_bytes()).collect()
}

fn rt_attr(atype: u16, payload: &[u8]) -> Vec<u8> {
    let len = 4 + payload.len();
    let mut b = Vec::with_capacity((len + 3) & !3);
    b.extend_from_slice(&(len as u16).to_ne_bytes());
    b.extend_from_slice(&atype.to_ne_bytes());
    b.extend_from_slice(payload);
    while b.len() % 4 != 0 {
        b.push(0);
    }
    b
}

fn msg(msg_type: u16, seq: u32, payload: &[u8]) -> Vec<u8> {
    let len = 16 + payload.len();
    let mut b = Vec::with_capacity(len);
    b.extend_from_slice(&(len as u32).to_ne_bytes());
    b.extend_from_slice(&msg_type.to_ne_bytes());
    b.extend_from_slice(&1u16.to_ne_bytes()); // NLM_F_REQUEST
    b.extend_from_slice(&seq.to_ne_bytes());
    b.extend_from_slice(&0u32.to_ne_bytes()); // pid
    b.extend_from_slice(payload);
    b
}

/// RTM_NEWLINK payload: zeroed `ifinfomsg` then the attributes.
fn newlink(seq: u32, attrs: &[Vec<u8>]) -> Vec<u8> {
    let mut payload = vec![0u8; 16];
    for a in attrs {
        payload.extend_from_slice(a);
    }
    msg(RTM_NEWLINK, seq, &payload)
}

fn linkinfo(kind: &[u8], data: &[Vec<u8>], xstats: Option<Vec<u8>>) -> Vec<u8> {
    let mut info = rt_attr(IFLA_INFO_KIND, kind);
    let mut data_bytes = Vec::new();
    for a in data {
        data_bytes.extend_from_slice(a);
    }
    info.extend_from_slice(&rt_attr(IFLA_INFO_DATA, &data_bytes));
    if let Some(x) = xstats {
        info.extend_from_slice(&rt_attr(IFLA_INFO_XSTATS, &x));
    }
    rt_attr(IFLA_LINKINFO, &info)
}

fn full_reply(seq: u32) -> Vec<u8> {
    let data = vec![
        rt_attr(IFLA_CAN_STATE, &[3]), // BUS-OFF
        rt_attr(IFLA_CAN_BERR_COUNTER, &[0xff, 0x00, 0x07, 0x00]),
    ];
    let mut s64 = vec![0u64; 9];
    s64[4] = 1;
    s64[5] = 120;
    s64[7] = 0;
    s64[8] = 3;
    newlink(
        seq,
        &[
            linkinfo(b"can\0", &data, Some(u32s(&[40, 3, 4, 1, 2, 5]))),
            rt_attr(IFLA_STATS64, &u64s(&s64)),
        ],
    )
}

#[test]
fn netlink_reply_decodes_state_xstats_berr_and_stats64() {
    let buf = full_reply(7);
    let s = parse_reply(&buf, 7, "can0").expect("parse");
    assert_eq!(s.state, LinkState::BusOff);
    assert_eq!(
        s.counters,
        Some(LinkCounters {
            stats: Some(DeviceStats {
                bus_error: 40,
                error_warning: 3,
                error_passive: 4,
                bus_off: 1,
                arbitration_lost: 2,
                restarts: 5,
            }),
            berr: Some(BerrCounter { tx: 255, rx: 7 }),
            rx_errors: 1,
            tx_errors: 120,
            rx_dropped: 0,
            tx_dropped: 3,
        })
    );
}

#[test]
fn netlink_reply_absent_groups_stay_none_and_stats64_zero() {
    let data = vec![rt_attr(IFLA_CAN_STATE, &[0])];
    let buf = newlink(1, &[linkinfo(b"can\0", &data, None)]);
    let s = parse_reply(&buf, 1, "can0").expect("parse");
    assert_eq!(s.state, LinkState::ErrorActive);
    assert_eq!(s.counters, Some(LinkCounters::default()));
    assert!(s.counters.unwrap().stats.is_none());
    assert!(s.counters.unwrap().berr.is_none());
}

#[test]
fn netlink_reply_accepts_four_byte_state_without_truncation() {
    let data = vec![rt_attr(IFLA_CAN_STATE, &u32s(&[5]))];
    let buf = newlink(2, &[linkinfo(b"can\0", &data, None)]);
    let s = parse_reply(&buf, 2, "can0").expect("parse");
    assert_eq!(s.state, LinkState::Sleeping);
}

#[test]
fn netlink_reply_rejects_non_can_kind() {
    let data = vec![rt_attr(IFLA_CAN_STATE, &[0])];
    let buf = newlink(1, &[linkinfo(b"vxcan\0", &data, None)]);
    assert!(parse_reply(&buf, 1, "can0").is_err());
}

#[test]
fn netlink_reply_rejects_missing_state() {
    let buf = newlink(1, &[linkinfo(b"can\0", &[], None)]);
    assert!(parse_reply(&buf, 1, "can0").is_err());
}

#[test]
fn netlink_reply_rejects_short_message() {
    let buf = full_reply(1);
    assert!(parse_reply(&buf[..8], 1, "can0").is_err());
}

#[test]
fn netlink_reply_rejects_bad_length() {
    let mut buf = full_reply(1);
    let bad = buf.len() as u32 + 8;
    buf[..4].copy_from_slice(&bad.to_ne_bytes());
    assert!(parse_reply(&buf, 1, "can0").is_err());
}

#[test]
fn netlink_reply_rejects_bad_seq() {
    let buf = full_reply(7);
    assert!(parse_reply(&buf, 8, "can0").is_err());
}

#[test]
fn netlink_reply_maps_nlmsg_error_to_io_error() {
    let buf = msg(NLMSG_ERROR, 1, &(-22i32).to_ne_bytes());
    let err = parse_reply(&buf, 1, "can0").unwrap_err();
    assert_eq!(err.raw_os_error(), Some(22));
}

#[test]
fn netlink_reply_rejects_ack_only_and_short_error() {
    assert!(parse_reply(&msg(NLMSG_ERROR, 1, &0i32.to_ne_bytes()), 1, "can0").is_err());
    assert!(parse_reply(&msg(NLMSG_ERROR, 1, &[]), 1, "can0").is_err());
}

#[test]
fn netlink_read_link_rejects_unknown_interface() {
    assert!(read_link("no-such-can-interface").is_err());
}

#[test]
fn netlink_reply_rejects_unexpected_message_type() {
    let buf = msg(17, 1, &[0u8; 16]);
    assert!(parse_reply(&buf, 1, "can0").is_err());
}
