//! OTA framing vectors: the BULK/OTA data frame, chunk sizing and range limits.
//! The old `0xB0..0xB2` tunnel ids are gone; nothing here may reintroduce them.

mod support;

use scootie_bluetooth::bulk;
use scootie_bluetooth::consts::*;

#[test]
fn bulk_data_frame_round_trips() {
    let frame = bulk::encode_data_frame(7, 0x1234_5678_9abc, b"payload");
    assert_eq!(frame.len(), bulk::DATA_HEADER + 7);
    let (session, offset, data) = bulk::decode_data_frame(&frame).unwrap();
    assert_eq!(session, 7);
    assert_eq!(offset, 0x1234_5678_9abc);
    assert_eq!(data, b"payload");
    assert_eq!(bulk::decode_data_frame(&frame[..11]), Err(E_INVALID));
}

#[test]
fn chunk_size_follows_the_max_fragment() {
    // A whole 4096-byte chunk plus its 12-byte header needs max_fragment 4108
    // (and the plan rounds it at 4110).
    assert_eq!(bulk::chunk_size(4110), 4096);
    assert_eq!(bulk::chunk_size(244), 232);
    assert_eq!(bulk::chunk_size(99), 87);
}

#[test]
fn range_limits_are_the_planned_ones() {
    use scootie_bluetooth::ota::types as otap;
    assert_eq!(otap::MAX_RANGE_LEN, 1_048_576);
    assert_eq!(otap::MAX_RANGES_IN_FLIGHT, 4);
    assert_eq!(otap::MAX_CHUNK_SIZE, 240);
    assert_eq!(otap::MAX_TAG_LEN, 32);
}

#[test]
fn component_names_keep_legacy_wire_names_and_add_map() {
    use scootie_bluetooth::ota::types as otap;
    assert_eq!(otap::Component::Mdb.name(), "mdb");
    assert_eq!(otap::Component::Dbc.name(), "dbc");
    assert_eq!(otap::Component::Nrf.name(), "nrf");
    assert_eq!(otap::Component::Map.name(), "map");
}

#[test]
fn path_validation_is_per_component() {
    for bad in ["/etc/passwd", "../x", "a//b", "a/./b", "a\0b"] {
        assert!(!bulk::valid_path(bad), "{bad}");
    }
    for good in ["", "logs.tar.gz", "dir/file.bin", "a/b/c"] {
        assert!(bulk::valid_path(good), "{good}");
    }
    assert!(bulk::valid_path(&"a".repeat(255)));
    assert!(!bulk::valid_path(&"a".repeat(256)));
}
