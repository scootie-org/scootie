//! The U-Boot boot region: asset verification, region selection and the
//! durable attempt record.
//!
//! The kernel, DTB, initramfs and `/os.squashfs` are slot payload installed by
//! SWUpdate (except for the U-Boot image), so the only thing left for the
//! update service to write is the raw i.MX U-Boot image at byte 1024 of the
//! eMMC user area (or, for an explicit boot-partition target,
//! `/dev/mmcblkNboot0` behind `force_ro`).
//!
//! Everything here is pure: the file-system and block-device calls live in
//! `src/lib.rs`, which is the only place a real region is opened. The
//! order is deliberate and fail-closed:
//!
//! ```text
//! manifest.sha256 ─► SHA-256 ─► IVT-v2 structure ─► target classification
//!       ─► partition-gap bound ─► (bin) open the region
//! ```
//!
//! [`Store`] is the boot *attempt marker*. It records which boot ID and which
//! rootfs artifact the write belongs to, the asset identity that was written,
//! and whether a commit-gate rollback discarded that write. The commit gate's
//! own marker lives in [`crate::commitgate`]; this one only couples the boot
//! region to it, it never decides the gate's verdict.

use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Typed error returned by U-Boot asset verification, partition/region checks,
/// attempt persistence, and `BootEnv` operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootError {
    AssetIo {
        context: String,
        detail: String,
    },
    Manifest(String),
    ChecksumMismatch,
    InvalidImage(String),
    UnsupportedTarget(String),
    Layout(String),
    StoreIo {
        op: &'static str,
        path: String,
        detail: String,
    },
    StoreCodec {
        context: String,
        detail: String,
    },
    IncompleteAttempt(String),
    BootEnv(String),
}

impl fmt::Display for BootError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BootError::AssetIo { context, detail } => write!(f, "{context}: {detail}"),
            BootError::Manifest(msg)
            | BootError::UnsupportedTarget(msg)
            | BootError::Layout(msg)
            | BootError::IncompleteAttempt(msg)
            | BootError::BootEnv(msg) => f.write_str(msg),
            BootError::ChecksumMismatch => {
                f.write_str("U-Boot checksum differs from packaged manifest")
            }
            BootError::InvalidImage(reason) => write!(f, "invalid i.MX image: {reason}"),
            BootError::StoreIo { op, path, detail } => write!(f, "{op} {path}: {detail}"),
            BootError::StoreCodec { context, detail } => write!(f, "{context}: {detail}"),
        }
    }
}

impl std::error::Error for BootError {}

impl From<BootError> for String {
    fn from(err: BootError) -> Self {
        err.to_string()
    }
}

/// The packaged boot-asset bundle directory.
pub const LOCAL_ASSETS_PATH: &str = "/usr/share/boot-assets";
/// The U-Boot image inside that bundle.
pub const UBOOT_ASSET: &str = "u-boot-dtb.imx";
/// The packaged `sha256sum(1)` output the image is verified against.
pub const MANIFEST_FILE: &str = "manifest.sha256";
/// Where the image starts on the target (i.MX bootloader sector offset 2).
pub const UBOOT_OFFSET: u64 = 1024;
/// A bound on the U-Boot image: the packaged one is well under this, and the
/// limit keeps a corrupt/giant file from being loaded into RAM.
pub const MAX_IMX_BYTES: u64 = 32 * 1024 * 1024;
/// A bound on the manifest, which is one line per asset.
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
/// Maximum allowed CSF reservation ahead of the first user-area partition.
pub const MAX_CSF_RESERVATION: u64 = 64 * 1024;

/// The shape of the region U-Boot is written to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetKind {
    /// A path that is not a supported boot region; never guessed at.
    Unknown,
    /// `/dev/mmcblkNboot0`, the eMMC boot partition Linux exposes read-only.
    BootPartition,
    /// `/dev/mmcblkN`, the eMMC user area. U-Boot sits at byte 1024 in the
    /// gap ahead of the first partition.
    UserArea,
}

