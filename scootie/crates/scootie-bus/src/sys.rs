//! Shared OS helpers for scootie services: shutdown signal handlers,
//! `eventfd`/`StopHandle`, and monotonic/boottime clocks.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

static SHUTDOWN_FLAG: AtomicPtr<AtomicBool> = AtomicPtr::new(std::ptr::null_mut());
static SHUTDOWN_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_shutdown_signal(_: libc::c_int) {
    let ptr = SHUTDOWN_FLAG.load(Ordering::Acquire);
    if !ptr.is_null() {
        // SAFETY: `install_shutdown_handlers` only ever stores `&'static AtomicBool`
        // pointers; atomic load + atomic store are async-signal-safe.
        unsafe { &*ptr }.store(true, Ordering::SeqCst);
    }
    let fd = SHUTDOWN_FD.load(Ordering::Acquire);
    if fd >= 0 {
        let val: u64 = 1;
        // SAFETY: `write(2)` on a non-blocking eventfd is async-signal-safe.
        unsafe {
            let _ = libc::write(fd, (&val as *const u64).cast(), 8);
        }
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

/// RAII guard that disarms the signal-handler `eventfd` before the owning
/// [`StopHandle`] is dropped.
pub struct ShutdownFdGuard {
    _stop: StopHandle,
}

impl Drop for ShutdownFdGuard {
    fn drop(&mut self) {
        SHUTDOWN_FD.store(-1, Ordering::Release);
    }
}

/// Install `SIGTERM` and `SIGINT` handlers that both set `flag` and signal
/// `stop`'s `eventfd` so a blocking `poll(2)` / `epoll_wait(2)` wakes
/// immediately. Hold the returned [`ShutdownFdGuard`] for the lifetime of the
/// event loop.
pub fn install_shutdown_stop(
    flag: &'static AtomicBool,
    stop: &StopHandle,
) -> (bool, ShutdownFdGuard) {
    SHUTDOWN_FD.store(stop.raw_fd(), Ordering::Release);
    let ok = install_shutdown_handlers(flag);
    (
        ok,
        ShutdownFdGuard {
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
    mutex: Mutex<()>,
    cvar: Condvar,
}

/// Cloneable cooperative shutdown handle backed by an `AtomicBool`, a Linux
/// `eventfd` (for immediate `poll(2)` / `epoll_wait(2)` wakeups), and a
/// `Condvar` (for immediate sleep/backoff wakeups).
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
                mutex: Mutex::new(()),
                cvar: Condvar::new(),
            }),
        })
    }

    /// Signal stop, waking every `poll`/`epoll` waiter via `eventfd` and every
    /// condvar waiter immediately.
    pub fn stop(&self) {
        self.inner.stopped.store(true, Ordering::SeqCst);
        {
            let _guard = self.inner.mutex.lock();
        }
        signal_eventfd(self.inner.wake_fd.as_raw_fd());
        self.inner.cvar.notify_all();
    }

    /// Whether [`StopHandle::stop`] has been called.
    pub fn is_stopped(&self) -> bool {
        self.inner.stopped.load(Ordering::Acquire)
    }

    /// Raw `eventfd` descriptor suitable for `poll(2)` / `epoll(2)` with `POLLIN`/`EPOLLIN`.
    pub fn raw_fd(&self) -> RawFd {
        self.inner.wake_fd.as_raw_fd()
    }

    /// Sleep up to `dur`, returning early (`true`) as soon as [`StopHandle::stop`]
    /// is called. Returns `false` if `dur` elapsed while still running.
    pub fn wait_timeout(&self, dur: Duration) -> bool {
        let deadline = Instant::now() + dur;
        let mut g = self.inner.mutex.lock();
        while !self.inner.stopped.load(Ordering::Acquire) {
            if self.inner.cvar.wait_until(&mut g, deadline).timed_out() {
                break;
            }
        }
        self.inner.stopped.load(Ordering::Acquire)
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
}
