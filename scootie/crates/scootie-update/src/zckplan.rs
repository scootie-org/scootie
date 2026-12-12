//! The zchunk header, read **in place**.
//!
//! A local `.zck` is the delta body: SWUpdate's handler asks the loopback range
//! server for the chunks it lacks, and the server answers from the file
//! through [`FileSource`](crate::range::FileSource) — no whole-image staging.
//! This module supplies the two facts the service needs before and after that
//! transfer:
//!
//! * the **plan**: the chunk body ranges and their byte total (the header is
//!   not part of a plan — counting the file size would report bytes nobody
//!   fetches);
//! * the **estimate**: how many of those bytes the range cache already holds
//!   (`reused`) and how many must still be fetched. This is the same
//!   accounting the range server reports afterwards, so the estimate and the
//!   actual are comparable numbers.
//!
//! The header framing is the one `tools/release-publish.py` writes and
//! `parse_zck_header` documents; only the header is read, never the body.
//!
//! A publishable delta `.zck` is `zck -u --chunk-hash-type sha256` with no
//! dictionary: sha256 chunk hashes over the *uncompressed* slot bytes (flag 4)
//! and zstd compression. Anything else cannot be served as this plan and is
//! refused with a reason instead of a guess.

use std::collections::HashSet;
use std::fmt;
use std::io::{self, Read};
use std::path::Path;

use crate::range::cache::RangeCache;
use crate::range::{Range, RangeSet};

/// The zchunk lead of a full `.zck` (a detached `.zhr` is refused as a byte
/// source: a delta source must carry its body).
pub const LEAD: &[u8] = b"\0ZCK1";
/// The zchunk lead of a detached header (`.zhr`, e.g. `slot.ext4` inside a
/// `.swu` or the active slot's `source.zhr`).
pub const DETACHED_LEAD: &[u8] = b"\0ZHR1";
/// The largest header accepted: a 256 MiB slot at 8 KiB chunks is far below
/// this; a bigger "header" is a corrupt or mislabelled file.
const MAX_HEADER: u64 = 16 * 1024 * 1024;

/// One chunk body of the file: `[start, start+len)` of the `.zck`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chunk {
    pub start: u64,
    pub len: u64,
    /// SHA-256 digest of the uncompressed chunk bytes (flag 4).
    pub uncompressed_digest: [u8; 32],
}

/// The transfer plan a `.zck` header describes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// Bytes of the header (not part of the plan).
    pub header_len: u64,
    /// The chunk bodies, in file order; a dictionary chunk has `len == 0`.
    pub chunks: Vec<Chunk>,
    /// The plan's byte total: the sum of the chunk body lengths.
    pub total: u64,
}

/// How much of a plan is reused and how much must be fetched.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Estimate {
    pub total: u64,
    pub reused: u64,
    pub fetch: u64,
}

/// Why a `.zck` is not a servable delta source.
#[derive(Debug)]
pub enum PlanError {
    Io(io::Error),
    Format(String),
}

impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PlanError::Io(e) => write!(f, "{e}"),
            PlanError::Format(m) => write!(f, "{m}"),
        }
    }
}

impl From<io::Error> for PlanError {
    fn from(e: io::Error) -> PlanError {
        PlanError::Io(e)
    }
}

/// A reader that tracks its position and decodes zchunk's integers.
struct Cursor<R: Read> {
    inner: R,
    pos: u64,
}

impl<R: Read> Cursor<R> {
    fn byte(&mut self) -> Result<u8, PlanError> {
        let mut b = [0u8; 1];
        self.inner.read_exact(&mut b)?;
        self.pos += 1;
        Ok(b[0])
    }

    /// zchunk's compressed integer: 7 bits per byte, the top bit marks the end.
    fn ci(&mut self) -> Result<u64, PlanError> {
        let mut value: u64 = 0;
        for shift in (0..64).step_by(7) {
            let byte = self.byte()?;
            value |= ((byte & 0x7f) as u64) << shift;
            if byte & 0x80 != 0 {
                return Ok(value);
            }
        }
        Err(PlanError::Format("compressed integer overflows".into()))
    }

