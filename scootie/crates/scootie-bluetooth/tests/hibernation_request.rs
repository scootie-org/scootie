//! The hibernation request arrives under its own outer id `0x0803`,
//! with the same key inside the CBOR map, so the dispatcher must route it
//! without relying on the `0x0800` power-management outer id.

use scootie_bluetooth::cbor::{self, Value};
use scootie_bluetooth::consts::*;
use scootie_bluetooth::usock;

#[test]
fn outer_hibernation_request_flags_match_the_firmware() {
    assert_eq!(T_PM_HIBERNATION_REQUEST, 0x0803);
    assert_eq!(
        T_PM_HIBERNATION_REQUEST,
        T_POWER_MANAGEMENT + S_PM_HIBERNATION_REQUEST
    );
}

#[test]
fn hibernation_request_encodes_outer_and_inner_key_0x0803() {
    // Firmware wire shape `{0x0803: {0x0803: v}}`: outer map (A1), uint key
    // 0x0803 (19 08 03), one-entry inner map (A1), the same key, then v.
    for (kind, value) in [
        (HIBERNATION_AUTOMATIC, 0x00u8),
        (HIBERNATION_MANUAL, 0x01u8),
    ] {
        let encoded = cbor::encode(T_PM_HIBERNATION_REQUEST, 0, &Value::U64(kind as u64));
        assert_eq!(
            encoded,
            vec![0xA1, 0x19, 0x08, 0x03, 0xA1, 0x19, 0x08, 0x03, value],
            "wire shape for kind {kind}"
        );

        let entries = cbor::decode(&encoded).expect("decode");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].msg_type, T_PM_HIBERNATION_REQUEST);
        assert_eq!(entries[0].subtype, T_PM_HIBERNATION_REQUEST);

        // The frame id is the type's low byte, as on the wire.
        let frame = usock::encode_frame((T_PM_HIBERNATION_REQUEST & 0xFF) as u8, &encoded).unwrap();
        assert_eq!(frame[2], 0x03);
    }
}
