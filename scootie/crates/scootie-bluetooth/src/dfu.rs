//! nRF52 firmware: version comparison, the shipped DFU zip pair and the staged
//! update plan.
//!
//! The plan queues the bootloader stage only when the installed bootloader is
//! older than the shipped one, and always queues the application stage. The
//! shipped versions are read out of the Nordic DFU zips' init packets; those
//! entries are stored (not deflated) in every zip `nrfutil` produces, so the
//! reader is a std-only central-directory walk with no decompressor.

use std::fmt;
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

/// Typed error for DFU version parsing, zip inspection, and serial probe
/// protocol decoding.
#[derive(Debug)]
pub enum DfuError {
    Version(String),
    Io { context: String, source: io::Error },
    Zip(String),
    InitPacket(String),
    Slip(SlipError),
    Protocol(String),
}

impl fmt::Display for DfuError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Version(msg) | Self::Zip(msg) | Self::InitPacket(msg) | Self::Protocol(msg) => {
                f.write_str(msg)
            }
            Self::Io { context, source } => write!(f, "{context}: {source}"),
            Self::Slip(err) => write!(f, "reading response: {err}"),
        }
    }
}

impl std::error::Error for DfuError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Slip(err) => Some(err),
            _ => None,
        }
    }
}

impl From<SlipError> for DfuError {
    fn from(err: SlipError) -> Self {
        Self::Slip(err)
    }
}

// ------------------------------------------------------------------ versions

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirmwareVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
    /// Optional build number (`-1` in `v2.0.0-1-ls`).
    pub build: u32,
    /// Optional suffix (`ls` in `v2.0.0-ls`).
    pub suffix: String,
    /// Semver build metadata after `+`; ignored in comparisons.
    pub build_metadata: String,
    pub raw: String,
}

/// Minimum firmware the service will accept.
pub const MIN_MAJOR: u32 = 1;
pub const MIN_MINOR: u32 = 0;
pub const MIN_PATCH: u32 = 0;

impl FirmwareVersion {
    /// Parse `v1.12.0`, `1.12.0`, `v2.0.0-1-ls`, `v1.12.0+alarm`.
    pub fn parse(s: &str) -> Result<FirmwareVersion, DfuError> {
        if s.is_empty() {
            return Err(DfuError::Version("version string is empty".into()));
        }
        let raw = s.to_string();
        let mut body = s.strip_prefix('v').unwrap_or(s);
        let mut build_metadata = String::new();
        if let Some(i) = body.find('+') {
            build_metadata = body[i + 1..].to_string();
            body = &body[..i];
        }
        let parts: Vec<&str> = body.split('.').collect();
        if parts.len() != 3 {
            return Err(DfuError::Version(format!(
                "invalid version format: expected major.minor.patch, got {raw}"
            )));
        }
        let major = parts[0]
            .parse::<u32>()
            .map_err(|e| DfuError::Version(format!("invalid major version: {e}")))?;
        let minor = parts[1]
            .parse::<u32>()
            .map_err(|e| DfuError::Version(format!("invalid minor version: {e}")))?;
        let patch_parts: Vec<&str> = parts[2].split('-').collect();
        let patch = patch_parts[0]
            .parse::<u32>()
            .map_err(|e| DfuError::Version(format!("invalid patch version: {e}")))?;
        let mut build = 0;
        let mut suffix = String::new();
        for part in &patch_parts[1..] {
            if part.is_empty() {
                continue;
            }
            if build == 0 {
                if let Ok(n) = part.parse::<u32>() {
                    build = n;
                    continue;
                }
            }
            if suffix.is_empty() {
                suffix = (*part).to_string();
            } else {
                suffix.push('-');
                suffix.push_str(part);
            }
        }
        Ok(FirmwareVersion {
            major,
            minor,
            patch,
            build,
            suffix,
            build_metadata,
            raw,
        })
    }

    /// True when this version belongs to the Scootie (`-sct`) firmware lineage.
    pub fn is_scootie(&self) -> bool {
        self.suffix.split('-').any(|part| part == "sct")
    }