impl TargetKind {
    /// Classify a device path. Prefix/suffix matching only: a partition
    /// (`/dev/mmcblk3p1`), boot partition 2, or any other node is `Unknown`
    /// and is refused by [`write_offset`].
    pub fn classify(path: &str) -> TargetKind {
        let Some(rest) = path.strip_prefix("/dev/mmcblk") else {
            return TargetKind::Unknown;
        };
        if let Some(index) = rest.strip_suffix("boot0") {
            if digits(index) {
                return TargetKind::BootPartition;
            }
            return TargetKind::Unknown;
        }
        if digits(rest) {
            return TargetKind::UserArea;
        }
        TargetKind::Unknown
    }
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// The sysfs write-protect switch of a boot partition, `None` for the user
/// area (which has no such gate).
pub fn force_ro_path(device: &str) -> Option<String> {
    if TargetKind::classify(device) != TargetKind::BootPartition {
        return None;
    }
    let name = device.strip_prefix("/dev/")?;
    Some(format!("/sys/block/{name}/force_ro"))
}

/// A boot asset that passed the manifest checksum and the IVT-v2 structural
/// check. `data` is what a region write compares/writes; `identity` is the
/// durable name recorded in [`Attempt`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedAsset {
    pub data: Vec<u8>,
    /// Lowercase hex SHA-256 of `data`.
    pub identity: String,
    /// The declared image extent (bytes from the write offset).
    pub extent: u64,
}

/// Verify the packaged bundle in `dir`: the exact manifest entry, then the
/// payload checksum, then the i.MX IVT-v2 structure. Nothing is opened for
/// writing until this returns.
pub fn load_asset(dir: &Path) -> Result<VerifiedAsset, BootError> {
    let manifest = read_bounded(&dir.join(MANIFEST_FILE), MAX_MANIFEST_BYTES).map_err(|e| {
        BootError::AssetIo {
            context: "read boot manifest".to_string(),
            detail: e.to_string(),
        }
    })?;
    let expected = manifest_hash(&manifest)?;
    let data =
        read_bounded(&dir.join(UBOOT_ASSET), MAX_IMX_BYTES).map_err(|e| BootError::AssetIo {
            context: "read U-Boot asset".to_string(),
            detail: e.to_string(),
        })?;
    let identity = sha256_hex(&data);
    if hex(&expected) != identity {
        return Err(BootError::ChecksumMismatch);
    }
    let extent = ivt_extent(&data)?;
    Ok(VerifiedAsset {
        data,
        identity,
        extent,
    })
}

/// Parse the `sha256sum` manifest and return the hash of the exact
/// [`UBOOT_ASSET`] entry. A duplicate or missing entry is an error: the
/// manifest is the trust boundary, not a hint.
pub fn manifest_hash(manifest: &[u8]) -> Result<[u8; 32], BootError> {
    if manifest.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(BootError::Manifest("boot manifest too large".to_string()));
    }
    let text = std::str::from_utf8(manifest)
        .map_err(|_| BootError::Manifest("boot manifest is not UTF-8".to_string()))?;
    let mut expected: Option<[u8; 32]> = None;
    for raw in text.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.is_empty() {
            continue;
        }
        // `sha256sum` emits 64 hex digits, a space, a ` `/`*` marker, then the
        // exact filename.
        let bytes = line.as_bytes();
        if line.len() < 67
            || bytes[64] != b' '
            || (bytes[65] != b' ' && bytes[65] != b'*')
            || line.contains('\u{0}')
            || line.contains('\r')
        {
            return Err(BootError::Manifest(
                "malformed boot manifest entry".to_string(),
            ));
        }
        let hash = decode_hex(&bytes[..64])?;
        if &line[66..] == UBOOT_ASSET {
            if expected.is_some() {
                return Err(BootError::Manifest(
                    "duplicate U-Boot manifest entry".to_string(),
                ));
            }
            expected = Some(hash);
        }
    }
    expected.ok_or_else(|| {
        BootError::Manifest(format!("boot manifest missing exact {UBOOT_ASSET} entry"))
    })
}

