use super::*;

/// A pipe standing in for the i²c descriptor: `write_reg` writes `(reg,
/// value)` pairs, which the test reads back.
fn pipe_led() -> (Lp5562Led, libc::c_int) {
    let mut fds = [0i32; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let (read_fd, write_fd) = (fds[0], fds[1]);
    let inner = Lp5562Inner {
        fd: write_fd,
        restore: COLOR_GREEN,
    };
    (
        Lp5562Led {
            inner: Some(Arc::new(Mutex::new(inner))),
            blink: None,
        },
        read_fd,
    )
}

/// Read `(reg, value)` pairs until a colour frame completes (apply-config
/// writes the PWM registers 0x02/0x03/0x04 last), and return its
/// `(amber, green, red)`.
fn next_color_frame(read_fd: libc::c_int) -> (u8, u8, u8) {
    let mut seen: Vec<(u8, u8)> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let mut pair = [0u8; 2];
        let mut got = 0;
        while got < 2 {
            let n = unsafe {
                libc::read(
                    read_fd,
                    pair[got..].as_mut_ptr() as *mut libc::c_void,
                    2 - got,
                )
            };
            assert!(n > 0, "LP5562 register stream ended early");
            got += n as usize;
        }
        seen.push((pair[0], pair[1]));
        let n = seen.len();
        if n >= 3
            && seen[n - 3].0 == REG_PWM_BASE
            && seen[n - 2].0 == REG_PWM_BASE + 1
            && seen[n - 1].0 == REG_PWM_BASE + 2
        {
            return (seen[n - 3].1, seen[n - 2].1, seen[n - 1].1);
        }
    }
    panic!("no complete colour frame was written");
}

/// Blinking must show the colour that was set before it (`restore` tracks the
/// preceding `set_rgb`).
#[test]
fn blink_shows_the_colour_that_was_set() {
    let (mut led, read_fd) = pipe_led();
    led.set_rgb(Rgb::Red);
    assert_eq!(next_color_frame(read_fd), (0, 0, 255), "set itself is red");

    led.start_blink(1);
    let frame = next_color_frame(read_fd);
    led.stop_blink();
    unsafe { libc::close(read_fd) };
    assert_eq!(
        frame,
        (0, 0, 255),
        "blink must show the colour set before StartBlink"
    );
}

/// Positive control: with no colour set, a blink defaults to green. Runs the
/// same mechanism as the test above, so it shows that test is not vacuous.
#[test]
fn blink_defaults_to_green_before_any_colour_is_set() {
    let (mut led, read_fd) = pipe_led();
    led.start_blink(1);
    let frame = next_color_frame(read_fd);
    led.stop_blink();
    unsafe { libc::close(read_fd) };
    assert_eq!(frame, (0, 255, 0));
}

#[test]
fn an_idle_loop_sleeps_at_least_500_ms() {
    // Reader down, nothing armed: sleep up to the 500 ms idle cap.
    assert_eq!(sleep_budget(None, 1_000, false), 500);
    assert_eq!(sleep_budget(Some(60_000), 1_000, false), 500);
    // Reader up: the presence probe is the real 100 ms cadence.
    assert_eq!(sleep_budget(None, 1_000, true), 100);
    // LED/auth timers still fire on time.
    assert_eq!(sleep_budget(Some(1_030), 1_000, true), 30);
    assert_eq!(sleep_budget(Some(900), 1_000, false), 1);
}
