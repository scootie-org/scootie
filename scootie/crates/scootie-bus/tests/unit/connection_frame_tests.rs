use super::*;

#[test]
fn incremental_size_matches_capnp_multisegment_serialization_and_limits() {
    let allocator = capnp::message::HeapAllocator::new().first_segment_words(1);
    let mut message = capnp::message::Builder::new(allocator);
    message
        .init_root::<crate::bus_capnp::envelope::Builder>()
        .init_response()
        .set_payload(&vec![7; 4096]);
    let mut bytes = Vec::new();
    capnp::serialize::write_message(&mut bytes, &message).unwrap();
    assert!(u32::from_le_bytes(bytes[..4].try_into().unwrap()) > 0);
    for end in 0..8 {
        assert_eq!(frame_size(&bytes[..end]).unwrap(), None);
    }
    assert_eq!(frame_size(&bytes).unwrap(), Some(bytes.len()));
    assert!(matches!(
        frame_size(&[255, 255, 255, 255, 0, 0, 0, 0]),
        Err(BusError::Protocol(_))
    ));
    assert!(matches!(
        frame_size(&[0, 0, 0, 0, 255, 255, 255, 255]),
        Err(BusError::Protocol(_))
    ));
}
