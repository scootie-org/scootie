//! Compact codec-2 delta op stream.
//!
//! Record-level delta operations keep the canonical `Delta` semantics while
//! storing keys as per-kind deltas, omitting content-derived PUT keys with
//! explicit fallbacks, and converting repeated in-delta references to local
//! indices with raw-key fallbacks.

use std::collections::HashMap;

use crate::codec::RawRecord;
use crate::model::*;
use crate::pack::DeltaOp;
use crate::pack2::{derive_content_key, derive_edge_key, unzigzag, varint, zigzag, Cursor};
use crate::FormatError;

const MAX_DELTA_OPS: usize = 100_000_000;
const MAX_POINTS_GUARD: usize = 100_000_000;

struct EncRefs {
    node_map: HashMap<u64, u32>,
    geom_map: HashMap<u64, u32>,
    edge_map: HashMap<u64, u32>,
    geom_total: u64,
}

fn build_refs(ops: &[DeltaOp]) -> Result<EncRefs, FormatError> {
    let mut node_map = HashMap::new();
    let mut geom_map = HashMap::new();
    let mut edge_map = HashMap::new();
    let mut node_total = 0u64;
    let mut geom_total = 0u64;
    let mut edge_total = 0u64;
    for op in ops {
        if let DeltaOp::Put(rec) = op {
            match rec.kind {
                RecordKind::Node => {
                    node_map.entry(rec.key).or_insert(node_total as u32);
                    node_total += 1;
                }
                RecordKind::Geometry => {
                    geom_map.entry(rec.key).or_insert(geom_total as u32);
                    geom_total += 1;
                }
                RecordKind::Edge => {
                    edge_map.entry(rec.key).or_insert(edge_total as u32);
                    edge_total += 1;
                }
                _ => {}
            }
        }
    }
    if node_total > u32::MAX as u64 || geom_total > u32::MAX as u64 || edge_total > u32::MAX as u64
    {
        return Err(FormatError::new(
            "too many records for compact delta references",
        ));
    }
    Ok(EncRefs {
        node_map,
        geom_map,
        edge_map,
        geom_total,
    })
}

fn write_required_ref(out: &mut Vec<u8>, key: u64, map: &HashMap<u64, u32>) {
    match map.get(&key) {
        Some(&idx) => varint(out, idx as u64 + 1),
        None => {
            varint(out, 0);
            varint(out, key);
        }
    }
}

fn write_geom_ref(out: &mut Vec<u8>, key: u64, map: &HashMap<u64, u32>, geom_total: u64) {
    if key == 0 {
        varint(out, 0);
    } else if let Some(&idx) = map.get(&key) {
        varint(out, idx as u64 + 1);
    } else {
        varint(out, geom_total + 1);
        varint(out, key);
    }
}

fn write_edge_list(out: &mut Vec<u8>, keys: &[u64], edge_map: &HashMap<u64, u32>) {
    varint(out, keys.len() as u64);
    for &key in keys {
        write_required_ref(out, key, edge_map);
    }
}

fn read_required_ref(cursor: &mut Cursor<'_>, keys: &[u64]) -> Result<u64, FormatError> {
    let code = cursor.var_u64()?;
    if code == 0 {
        return cursor.var_u64();
    }
    let idx = usize::try_from(code - 1)
        .map_err(|_| FormatError::new("compact delta reference out of range"))?;
    keys.get(idx)
        .copied()
        .ok_or_else(|| FormatError::new("compact delta reference out of range"))
}

fn read_geom_ref(cursor: &mut Cursor<'_>, geom_keys: &[u64]) -> Result<u64, FormatError> {
    let code = cursor.var_u64()?;
    if code == 0 {
        return Ok(0);
    }
    let total = geom_keys.len() as u64;
    if code == total + 1 {
        return cursor.var_u64();
    }
    if code <= total {
        return Ok(geom_keys[(code - 1) as usize]);
    }
    Err(FormatError::new(
        "compact delta geometry reference out of range",
    ))
}

fn read_edge_list(cursor: &mut Cursor<'_>, edge_keys: &[u64]) -> Result<Vec<u64>, FormatError> {
    let len_u64 = cursor.var_u64()?;
    let len = usize::try_from(len_u64)
        .map_err(|_| FormatError::new("compact delta edge list too long"))?;
    if len > cursor.remaining() {
        return Err(FormatError::new("compact delta edge list exceeds payload"));
    }
    let mut out = Vec::with_capacity(len.min(1024));
    for _ in 0..len {
        out.push(read_required_ref(cursor, edge_keys)?);
    }
    Ok(out)
}

