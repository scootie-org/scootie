use super::*;

fn parse(args: &[&str]) -> Command {
    let argv: Vec<String> = std::iter::once("scootie-battery")
        .chain(args.iter().copied())
        .map(str::to_string)
        .collect();
    parse_args(&argv)
}

fn run_options(args: &[&str]) -> RunOptions {
    match parse(args) {
        Command::Run(o) => o,
        _ => panic!("expected a run command"),
    }
}

#[test]
fn default_slot_one_is_inactive_and_disabled() {
    let readers = build_readers(&run_options(&[]));
    assert_eq!(readers.len(), 2);
    assert_eq!(readers[0].index, 0);
    assert_eq!(readers[0].role, Role::Active);
    assert!(readers[0].enabled);
    assert_eq!(readers[1].index, 1);
    assert_eq!(readers[1].role, Role::Inactive);
    assert!(!readers[1].enabled, "inactive readers start disabled");
}

#[test]
fn battery1_active_flag_activates_slot_one() {
    let readers = build_readers(&run_options(&["--battery1-active"]));
    assert_eq!(readers.len(), 2);
    assert_eq!(readers[1].role, Role::Active);
    assert!(readers[1].enabled);
}

#[test]
fn disable_battery1_drops_the_slot() {
    let readers = build_readers(&run_options(&["--disable-battery1"]));
    assert_eq!(readers.len(), 1);
    assert_eq!(readers[0].index, 0);
    assert_eq!(readers[0].role, Role::Active);
}

#[test]
fn disable_wins_over_battery1_active() {
    let readers = build_readers(&run_options(&["--battery1-active", "--disable-battery1"]));
    assert_eq!(readers.len(), 1, "disable-battery1 wins");
}

#[test]
fn boolean_flags_accept_inline_values() {
    assert!(run_options(&["--battery1-active=true"]).battery1_active);
    assert!(!run_options(&["--battery1-active=false"]).battery1_active);
    assert!(run_options(&["--disable-battery1=true"]).disable_battery1);
    assert!(!run_options(&[]).disable_battery1);
    assert!(run_options(&["--debug"]).debug);
    assert!(run_options(&["-debug"]).debug);
    assert!(!run_options(&["--debug=false"]).debug);
    assert!(!run_options(&[]).debug);
}

#[test]
fn flags_do_not_disturb_the_socket_argument() {
    let o = run_options(&["--battery1-active", "--socket", "/tmp/bus.sock"]);
    assert_eq!(o.socket, "/tmp/bus.sock");
    assert!(o.battery1_active);
}

#[test]
fn service_without_an_active_reader_is_refused() {
    let svc = Service::with_readers(
        ServiceConfig::default(),
        vec![Reader::new(0, Role::Inactive, false, 0)],
    );
    assert!(svc.validate().is_err());
}

// -- the PN7150 adapter over a real descriptor -------------------------
//
// A socket pair stands in for `/dev/pn5xx_i2c*`: the adapter owns one end
// exactly as it owns the character device, so the production transfer and
// framing paths run unmodified against scripted NCI frames.

fn socket_pair() -> (libc::c_int, libc::c_int) {
    let mut fds = [0i32; 2];
    let rc = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };
    assert_eq!(rc, 0);
    (fds[0], fds[1])
}

fn write_bytes(fd: libc::c_int, bytes: &[u8]) {
    let n = unsafe { libc::write(fd, bytes.as_ptr() as *const libc::c_void, bytes.len()) };
    assert_eq!(n, bytes.len() as isize, "short write to fake controller");
}

fn read_bytes(fd: libc::c_int, n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    let got = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, n) };
    assert_eq!(got, n as isize, "short read of the reader's request");
    buf
}

/// `RF_INTF_ACTIVATED_NTF` for a T2T tag with UID `11 22 33 44`: the bin
/// adapter reaches `Present` through the ordinary `detect_tags` path.
const RX_ACTIVATED_T2T: [u8; 17] = [
    0x61, 0x05, 0x0e, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x04, 0x11, 0x22, 0x33,
    0x44,
];

