use super::*;

#[test]
fn accel_block_decodes_as_12_bit_signed() {
    // Literal STATUS0-style burst: 0x1230>>4 = 291, 0, 0xFFF0>>4 = -1.
    let buf = [0x30, 0x12, 0x00, 0x00, 0xf0, 0xff];
    assert_eq!(decode_accel(&buf), Some([291, 0, -1]));
    assert_eq!(decode_accel(&buf[..5]), None);
}

#[test]
fn gyro_block_decodes_as_full_16_bit_signed() {
    let buf = [0x34, 0x12, 0xff, 0xff, 0x00, 0x80];
    assert_eq!(decode_gyro(&buf), Some([0x1234, -1, -32768]));
    assert_eq!(decode_gyro(&buf[..5]), None);
}

#[test]
fn mag_burst_unpacks_13_15_bit_fields_and_drdy() {
    // xMSB=0x02 -> x=0x41; y -> 1; z -> 0x81; rhall -> 0x81 and
    // rhallLSB bit 0 set (DRDY). Literal burst from MAG_DATAX_LSB.
    let buf = [0x08, 0x02, 0x08, 0x00, 0x02, 0x01, 0x05, 0x02];
    let raw = decode_mag_raw(&buf).expect("8-byte burst");
    assert_eq!((raw.x, raw.y, raw.z), (0x41, 1, 0x81));
    assert_eq!(raw.rhall, 0x81);
    assert!(raw.drdy);
    assert_eq!(decode_mag_raw(&buf[..7]), None);
}

#[test]
fn mag_xy_sign_extends_bit_12() {
    // xRaw = (0xF0<<5)|(0x08>>3) = 0x1E01 -> &0x1000 set -> 0xFE01 = -511.
    let buf = [0x08, 0xf0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
    assert_eq!(decode_mag_raw(&buf).unwrap().x, -511);
}

#[test]
fn mag_compensation_matches_the_bmm150_trim_formula() {
    // Choose trim so the formula collapses to a hand-checkable value:
    // dig_xyz1 == rhall => val == 0 => inner == (0x100000*0xA0)>>12 == 40960
    // => comp = (mag*40960)>>13 == mag*5.
    let t = TrimData {
        dig_z1: 1,
        dig_z2: 1,
        dig_xyz1: 1000,
        ..TrimData::default()
    };
    let raw = MagRaw {
        x: 100,
        y: -100,
        z: 0,
        rhall: 1000,
        drdy: true,
    };
    assert_eq!(compensate(&t, &raw), [500, -500, 0]);
}

#[test]
fn mag_z_clamps_and_overflow_values_are_honoured() {
    let t = TrimData {
        dig_z1: 1,
        dig_z2: 1,
        dig_z3: 0,
        dig_z4: 0,
        dig_xyz1: 1000,
        ..TrimData::default()
    };
    // inner == (0 + 1<<15)>>16 == 0, den == 1, so out == z<<15 (clamped).
    let raw = MagRaw {
        z: 2,
        rhall: 1000,
        ..MagRaw::default()
    };
    assert_eq!(compensate_z(&t, raw.z, raw.rhall), i16::MAX);
    // Overflow sentinels short-circuit to -32768.
    assert_eq!(compensate_x(&t, -4096, 1000), i16::MIN);
    assert_eq!(compensate_z(&t, -16384, 1000), i16::MIN);
    assert_eq!(compensate_x(&t, 0, 0), i16::MIN);
}

#[test]
fn register_sequences_match_expected_literals() {
    assert_eq!(GYRO_CONFIGURE, [(0x11, 0x00), (0x0f, 0x02), (0x10, 0x03)]);
    assert_eq!(GYRO_LPM1_DEEP_SUSPEND, 0x20);
    assert_eq!(MAG_POWER_CTRL_SUSPEND, 0x00);
    assert_eq!(MAG_POWER_CTRL_ACTIVE, 0x01);
    assert_eq!(MAG_REPXY, 0x51);
    assert_eq!(MAG_REPZ, 0x52);
    assert_eq!(MAG_REPXY_REGULAR, 0x04);
    assert_eq!(MAG_REPZ_REGULAR, 0x0e);
    assert_eq!(MAG_OPMODE_NORMAL_10HZ, 0x00);
    assert_eq!(slow_no_motion_int_en(true), 0x07);
    assert_eq!(slow_no_motion_int_en(false), 0x0f);
    assert_eq!(slow_duration_bits(0x03, 0x02), 0x0b);
    assert_eq!(slope_duration_bits(0xfc, 0x03), 0xff);
    // Latch clear is 0x80 | latched mode (0x0F).
    assert_eq!(0x80 | ACCEL_INT_LATCHED, 0x8f);
    assert_eq!(ACCEL_INT1_ACTIVE_HIGH, 0x01);
    assert_eq!(ACCEL_INT2_ACTIVE_HIGH, 0x04);
}

#[test]
fn evdev_event_matches_expected_keycode_and_type() {
    let mut ev = [0u8; 16];
    ev[8..10].copy_from_slice(&1u16.to_le_bytes());
    ev[10..12].copy_from_slice(&0x2bu16.to_le_bytes());
    ev[12..16].copy_from_slice(&1i32.to_le_bytes());
    assert!(evdev_key_down(&ev, 16, 0x2b));
    // Release or a different key is not an edge.
    ev[12..16].copy_from_slice(&0i32.to_le_bytes());
    assert!(!evdev_key_down(&ev, 16, 0x2b));
    ev[12..16].copy_from_slice(&1i32.to_le_bytes());
    ev[10..12].copy_from_slice(&0x2cu16.to_le_bytes());
    assert!(!evdev_key_down(&ev, 16, 0x2b));
    assert!(!evdev_key_down(&ev[..8], 16, 0x2b));
}
