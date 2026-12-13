use super::*;

// -- HAL / I/O unit tests ----------------------------------------------

#[test]
fn await_readable_poll_results() {
    let mut fds = [0i32; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let (read_fd, write_fd) = (fds[0], fds[1]);
    // The fake device shares the pipe's read end, so it must not close it
    // on drop (`Pn7150`'s Drop closes the descriptor it owns).
    let check = |expected: Result<(), Error>, wait: Duration| {
        let mut dev = fake_device(read_fd);
        let got = dev.await_readable(wait);
        std::mem::forget(dev);
        assert_eq!(got, expected);
    };

    // A reader that never sees data times out.
    check(Err(Error::Timeout), Duration::ZERO);
    // A pending byte makes it readable.
    assert_eq!(
        unsafe { libc::write(write_fd, b"x".as_ptr() as *const libc::c_void, 1) },
        1
    );
    check(Ok(()), Duration::from_millis(1));
    // A closed writer reports hangup, a HAL error rather than a timeout.
    unsafe { libc::close(write_fd) };
    check(Err(Error::Hal), Duration::ZERO);
    unsafe { libc::close(read_fd) };
}

fn fake_device(fd: c_int) -> Pn7150 {
    Pn7150 {
        fd,
        rx: vec![0u8; NCI_BUFFER_SIZE],
        state: State::Idle,
        tags: Vec::new(),
        tag_selected: false,
        lpcd_enabled: true,
        param_write_tries: DEFAULT_PARAM_WRITE_TRIES,
        param_writes_used: 0,
        last_total_duration_ms: None,
        skip_power_ioctl: true,
    }
}

#[test]
fn call_state_errors_are_transient() {
    let mut dev = fake_device(-1);
    dev.state = State::Idle;
    assert_eq!(
        dev.start_discovery(MAX_TOTAL_DURATION + 1),
        Err(Error::Transient)
    );
    dev.state = State::Uninitialized;
    assert_eq!(dev.start_discovery(100), Err(Error::Transient));
    dev.state = State::Present;
    assert_eq!(dev.select_tag(0), Err(Error::Transient));
    assert_eq!(dev.await_readable(Duration::ZERO), Err(Error::Transient));
}

#[test]
fn poll_until_deadline_retries_interrupted_wait() {
    let mut calls = 0;
    let n = poll_until_deadline(&mut [], Duration::from_secs(1), |_fds, timeout_ms| {
        calls += 1;
        assert!(
            timeout_ms > 0 && timeout_ms <= 1000,
            "invalid timeout {timeout_ms}"
        );
        if calls < 3 {
            Err(std::io::Error::from_raw_os_error(libc::EINTR))
        } else {
            Ok(1)
        }
    })
    .unwrap();
    assert_eq!(n, 1);
    assert_eq!(calls, 3);
}

#[test]
fn poll_until_deadline_does_not_extend_timeout() {
    let mut calls = 0;
    let n = poll_until_deadline(&mut [], Duration::from_millis(1), |_fds, _timeout_ms| {
        calls += 1;
        std::thread::sleep(Duration::from_millis(5));
        Err(std::io::Error::from_raw_os_error(libc::EINTR))
    })
    .unwrap();
    assert_eq!(n, 0);
    assert_eq!(calls, 1);
}

#[test]
fn poll_until_deadline_preserves_errors() {
    let err = poll_until_deadline(&mut [], Duration::from_secs(1), |_fds, _ms| {
        Err(std::io::Error::from_raw_os_error(libc::EIO))
    })
    .unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::EIO));
}

// -- exchanges over a real descriptor ----------------------------------
//
// A socket pair stands in for `/dev/pn5xx_i2c*`: the reader writes NCI
// commands one way and reads the controller's frames the other. The system
// under test is the ordinary code path, not a mock.

fn socket_pair() -> (c_int, c_int) {
    let mut fds = [0i32; 2];
    let rc = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };
    assert_eq!(rc, 0);
    (fds[0], fds[1])
}

fn write_bytes(fd: c_int, bytes: &[u8]) {
    let n = unsafe { libc::write(fd, bytes.as_ptr() as *const libc::c_void, bytes.len()) };
    assert_eq!(n, bytes.len() as isize, "short write to fake controller");
}

fn read_bytes(fd: c_int, n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    let got = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, n) };
    assert_eq!(got, n as isize, "short read of the reader's request");
    buf
}

fn t2t_tag() -> Tag {
    Tag {
        protocol: Protocol::T2T,
        id: vec![0x11, 0x22, 0x33, 0x44],
    }
}

fn device_with(fd: c_int, state: State, tag_selected: bool) -> Pn7150 {
    device_with_tag(fd, state, tag_selected, t2t_tag())
}

fn device_with_tag(fd: c_int, state: State, tag_selected: bool, tag: Tag) -> Pn7150 {
    Pn7150 {
        fd,
        rx: vec![0u8; NCI_BUFFER_SIZE],
        state,
        tags: vec![tag],
        tag_selected,
        lpcd_enabled: true,
        param_write_tries: DEFAULT_PARAM_WRITE_TRIES,
        param_writes_used: 0,
        last_total_duration_ms: None,
        skip_power_ioctl: true,
    }
}