fn read_u8(cursor: &mut Cursor<'_>, what: &str) -> Result<u8, FormatError> {
    u8::try_from(cursor.var_u64()?)
        .map_err(|_| FormatError::new(format!("compact delta {what} out of range")))
}

fn read_u16(cursor: &mut Cursor<'_>, what: &str) -> Result<u16, FormatError> {
    u16::try_from(cursor.var_u64()?)
        .map_err(|_| FormatError::new(format!("compact delta {what} out of range")))
}

fn read_u32(cursor: &mut Cursor<'_>, what: &str) -> Result<u32, FormatError> {
    u32::try_from(cursor.var_u64()?)
        .map_err(|_| FormatError::new(format!("compact delta {what} out of range")))
}

fn write_stored_key(
    out: &mut Vec<u8>,
    kind: usize,
    key: u64,
    seen: &mut [bool; 7],
    prev: &mut [u64; 7],
) {
    if !seen[kind] {
        varint(out, key);
        seen[kind] = true;
    } else {
        let delta = key.wrapping_sub(prev[kind]) as i64;
        varint(out, zigzag(delta));
    }
    prev[kind] = key;
}

fn read_stored_key(
    cursor: &mut Cursor<'_>,
    kind: usize,
    seen: &mut [bool; 7],
    prev: &mut [u64; 7],
) -> Result<u64, FormatError> {
    let key = if !seen[kind] {
        seen[kind] = true;
        cursor.var_u64()?
    } else {
        let delta = unzigzag(cursor.var_u64()?) as u64;
        prev[kind].wrapping_add(delta)
    };
    prev[kind] = key;
    Ok(key)
}

fn encode_edge_payload(edge: &EdgeRecord, refs: &EncRefs, out: &mut Vec<u8>) {
    write_required_ref(out, edge.from, &refs.node_map);
    write_required_ref(out, edge.to, &refs.node_map);
    varint(out, edge.way_id);
    varint(out, edge.name_key);
    varint(out, edge.ref_key);
    write_geom_ref(out, edge.geom_key, &refs.geom_map, refs.geom_total);
    varint(out, edge.speed_kph as u64);
    varint(out, edge.speed_limit_kph as u64);
    varint(out, edge.length_m as u64);
    varint(out, edge.grade_index as u64);
    varint(out, edge.road_class as u64);
    varint(out, edge.use_type as u64);
    varint(out, edge.surface as u64);
    varint(out, edge.density as u64);
    varint(
        out,
        ((edge.flags as u64) << 1) | u64::from(edge.geom_reversed),
    );
    varint(out, edge.access_forward as u64);
    varint(out, edge.access_reverse as u64);
    if edge.llindex != 0 {
        out.push(0xff);
        varint(out, edge.llindex as u64);
    }
    if edge.lane_count != 0 || edge.name_consistency != 0 || !edge.names.is_empty() {
        varint(out, edge.lane_count as u64);
        varint(out, edge.name_consistency as u64);
        varint(out, edge.names.len() as u64);
        for name in &edge.names {
            varint(out, name.key);
            varint(out, u64::from(name.is_route_number));
        }
    }
}

