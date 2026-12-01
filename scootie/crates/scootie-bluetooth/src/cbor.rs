//! The CBOR subset the USOCK protocol speaks (`nrf/UART.md` "CBOR Message Format").
//!
//! Messages are one map of one map: `{messageType: {absoluteSubtype: value}}`
//! where `absoluteSubtype = messageType + relativeSubtype` and the value is an
//! integer, a string, or a small integer array. That is the whole vocabulary the
//! nRF firmware and this service exchange, so the codec is a byte-exact
//! encoder/decoder for exactly that shape — not a general CBOR library.

/// A decoded CBOR value from the nRF.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    /// Unsigned integer (major type 0).
    U64(u64),
    /// Negative integer (major type 1), carried as the signed value.
    I64(i64),
    /// Byte string (major type 2).
    Bytes(Vec<u8>),
    /// Text string (major type 3).
    Text(String),
    /// Array (major type 4).
    Array(Vec<Value>),
    /// CBOR `null`: the RTC get request carries a valueless key.
    Null,
}

impl Value {
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Value::U64(v) => Some(*v),
            Value::I64(v) if *v >= 0 => Some(*v as u64),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::U64(v) => i64::try_from(*v).ok(),
            Value::I64(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_text(&self) -> Option<String> {
        match self {
            Value::Text(t) => Some(t.clone()),
            Value::Bytes(b) => String::from_utf8(b.clone()).ok(),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub struct CborError(pub String);

impl std::fmt::Display for CborError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cbor: {}", self.0)
    }
}

/// One `(messageType, absoluteSubtype, value)` triple of the outer map.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub msg_type: u16,
    pub subtype: u16,
    pub value: Value,
}

/// Encode `{msg_type: {msg_type + subtype: value}}` — exactly the bytes
/// `writeUARTMessage`/`writeUARTMessageString`/`writeUARTMessage32` produce.
pub fn encode(msg_type: u16, subtype: u16, value: &Value) -> Vec<u8> {
    encode_entries(msg_type, &[(subtype, value.clone())])
}

/// Encode `{msg_type: {msg_type + subtype: value, …}}` — several inner keys in
/// one outer map, which is what the host-session request frame carries.
pub fn encode_entries(msg_type: u16, entries: &[(u16, Value)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + entries.len() * 8);
    out.push(0xA1); // map(1)
    put_uint(&mut out, msg_type as u64);
    put_head(&mut out, 0xA0, entries.len() as u64);
    for (subtype, value) in entries {
        put_uint(&mut out, msg_type.wrapping_add(*subtype) as u64);
        put_value(&mut out, value);
    }
    out
}

fn put_uint(out: &mut Vec<u8>, v: u64) {
    if v < 24 {
        out.push(v as u8);
    } else if v <= u8::MAX as u64 {
        out.push(0x18);
        out.push(v as u8);
    } else if v <= u16::MAX as u64 {
        out.push(0x19);
        out.extend_from_slice(&(v as u16).to_be_bytes());
    } else if v <= u32::MAX as u64 {
        out.push(0x1A);
        out.extend_from_slice(&(v as u32).to_be_bytes());
    } else {
        out.push(0x1B);
        out.extend_from_slice(&v.to_be_bytes());
    }
}

fn put_value(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::U64(v) => put_uint(out, *v),
        Value::I64(v) => {
            if *v >= 0 {
                put_uint(out, *v as u64);
                return;
            }
            let n = (-1 - *v) as u64;
            let major = 0x20u8;
            if n < 24 {
                out.push(major | n as u8);
            } else if n <= u8::MAX as u64 {
                out.push(major | 24);
                out.push(n as u8);
            } else if n <= u16::MAX as u64 {
                out.push(major | 25);
                out.extend_from_slice(&(n as u16).to_be_bytes());
            } else if n <= u32::MAX as u64 {
                out.push(major | 26);
                out.extend_from_slice(&(n as u32).to_be_bytes());
            } else {
                out.push(major | 27);
                out.extend_from_slice(&n.to_be_bytes());
            }
        }
        Value::Bytes(b) => {
            put_head(out, 0x40, b.len() as u64);
            out.extend_from_slice(b);
        }
        Value::Text(t) => {
            put_head(out, 0x60, t.len() as u64);
            out.extend_from_slice(t.as_bytes());
        }
        Value::Array(items) => {
            put_head(out, 0x80, items.len() as u64);
            for i in items {
                put_value(out, i);
            }
        }
        Value::Null => out.push(0xF6),
    }
}