fn isodep_tag() -> Tag {
    Tag {
        protocol: Protocol::ISODEP,
        id: vec![0x04, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66],
    }
}

/// A complete ISO-DEP DATA response carrying `90 00`.
fn apdu_status_frame() -> Vec<u8> {
    vec![0x00, 0x00, 0x02, 0x90, 0x00]
}

#[test]
fn exchange_apdu_rejects_invalid_short_lengths() {
    let (dev_fd, ctl) = socket_pair();
    let mut dev = device_with_tag(dev_fd, State::Present, true, isodep_tag());

    assert_eq!(
        dev.exchange_apdu(&[0x00, 0xa4, 0x04]),
        Err(Error::Transient)
    );
    assert_eq!(dev.exchange_apdu(&[0u8; 256]), Err(Error::Transient));

    std::mem::forget(dev);
    unsafe {
        libc::close(dev_fd);
        libc::close(ctl)
    };
}

#[test]
fn exchange_apdu_rejects_a_non_isodep_tag() {
    let (dev_fd, ctl) = socket_pair();
    let mut dev = device_with(dev_fd, State::Present, true);

    assert_eq!(
        dev.exchange_apdu(&[0x00, 0xa4, 0x04, 0x00]),
        Err(Error::Hal)
    );

    std::mem::forget(dev);
    unsafe {
        libc::close(dev_fd);
        libc::close(ctl)
    };
}

#[test]
fn exchange_apdu_rejects_more_than_one_tag() {
    let (dev_fd, ctl) = socket_pair();
    let mut dev = device_with_tag(dev_fd, State::Present, true, isodep_tag());
    dev.tags.push(isodep_tag());

    assert_eq!(
        dev.exchange_apdu(&[0x00, 0xa4, 0x04, 0x00]),
        Err(Error::Hal)
    );

    std::mem::forget(dev);
    unsafe {
        libc::close(dev_fd);
        libc::close(ctl)
    };
}

#[test]
fn exchange_apdu_sends_one_data_packet_and_parses_the_answer() {
    let (dev_fd, ctl) = socket_pair();
    let mut dev = device_with_tag(dev_fd, State::Present, true, isodep_tag());
    write_bytes(ctl, &apdu_status_frame());

    let apdu = [0x00, 0xa4, 0x04, 0x00, 0x08];
    let got = dev.exchange_apdu(&apdu).expect("apdu");
    assert_eq!(got, vec![0x90, 0x00]);
    assert_eq!(
        read_bytes(ctl, 3 + apdu.len()),
        vec![0x00, 0x00, 0x05, 0x00, 0xa4, 0x04, 0x00, 0x08]
    );

    std::mem::forget(dev);
    unsafe {
        libc::close(dev_fd);
        libc::close(ctl)
    };
}

#[test]
fn exchange_apdu_follows_connection_credits() {
    let (dev_fd, ctl) = socket_pair();
    let mut dev = device_with_tag(dev_fd, State::Present, true, isodep_tag());
    write_bytes(ctl, &[0x60, 0x06, 0x01, 0x00]);
    write_bytes(ctl, &apdu_status_frame());

    let got = dev.exchange_apdu(&[0x00, 0xa4, 0x04, 0x00]).expect("apdu");
    assert_eq!(got, vec![0x90, 0x00]);

    std::mem::forget(dev);
    unsafe {
        libc::close(dev_fd);
        libc::close(ctl)
    };
}

#[test]
fn exchange_apdu_selects_an_unselected_tag_first() {
    let (dev_fd, ctl) = socket_pair();
    let mut dev = device_with_tag(dev_fd, State::Present, false, isodep_tag());
    // RF_DISCOVER_SELECT_RSP, the activation notification, then the answer.
    write_bytes(ctl, &[0x41, 0x04, 0x01, 0x00]);
    write_bytes(ctl, &[0x61, 0x05, 0x01, 0x00]);
    write_bytes(ctl, &apdu_status_frame());

    let got = dev.exchange_apdu(&[0x00, 0xa4, 0x04, 0x00]).expect("apdu");
    assert_eq!(got, vec![0x90, 0x00]);
    // ISO-DEP select (protocol 0x04, interface 0x02), then the DATA packet.
    assert_eq!(read_bytes(ctl, 6), vec![0x21, 0x04, 0x03, 0x01, 0x04, 0x02]);
    assert_eq!(
        read_bytes(ctl, 7),
        vec![0x00, 0x00, 0x04, 0x00, 0xa4, 0x04, 0x00]
    );

    std::mem::forget(dev);
    unsafe {
        libc::close(dev_fd);
        libc::close(ctl)
    };
}

#[test]
fn exchange_apdu_rejects_a_malformed_data_response() {
    let (dev_fd, ctl) = socket_pair();
    let mut dev = device_with_tag(dev_fd, State::Present, true, isodep_tag());
    // A DATA frame too short to carry a 2-byte status word (needs >= 5 bytes).
    write_bytes(ctl, &[0x00, 0x00, 0x01, 0x90]);

    assert_eq!(
        dev.exchange_apdu(&[0x00, 0xa4, 0x04, 0x00]),
        Err(Error::Hal)
    );

    std::mem::forget(dev);
    unsafe {
        libc::close(dev_fd);
        libc::close(ctl)
    };
}

