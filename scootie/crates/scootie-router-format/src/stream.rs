//! Streaming encoders/decoders for the row and geocoder record indexes.
//!
//! Both indexes share the same layout:
//! magic[8] | version u32 | flags u32 = 0 | total u64, followed by one group
//! per kind: count varint, keys (first u64 + deltas), content hashes
//! (8-byte LE each), offsets (first varint + deltas), lengths (varints).

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};

use sha2::{Digest, Sha256};

use crate::FormatError;

const INDEX_HEADER_LEN: usize = 24;
const MAX_ENTRY_LEN: usize = 64 * 1024 * 1024;

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], FormatError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| FormatError::new("index length overflow"))?;
        if end > self.data.len() {
            return Err(FormatError::new("truncated index"));
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, FormatError> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, FormatError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64_le(&mut self) -> Result<u64, FormatError> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn varint(&mut self) -> Result<u64, FormatError> {
        let mut value = 0u64;
        let mut shift = 0u32;
        for i in 0..10 {
            let byte = self.u8()?;
            if i == 9 && byte > 1 {
                return Err(FormatError::new("index varint overflow"));
            }
            if i > 0 && byte == 0 {
                return Err(FormatError::new("index non-minimal varint"));
            }
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
            shift += 7;
        }
        Err(FormatError::new("index varint too long"))
    }

    fn finish(&self) -> Result<(), FormatError> {
        if self.pos == self.data.len() {
            Ok(())
        } else {
            Err(FormatError::new("trailing bytes in index"))
        }
    }
}

pub(crate) struct StreamIndexEntry {
    pub kind: u8,
    pub key: u64,
    pub content_hash: u64,
    pub offset: u64,
    pub len: u32,
}

pub(crate) struct StreamIndexIter<'a> {
    main: Cursor<'a>,
    kinds: &'static [u8],
    kind_idx: usize,
    remaining: usize,
    kind: u8,
    keys: Cursor<'a>,
    hashes: Cursor<'a>,
    offsets: Cursor<'a>,
    lens: Cursor<'a>,
    first_in_kind: bool,
    prev_key: u64,
    prev_offset: u64,
    total: u64,
    entries_seen: u64,
    offset_so_far: u64,
    expected_rows_len: u64,
    done: bool,
}

impl<'a> StreamIndexIter<'a> {
    pub(crate) fn new(
        index: &'a [u8],
        magic: &[u8; 8],
        version: u32,
        kinds: &'static [u8],
        expected_rows_len: u64,
    ) -> Result<Self, FormatError> {
        let mut main = Cursor::new(index);
        if main.take(8)? != magic {
            return Err(FormatError::new("invalid index magic"));
        }
        if main.u32()? != version {
            return Err(FormatError::new("unsupported index version"));
        }
        if main.u32()? != 0 {
            return Err(FormatError::new("index flags must be zero"));
        }
        let total = main.u64_le()?;
        Ok(Self {
            main,
            kinds,
            kind_idx: 0,
            remaining: 0,
            kind: 0,
            keys: Cursor::new(&[]),
            hashes: Cursor::new(&[]),
            offsets: Cursor::new(&[]),
            lens: Cursor::new(&[]),
            first_in_kind: true,
            prev_key: 0,
            prev_offset: 0,
            total,
            entries_seen: 0,
            offset_so_far: 0,
            expected_rows_len,
            done: false,
        })
    }

