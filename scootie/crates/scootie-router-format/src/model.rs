//! Stable-keyed routing records shared by `scootie-mapgen` and the on-device router.

/// Non-zero sentinel for "no key" (for example an edge without a street name).
pub const NONE_KEY: u64 = 0;

/// WGS-84 coordinate in 1e-7 degrees.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Point {
    pub lat_e7: i32,
    pub lon_e7: i32,
}

impl Point {
    pub const fn new(lat_e7: i32, lon_e7: i32) -> Self {
        Self { lat_e7, lon_e7 }
    }

    pub fn from_deg(lat: f64, lon: f64) -> Self {
        Self {
            lat_e7: (lat * 1e7).round() as i32,
            lon_e7: (lon * 1e7).round() as i32,
        }
    }

    pub fn lat(self) -> f64 {
        self.lat_e7 as f64 * 1e-7
    }

    pub fn lon(self) -> f64 {
        self.lon_e7 as f64 * 1e-7
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum RecordKind {
    Name = 1,
    Node = 2,
    Edge = 3,
    Geometry = 4,
    ViaRestriction = 5,
    Spatial = 6,
}

impl RecordKind {
    pub const ALL: [RecordKind; 6] = [
        RecordKind::Name,
        RecordKind::Node,
        RecordKind::Edge,
        RecordKind::Geometry,
        RecordKind::ViaRestriction,
        RecordKind::Spatial,
    ];

    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Name),
            2 => Some(Self::Node),
            3 => Some(Self::Edge),
            4 => Some(Self::Geometry),
            5 => Some(Self::ViaRestriction),
            6 => Some(Self::Spatial),
            _ => None,
        }
    }

    pub fn index(self) -> usize {
        self as usize - 1
    }
}

/// Valhalla `baldr::RoadClass` values, kept identical so costing tables port directly.
pub mod road_class {
    pub const MOTORWAY: u8 = 0;
    pub const TRUNK: u8 = 1;
    pub const PRIMARY: u8 = 2;
    pub const SECONDARY: u8 = 3;
    pub const TERTIARY: u8 = 4;
    pub const UNCLASSIFIED: u8 = 5;
    pub const RESIDENTIAL: u8 = 6;
    pub const SERVICE_OTHER: u8 = 7;
}

/// Valhalla `baldr::Use` values for road uses relevant to motor scooters.
pub mod use_type {
    pub const ROAD: u8 = 0;
    pub const RAMP: u8 = 1;
    pub const TURN_CHANNEL: u8 = 2;
    pub const TRACK: u8 = 3;
    pub const DRIVEWAY: u8 = 4;
    pub const ALLEY: u8 = 5;
    pub const PARKING_AISLE: u8 = 6;
    pub const EMERGENCY_ACCESS: u8 = 7;
    pub const DRIVE_THRU: u8 = 8;
    pub const CULDESAC: u8 = 9;
    pub const LIVING_STREET: u8 = 10;
    pub const SERVICE_ROAD: u8 = 11;
    /// Valhalla `Use::kFootway` (25); `kPedestrian` (28) is normalized to this by GraphBuilder.
    pub const FOOTWAY: u8 = 25;
    pub const FERRY: u8 = 22;
}

/// Valhalla `baldr::Surface` values.
pub mod surface {
    pub const PAVED_SMOOTH: u8 = 0;
    pub const PAVED: u8 = 1;
    pub const PAVED_ROUGH: u8 = 2;
    pub const COMPACTED: u8 = 3;
    pub const DIRT: u8 = 4;
    pub const GRAVEL: u8 = 5;
    pub const PATH: u8 = 6;
    pub const IMPASSABLE: u8 = 7;
    /// Highest surface class motor scooter costing permits (dirt).
    pub const MIN_SCOOTER_SURFACE: u8 = DIRT;
}

/// Valhalla `Turn::Type` values.
pub mod turn_type {
    pub const STRAIGHT: u8 = 0;
    pub const SLIGHT_RIGHT: u8 = 1;
    pub const RIGHT: u8 = 2;
    pub const SHARP_RIGHT: u8 = 3;
    pub const REVERSE: u8 = 4;
    pub const SHARP_LEFT: u8 = 5;
    pub const LEFT: u8 = 6;
    pub const SLIGHT_LEFT: u8 = 7;
}