    /// `-1` / `0` / `1` by major, minor, patch, build (suffix and metadata ignored).
    pub fn compare(&self, other: &FirmwareVersion) -> i32 {
        for (a, b) in [
            (self.major, other.major),
            (self.minor, other.minor),
            (self.patch, other.patch),
            (self.build, other.build),
        ] {
            if a < b {
                return -1;
            }
            if a > b {
                return 1;
            }
        }
        0
    }

    /// Release ordering across firmware lineages: Scootie (`-sct`) always
    /// outranks pre-Scootie firmwares (unsuffixed stock builds, `-ls` builds,
    /// etc.) regardless of numeric version; within the same lineage compares
    /// `(major, minor, patch, build)`.
    pub fn compare_release(&self, other: &FirmwareVersion) -> std::cmp::Ordering {
        (
            self.is_scootie(),
            self.major,
            self.minor,
            self.patch,
            self.build,
        )
            .cmp(&(
                other.is_scootie(),
                other.major,
                other.minor,
                other.patch,
                other.build,
            ))
    }

    /// Whether `self` (the shipped target) should replace `installed`:
    /// - Scootie (`-sct`) always migrates non-`-sct` firmware (`v1.12.0`,
    ///   `v2.x.x-ls`, …) even when the prior numeric version is higher;
    /// - non-`-sct` firmware never downgrades an installed `-sct` firmware;
    /// - within the same lineage, a higher base version or an equal base with
    ///   different `+build_metadata` (`v1.12.0` → `v1.12.0+alarm`) triggers an
    ///   update.
    pub fn is_newer_than(&self, installed: &FirmwareVersion) -> bool {
        match self.compare_release(installed) {
            std::cmp::Ordering::Greater => true,
            std::cmp::Ordering::Equal => self.build_metadata != installed.build_metadata,
            std::cmp::Ordering::Less => false,
        }
    }

    pub fn is_compatible(&self) -> bool {
        (self.major, self.minor, self.patch) >= (MIN_MAJOR, MIN_MINOR, MIN_PATCH)
    }
}

impl fmt::Display for FirmwareVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "v{}.{}.{}", self.major, self.minor, self.patch)?;
        if self.build > 0 {
            write!(f, "-{}", self.build)?;
        }
        if !self.suffix.is_empty() {
            write!(f, "-{}", self.suffix)?;
        }
        if !self.build_metadata.is_empty() {
            write!(f, "+{}", self.build_metadata)?;
        }
        Ok(())
    }
}

// ------------------------------------------------------------------ zip pair

/// The `-bl-` and `-app-` halves of one release, shipped in the firmware dir.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZipPair {
    pub version: String,
    pub bl_path: PathBuf,
    pub app_path: PathBuf,
}

/// Scan `dir` for `<prefix>-(bl|app)-<version>.zip` pairs and return the highest
/// version where both halves exist. A missing dir is "no firmware", not an error.
pub fn find_latest_zip_pair(dir: &Path) -> Option<ZipPair> {
    let entries = std::fs::read_dir(dir).ok()?;
    // (prefix, version) -> (bl, app)
    let mut pairs: std::collections::BTreeMap<
        (String, String),
        (Option<PathBuf>, Option<PathBuf>),
    > = std::collections::BTreeMap::new();
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some((prefix, kind, version)) = split_dfu_name(&name) else {
            continue;
        };
        let slot = pairs.entry((prefix, version)).or_default();
        if kind == "bl" {
            slot.0 = Some(e.path());
        } else {
            slot.1 = Some(e.path());
        }
    }
    let mut best: Option<(FirmwareVersion, ZipPair)> = None;
    for ((_, version), (bl, app)) in pairs {
        let (Some(bl_path), Some(app_path)) = (bl, app) else {
            continue;
        };
        let Ok(parsed) = FirmwareVersion::parse(&version) else {
            continue;
        };
        if best
            .as_ref()
            .is_none_or(|(b, _)| parsed.compare_release(b) == std::cmp::Ordering::Greater)
        {
            best = Some((
                parsed,
                ZipPair {
                    version,
                    bl_path,
                    app_path,
                },
            ));
        }
    }
    best.map(|(_, p)| p)
}