    fn start_next_kind(&mut self) -> Result<bool, FormatError> {
        while self.kind_idx < self.kinds.len() {
            let kind = self.kinds[self.kind_idx];
            self.kind_idx += 1;
            let count = usize::try_from(self.main.varint()?)
                .map_err(|_| FormatError::new("index kind count too long"))?;
            if count == 0 {
                continue;
            }
            let keys_start = self.main.pos;
            self.main.u64_le()?;
            for _ in 1..count {
                self.main.varint()?;
            }
            let keys_end = self.main.pos;
            let hashes_len = count
                .checked_mul(8)
                .ok_or_else(|| FormatError::new("index hashes too long"))?;
            self.main.take(hashes_len)?;
            let hashes_end = self.main.pos;
            for _ in 0..count {
                self.main.varint()?;
            }
            let offsets_end = self.main.pos;
            for _ in 0..count {
                let len = usize::try_from(self.main.varint()?)
                    .map_err(|_| FormatError::new("index row length too long"))?;
                if len == 0 || len > MAX_ENTRY_LEN {
                    return Err(FormatError::new("index row length out of range"));
                }
            }
            let lens_end = self.main.pos;
            let index = self.main.data;
            self.kind = kind;
            self.remaining = count;
            self.first_in_kind = true;
            self.keys = Cursor::new(&index[keys_start..keys_end]);
            self.hashes = Cursor::new(&index[keys_end..hashes_end]);
            self.offsets = Cursor::new(&index[hashes_end..offsets_end]);
            self.lens = Cursor::new(&index[offsets_end..lens_end]);
            return Ok(true);
        }
        self.main.finish()?;
        if self.entries_seen != self.total {
            return Err(FormatError::new("index entry count mismatch"));
        }
        if self.offset_so_far != self.expected_rows_len {
            return Err(FormatError::new("index rows length mismatch"));
        }
        self.done = true;
        Ok(false)
    }

    pub(crate) fn next(&mut self) -> Result<Option<StreamIndexEntry>, FormatError> {
        if self.done {
            return Ok(None);
        }
        if self.remaining == 0 && !self.start_next_kind()? {
            return Ok(None);
        }
        let key = if self.first_in_kind {
            self.keys.u64_le()?
        } else {
            let delta = self.keys.varint()?;
            if delta == 0 {
                return Err(FormatError::new("duplicate index key"));
            }
            self.prev_key
                .checked_add(delta)
                .ok_or_else(|| FormatError::new("index key overflow"))?
        };
        let content_hash = self.hashes.u64_le()?;
        let offset = if self.first_in_kind {
            self.offsets.varint()?
        } else {
            let delta = self.offsets.varint()?;
            if delta == 0 {
                return Err(FormatError::new("duplicate index row offset"));
            }
            self.prev_offset
                .checked_add(delta)
                .ok_or_else(|| FormatError::new("index offset overflow"))?
        };
        let len = u32::try_from(self.lens.varint()?)
            .map_err(|_| FormatError::new("index row length too long"))?;
        if len == 0 || len as usize > MAX_ENTRY_LEN {
            return Err(FormatError::new("index row length out of range"));
        }
        if offset != self.offset_so_far {
            return Err(FormatError::new("index row offsets are not contiguous"));
        }
        let next_offset = offset
            .checked_add(len as u64)
            .ok_or_else(|| FormatError::new("index row extent overflow"))?;
        if next_offset > self.expected_rows_len {
            return Err(FormatError::new("index row exceeds rows section"));
        }
        self.first_in_kind = false;
        self.prev_key = key;
        self.prev_offset = offset;
        self.remaining -= 1;
        self.entries_seen += 1;
        self.offset_so_far = next_offset;
        if self.remaining == 0 {
            self.keys.finish()?;
            self.hashes.finish()?;
            self.offsets.finish()?;
            self.lens.finish()?;
        }
        Ok(Some(StreamIndexEntry {
            kind: self.kind,
            key,
            content_hash,
            offset,
            len,
        }))
    }
}

fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

pub(crate) struct IndexFileWriter {
    file: BufWriter<File>,
    index_offset: u64,
    magic: [u8; 8],
    version: u32,
    total: u64,
    total_kinds: u8,
    next_kind: u8,
    kind: Option<u8>,
    count: usize,
    first_key: u64,
    prev_key: u64,
    first_offset: u64,
    prev_offset: u64,
    keys: Vec<u8>,
    hashes: Vec<u8>,
    offsets: Vec<u8>,
    lens: Vec<u8>,
}

impl IndexFileWriter {
    pub(crate) fn new(
        file: BufWriter<File>,
        magic: &[u8; 8],
        version: u32,
        total_kinds: u8,
    ) -> Result<Self, FormatError> {
        Self::new_at(file, 0, magic, version, total_kinds)
    }