pub mod edge_flags {
    pub const ROUNDABOUT: u32 = 1 << 0;
    pub const RAMP: u32 = 1 << 1;
    pub const TURN_CHANNEL: u32 = 1 << 2;
    pub const FERRY: u32 = 1 << 3;
    pub const DESTINATION_ONLY: u32 = 1 << 4;
    pub const TOLL: u32 = 1 << 5;
    pub const MOTORROAD: u32 = 1 << 6;
    pub const TUNNEL: u32 = 1 << 7;
    pub const BRIDGE: u32 = 1 << 8;
    pub const ONEWAY: u32 = 1 << 9;
    pub const INTERNAL: u32 = 1 << 10;
    pub const BARRIER: u32 = 1 << 11;
    /// Valhalla `DirectedEdge::sign()` (`has_sign` in its JSON): the edge has exit/guide signs.
    pub const HAS_SIGN: u32 = 1 << 12;
    /// Alias for `HAS_SIGN` using Valhalla's `sign()` accessor name.
    pub const SIGN: u32 = HAS_SIGN;
    /// Valhalla `DirectedEdge::part_of_complex_restriction()`.
    pub const COMPLEX_RESTRICTION: u32 = 1 << 13;
    /// Valhalla `DirectedEdge::start_restriction() != 0`.
    pub const START_RESTRICTION: u32 = 1 << 14;
    /// Valhalla `DirectedEdge::end_restriction() != 0`.
    pub const END_RESTRICTION: u32 = 1 << 15;
    /// Valhalla `DirectedEdge::destonly_hgv()`.
    pub const DESTINATION_ONLY_HGV: u32 = 1 << 16;
    /// Valhalla `DirectedEdge::traffic_signal()` from a non-intersection shape node.
    pub const TRAFFIC_SIGNAL: u32 = 1 << 17;
    /// Valhalla `DirectedEdge::stop_sign()` (shape node or intersection node propagation).
    pub const STOP_SIGN: u32 = 1 << 18;
    /// Valhalla `DirectedEdge::yield_sign()` (shape node or intersection node propagation).
    pub const YIELD_SIGN: u32 = 1 << 19;
    /// Valhalla `DirectedEdge::not_thru()`: the edge enters a region with no other exit.
    pub const NOT_THRU: u32 = 1 << 20;
    /// The initial pre-GraphValidator restriction anchors below are authoritative.
    /// Packs without this bit use the final START/END flags for shortcut contraction.
    pub const INITIAL_RESTRICTIONS_VALID: u32 = 1 << 21;
    /// Initial pre-GraphValidator `start_restriction() != 0`.
    pub const INITIAL_START_RESTRICTION: u32 = 1 << 22;
    /// Initial pre-GraphValidator `end_restriction() != 0`.
    pub const INITIAL_END_RESTRICTION: u32 = 1 << 23;
}

pub mod node_flags {
    pub const DRIVE_ON_RIGHT: u32 = 1 << 0;
    pub const TRAFFIC_SIGNAL: u32 = 1 << 1;
    pub const STOP_SIGN: u32 = 1 << 2;
    pub const GATE: u32 = 1 << 3;
    /// Valhalla `IntersectionType::kFork` (`NodeInfo::intersection()`).
    pub const FORK: u32 = 1 << 7;
    /// Valhalla `NodeType::kTollBooth`.
    pub const TOLL_BOOTH: u32 = 1 << 8;
    /// Valhalla `NodeType::kTollGantry`.
    pub const TOLL_GANTRY: u32 = 1 << 9;
    /// Valhalla `NodeType::kSumpBuster`.
    pub const SUMP_BUSTER: u32 = 1 << 10;
    /// Valhalla `NodeType::kMotorWayJunction` (`highway=motorway_junction`).
    pub const MOTORWAY_JUNCTION: u32 = 1 << 11;
}

pub mod via_restriction_kind {
    pub const NO: u8 = 0;
    pub const ONLY: u8 = 1;
}

/// Valhalla `baldr::Sign::Type` values for edge guidance signs.
pub mod sign_type {
    pub const EXIT_NUMBER: u8 = 0;
    pub const EXIT_BRANCH: u8 = 1;
    pub const EXIT_TOWARD: u8 = 2;
    pub const EXIT_NAME: u8 = 3;
    pub const GUIDE_BRANCH: u8 = 4;
    pub const GUIDE_TOWARD: u8 = 5;
    pub const JUNCTION_NAME: u8 = 6;
    pub const GUIDANCE_VIEW_JUNCTION: u8 = 7;
    pub const GUIDANCE_VIEW_SIGNBOARD: u8 = 8;
    pub const TOLL_NAME: u8 = 9;
}