/// The byte offset to write at, or a refusal. The extent is checked against
/// the first partition on the user area, which shares the device with the
/// partitions: writing past it would corrupt the slot.
pub fn write_offset(
    extent: u64,
    kind: TargetKind,
    first_partition_start: Option<u64>,
) -> Result<u64, BootError> {
    if matches!(kind, TargetKind::Unknown) {
        return Err(BootError::UnsupportedTarget(
            "unsupported boot region: expected /dev/mmcblkNboot0 or /dev/mmcblkN".to_string(),
        ));
    }
    let offset = UBOOT_OFFSET;
    if extent > u64::MAX - offset {
        return Err(BootError::Layout(
            "U-Boot extent overflows the write offset".to_string(),
        ));
    }
    if kind == TargetKind::UserArea {
        let start = first_partition_start.ok_or_else(|| {
            BootError::Layout("no partition layout available for the eMMC user area".to_string())
        })?;
        if offset > start || extent > start - offset {
            return Err(BootError::Layout(format!(
                "U-Boot would reach into the first partition at byte {start}"
            )));
        }
    }
    Ok(offset)
}

/// The region must also hold offset+extent.
pub fn check_region_size(offset: u64, extent: u64, region_size: u64) -> Result<(), BootError> {
    if offset > region_size || extent > region_size - offset {
        return Err(BootError::Layout(format!(
            "U-Boot extent exceeds boot region size {region_size}"
        )));
    }
    Ok(())
}

/// Parse a `/proc/mounts`-shaped document and return the whole block device
/// holding `mount_point` (`/dev/mmcblk3p4` → `/dev/mmcblk3`).
pub fn device_from_mounts(mounts: &str, mount_point: &str) -> Result<String, BootError> {
    for line in mounts.lines() {
        let mut fields = line.split_whitespace();
        let (Some(device), Some(mount)) = (fields.next(), fields.next()) else {
            continue;
        };
        if mount != mount_point {
            continue;
        }
        let base = match device.rsplit_once('p') {
            Some((base, suffix)) if digits(suffix) => base,
            _ => device,
        };
        return Ok(base.to_string());
    }
    Err(BootError::Layout(format!(
        "no device found mounted at {mount_point}"
    )))
}

/// The earliest partition start (bytes) on a whole block device, read from
/// sysfs. The user area's U-Boot must fit ahead of it.
pub fn first_partition_start(device: &str) -> Result<u64, BootError> {
    first_partition_start_in(Path::new("/sys/class/block"), device)
}

/// [`first_partition_start`] with an injectable sysfs root (tests).
pub fn first_partition_start_in(sysfs_block: &Path, device: &str) -> Result<u64, BootError> {
    let name = device
        .strip_prefix("/dev/")
        .ok_or_else(|| BootError::Layout(format!("not a device path: {device}")))?;
    let base = sysfs_block.join(name);
    let entries = fs::read_dir(&base)
        .map_err(|e| BootError::Layout(format!("read {}: {e}", base.display())))?;
    let prefix = format!("{name}p");
    let mut earliest: Option<u64> = None;
    for entry in entries {
        let entry =
            entry.map_err(|e| BootError::Layout(format!("read {}: {e}", base.display())))?;
        let part = entry.file_name();
        let part = part.to_string_lossy();
        let Some(index) = part.strip_prefix(&prefix) else {
            continue;
        };
        if !digits(index) {
            continue;
        }
        let raw = fs::read_to_string(entry.path().join("start"))
            .map_err(|e| BootError::Layout(format!("read {part} start: {e}")))?;
        let sectors: u64 = raw
            .trim()
            .parse()
            .map_err(|_| BootError::Layout(format!("invalid start sector {raw:?} for {part}")))?;
        let bytes = sectors.checked_mul(512).ok_or_else(|| {
            BootError::Layout(format!("start sector {sectors} overflows for {part}"))
        })?;
        earliest = Some(match earliest {
            Some(current) => current.min(bytes),
            None => bytes,
        });
    }
    earliest.ok_or_else(|| BootError::Layout(format!("no partitions found on {device}")))
}