    pub(crate) fn new_at(
        mut file: BufWriter<File>,
        index_offset: u64,
        magic: &[u8; 8],
        version: u32,
        total_kinds: u8,
    ) -> Result<Self, FormatError> {
        file.seek(SeekFrom::Start(index_offset))?;
        let mut writer = Self {
            file,
            index_offset,
            magic: *magic,
            version,
            total: 0,
            total_kinds,
            next_kind: 1,
            kind: None,
            count: 0,
            first_key: 0,
            prev_key: 0,
            first_offset: 0,
            prev_offset: 0,
            keys: Vec::new(),
            hashes: Vec::new(),
            offsets: Vec::new(),
            lens: Vec::new(),
        };
        writer.file.write_all(&[0u8; INDEX_HEADER_LEN])?;
        Ok(writer)
    }

    fn flush_group(&mut self) -> Result<(), FormatError> {
        if self.kind.take().is_none() {
            return Ok(());
        }
        if self.count == 0 {
            return Ok(());
        }
        let mut head = Vec::new();
        put_varint(&mut head, self.count as u64);
        head.extend_from_slice(&self.first_key.to_le_bytes());
        self.file.write_all(&head)?;
        self.file.write_all(&self.keys)?;
        self.file.write_all(&self.hashes)?;
        let mut off = Vec::new();
        put_varint(&mut off, self.first_offset);
        self.file.write_all(&off)?;
        self.file.write_all(&self.offsets)?;
        self.file.write_all(&self.lens)?;
        self.keys.clear();
        self.hashes.clear();
        self.offsets.clear();
        self.lens.clear();
        self.count = 0;
        Ok(())
    }

    pub(crate) fn push(
        &mut self,
        kind: u8,
        key: u64,
        content_hash: u64,
        offset: u64,
        len: u32,
    ) -> Result<(), FormatError> {
        if len == 0 || len as usize > MAX_ENTRY_LEN {
            return Err(FormatError::new("index row length out of range"));
        }
        match self.kind {
            Some(prev_kind) if prev_kind != kind => {
                self.flush_group()?;
                self.start_group(kind, key, offset)?;
            }
            Some(_) => {
                let delta = key
                    .checked_sub(self.prev_key)
                    .filter(|d| *d != 0)
                    .ok_or_else(|| FormatError::new("index keys are not sorted"))?;
                put_varint(&mut self.keys, delta);
                let off_delta = offset
                    .checked_sub(self.prev_offset)
                    .filter(|d| *d != 0)
                    .ok_or_else(|| FormatError::new("index offsets are not increasing"))?;
                put_varint(&mut self.offsets, off_delta);
            }
            None => self.start_group(kind, key, offset)?,
        }
        self.hashes.extend_from_slice(&content_hash.to_le_bytes());
        put_varint(&mut self.lens, len as u64);
        self.prev_key = key;
        self.prev_offset = offset;
        self.count += 1;
        self.total += 1;
        Ok(())
    }

    fn start_group(&mut self, kind: u8, key: u64, offset: u64) -> Result<(), FormatError> {
        if kind < self.next_kind || kind > self.total_kinds {
            return Err(FormatError::new("index kinds are not ordered"));
        }
        for _ in self.next_kind..kind {
            self.file.write_all(&[0])?;
        }
        self.next_kind = kind + 1;
        self.kind = Some(kind);
        self.count = 0;
        self.first_key = key;
        self.prev_key = key;
        self.first_offset = offset;
        self.prev_offset = offset;
        Ok(())
    }

    pub(crate) fn finish(mut self) -> Result<(), FormatError> {
        self.flush_group()?;
        for _ in self.next_kind..=self.total_kinds {
            self.file.write_all(&[0])?;
        }
        self.file.flush()?;
        let file = self.file.get_mut();
        file.seek(SeekFrom::Start(self.index_offset))?;
        file.write_all(&self.magic)?;
        file.write_all(&self.version.to_le_bytes())?;
        file.write_all(&0u32.to_le_bytes())?;
        file.write_all(&self.total.to_le_bytes())?;
        file.flush()?;
        Ok(())
    }
}

pub(crate) fn sha256_file(path: &std::path::Path) -> Result<[u8; 32], std::io::Error> {
    use std::io::Read;
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}