/// One guided-edge sign, ordered as Valhalla `GraphBuilder::CreateSignInfoList`
/// leaves its stable-sorted `std::vector<SignInfo>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EdgeSign {
    pub sign_type: u8,
    /// Valhalla `SignInfo::is_route_num()`; for guidance views this encodes base vs overlay.
    pub is_route_number: bool,
    /// Valhalla `SignInfo::is_tagged()`.
    pub tagged: bool,
    pub text: String,
}

/// All signs attached to one directed edge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EdgeSignRecord {
    pub edge_key: u64,
    pub signs: Vec<EdgeSign>,
}

/// Valhalla `baldr::AccessType` values for `AccessRestriction`.
pub mod access_type {
    pub const HAZMAT: u8 = 0;
    pub const MAX_HEIGHT: u8 = 1;
    pub const MAX_WIDTH: u8 = 2;
    pub const MAX_LENGTH: u8 = 3;
    pub const MAX_WEIGHT: u8 = 4;
    pub const MAX_AXLE_LOAD: u8 = 5;
    pub const TIMED_ALLOWED: u8 = 6;
    pub const TIMED_DENIED: u8 = 7;
    pub const DESTINATION_ALLOWED: u8 = 8;
    pub const MAX_AXLES: u8 = 9;
}

/// Valhalla access mode bit masks.
pub mod access_mode {
    pub const AUTO: u16 = 1;
    pub const PEDESTRIAN: u16 = 2;
    pub const BICYCLE: u16 = 4;
    pub const TRUCK: u16 = 8;
    pub const EMERGENCY: u16 = 16;
    pub const TAXI: u16 = 32;
    pub const BUS: u16 = 64;
    pub const HOV: u16 = 128;
    pub const WHEELCHAIR: u16 = 256;
    pub const MOPED: u16 = 512;
    pub const MOTORCYCLE: u16 = 1024;
    pub const ALL: u16 = 4095;
    pub const VEHICULAR: u16 = AUTO | TRUCK | MOPED | MOTORCYCLE | TAXI | BUS | HOV;
}

/// Valhalla `baldr::AccessRestriction` for one directed edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EdgeAccessRestriction {
    pub restriction_type: u8,
    pub modes: u16,
    pub value: u64,
    pub except_destination: bool,
}

/// Access restrictions attached to one directed edge, ordered as Valhalla's
/// tile list stores them. `modes` is `DirectedEdge::access_restriction()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EdgeAccessRestrictionRecord {
    pub edge_key: u64,
    pub modes: u16,
    pub restrictions: Vec<EdgeAccessRestriction>,
}