/// The 16-byte STATUS0 block plus the trailing status byte.
fn status0_data_frame() -> Vec<u8> {
    let data = [
        0xa0, 0xc7, 0xd8, 0xff, 0x02, 0x1c, 0x2c, 0x35, 0xe8, 0x80, 0x00, 0x00, 0x1e, 0x1e, 0x64,
        0x00,
    ];
    let mut frame = vec![0x00, 0x00, 0x11];
    frame.extend_from_slice(&data);
    frame.push(0x00);
    frame
}

#[test]
fn read_binary_sends_the_t2t_read_and_parses_the_answer() {
    let (dev_fd, ctl) = socket_pair();
    let mut dev = device_with(dev_fd, State::Present, true);
    write_bytes(ctl, &status0_data_frame());

    let got = dev.read_binary(20).expect("read");
    assert_eq!(got.len(), 16);
    assert_eq!(u32::from(got[0]) | u32::from(got[1]) << 8, 51104);
    // DATA packet carrying T2T READ for block 5 (address 20 >> 2).
    assert_eq!(read_bytes(ctl, 5), vec![0x00, 0x00, 0x02, 0x30, 0x05]);

    std::mem::forget(dev);
    unsafe {
        libc::close(dev_fd);
        libc::close(ctl)
    };
}

#[test]
fn read_binary_follows_connection_credits() {
    let (dev_fd, ctl) = socket_pair();
    let mut dev = device_with(dev_fd, State::Present, true);
    // CORE_CONN_CREDITS_NTF first, then the tag's DATA answer.
    write_bytes(ctl, &[0x60, 0x06, 0x01, 0x00]);
    write_bytes(ctl, &status0_data_frame());

    let got = dev.read_binary(20).expect("read");
    assert_eq!(got.len(), 16);

    std::mem::forget(dev);
    unsafe {
        libc::close(dev_fd);
        libc::close(ctl)
    };
}

#[test]
fn read_binary_reports_departure_when_credits_are_never_followed() {
    let (dev_fd, ctl) = socket_pair();
    let mut dev = device_with(dev_fd, State::Present, true);
    write_bytes(ctl, &[0x60, 0x06, 0x01, 0x00]);

    // Timing out while awaiting the post-credit frame reports TagDeparted.
    assert_eq!(dev.read_binary(20), Err(Error::TagDeparted));

    std::mem::forget(dev);
    unsafe {
        libc::close(dev_fd);
        libc::close(ctl)
    };
}

#[test]
fn read_binary_rejects_a_non_data_answer() {
    let (dev_fd, ctl) = socket_pair();
    let mut dev = device_with(dev_fd, State::Present, true);
    // A command RESPONSE whose payload would otherwise parse as a T2T READ.
    let mut frame = vec![0x40, 0x02, 0x11];
    frame.extend_from_slice(&[0u8; 16]);
    frame.push(0x00);
    write_bytes(ctl, &frame);

    // Unexpected response message types are transient so callers retry
    // instead of reinitialising the reader.
    assert_eq!(dev.read_binary(20), Err(Error::Transient));

    std::mem::forget(dev);
    unsafe {
        libc::close(dev_fd);
        libc::close(ctl)
    };
}

#[test]
fn write_binary_reports_an_invalid_answer_as_transient() {
    let (dev_fd, ctl) = socket_pair();
    let mut dev = device_with(dev_fd, State::Present, true);
    // Neither ACK nor arbiter NAK: transient invalid response error.
    write_bytes(ctl, &[0x00, 0x00, 0x02, 0x99, 0x00]);

    assert_eq!(
        dev.write_binary(20, &[0x01, 0x02, 0x03, 0x04]),
        Err(Error::Transient)
    );

    std::mem::forget(dev);
    unsafe {
        libc::close(dev_fd);
        libc::close(ctl)
    };
}

#[test]
fn read_binary_keeps_the_unexpected_notification_hal() {
    let (dev_fd, ctl) = socket_pair();
    let mut dev = device_with(dev_fd, State::Present, true);
    // An unexpected RF notification (not a deactivation) is a HAL error so
    // the reader reinitialises. A credit notification makes the HAL read the
    // next notification, which is the branch under test.
    write_bytes(ctl, &[0x60, 0x06, 0x01, 0x00]);
    write_bytes(ctl, &[0x61, 0x07, 0x01, 0x00]);

    assert_eq!(dev.read_binary(20), Err(Error::Hal));

    std::mem::forget(dev);
    unsafe {
        libc::close(dev_fd);
        libc::close(ctl)
    };
}

#[test]
fn detect_tags_reports_a_short_rf_notification_as_transient() {
    let (dev_fd, ctl) = socket_pair();
    let mut dev = device_with(dev_fd, State::Present, true);
    // RF_DISCOVER_NTF shorter than the 7-byte minimum.
    write_bytes(ctl, &[0x61, 0x03, 0x02, 0x00, 0x00]);

    assert_eq!(dev.detect_tags(), Err(Error::Transient));

    std::mem::forget(dev);
    unsafe {
        libc::close(dev_fd);
        libc::close(ctl)
    };
}

