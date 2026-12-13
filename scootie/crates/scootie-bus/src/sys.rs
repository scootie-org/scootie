//! Shared OS helpers for scootie services: shutdown signal handlers,
//! `eventfd`/`StopHandle`, Linux `epoll`/`poll` wrappers, and monotonic/boottime
//! clocks.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

static SHUTDOWN_FLAG: AtomicPtr<AtomicBool> = AtomicPtr::new(std::ptr::null_mut());
static SHUTDOWN_FD: AtomicI32 = AtomicI32::new(-1);
static SHUTDOWN_STOPPED: AtomicPtr<AtomicBool> = AtomicPtr::new(std::ptr::null_mut());
/// Counts signal handlers currently accessing `SHUTDOWN_STOPPED` /
/// `SHUTDOWN_FD`. `ShutdownFdGuard::drop` disarms both and waits until this
/// reaches zero before dropping its `StopHandle` (which owns `Arc<StopInner>`
/// and the fd), closing the teardown-vs-signal race without leaking descriptors.
static SIGNAL_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

extern "C" fn on_shutdown_signal(_: libc::c_int) {
    // SAFETY: `__errno_location` returns the current thread's `errno` pointer;
    // preserving it ensures `write(2)` never clobbers an interrupted syscall's errno.
    let saved_errno = unsafe { *libc::__errno_location() };
    let ptr = SHUTDOWN_FLAG.load(Ordering::Acquire);
    if !ptr.is_null() {
        // SAFETY: `install_shutdown_handlers` only ever stores `&'static AtomicBool`
        // pointers; atomic load + atomic store are async-signal-safe.
        unsafe { &*ptr }.store(true, Ordering::SeqCst);
    }
    SIGNAL_IN_FLIGHT.fetch_add(1, Ordering::SeqCst);
    let stopped_ptr = SHUTDOWN_STOPPED.load(Ordering::SeqCst);
    if !stopped_ptr.is_null() {
        // SAFETY: `ShutdownFdGuard` retains a cloned `StopHandle` (keeping
        // `Arc<StopInner>` alive) and clears `SHUTDOWN_STOPPED` then waits for
        // `SIGNAL_IN_FLIGHT == 0` before dropping it.
        unsafe { &*stopped_ptr }.store(true, Ordering::Release);
    }
    let fd = SHUTDOWN_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        let val: u64 = 1;
        // SAFETY: `write(2)` on a non-blocking eventfd is async-signal-safe, and
        // `ShutdownFdGuard::drop` will not release `fd` while `SIGNAL_IN_FLIGHT > 0`.
        unsafe {
            let _ = libc::write(fd, (&val as *const u64).cast(), 8);
        }
    }
    SIGNAL_IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
    // SAFETY: restore the thread's original `errno`.
    unsafe {
        *libc::__errno_location() = saved_errno;
    }
}

/// Install `SIGTERM` and `SIGINT` handlers via `sigaction(2)` (`sa_flags = 0`,
/// empty `sa_mask`) that set `flag` to `true` (`Ordering::SeqCst`).
///
/// Returns `true` when both handlers were accepted by the kernel. The handler
/// performs only lock-free atomic operations and a non-blocking `eventfd`
/// `write(2)`, keeping it strictly async-signal-safe.
pub fn install_shutdown_handlers(flag: &'static AtomicBool) -> bool {
    SHUTDOWN_FLAG.store(
        flag as *const AtomicBool as *mut AtomicBool,
        Ordering::Release,
    );
    // SAFETY: `on_shutdown_signal` is an `extern "C"` async-signal-safe handler
    // and `sigaction` is properly initialized with `sigemptyset`.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_shutdown_signal as *const () as libc::sighandler_t;
        sa.sa_flags = 0;
        libc::sigemptyset(&mut sa.sa_mask);
        let term = libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut()) == 0;
        let int = libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut()) == 0;
        term && int
    }
}

