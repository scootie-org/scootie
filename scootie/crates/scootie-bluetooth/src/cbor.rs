//! The CBOR subset the USOCK protocol speaks (`nrf/UART.md` "CBOR Message Format").
//!
//! Messages are one map of one map: `{messageType: {absoluteSubtype: value}}`
//! where `absoluteSubtype = messageType + relativeSubtype` and the value is an
//! integer, a string, or a small integer array. Wire encoding reuses
//! [`crate::ble_cbor`]'s primitive writers, and decoding delegates directly to
//! [`crate::ble_cbor::decode`] so depth limits, checked length arithmetic,
//! bounded preallocation, and negative-integer bounds are enforced in one place.

use crate::ble_cbor;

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
    ble_cbor::put_head(&mut out, 0xA0, 1); // map(1)
    ble_cbor::put_uint(&mut out, 0x00, msg_type as u64);
    ble_cbor::put_head(&mut out, 0xA0, entries.len() as u64);
    for (subtype, value) in entries {
        ble_cbor::put_uint(&mut out, 0x00, msg_type.wrapping_add(*subtype) as u64);
        put_value(&mut out, value);
    }
    out
}

fn put_value(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::U64(v) => ble_cbor::put_uint(out, 0x00, *v),
        Value::I64(v) => ble_cbor::put_i64(out, *v),
        Value::Bytes(b) => ble_cbor::put_bytes(out, b),
        Value::Text(t) => ble_cbor::put_text(out, t),
        Value::Array(items) => {
            ble_cbor::put_head(out, 0x80, items.len() as u64);
            for i in items {
                put_value(out, i);
            }
        }
        Value::Null => out.push(0xF6),
    }
}

/// Decode the outer map into its entries. Tolerant of the two shapes the
/// firmware emits: the usual `{type: {abs: value}}` and the accelerometer
/// quirk where outer and inner keys collapse to `0x0200`.
pub fn decode(bytes: &[u8]) -> Result<Vec<Entry>, CborError> {
    let root = ble_cbor::decode(bytes).map_err(|e| CborError(e.0))?;
    let ble_cbor::Value::Map(outer) = root else {
        return Err(CborError("expected map at root".into()));
    };
    // Exactly one top-level key is required; any other count is an "unexpected
    // top-level structure" warning that dispatches nothing, as does the empty
    // map (ACK). Decoding only serves that path, so mirror its outcome here.
    if outer.len() != 1 {
        return Ok(Vec::new());
    }
    let Some((outer_key, outer_val)) = outer.into_iter().next() else {
        return Ok(Vec::new());
    };
    let ble_cbor::Value::U64(key) = outer_key else {
        return Err(CborError(
            "top-level key must be an unsigned integer".into(),
        ));
    };
    let msg_type = u16::try_from(key)
        .map_err(|_| CborError(format!("top-level key {key} overflows uint16")))?;

    let ble_cbor::Value::Map(inner) = outer_val else {
        return Err(CborError("expected inner map".into()));
    };
    let mut out = Vec::with_capacity(inner.len());
    for (sub_key, sub_val) in inner {
        let ble_cbor::Value::U64(subtype) = sub_key else {
            // Inner keys must be unsigned; a non-integer key is skipped.
            continue;
        };
        let Ok(subtype) = u16::try_from(subtype) else {
            // Out-of-range sub-type: skipped with a warning.
            continue;
        };
        let value = convert_value(sub_val)?;
        out.push(Entry {
            msg_type,
            subtype,
            value,
        });
    }
    Ok(out)
}