#[test]
fn write_binary_sends_fixed_six_byte_command() {
    let (dev_fd, ctl) = socket_pair();
    let mut dev = device_with(dev_fd, State::Present, true);
    write_bytes(ctl, &[0x00, 0x00, 0x02, 0x0a, 0x00]); // T2T ACK

    dev.write_binary(20, &[0x01, 0x02]).expect("ack");
    // The command is always six bytes: short data is zero-padded.
    assert_eq!(
        read_bytes(ctl, 9),
        vec![0x00, 0x00, 0x06, 0xa2, 0x05, 0x01, 0x02, 0x00, 0x00]
    );

    std::mem::forget(dev);
    unsafe {
        libc::close(dev_fd);
        libc::close(ctl)
    };
}

#[test]
fn write_binary_maps_the_arbiter_nak() {
    let (dev_fd, ctl) = socket_pair();
    let mut dev = device_with(dev_fd, State::Present, true);
    write_bytes(ctl, &[0x00, 0x00, 0x02, 0x03, 0x00]); // NTAG NAK

    assert_eq!(
        dev.write_binary(20, &[0x01, 0x02, 0x03, 0x04]),
        Err(Error::ArbiterBusy)
    );

    std::mem::forget(dev);
    unsafe {
        libc::close(dev_fd);
        libc::close(ctl)
    };
}

#[test]
fn detect_tags_returns_the_cache_for_an_unhandled_rf_notification() {
    let (dev_fd, ctl) = socket_pair();
    let mut dev = device_with(dev_fd, State::Present, true);
    // An RF-group notification with an unhandled OID falls through to the
    // cached present-tag list.
    write_bytes(ctl, &[0x61, 0x07, 0x01, 0x00]);

    let tags = dev.detect_tags().expect("tags");
    assert_eq!(tags, vec![t2t_tag()]);

    std::mem::forget(dev);
    unsafe {
        libc::close(dev_fd);
        libc::close(ctl)
    };
}

#[test]
fn select_tag_reports_a_departure_when_activation_never_arrives() {
    let (dev_fd, ctl) = socket_pair();
    let mut dev = device_with(dev_fd, State::Present, false);
    // RF_DISCOVER_SELECT_RSP, success, then silence.
    write_bytes(ctl, &[0x41, 0x04, 0x01, 0x00]);

    // Timing out waiting for activation reports TagDeparted.
    assert_eq!(dev.select_tag(0), Err(Error::TagDeparted));
    assert_eq!(read_bytes(ctl, 6), vec![0x21, 0x04, 0x03, 0x01, 0x02, 0x01]);

    std::mem::forget(dev);
    unsafe {
        libc::close(dev_fd);
        libc::close(ctl)
    };
}

#[test]
fn transfer_reads_full_255_byte_nci_payload_without_overflow() {
    let (dev_fd, ctl) = socket_pair();
    let mut dev = device_with_tag(dev_fd, State::Present, true, isodep_tag());
    assert_eq!(dev.raw_fd(), dev_fd);

    // Full 258-byte NCI DATA frame: 3-byte header + maximum 255-byte payload.
    let mut expected_payload: Vec<u8> = (0u8..253u8).collect();
    expected_payload.extend_from_slice(&[0x90, 0x00]);
    assert_eq!(expected_payload.len(), NCI_MAX_PAYLOAD);

    let mut frame = Vec::with_capacity(NCI_BUFFER_SIZE);
    frame.extend_from_slice(&[0x00, 0x00, 0xFF]);
    frame.extend_from_slice(&expected_payload);
    assert_eq!(frame.len(), 258);

    write_bytes(ctl, &frame);
    let got = dev
        .exchange_apdu(&[0x00, 0xa4, 0x04, 0x00])
        .expect("full-size apdu");
    assert_eq!(got.len(), 255);
    assert_eq!(got, expected_payload);

    // Also exercise raw notification transfer with a 255-byte payload.
    let mut ntf = Vec::with_capacity(NCI_BUFFER_SIZE);
    ntf.extend_from_slice(&[0x61, 0x07, 0xFF]);
    ntf.extend((0u8..255u8).rev());
    write_bytes(ctl, &ntf);
    let raw = dev.transfer(None, READ_TIMEOUT).expect("full-size ntf");
    assert_eq!(raw.len(), 258);
    assert_eq!(raw, ntf);

    std::mem::forget(dev);
    unsafe {
        libc::close(dev_fd);
        libc::close(ctl)
    };
}

#[test]
fn failed_initialize_resets_state_to_uninitialized() {
    let (dev_fd, ctl) = socket_pair();
    let owned = unsafe { OwnedFd::from_raw_fd(dev_fd) };
    let mut dev = Pn7150::from_owned_fd(owned);
    assert_eq!(dev.state, State::Uninitialized);

    // On a UNIX socket, the vendor PN5XX power ioctl fails with ENOTTY -> Error::Hal.
    assert_eq!(dev.initialize(), Err(Error::Hal));
    assert_eq!(
        dev.state,
        State::Uninitialized,
        "failed initialize must reset state instead of trapping the chip in Initializing"
    );

    // Retrying initialize() must attempt init again (Err::Hal), not reject with Err::Transient.
    assert_eq!(dev.initialize(), Err(Error::Hal));
    assert_eq!(dev.state, State::Uninitialized);

    drop(dev);
    unsafe { libc::close(ctl) };
}