/// `^(.+)-(bl|app)-(v[^/]+)\.zip$` → `(prefix, kind, version)`. The regex's
/// greedy `(.+)` backtracks from the right, so scan every `-bl-`/`-app-`
/// occurrence and take the rightmost one whose remainder is a `v…` version
/// (a prefix may itself contain `-app-`, and a later separator may leave a
/// non-version remainder).
fn split_dfu_name(name: &str) -> Option<(String, String, String)> {
    let stem = name.strip_suffix(".zip")?;
    let mut best: Option<(usize, &str, &str)> = None;
    for (sep, kind) in [("-bl-", "bl"), ("-app-", "app")] {
        let mut from = 0;
        while let Some(rel) = stem[from..].find(sep) {
            let idx = from + rel;
            let prefix = &stem[..idx];
            let version = &stem[idx + sep.len()..];
            // `.+` needs a non-empty prefix; `v[^/]+` needs a non-empty tail.
            if !prefix.is_empty()
                && version.len() > 1
                && version.starts_with('v')
                && best.is_none_or(|(b, _, _)| idx > b)
            {
                best = Some((idx, kind, version));
            }
            from = idx + 1;
        }
    }
    best.map(|(idx, kind, version)| {
        (
            stem[..idx].to_string(),
            kind.to_string(),
            version.to_string(),
        )
    })
}

// ------------------------------------------------------------------ init packets

/// `FwType` from Nordic's `dfu-cc.proto`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FwType {
    Application,
    SoftDevice,
    Bootloader,
    SoftDeviceBootloader,
    Unknown(u32),
}

