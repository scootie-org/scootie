//! Synchronous physical input reader over Linux evdev (`gpio-keys`).
//!
//! [`InputReader::poll_at`] drains complete 16-byte `input_event`s without
//! blocking, [`InputReader::advance_to`] fires due debounce deadlines, and
//! [`InputReader::resync`] re-seeds from `EVIOCGKEY` after `SYN_DROPPED` or an
//! explicit resume.

use std::collections::BTreeMap;
use std::fs::File;
use std::os::unix::io::AsRawFd;

use crate::device::HwError;

pub const GPIOKEYS_DEVICE: &str = "/dev/input/by-path/platform-gpio-keys-event";

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const SYN_DROPPED: u16 = 3;
/// `EVIOCGKEY(128)` = `_IOC(_IOC_READ, 'E', 0x18, 128)`.
const EVIOCGKEY_128: libc::c_ulong = 0x8080_4518;

/// Mapping from evdev keycode to `(channel_name, delivered)`. The three `false`
/// channels stay readable via `EVIOCGKEY` but never emit input edges; the
/// remaining eleven channels deliver edges to [`crate::Service::input`].
pub const KEY_MAP: [(u16, &str, bool); 14] = [
    (30, "brake_right", true),
    (48, "brake_left", true),
    (46, "horn_button", true),
    (32, "seatbox_button", true),
    (18, "kickstand", true),
    (33, "blinker_right", true),
    (34, "blinker_left", true),
    (35, "ecu_power", false),
    (23, "di2_0", false),
    (36, "seatbox_lock_sensor", true),
    (37, "handlebar_lock_sensor", true),
    (38, "handlebar_position", true),
    (24, "external_charger", false),
    (16, "48v_detect", true),
];

/// The channels whose edges reach `Service::input`.
pub const DELIVERED_CHANNELS: [&str; 11] = [
    "brake_right",
    "brake_left",
    "horn_button",
    "seatbox_button",
    "kickstand",
    "blinker_right",
    "blinker_left",
    "handlebar_lock_sensor",
    "handlebar_position",
    "seatbox_lock_sensor",
    "48v_detect",
];

/// Per-channel debounce intervals in milliseconds.
const HANDLEBAR_POSITION_DEBOUNCE_MS: u64 = 250;
const BRAKE_DEBOUNCE_MS: u64 = 20;
const RESUME_SETTLE_DEBOUNCE_MS: u64 = 50;

/// Bytes the kernel returns for a key bitmask.
pub const KEY_STATE_LEN: usize = 128;

/// The evdev seam: complete 16-byte events and the `EVIOCGKEY` bitmap.
pub trait KeySource {
    /// One complete event, `Ok(None)` when nothing is queued (non-blocking).
    fn read_event(&mut self) -> Result<Option<[u8; 16]>, HwError>;
    /// `EVIOCGKEY(128)`.
    fn key_state(&mut self) -> Result<[u8; KEY_STATE_LEN], HwError>;
    fn raw_fd(&self) -> Option<libc::c_int> {
        None
    }
}

/// Production source over the gpio-keys evdev node.
pub struct FileSource {
    file: File,
}

impl FileSource {
    pub fn open(path: &str) -> Result<FileSource, HwError> {
        let file = File::options().read(true).open(path).map_err(|e| {
            log::warn!("cannot open input device {path}: {e}");
            HwError::LineFailed
        })?;
        set_nonblocking(file.as_raw_fd()).map_err(|_| {
            log::warn!("cannot set O_NONBLOCK on {path}");
            HwError::LineFailed
        })?;
        // Event timestamps must share the hardware scheduler's monotonic
        // clock; wall-clock corrections cannot alter debounce intervals.
        let clock = libc::CLOCK_MONOTONIC;
        let rc = unsafe { libc::ioctl(file.as_raw_fd(), 0x4004_45a0 as libc::c_ulong, &clock) };
        if rc < 0 && path == GPIOKEYS_DEVICE {
            return Err(HwError::LineFailed);
        }
        Ok(FileSource { file })
    }
}

