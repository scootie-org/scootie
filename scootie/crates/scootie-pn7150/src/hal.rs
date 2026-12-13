//! The PN7150 reader over its file descriptor.
//!
//! The device is an **NCI character device** (`/dev/pn5xx_i2c0..2` on the i.MX6
//! MDB), not a raw i²c bus: a command is one `write` of a whole NCI packet and
//! its answer is a 3-byte header plus payload read back after `poll` says the
//! descriptor is readable.
//!
//! Each [`Pn7150`] instance is owned by a single caller (`&mut self`), so all
//! controller state is kept in plain fields with no internal locking.

use std::ffi::CString;
use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd};
use std::os::raw::c_int;
use std::time::{Duration, Instant};

use crate::codec::{self, Protocol, Tag};
use crate::Error;

// ---------------------------------------------------------------- constants

const NCI_HEADER_SIZE: usize = 3;
const NCI_MAX_PAYLOAD: usize = 255;
const NCI_BUFFER_SIZE: usize = NCI_HEADER_SIZE + NCI_MAX_PAYLOAD;
const MAX_TAGS: usize = 10;
const MAX_RETRIES: usize = 3;
const READ_TIMEOUT: Duration = Duration::from_millis(250);
/// APDU exchanges wait longer than a register read: HCE may need to start an
/// application process and sign with Keystore.
const APDU_TIMEOUT: Duration = Duration::from_secs(2);

const I2C_MAX_RETRIES: usize = 10;
const I2C_RETRY_TIME_US: u64 = 1000; // microseconds
const MAX_CREDIT_NOTIFICATIONS: usize = 8;
const PARAM_CHECK_RETRIES: usize = 3;
pub const DEFAULT_PARAM_WRITE_TRIES: u32 = 2;
const MAX_TOTAL_DURATION: u16 = 2750; // ms

/// PN5XX power-control ioctl (`_IO(0xE9, 0x01)` as the vendor driver numbers
/// it); argument `1` powers on, `0` powers off.
const PN5XX_SET_PWR: libc::c_ulong = 0xE901;

/// Controller lifecycle state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Uninitialized,
    Initializing,
    Idle,
    Discovering,
    Present,
}

// ------------------------------------------------------------- rf config

// The RF transition table and init parameter set live in `codec` with the
// commands that carry them, so the wire bytes and their fixtures stay together.

// ------------------------------------------------------------------ device

pub struct Pn7150 {
    fd: c_int,
    rx: Vec<u8>,
    state: State,
    tags: Vec<Tag>,
    tag_selected: bool,
    lpcd_enabled: bool,
    param_write_tries: u32,
    param_writes_used: u32,
    last_total_duration_ms: Option<u16>,
    #[cfg(test)]
    skip_power_ioctl: bool,
}