impl FwType {
    fn from_raw(v: u32) -> FwType {
        match v {
            0 => FwType::Application,
            1 => FwType::SoftDevice,
            2 => FwType::Bootloader,
            3 => FwType::SoftDeviceBootloader,
            other => FwType::Unknown(other),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InitPacketInfo {
    pub fw_version: u32,
    pub fw_type: FwType,
}

/// The `.dat` init packets inside one DFU zip, keyed by entry name.
#[derive(Clone, Debug, Default)]
pub struct ZipDfuInfo {
    pub init_packets: Vec<(String, InitPacketInfo)>,
}

impl ZipDfuInfo {
    pub fn application(&self) -> Option<InitPacketInfo> {
        self.init_packets
            .iter()
            .map(|(_, i)| *i)
            .find(|i| i.fw_type == FwType::Application)
    }

    pub fn bootloader(&self) -> Option<InitPacketInfo> {
        self.init_packets
            .iter()
            .map(|(_, i)| *i)
            .find(|i| matches!(i.fw_type, FwType::SoftDeviceBootloader | FwType::Bootloader))
    }
}

/// Parse every `.dat` init packet in a Nordic DFU zip.
pub fn parse_zip_dfu_info(path: &Path) -> Result<ZipDfuInfo, DfuError> {
    let entries = read_stored_entries(path, ".dat")?;
    let mut info = ZipDfuInfo::default();
    for (name, data) in entries {
        let packet = parse_init_packet(&data).map_err(|e| {
            DfuError::InitPacket(format!("parsing {name} in {}: {e}", path.display()))
        })?;
        info.init_packets.push((name, packet));
    }
    Ok(info)
}

/// Walk `Packet → signed_command(2) → command(1) → init(2)` and read
/// `fw_version(1)` and `type(4)` out of `InitCommand`. No signature check — the
/// bootloader does that during the real transaction.
pub fn parse_init_packet(data: &[u8]) -> Result<InitPacketInfo, DfuError> {
    let signed = find_len_delim(data, 2)
        .map_err(|e| DfuError::InitPacket(format!("read Packet.signed_command: {e}")))?;
    let command = find_len_delim(signed, 1)
        .map_err(|e| DfuError::InitPacket(format!("read SignedCommand.command: {e}")))?;
    let init = find_len_delim(command, 2)
        .map_err(|e| DfuError::InitPacket(format!("read Command.init: {e}")))?;
    let fw_version = find_varint(init, 1)
        .map_err(|e| DfuError::InitPacket(format!("read InitCommand.fw_version: {e}")))?;
    let fw_type = find_varint(init, 4)
        .map_err(|e| DfuError::InitPacket(format!("read InitCommand.type: {e}")))?;
    Ok(InitPacketInfo {
        fw_version: fw_version as u32,
        fw_type: FwType::from_raw(fw_type as u32),
    })
}

fn read_varint(data: &[u8], mut at: usize) -> Result<(u64, usize), DfuError> {
    let mut result: u64 = 0;
    let mut shift = 0;
    loop {
        if at >= data.len() {
            return Err(DfuError::InitPacket("varint truncated".into()));
        }
        let b = data[at];
        at += 1;
        result |= ((b & 0x7F) as u64) << shift;
        if b & 0x80 == 0 {
            return Ok((result, at));
        }
        shift += 7;
        if shift >= 63 {
            return Err(DfuError::InitPacket("varint too long".into()));
        }
    }
}

fn find_varint(data: &[u8], target: u32) -> Result<u64, DfuError> {
    let mut at = 0;
    while at < data.len() {
        let (tag, next) = read_varint(data, at)?;
        at = next;
        let field = (tag >> 3) as u32;
        match tag & 7 {
            0 => {
                let (v, next) = read_varint(data, at)?;
                at = next;
                if field == target {
                    return Ok(v);
                }
            }
            2 => {
                let (len, next) = read_varint(data, at)?;
                let len = usize::try_from(len).map_err(|_| {
                    DfuError::InitPacket(format!("length-delimited field {field} out of bounds"))
                })?;
                at = next.checked_add(len).ok_or_else(|| {
                    DfuError::InitPacket(format!("length-delimited field {field} out of bounds"))
                })?;
                if at > data.len() {
                    return Err(DfuError::InitPacket(format!(
                        "length-delimited field {field} out of bounds"
                    )));
                }
            }
            1 => {
                at = at.checked_add(8).ok_or_else(|| {
                    DfuError::InitPacket(format!("fixed64 field {field} out of bounds"))
                })?;
            }
            5 => {
                at = at.checked_add(4).ok_or_else(|| {
                    DfuError::InitPacket(format!("fixed32 field {field} out of bounds"))
                })?;
            }
            w => {
                return Err(DfuError::InitPacket(format!(
                    "unsupported wire type {w} for field {field}"
                )))
            }
        }
    }
    Err(DfuError::InitPacket(format!("field {target} not found")))
}

fn find_len_delim(data: &[u8], target: u32) -> Result<&[u8], DfuError> {
    let mut at = 0;
    while at < data.len() {
        let (tag, next) = read_varint(data, at)?;
        at = next;
        let field = (tag >> 3) as u32;
        match tag & 7 {
            0 => {
                let (_, next) = read_varint(data, at)?;
                at = next;
            }
            2 => {
                let (len, next) = read_varint(data, at)?;
                let len = usize::try_from(len).map_err(|_| {
                    DfuError::InitPacket(format!("length-delimited field {field} out of bounds"))
                })?;
                let start = next;
                let end = start.checked_add(len).ok_or_else(|| {
                    DfuError::InitPacket(format!("length-delimited field {field} out of bounds"))
                })?;
                let slice = data.get(start..end).ok_or_else(|| {
                    DfuError::InitPacket(format!("length-delimited field {field} out of bounds"))
                })?;
                if field == target {
                    return Ok(slice);
                }
                at = end;
            }
            1 => {
                at = at.checked_add(8).ok_or_else(|| {
                    DfuError::InitPacket(format!("fixed64 field {field} out of bounds"))
                })?;
            }
            5 => {
                at = at.checked_add(4).ok_or_else(|| {
                    DfuError::InitPacket(format!("fixed32 field {field} out of bounds"))
                })?;
            }
            w => {
                return Err(DfuError::InitPacket(format!(
                    "unsupported wire type {w} for field {field}"
                )))
            }
        }
    }
    Err(DfuError::InitPacket(format!("field {target} not found")))
}

fn read_u16_le(buf: &[u8], offset: usize) -> Option<u16> {
    let end = offset.checked_add(2)?;
    let bytes: [u8; 2] = buf.get(offset..end)?.try_into().ok()?;
    Some(u16::from_le_bytes(bytes))
}

fn read_u32_le(buf: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let bytes: [u8; 4] = buf.get(offset..end)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

/// Read the **stored** (method 0) entries of a zip whose name ends with
/// `suffix`, by walking the central directory. Deflated entries are an error:
/// every nrfutil DFU zip stores its `.dat`/`manifest.json`, and refusing loudly
/// beats silently reporting "no firmware".
fn read_stored_entries(path: &Path, suffix: &str) -> Result<Vec<(String, Vec<u8>)>, DfuError> {
    let buf = std::fs::read(path).map_err(|source| DfuError::Io {
        context: format!("reading {}", path.display()),
        source,
    })?;
    read_stored_entries_from_bytes(&buf, suffix)
        .map_err(|e| DfuError::Zip(format!("{}: {e}", path.display())))
}

fn read_stored_entries_from_bytes(
    buf: &[u8],
    suffix: &str,
) -> Result<Vec<(String, Vec<u8>)>, DfuError> {
    let cd = central_directory(buf)
        .ok_or_else(|| DfuError::Zip("no end-of-central-directory".to_string()))?;
    let mut out = Vec::new();
    for e in cd {
        if !e.name.ends_with(suffix) {
            continue;
        }
        if e.method != 0 {
            return Err(DfuError::Zip(format!(
                "entry {} uses compression method {}; only stored DFU entries are read",
                e.name, e.method
            )));
        }
        let lh = usize::try_from(e.local_offset)
            .map_err(|_| DfuError::Zip(format!("bad local header for {}", e.name)))?;
        let header_end = lh
            .checked_add(30)
            .ok_or_else(|| DfuError::Zip(format!("bad local header for {}", e.name)))?;
        if header_end > buf.len() || read_u32_le(buf, lh) != Some(0x0403_4b50) {
            return Err(DfuError::Zip(format!("bad local header for {}", e.name)));
        }
        let name_len = read_u16_le(
            buf,
            lh.checked_add(26)
                .ok_or_else(|| DfuError::Zip(format!("bad local header for {}", e.name)))?,
        )
        .ok_or_else(|| DfuError::Zip(format!("bad local header for {}", e.name)))?
            as usize;
        let extra_len = read_u16_le(
            buf,
            lh.checked_add(28)
                .ok_or_else(|| DfuError::Zip(format!("bad local header for {}", e.name)))?,
        )
        .ok_or_else(|| DfuError::Zip(format!("bad local header for {}", e.name)))?
            as usize;
        let start = header_end
            .checked_add(name_len)
            .and_then(|v| v.checked_add(extra_len))
            .ok_or_else(|| DfuError::Zip(format!("entry {} runs past EOF", e.name)))?;
        let compressed_size = usize::try_from(e.compressed_size)
            .map_err(|_| DfuError::Zip(format!("entry {} runs past EOF", e.name)))?;
        let end = start
            .checked_add(compressed_size)
            .ok_or_else(|| DfuError::Zip(format!("entry {} runs past EOF", e.name)))?;
        let data = buf
            .get(start..end)
            .ok_or_else(|| DfuError::Zip(format!("entry {} runs past EOF", e.name)))?;
        out.push((e.name, data.to_vec()));
    }
    Ok(out)
}

struct CdEntry {
    name: String,
    method: u16,
    compressed_size: u32,
    local_offset: u32,
}

fn central_directory(buf: &[u8]) -> Option<Vec<CdEntry>> {
    if buf.len() < 22 {
        return None;
    }
    // EOCD sits at the end, after an optional comment (≤ 65535).
    let max_eocd = buf.len() - 22;
    let min = buf.len().saturating_sub(22 + 65535);
    let eocd = (min..=max_eocd)
        .rev()
        .find(|&i| read_u32_le(buf, i) == Some(0x0605_4b50))?;
    let count = read_u16_le(buf, eocd.checked_add(10)?)? as usize;
    let cd_offset = usize::try_from(read_u32_le(buf, eocd.checked_add(16)?)?).ok()?;

    let mut at = cd_offset;
    let mut out = Vec::with_capacity(count.min(buf.len() / 46));
    for _ in 0..count {
        let name_start = at.checked_add(46)?;
        if name_start > buf.len() || read_u32_le(buf, at) != Some(0x0201_4b50) {
            return None;
        }
        let method = read_u16_le(buf, at.checked_add(10)?)?;
        let compressed_size = read_u32_le(buf, at.checked_add(20)?)?;
        let name_len = read_u16_le(buf, at.checked_add(28)?)? as usize;
        let extra_len = read_u16_le(buf, at.checked_add(30)?)? as usize;
        let comment_len = read_u16_le(buf, at.checked_add(32)?)? as usize;
        let local_offset = read_u32_le(buf, at.checked_add(42)?)?;
        let name_end = name_start.checked_add(name_len)?;
        let name = String::from_utf8_lossy(buf.get(name_start..name_end)?).into_owned();
        out.push(CdEntry {
            name,
            method,
            compressed_size,
            local_offset,
        });
        at = name_end.checked_add(extra_len)?.checked_add(comment_len)?;
    }
    Some(out)
}

// ------------------------------------------------------------------ plan

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DfuStage {
    /// `"bootloader+softdevice"` or `"application"`.
    pub label: &'static str,
    pub path: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DfuPlan {
    pub version: String,
    pub stages: Vec<DfuStage>,
}

/// The bootloader stage is queued only when the installed bootloader is older
/// than the shipped one; the application stage is always queued (we only reach
/// here after the user-facing version comparison said an update is needed).
pub fn build_dfu_plan(pair: &ZipPair, current_bl: u32, target_bl: u32, target_app: u32) -> DfuPlan {
    let _ = target_app; // available for logging only; does not gate the stage
    let mut stages = Vec::new();
    if current_bl < target_bl {
        stages.push(DfuStage {
            label: "bootloader+softdevice",
            path: pair.bl_path.clone(),
        });
    }
    stages.push(DfuStage {
        label: "application",
        path: pair.app_path.clone(),
    });
    DfuPlan {
        version: pair.version.clone(),
        stages,
    }
}

impl DfuPlan {
    /// `"<version>: <stage> → <stage>"` (`DFUPlan.Summary`).
    pub fn summary(&self) -> String {
        if self.stages.is_empty() {
            return format!("{}: up to date", self.version);
        }
        let labels: Vec<&str> = self.stages.iter().map(|s| s.label).collect();
        format!("{}: {}", self.version, labels.join(" → "))
    }
}

// ------------------------------------------------------------------ DFU serial wire format

// Nordic Secure DFU serial opcodes. The bootloader, not the
// application firmware, speaks this protocol: the nRF must already be in DFU
// mode, and the port is opened at 115200.
pub const NRF_DFU_OP_FIRMWARE_VERSION: u8 = 0x0B;
pub const NRF_DFU_OP_RESPONSE: u8 = 0x60;
pub const NRF_DFU_RES_CODE_SUCCESS: u8 = 0x01;

/// Bootloader image index passed to `GET_FIRMWARE_VERSION`.
pub const NRF_DFU_IMAGE_IDX_BOOTLOADER: u8 = 0;

/// SLIP framing bytes.
pub const SLIP_END: u8 = 0xC0;
pub const SLIP_ESC: u8 = 0xDB;
pub const SLIP_ESC_END: u8 = 0xDC;
pub const SLIP_ESC_ESC: u8 = 0xDD;

/// The decoded response to `NRF_DFU_OP_FIRMWARE_VERSION`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DfuFirmwareVersionInfo {
    pub image_type: u8,
    pub version: u32,
    pub addr: u32,
    pub length: u32,
}

/// Wrap a payload in SLIP framing, escaping any `0xC0`/`0xDB` in the payload
/// and appending a single `0xC0` end marker (`slipEncode`).
pub fn slip_encode(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 2);
    for &b in payload {
        match b {
            SLIP_END => out.extend_from_slice(&[SLIP_ESC, SLIP_ESC_END]),
            SLIP_ESC => out.extend_from_slice(&[SLIP_ESC, SLIP_ESC_ESC]),
            _ => out.push(b),
        }
    }
    out.push(SLIP_END);
    out
}

#[derive(Debug, PartialEq, Eq)]
pub enum SlipError {
    /// EOF before the first payload byte (an idle, healthy peer).
    Eof,
    /// EOF in the middle of a packet.
    Truncated(usize),
    BadEscape(u8),
    /// `out` reached `max_size` before a terminating `0xC0` (`slipReadPacket`'s
    /// `for len(out) < maxSize` bound, so a payload of exactly `max_size` also
    /// fails before its end marker is read).
    TooLarge(usize),
}

impl fmt::Display for SlipError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SlipError::Eof => f.write_str("EOF"),
            SlipError::Truncated(n) => write!(f, "SLIP packet truncated: {n} bytes before EOF"),
            SlipError::BadEscape(b) => write!(f, "bad SLIP escape: 0xDB 0x{b:02x}"),
            SlipError::TooLarge(n) => write!(f, "SLIP packet exceeded {n} bytes"),
        }
    }
}