/// The non-plugin i.MX IVT-v2 layout, returning the declared image extent in
/// bytes from the target write offset. Structural only: it does not prove the
/// code is correct for a board, and the manifest checksum covers corruption.
pub fn ivt_extent(data: &[u8]) -> Result<u64, BootError> {
    fn bad(reason: &str) -> Result<u64, BootError> {
        Err(BootError::InvalidImage(reason.to_string()))
    }
    if data.len() < 44
        || data[0] != 0xd1
        || u16::from_be_bytes([data[1], data[2]]) != 32
        || (data[3] != 0x40 && data[3] != 0x41)
    {
        return bad("expected complete IVT v2, length 32");
    }
    let word = |off: usize| -> u64 {
        u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]]) as u64
    };
    let (self_addr, entry, boot, dcd, csf) = (word(20), word(4), word(16), word(12), word(24));
    if self_addr == 0 || self_addr % 4 != 0 || word(8) != 0 || word(28) != 0 {
        return bad("invalid self address or reserved fields");
    }
    let len = data.len() as u64;
    // All pointers are load addresses relative to self, not device offsets.
    let span = |addr: u64, size: u64| -> bool {
        addr >= self_addr
            && addr.is_multiple_of(4)
            && addr - self_addr <= len
            && size <= len - (addr - self_addr)
    };
    if boot < self_addr + 32 || !span(boot, 12) {
        return bad("boot data pointer outside image");
    }
    let bo = (boot - self_addr) as usize;
    let (start, size, plugin) = (word(bo), word(bo + 4), word(bo + 8));
    if start == 0
        || start >= self_addr
        || self_addr - start != 1024
        || plugin != 0
        || size <= self_addr - start
        || start + size > 1 << 32
    {
        return bad("unsupported load prefix, plugin, or boot data extent");
    }
    let prefix = self_addr - start;
    let extent = size - prefix;
    if len > extent || self_addr + len > 1 << 32 {
        return bad("source exceeds declared image extent");
    }
    let mut metadata_end = boot + 12;
    if dcd != 0 {
        if dcd < metadata_end || !span(dcd, 4) {
            return bad("DCD pointer outside header");
        }
        let off = (dcd - self_addr) as usize;
        let n = u16::from_be_bytes([data[off + 1], data[off + 2]]) as u64;
        if data[off] != 0xd2 || data[off + 3] != 0x40 || n < 4 || !span(dcd, n) {
            return bad("invalid or truncated DCD");
        }
        metadata_end = dcd + n;
    }
    if entry < metadata_end || !span(entry, 32) {
        return bad("entry does not point to usable payload");
    }
    let mut payload_end = len;
    if csf == 0 {
        // mkimage rounds BootData.size (including the omitted 1 KiB prefix)
        // to 4 KiB, so up to 4095 declared bytes need not be in the file.
        if size != (len + prefix + 4095) & !4095u64 {
            return bad("truncated or inconsistent image extent");
        }
    } else {
        if csf <= entry + 32 || csf < self_addr || (csf - start) % 4096 != 0 || csf >= start + size
        {
            return bad("invalid CSF address");
        }
        let reserved = start + size - csf;
        if reserved > MAX_CSF_RESERVATION || reserved % 4096 != 0 {
            return bad("unsupported CSF reservation");
        }
        let csf_off = csf - self_addr;
        if csf_off >= len {
            // Unsigned u-boot-dtb.imx reserves CSF space without including it.
            if csf - start != (len + prefix + 4095) & !4095u64 {
                return bad("truncated payload before CSF");
            }
        } else {
            if !span(csf, 4) {
                return bad("truncated CSF header");
            }
            let off = csf_off as usize;
            let n = u16::from_be_bytes([data[off + 1], data[off + 2]]) as u64;
            if data[off] != 0xd4
                || (data[off + 3] != 0x40 && data[off + 3] != 0x41)
                || n < 4
                || n > reserved
                || !span(csf, n)
            {
                return bad("invalid or truncated CSF");
            }
            payload_end = csf_off;
        }
    }
    if entry - self_addr + 32 > payload_end {
        return bad("no executable payload before CSF");
    }
    // Reject blank/erased entry code even when header pointers look plausible.
    let at = (entry - self_addr) as usize;
    let (mut nonzero, mut non_ff) = (false, false);
    for &v in &data[at..at + 32] {
        nonzero |= v != 0;
        non_ff |= v != 0xff;
    }
    if !nonzero || !non_ff {
        return bad("blank entry payload");
    }
    Ok(extent)
}

