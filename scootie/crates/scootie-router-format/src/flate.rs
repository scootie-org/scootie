//! Raw DEFLATE (RFC 1951, no zlib/gzip wrapper) with optional preset dictionary.
//!
//! Wire compatibility: zlib `deflateInit2(level, Z_DEFLATED, -15, 8, Z_DEFAULT_STRATEGY)`
//! plus `deflateSetDictionary` / `inflateInit2(-15)` plus `inflateSetDictionary`.
//! A preset dictionary must be supplied out-of-band; raw DEFLATE carries no
//! dictionary id or checksum.

use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};

use crate::FormatError;

const CHUNK: usize = 64 * 1024;

/// Compress bytes as raw DEFLATE at `level` (0..=9), optionally with a preset
/// dictionary (the last 32 KiB of the dictionary form the initial window).
pub fn raw_deflate(level: u32, input: &[u8], dict: Option<&[u8]>) -> Result<Vec<u8>, FormatError> {
    if level > 9 {
        return Err(FormatError::new("raw deflate level out of range"));
    }
    let mut encoder = Compress::new_with_window_bits(Compression::new(level), false, 15);
    if let Some(dict) = dict {
        if !dict.is_empty() {
            encoder
                .set_dictionary(dict)
                .map_err(|e| FormatError::new(format!("raw deflate set_dictionary: {e}")))?;
        }
    }
    let mut out = Vec::with_capacity(input.len() / 4 + CHUNK);
    let mut pos = 0usize;
    loop {
        out.reserve(CHUNK);
        let before_in = encoder.total_in();
        let before_out = encoder.total_out();
        let status = encoder
            .compress_vec(&input[pos..], &mut out, FlushCompress::Finish)
            .map_err(|e| FormatError::new(format!("raw deflate: {e}")))?;
        let consumed = (encoder.total_in() - before_in) as usize;
        let produced = (encoder.total_out() - before_out) as usize;
        pos += consumed;
        if status == Status::StreamEnd {
            if pos != input.len() {
                return Err(FormatError::new("raw deflate did not consume all input"));
            }
            return Ok(out);
        }
        if consumed == 0 && produced == 0 {
            return Err(FormatError::new("raw deflate made no progress"));
        }
    }
}

/// Inflate raw DEFLATE, rejecting output longer than `max_len` without
/// allocating beyond it. Requires the exact output length check by callers.
pub fn raw_inflate(
    input: &[u8],
    max_len: usize,
    dict: Option<&[u8]>,
) -> Result<Vec<u8>, FormatError> {
    let mut decoder = Decompress::new_with_window_bits(false, 15);
    if let Some(dict) = dict {
        if !dict.is_empty() {
            decoder
                .set_dictionary(dict)
                .map_err(|e| FormatError::new(format!("raw inflate set_dictionary: {e}")))?;
        }
    }
    let mut out = Vec::with_capacity((input.len().saturating_mul(4)).min(max_len).min(CHUNK));
    let mut pos = 0usize;
    loop {
        out.reserve(CHUNK);
        let before_in = decoder.total_in();
        let before_out = decoder.total_out();
        let status = decoder
            .decompress_vec(&input[pos..], &mut out, FlushDecompress::Finish)
            .map_err(|e| FormatError::new(format!("raw inflate: {e}")))?;
        if out.len() > max_len.saturating_add(CHUNK) {
            return Err(FormatError::new("raw inflate output exceeds limit"));
        }
        let consumed = (decoder.total_in() - before_in) as usize;
        let produced = (decoder.total_out() - before_out) as usize;
        pos += consumed;
        if status == Status::StreamEnd {
            if out.len() > max_len {
                return Err(FormatError::new("raw inflate output exceeds limit"));
            }
            if pos != input.len() {
                return Err(FormatError::new("trailing bytes in raw deflate stream"));
            }
            return Ok(out);
        }
        if consumed == 0 && produced == 0 {
            return Err(FormatError::new("raw inflate made no progress"));
        }
    }
}