/// RAII guard that disarms the signal-handler `eventfd` and waits for any
/// concurrent signal handler to finish writing before the owning [`StopHandle`]
/// is dropped.
pub struct ShutdownFdGuard {
    fd: RawFd,
    _stop: StopHandle,
}

impl Drop for ShutdownFdGuard {
    fn drop(&mut self) {
        let stopped_ptr = &self._stop.inner.stopped as *const AtomicBool as *mut AtomicBool;
        let _ = SHUTDOWN_FD.compare_exchange(self.fd, -1, Ordering::SeqCst, Ordering::SeqCst);
        let _ = SHUTDOWN_STOPPED.compare_exchange(
            stopped_ptr,
            std::ptr::null_mut(),
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
        while SIGNAL_IN_FLIGHT.load(Ordering::SeqCst) != 0 {
            std::hint::spin_loop();
        }
    }
}

/// Install `SIGTERM` and `SIGINT` handlers that set `flag`, mark `stop` as
/// stopped, and signal `stop`'s `eventfd` so any blocking `poll(2)`,
/// `epoll_wait(2)`, or [`StopHandle::wait_timeout`] wakes immediately. Hold
/// the returned [`ShutdownFdGuard`] for the lifetime of the event loop.
pub fn install_shutdown_stop(
    flag: &'static AtomicBool,
    stop: &StopHandle,
) -> (bool, ShutdownFdGuard) {
    let fd = stop.raw_fd();
    let stopped_ptr = &stop.inner.stopped as *const AtomicBool as *mut AtomicBool;
    SHUTDOWN_STOPPED.store(stopped_ptr, Ordering::SeqCst);
    SHUTDOWN_FD.store(fd, Ordering::SeqCst);
    let ok = install_shutdown_handlers(flag);
    (
        ok,
        ShutdownFdGuard {
            fd,
            _stop: stop.clone(),
        },
    )
}

/// Create a non-blocking, close-on-exec Linux `eventfd(2)`.
pub(crate) fn create_eventfd() -> io::Result<OwnedFd> {
    // SAFETY: valid flags for eventfd(2).
    let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a newly created valid descriptor owned by this struct.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Increment a non-blocking `eventfd(2)` so any `poll`/`epoll` waiter wakes.
pub(crate) fn signal_eventfd(fd: RawFd) {
    let val: u64 = 1;
    // SAFETY: writing an 8-byte u64 counter increment to a non-blocking eventfd.
    // EAGAIN means the counter is already non-zero (readable).
    unsafe {
        let _ = libc::write(fd, (&val as *const u64).cast(), 8);
    }
}

/// Drain a non-blocking `eventfd(2)` counter back to zero.
pub(crate) fn drain_eventfd(fd: RawFd) {
    let mut val: u64 = 0;
    // SAFETY: reading an 8-byte u64 counter from a non-blocking eventfd.
    unsafe {
        let _ = libc::read(fd, (&mut val as *mut u64).cast(), 8);
    }
}

struct StopInner {
    stopped: AtomicBool,
    wake_fd: OwnedFd,
}

/// Cloneable cooperative shutdown handle backed by an `AtomicBool` and a Linux
/// `eventfd` so `poll(2)`, `epoll_wait(2)`, and [`StopHandle::wait_timeout`]
/// wake immediately on both [`StopHandle::stop`] and `SIGTERM`/`SIGINT`.
#[derive(Clone)]
pub struct StopHandle {
    inner: Arc<StopInner>,
}

impl std::fmt::Debug for StopHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StopHandle")
            .field("stopped", &self.is_stopped())
            .field("wake_fd", &self.raw_fd())
            .finish()
    }
}

