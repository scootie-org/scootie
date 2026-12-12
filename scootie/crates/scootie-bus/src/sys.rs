//! Shared OS helpers for scootie services: shutdown signal handlers,
//! monotonic/boottime clocks, and bounded `chronyc tracking` parsing/execution.

use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

static SHUTDOWN_FLAG: AtomicPtr<AtomicBool> = AtomicPtr::new(std::ptr::null_mut());

extern "C" fn on_shutdown_signal(_: libc::c_int) {
    let ptr = SHUTDOWN_FLAG.load(Ordering::Acquire);
    if !ptr.is_null() {
        // SAFETY: `install_shutdown_handlers` only ever stores `&'static AtomicBool`
        // pointers; atomic load + atomic store are async-signal-safe.
        unsafe { &*ptr }.store(true, Ordering::SeqCst);
    }
}

/// Install `SIGTERM` and `SIGINT` handlers that set `flag` to `true`
/// (`Ordering::SeqCst`).
///
/// Returns `true` when both handlers were accepted by the kernel (`!= SIG_ERR`).
/// The handler performs only an atomic pointer load and an atomic boolean store,
/// keeping it strictly async-signal-safe.
pub fn install_shutdown_handlers(flag: &'static AtomicBool) -> bool {
    SHUTDOWN_FLAG.store(
        flag as *const AtomicBool as *mut AtomicBool,
        Ordering::Release,
    );
    let handler = on_shutdown_signal as *const () as libc::sighandler_t;
    // SAFETY: `on_shutdown_signal` is an `extern "C"` async-signal-safe handler
    // writing only to a `'static AtomicBool`.
    unsafe {
        let term = libc::signal(libc::SIGTERM, handler) != libc::SIG_ERR;
        let int = libc::signal(libc::SIGINT, handler) != libc::SIG_ERR;
        term && int
    }
}

fn clock_ms(clock_id: libc::clockid_t) -> Option<u64> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `clock_gettime` writes one `timespec` through a valid pointer.
    if unsafe { libc::clock_gettime(clock_id, &mut ts) } != 0 {
        return None;
    }
    let secs = u64::try_from(ts.tv_sec).ok()?;
    let nsecs = u64::try_from(ts.tv_nsec).ok()?;
    Some(secs.saturating_mul(1_000).saturating_add(nsecs / 1_000_000))
}

/// Suspend-inclusive `CLOCK_BOOTTIME` in milliseconds, or `None` if unavailable.
pub fn try_boottime_ms() -> Option<u64> {
    clock_ms(libc::CLOCK_BOOTTIME)
}

/// Suspend-inclusive `CLOCK_BOOTTIME` in milliseconds.
///
/// # Panics
/// Panics with `"CLOCK_BOOTTIME unavailable"` if `clock_gettime` fails.
pub fn boottime_ms() -> u64 {
    try_boottime_ms().expect("CLOCK_BOOTTIME unavailable")
}

/// `CLOCK_MONOTONIC` in milliseconds, or `None` if unavailable.
pub fn try_monotonic_ms() -> Option<u64> {
    clock_ms(libc::CLOCK_MONOTONIC)
}

/// `CLOCK_MONOTONIC` in milliseconds.
///
/// # Panics
/// Panics with `"CLOCK_MONOTONIC unavailable"` if `clock_gettime` fails.
pub fn monotonic_ms() -> u64 {
    try_monotonic_ms().expect("CLOCK_MONOTONIC unavailable")
}