/// Lowercase hex SHA-256.
pub fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn decode_hex(bytes: &[u8]) -> Result<[u8; 32], BootError> {
    let mut out = [0u8; 32];
    for (i, pair) in bytes.as_chunks::<2>().0.iter().enumerate() {
        let text = std::str::from_utf8(pair)
            .map_err(|_| BootError::Manifest("malformed boot manifest checksum".to_string()))?;
        out[i] = u8::from_str_radix(text, 16)
            .map_err(|_| BootError::Manifest("malformed boot manifest checksum".to_string()))?;
    }
    Ok(out)
}

fn read_bounded(path: &Path, limit: u64) -> Result<Vec<u8>, BootError> {
    let file = fs::File::open(path).map_err(|e| BootError::AssetIo {
        context: path.display().to_string(),
        detail: e.to_string(),
    })?;
    let meta = file.metadata().map_err(|e| BootError::AssetIo {
        context: path.display().to_string(),
        detail: e.to_string(),
    })?;
    if !meta.is_file() || meta.len() > limit {
        return Err(BootError::AssetIo {
            context: path.display().to_string(),
            detail: format!("must be a regular file of at most {limit} bytes"),
        });
    }
    // `stat` alone does not bound a file that grows while it is read.
    let mut data = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut data)
        .map_err(|e| BootError::AssetIo {
            context: path.display().to_string(),
            detail: e.to_string(),
        })?;
    if data.len() as u64 > limit {
        return Err(BootError::AssetIo {
            context: path.display().to_string(),
            detail: format!("exceeds {limit} bytes"),
        });
    }
    Ok(data)
}

/// Default boot-attempt marker path.
pub fn default_attempt_path(component: &str) -> PathBuf {
    PathBuf::from(format!("/data/ota/boot-attempt-{component}.json"))
}

/// The durable record of one boot-region attempt.
///
/// It ties the write to a **boot ID**, a **rootfs artifact** and the **asset
/// identity**, so a retry in the same boot is refused and a commit-gate
/// rollback that names that boot/artifact discards the write instead of
/// re-arming it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Attempt {
    /// `/proc/sys/kernel/random/boot_id` observed when the write was armed.
    pub boot_id: String,
    /// The verified asset's SHA-256 identity.
    pub asset: String,
    /// The rootfs artifact recorded as committed in [`crate::installstate`]
    /// when the write was armed.
    pub artifact: String,
    /// A block/acknowledgement was obtained and the write may run.
    pub armed: bool,
    /// The write landed (read back and verified).
    pub written: bool,
    /// A commit-gate rollback discarded this attempt; never re-arm it.
    pub discarded: bool,
}

/// The attempt marker's durable store. A missing file is the empty state; a
/// corrupt or incomplete one is an honest error, never a default.
#[derive(Clone, Debug)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn new(component: &str) -> Store {
        Store {
            path: default_attempt_path(component),
        }
    }

    pub fn at(path: impl Into<PathBuf>) -> Store {
        Store { path: path.into() }
    }

    pub fn load(&self) -> Result<Option<Attempt>, BootError> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(BootError::StoreIo {
                    op: "read",
                    path: self.path.display().to_string(),
                    detail: e.to_string(),
                });
            }
        };
        let attempt: Attempt =
            serde_json::from_slice(&bytes).map_err(|e| BootError::StoreCodec {
                context: format!("decode {}", self.path.display()),
                detail: e.to_string(),
            })?;
        if attempt.boot_id.trim().is_empty() {
            return Err(BootError::IncompleteAttempt(format!(
                "{} is incomplete",
                self.path.display()
            )));
        }
        Ok(Some(attempt))
    }

    /// Write atomically (temp file, `fsync`, `rename`, directory `fsync`), so a
    /// power loss cannot expose a half-written attempt.
    pub fn save(&self, attempt: &Attempt) -> Result<(), BootError> {
        if attempt.boot_id.trim().is_empty() {
            return Err(BootError::IncompleteAttempt(
                "refusing to save an attempt without a boot ID".to_string(),
            ));
        }
        let bytes = serde_json::to_vec_pretty(attempt).map_err(|e| BootError::StoreCodec {
            context: "encode boot attempt".to_string(),
            detail: e.to_string(),
        })?;
        crate::atomic_file::write(&self.path, &bytes).map_err(|e| BootError::StoreIo {
            op: "write",
            path: self.path.display().to_string(),
            detail: e.to_string(),
        })?;
        Ok(())
    }

    pub fn clear(&self) -> Result<(), BootError> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(BootError::StoreIo {
                op: "remove",
                path: self.path.display().to_string(),
                detail: e.to_string(),
            }),
        }
    }
}