impl StopHandle {
    /// Create a new unstopped [`StopHandle`].
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            inner: Arc::new(StopInner {
                stopped: AtomicBool::new(false),
                wake_fd: create_eventfd()?,
            }),
        })
    }

    /// Signal stop, waking every `poll`/`epoll`/`wait_timeout` waiter via
    /// `eventfd` immediately.
    pub fn stop(&self) {
        self.inner.stopped.store(true, Ordering::SeqCst);
        signal_eventfd(self.inner.wake_fd.as_raw_fd());
    }

    /// Whether [`StopHandle::stop`] has been called.
    pub fn is_stopped(&self) -> bool {
        self.inner.stopped.load(Ordering::Acquire)
    }

    /// Raw `eventfd` descriptor suitable for `poll(2)` / `epoll(2)` with `POLLIN`/`EPOLLIN`.
    pub fn raw_fd(&self) -> RawFd {
        self.inner.wake_fd.as_raw_fd()
    }

    /// Sleep up to `dur` using `poll(2)` on the internal `eventfd`, returning
    /// early (`true`) as soon as either [`StopHandle::stop`] is called or the
    /// `eventfd` becomes readable (e.g. from `SIGTERM`/`SIGINT`). Returns
    /// `false` if `dur` elapsed while still running.
    pub fn wait_timeout(&self, dur: Duration) -> bool {
        if self.is_stopped() {
            return true;
        }
        let deadline = checked_deadline(Instant::now(), dur);
        loop {
            if self.is_stopped() {
                return true;
            }
            let timeout_ms = if dur.is_zero() {
                0
            } else {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    0
                } else {
                    left.as_millis().clamp(1, i32::MAX as u128) as i32
                }
            };
            let mut pfd = libc::pollfd {
                fd: self.inner.wake_fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `pfd` points to a valid `pollfd` struct.
            let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
            if rc > 0 {
                if (pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL))
                    != 0
                {
                    return true;
                }
            } else if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return self.is_stopped();
            }
            if timeout_ms == 0 || Instant::now() >= deadline {
                return self.is_stopped();
            }
        }
    }
}

/// Minimal safe wrapper around a Linux `epoll` instance (`EPOLL_CLOEXEC`).
pub struct Epoll {
    fd: OwnedFd,
}

impl Epoll {
    /// Create a new `epoll` instance with `EPOLL_CLOEXEC`.
    pub fn new() -> io::Result<Self> {
        // SAFETY: valid flag for epoll_create1(2).
        let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: freshly created valid epoll descriptor.
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
        })
    }

    /// Register `fd` with interest `events` and user `token`.
    pub fn add(&self, fd: RawFd, events: u32, token: u64) -> io::Result<()> {
        let mut ev = libc::epoll_event { events, u64: token };
        // SAFETY: valid epoll fd and initialized epoll_event pointer.
        let rc = unsafe { libc::epoll_ctl(self.fd.as_raw_fd(), libc::EPOLL_CTL_ADD, fd, &mut ev) };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// Update `fd`'s interest `events` and user `token`.
    pub fn modify(&self, fd: RawFd, events: u32, token: u64) -> io::Result<()> {
        let mut ev = libc::epoll_event { events, u64: token };
        // SAFETY: valid epoll fd and initialized epoll_event pointer.
        let rc = unsafe { libc::epoll_ctl(self.fd.as_raw_fd(), libc::EPOLL_CTL_MOD, fd, &mut ev) };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// Deregister `fd` from this `epoll` instance (ignoring `ENOENT`/`EBADF`).
    pub fn delete(&self, fd: RawFd) {
        // SAFETY: valid epoll fd; deleting before closing ignores ENOENT/EBADF.
        unsafe {
            let _ = libc::epoll_ctl(
                self.fd.as_raw_fd(),
                libc::EPOLL_CTL_DEL,
                fd,
                std::ptr::null_mut(),
            );
        }
    }

    /// Wait up to `timeout_ms` (`-1` for infinite) for ready events.
    pub fn wait(&self, events: &mut [libc::epoll_event], timeout_ms: i32) -> io::Result<usize> {
        let max_events = events.len().min(i32::MAX as usize) as i32;
        // SAFETY: `events` is a valid writable slice of `epoll_event`.
        let rc = unsafe {
            libc::epoll_wait(
                self.fd.as_raw_fd(),
                events.as_mut_ptr(),
                max_events,
                timeout_ms,
            )
        };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(rc as usize)
        }
    }
}