/// `chronyc tracking` execution and NTP-trust parsing helpers.
pub mod chrony {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    /// Extract the `Reference ID` (first whitespace-delimited token) and
    /// `Leap status` fields from `chronyc tracking` output.
    pub fn parse_tracking(out: &str) -> (String, String) {
        let mut ref_id = String::new();
        let mut leap = String::new();
        for line in out.lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            match key.trim() {
                "Reference ID" => {
                    ref_id = value.split_whitespace().next().unwrap_or("").to_string();
                }
                "Leap status" => leap = value.trim().to_string(),
                _ => {}
            }
        }
        (ref_id, leap)
    }

    /// Whether a chrony reference ID is a local pseudo-source (empty, dotted
    /// IPv4 loopback `127.0.0.0/8` or unspecified `0.0.0.0`, or `<=8`-char hex
    /// `7f...` / `00000000`) rather than a real external reference. A bare
    /// hostname is treated as real.
    pub fn is_pseudo_ref_id(ref_id: &str) -> bool {
        let ref_id = ref_id.trim();
        if ref_id.is_empty() {
            return true;
        }
        let ip: Option<[u8; 4]> = if ref_id.contains('.') {
            parse_ipv4(ref_id)
        } else if ref_id.len() <= 8 {
            u32::from_str_radix(ref_id, 16)
                .ok()
                .map(|v| v.to_be_bytes())
        } else {
            None
        };
        match ip {
            // chrony prints IPv4 reference IDs as hex; an unknown token (hostname)
            // is a real source.
            None => false,
            Some([127, _, _, _]) => true,
            Some([0, 0, 0, 0]) => true,
            Some(_) => false,
        }
    }

    fn parse_ipv4(s: &str) -> Option<[u8; 4]> {
        let mut out = [0u8; 4];
        let mut parts = 0;
        for part in s.split('.') {
            if parts == 4 || part.is_empty() || part.len() > 3 {
                return None;
            }
            out[parts] = part.parse::<u8>().ok()?;
            parts += 1;
        }
        (parts == 4).then_some(out)
    }

    /// `true` when `chronyc tracking` reports `Leap status: Normal` with a real
    /// external reference.
    pub fn ntp_synced(tracking: &str) -> bool {
        let (ref_id, leap) = parse_tracking(tracking);
        leap == "Normal" && !is_pseudo_ref_id(&ref_id)
    }

    /// Run `<cmd> tracking` with a hard `timeout`. Polls `try_wait` in 15 ms
    /// intervals, killing and reaping the child both on timeout and on
    /// `try_wait` error.
    pub fn run_tracking(cmd: &str, timeout: Duration) -> Result<String, String> {
        let mut child = Command::new(cmd)
            .arg("tracking")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("spawning {cmd} tracking: {e}"))?;

        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(format!(
                            "{cmd} tracking timed out after {} ms",
                            timeout.as_millis()
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(15));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("{cmd} tracking wait failed: {e}"));
                }
            }
        };

        if !status.success() {
            return Err(format!("{cmd} tracking exited with {status}"));
        }

        let mut buf = Vec::new();
        if let Some(mut stdout) = child.stdout.take() {
            stdout
                .read_to_end(&mut buf)
                .map_err(|e| format!("reading {cmd} tracking stdout: {e}"))?;
        }
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn boottime_and_monotonic_clocks_are_available_and_non_decreasing() {
        let b1 = boottime_ms();
        let m1 = monotonic_ms();
        assert!(try_boottime_ms().is_some());
        assert!(try_monotonic_ms().is_some());
        std::thread::sleep(Duration::from_millis(5));
        let b2 = boottime_ms();
        let m2 = monotonic_ms();
        assert!(b2 >= b1, "boottime went backwards: {b1} -> {b2}");
        assert!(m2 >= m1, "monotonic went backwards: {m1} -> {m2}");
    }

    #[test]
    fn chrony_parse_tracking_extracts_ref_id_and_leap_status() {
        let sample = "\
Reference ID    : C0A80001 (ntp.example.org)
Stratum         : 2
Leap status     : Normal
";
        let (ref_id, leap) = chrony::parse_tracking(sample);
        assert_eq!(ref_id, "C0A80001");
        assert_eq!(leap, "Normal");

        let (empty_ref, empty_leap) = chrony::parse_tracking("unrelated line\n");
        assert_eq!(empty_ref, "");
        assert_eq!(empty_leap, "");
    }

    #[test]
    fn chrony_is_pseudo_ref_id_rejects_local_and_unspecified_refs() {
        for pseudo in [
            "",
            "   ",
            "127.0.0.1",
            "127.127.1.1",
            "0.0.0.0",
            "7F7F0101",
            "7f7f0101",
            "7f000001",
            "7F000001",
            "00000000",
            "0",
        ] {
            assert!(
                chrony::is_pseudo_ref_id(pseudo),
                "expected {pseudo:?} to be rejected as pseudo ref id"
            );
        }

        for real in [
            "C0A80001",
            "c0a80001",
            "192.168.0.1",
            "10.0.0.1",
            "ntp.example",
        ] {
            assert!(
                !chrony::is_pseudo_ref_id(real),
                "expected {real:?} to be accepted as real ref id"
            );
        }
    }

    #[test]
    fn chrony_ntp_synced_requires_normal_leap_and_real_reference() {
        let mk = |ref_id: &str, leap: &str| {
            format!("Reference ID    : {ref_id}\nLeap status     : {leap}\n")
        };
        assert!(chrony::ntp_synced(&mk("C0A80001 (ntp.example)", "Normal")));
        assert!(chrony::ntp_synced(&mk("192.168.1.1", "Normal")));
        assert!(chrony::ntp_synced(&mk("ntp.example", "Normal")));
        assert!(!chrony::ntp_synced(&mk("C0A80001", "Not synchronised")));
        assert!(!chrony::ntp_synced(&mk("7f7f0101", "Normal")));
        assert!(!chrony::ntp_synced(&mk("00000000", "Normal")));
        assert!(!chrony::ntp_synced(&mk("0.0.0.0", "Normal")));
        assert!(!chrony::ntp_synced(&mk("127.127.1.1", "Normal")));
        assert!(!chrony::ntp_synced(&mk("", "Normal")));
    }

    #[test]
    fn chrony_run_tracking_handles_success_timeout_and_failure() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("scootie-sys-chrony-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let fast = dir.join("fast-chronyc");
        std::fs::write(
            &fast,
            "#!/bin/sh\necho 'Reference ID    : C0A80001 (ntp.example)'\necho 'Leap status     : Normal'\n",
        )
        .unwrap();
        std::fs::set_permissions(&fast, std::fs::Permissions::from_mode(0o755)).unwrap();

        let out = chrony::run_tracking(fast.to_str().unwrap(), Duration::from_secs(2))
            .expect("fast script should succeed");
        assert!(chrony::ntp_synced(&out), "unexpected output: {out:?}");

        let slow = dir.join("slow-chronyc");
        std::fs::write(&slow, "#!/bin/sh\nsleep 10\n").unwrap();
        std::fs::set_permissions(&slow, std::fs::Permissions::from_mode(0o755)).unwrap();

        let started = std::time::Instant::now();
        let err = chrony::run_tracking(slow.to_str().unwrap(), Duration::from_millis(80))
            .expect_err("slow script must time out");
        assert!(err.contains("timed out"), "unexpected error: {err}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "timeout took too long: {:?}",
            started.elapsed()
        );

        let err = chrony::run_tracking("/nonexistent/scootie-chronyc", Duration::from_millis(100))
            .expect_err("missing binary must error");
        assert!(err.contains("spawning"), "unexpected error: {err}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