/// Valhalla weighted-grade bucket: 6 is flat (0%).
pub const FLAT_GRADE_INDEX: u8 = 6;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NameRecord {
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeometryRecord {
    pub points: Vec<Point>,
}

/// One ordered edge-name token matching Valhalla `EdgeInfo::GetNames(false)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EdgeNameRef {
    pub key: u64,
    pub is_route_number: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EdgeRecord {
    pub key: u64,
    pub from: u64,
    pub to: u64,
    pub way_id: u64,
    /// Relative physical-segment order from Valhalla GraphBuilder `llindex_`.
    /// Zero is also the compatibility default for packs predating this field.
    pub llindex: u32,
    pub name_key: u64,
    pub ref_key: u64,
    /// Ordered Valhalla street name tokens (`name`, ref for limited access,
    /// `ref`, `official_name` in `OSMWay::GetNames` order).
    pub names: Vec<EdgeNameRef>,
    /// Valhalla `DirectedEdge::lanecount()` (4-bit, 0..=15).
    pub lane_count: u8,
    /// Valhalla `DirectedEdge::name_consistency()` local-edge bit mask.
    pub name_consistency: u8,
    pub geom_key: u64,
    pub speed_kph: u16,
    /// Posted speed limit for `/locate`; 255 means unknown/none.
    pub speed_limit_kph: u8,
    pub length_m: u32,
    pub grade_index: u8,
    pub road_class: u8,
    pub use_type: u8,
    pub surface: u8,
    pub density: u8,
    pub flags: u32,
    /// Valhalla `DirectedEdge::forwardaccess()` mode mask.
    pub access_forward: u16,
    /// Valhalla `DirectedEdge::reverseaccess()` mode mask.
    pub access_reverse: u16,
    /// Geometry is stored once; reverse edges set this flag to traverse points backwards.
    pub geom_reversed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TurnCell {
    pub turn_type: u8,
    pub stop_impact: u8,
    pub edge_to_right: bool,
    pub edge_to_left: bool,
    pub forbidden: bool,
}

impl Default for TurnCell {
    fn default() -> Self {
        Self {
            turn_type: turn_type::STRAIGHT,
            stop_impact: 0,
            edge_to_right: false,
            edge_to_left: false,
            forbidden: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeRecord {
    pub key: u64,
    pub lat_e7: i32,
    pub lon_e7: i32,
    pub density: u8,
    pub flags: u32,
    pub incoming: Vec<u64>,
    pub outgoing: Vec<u64>,
    /// Two bytes per `(incoming, outgoing)` pair; row-major, incoming index outer.
    pub turn_matrix: Vec<u8>,
}

impl NodeRecord {
    pub fn new(key: u64, lat_e7: i32, lon_e7: i32) -> Self {
        Self {
            key,
            lat_e7,
            lon_e7,
            density: 0,
            flags: 0,
            incoming: Vec::new(),
            outgoing: Vec::new(),
            turn_matrix: Vec::new(),
        }
    }

    pub fn turn_count(&self) -> usize {
        self.incoming.len() * self.outgoing.len()
    }

    pub fn resize_turns(&mut self) {
        self.turn_matrix.resize(self.turn_count() * 2, 0);
    }

    pub fn turn(&self, in_idx: usize, out_idx: usize) -> Option<TurnCell> {
        let pair = in_idx
            .checked_mul(self.outgoing.len())?
            .checked_add(out_idx)?;
        let offset = pair.checked_mul(2)?;
        let lo = *self.turn_matrix.get(offset)?;
        let hi = *self.turn_matrix.get(offset + 1)?;
        Some(TurnCell {
            turn_type: lo & 0x0f,
            stop_impact: (lo >> 4) & 0x0f,
            edge_to_right: hi & 0x01 != 0,
            edge_to_left: hi & 0x02 != 0,
            forbidden: hi & 0x04 != 0,
        })
    }

    pub fn set_turn(&mut self, in_idx: usize, out_idx: usize, cell: TurnCell) {
        self.resize_turns();
        let offset = (in_idx * self.outgoing.len() + out_idx) * 2;
        self.turn_matrix[offset] = (cell.turn_type & 0x0f) | ((cell.stop_impact & 0x0f) << 4);
        let mut flags = 0u8;
        if cell.edge_to_right {
            flags |= 0x01;
        }
        if cell.edge_to_left {
            flags |= 0x02;
        }
        if cell.forbidden {
            flags |= 0x04;
        }
        self.turn_matrix[offset + 1] = flags;
    }
}

/// Via-way restriction: exact directed edge sequence `from_edges -> via_edges -> to_edges`.
/// Simple via-node restrictions live in `NodeRecord::turn_matrix`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViaRestrictionRecord {
    pub key: u64,
    pub kind: u8,
    pub from_edges: Vec<u64>,
    pub via_edges: Vec<u64>,
    pub to_edges: Vec<u64>,
}

/// Spatial grid cell (`CELL_SIZE_DEG_E7` square) listing edges crossing it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpatialRecord {
    pub key: u64,
    pub edges: Vec<u64>,
}

/// Spatial grid cell size in 1e-7 degrees (0.01 degrees, roughly 1.1 km).
pub const CELL_SIZE_DEG_E7: i32 = 100_000;

pub fn spatial_cell(lat_e7: i32, lon_e7: i32) -> (i32, i32) {
    (
        lat_e7.div_euclid(CELL_SIZE_DEG_E7),
        lon_e7.div_euclid(CELL_SIZE_DEG_E7),
    )
}

pub fn spatial_key(lat_cell: i32, lon_cell: i32) -> u64 {
    let mut buf = [0u8; 8];
    buf[..4].copy_from_slice(&lat_cell.to_le_bytes());
    buf[4..].copy_from_slice(&lon_cell.to_le_bytes());
    crate::stable_key(b"spatial", &[&buf])
}
