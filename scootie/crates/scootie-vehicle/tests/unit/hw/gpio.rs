use super::*;

#[derive(Default)]
struct FakeWriter {
    requests: Vec<(String, u32, u32, u8)>,
    values: Vec<(String, u8)>,
    fail_requests: usize,
}

impl LineWriter for FakeWriter {
    fn request(&mut self, channel: &str, chip: u32, line: u32, initial: u8) -> Result<(), HwError> {
        self.requests
            .push((channel.to_string(), chip, line, initial));
        if self.fail_requests > 0 {
            self.fail_requests -= 1;
            Err(HwError::LineFailed)
        } else {
            Ok(())
        }
    }

    fn set(&mut self, channel: &str, value: u8) -> Result<(), HwError> {
        self.values.push((channel.to_string(), value));
        Ok(())
    }
}

#[test]
fn gpio_v1_matches_linux_uapi_offsets_and_commands() {
    assert_eq!(GPIO_GET_LINEHANDLE_IOCTL, 0xc16cb403);
    assert_eq!(GPIOHANDLE_SET_LINE_VALUES_IOCTL, 0xc040b409);
    assert_eq!(std::mem::size_of::<GpioHandleRequest>(), 364);
    assert_eq!(std::mem::offset_of!(GpioHandleRequest, consumer_label), 324);
    assert_eq!(std::mem::offset_of!(GpioHandleRequest, lines), 356);
    assert_eq!(std::mem::offset_of!(GpioHandleRequest, fd), 360);
}

#[test]
fn missing_output_recovers_without_resetting_healthy_rail_or_replaying_pulse() {
    let fake = SharedWriter::default();
    let mut outs = GpioOutputs::init(Box::new(fake.clone()));
    outs.write("dashboard_power", true).unwrap();
    fake.0.borrow_mut().fail_requests = 1;
    assert_eq!(
        outs.write("handlebar_lock_close", true),
        Err(HwError::LineFailed)
    );
    outs.recover();
    assert!(outs.is_open("handlebar_lock_close"));
    assert_eq!(
        fake.0
            .borrow()
            .requests
            .iter()
            .filter(|r| r.0 == "dashboard_power")
            .count(),
        1
    );
    assert_eq!(fake.0.borrow().requests.last().unwrap().3, 0);
}

#[test]
fn mappings_are_the_seven_output_triples() {
    assert_eq!(
        OUTPUT_MAPPINGS,
        [
            ("seatbox_lock", 2, 10),
            ("horn", 2, 9),
            ("engine_brake", 2, 11),
            ("handlebar_lock_close", 4, 6),
            ("handlebar_lock_open", 4, 7),
            ("dashboard_power", 1, 18),
            ("engine_power", 2, 17),
        ]
    );
    assert_eq!(mapping("dashboard_power"), Some((1, 18)));
    assert_eq!(mapping("nope"), None);
}

#[test]
fn unknown_channel_is_unknown_not_line_failed() {
    let mut outs = GpioOutputs::unavailable();
    assert_eq!(outs.write("seatbox_lock", true), Err(HwError::LineFailed));
    assert_eq!(outs.write("not_a_line", true), Err(HwError::UnknownChannel));
}

/// A shared handle so a test can read what the owned `Box<dyn LineWriter>`
/// recorded.
#[derive(Clone, Default)]
struct SharedWriter(std::rc::Rc<std::cell::RefCell<FakeWriter>>);

impl LineWriter for SharedWriter {
    fn request(&mut self, channel: &str, chip: u32, line: u32, initial: u8) -> Result<(), HwError> {
        self.0.borrow_mut().request(channel, chip, line, initial)
    }

    fn set(&mut self, channel: &str, value: u8) -> Result<(), HwError> {
        self.0.borrow_mut().set(channel, value)
    }
}

#[test]
fn writes_encode_false_as_0_and_true_as_1() {
    let fake = SharedWriter::default();
    let mut outs = GpioOutputs::init(Box::new(fake.clone()));
    assert!(!outs.is_open("horn"));
    assert_eq!(outs.write("horn", false), Ok(()));
    assert!(outs.is_open("horn"));
    assert_eq!(outs.write("horn", true), Ok(()));
    assert_eq!(
        fake.0.borrow().values,
        [("horn".to_string(), 0), ("horn".to_string(), 1)]
    );
    // The line was requested once, with the first write's value.
    assert_eq!(fake.0.borrow().requests, [("horn".to_string(), 2, 9, 0)]);
}