impl Pn7150 {
    /// Open the reader's NCI character device. Does not touch the controller:
    /// call [`Pn7150::initialize`].
    pub fn open(path: &str) -> Result<Pn7150, Error> {
        let c = CString::new(path).map_err(|_| Error::Hal)?;
        let fd = unsafe {
            libc::open(
                c.as_ptr(),
                libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(Error::Hal);
        }
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        Ok(Pn7150::from_owned_fd(owned))
    }

    /// Adopt an already-open NCI descriptor and take ownership of it (closed on
    /// drop). The integration/test seam: a socket pair or FIFO stands in for
    /// `/dev/pn5xx_i2c*`, so the ordinary transfer and framing paths run
    /// unmodified.
    ///
    /// Note: the descriptor carries no pathname, so a HAL error here cannot
    /// be logged with its device node; upgrade by threading the path into the
    /// error if per-device diagnostics are ever needed.
    pub fn from_owned_fd(fd: OwnedFd) -> Pn7150 {
        Pn7150 {
            fd: fd.into_raw_fd(),
            rx: vec![0u8; NCI_BUFFER_SIZE],
            state: State::Uninitialized,
            tags: Vec::with_capacity(MAX_TAGS),
            tag_selected: false,
            lpcd_enabled: true,
            param_write_tries: DEFAULT_PARAM_WRITE_TRIES,
            param_writes_used: 0,
            last_total_duration_ms: None,
            #[cfg(test)]
            skip_power_ioctl: false,
        }
    }

    pub fn set_lpcd(&mut self, enabled: bool) {
        self.lpcd_enabled = enabled;
    }

    pub fn set_param_write_tries(&mut self, tries: u32) {
        self.param_write_tries = tries;
    }

    pub fn param_writes_used(&self) -> u32 {
        self.param_writes_used
    }

    /// Underlying NCI character-device descriptor, for external `poll(2)` loops.
    pub fn raw_fd(&self) -> std::os::unix::io::RawFd {
        self.fd
    }

    fn set_power(&mut self, on: bool) -> Result<(), Error> {
        #[cfg(test)]
        if self.skip_power_ioctl {
            return Ok(());
        }
        if self.fd < 0 {
            return Ok(());
        }
        let value: libc::c_ulong = if on { 1 } else { 0 };
        let rc = unsafe { libc::ioctl(self.fd, PN5XX_SET_PWR, value) };
        if rc != 0 {
            return Err(Error::Hal);
        }
        Ok(())
    }

    /// `Initialize`: power on, reset/init the controller, apply the proprietary
    /// activation, the power mode, the parameter set and the RF transition
    /// table, then the RF discovery map. Idempotent retries are the caller's.
    pub fn initialize(&mut self) -> Result<(), Error> {
        if self.state != State::Uninitialized {
            // Invalid call state, not a HAL failure.
            return Err(Error::Transient);
        }
        self.state = State::Initializing;
        match self.initialize_inner() {
            Ok(()) => {
                self.state = State::Idle;
                Ok(())
            }
            Err(e) => {
                self.state = State::Uninitialized;
                Err(e)
            }
        }
    }

    fn initialize_inner(&mut self) -> Result<(), Error> {
        self.set_power(true)?;

        let lpcd_byte = [u8::from(self.lpcd_enabled)];
        loop {
            self.last_total_duration_ms = None;
            let mut last_err: Option<Error> = None;
            for _ in 0..MAX_RETRIES {
                if let Err(e) = self.transfer(Some(&codec::build_core_reset()), READ_TIMEOUT) {
                    last_err = Some(e);
                    continue;
                }
                match self.transfer(Some(&codec::build_core_init()), READ_TIMEOUT) {
                    Ok(_) => {
                        last_err = None;
                        break;
                    }
                    Err(e) => {
                        last_err = Some(e);
                    }
                }
            }
            if let Some(e) = last_err {
                return Err(e);
            }

            let prop_act = [0x2F, codec::PROP_ACT, 0x00];
            self.transfer(Some(&prop_act), READ_TIMEOUT)?;

            let prop_power = [0x2F, codec::PROP_SET_POWER_MODE, 0x01, 0x01];
            self.transfer(Some(&prop_power), READ_TIMEOUT)?;

            let mut bad_params: Vec<(u16, &[u8])> = Vec::new();
            for param in codec::INIT_PARAMS {
                let expected = if param.id == codec::PARAM_TAG_DETECTOR_CFG {
                    &lpcd_byte[..]
                } else {
                    param.value
                };
                if !self.check_param(param.id, expected)? {
                    bad_params.push((param.id, expected));
                }
            }

            let mut bad_transitions: Vec<&codec::RfTransition> = Vec::new();
            for t in codec::RF_TRANSITIONS {
                if !self.check_rf_transition(t.id, t.offset, t.value)? {
                    bad_transitions.push(t);
                }
            }

            if bad_params.is_empty() && bad_transitions.is_empty() {
                break;
            }
            if self.param_writes_used >= self.param_write_tries {
                return Err(Error::Hal);
            }
            self.param_writes_used += 1;

            for (id, value) in bad_params {
                let cmd = codec::build_set_config_cmd(id, value);
                let resp = self.transfer(Some(&cmd), READ_TIMEOUT)?;
                let parsed = codec::parse_response(&resp)?;
                if !codec::is_success(&parsed) {
                    return Err(Error::Hal);
                }
            }
            if !bad_transitions.is_empty() {
                let cmd = codec::build_rf_transitions_cmd_for(&bad_transitions);
                let resp = self.transfer(Some(&cmd), READ_TIMEOUT)?;
                let parsed = codec::parse_response(&resp)?;
                if !codec::is_success(&parsed) {
                    return Err(Error::Hal);
                }
            }
        }

        let map_cmd = codec::build_rf_discover_map_cmd();
        let resp = self.transfer(Some(&map_cmd), READ_TIMEOUT)?;
        let parsed = codec::parse_response(&resp)?;
        if !codec::is_success(&parsed) {
            return Err(Error::Hal);
        }

        Ok(())
    }

    pub fn deinitialize(&mut self) {
        let _ = self.set_power(false);
        self.state = State::Uninitialized;
        self.tags.clear();
        self.tag_selected = false;
        self.last_total_duration_ms = None;
    }

    /// `StartDiscovery`.
    pub fn start_discovery(&mut self, poll_period_ms: u16) -> Result<(), Error> {
        if matches!(self.state, State::Uninitialized | State::Initializing) {
            // Invalid call state, not a wedged reader.
            return Err(Error::Transient);
        }
        if poll_period_ms > MAX_TOTAL_DURATION {
            return Err(Error::Transient);
        }

        let resp = self.transfer(Some(&codec::build_rf_deactivate_cmd()), READ_TIMEOUT)?;
        let parsed = codec::parse_response(&resp)?;
        let deactivation_started = codec::classify_rf_deactivate_response(&parsed)?;

        self.state = State::Idle;
        self.tags.clear();
        self.tag_selected = false;

        // A successful deactivate starts an asynchronous transition whose
        // notification must be consumed before the next command. A
        // semantic-error response means the controller was already idle and
        // started no transition, so no notification is due.
        if deactivation_started && self.await_readable(Duration::from_secs(1)).is_ok() {
            let _ = self.transfer(None, READ_TIMEOUT);
        }

        if self.last_total_duration_ms != Some(poll_period_ms) {
            let mut td_err: Option<Error> = None;
            for retry in 0..MAX_RETRIES {
                if retry > 0 {
                    std::thread::sleep(Duration::from_millis(100));
                }
                let cmd = codec::build_set_total_duration_cmd(poll_period_ms);
                match self.transfer(Some(&cmd), READ_TIMEOUT) {
                    Ok(resp) => match codec::parse_response(&resp) {
                        Ok(parsed) if codec::is_success(&parsed) => {
                            td_err = None;
                            break;
                        }
                        Ok(_) => {
                            td_err = Some(Error::Hal);
                        }
                        Err(e) => td_err = Some(e),
                    },
                    Err(e) => td_err = Some(e),
                }
            }
            if let Some(e) = td_err {
                return Err(e);
            }
            self.last_total_duration_ms = Some(poll_period_ms);
        }

        let cmd = codec::build_rf_discover_cmd();
        let resp = self.transfer(Some(&cmd), READ_TIMEOUT)?;
        let parsed = codec::parse_response(&resp)?;
        if !codec::is_success(&parsed) {
            return Err(Error::Hal);
        }

        self.state = State::Discovering;
        self.tags.clear();
        self.tag_selected = false;
        Ok(())
    }

    /// `StopDiscovery`.
    pub fn stop_discovery(&mut self) -> Result<(), Error> {
        if !matches!(self.state, State::Discovering | State::Present) {
            return Err(Error::Hal);
        }
        let resp = self.transfer(Some(&codec::build_rf_deactivate_cmd()), READ_TIMEOUT)?;
        let parsed = codec::parse_response(&resp)?;
        if !codec::is_success(&parsed) {
            return Err(Error::Hal);
        }
        self.state = State::Idle;
        self.tags.clear();
        self.tag_selected = false;
        Ok(())
    }

    /// `DetectTags`: read one notification and update the tag cache. An empty
    /// vector means "nothing this time".
    pub fn detect_tags(&mut self) -> Result<Vec<Tag>, Error> {
        let resp = self.transfer(None, READ_TIMEOUT)?;

        // A single-tag RF_DISCOVER_NTF is auto-activated by the PN7150, which
        // follows immediately with RF_INTF_ACTIVATED_NTF — read it now so no
        // stale notification is left pending.
        let mut activation = Vec::new();
        if resp.len() >= 7 {
            let mt = (resp[0] >> codec::MSG_TYPE_BIT) & 0x03;
            let gid = resp[0] & 0x0F;
            let oid = resp[1] & 0x3F;
            if mt == codec::MSG_TYPE_NOTIFICATION
                && gid == codec::GROUP_RF
                && oid == codec::RF_DISCOVER
                && resp[resp.len() - 1] != 0x02
            {
                activation = self.transfer(None, READ_TIMEOUT).unwrap_or_default();
            }
        }

        if resp.is_empty() {
            return Ok(self.cached_tags());
        }
        if resp.len() < 3 {
            // Incomplete NCI header.
            return Err(Error::Transient);
        }

        let mt = (resp[0] >> codec::MSG_TYPE_BIT) & 0x03;
        let gid = resp[0] & 0x0F;
        let oid = resp[1] & 0x3F;

        if mt == codec::MSG_TYPE_NOTIFICATION && gid == codec::GROUP_STATUS {
            return Ok(self.cached_tags());
        }
        if mt != codec::MSG_TYPE_NOTIFICATION || gid != codec::GROUP_RF {
            return Ok(self.cached_tags());
        }

        match oid {
            codec::RF_DISCOVER => {
                if resp.len() < 7 {
                    // Truncated RF_DISCOVER_NTF.
                    return Err(Error::Transient);
                }
                if resp[5] != codec::RF_TECH_NFCA_PASSIVE_POLL {
                    return Ok(Vec::new());
                }
                if self.tags.len() < MAX_TAGS {
                    let tag = codec::parse_rf_discover_tag(&resp)?;
                    self.tags.push(tag);
                }
                // Notification type 0x02 means more notifications follow.
                if resp[resp.len() - 1] == 0x02 {
                    return Ok(Vec::new());
                }
                if self.tags.len() > 1 {
                    self.tags.clear();
                    self.state = State::Discovering;
                    self.tag_selected = false;
                    return Err(Error::MultipleTags);
                }
                // Single tag: prefer the auto-activation notification.
                if activation.len() >= 3 {
                    let amt = (activation[0] >> codec::MSG_TYPE_BIT) & 0x03;
                    let agid = activation[0] & 0x0F;
                    let aoid = activation[1] & 0x3F;
                    if amt == codec::MSG_TYPE_NOTIFICATION
                        && agid == codec::GROUP_RF
                        && aoid == codec::RF_INTF_ACTIVATED
                    {
                        if let Ok(tag) = codec::parse_rf_intf_activated_ntf(&activation) {
                            self.state = State::Present;
                            self.tag_selected = true;
                            self.tags = vec![tag.clone()];
                            return Ok(vec![tag]);
                        }
                    }
                }
                // Discovered but not activated.
                self.state = State::Present;
                self.tag_selected = false;
                Ok(self.cached_tags())
            }
            codec::RF_INTF_ACTIVATED => {
                let tag = codec::parse_rf_intf_activated_ntf(&resp)?;
                self.state = State::Present;
                self.tag_selected = true;
                self.tags = vec![tag.clone()];
                Ok(vec![tag])
            }
            codec::RF_DEACTIVATE => {
                self.tags.clear();
                self.state = State::Discovering;
                self.tag_selected = false;
                Ok(Vec::new())
            }
            _ => Ok(self.cached_tags()),
        }
    }

    /// `SelectTag`, by index into the discovery cache.
    pub fn select_tag(&mut self, index: usize) -> Result<(), Error> {
        if index >= self.tags.len() {
            // Out-of-range index, not a HAL failure.
            return Err(Error::Transient);
        }

        // Deselect a currently-selected tag first (deactivate to sleep).
        if self.tag_selected {
            let cmd = codec::build_rf_deactivate_sleep_cmd();
            self.transfer(Some(&cmd), READ_TIMEOUT)?;
            self.await_notification(0x0106, Duration::from_millis(250))?;
            self.tag_selected = false;
        }

        let protocol = self.tags[index].protocol;
        let interface = if protocol == Protocol::ISODEP {
            codec::RF_INTERFACE_ISODEP
        } else {
            codec::RF_INTERFACE_FRAME
        };
        let cmd = codec::build_rf_discover_select_cmd(index as u8, protocol.0, interface);
        let resp = self.transfer(Some(&cmd), READ_TIMEOUT)?;
        let parsed = codec::parse_response(&resp)?;
        if !codec::is_success(&parsed) {
            return Err(Error::Hal);
        }
        self.await_notification(0x0105, Duration::from_millis(250))?;
        self.tag_selected = true;
        self.state = State::Present;
        Ok(())
    }

    /// `ExchangeAPDU`: one short ISO-7816 APDU with an activated ISO-DEP target.
    ///
    /// Discovery/selection must be complete first; when the tag is present but
    /// not selected this selects it automatically. The controller may
    /// notify connection credits before the DATA answer, so those are skipped
    /// rather than parsed as an APDU response.
    pub fn exchange_apdu(&mut self, apdu: &[u8]) -> Result<Vec<u8>, Error> {
        if apdu.len() < 4 || apdu.len() > 255 {
            return Err(Error::Transient);
        }
        let present = self.state == State::Present
            && self.tags.len() == 1
            && self.tags[0].protocol == Protocol::ISODEP;
        if !present {
            return Err(Error::Hal);
        }
        if !self.tag_selected {
            self.select_tag(0)?;
        }

        let packet = codec::build_data_packet(apdu);
        let deadline = Instant::now() + APDU_TIMEOUT;
        let mut resp = self.transfer(Some(&packet), APDU_TIMEOUT)?;
        let mut credits = 0usize;
        while is_credit_notification(&resp) {
            credits += 1;
            if credits > MAX_CREDIT_NOTIFICATIONS {
                return Err(Error::Hal);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(Error::Hal);
            }
            resp = self.transfer(None, remaining)?;
            if resp.is_empty() {
                return Err(Error::Hal);
            }
        }
        codec::parse_apdu_data(&resp)
    }

    /// `ReadBinary` for a Type 2 Tag. The ISO-DEP READ BINARY branch is not
    /// ported (see the crate docs).
    pub fn read_binary(&mut self, address: u16) -> Result<Vec<u8>, Error> {
        // If discovery is running, stop it so a caller's reinit starts clean.
        if self.state == State::Discovering {
            if let Ok(resp) = self.transfer(Some(&codec::build_rf_deactivate_cmd()), READ_TIMEOUT) {
                if let Ok(parsed) = codec::parse_response(&resp) {
                    if codec::is_success(&parsed) || parsed.status == codec::STATUS_SEMANTIC_ERROR {
                        self.state = State::Idle;
                    }
                }
            }
        }
        if self.state != State::Present {
            return Err(Error::Hal);
        }
        if self.tags.is_empty() || !self.tag_selected {
            return Err(Error::Hal);
        }
        let protocol = self.tags[0].protocol;
        if protocol != Protocol::T2T {
            return Err(Error::Hal);
        }

        // T2T READ: 0x30 then the block number (4 bytes per block).
        let cmd = codec::build_t2t_read_cmd(address);
        let resp = self.data_exchange(&cmd)?;
        if resp.len() < 3 {
            // Incomplete NCI header.
            return Err(Error::Transient);
        }
        // Only a DATA message is a tag answer. A notification here is the tag
        // leaving the field; anything else did not complete the exchange.
        let mt = (resp[0] >> codec::MSG_TYPE_BIT) & 0x03;
        if mt == codec::MSG_TYPE_NOTIFICATION {
            let gid = resp[0] & 0x0F;
            let oid = resp[1] & 0x3F;
            if gid == codec::GROUP_RF && oid == codec::RF_DEACTIVATE {
                return Err(Error::TagDeparted);
            }
            return Err(Error::Hal);
        }
        if mt != codec::MSG_TYPE_DATA {
            // Unexpected response type is transient; the notification branch
            // above remains a HAL error.
            return Err(Error::Transient);
        }
        codec::parse_t2t_read_payload(&resp[3..])
    }

    /// `WriteBinary` for a Type 2 Tag.
    pub fn write_binary(&mut self, address: u16, data: &[u8]) -> Result<(), Error> {
        if self.state == State::Discovering {
            if let Ok(resp) = self.transfer(Some(&codec::build_rf_deactivate_cmd()), READ_TIMEOUT) {
                if let Ok(parsed) = codec::parse_response(&resp) {
                    if codec::is_success(&parsed) || parsed.status == codec::STATUS_SEMANTIC_ERROR {
                        self.state = State::Idle;
                    }
                }
            }
        }
        if self.state != State::Present {
            return Err(Error::Hal);
        }
        if self.tags.is_empty() || !self.tag_selected {
            return Err(Error::Hal);
        }
        if self.tags[0].protocol != Protocol::T2T {
            return Err(Error::Hal);
        }

        let cmd = codec::build_t2t_write_cmd(address, data);
        let resp = self.data_exchange(&cmd)?;

        // A T2T WRITE is answered by a single ACK/NAK byte plus the trailing
        // status byte, so the result code is only at resp[3] for that length.
        if resp.len() == 3 + 2 {
            match resp[3] {
                codec::T2T_ACK => return Ok(()),
                codec::T2T_NAK_ARBITER => return Err(Error::ArbiterBusy),
                _ => {}
            }
        }
        // Invalid write response (neither ACK nor arbiter NAK).
        Err(Error::Transient)
    }

    /// Wait for the descriptor to become readable.
    pub fn await_readable(&mut self, timeout: Duration) -> Result<(), Error> {
        if self.fd < 0 {
            return Err(Error::Transient);
        }
        let mut fds = [libc::pollfd {
            fd: self.fd,
            events: libc::POLLIN,
            revents: 0,
        }];
        let n = poll_until_deadline(&mut fds, timeout, sys_poll).map_err(|_| Error::Hal)?;
        if n == 0 {
            return Err(Error::Timeout);
        }
        if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return Err(Error::Hal);
        }
        if fds[0].revents & libc::POLLIN == 0 {
            return Err(Error::Hal);
        }
        Ok(())
    }

