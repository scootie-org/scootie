//! Canonical little-endian encoding for routing records.

use crate::model::*;
use crate::FormatError;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawRecord {
    pub kind: RecordKind,
    pub key: u64,
    pub payload: Vec<u8>,
}

impl RawRecord {
    pub fn new(kind: RecordKind, key: u64, payload: Vec<u8>) -> Self {
        Self { kind, key, payload }
    }
}

struct Writer {
    out: Vec<u8>,
}

impl Writer {
    fn new() -> Self {
        Self { out: Vec::new() }
    }

    fn u8(&mut self, value: u8) {
        self.out.push(value);
    }

    fn u16(&mut self, value: u16) {
        self.out.extend_from_slice(&value.to_le_bytes());
    }

    fn u32(&mut self, value: u32) {
        self.out.extend_from_slice(&value.to_le_bytes());
    }

    fn i32(&mut self, value: i32) {
        self.out.extend_from_slice(&value.to_le_bytes());
    }

    fn u64(&mut self, value: u64) {
        self.out.extend_from_slice(&value.to_le_bytes());
    }

    fn bytes(&mut self, value: &[u8]) {
        self.out.extend_from_slice(value);
    }

    fn string(&mut self, value: &str) {
        self.u32(value.len() as u32);
        self.bytes(value.as_bytes());
    }

    fn u64_vec(&mut self, values: &[u64]) {
        self.u32(values.len() as u32);
        for value in values {
            self.u64(*value);
        }
    }

    fn byte_vec(&mut self, values: &[u8]) {
        self.u32(values.len() as u32);
        self.bytes(values);
    }
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], FormatError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| FormatError::new("record length overflow"))?;
        if end > self.data.len() {
            return Err(FormatError::new("truncated record payload"));
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, FormatError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, FormatError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Result<u32, FormatError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn i32(&mut self) -> Result<i32, FormatError> {
        let b = self.take(4)?;
        Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self) -> Result<u64, FormatError> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn string(&mut self) -> Result<String, FormatError> {
        let len = self.u32()? as usize;
        let bytes = self.take(len)?;
        String::from_utf8(bytes.to_vec()).map_err(|_| FormatError::new("invalid UTF-8 string"))
    }

    fn u64_vec(&mut self) -> Result<Vec<u64>, FormatError> {
        let len = self.u32()? as usize;
        if len > self.remaining() / 8 {
            return Err(FormatError::new("record vector length exceeds payload"));
        }
        let mut values = Vec::with_capacity(len);
        for _ in 0..len {
            values.push(self.u64()?);
        }
        Ok(values)
    }

    fn byte_vec(&mut self) -> Result<Vec<u8>, FormatError> {
        let len = self.u32()? as usize;
        Ok(self.take(len)?.to_vec())
    }

    fn finish(self) -> Result<(), FormatError> {
        if self.pos == self.data.len() {
            Ok(())
        } else {
            Err(FormatError::new("trailing bytes in record payload"))
        }
    }
}

impl NameRecord {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.string(&self.text);
        w.out
    }

    pub fn decode(data: &[u8]) -> Result<Self, FormatError> {
        let mut r = Reader::new(data);
        let text = r.string()?;
        r.finish()?;
        Ok(Self { text })
    }

    pub fn raw(&self, key: u64) -> RawRecord {
        RawRecord::new(RecordKind::Name, key, self.encode())
    }
}

impl GeometryRecord {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.u32(self.points.len() as u32);
        for point in &self.points {
            w.i32(point.lat_e7);
            w.i32(point.lon_e7);
        }
        w.out
    }

    pub fn decode(data: &[u8]) -> Result<Self, FormatError> {
        let mut r = Reader::new(data);
        let len = r.u32()? as usize;
        if len > r.remaining() / 8 {
            return Err(FormatError::new("geometry point count exceeds payload"));
        }
        let mut points = Vec::with_capacity(len);
        for _ in 0..len {
            points.push(Point::new(r.i32()?, r.i32()?));
        }
        r.finish()?;
        Ok(Self { points })
    }

    pub fn raw(&self, key: u64) -> RawRecord {
        RawRecord::new(RecordKind::Geometry, key, self.encode())
    }
}