    fn skip(&mut self, len: u64) -> Result<(), PlanError> {
        let mut buf = [0u8; 64 * 1024];
        let mut left = len;
        while left > 0 {
            let want = left.min(buf.len() as u64) as usize;
            self.inner.read_exact(&mut buf[..want])?;
            self.pos += want as u64;
            left -= want as u64;
        }
        Ok(())
    }

    fn read_exact_bytes(&mut self, buf: &mut [u8]) -> Result<(), PlanError> {
        self.inner.read_exact(buf)?;
        self.pos += buf.len() as u64;
        Ok(())
    }
}

/// zchunk's compressed integer from a byte slice.
fn ci_at(bytes: &[u8], pos: &mut usize) -> Result<u64, PlanError> {
    let mut value: u64 = 0;
    for shift in (0..64).step_by(7) {
        let byte = *bytes
            .get(*pos)
            .ok_or_else(|| PlanError::Format("header ends inside its length fields".into()))?;
        *pos += 1;
        value |= ((byte & 0x7f) as u64) << shift;
        if byte & 0x80 != 0 {
            return Ok(value);
        }
    }
    Err(PlanError::Format("compressed integer overflows".into()))
}

/// The real header extent from the leading bytes.
///
/// The size field counts the header *after* the header checksum that follows
/// it: `extent = lead + type + field + checksum + field bytes`.
/// `tools/release-publish.py` (`parse_zck_header`) computes exactly
/// `pos_after_field + checksum_len + header_field`, and `zck_read_header`
/// reports the same number as "Header size"; both are exercised against a real
/// `zck` in `tests/real_zck.rs`.
fn header_extent(prefix: &[u8]) -> Result<u64, PlanError> {
    if prefix.len() < LEAD.len() || &prefix[..LEAD.len()] != LEAD {
        return Err(PlanError::Format(
            "not a zchunk file: the lead is not \\0ZCK1".into(),
        ));
    }
    let mut pos = LEAD.len();
    let checksum_len = match ci_at(prefix, &mut pos)? {
        0 => 20,
        1 => 32,
        other => {
            return Err(PlanError::Format(format!(
                "unsupported overall checksum type {other}"
            )))
        }
    };
    let field = ci_at(prefix, &mut pos)?;
    (pos as u64)
        .checked_add(checksum_len)
        .and_then(|at| at.checked_add(field))
        .ok_or_else(|| PlanError::Format("header length overflows".into()))
}