// ------------------------------------------------------- A/B boot selection
//
// The slots, their payload form and the U-Boot/initramfs contract are
// unchanged: the kernel and root select the slot from
// `mender_boot_part`, and the update service is the only writer of that
// variable. It is deliberately the *only* Mender-era name left in this crate.

/// The U-Boot variable that selects the active rootfs slot (2 = copy1, 3 = copy2).
pub const BOOT_PART_ENV: &str = "mender_boot_part";
/// The hex form U-Boot's `mender_setup` uses for `mmc <dev>:<hex>` kernel/DTB/ramdisk loads.
pub const BOOT_PART_HEX_ENV: &str = "mender_boot_part_hex";
/// Arms U-Boot's `mender_try_to_recover` and `bootlimit`/`mender_altbootcmd` auto-rollback.
pub const UPGRADE_AVAILABLE_ENV: &str = "upgrade_available";
/// U-Boot's trial boot counter, reset on activation, commit, revert, and gate hold.
pub const BOOTCOUNT_ENV: &str = "bootcount";

/// One of the two A/B collections a `sw-description` names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Collection {
    Copy1,
    Copy2,
}

impl Collection {
    pub fn wire(self) -> &'static str {
        match self {
            Collection::Copy1 => "copy1",
            Collection::Copy2 => "copy2",
        }
    }

    /// The `mender_boot_part` value that boots this collection.
    pub fn part(self) -> u32 {
        match self {
            Collection::Copy1 => 2,
            Collection::Copy2 => 3,
        }
    }

    /// The `mender_boot_part_hex` value that boots this collection.
    pub fn part_hex(self) -> String {
        format!("{:x}", self.part())
    }

    pub fn from_part(part: u32) -> Option<Collection> {
        match part {
            2 => Some(Collection::Copy1),
            3 => Some(Collection::Copy2),
            _ => None,
        }
    }

    pub fn other(self) -> Collection {
        match self {
            Collection::Copy1 => Collection::Copy2,
            Collection::Copy2 => Collection::Copy1,
        }
    }
}

/// The U-Boot environment, behind a seam so the flip is testable without an
/// eMMC (the board read/write is `fw_printenv`/`fw_setenv`).
pub trait BootEnv {
    fn get(&mut self, name: &str) -> Result<String, BootError>;
    fn set(&mut self, name: &str, value: &str) -> Result<(), BootError>;

    /// Write several U-Boot environment variables in order. Implementations
    /// backed by `fw_setenv` override this to batch all updates into a single
    /// atomic environment write.
    fn set_many(&mut self, pairs: &[(&str, &str)]) -> Result<(), BootError> {
        for &(name, value) in pairs {
            self.set(name, value)?;
        }
        Ok(())
    }
}

/// [`BootEnv`] over the real `fw_printenv`/`fw_setenv`.
pub struct FwEnv;