impl AsRawFd for Epoll {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

/// Readiness bit returned by [`poll_wait`] when `wake_fd` is readable.
pub const POLL_WAKE: u32 = 1 << 0;
/// Readiness bit returned by [`poll_wait`] when `stop_fd` is readable.
pub const POLL_STOP: u32 = 1 << 1;

/// Readiness bit returned by [`poll_wait`] for `extra_fds[index]`.
pub const fn poll_extra_bit(index: usize) -> u32 {
    if index + 2 < 32 {
        1u32 << (index + 2)
    } else {
        0
    }
}

/// Wait up to `timeout_ms` for `POLLIN` on `wake_fd`, `stop_fd`, and any
/// `extra_fds`, retrying cleanly on `EINTR` with the remaining budget.
///
/// Returns a bitmask of ready descriptors (`POLL_WAKE`, `POLL_STOP`, and
/// `poll_extra_bit(i)` for `extra_fds[i]`), or `0` on timeout / error.
pub fn poll_wait(extra_fds: &[RawFd], wake_fd: RawFd, stop_fd: RawFd, timeout_ms: u64) -> u32 {
    let mut stack = [(0 as RawFd, libc::POLLIN); 14];
    if extra_fds.len() <= stack.len() {
        for (i, &fd) in extra_fds.iter().enumerate() {
            stack[i] = (fd, libc::POLLIN);
        }
        return poll_wait_events(&stack[..extra_fds.len()], wake_fd, stop_fd, timeout_ms);
    }
    let heap: Vec<(RawFd, i16)> = extra_fds.iter().map(|&fd| (fd, libc::POLLIN)).collect();
    poll_wait_events(&heap, wake_fd, stop_fd, timeout_ms)
}

/// Cap deadline offsets at 10 years so 32-bit `Instant` never overflows.
pub const MAX_DEADLINE_MS: u64 = 10 * 365 * 24 * 60 * 60 * 1_000;

/// Add a millisecond offset to `now`, clamped to `max_ms` and safe on 32-bit `Instant`.
pub fn checked_deadline_ms(now: Instant, ms: u64, max_ms: u64) -> Instant {
    checked_deadline(now, Duration::from_millis(ms.min(max_ms)))
}

/// Add a duration to `now`, clamping and saturating safely on 32-bit `Instant`.
pub fn checked_deadline(now: Instant, dur: Duration) -> Instant {
    let capped = dur.min(Duration::from_millis(MAX_DEADLINE_MS));
    if let Some(t) = now.checked_add(capped) {
        return t;
    }
    let mut secs = capped.as_secs();
    while secs > 0 {
        if let Some(t) = now.checked_add(Duration::from_secs(secs)) {
            return t;
        }
        secs /= 2;
    }
    now
}

/// Wait up to `timeout_ms` on `wake_fd`, `stop_fd`, and any `(fd, events)` pairs using `poll(2)`.
pub fn poll_wait_events(
    extra_fds: &[(RawFd, i16)],
    wake_fd: RawFd,
    stop_fd: RawFd,
    timeout_ms: u64,
) -> u32 {
    let mut stack = [libc::pollfd {
        fd: -1,
        events: 0,
        revents: 0,
    }; 16];
    let mut heap = Vec::new();
    let total = 2 + extra_fds.len();
    let pfds: &mut [libc::pollfd] = if total <= stack.len() {
        &mut stack[..total]
    } else {
        heap.resize(
            total,
            libc::pollfd {
                fd: -1,
                events: 0,
                revents: 0,
            },
        );
        &mut heap[..total]
    };
    pfds[0] = libc::pollfd {
        fd: wake_fd,
        events: libc::POLLIN,
        revents: 0,
    };
    pfds[1] = libc::pollfd {
        fd: stop_fd,
        events: libc::POLLIN,
        revents: 0,
    };
    for (i, &(fd, events)) in extra_fds.iter().enumerate() {
        pfds[2 + i] = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
    }

    let deadline = checked_deadline_ms(Instant::now(), timeout_ms, MAX_DEADLINE_MS);
    loop {
        let wait_ms = if timeout_ms == 0 {
            0
        } else {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                0
            } else {
                left.as_millis().clamp(1, i32::MAX as u128) as i32
            }
        };
        for p in pfds.iter_mut() {
            p.revents = 0;
        }
        // SAFETY: `pfds` is a valid slice of `pollfd` structs.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, wait_ms) };
        if rc > 0 {
            let mut ready = 0u32;
            let active = libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL;
            if (pfds[0].revents & active) != 0 {
                ready |= POLL_WAKE;
            }
            if (pfds[1].revents & active) != 0 {
                ready |= POLL_STOP;
            }
            for (i, p) in pfds[2..].iter().enumerate() {
                let want = p.events | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL;
                if (p.revents & want) != 0 {
                    ready |= poll_extra_bit(i);
                }
            }
            return ready;
        }
        if rc == 0 {
            return 0;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return 0;
        }
        if timeout_ms == 0 || Instant::now() >= deadline {
            return 0;
        }
    }
}

