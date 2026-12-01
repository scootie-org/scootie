use super::*;

#[test]
fn normalizes_separators_and_case() {
    assert_eq!(normalize_uid("04:a1-b2 c3.d4").unwrap(), "04A1B2C3D4");
    assert_eq!(normalize_uid("  none  ").unwrap(), MASTER_DISABLED);
    assert_eq!(normalize_uid("04aabbccdd").unwrap(), "04AABBCCDD");
}

#[test]
fn rejects_malformed() {
    assert_eq!(normalize_uid(""), Err(UidError::Empty));
    assert_eq!(normalize_uid("ABC"), Err(UidError::Invalid)); // odd length
    assert_eq!(normalize_uid("GGGG"), Err(UidError::Invalid)); // not hex
    assert_eq!(
        normalize_uid("00".repeat(11).as_str()),
        Err(UidError::Invalid)
    ); // >10 bytes
}

#[test]
fn bytes_to_hex_is_uppercase() {
    assert_eq!(uid_from_bytes(&[0x04, 0xab, 0xcd]), "04ABCD");
}