#[test]
fn peer_eof_exits_transfer_and_flush_immediately_without_spinning() {
    // 1. Peer closes completely: notification read and flush_read_buffer must return immediately.
    let (dev_fd, ctl) = socket_pair();
    let owned = unsafe { OwnedFd::from_raw_fd(dev_fd) };
    let mut dev = Pn7150::from_owned_fd(owned);
    unsafe { libc::close(ctl) };

    let t0 = Instant::now();
    assert_eq!(dev.transfer(None, Duration::from_secs(2)), Err(Error::Hal));
    assert!(
        t0.elapsed() < Duration::from_millis(50),
        "transfer(None) spun on EOF for {:?}",
        t0.elapsed()
    );

    let t1 = Instant::now();
    dev.flush_read_buffer();
    assert!(
        t1.elapsed() < Duration::from_millis(50),
        "flush_read_buffer() spun on EOF for {:?}",
        t1.elapsed()
    );
    drop(dev);

    // 2. Peer shuts down its write side (EOF on reader, write still succeeds):
    // expecting_response transfer must return immediately instead of spinning until deadline.
    let (dev_fd, ctl) = socket_pair();
    let owned = unsafe { OwnedFd::from_raw_fd(dev_fd) };
    let mut dev = Pn7150::from_owned_fd(owned);
    assert_eq!(unsafe { libc::shutdown(ctl, libc::SHUT_WR) }, 0);

    let t2 = Instant::now();
    assert_eq!(
        dev.transfer(Some(&[0x20, 0x00, 0x01, 0x01]), Duration::from_secs(2)),
        Err(Error::Hal)
    );
    assert!(
        t2.elapsed() < Duration::from_millis(50),
        "transfer(Some) spun on EOF for {:?}",
        t2.elapsed()
    );

    drop(dev);
    unsafe { libc::close(ctl) };
}