    // ------------------------------------------------------------- internals

    fn cached_tags(&self) -> Vec<Tag> {
        if self.state == State::Present && !self.tags.is_empty() {
            self.tags.clone()
        } else {
            Vec::new()
        }
    }

    /// Send one DATA packet and return the controller's answer, following
    /// `CORE_CONN_CREDITS_NTF` through to the next message.
    ///
    /// `EINTR`/`EAGAIN` retries are handled inside [`Self::transfer`].
    fn data_exchange(&mut self, cmd: &[u8]) -> Result<Vec<u8>, Error> {
        let packet = codec::build_data_packet(cmd);
        let deadline = Instant::now() + READ_TIMEOUT;
        let mut resp = self.transfer(Some(&packet), READ_TIMEOUT)?;
        let mut credits = 0usize;
        while is_credit_notification(&resp) {
            credits += 1;
            if credits > MAX_CREDIT_NOTIFICATIONS {
                return Err(Error::Hal);
            }
            resp = self.handle_credit_notification(deadline)?;
        }
        Ok(resp)
    }

    /// Wait up to `deadline` for the message that follows a credit
    /// notification. Silence here means the tag left mid-exchange.
    fn handle_credit_notification(&mut self, deadline: Instant) -> Result<Vec<u8>, Error> {
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(Error::TagDeparted);
            }
            let resp = self.transfer(None, remaining)?;
            if !resp.is_empty() {
                return Ok(resp);
            }
        }
    }

    fn await_notification(&mut self, msg_id: u16, timeout: Duration) -> Result<(), Error> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(Error::TagDeparted);
            }
            let resp = self.transfer(None, remaining)?;
            if resp.len() >= 3 {
                let mt = (resp[0] >> codec::MSG_TYPE_BIT) & 0x03;
                if mt == codec::MSG_TYPE_NOTIFICATION {
                    let gid = resp[0] & 0x0F;
                    let oid = resp[1] & 0x3F;
                    if (u16::from(gid) << 8 | u16::from(oid)) == msg_id {
                        return Ok(());
                    }
                }
            }
        }
    }

    /// Send `tx`, then read one NCI message back. `None` means "read
    /// notifications only": the empty vector is a wait timeout, not an error.
    fn transfer(&mut self, tx: Option<&[u8]>, timeout: Duration) -> Result<Vec<u8>, Error> {
        let expecting_response = tx.is_some();
        if let Some(tx) = tx {
            self.write_packet(tx)?;
        }

        let deadline = Instant::now() + timeout;
        let mut fds = [libc::pollfd {
            fd: self.fd,
            events: libc::POLLIN,
            revents: 0,
        }];

        loop {
            if Instant::now() > deadline {
                return if expecting_response {
                    Err(Error::Timeout)
                } else {
                    Ok(Vec::new())
                };
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            // Floor the remaining time and clamp to at least 1 ms.
            let timeout_ms = (remaining.as_millis().min(i32::MAX as u128) as i32).max(1);
            let n = match sys_poll(&mut fds, timeout_ms) {
                Ok(n) => n,
                Err(e) if e.raw_os_error() == Some(libc::EINTR) => continue,
                Err(_) => return Err(Error::Hal),
            };
            if n == 0 {
                if !expecting_response {
                    return Ok(Vec::new());
                }
                continue;
            }

            // Header first, accumulating short reads and retrying EINTR,
            // EAGAIN/EWOULDBLOCK (via poll), and bounded ENXIO. EOF returns
            // immediately so a closed peer never spins until deadline.
            match read_exact_until_deadline(
                self.fd,
                &mut self.rx[..NCI_HEADER_SIZE],
                deadline,
                false,
                sys_read,
                sys_poll,
                sleep_us,
            ) {
                ReadExactOutcome::Complete => {}
                ReadExactOutcome::EmptyTimeout => {
                    return if expecting_response {
                        Err(Error::Timeout)
                    } else {
                        Ok(Vec::new())
                    };
                }
                ReadExactOutcome::PartialTimeout => {
                    self.flush_read_buffer();
                    return Err(Error::Hal);
                }
                ReadExactOutcome::Error => return Err(Error::Hal),
            }

            // Header validation.
            let mt = (self.rx[0] >> codec::MSG_TYPE_BIT) & 0x03;
            let pbf = self.rx[0] & 0x10;
            if mt == codec::MSG_TYPE_COMMAND || pbf != 0 {
                self.flush_read_buffer();
                return Err(Error::Hal);
            }
            if mt == codec::MSG_TYPE_DATA {
                if self.rx[1] != 0 {
                    self.flush_read_buffer();
                    return Err(Error::Hal);
                }
            } else if self.rx[1] & !0x3F != 0 {
                self.flush_read_buffer();
                return Err(Error::Hal);
            }

            let payload_len = self.rx[2] as usize;
            if payload_len > 0 {
                let dst = self
                    .rx
                    .get_mut(NCI_HEADER_SIZE..NCI_HEADER_SIZE + payload_len)
                    .ok_or(Error::Hal)?;
                match read_exact_until_deadline(
                    self.fd, dst, deadline, true, sys_read, sys_poll, sleep_us,
                ) {
                    ReadExactOutcome::Complete => {}
                    ReadExactOutcome::EmptyTimeout
                    | ReadExactOutcome::PartialTimeout
                    | ReadExactOutcome::Error => {
                        self.flush_read_buffer();
                        return Err(Error::Hal);
                    }
                }
            }

            let total = NCI_HEADER_SIZE + payload_len;
            // An unexpected controller reset is fatal for this exchange.
            if mt == codec::MSG_TYPE_NOTIFICATION {
                let gid = self.rx[0] & 0x0F;
                let oid = self.rx[1] & 0x3F;
                if gid == codec::GROUP_CORE && oid == codec::CORE_RESET {
                    return Err(Error::Hal);
                }
            }

            // While a DATA packet is outstanding, only credit notifications are
            // returned; stale notifications (e.g. a leftover activation) are
            // skipped so the caller never parses them as register data.
            if expecting_response
                && mt == codec::MSG_TYPE_NOTIFICATION
                && tx.is_some_and(|t| !t.is_empty() && (t[0] & 0xE0) == 0)
            {
                let gid = self.rx[0] & 0x0F;
                let oid = self.rx[1] & 0x3F;
                if gid == codec::GROUP_CORE && oid == codec::CORE_CONN_CREDITS {
                    return Ok(self.rx[..total].to_vec());
                }
                continue;
            }

            if expecting_response && mt == codec::MSG_TYPE_RESPONSE {
                return Ok(self.rx[..total].to_vec());
            }
            if mt == codec::MSG_TYPE_NOTIFICATION {
                if !expecting_response {
                    return Ok(self.rx[..total].to_vec());
                }
                continue;
            }
            if mt == codec::MSG_TYPE_DATA {
                return Ok(self.rx[..total].to_vec());
            }
        }
    }

    fn write_packet(&mut self, tx: &[u8]) -> Result<(), Error> {
        let mut last_err: Option<Error> = None;
        for i in 0..=I2C_MAX_RETRIES {
            let n = unsafe { libc::write(self.fd, tx.as_ptr() as *const libc::c_void, tx.len()) };
            if n == tx.len() as isize {
                return Ok(());
            }
            if n < 0 {
                let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                if (errno == libc::ENXIO || errno == libc::EAGAIN) && i < I2C_MAX_RETRIES {
                    sleep_us(I2C_RETRY_TIME_US);
                    continue;
                }
                return Err(Error::Hal);
            }
            // Incomplete write.
            last_err = Some(Error::Hal);
            if i < I2C_MAX_RETRIES {
                sleep_us(I2C_RETRY_TIME_US);
            }
        }
        Err(last_err.unwrap_or(Error::Hal))
    }

    /// Read and discard anything pending on the descriptor.
    fn flush_read_buffer(&mut self) {
        let mut buf = [0u8; NCI_BUFFER_SIZE];
        let deadline = Instant::now() + Duration::from_millis(100);
        while Instant::now() < deadline {
            let mut fds = [libc::pollfd {
                fd: self.fd,
                events: libc::POLLIN,
                revents: 0,
            }];
            match sys_poll(&mut fds, 0) {
                Ok(n) if n > 0 => {}
                _ => return,
            }
            let n =
                unsafe { libc::read(self.fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n == 0 {
                return;
            }
            if n < 0 {
                let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                if errno == libc::EAGAIN || errno == libc::EWOULDBLOCK {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                if errno == libc::EINTR {
                    continue;
                }
                return;
            }
        }
    }

    /// Returns `Ok(true)` on match, `Ok(false)` on confirmed value mismatch,
    /// and `Err` on transport/protocol errors (never treated as mismatch).
    fn check_param(&mut self, param_id: u16, expected: &[u8]) -> Result<bool, Error> {
        for _ in 0..PARAM_CHECK_RETRIES {
            let cmd = codec::build_core_get_config_cmd(param_id);
            let resp = self.transfer(Some(&cmd), READ_TIMEOUT)?;
            if resp.len() != 8 + expected.len()
                || resp[0] != 0x40
                || resp[1] != codec::CORE_GET_CONFIG
                || resp[3] != codec::STATUS_OK
                || resp[4] != 1
                || resp[5] != (param_id >> 8) as u8
                || resp[6] != (param_id & 0xFF) as u8
                || resp[7] != expected.len() as u8
            {
                return Err(Error::Hal);
            }
            if &resp[8..8 + expected.len()] == expected {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Returns `Ok(true)` on match, `Ok(false)` on confirmed value mismatch,
    /// and `Err` on transport/protocol errors (never treated as mismatch).
    fn check_rf_transition(&mut self, id: u8, offset: u8, expected: &[u8]) -> Result<bool, Error> {
        for _ in 0..PARAM_CHECK_RETRIES {
            let cmd = codec::build_rf_get_transition_cmd(id, offset);
            let resp = self.transfer(Some(&cmd), READ_TIMEOUT)?;
            if resp.len() != 5 + expected.len()
                || resp[0] != 0x4F
                || resp[1] != codec::PROP_RF_GET_TRANSITION
                || resp[3] != codec::STATUS_OK
                || resp[4] != expected.len() as u8
            {
                return Err(Error::Hal);
            }
            if &resp[5..5 + expected.len()] == expected {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl Drop for Pn7150 {
    fn drop(&mut self) {
        let _ = self.set_power(false);
        if self.fd >= 0 {
            unsafe { libc::close(self.fd) };
        }
    }
}

fn sleep_us(us: u64) {
    std::thread::sleep(Duration::from_micros(us));
}

fn is_credit_notification(resp: &[u8]) -> bool {
    resp.len() >= 3 && resp[0] == 0x60 && resp[1] == codec::CORE_CONN_CREDITS
}

#[derive(Debug, PartialEq, Eq)]
enum ReadExactOutcome {
    Complete,
    EmptyTimeout,
    PartialTimeout,
    Error,
}

fn sys_read(fd: c_int, dst: &mut [u8]) -> std::io::Result<usize> {
    let n = unsafe { libc::read(fd, dst.as_mut_ptr().cast(), dst.len()) };
    if n < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

fn poll_readable_until_deadline(
    fd: c_int,
    deadline: Instant,
    poll_fn: &mut impl FnMut(&mut [libc::pollfd], i32) -> std::io::Result<i32>,
) -> std::io::Result<bool> {
    let mut fds = [libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout_ms = remaining
            .as_nanos()
            .div_ceil(1_000_000)
            .min(i32::MAX as u128) as i32;
        match poll_fn(&mut fds, timeout_ms) {
            Ok(0) => return Ok(false),
            Ok(_) => return Ok(true),
            Err(e) if e.raw_os_error() == Some(libc::EINTR) => {}
            Err(e) => return Err(e),
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
    }
}

/// Read `dst.len()` bytes by accumulating short reads into `&mut dst[read..]`.
///
/// Retries `EINTR` immediately without consuming retry budget, polls `POLLIN`
/// using the remaining deadline on `EAGAIN`/`EWOULDBLOCK`, and bounds `ENXIO`
/// retries with `I2C_RETRY_TIME_US`.
fn read_exact_until_deadline(
    fd: c_int,
    dst: &mut [u8],
    deadline: Instant,
    poll_first: bool,
    mut read_fn: impl FnMut(c_int, &mut [u8]) -> std::io::Result<usize>,
    mut poll_fn: impl FnMut(&mut [libc::pollfd], i32) -> std::io::Result<i32>,
    mut sleep_fn: impl FnMut(u64),
) -> ReadExactOutcome {
    let mut read = 0usize;
    let mut enxio_retries = 0usize;
    let mut need_poll = poll_first;

    while read < dst.len() {
        if need_poll {
            match poll_readable_until_deadline(fd, deadline, &mut poll_fn) {
                Ok(true) => need_poll = false,
                Ok(false) => {
                    return if read == 0 {
                        ReadExactOutcome::EmptyTimeout
                    } else {
                        ReadExactOutcome::PartialTimeout
                    };
                }
                Err(_) => return ReadExactOutcome::Error,
            }
        }

        match read_fn(fd, &mut dst[read..]) {
            Ok(0) => return ReadExactOutcome::Error,
            Ok(n) => {
                read += n;
                enxio_retries = 0;
                if read < dst.len() {
                    need_poll = true;
                }
            }
            Err(e) => match e.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(errno) if errno == libc::EAGAIN || errno == libc::EWOULDBLOCK => {
                    if Instant::now() >= deadline {
                        return if read == 0 {
                            ReadExactOutcome::EmptyTimeout
                        } else {
                            ReadExactOutcome::PartialTimeout
                        };
                    }
                    need_poll = true;
                }
                Some(libc::ENXIO) if enxio_retries < I2C_MAX_RETRIES => {
                    enxio_retries += 1;
                    sleep_fn(I2C_RETRY_TIME_US);
                }
                _ => return ReadExactOutcome::Error,
            },
        }
    }

    ReadExactOutcome::Complete
}

/// Poll with a millisecond timeout; `-1` blocks forever.
///
/// Reports `BrokenPipe` when a descriptor reports `POLLERR`/`POLLNVAL`, or
/// `POLLHUP` with no readable data (`POLLIN`), so callers exit immediately
/// instead of spinning on a hung-up peer.
fn sys_poll(fds: &mut [libc::pollfd], timeout_ms: i32) -> std::io::Result<i32> {
    let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
    if n < 0 {
        Err(std::io::Error::last_os_error())
    } else if n > 0
        && fds.iter().any(|p| {
            (p.revents & (libc::POLLERR | libc::POLLNVAL) != 0)
                || (p.revents & libc::POLLHUP != 0 && p.revents & libc::POLLIN == 0)
        })
    {
        Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "descriptor hangup or error",
        ))
    } else {
        Ok(n)
    }
}

/// Retry a `poll` across `EINTR` until its deadline elapses.
///
/// Sets a deadline `timeout` from now; an interrupted poll that crosses it
/// returns `Ok(0)` without extending the deadline.
fn poll_until_deadline(
    fds: &mut [libc::pollfd],
    timeout: Duration,
    mut poll: impl FnMut(&mut [libc::pollfd], i32) -> std::io::Result<i32>,
) -> std::io::Result<i32> {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout_ms = remaining
            .as_nanos()
            .div_ceil(1_000_000)
            .min(i32::MAX as u128) as i32;
        match poll(fds, timeout_ms) {
            Ok(n) => return Ok(n),
            Err(e) if e.raw_os_error() == Some(libc::EINTR) => {}
            Err(e) => return Err(e),
        }
        if Instant::now() >= deadline {
            return Ok(0);
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/hal.rs"]
mod tests;