fn put_head(out: &mut Vec<u8>, major: u8, n: u64) {
    if n < 24 {
        out.push(major | n as u8);
    } else if n <= u8::MAX as u64 {
        out.push(major | 24);
        out.push(n as u8);
    } else if n <= u16::MAX as u64 {
        out.push(major | 25);
        out.extend_from_slice(&(n as u16).to_be_bytes());
    } else {
        out.push(major | 26);
        out.extend_from_slice(&(n as u32).to_be_bytes());
    }
}

/// Decode the outer map into its entries. Tolerant of the two shapes the
/// firmware emits: the usual `{type: {abs: value}}` and the accelerometer
/// quirk where outer and inner keys collapse to `0x0200`.
pub fn decode(bytes: &[u8]) -> Result<Vec<Entry>, CborError> {
    let mut r = Reader { buf: bytes, at: 0 };
    let outer_len = r.map_len()?;
    // Exactly one top-level key is required; any other count is an "unexpected
    // top-level structure" warning that dispatches nothing, as does the empty
    // map (ACK). Decoding only serves that path, so mirror its outcome here.
    if outer_len != 1 {
        return Ok(Vec::new());
    }
    let (key_major, key) = r.head()?;
    if key_major != 0 {
        return Err(CborError(format!(
            "top-level key must be an unsigned integer, major {key_major}"
        )));
    }
    if key > u16::MAX as u64 {
        // Unmarshalling into map[uint16]… fails for an out-of-range key.
        return Err(CborError(format!("top-level key {key} overflows uint16")));
    }
    let msg_type = key as u16;

    let inner_len = r.map_len()?;
    let mut out = Vec::new();
    for _ in 0..inner_len {
        let (sub_major, subtype) = r.head()?;
        if sub_major != 0 {
            // Inner keys must be unsigned; a non-integer key is skipped.
            r.value()?;
            continue;
        }
        let value = r.value()?;
        if subtype > u16::MAX as u64 {
            // Out-of-range sub-type: skipped with a warning.
            continue;
        }
        out.push(Entry {
            msg_type,
            subtype: subtype as u16,
            value,
        });
    }
    if r.at != bytes.len() {
        return Err(CborError(format!(
            "{} bytes of extraneous data",
            bytes.len() - r.at
        )));
    }
    Ok(out)
}

struct Reader<'a> {
    buf: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn head(&mut self) -> Result<(u8, u64), CborError> {
        let b = *self
            .buf
            .get(self.at)
            .ok_or_else(|| CborError("truncated".into()))?;
        self.at += 1;
        let major = b >> 5;
        let info = b & 0x1F;
        let n = match info {
            0..=23 => info as u64,
            24 => self.take_n::<1>()?,
            25 => self.take_n::<2>()?,
            26 => self.take_n::<4>()?,
            27 => self.take_n::<8>()?,
            _ => return Err(CborError(format!("reserved additional info {info}"))),
        };
        Ok((major, n))
    }

    fn take_n<const N: usize>(&mut self) -> Result<u64, CborError> {
        let end = self.at + N;
        if end > self.buf.len() {
            return Err(CborError("truncated".into()));
        }
        let mut v = 0u64;
        for &b in &self.buf[self.at..end] {
            v = (v << 8) | b as u64;
        }
        self.at = end;
        Ok(v)
    }

    fn map_len(&mut self) -> Result<u64, CborError> {
        let (major, n) = self.head()?;
        if major != 5 {
            return Err(CborError(format!("expected map, major {major}")));
        }
        Ok(n)
    }

    fn value(&mut self) -> Result<Value, CborError> {
        let (major, n) = self.head()?;
        match major {
            0 => Ok(Value::U64(n)),
            1 => Ok(Value::I64(-1 - n as i64)),
            2 => Ok(Value::Bytes(self.take(n as usize)?.to_vec())),
            3 => {
                let raw = self.take(n as usize)?.to_vec();
                // fxamacker's default decoder rejects invalid UTF-8 text.
                String::from_utf8(raw)
                    .map(Value::Text)
                    .map_err(|_| CborError("invalid UTF-8 string".into()))
            }
            4 => {
                let mut items = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    items.push(self.value()?);
                }
                Ok(Value::Array(items))
            }
            // simple(22) = null; other simple values stay unsupported.
            7 if n == 22 => Ok(Value::Null),
            _ => Err(CborError(format!("unsupported value major {major}"))),
        }
    }

    fn take(&mut self, n: usize) -> Result<&[u8], CborError> {
        let end = self.at + n;
        if end > self.buf.len() {
            return Err(CborError("truncated".into()));
        }
        let s = &self.buf[self.at..end];
        self.at = end;
        Ok(s)
    }
}
