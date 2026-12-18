//! Scooter cost model based on `MotorScooterCost` rules plus the firmware
//! `avoid_bad_surfaces` surface-cost patch.

use scootie_router_format as fmt;
use scootie_router_format::{node_flags, turn_type, use_type};

use crate::graph::{Edge, Graph, Node};

const K_DEFAULT_DESTINATION_ONLY_FACTOR: f64 = 0.2;
const K_DEFAULT_AVOID_BAD_SURFACES: f64 = 0.5;
const K_MAX_SURFACE_BIAS_FACTOR: f64 = 8.0;

const K_SURFACE_WEIGHT: [f64; 8] = [0.0, 0.0, 1.0, 0.5, 1.0, 0.0, 0.0, 0.0];
const K_SURFACE_SPEED_FACTORS: [f64; 8] = [1.0, 1.0, 0.9, 0.6, 0.1, 0.0, 0.0, 0.0];
const K_GRADE_BASED_SPEED_FACTOR: [f64; 16] = [
    1.25, 1.2, 1.15, 1.1, 1.05, 1.0, 1.0, 1.0, 0.95, 0.75, 0.6, 0.5, 0.45, 0.4, 0.35, 0.25,
];
const K_AVOID_HILLS_STRENGTH: [f64; 16] = [
    1.0, 0.8, 0.5, 0.2, 0.1, 0.0, 0.05, 0.1, 0.3, 0.8, 2.0, 3.0, 4.5, 6.0, 8.0, 10.0,
];
const K_ROAD_CLASS_FACTOR: [f64; 8] = [1.0, 0.5, 0.2, 0.1, 0.05, 0.05, 0.0, 0.5];
const K_TRANS_DENSITY_FACTOR: [f64; 16] = [
    1.0, 1.0, 1.0, 1.0, 1.0, 1.1, 1.2, 1.3, 1.4, 1.6, 1.9, 2.2, 2.5, 2.8, 3.1, 3.5,
];

const K_TC_STRAIGHT: f64 = 0.5;
const K_TC_SLIGHT: f64 = 0.75;
const K_TC_FAVORABLE: f64 = 1.0;
const K_TC_FAVORABLE_SHARP: f64 = 1.5;
const K_TC_CROSSING: f64 = 2.0;
const K_TC_UNFAVORABLE: f64 = 2.5;
const K_TC_UNFAVORABLE_SHARP: f64 = 3.5;
const K_TC_REVERSE: f64 = 9.5;
const K_TC_RAMP: f64 = 1.5;
const K_TC_ROUNDABOUT: f64 = 0.5;

const K_RIGHT_SIDE_TURN_COSTS: [f64; 8] = [
    K_TC_STRAIGHT,
    K_TC_SLIGHT,
    K_TC_FAVORABLE,
    K_TC_FAVORABLE_SHARP,
    K_TC_REVERSE,
    K_TC_UNFAVORABLE_SHARP,
    K_TC_UNFAVORABLE,
    K_TC_SLIGHT,
];
const K_LEFT_SIDE_TURN_COSTS: [f64; 8] = [
    K_TC_STRAIGHT,
    K_TC_SLIGHT,
    K_TC_UNFAVORABLE,
    K_TC_UNFAVORABLE_SHARP,
    K_TC_REVERSE,
    K_TC_FAVORABLE_SHARP,
    K_TC_FAVORABLE,
    K_TC_SLIGHT,
];

const K_TC_UNFAVORABLE_PENCIL_POINT_UTURN: f64 = 15.0;
const K_TC_UNFAVORABLE_UTURN: f64 = 600.0;
const K_TC_NAME_INCONSISTENT_UTURN: f64 = 10.0;

const K_DEFAULT_USE_TRACKS: f64 = 0.5;
const K_DEFAULT_USE_LIVING_STREETS: f64 = 0.1;
const K_DEFAULT_USE_FERRY: f64 = 0.5;
const K_DEFAULT_SERVICE_FACTOR: f64 = 1.0;
const K_DEFAULT_DESTINATION_ONLY_PENALTY_PENALTY: f64 = 120.0;

