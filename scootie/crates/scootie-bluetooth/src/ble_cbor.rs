//! General CBOR for the BLE tunnel.
//!
//! The USOCK link keeps its own narrow subset in [`crate::cbor`]; this module is
//! the phone-facing codec: maps, arrays, byte/text strings, integers, bools,
//! floats and null. It encodes canonically (RFC 7049 §3.9 key ordering, shortest
//! float that round-trips) so the shared `schema/cbor-vectors.json` corpus is a
//! byte-exact reference in both directions.

/// One decoded CBOR value.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    U64(u64),
    I64(i64),
    Float(f64),
    Bytes(Vec<u8>),
    Text(String),
    Array(Vec<Value>),
    /// Preserves document order; the encoder canonicalises it.
    Map(Vec<(Value, Value)>),
}

impl Value {
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Value::U64(v) => Some(*v),
            Value::I64(v) if *v >= 0 => Some(*v as u64),
            _ => None,
        }
    }

    pub fn as_u16(&self) -> Option<u16> {
        u16::try_from(self.as_u64()?).ok()
    }

    pub fn as_u32(&self) -> Option<u32> {
        u32::try_from(self.as_u64()?).ok()
    }

    pub fn as_u8(&self) -> Option<u8> {
        u8::try_from(self.as_u64()?).ok()
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Float(f) => Some(*f),
            Value::U64(v) => Some(*v as f64),
            Value::I64(v) => Some(*v as f64),
            _ => None,
        }
    }

    pub fn as_text(&self) -> Option<&str> {
        match self {
            Value::Text(t) => Some(t),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Value::Bytes(b) => Some(b),
            _ => None,
        }
    }

    /// A map key as text (the tunnel's maps are text-keyed).
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Map(entries) => entries.iter().find_map(|(k, v)| match k {
                Value::Text(t) if t == key => Some(v),
                _ => None,
            }),
            _ => None,
        }
    }

    /// Field as text, absent → `None`.
    pub fn text_field(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(Value::as_text)
    }

    pub fn u64_field(&self, key: &str) -> Option<u64> {
        self.get(key).and_then(Value::as_u64)
    }

    pub fn u32_field(&self, key: &str) -> Option<u32> {
        self.get(key).and_then(Value::as_u32)
    }

    pub fn u16_field(&self, key: &str) -> Option<u16> {
        self.get(key).and_then(Value::as_u16)
    }

    pub fn bool_field(&self, key: &str) -> Option<bool> {
        self.get(key).and_then(Value::as_bool)
    }

    pub fn bytes_field(&self, key: &str) -> Option<&[u8]> {
        self.get(key).and_then(Value::as_bytes)
    }

    pub fn f64_field(&self, key: &str) -> Option<f64> {
        self.get(key).and_then(Value::as_f64)
    }
}

/// Build a text-keyed map from pairs.
pub fn map(entries: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
    Value::Map(
        entries
            .into_iter()
            .map(|(k, v)| (Value::Text(k.to_string()), v))
            .collect(),
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CborError(pub String);

impl std::fmt::Display for CborError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cbor: {}", self.0)
    }
}

impl std::error::Error for CborError {}

fn err<T>(msg: impl Into<String>) -> Result<T, CborError> {
    Err(CborError(msg.into()))
}

// ------------------------------------------------------------------ encoding

/// Encode one value canonically.
pub fn encode(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    put(&mut out, value);
    out
}

fn put(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Null => out.push(0xF6),
        Value::Bool(false) => out.push(0xF4),
        Value::Bool(true) => out.push(0xF5),
        Value::U64(v) => put_uint(out, 0x00, *v),
        Value::I64(v) => put_i64(out, *v),
        Value::Bytes(b) => put_bytes(out, b),
        Value::Text(t) => put_text(out, t),
        Value::Array(items) => {
            put_head(out, 0x80, items.len() as u64);
            for item in items {
                put(out, item);
            }
        }
        Value::Map(entries) => {
            // Canonical ordering: shortest encoded key first, then bytewise.
            let mut encoded: Vec<(Vec<u8>, Vec<u8>)> = entries
                .iter()
                .map(|(k, v)| {
                    let mut kb = Vec::new();
                    put(&mut kb, k);
                    let mut vb = Vec::new();
                    put(&mut vb, v);
                    (kb, vb)
                })
                .collect();
            encoded.sort_by(|a, b| a.0.len().cmp(&b.0.len()).then_with(|| a.0.cmp(&b.0)));
            put_head(out, 0xA0, encoded.len() as u64);
            for (k, v) in encoded {
                out.extend_from_slice(&k);
                out.extend_from_slice(&v);
            }
        }
        Value::Float(x) => put_float(out, *x),
    }
}