impl std::error::Error for SlipError {}

/// Read SLIP-framed bytes until a complete packet is recovered (terminated by
/// `0xC0`) or `max_size` bytes have been buffered, skipping leading end
/// markers. Reads one byte at a time over the serial port, so a reader that
/// returns `Ok(0)` between frames is indistinguishable from EOF (std's `Read`
/// contract).
pub fn slip_read_packet<R: Read>(r: &mut R, max_size: usize) -> Result<Vec<u8>, SlipError> {
    let mut buf = [0u8; 1];
    let mut out = Vec::with_capacity(32);
    let mut in_escape = false;
    while out.len() < max_size {
        let n = match r.read(&mut buf) {
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => 0,
            Err(_) => {
                return Err(SlipError::Truncated(out.len()));
            }
        };
        if n == 0 {
            return if out.is_empty() && !in_escape {
                Err(SlipError::Eof)
            } else {
                Err(SlipError::Truncated(out.len()))
            };
        }
        let b = buf[0];
        if in_escape {
            match b {
                SLIP_ESC_END => out.push(SLIP_END),
                SLIP_ESC_ESC => out.push(SLIP_ESC),
                other => return Err(SlipError::BadEscape(other)),
            }
            in_escape = false;
            continue;
        }
        match b {
            SLIP_END => {
                if !out.is_empty() {
                    return Ok(out);
                }
                // Leading end marker — consume and keep reading.
            }
            SLIP_ESC => in_escape = true,
            _ => out.push(b),
        }
    }
    Err(SlipError::TooLarge(max_size))
}