/// The captured STATUS0 block (16 data bytes) plus its trailing NCI status.
const RX_STATUS0: [u8; 17] = [
    0xa0, 0xc7, 0xd8, 0xff, 0x02, 0x1c, 0x2c, 0x35, 0xe8, 0x80, 0x00, 0x00, 0x1e, 0x1e, 0x64, 0x00,
    0x00,
];

/// An adapter with slot 0 bound to `fd` and the tag already activated.
fn adapter_with_activated_tag(fd: libc::c_int, peer: libc::c_int) -> Pn7150 {
    use std::os::fd::{FromRawFd, OwnedFd};
    let mut adapter = Pn7150::new();
    // SAFETY: `fd` is a freshly created socketpair descriptor whose ownership
    // transfers into `Pn7150`.
    adapter.devs[0] = Some(ReaderDev::from_owned_fd(unsafe {
        OwnedFd::from_raw_fd(fd)
    }));
    write_bytes(peer, &RX_ACTIVATED_T2T);
    assert_eq!(
        adapter.detect_tags(0).expect("activation notification"),
        vec![Tag {
            uid: vec![0x11, 0x22, 0x33, 0x44],
            t2t: true,
        }]
    );
    adapter
}

#[test]
fn read_binary_returns_the_decoded_status0() {
    let (fd, peer) = socket_pair();
    let mut adapter = adapter_with_activated_tag(fd, peer);
    write_bytes(peer, &[0x00, 0x00, RX_STATUS0.len() as u8]);
    write_bytes(peer, &RX_STATUS0);

    let got = adapter.read_binary(0, 0).expect("STATUS0 read");
    assert_eq!(got, RX_STATUS0[..16].to_vec());
    // T2T READ: `0x30`, block (address / 4) in the DATA packet.
    assert_eq!(read_bytes(peer, 5), vec![0x00, 0x00, 0x02, 0x30, 0x00]);

    unsafe { libc::close(peer) };
}

#[test]
fn write_binary_puts_the_exact_command_on_the_wire() {
    let (fd, peer) = socket_pair();
    let mut adapter = adapter_with_activated_tag(fd, peer);
    // A T2T WRITE is acknowledged by `0x0a` plus the trailing status.
    write_bytes(peer, &[0x00, 0x00, 0x02, 0x0a, 0x00]);

    adapter
        .write_binary(0, 4, &[0xde, 0xad, 0xbe, 0xef])
        .expect("write ack");
    assert_eq!(
        read_bytes(peer, 9),
        vec![0x00, 0x00, 0x06, 0xa2, 0x01, 0xde, 0xad, 0xbe, 0xef]
    );

    unsafe { libc::close(peer) };
}

#[test]
fn map_err_covers_every_reader_error() {
    for (pn, want) in [
        (PnError::Hal, NfcError::Hal),
        (PnError::Timeout, NfcError::Hal),
        (PnError::Transient, NfcError::Transient),
        (PnError::ArbiterBusy, NfcError::ArbiterBusy),
        (PnError::TagDeparted, NfcError::TagDeparted),
        (PnError::MultipleTags, NfcError::MultipleTags),
    ] {
        assert_eq!(map_err(pn), want, "map_err({pn:?})");
    }
}

#[test]
fn initialize_on_a_non_ioctl_descriptor_is_a_hal_error() {
    use std::os::fd::{FromRawFd, OwnedFd};
    let (fd, peer) = socket_pair();
    let mut adapter = Pn7150::new();
    // SAFETY: `fd` is a freshly created socketpair descriptor whose ownership
    // transfers into `Pn7150`.
    adapter.devs[0] = Some(ReaderDev::from_owned_fd(unsafe {
        OwnedFd::from_raw_fd(fd)
    }));

    // The vendor power ioctl cannot run on a socket: a wedged reader.
    assert_eq!(adapter.initialize(0), Err(NfcError::Hal));

    unsafe { libc::close(peer) };
}