fn convert_value(value: ble_cbor::Value) -> Result<Value, CborError> {
    match value {
        ble_cbor::Value::U64(n) => Ok(Value::U64(n)),
        ble_cbor::Value::I64(n) => Ok(Value::I64(n)),
        ble_cbor::Value::Bytes(b) => Ok(Value::Bytes(b)),
        ble_cbor::Value::Text(t) => Ok(Value::Text(t)),
        ble_cbor::Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(convert_value(item)?);
            }
            Ok(Value::Array(out))
        }
        ble_cbor::Value::Null => Ok(Value::Null),
        ble_cbor::Value::Bool(_) => Err(CborError("unsupported boolean value".into())),
        ble_cbor::Value::Float(_) => Err(CborError("unsupported float value".into())),
        ble_cbor::Value::Map(_) => Err(CborError("unsupported nested map value".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Wrap an adversarial value payload inside `{0x0020: {0x0021: <raw>}}`.
    fn wrap_inner(raw_value: &[u8]) -> Vec<u8> {
        let mut frame = vec![0xA1, 0x18, 0x20, 0xA1, 0x18, 0x21];
        frame.extend_from_slice(raw_value);
        frame
    }

    #[test]
    fn rejects_deep_array_nesting() {
        let mut nested = vec![0x81u8; 64];
        nested.push(0x00);
        assert!(
            decode(&nested).is_err(),
            "bare deeply nested array must fail"
        );
        assert!(
            decode(&wrap_inner(&nested)).is_err(),
            "deeply nested array inside USOCK envelope must fail"
        );
    }

    #[test]
    fn rejects_huge_array_length_without_oom() {
        let huge_array = [0x9A, 0xFF, 0xFF, 0xFF, 0xFF];
        assert!(decode(&wrap_inner(&huge_array)).is_err());

        let huge_array_64 = [0x9B, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];
        assert!(decode(&wrap_inner(&huge_array_64)).is_err());
    }

    #[test]
    fn rejects_huge_bytes_and_text_lengths() {
        let huge_bytes_32 = [0x5A, 0xFF, 0xFF, 0xFF, 0xFF];
        assert!(decode(&wrap_inner(&huge_bytes_32)).is_err());

        let huge_bytes_64 = [0x5B, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];
        assert!(decode(&wrap_inner(&huge_bytes_64)).is_err());

        let huge_text_32 = [0x7A, 0xFF, 0xFF, 0xFF, 0xFF];
        assert!(decode(&wrap_inner(&huge_text_32)).is_err());

        let huge_text_64 = [0x7B, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];
        assert!(decode(&wrap_inner(&huge_text_64)).is_err());
    }

    #[test]
    fn rejects_negative_int_below_i64_min_and_accepts_i64_min() {
        // -1 - 0x8000_0000_0000_0000 = -2^63 - 1 < i64::MIN
        let underflow_one = [0x3B, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        assert!(decode(&wrap_inner(&underflow_one)).is_err());

        // -1 - u64::MAX
        let underflow_max = [0x3B, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];
        assert!(decode(&wrap_inner(&underflow_max)).is_err());

        // Exactly i64::MIN (-1 - i64::MAX) round-trips cleanly.
        let encoded_min = encode(0x0020, 1, &Value::I64(i64::MIN));
        let entries = decode(&encoded_min).expect("i64::MIN must decode");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].value, Value::I64(i64::MIN));
    }

    #[test]
    fn rejects_truncated_and_indefinite_frames() {
        for bad in [
            &[][..],
            &[0xA1],
            &[0xA1, 0x19, 0xA0],
            &[0xA1, 0x18, 0x20],
            &[0xA1, 0x18, 0x20, 0xA1, 0x18, 0x21],
            &[0xA1, 0x18, 0x20, 0xA1, 0x18, 0x21, 0x45, 0x01, 0x02],
            &[0xA1, 0x18, 0x20, 0xA1, 0x18, 0x21, 0x65, b'a', b'b'],
            &[0xBF, 0xFF],
            &[0xA1, 0x18, 0x20, 0xBF, 0xFF],
            &[0xA1, 0x18, 0x20, 0xA1, 0x18, 0x21, 0x9F, 0xFF],
        ] {
            assert!(decode(bad).is_err(), "must reject {bad:02x?}");
        }
    }

    #[test]
    fn preserves_usock_ack_and_bytes_text_coercion() {
        // Bare empty map ACK `{}`.
        assert_eq!(decode(&[0xA0]).unwrap(), vec![]);
        // Empty inner map ACK `{0x00C0: {}}`.
        assert_eq!(decode(&[0xA1, 0x18, 0xC0, 0xA0]).unwrap(), vec![]);
        // Value::as_text coerces valid UTF-8 byte strings.
        assert_eq!(
            Value::Bytes(b"v2.14.0".to_vec()).as_text().as_deref(),
            Some("v2.14.0")
        );
        assert_eq!(Value::Bytes(vec![0xFF, 0xFE]).as_text(), None);
    }
}
