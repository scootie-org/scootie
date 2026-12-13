use super::*;
use std::cell::RefCell;

#[derive(Default)]
struct FakeUsb0Link {
    calls: RefCell<Vec<bool>>,
    fail: bool,
}

impl Usb0Link for FakeUsb0Link {
    fn set_up(&self, up: bool) -> io::Result<()> {
        self.calls.borrow_mut().push(up);
        if self.fail {
            Err(io::Error::from_raw_os_error(libc::ENODEV))
        } else {
            Ok(())
        }
    }
}

#[test]
fn missing_interface_reports_failure_without_a_child_process() {
    assert!(set_link_up("scootie-none", true).is_err());
}

#[test]
fn oversized_interface_name_is_rejected() {
    let long_name = "a".repeat(libc::IFNAMSIZ);
    let err = set_link_up(&long_name, true).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn drives_link_in_each_direction() {
    let link = FakeUsb0Link::default();
    assert_eq!(set_usb0(&link, true), Ok(()));
    assert_eq!(set_usb0(&link, false), Ok(()));
    assert_eq!(*link.calls.borrow(), [true, false]);
}

#[test]
fn io_failure_maps_to_line_failed() {
    let link = FakeUsb0Link {
        fail: true,
        ..FakeUsb0Link::default()
    };
    assert_eq!(set_usb0(&link, true), Err(HwError::LineFailed));
    assert_eq!(*link.calls.borrow(), [true]);
}