const K_DEFAULT_ALLEY_PENALTY: f64 = 5.0;
const K_DEFAULT_MANEUVER_PENALTY: f64 = 5.0;
const K_DEFAULT_GATE_COST: f64 = 30.0;
const K_DEFAULT_GATE_PENALTY: f64 = 300.0;
const K_DEFAULT_PRIVATE_ACCESS_PENALTY: f64 = 450.0;
const K_DEFAULT_FERRY_COST: f64 = 300.0;
const K_DEFAULT_SERVICE_PENALTY: f64 = 15.0;
const K_MAX_TRACK_PENALTY: f64 = 300.0;
const K_MAX_LIVING_STREET_PENALTY: f64 = 500.0;
const K_MIN_TRACK_FACTOR: f64 = 0.8;
const K_MAX_TRACK_FACTOR: f64 = 4.0;
const K_MIN_LIVING_STREET_FACTOR: f64 = 0.8;
const K_MAX_LIVING_STREET_FACTOR: f64 = 3.0;

const K_DEFAULT_SPEED_PENALTY_FACTOR: f64 = 0.05;

const K_OSRM_TURN_PENALTY: f64 = 7.5;
const K_OSRM_UTURN_PENALTY: f64 = 20.0;
const K_OSRM_TURN_BIAS: f64 = 1.075;
const K_OSRM_TURN_BIAS_INV: f64 = 1.0 / K_OSRM_TURN_BIAS;
const K_OSRM_TRAFFIC_LIGHT_PENALTY: f64 = 2.0;

/// Valhalla `kMopedAccess` bit in DirectedEdge access masks.
const K_MOPED_ACCESS: u16 = 1 << 9;

#[derive(Clone, Debug)]
pub struct CostingOptions {
    pub top_speed_kph: f64,
    pub use_hills: f64,
    pub use_primary: f64,
    pub avoid_bad_surfaces: f64,
    pub use_tracks: f64,
    pub use_living_streets: f64,
    pub use_ferry: f64,
    pub service_factor: f64,
}