pub(crate) fn put_uint(out: &mut Vec<u8>, major: u8, n: u64) {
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

pub(crate) fn put_head(out: &mut Vec<u8>, major: u8, n: u64) {
    put_uint(out, major, n);
}

pub(crate) fn put_i64(out: &mut Vec<u8>, v: i64) {
    if v >= 0 {
        put_uint(out, 0x00, v as u64);
    } else {
        put_uint(out, 0x20, (-1i64).wrapping_sub(v) as u64);
    }
}

pub(crate) fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_head(out, 0x40, b.len() as u64);
    out.extend_from_slice(b);
}

pub(crate) fn put_text(out: &mut Vec<u8>, t: &str) {
    put_head(out, 0x60, t.len() as u64);
    out.extend_from_slice(t.as_bytes());
}

fn put_float(out: &mut Vec<u8>, x: f64) {
    if x.is_nan() {
        // Canonical NaN is the half-precision quiet NaN.
        out.extend_from_slice(&[0xF9, 0x7E, 0x00]);
        return;
    }
    if let Some(bits) = f64_to_f16_exact(x) {
        out.push(0xF9);
        out.extend_from_slice(&bits.to_be_bytes());
        return;
    }
    if f32_round_trips(x) {
        out.push(0xFA);
        out.extend_from_slice(&(x as f32).to_bits().to_be_bytes());
        return;
    }
    out.push(0xFB);
    out.extend_from_slice(&x.to_bits().to_be_bytes());
}

fn f32_round_trips(x: f64) -> bool {
    (x as f32) as f64 == x && !x.is_infinite()
}

/// Exact IEEE-754 binary16 representation, or `None` when rounding would
/// change the value.
fn f64_to_f16_exact(x: f64) -> Option<u16> {
    if x.is_infinite() {
        return Some(if x > 0.0 { 0x7C00 } else { 0xFC00 });
    }
    if x == 0.0 {
        return Some(if x.is_sign_negative() { 0x8000 } else { 0x0000 });
    }
    let sign: u16 = if x.is_sign_negative() { 0x8000 } else { 0 };
    let ax = x.abs();
    let exp = ((ax.to_bits() >> 52) & 0x7FF) as i32 - 1023;
    let mant = ax.to_bits() & ((1u64 << 52) - 1);
    // Values representable in binary16: exp in [-14, 15] normal, or subnormal.
    if exp > 15 {
        return None;
    }
    let bits = if exp >= -14 {
        // 1.mantissa with 10 fractional bits.
        let frac = mant >> 42;
        if mant & ((1u64 << 42) - 1) != 0 {
            return None;
        }
        let biased = (exp + 15) as u16;
        sign | (biased << 10) | frac as u16
    } else if exp >= -24 {
        // Subnormal: implicit leading 1 shifts right.
        let shift = (-14 - exp) as u32;
        let full = (1u64 << 52) | mant;
        let drop = 42 + shift;
        if drop >= 64 || full & ((1u64 << drop) - 1) != 0 {
            return None;
        }
        sign | (full >> drop) as u16
    } else {
        return None;
    };
    if f16_to_f64(bits) == x {
        Some(bits)
    } else {
        None
    }
}

fn f16_to_f64(bits: u16) -> f64 {
    let sign = if bits & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exp = ((bits >> 10) & 0x1F) as i32;
    let frac = (bits & 0x03FF) as f64;
    let magnitude = if exp == 0 {
        frac * 2f64.powi(-24)
    } else if exp == 0x1F {
        if frac == 0.0 {
            f64::INFINITY
        } else {
            f64::NAN
        }
    } else {
        (1.0 + frac / 1024.0) * 2f64.powi(exp - 15)
    };
    sign * magnitude
}

// ------------------------------------------------------------------ decoding

/// Maximum CBOR container/tag nesting depth accepted by [`decode`].
/// Real protocol envelopes nest at most ~5 levels deep; capping recursion
/// prevents an unauthenticated peer from crashing the service with a stack
/// overflow via deeply nested arrays, maps, or tags.
pub const MAX_DECODE_DEPTH: usize = 32;