fn decode_edge_payload(
    payload: &[u8],
    node_keys: &[u64],
    geom_keys: &[u64],
) -> Result<EdgeRecord, FormatError> {
    let mut cursor = Cursor::new(payload);
    let from = read_required_ref(&mut cursor, node_keys)?;
    let to = read_required_ref(&mut cursor, node_keys)?;
    let way_id = cursor.var_u64()?;
    let name_key = cursor.var_u64()?;
    let ref_key = cursor.var_u64()?;
    let geom_key = read_geom_ref(&mut cursor, geom_keys)?;
    let speed_kph = read_u16(&mut cursor, "edge speed")?;
    let speed_limit_kph = read_u8(&mut cursor, "edge speed limit")?;
    let length_m = read_u32(&mut cursor, "edge length")?;
    let grade_index = read_u8(&mut cursor, "edge grade")?;
    let road_class = read_u8(&mut cursor, "edge road class")?;
    let use_type = read_u8(&mut cursor, "edge use type")?;
    let surface = read_u8(&mut cursor, "edge surface")?;
    let density = read_u8(&mut cursor, "edge density")?;
    let flags_rev = cursor.var_u64()?;
    let geom_reversed = flags_rev & 1 != 0;
    let flags = u32::try_from(flags_rev >> 1)
        .map_err(|_| FormatError::new("compact delta edge flags out of range"))?;
    let access_forward = read_u16(&mut cursor, "edge access forward")?;
    let access_reverse = read_u16(&mut cursor, "edge access reverse")?;
    let llindex = if cursor.peek_u8() == Some(0xff) {
        cursor.take(1)?;
        read_u32(&mut cursor, "edge llindex")?
    } else {
        0
    };
    let (lane_count, name_consistency, names) = if cursor.remaining() == 0 {
        (0, 0, Vec::new())
    } else {
        let lane_count = read_u8(&mut cursor, "edge lane count")?;
        let name_consistency = read_u8(&mut cursor, "edge name consistency")?;
        let len_u64 = cursor.var_u64()?;
        let len = usize::try_from(len_u64)
            .map_err(|_| FormatError::new("compact delta edge name list too long"))?;
        if len > cursor.remaining() {
            return Err(FormatError::new(
                "compact delta edge name list exceeds payload",
            ));
        }
        let mut names = Vec::with_capacity(len);
        for _ in 0..len {
            let key = cursor.var_u64()?;
            let route = read_u8(&mut cursor, "edge name route flag")? != 0;
            names.push(EdgeNameRef {
                key,
                is_route_number: route,
            });
        }
        (lane_count, name_consistency, names)
    };
    cursor.finish()?;
    Ok(EdgeRecord {
        key: 0,
        from,
        to,
        way_id,
        llindex,
        name_key,
        ref_key,
        names,
        lane_count,
        name_consistency,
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

fn encode_node_payload(
    node: &NodeRecord,
    edge_map: &HashMap<u64, u32>,
    prev_lat: &mut i64,
    prev_lon: &mut i64,
    out: &mut Vec<u8>,
) {
    let lat = node.lat_e7 as i64;
    let lon = node.lon_e7 as i64;
    varint(out, zigzag(lat - *prev_lat));
    varint(out, zigzag(lon - *prev_lon));
    *prev_lat = lat;
    *prev_lon = lon;
    varint(out, node.density as u64);
    varint(out, node.flags as u64);
    write_edge_list(out, &node.incoming, edge_map);
    write_edge_list(out, &node.outgoing, edge_map);
    out.extend_from_slice(&node.turn_matrix);
}

fn decode_node_payload(
    key: u64,
    payload: &[u8],
    edge_keys: &[u64],
    prev_lat: &mut i64,
    prev_lon: &mut i64,
) -> Result<NodeRecord, FormatError> {
    let mut cursor = Cursor::new(payload);
    let lat = prev_lat
        .checked_add(unzigzag(cursor.var_u64()?))
        .ok_or_else(|| FormatError::new("compact delta node latitude overflow"))?;
    let lon = prev_lon
        .checked_add(unzigzag(cursor.var_u64()?))
        .ok_or_else(|| FormatError::new("compact delta node longitude overflow"))?;
    if lat < i32::MIN as i64
        || lat > i32::MAX as i64
        || lon < i32::MIN as i64
        || lon > i32::MAX as i64
    {
        return Err(FormatError::new(
            "compact delta node coordinate out of range",
        ));
    }
    *prev_lat = lat;
    *prev_lon = lon;
    let density = read_u8(&mut cursor, "node density")?;
    let flags = read_u32(&mut cursor, "node flags")?;
    let incoming = read_edge_list(&mut cursor, edge_keys)?;
    let outgoing = read_edge_list(&mut cursor, edge_keys)?;
    let turn_len = incoming
        .len()
        .checked_mul(outgoing.len())
        .and_then(|n| n.checked_mul(2))
        .ok_or_else(|| FormatError::new("compact delta node turn matrix overflow"))?;
    let turn_matrix = cursor.take(turn_len)?.to_vec();
    cursor.finish()?;
    Ok(NodeRecord {
        key,
        lat_e7: lat as i32,
        lon_e7: lon as i32,
        density,
        flags,
        incoming,
        outgoing,
        turn_matrix,
    })
}

fn encode_geom_payload(geom: &GeometryRecord, out: &mut Vec<u8>) {
    varint(out, geom.points.len() as u64);
    if let Some(first) = geom.points.first() {
        varint(out, zigzag(first.lat_e7 as i64));
        varint(out, zigzag(first.lon_e7 as i64));
        let mut prev_lat = first.lat_e7 as i64;
        let mut prev_lon = first.lon_e7 as i64;
        for point in &geom.points[1..] {
            varint(out, zigzag(point.lat_e7 as i64 - prev_lat));
            varint(out, zigzag(point.lon_e7 as i64 - prev_lon));
            prev_lat = point.lat_e7 as i64;
            prev_lon = point.lon_e7 as i64;
        }
    }
}

fn decode_geom_payload(payload: &[u8]) -> Result<GeometryRecord, FormatError> {
    let mut cursor = Cursor::new(payload);
    let pc_u64 = cursor.var_u64()?;
    if pc_u64 > MAX_POINTS_GUARD as u64 {
        return Err(FormatError::new(
            "compact delta geometry point count is unreasonable",
        ));
    }
    let pc = pc_u64 as usize;
    let min_bytes = (pc_u64)
        .checked_mul(2)
        .ok_or_else(|| FormatError::new("compact delta geometry point count overflow"))?;
    if min_bytes > cursor.remaining() as u64 {
        return Err(FormatError::new(
            "compact delta geometry point count exceeds payload",
        ));
    }
    let mut points = Vec::with_capacity(pc);
    if pc > 0 {
        let first_lat = unzigzag(cursor.var_u64()?);
        let first_lon = unzigzag(cursor.var_u64()?);
        if first_lat < i32::MIN as i64
            || first_lat > i32::MAX as i64
            || first_lon < i32::MIN as i64
            || first_lon > i32::MAX as i64
        {
            return Err(FormatError::new(
                "compact delta geometry coordinate out of range",
            ));
        }
        let mut prev_lat = first_lat;
        let mut prev_lon = first_lon;
        points.push(Point::new(first_lat as i32, first_lon as i32));
        for _ in 1..pc {
            let lat = prev_lat
                .checked_add(unzigzag(cursor.var_u64()?))
                .ok_or_else(|| FormatError::new("compact delta geometry latitude overflow"))?;
            let lon = prev_lon
                .checked_add(unzigzag(cursor.var_u64()?))
                .ok_or_else(|| FormatError::new("compact delta geometry longitude overflow"))?;
            if lat < i32::MIN as i64
                || lat > i32::MAX as i64
                || lon < i32::MIN as i64
                || lon > i32::MAX as i64
            {
                return Err(FormatError::new(
                    "compact delta geometry coordinate out of range",
                ));
            }
            prev_lat = lat;
            prev_lon = lon;
            points.push(Point::new(lat as i32, lon as i32));
        }
    }
    cursor.finish()?;
    Ok(GeometryRecord { points })
}

fn encode_via_payload(via: &ViaRestrictionRecord, edge_map: &HashMap<u64, u32>, out: &mut Vec<u8>) {
    out.push(via.kind);
    write_edge_list(out, &via.from_edges, edge_map);
    write_edge_list(out, &via.via_edges, edge_map);
    write_edge_list(out, &via.to_edges, edge_map);
}

fn decode_via_payload(
    key: u64,
    payload: &[u8],
    edge_keys: &[u64],
) -> Result<ViaRestrictionRecord, FormatError> {
    let mut cursor = Cursor::new(payload);
    let kind = cursor.u8()?;
    let from_edges = read_edge_list(&mut cursor, edge_keys)?;
    let via_edges = read_edge_list(&mut cursor, edge_keys)?;
    let to_edges = read_edge_list(&mut cursor, edge_keys)?;
    cursor.finish()?;
    Ok(ViaRestrictionRecord {
        key,
        kind,
        from_edges,
        via_edges,
        to_edges,
    })
}

fn encode_spatial_payload(
    spatial: &SpatialRecord,
    edge_map: &HashMap<u64, u32>,
    out: &mut Vec<u8>,
) {
    write_edge_list(out, &spatial.edges, edge_map);
}

fn decode_spatial_payload(
    key: u64,
    payload: &[u8],
    edge_keys: &[u64],
) -> Result<SpatialRecord, FormatError> {
    let mut cursor = Cursor::new(payload);
    let edges = read_edge_list(&mut cursor, edge_keys)?;
    cursor.finish()?;
    Ok(SpatialRecord { key, edges })
}

pub(crate) fn encode_ops(ops: &[DeltaOp]) -> Result<Vec<u8>, FormatError> {
    if ops.len() > MAX_DELTA_OPS {
        return Err(FormatError::new("delta has too many operations"));
    }
    let refs = build_refs(ops)?;
    let mut out = Vec::new();
    varint(&mut out, ops.len() as u64);
    let mut seen_keys = [false; 7];
    let mut prev_keys = [0u64; 7];
    let mut prev_node_lat = 0i64;
    let mut prev_node_lon = 0i64;

    for op in ops {
        match op {
            DeltaOp::Delete { kind, key } => {
                let kind_u8 = *kind as u8;
                out.push(2u8 | ((kind_u8 & 7) << 2));
                write_stored_key(
                    &mut out,
                    kind_u8 as usize,
                    *key,
                    &mut seen_keys,
                    &mut prev_keys,
                );
            }
            DeltaOp::Put(rec) => {
                let kind_u8 = rec.kind as u8;
                let mut payload = Vec::new();
                let key_mode: u8;
                match rec.kind {
                    RecordKind::Name => {
                        let name = NameRecord::decode(&rec.payload).map_err(|e| {
                            FormatError::new(format!("delta name record {}: {e}", rec.key))
                        })?;
                        let bytes = name.text.as_bytes();
                        let name_hash = derive_content_key(b"name", bytes);
                        let ref_hash = derive_content_key(b"ref", bytes);
                        key_mode = if rec.key == name_hash {
                            1
                        } else if rec.key == ref_hash {
                            2
                        } else {
                            0
                        };
                        payload.extend_from_slice(bytes);
                    }
                    RecordKind::Node => {
                        let node = NodeRecord::decode(rec.key, &rec.payload).map_err(|e| {
                            FormatError::new(format!("delta node record {}: {e}", rec.key))
                        })?;
                        key_mode = 0;
                        encode_node_payload(
                            &node,
                            &refs.edge_map,
                            &mut prev_node_lat,
                            &mut prev_node_lon,
                            &mut payload,
                        );
                    }
                    RecordKind::Edge => {
                        let edge = EdgeRecord::decode(rec.key, &rec.payload).map_err(|e| {
                            FormatError::new(format!("delta edge record {}: {e}", rec.key))
                        })?;
                        let derived =
                            derive_edge_key(edge.way_id, edge.from, edge.to, edge.geom_reversed);
                        key_mode = if derived == rec.key { 1 } else { 0 };
                        encode_edge_payload(&edge, &refs, &mut payload);
                    }
                    RecordKind::Geometry => {
                        let geom = GeometryRecord::decode(&rec.payload).map_err(|e| {
                            FormatError::new(format!("delta geometry record {}: {e}", rec.key))
                        })?;
                        let canonical = geom.encode();
                        let derived = derive_content_key(b"geom", &canonical);
                        key_mode = if derived == rec.key { 1 } else { 0 };
                        encode_geom_payload(&geom, &mut payload);
                    }
                    RecordKind::ViaRestriction => {
                        let via =
                            ViaRestrictionRecord::decode(rec.key, &rec.payload).map_err(|e| {
                                FormatError::new(format!("delta via record {}: {e}", rec.key))
                            })?;
                        key_mode = 0;
                        encode_via_payload(&via, &refs.edge_map, &mut payload);
                    }
                    RecordKind::Spatial => {
                        let spatial =
                            SpatialRecord::decode(rec.key, &rec.payload).map_err(|e| {
                                FormatError::new(format!("delta spatial record {}: {e}", rec.key))
                            })?;
                        key_mode = 0;
                        encode_spatial_payload(&spatial, &refs.edge_map, &mut payload);
                    }
                }
                out.push(1u8 | ((kind_u8 & 7) << 2) | ((key_mode & 3) << 5));
                if key_mode == 0 {
                    write_stored_key(
                        &mut out,
                        kind_u8 as usize,
                        rec.key,
                        &mut seen_keys,
                        &mut prev_keys,
                    );
                }
                varint(&mut out, payload.len() as u64);
                out.extend_from_slice(&payload);
            }
        }
    }
    Ok(out)
}

struct ParsedOp<'a> {
    op_type: u8,
    kind: u8,
    key_mode: u8,
    key: Option<u64>,
    payload: &'a [u8],
}

pub(crate) fn decode_ops(stream: &[u8]) -> Result<Vec<DeltaOp>, FormatError> {
    let mut cursor = Cursor::new(stream);
    let count_u64 = cursor.var_u64()?;
    if count_u64 > MAX_DELTA_OPS as u64 {
        return Err(FormatError::new("delta op count is unreasonable"));
    }
    let count = count_u64 as usize;
    if count > cursor.remaining() {
        return Err(FormatError::new("delta op count exceeds stream size"));
    }
    let mut ops = Vec::with_capacity(count.min(1_000_000));
    let mut seen_keys = [false; 7];
    let mut prev_keys = [0u64; 7];
    for _ in 0..count {
        let meta = cursor.u8()?;
        if meta & 0x80 != 0 {
            return Err(FormatError::new("reserved delta meta bits are set"));
        }
        let op_type = meta & 0x03;
        let kind = (meta >> 2) & 0x07;
        let key_mode = (meta >> 5) & 0x03;
        if (op_type != 1 && op_type != 2) || !(1..=6).contains(&kind) {
            return Err(FormatError::new("invalid compact delta op meta"));
        }
        match key_mode {
            0 => {}
            1 if op_type == 1 && matches!(kind, 1 | 3 | 4) => {}
            2 if op_type == 1 && kind == 1 => {}
            _ => return Err(FormatError::new("invalid compact delta key mode")),
        }
        let key = if key_mode == 0 {
            Some(read_stored_key(
                &mut cursor,
                kind as usize,
                &mut seen_keys,
                &mut prev_keys,
            )?)
        } else {
            None
        };
        let payload = if op_type == 1 {
            let len_u64 = cursor.var_u64()?;
            let len = usize::try_from(len_u64)
                .map_err(|_| FormatError::new("compact delta payload length too large"))?;
            cursor.take(len)?
        } else {
            &[][..]
        };
        ops.push(ParsedOp {
            op_type,
            kind,
            key_mode,
            key,
            payload,
        });
    }
    cursor.finish()?;

    let mut results: Vec<Option<RawRecord>> = (0..ops.len()).map(|_| None).collect();

    let mut node_puts = Vec::new();
    for op in &ops {
        if op.op_type == 1 && op.kind == 2 {
            let key = op
                .key
                .ok_or_else(|| FormatError::new("compact delta node put missing key"))?;
            node_puts.push(key);
        }
    }

    // Names.
    for (i, op) in ops.iter().enumerate() {
        if op.op_type != 1 || op.kind != 1 {
            continue;
        }
        let text = std::str::from_utf8(op.payload)
            .map_err(|_| FormatError::new("compact delta name is not UTF-8"))?
            .to_string();
        let key = match op.key_mode {
            1 => derive_content_key(b"name", op.payload),
            2 => derive_content_key(b"ref", op.payload),
            _ => op
                .key
                .ok_or_else(|| FormatError::new("compact delta name put missing key"))?,
        };
        let record = NameRecord { text };
        results[i] = Some(RawRecord::new(RecordKind::Name, key, record.encode()));
    }

    // Geometry (needed before edges for local geometry references).
    let mut geom_puts = Vec::new();
    for (i, op) in ops.iter().enumerate() {
        if op.op_type != 1 || op.kind != 4 {
            continue;
        }
        let geom = decode_geom_payload(op.payload)?;
        let payload = geom.encode();
        let key = if op.key_mode == 1 {
            derive_content_key(b"geom", &payload)
        } else {
            op.key
                .ok_or_else(|| FormatError::new("compact delta geometry put missing key"))?
        };
        geom_puts.push(key);
        results[i] = Some(RawRecord::new(RecordKind::Geometry, key, payload));
    }

    // Edges (need node put keys and geometry put keys).
    let mut edge_puts = Vec::new();
    for (i, op) in ops.iter().enumerate() {
        if op.op_type != 1 || op.kind != 3 {
            continue;
        }
        let mut edge = decode_edge_payload(op.payload, &node_puts, &geom_puts)?;
        let key = if op.key_mode == 1 {
            derive_edge_key(edge.way_id, edge.from, edge.to, edge.geom_reversed)
        } else {
            op.key
                .ok_or_else(|| FormatError::new("compact delta edge put missing key"))?
        };
        edge.key = key;
        let payload = edge.encode();
        edge_puts.push(key);
        results[i] = Some(RawRecord::new(RecordKind::Edge, key, payload));
    }

    // Nodes (need edge put keys for adjacency lists).
    let mut prev_node_lat = 0i64;
    let mut prev_node_lon = 0i64;
    for (i, op) in ops.iter().enumerate() {
        if op.op_type != 1 || op.kind != 2 {
            continue;
        }
        let key = op
            .key
            .ok_or_else(|| FormatError::new("compact delta node put missing key"))?;
        let node = decode_node_payload(
            key,
            op.payload,
            &edge_puts,
            &mut prev_node_lat,
            &mut prev_node_lon,
        )?;
        results[i] = Some(RawRecord::new(RecordKind::Node, key, node.encode()));
    }

    // Via restrictions and spatial cells.
    for (i, op) in ops.iter().enumerate() {
        if op.op_type != 1 {
            continue;
        }
        match op.kind {
            5 => {
                let key = op
                    .key
                    .ok_or_else(|| FormatError::new("compact delta via put missing key"))?;
                let via = decode_via_payload(key, op.payload, &edge_puts)?;
                results[i] = Some(RawRecord::new(
                    RecordKind::ViaRestriction,
                    key,
                    via.encode(),
                ));
            }
            6 => {
                let key = op
                    .key
                    .ok_or_else(|| FormatError::new("compact delta spatial put missing key"))?;
                let spatial = decode_spatial_payload(key, op.payload, &edge_puts)?;
                results[i] = Some(RawRecord::new(RecordKind::Spatial, key, spatial.encode()));
            }
            _ => {}
        }
    }

    let mut out = Vec::with_capacity(ops.len());
    for (i, op) in ops.iter().enumerate() {
        let kind = RecordKind::from_u8(op.kind)
            .ok_or_else(|| FormatError::new("unknown record kind in compact delta"))?;
        if op.op_type == 1 {
            let record = results[i]
                .take()
                .ok_or_else(|| FormatError::new("compact delta put was not decoded"))?;
            out.push(DeltaOp::Put(record));
        } else {
            let key = op
                .key
                .ok_or_else(|| FormatError::new("compact delta delete missing key"))?;
            out.push(DeltaOp::Delete { kind, key });
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_compact_streams_are_rejected_without_large_allocations() {
        // Huge op count.
        let mut s = Vec::new();
        varint(&mut s, u64::MAX);
        assert!(decode_ops(&s).is_err());

        // Count larger than remaining bytes.
        let mut s = Vec::new();
        varint(&mut s, 10);
        s.push(0x01);
        assert!(decode_ops(&s).is_err());

        // Invalid meta op type / reserved bit / kind.
        for meta in [0u8, 0x80 | 1, 1 | (7 << 2)] {
            let mut s = Vec::new();
            varint(&mut s, 1);
            s.push(meta);
            assert!(decode_ops(&s).is_err());
        }

        // Derived key mode on a delete or unsupported kind.
        let mut s = Vec::new();
        varint(&mut s, 1);
        s.push(2 | ((3u8) << 2) | (1u8 << 5));
        assert!(decode_ops(&s).is_err());

        // Truncated stored key.
        let mut s = Vec::new();
        varint(&mut s, 1);
        s.push(1 | ((1u8) << 2));
        assert!(decode_ops(&s).is_err());

        // Geometry payload claims far more points than remaining bytes.
        let mut s = Vec::new();
        varint(&mut s, 1);
        s.push(1 | ((4u8) << 2));
        varint(&mut s, 0); // stored key
        let mut payload = Vec::new();
        varint(&mut payload, 1_000_000_000);
        varint(&mut s, payload.len() as u64);
        s.extend_from_slice(&payload);
        assert!(decode_ops(&s).is_err());

        // Node list claims more entries than payload bytes.
        let mut s = Vec::new();
        varint(&mut s, 1);
        s.push(1 | ((2u8) << 2));
        varint(&mut s, 7); // stored key
        let mut payload = Vec::new();
        varint(&mut payload, 0); // lat delta
        varint(&mut payload, 0); // lon delta
        varint(&mut payload, 0); // density
        varint(&mut payload, 0); // flags
        varint(&mut payload, 1_000_000_000); // incoming length
        varint(&mut s, payload.len() as u64);
        s.extend_from_slice(&payload);
        assert!(decode_ops(&s).is_err());

        // Trailing bytes after the last op.
        let mut s = Vec::new();
        varint(&mut s, 0);
        s.push(0);
        assert!(decode_ops(&s).is_err());
    }
}
