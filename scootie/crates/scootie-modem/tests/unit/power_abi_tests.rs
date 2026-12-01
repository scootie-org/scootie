use super::*;
#[test]
fn matches_linux_gpio_v1_uapi() {
    assert_eq!(GPIO_GET_LINEHANDLE_IOCTL, 0xc16cb403);
    assert_eq!(GPIOHANDLE_SET_LINE_VALUES_IOCTL, 0xc040b409);
    assert_eq!(std::mem::size_of::<GpioHandleRequest>(), 364);
    assert_eq!(std::mem::offset_of!(GpioHandleRequest, consumer_label), 324);
    assert_eq!(std::mem::offset_of!(GpioHandleRequest, lines), 356);
    assert_eq!(std::mem::offset_of!(GpioHandleRequest, fd), 360);
}
