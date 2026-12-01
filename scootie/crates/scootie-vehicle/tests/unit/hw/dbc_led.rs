use super::*;

#[test]
fn every_colour_scales_by_brightness() {
    assert_eq!(
        frame("green", 255),
        [0x00, 0xc0, 0x3f, 0x00, 0xff, 0x00, 0xaf, 0xaf, 0xaf, 0x61]
    );
    assert_eq!(
        frame("red", 255),
        [0x00, 0xc0, 0x3f, 0x00, 0x00, 0xff, 0xaf, 0xaf, 0xaf, 0x61]
    );
    assert_eq!(
        frame("amber", 255),
        [0x00, 0xc0, 0x3f, 0xff, 0x00, 0x00, 0xaf, 0xaf, 0xaf, 0x61]
    );
    assert_eq!(
        frame("blinker_green", 255),
        [0x00, 0xc0, 0x3f, 0x1a, 0xff, 0x00, 0xaf, 0xaf, 0xaf, 0x61]
    );
    assert_eq!(
        frame("blinker_red", 255),
        [0x00, 0xc0, 0x3f, 0x1a, 0x00, 0xff, 0xaf, 0xaf, 0xaf, 0x61]
    );

    // Integer scaling: 128/255, truncating.
    assert_eq!(
        frame("blinker_green", 128),
        [0x00, 0xc0, 0x3f, 13, 128, 0x00, 0xaf, 0xaf, 0xaf, 0x61]
    );
    // A low brightness still scales the amber tint to zero.
    assert_eq!(frame("blinker_red", 1)[3], 0);
    assert_eq!(frame("blinker_red", 1)[5], 1);
}

#[test]
fn off_frame_covers_zero_and_off_and_unknown() {
    assert_eq!(frame("green", 0), OFF_FRAME);
    assert_eq!(frame("off", 255), OFF_FRAME);
    assert_eq!(frame("off", 0), OFF_FRAME);
    assert_eq!(frame("purple", 255), OFF_FRAME);
    assert!(color_triple("purple").is_none());
}