impl Default for CostingOptions {
    fn default() -> Self {
        Self {
            top_speed_kph: 45.0,
            use_hills: 0.5,
            use_primary: 0.5,
            avoid_bad_surfaces: K_DEFAULT_AVOID_BAD_SURFACES,
            use_tracks: K_DEFAULT_USE_TRACKS,
            use_living_streets: K_DEFAULT_USE_LIVING_STREETS,
            use_ferry: K_DEFAULT_USE_FERRY,
            service_factor: K_DEFAULT_SERVICE_FACTOR,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct EdgeCost {
    pub cost: f64,
    pub time: f64,
    pub distance_m: f64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct TransitionCost {
    pub cost: f64,
    pub time: f64,
}

pub struct CostModel {
    opts: CostingOptions,
    road_factor: f32,
    grade_penalty: [f32; 16],
    surface_factor: f32,
    track_factor: f32,
    living_street_factor: f32,
    service_factor: f32,
    ferry_factor: f32,
    track_penalty: f32,
    living_street_penalty: f32,
    service_penalty: f32,
    alley_penalty: f32,
    maneuver_penalty: f32,
    destination_only_penalty: f32,
    gate_cost: TransitionCost,
    private_access_cost: TransitionCost,
    ferry_transition_cost: TransitionCost,
}

impl CostModel {
    pub fn new(opts: CostingOptions) -> Self {
        let avoid_hills = 1.0_f32 - opts.use_hills as f32;
        let mut grade_penalty = [0.0_f32; 16];
        for (i, slot) in grade_penalty.iter_mut().enumerate() {
            *slot = avoid_hills * K_AVOID_HILLS_STRENGTH[i] as f32;
        }
        let use_primary = opts.use_primary as f32;
        let road_factor = if use_primary >= 0.5_f32 {
            1.5_f32 - use_primary
        } else {
            3.0_f32 - use_primary * 5.0_f32
        };
        let surface_factor = K_MAX_SURFACE_BIAS_FACTOR as f32 * opts.avoid_bad_surfaces as f32;
        let use_tracks = opts.use_tracks as f32;
        let track_factor = if use_tracks < 0.5_f32 {
            K_MAX_TRACK_FACTOR as f32 - 2.0_f32 * use_tracks * (K_MAX_TRACK_FACTOR as f32 - 1.0_f32)
        } else {
            K_MIN_TRACK_FACTOR as f32
                + 2.0_f32 * (1.0_f32 - use_tracks) * (1.0_f32 - K_MIN_TRACK_FACTOR as f32)
        };
        let track_penalty = if use_tracks < 0.5_f32 {
            K_MAX_TRACK_PENALTY as f32 * (1.0_f32 - 2.0_f32 * use_tracks)
        } else {
            0.0_f32
        };
        let use_living = opts.use_living_streets as f32;
        let living_street_factor = if use_living < 0.5_f32 {
            K_MAX_LIVING_STREET_FACTOR as f32
                - 2.0_f32 * use_living * (K_MAX_LIVING_STREET_FACTOR as f32 - 1.0_f32)
        } else {
            K_MIN_LIVING_STREET_FACTOR as f32
                + 2.0_f32 * (1.0_f32 - use_living) * (1.0_f32 - K_MIN_LIVING_STREET_FACTOR as f32)
        };
        let living_street_penalty = if use_living < 0.5_f32 {
            K_MAX_LIVING_STREET_PENALTY as f32 * (1.0_f32 - 2.0_f32 * use_living)
        } else {
            0.0_f32
        };
        let use_ferry = opts.use_ferry as f32;
        let ferry_factor = if use_ferry < 0.5_f32 {
            10.0_f32 - use_ferry * 18.0_f32
        } else {
            1.5_f32 - use_ferry
        };
        let gate_cost = TransitionCost {
            cost: (K_DEFAULT_GATE_COST as f32 + K_DEFAULT_GATE_PENALTY as f32) as f64,
            time: K_DEFAULT_GATE_COST as f32 as f64,
        };
        let private_access_cost = TransitionCost {
            cost: (K_DEFAULT_GATE_COST as f32 + K_DEFAULT_PRIVATE_ACCESS_PENALTY as f32) as f64,
            time: K_DEFAULT_GATE_COST as f32 as f64,
        };
        let ferry_transition_cost = TransitionCost {
            cost: K_DEFAULT_FERRY_COST as f32 as f64,
            time: K_DEFAULT_FERRY_COST as f32 as f64,
        };
        let service_factor = opts.service_factor as f32;
        Self {
            opts,
            road_factor,
            grade_penalty,
            surface_factor,
            track_factor,
            living_street_factor,
            service_factor,
            ferry_factor,
            track_penalty,
            living_street_penalty,
            service_penalty: K_DEFAULT_SERVICE_PENALTY as f32,
            alley_penalty: K_DEFAULT_ALLEY_PENALTY as f32,
            maneuver_penalty: K_DEFAULT_MANEUVER_PENALTY as f32,
            destination_only_penalty: K_DEFAULT_DESTINATION_ONLY_PENALTY_PENALTY as f32,
            gate_cost,
            private_access_cost,
            ferry_transition_cost,
        }
    }

    pub fn fixed_speed_factor_cap(&self) -> f64 {
        self.opts.top_speed_kph
    }

    /// Valhalla `MotorScooterCost::AStarCostFactor()`:
    /// `kSpeedFactor[top_speed_] * min_linear_cost_factor_`.
    pub fn astar_cost_factor(&self) -> f32 {
        speed_factor_f32(self.opts.top_speed_kph as u32)
    }

    pub fn edge_allowed(&self, graph: &Graph, edge_idx: u32) -> bool {
        let edge = &graph.edges[edge_idx as usize];
        edge.access_forward & K_MOPED_ACCESS != 0
            && !edge.is_barrier()
            && edge.surface != fmt::surface::IMPASSABLE
            && edge.surface <= fmt::surface::MIN_SCOOTER_SURFACE
    }

    pub fn edge_cost(&self, graph: &Graph, edge_idx: u32) -> EdgeCost {
        let edge = &graph.edges[edge_idx as usize];
        let length_m = edge.length_m as f64;
        if edge.is_ferry() {
            let sec = edge.length_m as f32 * speed_factor_f32(edge.speed_kph as u32);
            return EdgeCost {
                cost: (sec * self.ferry_factor) as f64,
                time: sec as f64,
                distance_m: length_m,
            };
        }
        // Valhalla does the speed scaling in float and truncates into uint32_t.
        let raw_speed = edge.speed_kph as u32;
        let top_speed = self.opts.top_speed_kph as u32;
        let surface = (edge.surface as usize).min(7);
        let grade = (edge.grade_index as usize).min(15);
        let adjusted = (raw_speed.min(top_speed) as f32 * K_SURFACE_SPEED_FACTORS[surface] as f32)
            * K_GRADE_BASED_SPEED_FACTOR[grade] as f32;
        let speed = adjusted.max(1.0_f32) as u32;
        let sec = edge.length_m as f32 * speed_factor_f32(speed);

        let density = (edge.density as usize).min(15);
        let road_class = (edge.road_class as usize).min(7);
        let density_factor = 0.85_f32 + density as f32 * 0.025_f32;
        let mut factor = 1.0_f32;
        factor += density_factor - 0.85_f32;
        factor += self.road_factor * K_ROAD_CLASS_FACTOR[road_class] as f32;
        factor += self.grade_penalty[grade];
        factor += self.surface_factor * K_SURFACE_WEIGHT[surface] as f32;
        let speed_penalty = if raw_speed as f32 > top_speed as f32 {
            (raw_speed as f32 - top_speed as f32) * K_DEFAULT_SPEED_PENALTY_FACTOR as f32
        } else {
            0.0_f32
        };
        factor += speed_penalty;
        if edge.is_destination_only() {
            factor += K_DEFAULT_DESTINATION_ONLY_FACTOR as f32;
        }
        if edge.use_type == use_type::TRACK {
            factor *= self.track_factor;
        } else if edge.use_type == use_type::LIVING_STREET {
            factor *= self.living_street_factor;
        } else if edge.use_type == use_type::SERVICE_ROAD {
            factor *= self.service_factor;
        }
        EdgeCost {
            cost: (sec * factor) as f64,
            time: sec as f64,
            distance_m: length_m,
        }
    }

    pub fn transition_cost(
        &self,
        graph: &Graph,
        from_edge_idx: u32,
        to_edge_idx: u32,
        node_idx: u32,
        cell: fmt::TurnCell,
    ) -> TransitionCost {
        let pred = &graph.edges[from_edge_idx as usize];
        let edge = &graph.edges[to_edge_idx as usize];
        let pred_base = graph.edge_last_base(from_edge_idx) as usize;
        let edge_base = graph.edge_first_base(to_edge_idx) as usize;
        let node = &graph.nodes[node_idx as usize];
        if node.synthetic_split {
            return TransitionCost::default();
        }
        let mut cost = 0.0_f32;
        let mut time = 0.0_f32;

        if node.flags & node_flags::GATE != 0 && node.flags & crate::graph::TAGGED_ACCESS == 0 {
            cost += self.gate_cost.cost as f32;
            time += self.gate_cost.time as f32;
        }
        let barrier_node =
            node.flags & node_flags::GATE != 0 || node.flags & crate::graph::BOLLARD != 0;
        if barrier_node && node.flags & crate::graph::PRIVATE_ACCESS != 0 {
            cost += self.private_access_cost.cost as f32;
            time += self.private_access_cost.time as f32;
        }
        if edge.is_ferry() && !pred.is_ferry() {
            cost += self.ferry_transition_cost.cost as f32;
            time += self.ferry_transition_cost.time as f32;
        }
        let destonly = edge.is_destination_only();
        if destonly && !pred.is_destination_only() {
            cost += self.destination_only_penalty;
        }
        if edge.use_type == use_type::ALLEY && pred.use_type != use_type::ALLEY {
            cost += self.alley_penalty;
        }
        let consistent = names_consistent(graph, &graph.edges[pred_base], &graph.edges[edge_base]);
        if !edge.is_link() && !consistent {
            cost += self.maneuver_penalty;
        }
        if edge.use_type == use_type::LIVING_STREET && pred.use_type != use_type::LIVING_STREET {
            cost += self.living_street_penalty;
        }
        if edge.use_type == use_type::TRACK && pred.use_type != use_type::TRACK {
            cost += self.track_penalty;
        }
        if edge.use_type == use_type::SERVICE_ROAD
            && pred.use_type != use_type::SERVICE_ROAD
            && !edge.is_internal()
        {
            cost += self.service_penalty;
        }

        time += osrm_turn_duration(graph, pred_base as u32, edge_base as u32, node) as f32;

        let stop_impact = cell.stop_impact as f32;
        let turntype = cell.turn_type.min(7) as usize;
        if cell.stop_impact > 0 {
            let mut turn_cost = if cell.edge_to_right && cell.edge_to_left {
                K_TC_CROSSING as f32
            } else if node.drive_on_right() {
                K_RIGHT_SIDE_TURN_COSTS[turntype] as f32
            } else {
                K_LEFT_SIDE_TURN_COSTS[turntype] as f32
            };
            let ramp_xor = (edge.use_type == use_type::RAMP) != (pred.use_type == use_type::RAMP);
            if ramp_xor {
                turn_cost += K_TC_RAMP as f32;
                if edge.is_roundabout() {
                    turn_cost += K_TC_ROUNDABOUT as f32;
                }
            }
            let has_left =
                cell.turn_type == turn_type::LEFT || cell.turn_type == turn_type::SHARP_LEFT;
            let has_right =
                cell.turn_type == turn_type::RIGHT || cell.turn_type == turn_type::SHARP_RIGHT;
            let has_reverse = cell.turn_type == turn_type::REVERSE;
            let is_turn = has_left || has_right || has_reverse;
            let mut seconds = turn_cost;
            if is_turn {
                seconds *= stop_impact;
            }
            let named = graph.edges[edge_base].has_name();
            if node.drive_on_right() {
                if has_reverse && !consistent {
                    seconds += K_TC_NAME_INCONSISTENT_UTURN as f32;
                } else if has_reverse {
                    seconds += K_TC_UNFAVORABLE_UTURN as f32;
                } else if cell.turn_type == turn_type::SHARP_LEFT
                    && cell.edge_to_right
                    && !cell.edge_to_left
                    && named
                    && consistent
                {
                    seconds *= K_TC_UNFAVORABLE_PENCIL_POINT_UTURN as f32;
                }
            } else if has_reverse && !consistent {
                seconds += K_TC_NAME_INCONSISTENT_UTURN as f32;
            } else if has_reverse {
                seconds += K_TC_UNFAVORABLE_UTURN as f32;
            } else if cell.turn_type == turn_type::SHARP_RIGHT
                && !cell.edge_to_right
                && cell.edge_to_left
                && named
                && consistent
            {
                seconds *= K_TC_UNFAVORABLE_PENCIL_POINT_UTURN as f32;
            }
            if !is_turn {
                seconds *= stop_impact;
            }
            let density = (node.density as usize).min(15);
            seconds *= K_TRANS_DENSITY_FACTOR[density] as f32;
            cost += seconds;
        }

        TransitionCost {
            cost: cost as f64,
            time: time as f64,
        }
    }

    /// Lower-bound speed used by A* in km/h. Ferries use raw edge speed, so
    /// include the fastest ferry to keep the heuristic admissible.
    /// Edge-level traffic control flags exposed to costing. Valhalla's
    /// runtime transition matrix already folds these into `stop_impact`.
    pub fn edge_traffic_control(&self, graph: &Graph, edge_idx: u32) -> (bool, bool, bool) {
        let edge = &graph.edges[edge_idx as usize];
        (
            edge.is_traffic_signal(),
            edge.is_stop_sign(),
            edge.is_yield_sign(),
        )
    }

    pub fn heuristic_speed_kph(&self, graph: &Graph) -> f64 {
        self.opts
            .top_speed_kph
            .max(graph.max_ferry_speed_kph.min(252.0))
            .max(1.0)
    }
}

fn for_each_name_token<'a>(
    graph: &'a Graph,
    edge: &Edge,
    mut f: impl FnMut(&'a str) -> bool,
) -> bool {
    // Current packs store the exact ordered EdgeInfo tokens, including
    // official names. Legacy packs only have name_key/ref_key.
    if !edge.names.is_empty() {
        for name in &edge.names {
            if let Some(text) = graph.names.get(&name.key) {
                for part in text.split(';') {
                    if !part.is_empty() && f(part) {
                        return true;
                    }
                }
            }
        }
        return false;
    }
    for key in [edge.name_key, edge.ref_key] {
        if key == fmt::NONE_KEY {
            continue;
        }
        if let Some(text) = graph.names.get(&key) {
            // Valhalla splits both name and ref on ';' (GetTagTokens) before
            // comparing base names, preserving whitespace within each token.
            for part in text.split(';') {
                if !part.is_empty() && f(part) {
                    return true;
                }
            }
        }
    }
    false
}

fn has_name_token(graph: &Graph, edge: &Edge) -> bool {
    for_each_name_token(graph, edge, |_| true)
}

/// Valhalla ConsistentNames: two edges are consistent when both have no names
/// or they share a base name from their ordered EdgeInfo tokens.
pub fn names_consistent(graph: &Graph, a: &Edge, b: &Edge) -> bool {
    if a.name_key == b.name_key
        && a.ref_key == b.ref_key
        && (a.name_key != fmt::NONE_KEY || a.ref_key != fmt::NONE_KEY || a.names == b.names)
    {
        return true;
    }
    let mut a_has = false;
    let mut b_has = false;
    let matched = for_each_name_token(graph, a, |an| {
        a_has = true;
        for_each_name_token(graph, b, |bn| {
            b_has = true;
            an == bn
        })
    });
    if matched {
        return true;
    }
    if !a_has {
        b_has = has_name_token(graph, b);
    }
    !a_has && !b_has
}

/// Turn angle classification lookup table.
pub fn turn_type_from_degree(degree: u32) -> u8 {
    match degree % 360 {
        0..=10 => turn_type::STRAIGHT,
        11..=44 => turn_type::SLIGHT_RIGHT,
        45..=135 => turn_type::RIGHT,
        136..=159 => turn_type::SHARP_RIGHT,
        160..=200 => turn_type::REVERSE,
        201..=224 => turn_type::SHARP_LEFT,
        225..=315 => turn_type::LEFT,
        316..=349 => turn_type::SLIGHT_LEFT,
        _ => turn_type::STRAIGHT,
    }
}

fn build_turn_lookup(right_hand: bool) -> [f64; 360] {
    let mut table = [0.0f64; 360];
    for (angle, slot) in table.iter_mut().enumerate() {
        let angle = angle as i32;
        let symmetric = if angle > 180 { angle - 360 } else { angle };
        let (bias_num, bias_den) = if symmetric >= 0 {
            if right_hand {
                (K_OSRM_TURN_BIAS_INV, K_OSRM_TURN_BIAS)
            } else {
                (K_OSRM_TURN_BIAS, K_OSRM_TURN_BIAS_INV)
            }
        } else if right_hand {
            (K_OSRM_TURN_BIAS, K_OSRM_TURN_BIAS_INV)
        } else {
            (K_OSRM_TURN_BIAS_INV, K_OSRM_TURN_BIAS)
        };
        let mag = symmetric.unsigned_abs() as f64;
        let exponent = -((13.0 * bias_num * mag / 180.0) - 6.5 * bias_den);
        *slot = K_OSRM_TURN_PENALTY / (1.0 + exponent.exp());
    }
    table
}

static OSRM_TURN_LEFT: std::sync::LazyLock<[f64; 360]> =
    std::sync::LazyLock::new(|| build_turn_lookup(false));
static OSRM_TURN_RIGHT: std::sync::LazyLock<[f64; 360]> =
    std::sync::LazyLock::new(|| build_turn_lookup(true));

pub(crate) fn osrm_turn_lookup(angle: i32, right_hand: bool) -> f64 {
    let idx = angle.rem_euclid(360) as usize;
    if right_hand {
        OSRM_TURN_RIGHT[idx]
    } else {
        OSRM_TURN_LEFT[idx]
    }
}

pub(crate) fn osrm_turn_duration_raw(
    turn_degree: u32,
    right_hand: bool,
    traffic_signal: bool,
    number_of_roads: usize,
) -> f64 {
    let mut turn_duration = if traffic_signal {
        K_OSRM_TRAFFIC_LIGHT_PENALTY
    } else {
        0.0
    };
    let is_u_turn = turn_type_from_degree(turn_degree) == turn_type::REVERSE;
    if number_of_roads > 2 || is_u_turn {
        turn_duration += osrm_turn_lookup(turn_degree as i32, right_hand);
        if is_u_turn {
            turn_duration += K_OSRM_UTURN_PENALTY;
        }
    }
    turn_duration
}

fn osrm_turn_duration(graph: &Graph, from_edge_idx: u32, to_edge_idx: u32, node: &Node) -> f64 {
    let turn_degree = graph.turn_degree(from_edge_idx, to_edge_idx);
    osrm_turn_duration_raw(
        turn_degree,
        node.drive_on_right(),
        node.has_traffic_signal(),
        physical_edge_degree(graph, node),
    )
}

/// Valhalla's `NodeInfo::local_edge_count()` counts one stored directed edge
/// per incident road segment, including the inaccessible opposing direction of
/// a one-way segment. Legacy packs may omit that direction, so count the
/// distinct undirected physical segments touching the node. Only the `> 2`
/// threshold in OSRMCarTurnDuration is observable, so stop at 3.
fn physical_edge_degree(graph: &Graph, node: &Node) -> usize {
    if node.outgoing.len() >= 3 || node.incoming.len() >= 3 {
        return 3;
    }
    let mut seen = [(0_u64, 0_u32, 0_u32, 0_u64); 3];
    let mut count = 0usize;
    for &edge_idx in node.outgoing.iter().chain(node.incoming.iter()) {
        let edge = &graph.edges[edge_idx as usize];
        let key = (
            edge.way_id,
            edge.from.min(edge.to),
            edge.from.max(edge.to),
            edge.geom_key,
        );
        if seen[..count].contains(&key) {
            continue;
        }
        if count == 3 {
            return 3;
        }
        seen[count] = key;
        count += 1;
        if count == 3 {
            return 3;
        }
    }
    count
}

/// Valhalla's `kSpeedFactor[s]` is a compile-time float table:
/// `(kSecPerHour * 0.001f) / float(s)` seconds per metre, with slot 0 set to
/// `kSecPerHour`.
static SPEED_FACTOR_TABLE: std::sync::LazyLock<[f32; 253]> = std::sync::LazyLock::new(|| {
    let mut table = [0.0f32; 253];
    table[0] = 3600.0_f32;
    let mut s = 1usize;
    while s < table.len() {
        table[s] = (3600.0_f32 * 0.001_f32) / s as f32;
        s += 1;
    }
    table
});

fn speed_factor_f32(speed: u32) -> f32 {
    match SPEED_FACTOR_TABLE.get(speed as usize) {
        Some(&value) => value,
        None => {
            if speed == 0 {
                3600.0_f32
            } else {
                (3600.0_f32 * 0.001_f32) / speed as f32
            }
        }
    }
}

/// Test hooks for unit checks.
pub fn surface_weight(surface: u8) -> f64 {
    K_SURFACE_WEIGHT[(surface as usize).min(7)]
}

pub fn road_class_factor(road_class: u8) -> f64 {
    K_ROAD_CLASS_FACTOR[(road_class as usize).min(7)]
}