fn set_nonblocking(fd: libc::c_int) -> std::io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

impl KeySource for FileSource {
    fn read_event(&mut self) -> Result<Option<[u8; 16]>, HwError> {
        // timeval is native-width (24-byte events on 64-bit, 16 on ARM32).
        #[repr(C)]
        struct KernelEvent {
            time: libc::timeval,
            kind: u16,
            code: u16,
            value: i32,
        }
        let mut raw: KernelEvent = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<KernelEvent>();
        let n = unsafe { libc::read(self.file.as_raw_fd(), &mut raw as *mut _ as *mut _, size) };
        if n == size as isize {
            let mut buf = event(raw.kind, raw.code, raw.value);
            buf[..4].copy_from_slice(&(raw.time.tv_sec as u32).to_le_bytes());
            buf[4..8].copy_from_slice(&(raw.time.tv_usec as u32).to_le_bytes());
            return Ok(Some(buf));
        }
        if n == 0 {
            return Ok(None);
        }
        if n < 0 {
            let err = std::io::Error::last_os_error();
            return match err.raw_os_error() {
                Some(libc::EAGAIN) | Some(libc::EINTR) => Ok(None),
                _ => Err(HwError::LineFailed),
            };
        }
        // Drop short reads.
        Ok(None)
    }

    fn raw_fd(&self) -> Option<libc::c_int> {
        Some(self.file.as_raw_fd())
    }

    fn key_state(&mut self) -> Result<[u8; KEY_STATE_LEN], HwError> {
        let mut buf = [0u8; KEY_STATE_LEN];
        let rc = unsafe {
            libc::ioctl(
                self.file.as_raw_fd(),
                EVIOCGKEY_128,
                buf.as_mut_ptr() as *mut _,
            )
        };
        if rc < 0 {
            return Err(HwError::LineFailed);
        }
        Ok(buf)
    }
}

/// A pending debounced edge: deadline, generation, value, insertion sequence.
struct Pending {
    deadline_ms: u64,
    gen: u64,
    value: bool,
    seq: u64,
}

/// Synchronous input reader. No method blocks.
pub struct InputReader {
    source: Box<dyn KeySource>,
    now_ms: u64,
    last_reported: BTreeMap<&'static str, bool>,
    last_reported_set: BTreeMap<&'static str, bool>,
    debounce_ms: BTreeMap<&'static str, u64>,
    pending: BTreeMap<&'static str, Pending>,
    gen: BTreeMap<&'static str, u64>,
    seq: u64,
    retry_at_ms: u64,
    healthy: bool,
}

impl InputReader {
    pub fn open(path: &str) -> Result<InputReader, HwError> {
        let mut source = FileSource::open(path)?;
        source.key_state()?;
        Ok(InputReader::new(Box::new(source)))
    }

    fn new(source: Box<dyn KeySource>) -> InputReader {
        let mut reader = InputReader {
            source,
            now_ms: 0,
            last_reported: BTreeMap::new(),
            last_reported_set: BTreeMap::new(),
            debounce_ms: BTreeMap::new(),
            pending: BTreeMap::new(),
            gen: BTreeMap::new(),
            seq: 0,
            retry_at_ms: 0,
            healthy: true,
        };
        reader
            .debounce_ms
            .insert("handlebar_position", HANDLEBAR_POSITION_DEBOUNCE_MS);
        reader.debounce_ms.insert("brake_left", BRAKE_DEBOUNCE_MS);
        reader.debounce_ms.insert("brake_right", BRAKE_DEBOUNCE_MS);
        reader
            .debounce_ms
            .insert("kickstand", RESUME_SETTLE_DEBOUNCE_MS);
        reader
            .debounce_ms
            .insert("seatbox_lock_sensor", RESUME_SETTLE_DEBOUNCE_MS);
        reader.seed();
        reader
    }