/// How long an event loop may sleep before the next due deadline. A due or
/// past deadline returns `1` ms (unless `cap_ms == 0`, which returns `0`);
/// otherwise the caller's `cap_ms` applies.
pub fn sleep_budget(next_deadline: Option<u64>, now_ms: u64, cap_ms: u64) -> u64 {
    if cap_ms == 0 {
        return 0;
    }
    next_deadline
        .map(|due| due.saturating_sub(now_ms).clamp(1, cap_ms))
        .unwrap_or(cap_ms)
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
/// Panics if the kernel rejects `CLOCK_BOOTTIME`; use [`try_boottime_ms`] when
/// a fallible probe is needed.
pub fn boottime_ms() -> u64 {
    try_boottime_ms().expect("CLOCK_BOOTTIME unavailable")
}

/// `CLOCK_MONOTONIC` in milliseconds, or `None` if unavailable.
pub fn try_monotonic_ms() -> Option<u64> {
    clock_ms(libc::CLOCK_MONOTONIC)
}

/// `CLOCK_MONOTONIC` in milliseconds, returning `0` if unavailable.
pub fn monotonic_ms() -> u64 {
    try_monotonic_ms().unwrap_or(0)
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
    fn stop_handle_wait_timeout_wakes_immediately_on_stop_and_wake_fd_write() {
        // 1. Wakes immediately on StopHandle::stop().
        let stop = StopHandle::new().unwrap();
        let stopper = stop.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            stopper.stop();
        });
        let started = Instant::now();
        assert!(stop.wait_timeout(Duration::from_secs(5)));
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "wait_timeout did not wake promptly on stop(): {:?}",
            started.elapsed()
        );
        t.join().unwrap();

        // 2. Wakes immediately on direct eventfd write (as SIGTERM/SIGINT does).
        let stop2 = StopHandle::new().unwrap();
        let fd = stop2.raw_fd();
        let t2 = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            signal_eventfd(fd);
        });
        let started2 = Instant::now();
        assert!(stop2.wait_timeout(Duration::from_secs(5)));
        assert!(
            started2.elapsed() < Duration::from_millis(500),
            "wait_timeout did not wake promptly on wake_fd write: {:?}",
            started2.elapsed()
        );
        t2.join().unwrap();

        // 3. Returns false when timeout elapses without stop.
        let stop3 = StopHandle::new().unwrap();
        assert!(!stop3.wait_timeout(Duration::from_millis(10)));
    }

    static SIGNAL_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn install_shutdown_stop_can_be_reinstalled_and_dropped_cleanly() {
        let _lock = SIGNAL_TEST_LOCK.lock().unwrap();
        static FLAG: AtomicBool = AtomicBool::new(false);
        for _ in 0..3 {
            let stop = StopHandle::new().unwrap();
            let (ok, guard) = install_shutdown_stop(&FLAG, &stop);
            assert!(ok);
            drop(guard);
            assert_eq!(SHUTDOWN_FD.load(Ordering::SeqCst), -1);
            assert!(SHUTDOWN_STOPPED.load(Ordering::SeqCst).is_null());
        }
    }

    #[test]
    fn on_shutdown_signal_sets_stop_handle_and_preserves_errno() {
        let _lock = SIGNAL_TEST_LOCK.lock().unwrap();
        static FLAG: AtomicBool = AtomicBool::new(false);
        FLAG.store(false, Ordering::SeqCst);

        let stop = StopHandle::new().unwrap();
        let (ok, guard) = install_shutdown_stop(&FLAG, &stop);
        assert!(ok);
        assert!(!stop.is_stopped());

        // Set a sentinel errno, invoke the handler, and verify both
        // StopHandle::is_stopped() and errno preservation.
        // SAFETY: `__errno_location` returns the current thread's errno slot.
        unsafe {
            *libc::__errno_location() = libc::EAGAIN;
        }
        on_shutdown_signal(libc::SIGTERM);
        // SAFETY: reading the current thread's errno slot.
        let after_ok = unsafe { *libc::__errno_location() };
        assert_eq!(after_ok, libc::EAGAIN);
        assert!(FLAG.load(Ordering::SeqCst));
        assert!(stop.is_stopped());
        assert!(stop.wait_timeout(Duration::from_millis(10)));

        // Even if write(2) fails (EBADF), the handler must still preserve errno.
        let prev_fd = SHUTDOWN_FD.swap(i32::MAX, Ordering::SeqCst);
        unsafe {
            *libc::__errno_location() = libc::ENOENT;
        }
        on_shutdown_signal(libc::SIGINT);
        let after_err = unsafe { *libc::__errno_location() };
        SHUTDOWN_FD.store(prev_fd, Ordering::SeqCst);
        assert_eq!(after_err, libc::ENOENT);

        drop(guard);
        assert_eq!(SHUTDOWN_FD.load(Ordering::SeqCst), -1);
        assert!(SHUTDOWN_STOPPED.load(Ordering::SeqCst).is_null());
    }

    #[test]
    fn poll_wait_reports_ready_bits_and_times_out() {
        let wake = create_eventfd().unwrap();
        let stop = StopHandle::new().unwrap();
        let extra = create_eventfd().unwrap();

        assert_eq!(
            poll_wait(&[extra.as_raw_fd()], wake.as_raw_fd(), stop.raw_fd(), 5),
            0
        );

        signal_eventfd(wake.as_raw_fd());
        let mask = poll_wait(&[extra.as_raw_fd()], wake.as_raw_fd(), stop.raw_fd(), 100);
        assert_ne!(mask & POLL_WAKE, 0);
        drain_eventfd(wake.as_raw_fd());

        signal_eventfd(extra.as_raw_fd());
        let mask = poll_wait(&[extra.as_raw_fd()], wake.as_raw_fd(), stop.raw_fd(), 100);
        assert_ne!(mask & poll_extra_bit(0), 0);
        drain_eventfd(extra.as_raw_fd());

        stop.stop();
        let mask = poll_wait(&[extra.as_raw_fd()], wake.as_raw_fd(), stop.raw_fd(), 100);
        assert_ne!(mask & POLL_STOP, 0);
    }

    #[test]
    fn sleep_budget_clamps_deadlines_and_handles_zero_cap() {
        assert_eq!(sleep_budget(None, 100, 60_000), 60_000);
        assert_eq!(sleep_budget(Some(50), 100, 60_000), 1);
        assert_eq!(sleep_budget(Some(100), 100, 60_000), 1);
        assert_eq!(sleep_budget(Some(350), 100, 60_000), 250);
        assert_eq!(sleep_budget(Some(100_000), 100, 5_000), 5_000);
        assert_eq!(sleep_budget(Some(200), 100, 0), 0);
    }
}
