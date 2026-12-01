use super::*;

#[test]
fn ioctl_struct_matches_the_kernel_layout() {
    // u8, u8, u32, pointer with natural C alignment.
    assert_eq!(
        std::mem::size_of::<SmbusIoctlData>(),
        if cfg!(target_pointer_width = "64") {
            16
        } else {
            12
        }
    );
    assert_eq!(
        std::mem::align_of::<SmbusIoctlData>(),
        std::mem::align_of::<*mut u8>()
    );
    assert_eq!(std::mem::offset_of!(SmbusIoctlData, size), 4);
    assert_eq!(std::mem::offset_of!(SmbusIoctlData, data), 8);
}

#[test]
fn invalid_block_lengths_are_rejected_before_any_ioctl() {
    let dev = I2cDevice { fd: -1 };
    assert!(dev.read_i2c_block_data(0x02, 0).is_err());
    assert!(dev.read_i2c_block_data(0x02, SMBUS_BLOCK_MAX + 1).is_err());
}