    /// Test/assembly constructor: no fd, an injected source.
    #[cfg(test)]
    pub(crate) fn from_source(source: Box<dyn KeySource>, now_ms: u64) -> InputReader {
        let mut reader = InputReader::new(source);
        reader.now_ms = now_ms;
        reader
    }

    /// Seed the initial last-reported map from `EVIOCGKEY` so a resume that
    /// reports unchanged state cannot re-fire.
    fn seed(&mut self) {
        let buf = match self.source.key_state() {
            Ok(buf) => buf,
            Err(e) => {
                log::warn!("failed to read initial input states: {e:?}");
                return;
            }
        };
        for (code, channel, delivered) in KEY_MAP {
            let pressed = bit_set(&buf, code);
            if delivered {
                self.last_reported.insert(channel, pressed);
                self.last_reported_set.insert(channel, true);
            }
        }
    }

    /// Drain queued events without blocking, applying per-channel debounces;
    /// a read error backs off 100 ms.
    #[cfg(test)]
    pub fn poll(&mut self) -> Vec<(&'static str, bool)> {
        self.poll_at(self.now_ms)
    }

    pub fn raw_fd(&self) -> Option<libc::c_int> {
        self.source.raw_fd()
    }
    pub fn healthy(&self) -> bool {
        self.healthy
    }
    pub fn next_deadline(&self) -> Option<u64> {
        self.pending.values().map(|p| p.deadline_ms).min()
    }

    /// Replay event timestamps before settling pending debounces. A complete
    /// press/release queued while another operation was slow must not collapse
    /// into its final value if it lasted longer than the debounce interval.
    pub fn poll_at(&mut self, now_ms: u64) -> Vec<(&'static str, bool)> {
        let mut edges = Vec::new();
        if self.now_ms < self.retry_at_ms {
            return edges;
        }
        loop {
            match self.source.read_event() {
                Ok(Some(event)) => {
                    let seconds = u32::from_le_bytes(event[..4].try_into().unwrap()) as u64;
                    let micros = u32::from_le_bytes(event[4..8].try_into().unwrap()) as u64;
                    let at = seconds * 1000 + micros / 1000;
                    edges.extend(self.advance_to(if at == 0 { now_ms } else { at.min(now_ms) }));
                    self.handle_event(&event, &mut edges);
                }
                Ok(None) => break,
                Err(e) => {
                    log::warn!("error reading input: {e:?}");
                    self.retry_at_ms = self.now_ms + 100;
                    self.healthy = false;
                    break;
                }
            }
        }
        edges.extend(self.advance_to(now_ms));
        edges
    }