/// Decode exactly one value; trailing bytes are an error.
pub fn decode(bytes: &[u8]) -> Result<Value, CborError> {
    let mut r = Reader {
        buf: bytes,
        at: 0,
        depth: 0,
    };
    let value = r.value()?;
    if r.at != bytes.len() {
        return err(format!("{} bytes of trailing data", bytes.len() - r.at));
    }
    Ok(value)
}

struct Reader<'a> {
    buf: &'a [u8],
    at: usize,
    depth: usize,
}

impl Reader<'_> {
    fn byte(&mut self) -> Result<u8, CborError> {
        let b = *self
            .buf
            .get(self.at)
            .ok_or_else(|| CborError("truncated".into()))?;
        self.at += 1;
        Ok(b)
    }

    fn take(&mut self, n: usize) -> Result<&[u8], CborError> {
        let end = self
            .at
            .checked_add(n)
            .ok_or_else(|| CborError("length overflow".into()))?;
        if end > self.buf.len() {
            return err("truncated");
        }
        let s = &self.buf[self.at..end];
        self.at = end;
        Ok(s)
    }

    fn take_array<const N: usize>(&mut self) -> Result<[u8; N], CborError> {
        self.take(N)?
            .try_into()
            .map_err(|_| CborError("truncated".into()))
    }

    fn argument(&mut self, info: u8) -> Result<u64, CborError> {
        Ok(match info {
            0..=23 => info as u64,
            24 => self.byte()? as u64,
            25 => u16::from_be_bytes(self.take_array()?) as u64,
            26 => u32::from_be_bytes(self.take_array()?) as u64,
            27 => u64::from_be_bytes(self.take_array()?),
            _ => return err(format!("reserved additional info {info}")),
        })
    }

    fn value(&mut self) -> Result<Value, CborError> {
        if self.depth >= MAX_DECODE_DEPTH {
            return err("CBOR nesting exceeds maximum depth");
        }
        self.depth += 1;
        let result = self.value_inner();
        self.depth -= 1;
        result
    }

    fn value_inner(&mut self) -> Result<Value, CborError> {
        let b = self.byte()?;
        let major = b >> 5;
        let info = b & 0x1F;
        match major {
            0 => Ok(Value::U64(self.argument(info)?)),
            1 => {
                let n = self.argument(info)?;
                if n > i64::MAX as u64 {
                    return err("negative integer underflows i64");
                }
                Ok(Value::I64(-1 - n as i64))
            }
            2 => {
                let n = self.len(info)?;
                Ok(Value::Bytes(self.take(n)?.to_vec()))
            }
            3 => {
                let n = self.len(info)?;
                let raw = self.take(n)?.to_vec();
                String::from_utf8(raw)
                    .map(Value::Text)
                    .map_err(|_| CborError("invalid UTF-8 text".into()))
            }
            4 => {
                let n = self.len(info)?;
                let mut items = Vec::with_capacity(n.min(1024));
                for _ in 0..n {
                    items.push(self.value()?);
                }
                Ok(Value::Array(items))
            }
            5 => {
                let n = self.len(info)?;
                let mut entries = Vec::with_capacity(n.min(1024));
                for _ in 0..n {
                    let k = self.value()?;
                    let v = self.value()?;
                    entries.push((k, v));
                }
                Ok(Value::Map(entries))
            }
            6 => {
                // Tags have no meaning in this protocol; skip the tag and keep
                // the tagged value so a stray tag cannot smuggle structure.
                self.argument(info)?;
                self.value()
            }
            7 => match info {
                20 => Ok(Value::Bool(false)),
                21 => Ok(Value::Bool(true)),
                22 => Ok(Value::Null),
                25 => {
                    let bits = u16::from_be_bytes(self.take_array()?);
                    Ok(Value::Float(f16_to_f64(bits)))
                }
                26 => {
                    let bits = u32::from_be_bytes(self.take_array()?);
                    Ok(Value::Float(f32::from_bits(bits) as f64))
                }
                27 => {
                    let bits = u64::from_be_bytes(self.take_array()?);
                    Ok(Value::Float(f64::from_bits(bits)))
                }
                24 => {
                    let simple = self.byte()?;
                    if simple == 20 {
                        Ok(Value::Bool(false))
                    } else if simple == 21 {
                        Ok(Value::Bool(true))
                    } else if simple == 22 {
                        Ok(Value::Null)
                    } else {
                        err(format!("unsupported simple value {simple}"))
                    }
                }
                _ => err(format!("unsupported simple/float info {info}")),
            },
            _ => unreachable!(),
        }
    }

    fn len(&mut self, info: u8) -> Result<usize, CborError> {
        if info == 31 {
            return err("indefinite length is not canonical");
        }
        let n = self.argument(info)?;
        usize::try_from(n).map_err(|_| CborError("length overflows usize".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn round_trips_scalars_canonically() {
        let cases: &[(Value, &str)] = &[
            (Value::Null, "f6"),
            (Value::Bool(false), "f4"),
            (Value::Bool(true), "f5"),
            (Value::U64(0), "00"),
            (Value::U64(23), "17"),
            (Value::U64(24), "1818"),
            (Value::U64(65535), "19ffff"),
            (Value::I64(-1), "20"),
            (Value::I64(-24), "37"),
            (Value::I64(-256), "38ff"),
            (Value::Bytes(vec![]), "40"),
            (Value::Bytes(vec![1, 2, 3, 4]), "4401020304"),
            (Value::Text(String::new()), "60"),
            (Value::Text("hello".into()), "6568656c6c6f"),
            (Value::Array(vec![]), "80"),
            (
                Value::Array(vec![
                    Value::U64(1),
                    Value::Text("a".into()),
                    Value::Bool(true),
                    Value::Null,
                ]),
                "84016161f5f6",
            ),
            (Value::Map(vec![]), "a0"),
            (Value::Float(0.5), "f93800"),
            (Value::Float(-3.25), "f9c280"),
            (Value::Float(1.2), "fb3ff3333333333333"),
        ];
        for (value, want) in cases {
            let got = encode(value);
            assert_eq!(hex(&got), *want, "{value:?}");
            assert_eq!(decode(&got).unwrap(), *value, "{value:?}");
        }
    }

    #[test]
    fn maps_encode_in_canonical_key_order() {
        let value = map([
            ("p", Value::Null),
            ("m", Value::U64(1)),
            ("i", Value::U64(7)),
        ]);
        assert_eq!(
            hex(&encode(&value)),
            "a3616907616d016170f6",
            "shortest key first, then bytewise"
        );
        assert_eq!(decode(&encode(&value)).unwrap().u64_field("m"), Some(1));
    }

    #[test]
    fn the_registry_corpus_round_trips_byte_exactly() {
        let doc = std::str::from_utf8(include_bytes!("../../../schema/cbor-vectors.json"))
            .expect("UTF-8 vector file");
        // Deliberately no serde: the file is a curated list of `name`/`hex`
        // pairs and this keeps the test independent of any JSON dependency.
        let mut count = 0;
        for chunk in doc.split("\"hex\": \"").skip(1) {
            let hexstr = &chunk[..chunk.find('"').unwrap()];
            let bytes: Vec<u8> = (0..hexstr.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hexstr[i..i + 2], 16).unwrap())
                .collect();
            let decoded = decode(&bytes).unwrap_or_else(|e| panic!("{hexstr}: {e}"));
            let again = encode(&decoded);
            assert_eq!(hex(&again), hexstr, "canonical round-trip for {hexstr}");
            count += 1;
        }
        assert!(count >= 30, "corpus should hold every shape, got {count}");
    }

    #[test]
    fn decoding_rejects_trailing_and_indefinite_input() {
        assert!(decode(&[0x01, 0x02]).is_err());
        assert!(decode(&[0x9F]).is_err()); // indefinite array
        assert!(decode(&[0x1C]).is_err()); // reserved info
    }

    #[test]
    fn decoding_caps_nesting_depth_for_arrays_maps_and_tags() {
        // Deeply nested arrays: 64 * 0x81 + 0x00
        let mut arrays = vec![0x81u8; MAX_DECODE_DEPTH + 1];
        arrays.push(0x00);
        assert!(decode(&arrays).is_err(), "deeply nested arrays must fail");

        // Deeply nested maps: 64 * (0xA1, 0x00) + 0x00
        let mut maps = Vec::new();
        for _ in 0..=MAX_DECODE_DEPTH {
            maps.push(0xA1);
            maps.push(0x00);
        }
        maps.push(0x00);
        assert!(decode(&maps).is_err(), "deeply nested maps must fail");

        // Deeply nested tags: 64 * 0xC0 + 0x00
        let mut tags = vec![0xC0u8; MAX_DECODE_DEPTH + 1];
        tags.push(0x00);
        assert!(decode(&tags).is_err(), "deeply nested tags must fail");

        // Nesting within the cap still decodes cleanly.
        let mut ok = vec![0x81u8; MAX_DECODE_DEPTH - 1];
        ok.push(0x00);
        assert!(decode(&ok).is_ok(), "nesting within cap should decode");
    }
}