#[test]
fn read_exact_accumulates_short_reads_and_retries_eintr_and_eagain() {
    let mut dst = [0u8; 6];
    let mut step = 0usize;
    let mut poll_calls = 0usize;
    let mut sleep_calls = 0usize;
    let deadline = Instant::now() + Duration::from_secs(1);

    let outcome = read_exact_until_deadline(
        -1,
        &mut dst,
        deadline,
        false,
        |_fd, slice| {
            step += 1;
            match step {
                // Repeat EINTR more than I2C_MAX_RETRIES times to verify it
                // never consumes the ENXIO retry budget.
                1..=12 => Err(std::io::Error::from_raw_os_error(libc::EINTR)),
                13 => {
                    assert_eq!(slice.len(), 6);
                    slice[..2].copy_from_slice(&[0xAA, 0xBB]);
                    Ok(2)
                }
                14 => Err(std::io::Error::from_raw_os_error(libc::EAGAIN)),
                15 => Err(std::io::Error::from_raw_os_error(libc::EWOULDBLOCK)),
                16 => Err(std::io::Error::from_raw_os_error(libc::ENXIO)),
                17 => {
                    assert_eq!(slice.len(), 4);
                    slice[..3].copy_from_slice(&[0xCC, 0xDD, 0xEE]);
                    Ok(3)
                }
                18 => {
                    assert_eq!(slice.len(), 1);
                    slice[0] = 0xFF;
                    Ok(1)
                }
                other => panic!("unexpected read step {other}"),
            }
        },
        |fds, timeout_ms| {
            poll_calls += 1;
            assert_eq!(fds[0].events, libc::POLLIN);
            assert!(timeout_ms > 0 && timeout_ms <= 1000);
            Ok(1)
        },
        |us| {
            sleep_calls += 1;
            assert_eq!(us, I2C_RETRY_TIME_US);
        },
    );

    assert_eq!(outcome, ReadExactOutcome::Complete);
    assert_eq!(dst, [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
    assert_eq!(sleep_calls, 1);
    // Polls after the two short reads (steps 13 and 17) plus the two EAGAIN/EWOULDBLOCKs (14 and 15).
    assert_eq!(poll_calls, 4);
}

#[test]
fn read_exact_bounds_enxio_retries() {
    let mut dst = [0u8; 3];
    let mut attempts = 0usize;
    let mut sleeps = 0usize;
    let outcome = read_exact_until_deadline(
        -1,
        &mut dst,
        Instant::now() + Duration::from_secs(1),
        false,
        |_fd, _slice| {
            attempts += 1;
            Err(std::io::Error::from_raw_os_error(libc::ENXIO))
        },
        |_fds, _ms| Ok(1),
        |_us| sleeps += 1,
    );
    assert_eq!(outcome, ReadExactOutcome::Error);
    assert_eq!(attempts, I2C_MAX_RETRIES + 1);
    assert_eq!(sleeps, I2C_MAX_RETRIES);
}

#[test]
fn transfer_accumulates_fragmented_header_and_payload_over_nonblocking_socket() {
    let (dev_fd, ctl) = socket_pair();
    let flags = unsafe { libc::fcntl(dev_fd, libc::F_GETFL) };
    assert_ne!(flags, -1);
    assert_eq!(
        unsafe { libc::fcntl(dev_fd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
        0
    );
    let mut dev = device_with_tag(dev_fd, State::Present, true, isodep_tag());

    let writer = std::thread::spawn(move || {
        // Read the APDU DATA packet sent by the device.
        let _ = read_bytes(ctl, 7);
        // Deliver the 3-byte header and 6-byte payload across fragmented writes.
        write_bytes(ctl, &[0x00]);
        std::thread::sleep(Duration::from_millis(5));
        write_bytes(ctl, &[0x00, 0x06]);
        std::thread::sleep(Duration::from_millis(5));
        write_bytes(ctl, &[0x11, 0x22]);
        std::thread::sleep(Duration::from_millis(5));
        write_bytes(ctl, &[0x33, 0x44, 0x90, 0x00]);
        ctl
    });

    let got = dev
        .exchange_apdu(&[0x00, 0xa4, 0x04, 0x00])
        .expect("fragmented apdu");
    assert_eq!(got, vec![0x11, 0x22, 0x33, 0x44, 0x90, 0x00]);

    let ctl = writer.join().expect("writer");
    std::mem::forget(dev);
    unsafe {
        libc::close(dev_fd);
        libc::close(ctl);
    }
}

#[test]
fn exchange_apdu_bounds_core_conn_credits_flood() {
    let (dev_fd, ctl) = socket_pair();
    let mut dev = device_with_tag(dev_fd, State::Present, true, isodep_tag());
    for _ in 0..=MAX_CREDIT_NOTIFICATIONS + 2 {
        write_bytes(ctl, &[0x60, 0x06, 0x01, 0x00]);
    }

    assert_eq!(
        dev.exchange_apdu(&[0x00, 0xa4, 0x04, 0x00]),
        Err(Error::Hal)
    );

    std::mem::forget(dev);
    unsafe {
        libc::close(dev_fd);
        libc::close(ctl);
    }
}

#[test]
fn read_binary_bounds_core_conn_credits_flood() {
    let (dev_fd, ctl) = socket_pair();
    let mut dev = device_with(dev_fd, State::Present, true);
    for _ in 0..=MAX_CREDIT_NOTIFICATIONS + 2 {
        write_bytes(ctl, &[0x60, 0x06, 0x01, 0x00]);
    }

    assert_eq!(dev.read_binary(20), Err(Error::Hal));

    std::mem::forget(dev);
    unsafe {
        libc::close(dev_fd);
        libc::close(ctl);
    }
}

struct FakeChip {
    params: std::collections::BTreeMap<u16, Vec<u8>>,
    transitions: std::collections::BTreeMap<(u8, u8), Vec<u8>>,
    persist_writes: bool,
    fail_get_param: Option<u16>,
    fail_get_transition: Option<(u8, u8)>,
    drop_transition_reply: bool,
}

impl FakeChip {
    fn matching(lpcd: bool) -> Self {
        let mut params = std::collections::BTreeMap::new();
        for p in codec::INIT_PARAMS {
            let v = if p.id == codec::PARAM_TAG_DETECTOR_CFG {
                vec![u8::from(lpcd)]
            } else {
                p.value.to_vec()
            };
            params.insert(p.id, v);
        }
        let mut transitions = std::collections::BTreeMap::new();
        for t in codec::RF_TRANSITIONS {
            transitions.insert((t.id, t.offset), t.value.to_vec());
        }
        FakeChip {
            params,
            transitions,
            persist_writes: true,
            fail_get_param: None,
            fail_get_transition: None,
            drop_transition_reply: false,
        }
    }
}

fn spawn_fake_chip(ctl: c_int, mut chip: FakeChip) -> std::thread::JoinHandle<Vec<Vec<u8>>> {
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;

        let mut stream = unsafe { UnixStream::from_raw_fd(ctl) };
        let mut set_config_cmds: Vec<Vec<u8>> = Vec::new();
        let mut hdr = [0u8; 3];
        while stream.read_exact(&mut hdr).is_ok() {
            let mut payload = vec![0u8; hdr[2] as usize];
            if !payload.is_empty() && stream.read_exact(&mut payload).is_err() {
                break;
            }
            let mut cmd = Vec::with_capacity(3 + payload.len());
            cmd.extend_from_slice(&hdr);
            cmd.extend_from_slice(&payload);

            let resp: Option<Vec<u8>> = match (hdr[0], hdr[1]) {
                (0x20, codec::CORE_RESET) => {
                    Some(vec![0x40, codec::CORE_RESET, 0x03, 0x00, 0x10, 0x01])
                }
                (0x20, codec::CORE_INIT) => Some(vec![0x40, codec::CORE_INIT, 0x01, 0x00]),
                (0x2F, codec::PROP_ACT) => Some(vec![0x4F, codec::PROP_ACT, 0x01, 0x00]),
                (0x2F, codec::PROP_SET_POWER_MODE) => {
                    Some(vec![0x4F, codec::PROP_SET_POWER_MODE, 0x01, 0x00])
                }
                (0x21, 0x00) => Some(vec![0x41, 0x00, 0x01, 0x00]),
                (0x21, codec::RF_DEACTIVATE) => Some(vec![
                    0x41,
                    codec::RF_DEACTIVATE,
                    0x01,
                    codec::STATUS_SEMANTIC_ERROR,
                ]),
                (0x21, codec::RF_DISCOVER) => Some(vec![0x41, codec::RF_DISCOVER, 0x01, 0x00]),
                (0x20, codec::CORE_GET_CONFIG) => {
                    let id = u16::from_be_bytes([payload[1], payload[2]]);
                    if chip.fail_get_param == Some(id) {
                        Some(vec![0x40, codec::CORE_GET_CONFIG, 0x02, 0x03, 0x00])
                    } else if let Some(val) = chip.params.get(&id) {
                        let mut r = vec![
                            0x40,
                            codec::CORE_GET_CONFIG,
                            (5 + val.len()) as u8,
                            0x00,
                            0x01,
                            (id >> 8) as u8,
                            (id & 0xFF) as u8,
                            val.len() as u8,
                        ];
                        r.extend_from_slice(val);
                        Some(r)
                    } else {
                        Some(vec![0x40, codec::CORE_GET_CONFIG, 0x02, 0x03, 0x00])
                    }
                }
                (0x2F, codec::PROP_RF_GET_TRANSITION) => {
                    if chip.drop_transition_reply {
                        None
                    } else {
                        let key = (payload[0], payload[1]);
                        if chip.fail_get_transition == Some(key) {
                            Some(vec![0x4F, codec::PROP_RF_GET_TRANSITION, 0x01, 0x03])
                        } else if let Some(val) = chip.transitions.get(&key) {
                            let mut r = vec![
                                0x4F,
                                codec::PROP_RF_GET_TRANSITION,
                                (2 + val.len()) as u8,
                                0x00,
                                val.len() as u8,
                            ];
                            r.extend_from_slice(val);
                            Some(r)
                        } else {
                            Some(vec![0x4F, codec::PROP_RF_GET_TRANSITION, 0x01, 0x03])
                        }
                    }
                }
                (0x20, codec::CORE_SET_CONFIG) => {
                    set_config_cmds.push(cmd.clone());
                    if chip.persist_writes && !payload.is_empty() {
                        let count = payload[0] as usize;
                        let mut i = 1usize;
                        for _ in 0..count {
                            if i >= payload.len() {
                                break;
                            }
                            if payload[i] == 0xA0 && i + 2 < payload.len() {
                                let id = u16::from_be_bytes([payload[i], payload[i + 1]]);
                                let len = payload[i + 2] as usize;
                                let val = &payload[i + 3..i + 3 + len];
                                if id == 0xA00D && len >= 2 {
                                    chip.transitions.insert((val[0], val[1]), val[2..].to_vec());
                                } else {
                                    chip.params.insert(id, val.to_vec());
                                }
                                i += 3 + len;
                            } else if i + 1 < payload.len() {
                                let len = payload[i + 1] as usize;
                                i += 2 + len;
                            } else {
                                break;
                            }
                        }
                    }
                    Some(vec![0x40, codec::CORE_SET_CONFIG, 0x02, 0x00, 0x00])
                }
                _ => Some(vec![hdr[0] | 0x40, hdr[1], 0x01, 0x00]),
            };

            if let Some(r) = resp {
                if stream.write_all(&r).is_err() {
                    break;
                }
            }
        }
        set_config_cmds
    })
}

fn test_pn7150(dev_fd: c_int) -> Pn7150 {
    let owned = unsafe { OwnedFd::from_raw_fd(dev_fd) };
    let mut dev = Pn7150::from_owned_fd(owned);
    dev.skip_power_ioctl = true;
    dev
}

#[test]
fn initialize_sends_zero_set_config_when_chip_matches() {
    let (dev_fd, ctl) = socket_pair();
    let chip = spawn_fake_chip(ctl, FakeChip::matching(false));
    let mut dev = test_pn7150(dev_fd);
    dev.set_lpcd(false);

    assert_eq!(dev.initialize(), Ok(()));
    assert_eq!(dev.param_writes_used(), 0);
    drop(dev);

    let writes = chip.join().unwrap();
    assert!(writes.is_empty(), "unexpected EEPROM writes: {writes:?}");
}

#[test]
fn initialize_never_writes_eeprom_on_read_error_or_timeout() {
    let (dev_fd, ctl) = socket_pair();
    let mut c = FakeChip::matching(true);
    c.fail_get_param = Some(0xA003);
    let chip = spawn_fake_chip(ctl, c);
    let mut dev = test_pn7150(dev_fd);
    assert_eq!(dev.initialize(), Err(Error::Hal));
    assert_eq!(dev.param_writes_used(), 0);
    drop(dev);
    assert!(chip.join().unwrap().is_empty());

    let (dev_fd, ctl) = socket_pair();
    let mut c = FakeChip::matching(true);
    let t0 = &codec::RF_TRANSITIONS[0];
    c.fail_get_transition = Some((t0.id, t0.offset));
    let chip = spawn_fake_chip(ctl, c);
    let mut dev = test_pn7150(dev_fd);
    assert_eq!(dev.initialize(), Err(Error::Hal));
    assert_eq!(dev.param_writes_used(), 0);
    drop(dev);
    assert!(chip.join().unwrap().is_empty());

    let (dev_fd, ctl) = socket_pair();
    let mut c = FakeChip::matching(true);
    c.drop_transition_reply = true;
    let chip = spawn_fake_chip(ctl, c);
    let mut dev = test_pn7150(dev_fd);
    assert_eq!(dev.initialize(), Err(Error::Timeout));
    assert_eq!(dev.param_writes_used(), 0);
    drop(dev);
    assert!(chip.join().unwrap().is_empty());
}

#[test]
fn initialize_writes_only_mismatched_entries_and_rechecks_after_reset() {
    let (dev_fd, ctl) = socket_pair();
    let mut c = FakeChip::matching(true);
    c.params.insert(0xA040, vec![0x00]);
    let target = &codec::RF_TRANSITIONS[3];
    c.transitions
        .insert((target.id, target.offset), vec![0x00; target.value.len()]);
    let chip = spawn_fake_chip(ctl, c);

    let mut dev = test_pn7150(dev_fd);
    assert_eq!(dev.initialize(), Ok(()));
    assert_eq!(dev.param_writes_used(), 1);
    drop(dev);

    let writes = chip.join().unwrap();
    assert_eq!(writes.len(), 2);
    assert_eq!(writes[0], codec::build_set_config_cmd(0xA040, &[0x01]));
    assert_eq!(writes[1], codec::build_rf_transitions_cmd_for(&[target]));
}

#[test]
fn initialize_caps_eeprom_writes_on_persistent_mismatch() {
    let (dev_fd, ctl) = socket_pair();
    let mut c = FakeChip::matching(true);
    c.params.insert(0xA003, vec![0xFF]);
    c.persist_writes = false;
    let chip = spawn_fake_chip(ctl, c);

    let mut dev = test_pn7150(dev_fd);
    dev.set_param_write_tries(2);
    assert_eq!(dev.initialize(), Err(Error::Hal));
    assert_eq!(dev.param_writes_used(), 2);

    dev.deinitialize();
    assert_eq!(dev.initialize(), Err(Error::Hal));
    assert_eq!(dev.param_writes_used(), 2);
    drop(dev);

    let writes = chip.join().unwrap();
    assert_eq!(writes.len(), 2);
}

#[test]
fn start_discovery_caches_total_duration() {
    let (dev_fd, ctl) = socket_pair();
    let chip = spawn_fake_chip(ctl, FakeChip::matching(false));
    let mut dev = test_pn7150(dev_fd);
    dev.set_lpcd(false);

    assert_eq!(dev.initialize(), Ok(()));
    assert_eq!(dev.start_discovery(100), Ok(()));
    assert_eq!(dev.start_discovery(100), Ok(()));
    assert_eq!(dev.start_discovery(100), Ok(()));
    assert_eq!(dev.start_discovery(2500), Ok(()));
    assert_eq!(dev.start_discovery(2500), Ok(()));
    drop(dev);

    let writes = chip.join().unwrap();
    assert_eq!(
        writes,
        vec![
            codec::build_set_total_duration_cmd(100),
            codec::build_set_total_duration_cmd(2500),
        ]
    );
}

#[test]
fn detect_tags_multi_tag_returns_immediately_without_activation_timeout() {
    let (dev_fd, ctl) = socket_pair();
    let mut dev = device_with(dev_fd, State::Discovering, false);
    // Two NFC-A RF_DISCOVER_NTF frames: first with more=0x02, second with last=0x00.
    // Payload: [id, proto=T2T(2), tech=NFC-A(0), param_len=9, sens_res(2), uid_len=4, uid(4), sel_res_len=1, sel_res=0, ntf_type]
    let ntf1 = [
        0x61,
        codec::RF_DISCOVER,
        14,
        0x01,
        0x02,
        codec::RF_TECH_NFCA_PASSIVE_POLL,
        9,
        0x44,
        0x00,
        4,
        0x11,
        0x22,
        0x33,
        0x44,
        1,
        0x00,
        0x02,
    ];
    let ntf2 = [
        0x61,
        codec::RF_DISCOVER,
        14,
        0x02,
        0x02,
        codec::RF_TECH_NFCA_PASSIVE_POLL,
        9,
        0x44,
        0x00,
        4,
        0x55,
        0x66,
        0x77,
        0x88,
        1,
        0x00,
        0x00,
    ];
    write_bytes(ctl, &ntf1);
    assert_eq!(dev.detect_tags(), Ok(Vec::new()));

    write_bytes(ctl, &ntf2);
    let started = Instant::now();
    assert_eq!(dev.detect_tags(), Err(Error::MultipleTags));
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "multi-tag detect_tags must not block waiting for RF_INTF_ACTIVATED_NTF (took {:?})",
        started.elapsed()
    );

    std::mem::forget(dev);
    unsafe {
        libc::close(dev_fd);
        libc::close(ctl);
    }
}