impl EdgeRecord {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.u64(self.from);
        w.u64(self.to);
        w.u64(self.way_id);
        w.u64(self.name_key);
        w.u64(self.ref_key);
        w.u64(self.geom_key);
        w.u16(self.speed_kph);
        w.u8(self.speed_limit_kph);
        w.u32(self.length_m);
        w.u8(self.grade_index);
        w.u8(self.road_class);
        w.u8(self.use_type);
        w.u8(self.surface);
        w.u8(self.density);
        w.u32(self.flags);
        w.u16(self.access_forward);
        w.u16(self.access_reverse);
        w.u8(u8::from(self.geom_reversed));
        w.out
    }

    pub fn decode(key: u64, data: &[u8]) -> Result<Self, FormatError> {
        let mut r = Reader::new(data);
        let from = r.u64()?;
        let to = r.u64()?;
        let way_id = r.u64()?;
        let name_key = r.u64()?;
        let ref_key = r.u64()?;
        let geom_key = r.u64()?;
        let speed_kph = r.u16()?;
        let speed_limit_kph = r.u8()?;
        let length_m = r.u32()?;
        let grade_index = r.u8()?;
        let road_class = r.u8()?;
        let use_type = r.u8()?;
        let surface = r.u8()?;
        let density = r.u8()?;
        let flags = r.u32()?;
        let access_forward = r.u16()?;
        let access_reverse = r.u16()?;
        let geom_reversed = r.u8()? != 0;
        r.finish()?;
        Ok(Self {
            key,
            from,
            to,
            way_id,
            name_key,
            ref_key,
            geom_key,
            speed_kph,
            speed_limit_kph,
            length_m,
            grade_index,
            road_class,
            use_type,
            surface,
            density,
            flags,
            access_forward,
            access_reverse,
            geom_reversed,
        })
    }

    pub fn raw(&self) -> RawRecord {
        RawRecord::new(RecordKind::Edge, self.key, self.encode())
    }
}

impl NodeRecord {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.i32(self.lat_e7);
        w.i32(self.lon_e7);
        w.u8(self.density);
        w.u32(self.flags);
        w.u64_vec(&self.incoming);
        w.u64_vec(&self.outgoing);
        w.byte_vec(&self.turn_matrix);
        w.out
    }

    pub fn decode(key: u64, data: &[u8]) -> Result<Self, FormatError> {
        let mut r = Reader::new(data);
        let lat_e7 = r.i32()?;
        let lon_e7 = r.i32()?;
        let density = r.u8()?;
        let flags = r.u32()?;
        let incoming = r.u64_vec()?;
        let outgoing = r.u64_vec()?;
        let turn_matrix = r.byte_vec()?;
        r.finish()?;
        let expected = incoming
            .len()
            .checked_mul(outgoing.len())
            .and_then(|n| n.checked_mul(2))
            .ok_or_else(|| FormatError::new("node turn matrix length overflow"))?;
        if expected != turn_matrix.len() {
            return Err(FormatError::new(format!(
                "node {key} turn matrix has {} bytes, expected {expected}",
                turn_matrix.len()
            )));
        }
        Ok(Self {
            key,
            lat_e7,
            lon_e7,
            density,
            flags,
            incoming,
            outgoing,
            turn_matrix,
        })
    }

    pub fn raw(&self) -> RawRecord {
        RawRecord::new(RecordKind::Node, self.key, self.encode())
    }
}

impl ViaRestrictionRecord {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.u8(self.kind);
        w.u64_vec(&self.from_edges);
        w.u64_vec(&self.via_edges);
        w.u64_vec(&self.to_edges);
        w.out
    }

    pub fn decode(key: u64, data: &[u8]) -> Result<Self, FormatError> {
        let mut r = Reader::new(data);
        let kind = r.u8()?;
        let from_edges = r.u64_vec()?;
        let via_edges = r.u64_vec()?;
        let to_edges = r.u64_vec()?;
        r.finish()?;
        Ok(Self {
            key,
            kind,
            from_edges,
            via_edges,
            to_edges,
        })
    }

    pub fn raw(&self) -> RawRecord {
        RawRecord::new(RecordKind::ViaRestriction, self.key, self.encode())
    }
}

impl SpatialRecord {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.u64_vec(&self.edges);
        w.out
    }

    pub fn decode(key: u64, data: &[u8]) -> Result<Self, FormatError> {
        let mut r = Reader::new(data);
        let edges = r.u64_vec()?;
        r.finish()?;
        Ok(Self { key, edges })
    }

    pub fn raw(&self) -> RawRecord {
        RawRecord::new(RecordKind::Spatial, self.key, self.encode())
    }
}