#[test]
fn deinitialize_on_an_unopened_slot_is_ok() {
    let mut adapter = Pn7150::new();
    assert_eq!(adapter.deinitialize(0), Ok(()));
    assert_eq!(adapter.deinitialize(1), Ok(()));
}

#[test]
fn missing_device_path_is_a_hal_error() {
    // `open` is what `initialize` uses; a path that cannot exist becomes
    // the adapter's HAL error rather than a panic or a timeout.
    let err = match ReaderDev::open("/nonexistent/scootie-pn7150-test") {
        Ok(_) => panic!("a path that cannot exist was opened"),
        Err(e) => e,
    };
    assert_eq!(map_err(err), NfcError::Hal);
}

#[test]
fn idle_loop_rests_until_the_next_deadline() {
    // Inputs arrive by subscription, so with no timer armed the worker may
    // rest for the liveness cap instead of re-reading the bus.
    assert_eq!(sleep_budget(None, 1_000, LIVENESS_CAP_MS), LIVENESS_CAP_MS);
    // A far timer wakes at its own deadline, not at a poll cadence.
    assert_eq!(sleep_budget(Some(40_000), 1_000, LIVENESS_CAP_MS), 39_000);
    // A nearer timer wakes sooner, and a due timer does not spin.
    assert_eq!(sleep_budget(Some(1_120), 1_000, LIVENESS_CAP_MS), 120);
    assert_eq!(sleep_budget(Some(900), 1_000, LIVENESS_CAP_MS), 1);
    // A stale interlock publication shortens the cap to a bus-prompt beat.
    assert_eq!(sleep_budget(Some(40_000), 1_000, 250), 250);
}

#[test]
fn watchdog_survives_suspend_boottime_jump_and_detects_resume() {
    // Start at boot=10_000, mono=10_000 (offset 0). Worker schedules a 30 s
    // sleep on monotonic time -> next_wake = 30_000.
    let mut wd = WatchdogState::new(10_000, 10_000);
    let wakes = [30_000];

    // Normal tick 5 s later: neither resumed nor stalled.
    let s1 = wd.check(15_000, 15_000, &wakes);
    assert_eq!(
        s1,
        WatchdogStep {
            resumed_from_suspend: false,
            stalled: false,
        }
    );

    // System suspends for 3 hours: CLOCK_BOOTTIME jumps by 10_800_000 ms while
    // CLOCK_MONOTONIC advances by only 500 ms. Watchdog must signal resume to
    // wake workers and must NOT treat the boottime jump as a stall.
    let s2 = wd.check(10_815_500, 15_500, &wakes);
    assert_eq!(
        s2,
        WatchdogStep {
            resumed_from_suspend: true,
            stalled: false,
        }
    );

    // Subsequent tick at the same offset does not re-trigger resume.
    let s3 = wd.check(10_820_500, 20_500, &wakes);
    assert_eq!(
        s3,
        WatchdogStep {
            resumed_from_suspend: false,
            stalled: false,
        }
    );

    // If the worker actually stalls on CLOCK_MONOTONIC past wake + LIVENESS_CAP_MS
    // for a full LIVENESS_CAP_MS of watchdog intervals, the watchdog trips.
    let mut mono = 10_000 + 30_000 + LIVENESS_CAP_MS + 1;
    let mut boot = 10_800_000 + mono;
    let ticks = (LIVENESS_CAP_MS / WATCHDOG_INTERVAL_MS) as usize;
    for i in 0..ticks {
        let step = wd.check(boot, mono, &wakes);
        assert!(!step.resumed_from_suspend);
        assert_eq!(step.stalled, i + 1 == ticks);
        mono += WATCHDOG_INTERVAL_MS;
        boot += WATCHDOG_INTERVAL_MS;
    }
}