#[test]
fn first_write_requests_with_its_value_and_later_writes_do_not() {
    let fake = SharedWriter::default();
    let mut outs = GpioOutputs::init(Box::new(fake.clone()));

    // `seed_boot_rails` writes dashboard then engine; those first writes
    // are the request, carrying the restored rail levels as the initial value.
    assert_eq!(outs.write("dashboard_power", true), Ok(()));
    assert_eq!(outs.write("engine_power", false), Ok(()));
    assert_eq!(
        fake.0.borrow().requests,
        [
            ("dashboard_power".to_string(), 1, 18, 1),
            ("engine_power".to_string(), 2, 17, 0),
        ]
    );

    // A second write only sets; it must not request again.
    assert_eq!(outs.write("dashboard_power", true), Ok(()));
    assert_eq!(fake.0.borrow().requests.len(), 2);
    assert_eq!(
        fake.0.borrow().values,
        [
            ("dashboard_power".to_string(), 1),
            ("engine_power".to_string(), 0),
            ("dashboard_power".to_string(), 1),
        ]
    );

    // A line nobody wrote is never requested.
    assert!(!fake
        .0
        .borrow()
        .requests
        .iter()
        .any(|r| r.0 == "seatbox_lock"));
    assert!(!outs.is_open("seatbox_lock"));
    assert_eq!(outs.write("not_a_line", true), Err(HwError::UnknownChannel));
}

#[test]
fn ioctl_helpers_map_errors_to_line_failed() {
    log::set_max_level(log::LevelFilter::Trace);
    // /dev/null opens but is not a gpiochip, so the ioctl fails.
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")
        .unwrap();
    assert_eq!(
        LinuxLineWriter::set_value(&file, 1),
        Err(HwError::LineFailed)
    );
    let mut request = GpioHandleRequest {
        lineoffsets: [0; 64],
        flags: GPIOHANDLE_REQUEST_OUTPUT,
        default_values: [0; 64],
        lines: 1,
        consumer_label: [0; 32],
        fd: -1,
    };
    assert!(matches!(
        LinuxLineWriter::handle_request(&file, 7, 1, &mut request),
        Err(HwError::LineFailed)
    ));
    assert_eq!(request.lineoffsets[0], 7);
    assert_eq!(request.default_values[0], 1);
    assert_eq!(&request.consumer_label[..15], b"scootie-vehicle");
    assert!(matches!(
        LinuxLineWriter::request_handle(9999, 0, 0),
        Err(HwError::LineFailed)
    ));
    let mut writer = LinuxLineWriter::new();
    assert_eq!(writer.set("horn", 1), Err(HwError::LineFailed));
    assert!(!writer.chip_available(9999));
    assert_eq!(
        writer.chip_available(0),
        std::path::Path::new("/dev/gpiochip0").exists()
    );
}

#[test]
fn absent_chip_fails_on_first_write_without_retry_sleeps() {
    struct NoChip;
    impl LineWriter for NoChip {
        fn chip_available(&self, _chip: u32) -> bool {
            false
        }
        fn request(
            &mut self,
            _channel: &str,
            _chip: u32,
            _line: u32,
            _initial: u8,
        ) -> Result<(), HwError> {
            panic!("absent chip must not be requested");
        }
        fn set(&mut self, _channel: &str, _value: u8) -> Result<(), HwError> {
            unreachable!()
        }
    }
    let mut outs = GpioOutputs::init(Box::new(NoChip));
    assert_eq!(outs.write("horn", true), Err(HwError::LineFailed));
    assert!(!outs.is_open("horn"));
    // The missing chip can be retried without sleeping.
    assert_eq!(outs.write("horn", false), Err(HwError::LineFailed));
}

#[test]
fn open_channel_without_a_writer_is_line_failed() {
    let mut outs = GpioOutputs {
        writer: None,
        requested: ["horn"].into_iter().collect(),
        failed: BTreeSet::new(),
        desired: BTreeMap::new(),
    };
    assert_eq!(outs.write("horn", true), Err(HwError::LineFailed));
}

#[test]
fn writer_set_with_a_handle_reaches_the_ioctl() {
    log::set_max_level(log::LevelFilter::Trace);
    let mut writer = LinuxLineWriter::new();
    writer.handles.insert(
        "horn".to_string(),
        OpenOptions::new().write(true).open("/dev/null").unwrap(),
    );
    assert_eq!(writer.set("horn", 1), Err(HwError::LineFailed));
}

#[test]
fn first_write_logs_a_line_that_never_acquires() {
    log::set_max_level(log::LevelFilter::Trace);
    let fake = SharedWriter::default();
    fake.0.borrow_mut().fail_requests = usize::MAX;
    let mut outs = GpioOutputs::init(Box::new(fake.clone()));
    // Lazy init requested nothing.
    assert!(fake.0.borrow().requests.is_empty());
    assert_eq!(outs.write("horn", true), Err(HwError::LineFailed));
    assert_eq!(fake.0.borrow().requests.len(), 1);
    assert!(!outs.is_open("horn"));
    // The next attempt is one syscall, with no blocking retry burst.
    assert_eq!(outs.write("horn", true), Err(HwError::LineFailed));
    assert_eq!(fake.0.borrow().requests.len(), 2);
    // No other line was requested by the failed attempt.
    assert!(fake.0.borrow().requests.iter().all(|r| r.0 == "horn"));
}