fn fill_upto<F>(read_at: &mut F, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()>
where
    F: FnMut(u64, &mut [u8]) -> io::Result<usize>,
{
    while !buf.is_empty() {
        match read_at(offset, buf) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                offset += n as u64;
                let (_, rest) = buf.split_at_mut(n);
                buf = rest;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Read exactly the header bytes: a 64-byte prefix gives the extent, then one
/// read of that extent. Nothing of the body is ever pulled.
fn read_header<F>(file_len: u64, mut read_at: F) -> Result<Vec<u8>, PlanError>
where
    F: FnMut(u64, &mut [u8]) -> io::Result<usize>,
{
    let prefix_len = 64.min(file_len) as usize;
    let mut prefix = vec![0u8; prefix_len.max(1)];
    fill_upto(&mut read_at, 0, &mut prefix)?;
    let header_len = header_extent(&prefix)?;
    if header_len > file_len {
        return Err(PlanError::Format("header longer than the file".into()));
    }
    if header_len > MAX_HEADER {
        return Err(PlanError::Format(format!(
            "header of {header_len} bytes is not a delta .zck"
        )));
    }
    let mut header = vec![0u8; header_len as usize];
    let mut filled = 0usize;
    while filled < header.len() {
        match read_at(filled as u64, &mut header[filled..]) {
            Ok(0) => return Err(PlanError::Format("file ended inside the header".into())),
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(PlanError::Io(e)),
        }
    }
    Ok(header)
}

/// The byte length of the header in `path`: the lead plus the header the lead
/// declares.
///
/// Deliberately weaker than [`Plan::open`]: it asserts nothing about the
/// compression or the body, because it also serves the *source index* the
/// device builds of its own slot - a header of uncompressed chunks that is
/// never served to anyone, only read back by the delta handler.
pub fn header_len_of(path: &Path) -> Result<u64, PlanError> {
    let file = std::fs::File::open(path)?;
    let file_len = file.metadata()?.len();
    use std::os::unix::fs::FileExt;
    let header = read_header(file_len, |offset, buf| file.read_at(buf, offset))?;
    let mut cursor = Cursor {
        inner: io::Cursor::new(&header[..]),
        pos: 0,
    };
    let mut lead = [0u8; 5];
    for byte in &mut lead {
        *byte = cursor.byte()?;
    }
    if lead != *LEAD {
        return Err(PlanError::Format(
            "not a zchunk file: the lead is not \0ZCK1".into(),
        ));
    }
    let overall = cursor.ci()?;
    let digest_len = match overall {
        0 => 20,
        1 => 32,
        other => {
            return Err(PlanError::Format(format!(
                "unsupported overall checksum type {other}"
            )))
        }
    };
    let header_field = cursor.ci()?;
    let header_len = cursor
        .pos
        .checked_add(digest_len)
        .and_then(|at| at.checked_add(header_field))
        .ok_or_else(|| PlanError::Format("header length overflows".into()))?;
    if header_len > file_len {
        return Err(PlanError::Format("header longer than the file".into()));
    }
    Ok(header_len)
}

impl Plan {
    /// Read the header of `path` in place; the body is never read.
    pub fn open(path: &Path) -> Result<Plan, PlanError> {
        let file = std::fs::File::open(path)?;
        let file_len = file.metadata()?.len();
        use std::os::unix::fs::FileExt;
        let header = read_header(file_len, |offset, buf| file.read_at(buf, offset))?;
        Plan::parse(&header, file_len)
    }

    /// Read the plan from any byte source — the local file, the CDN, a phone
    /// session, the peer. Only the header bytes are read, so the estimate is
    /// available **before** the image transfer starts on every backend.
    pub fn read_from(source: &dyn crate::range::Source) -> Result<Plan, PlanError> {
        let file_len = source.len();
        let header = read_header(file_len, |offset, buf| source.read_at(offset, buf))?;
        Plan::parse(&header, file_len)
    }

    /// Read the plan from a detached (`.zhr`, e.g. `slot.ext4` from the staged
    /// `.swu`) or full (`.zck`) header already in memory, avoiding an extra
    /// header download over BLE/CDN before SWUpdate runs.
    pub fn from_header(header: &[u8], file_len: u64) -> Result<Plan, PlanError> {
        Plan::parse_inner(header, file_len, true)
    }

    fn parse(header: &[u8], file_len: u64) -> Result<Plan, PlanError> {
        Plan::parse_inner(header, file_len, false)
    }

    fn parse_inner(header: &[u8], file_len: u64, allow_detached: bool) -> Result<Plan, PlanError> {
        let mut cursor = Cursor {
            inner: io::Cursor::new(header),
            pos: 0,
        };

        let mut lead = [0u8; 5];
        for byte in &mut lead {
            *byte = cursor.byte()?;
        }
        let valid_lead = lead == *LEAD || (allow_detached && lead == *DETACHED_LEAD);
        if !valid_lead {
            return Err(PlanError::Format(
                "not a zchunk file: the lead is not \\0ZCK1".into(),
            ));
        }
        let overall = cursor.ci()?;
        let digest_len = match overall {
            0 => 20,
            1 => 32,
            other => {
                return Err(PlanError::Format(format!(
                    "unsupported overall checksum type {other}"
                )))
            }
        };
        let header_field = cursor.ci()?;
        // The field counts the header *after* the header checksum that follows
        // it: the real extent is lead + type + field + checksum + field bytes.
        // `tools/release-publish.py` (`parse_zck_header`) computes exactly
        // `pos_after_field + checksum_len + header_field`, and `zck_read_header`
        // reports the same number as "Header size"; both are exercised against
        // a real `zck` in `tests/real_zck.rs`.
        let header_len = cursor
            .pos
            .checked_add(digest_len)
            .and_then(|at| at.checked_add(header_field))
            .ok_or_else(|| PlanError::Format("header length overflows".into()))?;
        if header_len > file_len {
            return Err(PlanError::Format("header longer than the file".into()));
        }
        if header_len > MAX_HEADER {
            return Err(PlanError::Format(format!(
                "header of {header_len} bytes is not a delta .zck"
            )));
        }
        if header_len != header.len() as u64 {
            return Err(PlanError::Format(
                "header extent disagrees with the bytes read".into(),
            ));
        }
        cursor.skip(digest_len)?; // header checksum
        cursor.skip(digest_len)?; // data checksum

        let flags = cursor.ci()?;
        let compression = cursor.ci()?;
        if flags & 1 != 0 {
            return Err(PlanError::Format(
                "data streams are not supported by SWUpdate's delta handler".into(),
            ));
        }
        // A delta source needs uncompressed chunk digests (`zck -u`) so the
        // device can index its active slot, and zstd bodies. Both are checked
        // before the index is walked, so a foreign header is refused on its
        // first divergent field instead of misparsing.
        if flags & 4 == 0 {
            return Err(PlanError::Format(
                "chunk digests are not over the uncompressed bytes (build with zck -u)".into(),
            ));
        }
        if compression != 2 {
            return Err(PlanError::Format("chunks are not zstd-compressed".into()));
        }
        if flags & 2 != 0 {
            let count = cursor.ci()?;
            for _ in 0..count {
                cursor.ci()?;
                let size = cursor.ci()?;
                cursor.skip(size)?;
            }
        }
        let index_size = cursor.ci()?;
        let index_start = cursor.pos;
        let chunk_hash = cursor.ci()?;
        if chunk_hash != 1 {
            return Err(PlanError::Format(
                "chunk hashes are not sha256 (use --chunk-hash-type sha256)".into(),
            ));
        }
        let chunk_digest = 32;
        let chunk_count = cursor.ci()?;
        if chunk_count > file_len {
            return Err(PlanError::Format(format!(
                "chunk count {chunk_count} exceeds the file size"
            )));
        }
        let mut chunks = Vec::with_capacity(chunk_count.min(1 << 20) as usize);
        for _ in 0..chunk_count {
            cursor.skip(chunk_digest)?; // chunk digest
            let mut uncompressed_digest = [0u8; 32];
            if flags & 4 != 0 {
                cursor.read_exact_bytes(&mut uncompressed_digest)?;
            }
            let compressed = cursor.ci()?;
            let _uncompressed = cursor.ci()?;
            chunks.push((compressed, uncompressed_digest));
        }
        if cursor.pos != index_start + index_size {
            return Err(PlanError::Format(format!(
                "chunk index ends at {}, declared {}",
                cursor.pos,
                index_start + index_size
            )));
        }
        // A delta source needs uncompressed chunk digests (`zck -u`) so the
        // device can index its active slot, sha256 hashes, and zstd bodies;
        // those were validated above, before the index was walked.

        let body_len: u64 = chunks.iter().map(|(len, _)| *len).sum();
        if header_len.saturating_add(body_len) != file_len {
            return Err(PlanError::Format(format!(
                "chunk bodies declare {} bytes, the file carries {}",
                body_len,
                file_len.saturating_sub(header_len)
            )));
        }
        let mut start = header_len;
        let chunks: Vec<Chunk> = chunks
            .into_iter()
            .map(|(len, uncompressed_digest)| {
                let chunk = Chunk {
                    start,
                    len,
                    uncompressed_digest,
                };
                start += len;
                chunk
            })
            .collect();
        Ok(Plan {
            header_len,
            total: body_len,
            chunks,
        })
    }

    /// The plan's body ranges as the range server's missing-byte set.
    pub fn body(&self) -> RangeSet {
        RangeSet::new(
            self.chunks
                .iter()
                .filter(|chunk| chunk.len > 0)
                .map(|chunk| Range {
                    start: chunk.start,
                    end: chunk.start + chunk.len - 1,
                }),
        )
    }

    /// Compressed body bytes whose uncompressed SHA-256 digest is already
    /// present in the active slot's source index (`source.zhr`). SWUpdate will
    /// copy these chunks directly from the running slot and never request them
    /// from the range server.
    pub fn slot_reused(&self, source_digests: &HashSet<[u8; 32]>) -> u64 {
        self.chunks
            .iter()
            .filter(|chunk| chunk.len > 0 && source_digests.contains(&chunk.uncompressed_digest))
            .map(|chunk| chunk.len)
            .sum()
    }

    /// How much of the plan the range cache already holds. A chunk counts as
    /// reused only when the cache can answer its whole span, so the estimate
    /// never claims bytes the next attempt would still fetch.
    pub fn estimate(&self, cache: &RangeCache) -> Estimate {
        self.estimate_with_source(cache, None)
    }

    /// How much of the plan is already satisfied by the active slot's source
    /// index (`source.zhr`) and/or the range cache, and how many compressed
    /// bytes must still be fetched from the byte source.
    pub fn estimate_with_source(
        &self,
        cache: &RangeCache,
        source_digests: Option<&HashSet<[u8; 32]>>,
    ) -> Estimate {
        let mut reused = 0u64;
        let mut fetch = 0u64;
        for chunk in &self.chunks {
            if chunk.len == 0 {
                continue;
            }
            if source_digests.is_some_and(|set| set.contains(&chunk.uncompressed_digest))
                || cache.contains(chunk.start, chunk.len)
            {
                reused += chunk.len;
            } else {
                fetch += chunk.len;
            }
        }
        Estimate {
            total: reused + fetch,
            reused,
            fetch,
        }
    }
}

/// Read the set of uncompressed SHA-256 chunk digests from a precomputed source
/// index (`source.zhr`, detached `\0ZHR1` or full `\0ZCK1`).
///
/// Unlike [`Plan::open`], this accepts any compression type (`0` = none from
/// `zck --compression-format=none --header-only`, or `2` = zstd from a previous
/// `.swu`'s `slot.ext4`) and does not require a chunk body on disk.
pub fn read_source_digests(path: &Path) -> Result<HashSet<[u8; 32]>, PlanError> {
    let bytes = std::fs::read(path)?;
    parse_source_digests(&bytes)
}

/// Parse uncompressed SHA-256 chunk digests from a `.zhr`/`.zck` header buffer.
pub fn parse_source_digests(header: &[u8]) -> Result<HashSet<[u8; 32]>, PlanError> {
    let mut cursor = Cursor {
        inner: io::Cursor::new(header),
        pos: 0,
    };
    let mut lead = [0u8; 5];
    cursor.read_exact_bytes(&mut lead)?;
    if lead != *DETACHED_LEAD && lead != *LEAD {
        return Err(PlanError::Format(
            "not a zchunk header: lead is neither \\0ZHR1 nor \\0ZCK1".into(),
        ));
    }
    let overall = cursor.ci()?;
    let digest_len = match overall {
        0 => 20,
        1 => 32,
        other => {
            return Err(PlanError::Format(format!(
                "unsupported overall checksum type {other}"
            )))
        }
    };
    let header_field = cursor.ci()?;
    let header_len = cursor
        .pos
        .checked_add(digest_len)
        .and_then(|at| at.checked_add(header_field))
        .ok_or_else(|| PlanError::Format("header length overflows".into()))?;
    if header_len > header.len() as u64 {
        return Err(PlanError::Format("source index header is truncated".into()));
    }
    if header_len > MAX_HEADER {
        return Err(PlanError::Format(format!(
            "source index header of {header_len} bytes exceeds limit"
        )));
    }
    cursor.skip(digest_len)?; // header checksum
    cursor.skip(digest_len)?; // data checksum

    let flags = cursor.ci()?;
    let _compression = cursor.ci()?;
    if flags & 1 != 0 {
        return Err(PlanError::Format(
            "source index uses unsupported data streams".into(),
        ));
    }
    if flags & 4 == 0 {
        return Err(PlanError::Format(
            "source index lacks uncompressed chunk digests".into(),
        ));
    }
    if flags & 2 != 0 {
        let count = cursor.ci()?;
        for _ in 0..count {
            cursor.ci()?;
            let size = cursor.ci()?;
            cursor.skip(size)?;
        }
    }
    let index_size = cursor.ci()?;
    let index_start = cursor.pos;
    let chunk_hash = cursor.ci()?;
    if chunk_hash != 1 {
        return Err(PlanError::Format(
            "source index chunk hashes are not sha256".into(),
        ));
    }
    let chunk_digest = 32u64;
    let chunk_count = cursor.ci()?;
    if chunk_count > (index_size / 32).saturating_add(1) {
        return Err(PlanError::Format(format!(
            "source index chunk count {chunk_count} exceeds index size"
        )));
    }
    let mut digests = HashSet::with_capacity(chunk_count.min(1 << 20) as usize);
    for _ in 0..chunk_count {
        cursor.skip(chunk_digest)?; // compressed chunk digest
        let mut uncomp = [0u8; 32];
        cursor.read_exact_bytes(&mut uncomp)?;
        let _compressed = cursor.ci()?;
        let uncompressed = cursor.ci()?;
        if uncompressed > 0 {
            digests.insert(uncomp);
        }
    }
    if cursor.pos != index_start + index_size {
        return Err(PlanError::Format(format!(
            "source index ends at {}, declared {}",
            cursor.pos,
            index_start + index_size
        )));
    }
    Ok(digests)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ci(value: u64, out: &mut Vec<u8>) {
        let mut value = value;
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            out.push(if value == 0 { byte | 0x80 } else { byte });
            if value == 0 {
                return;
            }
        }
    }

    /// A `.zck` with `bodies` as the chunk lengths (`bodies[0]` is the
    /// dictionary slot).
    fn zck(bodies: &[u64], flags: u64, chunk_hash: u64, compression: u64) -> Vec<u8> {
        let mut index = Vec::new();
        ci(chunk_hash, &mut index);
        ci(bodies.len() as u64, &mut index);
        for &len in bodies {
            index.extend_from_slice(&[1u8; 32]);
            if flags & 4 != 0 {
                index.extend_from_slice(&[2u8; 32]);
            }
            ci(len, &mut index);
            ci(len, &mut index);
        }
        let mut tail = Vec::new();
        ci(flags, &mut tail);
        ci(compression, &mut tail);
        ci(index.len() as u64, &mut tail);
        tail.extend_from_slice(&index);
        let mut header = Vec::new();
        header.extend_from_slice(LEAD);
        ci(1, &mut header);
        // The field excludes the header checksum that follows it
        // (`parse_zck_header`): data checksum (32) + the rest.
        ci(32 + tail.len() as u64, &mut header);
        header.extend_from_slice(&[0u8; 32]);
        header.extend_from_slice(&[0u8; 32]);
        header.extend_from_slice(&tail);
        let mut out = header;
        let body: u64 = bodies.iter().sum();
        out.extend(std::iter::repeat_n(0x5a, body as usize));
        out
    }

    fn write(bytes: &[u8]) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("x.img.zck");
        std::fs::write(&path, bytes).expect("write");
        (dir, path)
    }

    #[test]
    fn plan_is_the_chunk_bodies_not_the_file_size() {
        let (_dir, path) = write(&zck(&[0, 1000, 24], 4, 1, 2));
        let plan = Plan::open(&path).expect("parse");
        assert_eq!(plan.total, 1024);
        assert_eq!(
            plan.header_len,
            std::fs::metadata(&path).unwrap().len() - 1024
        );
        assert_eq!(
            plan.chunks[0].len, 0,
            "the dictionary chunk carries no bytes"
        );
        assert_eq!(plan.chunks[1].start, plan.header_len);
        assert_eq!(plan.chunks[2].start, plan.header_len + 1000);
        // Adjacent chunk bodies coalesce into one served range; the header is
        // never inside it.
        let body = plan.body();
        assert_eq!(body.ranges().len(), 1);
        assert!(!body.contains(0, 1), "the header is not plan bytes");
        assert!(body.contains(plan.header_len, plan.total));
    }

    #[test]
    fn a_non_zchunk_is_refused() {
        let (_dir, path) = write(b"not a zchunk at all");
        assert!(matches!(Plan::open(&path), Err(PlanError::Format(_))));
    }

    #[test]
    fn a_truncated_body_is_refused() {
        let mut bytes = zck(&[0, 4096], 4, 1, 2);
        bytes.truncate(bytes.len() - 10);
        let (_dir, path) = write(&bytes);
        let error = Plan::open(&path).expect_err("truncated");
        assert!(
            error.to_string().contains("chunk bodies declare"),
            "{error}"
        );
    }

    #[test]
    fn a_delta_source_needs_uncompressed_sha256_zstd_chunks() {
        let (_dir, path) = write(&zck(&[0, 16], 0, 1, 2));
        assert!(Plan::open(&path)
            .unwrap_err()
            .to_string()
            .contains("zck -u"));
        let (_dir, path) = write(&zck(&[0, 16], 4, 0, 2));
        assert!(Plan::open(&path)
            .unwrap_err()
            .to_string()
            .contains("sha256"));
        let (_dir, path) = write(&zck(&[0, 16], 4, 1, 1));
        assert!(Plan::open(&path).unwrap_err().to_string().contains("zstd"));
    }

    /// Build a `.zck` with explicit `(compressed_len, uncompressed_digest)` per chunk.
    fn zck_with_digests(entries: &[(u64, u8)], compression: u64) -> Vec<u8> {
        let mut index = Vec::new();
        ci(1, &mut index); // sha256
        ci(entries.len() as u64, &mut index);
        for &(len, tag) in entries {
            index.extend_from_slice(&[tag.wrapping_add(0x40); 32]);
            index.extend_from_slice(&[tag; 32]);
            ci(len, &mut index);
            ci(len, &mut index);
        }
        let mut tail = Vec::new();
        ci(4, &mut tail);
        ci(compression, &mut tail);
        ci(index.len() as u64, &mut tail);
        tail.extend_from_slice(&index);
        let mut out = Vec::new();
        out.extend_from_slice(LEAD);
        ci(1, &mut out);
        ci(32 + tail.len() as u64, &mut out);
        out.extend_from_slice(&[0u8; 32]);
        out.extend_from_slice(&[0u8; 32]);
        out.extend_from_slice(&tail);
        let body: u64 = entries.iter().map(|(len, _)| *len).sum();
        out.extend(std::iter::repeat_n(0x5a, body as usize));
        out
    }

    #[test]
    fn detached_header_parses_plan_and_source_index_computes_slot_reuse() {
        let target_bytes = zck_with_digests(&[(0, 0), (1000, 1), (2000, 2), (500, 3)], 2);
        let (_dir, target_path) = write(&target_bytes);
        let from_file = Plan::open(&target_path).expect("parse target zck");

        // Detached `\0ZHR1` header (identical to `slot.ext4` inside `.swu`)
        // must produce the exact same plan without touching the body.
        let mut detached = target_bytes[..from_file.header_len as usize].to_vec();
        detached[..5].copy_from_slice(DETACHED_LEAD);
        let from_hdr =
            Plan::from_header(&detached, target_bytes.len() as u64).expect("parse detached header");
        assert_eq!(from_hdr, from_file);

        // Source index matching chunks 1 and 2 (both `compression=0` from
        // `zck --header-only` and `compression=2` from a promoted `.swu`).
        for compression in [0u64, 2u64] {
            let src_zck = zck_with_digests(&[(0, 0), (1000, 1), (2000, 2), (999, 9)], compression);
            let src_hdr_len = header_extent(&src_zck).expect("src header extent") as usize;
            let mut src_zhr = src_zck[..src_hdr_len].to_vec();
            src_zhr[..5].copy_from_slice(DETACHED_LEAD);

            let digests = parse_source_digests(&src_zhr).expect("parse source.zhr");
            assert_eq!(digests.len(), 3, "empty dictionary chunk must be excluded");
            assert_eq!(from_hdr.slot_reused(&digests), 3000);

            let cache_dir = tempfile::tempdir().expect("cache dir");
            let cache = RangeCache::open(
                cache_dir.path(),
                crate::config::Component::Mdb,
                from_hdr.body(),
            )
            .expect("open cache");
            let est = from_hdr.estimate_with_source(&cache, Some(&digests));
            assert_eq!(est.total, 3500);
            assert_eq!(est.reused, 3000);
            assert_eq!(est.fetch, 500);
        }
    }
}