/// Validate and decode the 16-byte `GET_FIRMWARE_VERSION` response
/// (`parseDFUFirmwareVersionResponse`).
///
/// Byte 0 `0x60`, byte 1 `0x0B`, byte 2 result code (0x01 = success), byte 3
/// image type, bytes 4..8 version, 8..12 address, 12..16 length, all LE.
pub fn parse_firmware_version_response(packet: &[u8]) -> Result<DfuFirmwareVersionInfo, DfuError> {
    if packet.len() < 16 {
        return Err(DfuError::Protocol(format!(
            "response too short: {} bytes (expected 16)",
            packet.len()
        )));
    }
    if packet[0] != NRF_DFU_OP_RESPONSE {
        return Err(DfuError::Protocol(format!(
            "unexpected response marker 0x{:02x} (expected 0x{:02x})",
            packet[0], NRF_DFU_OP_RESPONSE
        )));
    }
    if packet[1] != NRF_DFU_OP_FIRMWARE_VERSION {
        return Err(DfuError::Protocol(format!(
            "response for wrong opcode 0x{:02x} (expected 0x{:02x})",
            packet[1], NRF_DFU_OP_FIRMWARE_VERSION
        )));
    }
    if packet[2] != NRF_DFU_RES_CODE_SUCCESS {
        return Err(DfuError::Protocol(format!(
            "bootloader returned result code 0x{:02x}",
            packet[2]
        )));
    }
    let (Some(version), Some(addr), Some(length)) = (
        read_u32_le(packet, 4),
        read_u32_le(packet, 8),
        read_u32_le(packet, 12),
    ) else {
        return Err(DfuError::Protocol(format!(
            "response too short: {} bytes (expected 16)",
            packet.len()
        )));
    };
    Ok(DfuFirmwareVersionInfo {
        image_type: packet[3],
        version,
        addr,
        length,
    })
}