    fn handle_event(&mut self, event: &[u8; 16], edges: &mut Vec<(&'static str, bool)>) {
        let typ = u16::from_le_bytes([event[8], event[9]]);
        let code = u16::from_le_bytes([event[10], event[11]]);
        let value = i32::from_le_bytes([event[12], event[13], event[14], event[15]]);

        if typ == EV_KEY {
            // Only press (1) and release (0); repeats are ignored.
            if value > 1 {
                return;
            }
            if let Some((channel, delivered)) = channel_of(code) {
                if delivered {
                    self.schedule(channel, value == 1, edges);
                }
            } else {
                log::debug!("unknown key code: {code}");
            }
        } else if typ == EV_SYN && code == SYN_DROPPED {
            log::warn!("evdev SYN_DROPPED, resyncing inputs");
            let more = self.resync();
            edges.extend(more);
        }
    }

    /// Schedule a settled edge, cancelling any older pending one for the same
    /// channel.
    fn schedule(
        &mut self,
        channel: &'static str,
        value: bool,
        edges: &mut Vec<(&'static str, bool)>,
    ) {
        match self.debounce_ms.get(channel).copied() {
            Some(duration) => {
                let generation = self.gen.entry(channel).or_insert(0);
                *generation += 1;
                self.seq += 1;
                self.pending.insert(
                    channel,
                    Pending {
                        deadline_ms: self.now_ms.saturating_add(duration),
                        gen: *generation,
                        value,
                        seq: self.seq,
                    },
                );
            }
            None => {
                if let Some(edge) = self.deliver(channel, value) {
                    edges.push(edge);
                }
            }
        }
    }

    /// Deduplicate an edge against the last delivered value for `channel`.
    fn deliver(&mut self, channel: &'static str, value: bool) -> Option<(&'static str, bool)> {
        if self.last_reported_set.get(channel) == Some(&true)
            && self.last_reported.get(channel) == Some(&value)
        {
            log::debug!("skipping no-op callback for {channel} (value={value})");
            return None;
        }
        self.last_reported.insert(channel, value);
        self.last_reported_set.insert(channel, true);
        Some((channel, value))
    }

    /// Perform a fresh direct kernel read for `line` via `EVIOCGKEY`.
    pub fn read(&mut self, line: &str) -> Result<bool, HwError> {
        let code = channel_keycode(line).ok_or(HwError::UnknownChannel)?;
        let buf = self.source.key_state().map_err(|_| {
            self.healthy = false;
            HwError::LineFailed
        })?;
        Ok(bit_set(&buf, code))
    }

    /// Re-read `EVIOCGKEY` and emit only differences from the last delivered
    /// state.
    pub fn resync(&mut self) -> Vec<(&'static str, bool)> {
        let buf = match self.source.key_state() {
            Ok(buf) => buf,
            Err(e) => {
                log::warn!("EVIOCGKEY ioctl failed: {e:?}");
                return Vec::new();
            }
        };
        let mut edges = Vec::new();
        for (code, channel, delivered) in KEY_MAP {
            let pressed = bit_set(&buf, code);
            if !delivered {
                continue;
            }
            // Route every registered channel through `schedule` so any pending
            // edge contradicted by the kernel is cancelled; `deliver` then
            // suppresses no-ops so only real differences surface.
            self.schedule(channel, pressed, &mut edges);
        }
        edges
    }

    /// Advance the debounce timers to `now_ms` without reading the device.
    pub fn advance_to(&mut self, now_ms: u64) -> Vec<(&'static str, bool)> {
        self.now_ms = self.now_ms.max(now_ms);
        let mut due: Vec<(&'static str, Pending)> = Vec::new();
        for (channel, pending) in std::mem::take(&mut self.pending) {
            if pending.deadline_ms <= self.now_ms {
                due.push((channel, pending));
            } else {
                self.pending.insert(channel, pending);
            }
        }
        due.sort_by_key(|(_, p)| (p.deadline_ms, p.seq));

        let mut edges = Vec::new();
        for (channel, pending) in due {
            // Re-arming a channel replaces its pending edge, so the stored
            // generation always matches; keep the assertion for the invariant.
            debug_assert_eq!(self.gen.get(channel).copied(), Some(pending.gen));
            if let Some(edge) = self.deliver(channel, pending.value) {
                edges.push(edge);
            }
        }
        edges
    }
}

fn bit_set(buffer: &[u8; KEY_STATE_LEN], code: u16) -> bool {
    let byte = usize::from(code / 8);
    byte < KEY_STATE_LEN && buffer[byte] & (1 << (code % 8)) != 0
}

fn channel_of(code: u16) -> Option<(&'static str, bool)> {
    KEY_MAP
        .iter()
        .find(|(c, _, _)| *c == code)
        .map(|(_, channel, delivered)| (*channel, *delivered))
}

fn channel_keycode(line: &str) -> Option<u16> {
    KEY_MAP
        .iter()
        .find(|(_, ch, _)| *ch == line)
        .map(|(code, _, _)| *code)
}

/// Build a synthetic `input_event` (tests and the harness).
pub fn event(typ: u16, code: u16, value: i32) -> [u8; 16] {
    let mut buf = [0u8; 16];
    buf[8..10].copy_from_slice(&typ.to_le_bytes());
    buf[10..12].copy_from_slice(&code.to_le_bytes());
    buf[12..16].copy_from_slice(&value.to_le_bytes());
    buf
}

#[cfg(test)]
#[path = "../../tests/unit/hw/input.rs"]
mod tests;