fn fw_env(tool: &str, args: &[&str]) -> Result<String, BootError> {
    let out = std::process::Command::new(tool)
        .args(args)
        .output()
        .map_err(|e| BootError::BootEnv(format!("{tool} {}: {e}", args.join(" "))))?;
    if !out.status.success() {
        return Err(BootError::BootEnv(format!(
            "{tool} {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Format `(name, value)` pairs for `libubootenv`'s `fw_setenv -s -`
/// (`libuboot_load_file`), which splits strictly on `=` and silently ignores
/// lines without `=`.
pub fn format_fw_setenv_script(pairs: &[(&str, &str)]) -> Result<String, BootError> {
    let mut script = String::new();
    for &(name, value) in pairs {
        if name.is_empty()
            || name.contains('=')
            || name.contains('\n')
            || name.contains('\r')
            || name.contains('\0')
        {
            return Err(BootError::BootEnv(format!(
                "invalid U-Boot env variable name {name:?}"
            )));
        }
        if value.contains('\n') || value.contains('\r') || value.contains('\0') {
            return Err(BootError::BootEnv(format!(
                "invalid U-Boot env value for {name}: {value:?}"
            )));
        }
        script.push_str(name);
        script.push('=');
        script.push_str(value);
        script.push('\n');
    }
    Ok(script)
}

fn fw_setenv_script_with(
    setenv_tool: &str,
    printenv_tool: &str,
    pairs: &[(&str, &str)],
) -> Result<(), BootError> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let script = format_fw_setenv_script(pairs)?;
    let mut child = Command::new(setenv_tool)
        .args(["-s", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| BootError::BootEnv(format!("{setenv_tool} -s -: {e}")))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(script.as_bytes())
            .map_err(|e| BootError::BootEnv(format!("{setenv_tool} -s - stdin: {e}")))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| BootError::BootEnv(format!("{setenv_tool} -s - wait: {e}")))?;
    if !out.status.success() {
        return Err(BootError::BootEnv(format!(
            "{setenv_tool} -s -: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    // Verify every written variable persisted: a silent parser skip or
    // read-only environment must never be mistaken for a committed flip.
    for &(name, expected) in pairs {
        let actual = fw_env(printenv_tool, &["-n", name]).map_err(|e| {
            BootError::BootEnv(format!("verify {name} after {setenv_tool} -s -: {e}"))
        })?;
        if actual != expected {
            return Err(BootError::BootEnv(format!(
                "verify {name} after {setenv_tool} -s -: expected {expected:?}, got {actual:?}"
            )));
        }
    }
    Ok(())
}

fn fw_setenv_script(pairs: &[(&str, &str)]) -> Result<(), BootError> {
    fw_setenv_script_with("fw_setenv", "fw_printenv", pairs)
}

impl BootEnv for FwEnv {
    fn get(&mut self, name: &str) -> Result<String, BootError> {
        fw_env("fw_printenv", &["-n", name])
    }

    fn set(&mut self, name: &str, value: &str) -> Result<(), BootError> {
        fw_env("fw_setenv", &[name, value]).map(|_| ())
    }

    fn set_many(&mut self, pairs: &[(&str, &str)]) -> Result<(), BootError> {
        fw_setenv_script(pairs)
    }
}

/// Determine the currently booted A/B collection from a kernel command line
/// (`root=/dev/mmcblk<N>p2` -> `Copy1`, `p3` -> `Copy2`, or `/dev/slot_a|b`).
///
/// Returns `None` when the command line does not name a scooter eMMC A/B root
/// partition (e.g., host unit tests).
pub fn collection_from_cmdline(cmdline: &str) -> Option<Collection> {
    for token in cmdline.split_whitespace() {
        let Some(root) = token.strip_prefix("root=") else {
            continue;
        };
        if root == "/dev/slot_a" {
            return Some(Collection::Copy1);
        }
        if root == "/dev/slot_b" {
            return Some(Collection::Copy2);
        }
        if !root.starts_with("/dev/mmcblk") {
            continue;
        }
        let Some((_, suffix)) = root.rsplit_once('p') else {
            continue;
        };
        if !digits(suffix) {
            continue;
        }
        if let Ok(part) = suffix.parse::<u32>() {
            if let Some(collection) = Collection::from_part(part) {
                return Some(collection);
            }
        }
    }
    None
}

/// The booted A/B collection from `/proc/cmdline`, when running on target.
pub fn booted_collection_from_cmdline() -> Option<Collection> {
    let cmdline = fs::read_to_string("/proc/cmdline").ok()?;
    collection_from_cmdline(&cmdline)
}

/// The collection the environment currently boots. Anything but the two A/B
/// slots is refused: the update must never guess which slot is running.
pub fn active_collection(env: &mut dyn BootEnv) -> Result<Collection, BootError> {
    let raw = env.get(BOOT_PART_ENV)?;
    let part: u32 = raw.trim().parse().map_err(|_| {
        BootError::BootEnv(format!("{BOOT_PART_ENV}={raw:?} is not an A/B slot number"))
    })?;
    Collection::from_part(part)
        .ok_or_else(|| BootError::BootEnv(format!("{BOOT_PART_ENV}={part} is not an A/B slot")))
}

/// The currently running A/B collection: prefers `/proc/cmdline` `root=` so
/// that a pre-reboot `mender_boot_part` flip never tricks the service into
/// treating the newly written inactive slot as the running one. Falls back to
/// `mender_boot_part` only when `/proc/cmdline` names no scooter eMMC slot
/// (e.g. host unit tests).
pub fn booted_collection(env: &mut dyn BootEnv) -> Result<Collection, BootError> {
    if let Some(collection) = booted_collection_from_cmdline() {
        return Ok(collection);
    }
    active_collection(env)
}

/// The collection an install must write: never the currently booted slot.
pub fn inactive_collection(env: &mut dyn BootEnv) -> Result<Collection, BootError> {
    booted_collection(env).map(Collection::other)
}

/// Select `collection` as the trial slot the next boot runs, updating both
/// `mender_boot_part_hex` (for U-Boot kernel/DTB/ramdisk loads) and
/// `mender_boot_part` (for `root=`), resetting `bootcount=0`, and arming
/// `upgrade_available=1` for U-Boot auto-rollback (`mender_altbootcmd`).
pub fn activate(env: &mut dyn BootEnv, collection: Collection) -> Result<(), BootError> {
    let part = collection.part().to_string();
    let part_hex = collection.part_hex();
    env.set_many(&[
        (BOOT_PART_HEX_ENV, &part_hex),
        (BOOT_PART_ENV, &part),
        (BOOTCOUNT_ENV, "0"),
        (UPGRADE_AVAILABLE_ENV, "1"),
    ])
}

/// Mark the currently booted slot permanently committed in U-Boot by clearing
/// `upgrade_available=0` and `bootcount=0`.
pub fn commit(env: &mut dyn BootEnv) -> Result<(), BootError> {
    env.set_many(&[(UPGRADE_AVAILABLE_ENV, "0"), (BOOTCOUNT_ENV, "0")])
}

/// Mark `collection` (the booted slot) permanently committed in U-Boot,
/// pinning `mender_boot_part` and `mender_boot_part_hex` alongside clearing
/// `upgrade_available=0` and `bootcount=0`.
pub fn commit_slot(env: &mut dyn BootEnv, collection: Collection) -> Result<(), BootError> {
    revert_to(env, collection)
}

/// Whether U-Boot is currently armed to switch from `booted` to its other slot
/// on the next reboot (`upgrade_available=1` and `mender_boot_part` points to
/// `booted.other()`).
pub fn is_upgrade_armed(env: &mut dyn BootEnv, booted: Collection) -> Result<bool, BootError> {
    let active = active_collection(env)?;
    let armed = env
        .get(UPGRADE_AVAILABLE_ENV)
        .map(|v| v.trim() == "1")
        .unwrap_or(false);
    Ok(armed && active == booted.other())
}

/// Explicitly select `collection` as the settled boot slot and disarm trial
/// recovery (`upgrade_available=0`, `bootcount=0`). Never blindly toggles the
/// current environment variable.
pub fn revert_to(env: &mut dyn BootEnv, collection: Collection) -> Result<(), BootError> {
    let part = collection.part().to_string();
    let part_hex = collection.part_hex();
    env.set_many(&[
        (BOOT_PART_HEX_ENV, &part_hex),
        (BOOT_PART_ENV, &part),
        (UPGRADE_AVAILABLE_ENV, "0"),
        (BOOTCOUNT_ENV, "0"),
    ])
}
#[cfg(test)]
#[path = "../tests/unit/boot.rs"]
mod tests;