/// One `GET_FIRMWARE_VERSION` exchange over an already-open DFU serial port.
/// The OS port open/close is handled by the caller on target hardware.
pub fn query_firmware_version<W: Write, R: Read>(
    writer: &mut W,
    reader: &mut R,
    image_idx: u8,
) -> Result<DfuFirmwareVersionInfo, DfuError> {
    writer
        .write_all(&slip_encode(&[NRF_DFU_OP_FIRMWARE_VERSION, image_idx]))
        .map_err(|source| DfuError::Io {
            context: "writing request".into(),
            source,
        })?;
    let packet = slip_read_packet(reader, 64)?;
    parse_firmware_version_response(&packet)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_eocd(count: u16, cd_offset: u32) -> Vec<u8> {
        let mut eocd = vec![0u8; 22];
        eocd[0..4].copy_from_slice(&0x0605_4b50u32.to_le_bytes());
        eocd[10..12].copy_from_slice(&count.to_le_bytes());
        eocd[16..20].copy_from_slice(&cd_offset.to_le_bytes());
        eocd
    }

    fn make_cd_entry(
        name: &[u8],
        method: u16,
        compressed_size: u32,
        local_offset: u32,
        extra_len: u16,
        comment_len: u16,
    ) -> Vec<u8> {
        let mut cd = vec![0u8; 46];
        cd[0..4].copy_from_slice(&0x0201_4b50u32.to_le_bytes());
        cd[10..12].copy_from_slice(&method.to_le_bytes());
        cd[20..24].copy_from_slice(&compressed_size.to_le_bytes());
        cd[28..30].copy_from_slice(&(name.len() as u16).to_le_bytes());
        cd[30..32].copy_from_slice(&extra_len.to_le_bytes());
        cd[32..34].copy_from_slice(&comment_len.to_le_bytes());
        cd[42..46].copy_from_slice(&local_offset.to_le_bytes());
        cd.extend_from_slice(name);
        cd
    }

    #[test]
    fn zip_parser_rejects_short_and_truncated_buffers_without_panicking() {
        for len in 0..22 {
            let buf = vec![0x50u8; len];
            assert!(central_directory(&buf).is_none(), "len={len}");
            assert!(read_stored_entries_from_bytes(&buf, ".dat").is_err());
        }
        // Buffer < 22 starting with EOCD magic must not index out of bounds.
        let mut short_magic = vec![0u8; 10];
        short_magic[0..4].copy_from_slice(&0x0605_4b50u32.to_le_bytes());
        assert!(central_directory(&short_magic).is_none());
    }

    #[test]
    fn zip_parser_rejects_overflowing_offsets_and_sizes() {
        // 1. cd_offset = u32::MAX (would wrap `at + 46` on 32-bit targets).
        let buf = make_eocd(1, u32::MAX);
        assert!(central_directory(&buf).is_none());

        // 2. Central directory claims huge entry count (must not OOM on reserve).
        let buf = make_eocd(u16::MAX, 0);
        assert!(central_directory(&buf).is_none());

        // 3. Valid CD entry with local_offset = u32::MAX (would wrap `lh + 30` on 32-bit).
        let mut buf = make_cd_entry(b"app.dat", 0, 4, u32::MAX, 0, 0);
        buf.extend_from_slice(&make_eocd(1, 0));
        assert!(read_stored_entries_from_bytes(&buf, ".dat").is_err());

        // 4. Valid local header with compressed_size = u32::MAX (would wrap `start + size`).
        let mut local = vec![0u8; 30];
        local[0..4].copy_from_slice(&0x0403_4b50u32.to_le_bytes());
        local[26..28].copy_from_slice(&7u16.to_le_bytes());
        local.extend_from_slice(b"app.dat");
        let cd_offset = local.len() as u32;
        local.extend_from_slice(&make_cd_entry(b"app.dat", 0, u32::MAX, 0, 0, 0));
        local.extend_from_slice(&make_eocd(1, cd_offset));
        assert!(read_stored_entries_from_bytes(&local, ".dat").is_err());

        // 5. CD entry with overflowing name_len/extra_len/comment_len.
        let mut cd = make_cd_entry(b"a.dat", 0, 0, 0, u16::MAX, u16::MAX);
        cd.extend_from_slice(&make_cd_entry(b"b.dat", 0, 0, 0, 0, 0));
        let mut buf = cd;
        buf.extend_from_slice(&make_eocd(2, 0));
        assert!(central_directory(&buf).is_none());
    }
}
