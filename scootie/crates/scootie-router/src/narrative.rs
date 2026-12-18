//! Maneuver generation and route JSON response.
//!
//! The sequencing mirrors Valhalla's Odin maneuver builder for motor_scooter:
//! consecutive edges of one road collapse into one maneuver, straight
//! transitions merge into the preceding maneuver, forks/roundabouts/ramps stay
//! distinct, and instructions use the en-US narrative templates.

use std::collections::{HashMap, HashSet};

use scootie_router_format as fmt;
use scootie_router_format::{edge_flags, node_flags, road_class, turn_type, use_type};
use serde_json::{json, Value};

use crate::costing::turn_type_from_degree;
use crate::geo;
use crate::graph::{Edge, Graph};
use crate::search::{PathStep, RouteSolution};

#[derive(Clone, Debug, PartialEq, Eq)]
struct NameTok {
    text: String,
    is_ref: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SignItem {
    text: String,
    is_route_number: bool,
    consecutive_count: u32,
}

impl SignItem {
    fn new(text: String, is_route_number: bool) -> Self {
        Self {
            text,
            is_route_number,
            consecutive_count: 0,
        }
    }
}

/// Mirrors Valhalla `odin::Signs` lists and `ListToString`/`CountAndSort`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Signs {
    exit_numbers: Vec<SignItem>,
    exit_branch: Vec<SignItem>,
    exit_toward: Vec<SignItem>,
    exit_name: Vec<SignItem>,
    guide_branch: Vec<SignItem>,
    guide_toward: Vec<SignItem>,
    junction_names: Vec<SignItem>,
}

fn sign_list(edge_signs: &[fmt::EdgeSign], ty: u8) -> Vec<SignItem> {
    edge_signs
        .iter()
        .filter(|s| s.sign_type == ty)
        .map(|s| SignItem::new(s.text.clone(), s.is_route_number))
        .collect()
}

fn signs_sort(list: &mut [SignItem]) {
    // Valhalla `Signs::Sort`: descending consecutive count.
    list.sort_by_key(|s| std::cmp::Reverse(s.consecutive_count));
}

fn signs_count_and_sort(prev: &mut [SignItem], curr: &mut [SignItem]) {
    for curr_sign in curr.iter_mut() {
        for prev_sign in prev.iter_mut() {
            if curr_sign.text == prev_sign.text {
                curr_sign.consecutive_count += 1;
                prev_sign.consecutive_count = curr_sign.consecutive_count;
            }
        }
    }
    signs_sort(prev);
    signs_sort(curr);
}

impl Signs {
    fn has_exit_number(&self) -> bool {
        !self.exit_numbers.is_empty()
    }
    fn has_exit_branch(&self) -> bool {
        !self.exit_branch.is_empty()
    }
    fn has_exit_toward(&self) -> bool {
        !self.exit_toward.is_empty()
    }
    fn has_exit_name(&self) -> bool {
        !self.exit_name.is_empty()
    }
    fn has_exit(&self) -> bool {
        self.has_exit_number()
            || self.has_exit_branch()
            || self.has_exit_toward()
            || self.has_exit_name()
    }
    fn has_guide_branch(&self) -> bool {
        !self.guide_branch.is_empty()
    }
    fn has_guide_toward(&self) -> bool {
        !self.guide_toward.is_empty()
    }
    fn has_guide(&self) -> bool {
        self.has_guide_branch() || self.has_guide_toward()
    }
    fn has_junction_name(&self) -> bool {
        !self.junction_names.is_empty()
    }
    fn has_signs(&self) -> bool {
        self.has_exit() || self.has_guide() || self.has_junction_name()
    }

    fn add_exit_signs(&mut self, edge_signs: &[fmt::EdgeSign]) {
        self.exit_numbers
            .extend(sign_list(edge_signs, fmt::sign_type::EXIT_NUMBER));
        self.exit_branch
            .extend(sign_list(edge_signs, fmt::sign_type::EXIT_BRANCH));
        self.exit_toward
            .extend(sign_list(edge_signs, fmt::sign_type::EXIT_TOWARD));
        self.exit_name
            .extend(sign_list(edge_signs, fmt::sign_type::EXIT_NAME));
    }

    /// Guide and junction signs come from the maneuver's first edge
    /// (`FinalizeManeuver`); as the maneuver grows backwards, the newest edge wins.
    fn set_guide_signs(&mut self, edge_signs: &[fmt::EdgeSign]) {
        self.guide_branch = sign_list(edge_signs, fmt::sign_type::GUIDE_BRANCH);
        self.guide_toward = sign_list(edge_signs, fmt::sign_type::GUIDE_TOWARD);
        self.junction_names = sign_list(edge_signs, fmt::sign_type::JUNCTION_NAME);
    }

    fn list_to_string(
        signs: &[SignItem],
        max_count: usize,
        limit_by_consecutive_count: bool,
        delim: &str,
    ) -> String {
        let mut out = String::new();
        let mut consecutive_count: Option<u32> = None;
        for (count, sign) in signs.iter().enumerate() {
            if max_count > 0 && count == max_count {
                break;
            }
            if limit_by_consecutive_count {
                match consecutive_count {
                    None => consecutive_count = Some(sign.consecutive_count),
                    Some(c) if sign.consecutive_count != c => break,
                    _ => {}
                }
            }
            if !out.is_empty() {
                out.push_str(delim);
            }
            out.push_str(&sign.text);
        }
        out
    }

    fn exit_number_string(&self) -> String {
        // `GetExitNumberString()` defaults: max_count 0, limit false.
        Self::list_to_string(&self.exit_numbers, 0, false, "/")
    }
    fn exit_branch_string(&self) -> String {
        Self::list_to_string(&self.exit_branch, 4, true, "/")
    }
    fn exit_toward_string(&self) -> String {
        Self::list_to_string(&self.exit_toward, 4, true, "/")
    }
    fn exit_name_string(&self) -> String {
        Self::list_to_string(&self.exit_name, 4, true, "/")
    }
    fn guide_branch_string(&self) -> String {
        Self::list_to_string(&self.guide_branch, 4, true, "/")
    }
    fn guide_toward_string(&self) -> String {
        Self::list_to_string(&self.guide_toward, 4, true, "/")
    }
    fn junction_name_string(&self) -> String {
        Self::list_to_string(&self.junction_names, 4, true, "/")
    }
    fn guide_string(&self) -> String {
        const MAX: usize = 4;
        if self.has_guide_branch() && self.has_guide_toward() {
            let half_round = (MAX as f32 / 2.0).round() as usize;
            let branch = Self::list_to_string(&self.guide_branch, half_round, true, "/");
            let toward = Self::list_to_string(&self.guide_toward, MAX / 2, true, "/");
            format!("{branch}/{toward}")
        } else if self.has_guide_branch() {
            Self::list_to_string(&self.guide_branch, MAX, true, "/")
        } else if self.has_guide_toward() {
            Self::list_to_string(&self.guide_toward, MAX, true, "/")
        } else {
            String::new()
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RelDir {
    KeepStraight,
    Right,
    Left,
    Reverse,
    KeepLeft,
    KeepRight,
}

#[derive(Clone, Copy, Debug, Default)]
struct XEdge {
    turn_deg: u32,
    road_class: u8,
    use_type: u8,
    is_ramp: bool,
    is_turn_channel: bool,
    is_ferry: bool,
    traversable_outbound: bool,
    traversable: bool,
    lane_count: u8,
    prev_name_consistency: bool,
    curr_name_consistency: bool,
}

#[derive(Clone, Copy, Debug, Default)]
struct XCounts {
    right: u32,
    left: u32,
    right_similar: u32,
    left_similar: u32,
    right_traversable: u32,
    left_traversable: u32,
    right_similar_traversable: u32,
    left_similar_traversable: u32,
}

struct NodeCtx {
    node_idx: usize,
    turn_deg: u32,
    xedges: Vec<XEdge>,
    counts: XCounts,
    straightest_xdeg: u32,
    straightest_traversable_xdeg: u32,
}

#[derive(Clone, Debug)]
struct Seg {
    start: usize,
    end: usize,
    names: Vec<NameTok>,
    begin_names: Vec<NameTok>,
    cross_names: Vec<NameTok>,
    fork: bool,
    tee: bool,
    intersecting_forward: bool,
    forced_type: Option<u32>,
    roundabout: bool,
    internal: bool,
    internal_right_turn_count: u32,
    internal_left_turn_count: u32,
    ramp: bool,
    ferry: bool,
    turn_channel: bool,
    collapsed_merge: bool,
    collapsed_small_end_ramp_fork: bool,
    obvious: bool,
    code: u32,
    rel: RelDir,
    base_rel: RelDir,
    turn_deg: u32,
    stay_on: bool,
    begin_heading: f64,
    length_m: f64,
    time_s: f64,
    roundabout_exit_count: Option<u32>,
    roundabout_exit_names: Vec<NameTok>,
    roundabout_exit_begin_names: Vec<NameTok>,
    roundabout_exit_signs: Signs,
    signs: Signs,
    drive_on_right: bool,
}

fn split_tokens(text: &str) -> Vec<String> {
    // Valhalla `GetTagTokens` preserves whitespace around `;` separators.
    text.split(';')
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn edge_tokens(graph: &Graph, edge_idx: u32) -> Vec<NameTok> {
    let edge = &graph.edges[edge_idx as usize];
    if !edge.names.is_empty() {
        let mut out = Vec::new();
        for name in &edge.names {
            let Some(text) = graph.names.get(&name.key) else {
                continue;
            };
            if text.trim().is_empty() {
                continue;
            }
            if out
                .iter()
                .any(|n: &NameTok| n.is_ref == name.is_route_number && n.text == *text)
            {
                continue;
            }
            out.push(NameTok {
                text: text.clone(),
                is_ref: name.is_route_number,
            });
        }
        if !out.is_empty() {
            return out;
        }
    }
    let mut refs: Vec<String> = Vec::new();
    if edge.ref_key != fmt::NONE_KEY {
        if let Some(text) = graph.names.get(&edge.ref_key) {
            for tok in split_tokens(text) {
                if !refs.iter().any(|r| r == &tok) {
                    refs.push(tok);
                }
            }
        }
    }
    let mut out = Vec::new();
    if edge.name_key != fmt::NONE_KEY {
        if let Some(text) = graph.names.get(&edge.name_key) {
            for tok in split_tokens(text) {
                if refs.iter().any(|r| r == &tok) {
                    continue;
                }
                if !out.iter().any(|n: &NameTok| !n.is_ref && n.text == tok) {
                    out.push(NameTok {
                        text: tok,
                        is_ref: false,
                    });
                }
            }
        }
    }
    for r in refs {
        if !out.iter().any(|n| n.is_ref && n.text == r) {
            out.push(NameTok {
                text: r,
                is_ref: true,
            });
        }
    }
    out
}

fn common_base_names(a: &[NameTok], b: &[NameTok]) -> Vec<NameTok> {
    let mut out = Vec::new();
    for name in a {
        if b.iter().any(|other| other.text == name.text)
            && !out.iter().any(|n: &NameTok| n.text == name.text)
        {
            out.push(name.clone());
        }
    }
    out
}

fn common_street_names(a: &[NameTok], b: &[NameTok]) -> u32 {
    let mut n = 0;
    for name in a {
        if b.iter()
            .any(|o| o.is_ref == name.is_ref && o.text == name.text)
        {
            n += 1;
        }
    }
    n
}

fn has_similar_names(this: &Seg, other: &Seg) -> bool {
    !this.names.is_empty() && common_base_names(&other.names, &this.names).len() == this.names.len()
}

fn has_same_names(this: &Seg, other: &Seg) -> bool {
    !this.names.is_empty()
        && common_street_names(&other.names, &this.names) as usize == this.names.len()
}

fn join_names(names: &[NameTok]) -> String {
    names
        .iter()
        .map(|n| n.text.as_str())
        .collect::<Vec<_>>()
        .join("/")
}

fn names_json(names: &[NameTok]) -> Vec<String> {
    names.iter().map(|n| n.text.clone()).collect()
}

/// True if the edge has flags/use that affect ferry maneuvers.
pub fn edge_is_ferry(edge: &Edge) -> bool {
    edge.flags & edge_flags::FERRY != 0 || edge.use_type == use_type::FERRY
}

pub fn edge_has_roundabout(edge: &Edge) -> bool {
    edge.flags & edge_flags::ROUNDABOUT != 0
}

fn is_highway(edge: &Edge) -> bool {
    edge.road_class == road_class::MOTORWAY && !edge.is_ramp() && !edge.is_turn_channel()
}

type HeadingMap = HashMap<u32, (f64, f64)>;

fn path_begin_heading(graph: &Graph, headings: &HeadingMap, edge_idx: u32) -> f64 {
    headings
        .get(&edge_idx)
        .map(|h| h.0)
        .unwrap_or_else(|| graph.edge_start_heading(edge_idx))
}

fn path_end_heading(graph: &Graph, headings: &HeadingMap, edge_idx: u32) -> f64 {
    headings
        .get(&edge_idx)
        .map(|h| h.1)
        .unwrap_or_else(|| graph.edge_end_heading(edge_idx))
}

fn path_turn_degree(graph: &Graph, headings: &HeadingMap, from_edge: u32, to_edge: u32) -> u32 {
    turn_deg_between(
        path_end_heading(graph, headings, from_edge),
        path_begin_heading(graph, headings, to_edge),
    )
}

fn turn_deg_between(from_heading: f64, to_heading: f64) -> u32 {
    let a = from_heading.round() as i64;
    let b = to_heading.round() as i64;
    ((b - a + 360).rem_euclid(360)) as u32
}

fn straight_delta(deg: u32) -> u32 {
    if deg > 180 {
        360 - deg
    } else {
        deg
    }
}

fn is_forward(deg: u32) -> bool {
    !(46..=314).contains(&deg)
}

fn is_fork_forward(deg: u32) -> bool {
    !(21..=339).contains(&deg)
}

fn is_wider_forward(deg: u32) -> bool {
    !(56..=304).contains(&deg)
}

fn base_rel(deg: u32) -> RelDir {
    if !(31..=329).contains(&deg) {
        RelDir::KeepStraight
    } else if deg > 30 && deg < 160 {
        RelDir::Right
    } else if deg > 159 && deg < 201 {
        RelDir::Reverse
    } else if deg > 200 && deg < 330 {
        RelDir::Left
    } else {
        RelDir::KeepStraight
    }
}

fn similar_turn_degree(path: u32, other: u32, is_right: bool, threshold: u32) -> bool {
    let delta = if is_right {
        (other + 360 - path) % 360
    } else {
        (path + 360 - other) % 360
    };
    delta <= threshold
}

fn turn_delta(a: u32, b: u32) -> i32 {
    let d = (a as i32 - b as i32).abs();
    if d > 180 {
        360 - d
    } else {
        d
    }
}

fn is_straightest(deg: u32, straightest_xdeg: u32) -> bool {
    if is_wider_forward(deg) {
        let pd = straight_delta(deg);
        let xd = straight_delta(straightest_xdeg);
        let delta = turn_delta(pd, xd);
        if delta > 10 {
            pd <= xd
        } else {
            true
        }
    } else {
        false
    }
}

fn is_usable_road(e: &Edge) -> bool {
    e.use_type == use_type::ROAD || e.use_type == use_type::SERVICE_ROAD
}

fn has_turn_right_type(t: u8) -> bool {
    t == turn_type::RIGHT || t == turn_type::SHARP_RIGHT
}

fn has_turn_left_type(t: u8) -> bool {
    t == turn_type::LEFT || t == turn_type::SHARP_LEFT
}

fn edge_has_reverse_outgoing(graph: &Graph, node_idx: usize, edge_idx: u32) -> bool {
    let e = &graph.edges[edge_idx as usize];
    graph.nodes[node_idx].outgoing.iter().any(|&oe| {
        if oe == edge_idx {
            return false;
        }
        let o = &graph.edges[oe as usize];
        o.way_id == e.way_id && o.to == e.from
    })
}

fn edge_has_reverse_incoming(graph: &Graph, node_idx: usize, edge_idx: u32) -> bool {
    let e = &graph.edges[edge_idx as usize];
    graph.nodes[node_idx].incoming.iter().any(|&ie| {
        if ie == edge_idx {
            return false;
        }
        let i = &graph.edges[ie as usize];
        i.way_id == e.way_id && i.from == e.to
    })
}

/// Mirrors Valhalla mjolnir `IsIntersectionInternal`: the pack has no inferred
/// internal-intersection bit, so recount the same short-edge oneway geometry.
fn is_inferred_internal_edge(graph: &Graph, edge_idx: u32) -> bool {
    let e = &graph.edges[edge_idx as usize];
    if e.is_internal() {
        return true;
    }
    if e.length_m as f64 > 32.0 || e.is_roundabout() || e.use_type > use_type::SERVICE_ROAD {
        return false;
    }
    let start = e.from as usize;
    let end = e.to as usize;
    let Some(start_node) = graph.nodes.get(start) else {
        return false;
    };
    let Some(end_node) = graph.nodes.get(end) else {
        return false;
    };
    if start_node.outgoing.len() == 2 {
        for &oe in &start_node.outgoing {
            if oe != edge_idx && graph.edges[oe as usize].to == e.to {
                return false;
            }
        }
    }
    let cand_start = graph.edge_start_heading(edge_idx);
    let cand_end = graph.edge_end_heading(edge_idx);
    let mut incoming_left = false;
    let mut incoming_right = false;
    let mut oneway_inbound = false;
    for &ie in &start_node.incoming {
        if ie == edge_idx {
            continue;
        }
        let x = &graph.edges[ie as usize];
        if !is_usable_road(x) {
            continue;
        }
        if x.is_roundabout() {
            return false;
        }
        let from_heading = graph.edge_end_heading(ie);
        let deg = turn_deg_between(from_heading, cand_start);
        let tt = turn_type_from_degree(deg);
        incoming_left |= has_turn_left_type(tt);
        incoming_right |= has_turn_right_type(tt);
        let oneway =
            x.flags & edge_flags::ONEWAY != 0 || !edge_has_reverse_outgoing(graph, start, ie);
        if oneway && !x.is_ramp() && !x.is_turn_channel() && !(!(30..=330).contains(&deg)) {
            oneway_inbound = true;
        }
    }
    if !oneway_inbound {
        return false;
    }
    let mut outgoing_left = false;
    let mut outgoing_right = false;
    let mut oneway_outbound = false;
    for &oe in &end_node.outgoing {
        let x = &graph.edges[oe as usize];
        if x.way_id == e.way_id && x.to == e.from {
            continue;
        }
        if !is_usable_road(x) {
            continue;
        }
        if x.is_roundabout() {
            return false;
        }
        let to_heading = graph.edge_start_heading(oe);
        let deg = turn_deg_between(cand_end, to_heading);
        let tt = turn_type_from_degree(deg);
        outgoing_left |= has_turn_left_type(tt);
        outgoing_right |= has_turn_right_type(tt);
        let oneway =
            x.flags & edge_flags::ONEWAY != 0 || !edge_has_reverse_incoming(graph, end, oe);
        if oneway && !x.is_ramp() && !x.is_turn_channel() && !(!(30..=330).contains(&deg)) {
            oneway_outbound = true;
        }
    }
    if !oneway_outbound {
        return false;
    }
    if (incoming_left && outgoing_right)
        || (incoming_right && outgoing_left)
        || (outgoing_left && outgoing_right)
    {
        return false;
    }
    true
}

fn is_reverse_of(graph: &Graph, candidate: u32, prev: u32) -> bool {
    let c = &graph.edges[candidate as usize];
    let p = &graph.edges[prev as usize];
    c.way_id == p.way_id && c.from == p.to && c.to == p.from
}

fn consistent_names(graph: &Graph, a: u32, b: u32) -> bool {
    let ta = edge_tokens(graph, a);
    let tb = edge_tokens(graph, b);
    (ta.is_empty() && tb.is_empty()) || !common_base_names(&ta, &tb).is_empty()
}

fn node_ctx(
    graph: &Graph,
    prev_idx: u32,
    curr_idx: u32,
    headings: &HeadingMap,
    suppressed_nodes: &HashSet<usize>,
) -> NodeCtx {
    let prev = &graph.edges[prev_idx as usize];
    let node_idx = prev.to as usize;
    let from_heading = path_end_heading(graph, headings, prev_idx);
    let turn_deg = path_turn_degree(graph, headings, prev_idx, curr_idx);
    let mut xedges = Vec::new();
    if let Some(node) = graph.nodes.get(node_idx) {
        if suppressed_nodes.contains(&node_idx) {
            return NodeCtx {
                node_idx,
                turn_deg,
                xedges,
                counts: XCounts::default(),
                straightest_xdeg: 180,
                straightest_traversable_xdeg: 180,
            };
        }
        for &oe in &node.outgoing {
            if oe == curr_idx || oe == prev_idx || is_reverse_of(graph, oe, prev_idx) {
                continue;
            }
            let e = &graph.edges[oe as usize];
            if e.is_barrier() {
                continue;
            }
            let xdeg = turn_deg_between(from_heading, graph.edge_start_heading(oe));
            let prev_name_consistency = consistent_names(graph, prev_idx, oe);
            let curr_name_consistency = consistent_names(graph, curr_idx, oe);
            xedges.push(XEdge {
                turn_deg: xdeg,
                road_class: e.road_class,
                use_type: e.use_type,
                is_ramp: e.is_ramp(),
                is_turn_channel: e.is_turn_channel(),
                is_ferry: e.is_ferry(),
                traversable_outbound: e.access_forward & fmt::access_mode::AUTO != 0,
                traversable: (e.access_forward | e.access_reverse) & fmt::access_mode::AUTO != 0,
                lane_count: e.lane_count,
                prev_name_consistency,
                curr_name_consistency,
            });
        }
    }
    let mut counts = XCounts::default();
    for x in &xedges {
        if turn_deg > 180 {
            if x.turn_deg > turn_deg || x.turn_deg < 180 {
                counts.right += 1;
                if similar_turn_degree(turn_deg, x.turn_deg, true, 40) {
                    counts.right_similar += 1;
                    if x.traversable_outbound {
                        counts.right_similar_traversable += 1;
                    }
                }
                if x.traversable_outbound {
                    counts.right_traversable += 1;
                }
            } else if x.turn_deg < turn_deg && x.turn_deg > 180 {
                counts.left += 1;
                if similar_turn_degree(turn_deg, x.turn_deg, false, 40) {
                    counts.left_similar += 1;
                    if x.traversable_outbound {
                        counts.left_similar_traversable += 1;
                    }
                }
                if x.traversable_outbound {
                    counts.left_traversable += 1;
                }
            }
        } else if x.turn_deg > turn_deg && x.turn_deg < 180 {
            counts.right += 1;
            if similar_turn_degree(turn_deg, x.turn_deg, true, 40) {
                counts.right_similar += 1;
                if x.traversable_outbound {
                    counts.right_similar_traversable += 1;
                }
            }
            if x.traversable_outbound {
                counts.right_traversable += 1;
            }
        } else if x.turn_deg < turn_deg || x.turn_deg > 180 {
            counts.left += 1;
            if similar_turn_degree(turn_deg, x.turn_deg, false, 40) {
                counts.left_similar += 1;
                if x.traversable_outbound {
                    counts.left_similar_traversable += 1;
                }
            }
            if x.traversable_outbound {
                counts.left_traversable += 1;
            }
        }
    }
    let mut straightest_xdeg = 180;
    let mut best = 180;
    let mut straightest_traversable_xdeg = 180;
    let mut best_traversable = 180;
    for x in &xedges {
        let d = straight_delta(x.turn_deg);
        if d < best {
            best = d;
            straightest_xdeg = x.turn_deg;
        }
        if x.traversable_outbound && d < best_traversable {
            best_traversable = d;
            straightest_traversable_xdeg = x.turn_deg;
        }
    }
    NodeCtx {
        node_idx,
        turn_deg,
        xedges,
        counts,
        straightest_xdeg,
        straightest_traversable_xdeg,
    }
}

fn has_specified_turn_xedge(ctx: &NodeCtx, target: u8) -> bool {
    ctx.xedges
        .iter()
        .any(|x| x.traversable_outbound && turn_type_from_degree(x.turn_deg) == target)
}

fn has_forward_sig_xedge(ctx: &NodeCtx, path_rc: u8) -> bool {
    ctx.xedges.iter().any(|x| {
        x.traversable_outbound
            && is_forward(x.turn_deg)
            && (x.road_class as i32 - path_rc as i32) <= 2
    })
}

fn has_traversable_xedge(ctx: &NodeCtx) -> bool {
    ctx.xedges.iter().any(|x| x.traversable_outbound)
}

fn has_road_fork_xedge(ctx: &NodeCtx, allow_service: bool) -> bool {
    ctx.xedges.iter().any(|x| {
        x.traversable_outbound
            && is_fork_forward(x.turn_deg)
            && !x.is_ramp
            && !x.is_turn_channel
            && !x.is_ferry
            && (allow_service || x.road_class != road_class::SERVICE_OTHER)
            && x.prev_name_consistency
    })
}

fn deceleration_lane_length_range(speed_kph: f32) -> (f32, f32) {
    let length = if speed_kph < 80.0 {
        0.1
    } else {
        0.00141994 * speed_kph + 0.03509388
    };
    let tol = length * 0.35;
    (length - tol, length + tol)
}

fn has_lane_bifurcation(
    graph: &Graph,
    steps: &[PathStep],
    step_i: usize,
    prev_idx: u32,
    curr_idx: u32,
    x: &XEdge,
) -> bool {
    let prev = &graph.edges[prev_idx as usize];
    let curr = &graph.edges[curr_idx as usize];
    let prev_lanes = prev.lane_count as u32;
    let curr_lanes = curr.lane_count as u32;
    let x_lanes = x.lane_count as u32;
    if curr_lanes > 1 && prev_lanes == curr_lanes + 1 && x.is_ramp {
        let orig_prev_lanes = prev_lanes;
        let (min_len, max_len) = deceleration_lane_length_range(prev.speed_kph as f32);
        let mut agg = prev.length_m as f32 / 1000.0;
        let mut delta = 1usize;
        loop {
            delta += 1;
            if step_i < delta {
                agg = 0.0;
                break;
            }
            let step = &steps[step_i - delta];
            let e = &graph.edges[step.edge_idx as usize];
            if (e.lane_count as u32) < orig_prev_lanes {
                break;
            }
            agg += e.length_m as f32 / 1000.0;
            if agg > max_len {
                break;
            }
        }
        if agg < max_len && agg > min_len {
            return false;
        }
    }
    let post_split_min = prev_lanes.div_ceil(2);
    if prev_lanes == 2 && curr_lanes == 1 && x_lanes == 1 {
        return true;
    }
    prev_lanes > 2 && curr_lanes == post_split_min && x_lanes == post_split_min
}

fn has_only_forward_roadclass_xedges(ctx: &NodeCtx, path_rc: u8) -> bool {
    if ctx.xedges.is_empty() {
        return false;
    }
    ctx.xedges.iter().all(|x| {
        x.traversable_outbound
            && !x.is_ramp
            && !x.is_turn_channel
            && !x.is_ferry
            && path_rc >= x.road_class
            && is_fork_forward(x.turn_deg)
    })
}

fn is_fork(
    graph: &Graph,
    ctx: &NodeCtx,
    steps: &[PathStep],
    step_i: usize,
    prev_idx: u32,
    curr_idx: u32,
) -> bool {
    if ctx.xedges.is_empty() || ctx.xedges.len() > 2 {
        return false;
    }
    let node = &graph.nodes[ctx.node_idx];
    let prev = &graph.edges[prev_idx as usize];
    let curr = &graph.edges[curr_idx as usize];
    let turn_deg = ctx.turn_deg;

    if node.flags & node_flags::FORK != 0
        && is_wider_forward(turn_deg)
        && ctx
            .xedges
            .iter()
            .any(|x| is_wider_forward(x.turn_deg) && x.traversable_outbound)
    {
        if node.is_motorway_junction()
            && curr.road_class != road_class::SERVICE_OTHER
            && ctx
                .xedges
                .iter()
                .any(|x| x.road_class == road_class::SERVICE_OTHER)
        {
            return false;
        }
        let has_similar =
            ctx.counts.left_similar_traversable > 0 || ctx.counts.right_similar_traversable > 0;
        let has_trav = ctx.counts.left_traversable > 0 || ctx.counts.right_traversable > 0;
        let straight_rev =
            ctx.straightest_traversable_xdeg > 124 && ctx.straightest_traversable_xdeg < 236;
        if has_similar
            || (has_trav && curr.is_ramp() && !straight_rev)
            || (is_fork_forward(turn_deg)
                && has_only_forward_roadclass_xedges(ctx, prev.road_class))
        {
            return true;
        }
    } else if is_highway(prev)
        && is_highway(curr)
        && is_wider_forward(turn_deg)
        && ctx.xedges.iter().any(|x| {
            x.traversable_outbound
                && is_wider_forward(x.turn_deg)
                && x.road_class == road_class::MOTORWAY
                && !x.is_ramp
                && !x.is_turn_channel
        })
    {
        return true;
    }
    // Road split where the path edge is fork-forward and every branch is forward.
    let no_links = !prev.is_ramp()
        && !prev.is_turn_channel()
        && !prev.is_ferry()
        && !curr.is_ramp()
        && !curr.is_turn_channel()
        && !curr.is_ferry();
    if no_links
        && prev.road_class >= curr.road_class
        && is_fork_forward(turn_deg)
        && has_only_forward_roadclass_xedges(ctx, prev.road_class)
    {
        return true;
    }
    if no_links
        && is_fork_forward(turn_deg)
        && has_road_fork_xedge(
            ctx,
            prev.road_class == road_class::SERVICE_OTHER
                || curr.road_class == road_class::SERVICE_OTHER,
        )
    {
        return true;
    }
    if ctx.xedges.len() == 1 {
        let x = &ctx.xedges[0];
        let x_highway = x.road_class == road_class::MOTORWAY && !x.is_ramp && !x.is_turn_channel;
        if is_highway(prev)
            && ((is_highway(curr) && x.is_ramp) || (x_highway && curr.is_ramp()))
            && has_lane_bifurcation(graph, steps, step_i, prev_idx, curr_idx, x)
            && is_fork_forward(turn_deg)
            && is_fork_forward(x.turn_deg)
        {
            return true;
        }
    }
    false
}

fn is_tee(graph: &Graph, ctx: &NodeCtx, prev_idx: u32, cur_names: &[NameTok]) -> bool {
    if ctx.xedges.len() != 1 {
        return false;
    }
    let prev_tokens = edge_tokens(graph, prev_idx);
    let has_common = !common_base_names(&prev_tokens, cur_names).is_empty();
    let x = ctx.xedges[0];
    if !x.traversable {
        return false;
    }
    if has_common
        && !ctx
            .xedges
            .iter()
            .any(|e| e.traversable_outbound && e.use_type != use_type::TRACK)
    {
        return false;
    }
    let pt = turn_type_from_degree(ctx.turn_deg);
    let xt = turn_type_from_degree(x.turn_deg);
    (pt == turn_type::RIGHT && xt == turn_type::LEFT)
        || (pt == turn_type::LEFT && xt == turn_type::RIGHT)
}

fn is_intersecting_forward_edge(
    graph: &Graph,
    ctx: &NodeCtx,
    prev_idx: u32,
    curr_idx: u32,
) -> bool {
    if ctx.xedges.is_empty()
        || graph.nodes[ctx.node_idx].flags & node_flags::FORK != 0
        || graph.nodes[ctx.node_idx].is_motorway_junction()
    {
        return false;
    }
    let prev = &graph.edges[prev_idx as usize];
    let curr = &graph.edges[curr_idx as usize];
    if is_highway(prev) && is_highway(curr) {
        return false;
    }
    if !is_forward(ctx.turn_deg)
        && ctx.xedges.iter().any(|x| {
            x.traversable_outbound && is_forward(x.turn_deg) && x.use_type != use_type::TRACK
        })
    {
        return true;
    }
    if is_forward(ctx.turn_deg)
        && has_forward_sig_xedge(ctx, prev.road_class)
        && !is_straightest(ctx.turn_deg, ctx.straightest_traversable_xdeg)
    {
        return true;
    }
    false
}

fn include_unnamed_prev_edge(ctx: &NodeCtx) -> bool {
    if ctx.xedges.is_empty() {
        return true;
    }
    is_straightest(ctx.turn_deg, ctx.straightest_xdeg)
}

#[allow(clippy::too_many_arguments)]
fn adjust_relative_direction(
    _graph: &Graph,
    ctx: &NodeCtx,
    _prev_idx: u32,
    _curr_idx: u32,
    turn_deg: u32,
    base: RelDir,
    fork: bool,
    turn_channel: bool,
) -> RelDir {
    let c = ctx.counts;
    let mut rel = base;
    if base == RelDir::KeepStraight {
        if c.right_similar_traversable == 0 && c.left_similar_traversable > 0 {
            rel = RelDir::KeepRight;
        } else if c.right_similar_traversable > 0 && c.left_similar_traversable == 0 {
            rel = RelDir::KeepLeft;
        } else if c.left_similar_traversable == 0
            && c.left_traversable > 0
            && c.right_traversable == 0
            && (!is_straightest(turn_deg, ctx.straightest_traversable_xdeg)
                || (turn_channel && turn_type_from_degree(turn_deg) != turn_type::STRAIGHT)
                || fork)
        {
            rel = RelDir::KeepRight;
        } else if c.right_similar_traversable == 0
            && c.right_traversable > 0
            && c.left_traversable == 0
            && (!is_straightest(turn_deg, ctx.straightest_traversable_xdeg)
                || (turn_channel && turn_type_from_degree(turn_deg) != turn_type::STRAIGHT)
                || fork)
        {
            rel = RelDir::KeepLeft;
        }
    } else if base == RelDir::Left
        && turn_type_from_degree(turn_deg) == turn_type::SLIGHT_LEFT
        && has_specified_turn_xedge(ctx, turn_type::LEFT)
    {
        rel = RelDir::KeepLeft;
    } else if base == RelDir::Right
        && turn_type_from_degree(turn_deg) == turn_type::SLIGHT_RIGHT
        && has_specified_turn_xedge(ctx, turn_type::RIGHT)
    {
        rel = RelDir::KeepRight;
    }
    rel
}

fn right_delta(deg: u32) -> u32 {
    if deg < 90 {
        90 - deg
    } else if deg > 270 {
        360 - deg + 90
    } else {
        deg - 90
    }
}

fn left_delta(deg: u32) -> u32 {
    if deg < 90 {
        90 + deg
    } else {
        deg.abs_diff(270)
    }
}

fn right_most_turn_degree(ctx: &NodeCtx, turn_deg: u32) -> u32 {
    let mut best = turn_deg;
    let mut best_delta = right_delta(turn_deg);
    for x in &ctx.xedges {
        if !x.traversable_outbound {
            continue;
        }
        let d = right_delta(x.turn_deg);
        if d < best_delta {
            best_delta = d;
            best = x.turn_deg;
        }
    }
    best
}

fn left_most_turn_degree(ctx: &NodeCtx, turn_deg: u32) -> u32 {
    let mut best = turn_deg;
    let mut best_delta = left_delta(turn_deg);
    for x in &ctx.xedges {
        if !x.traversable_outbound {
            continue;
        }
        let d = left_delta(x.turn_deg);
        if d < best_delta {
            best_delta = d;
            best = x.turn_deg;
        }
    }
    best
}

fn is_relative_straight(deg: u32) -> bool {
    !(31..=329).contains(&deg)
}

fn has_similar_straight_sig_xedge(
    ctx: &NodeCtx,
    path_turn_degree: u32,
    path_road_class: u8,
) -> bool {
    ctx.xedges.iter().any(|x| {
        x.traversable_outbound
            && is_relative_straight(path_turn_degree)
            && is_relative_straight(x.turn_deg)
            && turn_delta(path_turn_degree, x.turn_deg) <= 30
            && (x.road_class as i32 - path_road_class as i32) <= 2
    })
}

fn has_forward_ramp_xedge(ctx: &NodeCtx) -> bool {
    ctx.xedges
        .iter()
        .any(|x| x.traversable_outbound && is_forward(x.turn_deg) && x.is_ramp)
}

fn has_similar_straight_nonramp_or_samename_ramp_xedge(
    ctx: &NodeCtx,
    path_turn_degree: u32,
) -> bool {
    ctx.xedges.iter().any(|x| {
        x.traversable_outbound
            && is_relative_straight(path_turn_degree)
            && is_relative_straight(x.turn_deg)
            && turn_delta(path_turn_degree, x.turn_deg) <= 30
            && (!x.is_ramp || x.prev_name_consistency)
    })
}

#[allow(clippy::too_many_arguments)]
fn simple_directional_type(
    graph: &Graph,
    ctx: &NodeCtx,
    prev_idx: u32,
    curr_idx: u32,
    turn_deg: u32,
    rel: RelDir,
    internal_left_turn_count: u32,
    internal_right_turn_count: u32,
    seg_len_m: f64,
) -> u32 {
    let node = &graph.nodes[ctx.node_idx];
    let prev = &graph.edges[prev_idx as usize];
    let curr = &graph.edges[curr_idx as usize];
    match turn_type_from_degree(turn_deg) {
        turn_type::STRAIGHT => {
            if curr.is_turn_channel() && rel != RelDir::KeepStraight {
                return if rel == RelDir::KeepRight { 9 } else { 16 };
            }
            if is_highway(curr) && seg_len_m < 600.0 {
                return 8;
            }
            if rel == RelDir::KeepRight
                && has_similar_straight_sig_xedge(ctx, turn_deg, prev.road_class)
            {
                if is_highway(curr) || has_forward_ramp_xedge(ctx) {
                    if has_similar_straight_nonramp_or_samename_ramp_xedge(ctx, turn_deg) {
                        return 23;
                    }
                } else {
                    return 9;
                }
            } else if rel == RelDir::KeepLeft
                && has_similar_straight_sig_xedge(ctx, turn_deg, prev.road_class)
            {
                if is_highway(curr) || has_forward_ramp_xedge(ctx) {
                    if has_similar_straight_nonramp_or_samename_ramp_xedge(ctx, turn_deg) {
                        return 24;
                    }
                } else {
                    return 16;
                }
            }
            8
        }
        turn_type::SLIGHT_RIGHT => {
            let significant = has_forward_sig_xedge(ctx, prev.road_class);
            if rel == RelDir::KeepStraight
                && !significant
                && (ctx.counts.right > 0 || (ctx.counts.right == 0 && ctx.counts.left == 0))
            {
                8
            } else {
                9
            }
        }
        turn_type::RIGHT => {
            if has_traversable_xedge(ctx) {
                let right_most = right_most_turn_degree(ctx, turn_deg);
                if turn_deg == right_most {
                    10
                } else if turn_deg < right_most
                    && !has_specified_turn_xedge(ctx, turn_type::SLIGHT_RIGHT)
                {
                    9
                } else if turn_deg > right_most
                    && !has_specified_turn_xedge(ctx, turn_type::SHARP_RIGHT)
                {
                    11
                } else {
                    10
                }
            } else {
                10
            }
        }
        turn_type::SHARP_RIGHT => 11,
        turn_type::REVERSE => {
            if internal_left_turn_count > internal_right_turn_count {
                13
            } else if internal_right_turn_count > internal_left_turn_count {
                12
            } else if rel == RelDir::KeepLeft {
                13
            } else if rel == RelDir::KeepRight {
                12
            } else if node.drive_on_right() {
                if turn_deg < 180 {
                    12
                } else {
                    13
                }
            } else if turn_deg > 180 {
                13
            } else {
                12
            }
        }
        turn_type::SHARP_LEFT => 14,
        turn_type::LEFT => {
            if has_traversable_xedge(ctx) {
                let left_most = left_most_turn_degree(ctx, turn_deg);
                if turn_deg == left_most {
                    15
                } else if turn_deg > left_most
                    && !has_specified_turn_xedge(ctx, turn_type::SLIGHT_LEFT)
                {
                    16
                } else if turn_deg < left_most
                    && !has_specified_turn_xedge(ctx, turn_type::SHARP_LEFT)
                {
                    14
                } else {
                    15
                }
            } else {
                15
            }
        }
        turn_type::SLIGHT_LEFT => {
            let significant = has_forward_sig_xedge(ctx, prev.road_class);
            if rel == RelDir::KeepStraight
                && !significant
                && (ctx.counts.left > 0 || (ctx.counts.left == 0 && ctx.counts.right == 0))
            {
                8
            } else {
                16
            }
        }
        _ => 15,
    }
}

fn new_seg(
    graph: &Graph,
    step_idx: usize,
    total_steps: usize,
    step: &PathStep,
    names: Vec<NameTok>,
    headings: &HeadingMap,
) -> Seg {
    let e = &graph.edges[step.edge_idx as usize];
    let internal = e.is_internal() && step_idx > 0 && step_idx + 1 < total_steps;
    // Valhalla `UpdateManeuver` does not fill street names for an internal
    // intersection maneuver.
    let names = if internal { Vec::new() } else { names };
    let mut signs = Signs::default();
    let edge_signs = graph.signs_for_edge(step.edge_idx);
    signs.add_exit_signs(edge_signs);
    signs.set_guide_signs(edge_signs);
    Seg {
        start: step_idx,
        end: step_idx,
        names,
        begin_names: Vec::new(),
        cross_names: Vec::new(),
        fork: false,
        tee: false,
        intersecting_forward: false,
        forced_type: None,
        roundabout: e.is_roundabout(),
        internal,
        internal_right_turn_count: 0,
        internal_left_turn_count: 0,
        ramp: e.is_ramp(),
        ferry: edge_is_ferry(e),
        turn_channel: e.is_turn_channel(),
        collapsed_merge: false,
        collapsed_small_end_ramp_fork: false,
        obvious: false,
        code: 0,
        rel: RelDir::KeepStraight,
        base_rel: RelDir::KeepStraight,
        turn_deg: 0,
        stay_on: false,
        begin_heading: path_begin_heading(graph, headings, step.edge_idx),
        length_m: step.distance_m,
        time_s: step.time,
        roundabout_exit_count: None,
        roundabout_exit_names: Vec::new(),
        roundabout_exit_begin_names: Vec::new(),
        roundabout_exit_signs: Signs::default(),
        signs,
        drive_on_right: graph.nodes[e.from as usize].drive_on_right(),
    }
}

fn update_internal_turn_count(
    graph: &Graph,
    steps: &[PathStep],
    headings: &HeadingMap,
    step_idx: usize,
    seg: &mut Seg,
) {
    if step_idx == 0 {
        return;
    }
    let deg = path_turn_degree(
        graph,
        headings,
        steps[step_idx - 1].edge_idx,
        steps[step_idx].edge_idx,
    );
    match base_rel(deg) {
        RelDir::Right => seg.internal_right_turn_count += 1,
        RelDir::Left => seg.internal_left_turn_count += 1,
        _ => {}
    }
}

fn internal_usable_name(
    graph: &Graph,
    steps: &[PathStep],
    step_tokens: &[Vec<NameTok>],
    headings: &HeadingMap,
    edge_step: usize,
) -> Option<Vec<NameTok>> {
    if edge_step == 0 || edge_step >= steps.len() {
        return None;
    }
    let edge = &graph.edges[steps[edge_step].edge_idx as usize];
    let deg = path_turn_degree(
        graph,
        headings,
        steps[edge_step - 1].edge_idx,
        steps[edge_step].edge_idx,
    );
    let rel = base_rel(deg);
    let drive_on_right = graph.nodes[edge.from as usize].drive_on_right();
    if (drive_on_right && rel == RelDir::Left) || (!drive_on_right && rel == RelDir::Right) {
        Some(step_tokens[edge_step].clone())
    } else {
        None
    }
}

fn try_include_prev(
    graph: &Graph,
    steps: &[PathStep],
    step_tokens: &[Vec<NameTok>],
    headings: &HeadingMap,
    i: usize,
    cur: &mut Seg,
    suppressed_nodes: &HashSet<usize>,
) -> bool {
    let prev_idx = steps[i - 1].edge_idx;
    let curr_idx = steps[i].edge_idx;
    if prev_idx == curr_idx {
        return true;
    }
    let prev = &graph.edges[prev_idx as usize];
    let curr = &graph.edges[curr_idx as usize];
    let ctx = node_ctx(graph, prev_idx, curr_idx, headings, suppressed_nodes);

    let prev_round = prev.is_roundabout();
    let curr_round = curr.is_roundabout();
    if prev_round != curr_round {
        return false;
    }
    if curr_round {
        return true;
    }
    if is_fork(graph, &ctx, steps, i, prev_idx, curr_idx) {
        cur.fork = true;
        return false;
    }
    let prev_internal = prev.is_internal();
    if prev_internal != cur.internal {
        return false;
    }
    if prev_internal {
        // Valhalla excludes the first edge of the trip from the internal run;
        // when prev is that edge it falls through to the turn-channel checks.
        if i > 1 {
            if let Some(names) = internal_usable_name(graph, steps, step_tokens, headings, i - 1) {
                cur.names = names;
            }
            return true;
        }
    }

    let prev_tc = prev.is_turn_channel();
    let curr_tc = curr.is_turn_channel();
    if prev_tc != curr_tc {
        return false;
    }
    if curr_tc {
        return true;
    }

    if cur.signs.has_exit() {
        return false;
    }

    let prev_ramp = prev.is_ramp();
    let curr_ramp = curr.is_ramp();
    if prev_ramp != curr_ramp {
        return false;
    }
    if curr_ramp {
        return is_forward(ctx.turn_deg);
    }

    let prev_ferry = edge_is_ferry(prev);
    let curr_ferry = edge_is_ferry(curr);
    if prev_ferry != curr_ferry {
        return false;
    }
    if curr_ferry {
        return true;
    }

    if ctx.turn_deg == 180 {
        cur.forced_type = Some(if graph.nodes[ctx.node_idx].drive_on_right() {
            13
        } else {
            12
        });
        return false;
    }

    let prev_oneway = prev.flags & edge_flags::ONEWAY != 0;
    let curr_oneway = curr.flags & edge_flags::ONEWAY != 0;
    let common_names = !common_base_names(&step_tokens[i - 1], &step_tokens[i]).is_empty();
    if prev_oneway
        && curr_oneway
        && common_names
        && ctx.turn_deg > 179
        && ctx.turn_deg < 226
        && ctx.counts.left == 0
    {
        cur.forced_type = Some(13);
        return false;
    }
    if prev_oneway
        && curr_oneway
        && common_names
        && ctx.turn_deg > 134
        && ctx.turn_deg < 181
        && ctx.counts.right == 0
    {
        cur.forced_type = Some(12);
        return false;
    }

    if is_intersecting_forward_edge(graph, &ctx, prev_idx, curr_idx) {
        cur.intersecting_forward = true;
        return false;
    }

    if is_tee(graph, &ctx, prev_idx, cur.names.as_slice()) {
        cur.tee = true;
        return false;
    }

    if !is_straightest(ctx.turn_deg, ctx.straightest_traversable_xdeg)
        && !ctx
            .xedges
            .iter()
            .any(|x| x.traversable_outbound && is_forward(x.turn_deg))
        && ctx
            .xedges
            .iter()
            .any(|x| x.traversable_outbound && x.use_type != use_type::TRACK)
    {
        return false;
    }

    let common = common_base_names(&step_tokens[i - 1], &cur.names);
    if !common.is_empty() {
        cur.names = common;
        return true;
    }

    cur.names.is_empty() && step_tokens[i - 1].is_empty() && include_unnamed_prev_edge(&ctx)
}

fn compute_begin_names(
    graph: &Graph,
    steps: &[PathStep],
    step_tokens: &[Vec<NameTok>],
    seg: &mut Seg,
) {
    let first_idx = steps[seg.start].edge_idx;
    let first_edge = &graph.edges[first_idx as usize];
    if is_highway(first_edge) || first_edge.is_internal() {
        return;
    }
    let first_tokens = &step_tokens[seg.start];
    if first_tokens.len() <= 1 {
        return;
    }
    let common = common_base_names(first_tokens, &seg.names);
    if first_tokens.len() > common.len() {
        seg.begin_names = first_tokens.clone();
    }
}

#[allow(clippy::too_many_arguments)]
fn classify_one(
    graph: &Graph,
    steps: &[PathStep],
    seg: &mut Seg,
    headings: &HeadingMap,
    prev_idx: u32,
    curr_idx: u32,
    adjust_rel: bool,
    suppressed_nodes: &HashSet<usize>,
) {
    let prev = &graph.edges[prev_idx as usize];
    let curr = &graph.edges[curr_idx as usize];
    let ctx = node_ctx(graph, prev_idx, curr_idx, headings, suppressed_nodes);
    if std::env::var_os("NARR_DEBUG").is_some() {
        eprintln!("NODE seg_start={} prev={} curr={} prev_names={:?} curr_names={:?} deg={} xedges={:?} counts={:?} straightest={}/{}", seg.start, prev_idx, curr_idx, names_json(&edge_tokens(graph, prev_idx)), names_json(&edge_tokens(graph, curr_idx)), ctx.turn_deg,
            ctx.xedges.iter().map(|x| (x.turn_deg, x.road_class, x.use_type, x.is_ramp, x.is_turn_channel, x.traversable_outbound, x.traversable, x.lane_count, x.prev_name_consistency, x.curr_name_consistency)).collect::<Vec<_>>(), (ctx.counts.right, ctx.counts.left, ctx.counts.right_similar, ctx.counts.left_similar, ctx.counts.right_traversable, ctx.counts.left_traversable, ctx.counts.right_similar_traversable, ctx.counts.left_similar_traversable), ctx.straightest_xdeg, ctx.straightest_traversable_xdeg);
    }
    let turn_deg = turn_deg_between(
        path_end_heading(graph, headings, prev_idx),
        seg.begin_heading,
    );
    let base = base_rel(turn_deg);
    let rel = if adjust_rel {
        adjust_relative_direction(
            graph,
            &ctx,
            prev_idx,
            curr_idx,
            turn_deg,
            base,
            seg.fork,
            seg.turn_channel,
        )
    } else {
        base
    };
    seg.turn_deg = turn_deg;
    seg.base_rel = base;
    seg.rel = rel;
    seg.drive_on_right = graph.nodes[ctx.node_idx].drive_on_right();

    if let Some(forced) = seg.forced_type {
        seg.code = forced;
    } else if curr.is_roundabout() && !prev.is_roundabout() {
        seg.code = 26;
    } else if prev.is_roundabout() && !curr.is_roundabout() {
        seg.code = 27;
    } else if edge_is_ferry(curr) && !edge_is_ferry(prev) {
        seg.code = 28;
    } else if !edge_is_ferry(curr) && edge_is_ferry(prev) {
        seg.code = 29;
    } else if seg.fork {
        seg.code = match rel {
            RelDir::Right | RelDir::KeepRight => 23,
            RelDir::Left | RelDir::KeepLeft => 24,
            _ => 22,
        };
    } else if seg.ramp {
        let mut ramp_leads_highway = false;
        let mut k = seg.end + 1;
        while k < steps.len() {
            let e = &graph.edges[steps[k].edge_idx as usize];
            if e.is_ramp() || e.is_turn_channel() || e.is_internal() {
                k += 1;
                continue;
            }
            ramp_leads_highway = is_highway(e);
            break;
        }
        let exit_style = is_highway(prev)
            || (!prev.is_ramp()
                && !ramp_leads_highway
                && matches!(rel, RelDir::KeepLeft | RelDir::KeepRight));
        if exit_style {
            seg.code = match rel {
                RelDir::Left | RelDir::KeepLeft => 21,
                RelDir::Right | RelDir::KeepRight => 20,
                _ => {
                    if graph.nodes[ctx.node_idx].drive_on_right() {
                        20
                    } else {
                        21
                    }
                }
            };
        } else {
            seg.code = match rel {
                RelDir::Right | RelDir::KeepRight => 18,
                RelDir::Left | RelDir::KeepLeft => 19,
                RelDir::KeepStraight => 17,
                RelDir::Reverse => {
                    if graph.nodes[ctx.node_idx].drive_on_right() {
                        if turn_deg < 180 {
                            18
                        } else {
                            19
                        }
                    } else if turn_deg > 180 {
                        19
                    } else {
                        18
                    }
                }
            };
        }
    } else if prev.is_ramp() && !curr.is_ramp() {
        let merge_ok = is_highway(curr)
            || ((curr.road_class == road_class::TRUNK || curr.road_class == road_class::PRIMARY)
                && curr.flags & edge_flags::ONEWAY != 0
                && is_forward(turn_deg)
                && ctx.xedges.iter().any(|x| x.curr_name_consistency));
        if merge_ok {
            if ctx.counts.left > 0 && ctx.counts.left_similar == 0 && ctx.counts.right == 0 {
                seg.code = 38;
            } else if ctx.counts.right > 0 && ctx.counts.right_similar == 0 && ctx.counts.left == 0
            {
                seg.code = 37;
            } else {
                seg.code = 25;
            }
        } else {
            seg.code = simple_directional_type(
                graph,
                &ctx,
                prev_idx,
                curr_idx,
                turn_deg,
                rel,
                seg.internal_left_turn_count,
                seg.internal_right_turn_count,
                seg.length_m,
            );
        }
    } else {
        seg.code = simple_directional_type(
            graph,
            &ctx,
            prev_idx,
            curr_idx,
            turn_deg,
            rel,
            seg.internal_left_turn_count,
            seg.internal_right_turn_count,
            seg.length_m,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn classify_segments(
    graph: &Graph,
    steps: &[PathStep],
    step_tokens: &[Vec<NameTok>],
    headings: &HeadingMap,
    segs: &mut [Seg],
    suppressed_nodes: &HashSet<usize>,
) {
    for (idx, seg) in segs.iter_mut().enumerate() {
        compute_begin_names(graph, steps, step_tokens, seg);
        if idx == 0 {
            seg.code = 1;
            seg.rel = RelDir::KeepStraight;
            seg.base_rel = RelDir::KeepStraight;
            continue;
        }
        let prev_idx = steps[seg.start - 1].edge_idx;
        let curr_idx = steps[seg.start].edge_idx;
        classify_one(
            graph,
            steps,
            seg,
            headings,
            prev_idx,
            curr_idx,
            true,
            suppressed_nodes,
        );
    }
}

fn merge_next_into_curr(segs: &mut Vec<Seg>, i: usize) {
    let next = segs.remove(i + 1);
    let curr = &mut segs[i];
    curr.end = next.end;
    curr.length_m += next.length_m;
    curr.time_s += next.time_s;
    curr.roundabout |= next.roundabout;
    curr.ramp |= next.ramp;
    curr.ferry |= next.ferry;
    curr.turn_channel |= next.turn_channel;
    curr.obvious |= next.obvious;
    if curr.cross_names.is_empty() && !next.cross_names.is_empty() {
        curr.cross_names = next.cross_names;
    }
}

fn try_combine_internal(
    graph: &Graph,
    steps: &[PathStep],
    headings: &HeadingMap,
    segs: &mut Vec<Seg>,
    curr_idx: usize,
    _suppressed_nodes: &HashSet<usize>,
) -> bool {
    if curr_idx == 0 || curr_idx + 1 >= segs.len() {
        return false;
    }
    let prev_i = curr_idx - 1;
    let next_i = curr_idx + 1;
    {
        let prev = &segs[prev_i];
        let curr = &segs[curr_idx];
        let next = &segs[next_i];
        if prev.roundabout
            || curr.roundabout
            || next.roundabout
            || curr.ramp
            || curr.ferry
            || curr.internal
            || curr.length_m > 32.0
        {
            return false;
        }
        if !has_similar_names(prev, next) {
            return false;
        }
        let curr_left = base_rel(curr.turn_deg) == RelDir::Left;
        let curr_right = base_rel(curr.turn_deg) == RelDir::Right;
        let next_left = base_rel(next.turn_deg) == RelDir::Left;
        let next_right = base_rel(next.turn_deg) == RelDir::Right;
        if !((curr_left && next_left) || (curr_right && next_right)) {
            return false;
        }
        let combined_deg = turn_deg_between(
            path_end_heading(graph, headings, steps[prev.end].edge_idx),
            next.begin_heading,
        );
        if base_rel(combined_deg) != RelDir::Reverse {
            return false;
        }
        let new_type = if curr_left && next_left { 13 } else { 12 };
        let curr = segs.remove(curr_idx);
        let next = &mut segs[curr_idx];
        next.start = curr.start;
        next.length_m += curr.length_m;
        next.time_s += curr.time_s;
        if !curr.names.is_empty() {
            next.cross_names = curr.names;
        }
        next.turn_deg = combined_deg;
        next.base_rel = base_rel(combined_deg);
        next.rel = next.base_rel;
        next.code = new_type;
        true
    }
}

#[allow(clippy::too_many_arguments)]
fn is_next_maneuver_obvious(
    graph: &Graph,
    steps: &[PathStep],
    headings: &HeadingMap,
    segs: &[Seg],
    i: usize,
    suppressed_nodes: &HashSet<usize>,
) -> bool {
    let next_i = i + 1;
    if segs[next_i].code != 8 || segs[next_i].internal {
        return false;
    }
    let next_start = segs[next_i].start;
    if next_start == 0 {
        return false;
    }
    let prev_idx = steps[next_start - 1].edge_idx;
    let curr_idx = steps[next_start].edge_idx;
    let ctx = node_ctx(graph, prev_idx, curr_idx, headings, suppressed_nodes);
    if !ctx.xedges.iter().any(|x| x.traversable) {
        return true;
    }
    if segs[next_i].signs.has_exit_number() {
        return false;
    }
    if segs[i].ramp && segs[i].fork && !segs[i].obvious {
        if segs[i].code == 22 {
            return true;
        }
        if segs[i].code == 24 && ctx.counts.left == 0 {
            return true;
        }
        if segs[i].code == 23 && ctx.counts.right == 0 {
            return true;
        }
        return false;
    }
    if segs[next_i].length_m < 600.0 && (next_i + 1 >= segs.len() || segs[next_i + 1].code != 8) {
        return true;
    }
    if graph.nodes[ctx.node_idx].is_motorway_junction() {
        return false;
    }
    let has_same_name_ramp = ctx.xedges.iter().any(|x| {
        (x.prev_name_consistency || x.curr_name_consistency)
            && x.traversable
            && x.is_ramp
            && !(x.turn_deg > 124 && x.turn_deg < 236)
    });
    !has_same_name_ramp
}

fn try_combine_pair(
    graph: &Graph,
    steps: &[PathStep],
    step_tokens: &[Vec<NameTok>],
    headings: &HeadingMap,
    segs: &mut Vec<Seg>,
    i: usize,
    suppressed_nodes: &HashSet<usize>,
) -> bool {
    if i + 1 >= segs.len() {
        return false;
    }
    let next_i = i + 1;
    if segs[next_i].fork || segs[next_i].tee {
        return false;
    }
    if segs[i].ferry || segs[next_i].ferry {
        return false;
    }

    // Collapse an internal-intersection maneuver into the following maneuver,
    // recomputing the turn across the swallowed internal edges. Valhalla marks
    // maneuvers internal only for edges strictly between the first and last.
    let step_idx = segs[i].start;
    let single_edge_internal = step_idx > 0
        && step_idx + 1 < steps.len()
        && segs[i].start == segs[i].end
        && is_inferred_internal_edge(graph, steps[step_idx].edge_idx);
    if segs[i].internal || single_edge_internal {
        let prev_end_step = if i > 0 { Some(segs[i - 1].end) } else { None };
        let internal_start = segs[i].start;
        let internal_edges = segs[i].end - segs[i].start + 1;
        let internal_names = segs[i].names.clone();
        let internal_len = segs[i].length_m;
        let internal_time = segs[i].time_s;
        let internal_right_turn_count = segs[i].internal_right_turn_count;
        let internal_left_turn_count = segs[i].internal_left_turn_count;
        let next_orig_start = segs[next_i].start;
        let prev_idx = match prev_end_step {
            Some(e) => steps[e].edge_idx,
            None => steps[next_orig_start - 1].edge_idx,
        };
        let curr_idx = steps[internal_start].edge_idx;
        segs.remove(i);
        let next = &mut segs[i];
        next.start = internal_start;
        next.length_m += internal_len;
        next.time_s += internal_time;
        next.internal_right_turn_count = internal_right_turn_count;
        next.internal_left_turn_count = internal_left_turn_count;
        next.forced_type = None;
        if !internal_names.is_empty() && (internal_edges == 1 || internal_edges == 3) {
            next.cross_names = internal_names;
        }
        classify_one(
            graph,
            steps,
            next,
            headings,
            prev_idx,
            curr_idx,
            false,
            suppressed_nodes,
        );
        return true;
    }

    let next_start = segs[next_i].start;
    let next_edge = &graph.edges[steps[next_start].edge_idx as usize];

    // Turn-channel maneuver combine with the following maneuver.
    if segs[i].turn_channel && !segs[next_i].roundabout {
        let prev_idx = if segs[i].start > 0 {
            Some(steps[segs[i].start - 1].edge_idx)
        } else {
            None
        };
        let next_first = steps[next_start].edge_idx;
        let combined_deg = if let Some(p) = prev_idx {
            path_turn_degree(graph, headings, p, next_first)
        } else {
            segs[next_i].turn_deg
        };
        let turn_channel_len = segs[i].length_m;
        let new_tt = turn_type_from_degree(combined_deg);
        let rel_ok = match segs[i].rel {
            RelDir::KeepRight | RelDir::Right => {
                segs[next_i].rel != RelDir::Left
                    && matches!(
                        new_tt,
                        turn_type::SLIGHT_RIGHT
                            | turn_type::RIGHT
                            | turn_type::SHARP_RIGHT
                            | turn_type::REVERSE
                            | turn_type::STRAIGHT
                    )
            }
            RelDir::KeepLeft | RelDir::Left => {
                segs[next_i].rel != RelDir::Right
                    && matches!(
                        new_tt,
                        turn_type::SLIGHT_LEFT
                            | turn_type::LEFT
                            | turn_type::SHARP_LEFT
                            | turn_type::REVERSE
                            | turn_type::STRAIGHT
                    )
            }
            _ => segs[i].rel == RelDir::KeepStraight && new_tt == turn_type::STRAIGHT,
        };
        let tc_end_edge = steps[segs[i].end].edge_idx;
        let ctx = node_ctx(graph, tc_end_edge, next_first, headings, suppressed_nodes);
        let forward_xedge = ctx
            .xedges
            .iter()
            .any(|x| x.traversable_outbound && is_forward(x.turn_deg));
        let post_deg = ctx.turn_deg;
        let in_tc_range = post_deg >= 290 || post_deg <= 70;
        if rel_ok
            && turn_channel_len <= 200.0
            && !forward_xedge
            && (in_tc_range || turn_channel_len < 36.0)
        {
            let curr = segs.remove(i);
            let next = &mut segs[i];
            next.start = curr.start;
            next.length_m += curr.length_m;
            next.time_s += curr.time_s;
            if curr.signs.has_signs() && !next.signs.has_signs() {
                next.signs = curr.signs.clone();
            }
            next.forced_type = None;
            let prev_edge = if next.start > 0 {
                Some(steps[next.start - 1].edge_idx)
            } else {
                None
            };
            if let Some(p) = prev_edge {
                classify_one(
                    graph,
                    steps,
                    next,
                    headings,
                    p,
                    steps[next.start].edge_idx,
                    true,
                    suppressed_nodes,
                );
            }
            return true;
        }
    }

    if segs[next_i].intersecting_forward {
        return false;
    }

    // Same-name straight maneuver combine.
    let common = common_base_names(&segs[i].names, &segs[next_i].names);
    if segs[next_i].rel == RelDir::KeepStraight
        && !next_edge.is_turn_channel()
        && !segs[next_i].internal
        && !segs[i].ramp
        && !segs[next_i].ramp
        && !segs[i].roundabout
        && !segs[next_i].roundabout
        && !common.is_empty()
    {
        if segs[i].begin_names.is_empty() && segs[i].names.len() > common.len() {
            segs[i].begin_names = segs[i].names.clone();
        }
        segs[i].names = common;
        merge_next_into_curr(segs, i);
        return true;
    }

    // Unnamed straight maneuver combine.
    if segs[next_i].rel == RelDir::KeepStraight
        && !next_edge.is_turn_channel()
        && !segs[next_i].internal
        && segs[i].names.is_empty()
        && segs[next_i].names.is_empty()
        && !segs[i].ramp
        && !segs[next_i].ramp
        && !segs[i].roundabout
        && !segs[next_i].roundabout
    {
        merge_next_into_curr(segs, i);
        return true;
    }

    // Ramp maneuvers combine when they lead forward without an alternative.
    if segs[i].ramp
        && segs[next_i].ramp
        && !segs[next_i].fork
        && !segs[i].internal
        && !segs[next_i].internal
    {
        let prev_idx = steps[next_start - 1].edge_idx;
        let curr_idx = steps[next_start].edge_idx;
        let ctx = node_ctx(graph, prev_idx, curr_idx, headings, suppressed_nodes);
        let straight_rev =
            ctx.straightest_traversable_xdeg > 124 && ctx.straightest_traversable_xdeg < 236;
        if !has_traversable_xedge(&ctx) || straight_rev || segs[next_i].code == 17 {
            merge_next_into_curr(segs, i);
            return true;
        }
    }

    // Continue maneuvers are obvious and fold into the preceding maneuver.
    // An internal maneuver keeps type kNone until after Combine in Valhalla.
    if is_next_maneuver_obvious(graph, steps, headings, segs, i, suppressed_nodes) {
        if segs[i].names.is_empty() && !segs[next_i].names.is_empty() {
            segs[i].names = segs[next_i].names.clone();
        }
        segs[i].obvious = true;
        segs[i].turn_channel = false;
        merge_next_into_curr(segs, i);
        return true;
    }

    // Valhalla: a short non-internal left/right turn folds into a following
    // ramp-straight maneuver (`PossibleUnspecifiedInternalManeuver`).
    if i > 0
        && i + 1 < segs.len()
        && !segs[i].internal
        && !segs[i - 1].roundabout
        && !segs[i].roundabout
        && !segs[i + 1].roundabout
        && segs[i].length_m <= 32.0
        && !matches!(segs[i].code, 1..=3)
        && matches!(base_rel(segs[i].turn_deg), RelDir::Left | RelDir::Right)
        && segs[i + 1].code == 17
    {
        let internal_start = segs[i].start;
        let names = segs[i].names.clone();
        let len = segs[i].length_m;
        let time = segs[i].time_s;
        let prev_idx = steps[segs[i - 1].end].edge_idx;
        let curr_idx = steps[internal_start].edge_idx;
        segs.remove(i);
        let next = &mut segs[i];
        next.start = internal_start;
        next.length_m += len;
        next.time_s += time;
        if !names.is_empty() {
            next.cross_names = names;
        }
        classify_one(
            graph,
            steps,
            next,
            headings,
            prev_idx,
            curr_idx,
            false,
            suppressed_nodes,
        );
        return true;
    }

    let _ = step_tokens;
    false
}

fn dbg_segs(tag: &str, segs: &[Seg]) {
    if std::env::var_os("NARR_DEBUG").is_none() {
        return;
    }
    eprintln!("=== {} segs={}", tag, segs.len());
    for (i, s) in segs.iter().enumerate() {
        eprintln!(
            "  [{}] steps={}..{} code={} rel={:?} base={:?} deg={} fork={} tee={} stay={} ramp={} int={} names={:?} begin={:?} cross={:?} signs: ex_b={:?} ex_t={:?} ex_n={:?} ex_num={:?} gb={:?} gt={:?} jn={:?}",
            i, s.start, s.end, s.code, s.rel, s.base_rel, s.turn_deg, s.fork, s.tee, s.stay_on, s.ramp, s.internal,
            names_json(&s.names), names_json(&s.begin_names), names_json(&s.cross_names),
            s.signs.exit_branch.iter().map(|x| (&x.text, x.consecutive_count)).collect::<Vec<_>>(),
            s.signs.exit_toward.iter().map(|x| (&x.text, x.consecutive_count)).collect::<Vec<_>>(),
            s.signs.exit_name.iter().map(|x| (&x.text, x.consecutive_count)).collect::<Vec<_>>(),
            s.signs.exit_numbers.iter().map(|x| (&x.text, x.consecutive_count)).collect::<Vec<_>>(),
            s.signs.guide_branch.iter().map(|x| (&x.text, x.consecutive_count)).collect::<Vec<_>>(),
            s.signs.guide_toward.iter().map(|x| (&x.text, x.consecutive_count)).collect::<Vec<_>>(),
            s.signs.junction_names.iter().map(|x| (&x.text, x.consecutive_count)).collect::<Vec<_>>(),
        );
    }
}

fn combine_segments(
    graph: &Graph,
    steps: &[PathStep],
    step_tokens: &[Vec<NameTok>],
    headings: &HeadingMap,
    segs: &mut Vec<Seg>,
    suppressed_nodes: &HashSet<usize>,
) {
    loop {
        let mut changed = false;
        let mut i = 0;
        while i < segs.len() {
            if try_combine_internal(graph, steps, headings, segs, i, suppressed_nodes) {
                changed = true;
                continue;
            }
            if try_combine_pair(
                graph,
                steps,
                step_tokens,
                headings,
                segs,
                i,
                suppressed_nodes,
            ) {
                changed = true;
                continue;
            }
            i += 1;
        }
        if !changed {
            break;
        }
    }
    // Valhalla drops a tiny unnamed fork immediately before the destination.
    if segs.len() >= 2 {
        let n = segs.len();
        let last = &segs[n - 1];
        if matches!(last.code, 22..=24)
            && last.length_m <= 25.0
            && last.names.is_empty()
            && last.end + 1 == steps.len()
            && !segs[n - 2].roundabout
        {
            merge_next_into_curr(segs, n - 2);
        }
    }
}

/// Valhalla `TripLegBuilder` skips intersecting-edge collection at inner nodes
/// of recovered shortcuts, so Odin sees those path nodes as bare edge joins.
fn shortcut_suppressed_nodes(_graph: &Graph, steps: &[PathStep]) -> HashSet<usize> {
    steps
        .iter()
        .filter(|step| step.shortcut_inner)
        .map(|step| {
            let e = &_graph.edges[step.edge_idx as usize];
            e.from as usize
        })
        .collect()
}

/// Valhalla `CountAndSortSigns`: ranks consecutive identical signs after `Combine`.
fn count_and_sort_signs(segs: &mut [Seg]) {
    if segs.len() < 2 {
        return;
    }
    for i in (0..segs.len() - 1).rev() {
        let (left, right) = segs.split_at_mut(i + 1);
        let prev = &mut left[i];
        let curr = &mut right[0];
        if prev.signs.has_exit_branch() && !curr.signs.has_exit() && !curr.names.is_empty() {
            for sign in prev.signs.exit_branch.iter_mut() {
                if curr.names.iter().any(|n| n.text == sign.text) {
                    sign.consecutive_count += 1;
                }
            }
            signs_sort(&mut prev.signs.exit_branch);
        } else if prev.signs.has_guide_branch() && !curr.signs.has_guide() && !curr.names.is_empty()
        {
            for sign in prev.signs.guide_branch.iter_mut() {
                if curr.names.iter().any(|n| n.text == sign.text) {
                    sign.consecutive_count += 1;
                }
            }
            signs_sort(&mut prev.signs.guide_branch);
        } else if prev.signs.has_signs() && curr.signs.has_signs() {
            signs_count_and_sort(&mut prev.signs.exit_numbers, &mut curr.signs.exit_numbers);
            signs_count_and_sort(&mut prev.signs.exit_branch, &mut curr.signs.exit_branch);
            signs_count_and_sort(&mut prev.signs.exit_toward, &mut curr.signs.exit_toward);
            signs_count_and_sort(&mut prev.signs.exit_name, &mut curr.signs.exit_name);
            signs_count_and_sort(&mut prev.signs.guide_branch, &mut curr.signs.guide_branch);
            signs_count_and_sort(&mut prev.signs.guide_toward, &mut curr.signs.guide_toward);
            signs_count_and_sort(
                &mut prev.signs.junction_names,
                &mut curr.signs.junction_names,
            );
        }
    }
}

fn collapse_small_end_ramp_fork(segs: &mut Vec<Seg>) {
    let mut i = 0;
    while i + 2 < segs.len() {
        let curr = &segs[i + 1];
        let next = &segs[i + 2];
        let same_dir = (curr.code == 23 && matches!(next.code, 9..=11))
            || (curr.code == 24 && matches!(next.code, 14..=16));
        if !segs[i].collapsed_small_end_ramp_fork
            && segs[i].ramp
            && curr.ramp
            && !next.ramp
            && curr.length_m <= 125.0
            && same_dir
        {
            let merged = i;
            merge_next_into_curr(segs, merged);
            segs[merged].collapsed_small_end_ramp_fork = true;
        } else {
            i += 1;
        }
    }
}

fn collapse_merge_maneuvers(segs: &mut Vec<Seg>) {
    let mut i = 0;
    while i + 1 < segs.len() {
        if segs[i].ramp && matches!(segs[i + 1].code, 25 | 37 | 38) && !segs[i].collapsed_merge {
            if segs[i].stay_on && !has_same_names(&segs[i + 1], &segs[i]) {
                segs[i].stay_on = false;
            }
            if !segs[i + 1].names.is_empty() {
                segs[i].names = segs[i + 1].names.clone();
            }
            if !segs[i].signs.has_signs() {
                if segs[i + 1].signs.has_guide_branch() {
                    segs[i].signs.guide_branch = segs[i + 1].signs.guide_branch.clone();
                }
                if segs[i + 1].signs.has_guide_toward() {
                    segs[i].signs.guide_toward = segs[i + 1].signs.guide_toward.clone();
                }
            }
            merge_next_into_curr(segs, i);
            segs[i].collapsed_merge = true;
        } else {
            i += 1;
        }
    }
}

fn enhance_signless_interchanges(segs: &mut [Seg]) {
    for i in 1..segs.len().saturating_sub(1) {
        let (prev, rest) = segs.split_at_mut(i);
        let (curr, tail) = rest.split_at_mut(1);
        let prev = &prev[i - 1];
        let curr = &mut curr[0];
        let next = &tail[0];
        if (curr.ramp || (curr.fork && curr.names.is_empty()))
            && !curr.signs.has_exit()
            && !(prev.ramp || prev.fork)
            && matches!(next.code, 25 | 37 | 38)
            && !next.names.is_empty()
        {
            curr.signs.exit_branch.push(SignItem::new(
                next.names[0].text.clone(),
                next.names[0].is_ref,
            ));
        }
    }
}

fn process_roundabouts(
    graph: &Graph,
    steps: &[PathStep],
    headings: &HeadingMap,
    segs: &mut [Seg],
    suppressed_nodes: &HashSet<usize>,
) {
    for i in 0..segs.len() {
        if segs[i].code != 26 {
            continue;
        }
        let non_route: Vec<NameTok> = segs[i]
            .names
            .iter()
            .filter(|n| !n.is_ref)
            .cloned()
            .collect();
        let prev_common = if i > 0 {
            !common_base_names(&non_route, &segs[i - 1].names).is_empty()
        } else {
            false
        };
        let next_common = if i + 1 < segs.len() {
            !common_base_names(&non_route, &segs[i + 1].names).is_empty()
        } else {
            false
        };
        segs[i].names.clear();
        segs[i].begin_names.clear();
        if !non_route.is_empty() && !prev_common && !next_common {
            segs[i].names = non_route;
        }
        if i + 1 < segs.len() && segs[i + 1].code == 27 {
            if !segs[i + 1].begin_names.is_empty() {
                if segs[i + 1].obvious {
                    segs[i].roundabout_exit_names = segs[i + 1].begin_names.clone();
                } else {
                    segs[i].roundabout_exit_begin_names = segs[i + 1].begin_names.clone();
                    segs[i].roundabout_exit_names = segs[i + 1].names.clone();
                }
            } else {
                segs[i].roundabout_exit_names = segs[i + 1].names.clone();
            }
            if segs[i + 1].signs.has_signs() {
                segs[i].roundabout_exit_signs = segs[i + 1].signs.clone();
            }
        }
        // Valhalla starts at 1 and adds right/left traversable-outbound
        // intersecting exits at each traversed roundabout edge's end node.
        let mut count = 1u32;
        let drive_on_right = segs[i].drive_on_right;
        for step_idx in segs[i].start..=segs[i].end {
            if step_idx + 1 >= steps.len() {
                break;
            }
            let edge_idx = steps[step_idx].edge_idx;
            if !graph.edges[edge_idx as usize].is_roundabout() {
                continue;
            }
            let ctx = node_ctx(
                graph,
                edge_idx,
                steps[step_idx + 1].edge_idx,
                headings,
                suppressed_nodes,
            );
            count += if drive_on_right {
                ctx.counts.right_traversable
            } else {
                ctx.counts.left_traversable
            };
        }
        segs[i].roundabout_exit_count = Some(count);
    }
}

fn set_to_stay_on(segs: &mut [Seg]) {
    for i in 0..segs.len() {
        if i == 0 {
            continue;
        }
        let prev_idx = i - 1;
        let next_names = if i + 1 < segs.len() {
            Some((segs[i + 1].names.clone(), segs[i + 1].names.is_empty()))
        } else {
            None
        };
        match segs[i].code {
            9 | 10 | 11 | 14 | 15 | 16 => {
                if segs[i].begin_names.is_empty() && has_similar_names(&segs[i], &segs[prev_idx]) {
                    segs[i].stay_on = true;
                }
            }
            22..=24 => {
                if has_similar_names(&segs[i], &segs[prev_idx]) {
                    if !segs[i].ramp {
                        segs[i].stay_on = true;
                    } else if let Some((ref next, next_empty)) = next_names {
                        if !next_empty {
                            let next_seg = Seg {
                                names: next.clone(),
                                ..segs[i].clone()
                            };
                            if has_similar_names(&segs[i], &next_seg) {
                                segs[i].stay_on = true;
                            }
                        }
                    }
                }
            }
            12 | 13 if has_same_names(&segs[i], &segs[prev_idx]) => {
                segs[i].stay_on = true;
            }
            _ => {}
        }
    }
}

/// Mirrors Valhalla `UpdateManeuverPlacementForInternalIntersectionTurns`:
/// straight leading internal edges of a turn maneuver belong to the previous
/// maneuver, keeping the turn's geometry anchored at the intersection.
fn update_internal_placement(
    graph: &Graph,
    steps: &[PathStep],
    headings: &HeadingMap,
    segs: &mut [Seg],
) {
    for i in 1..segs.len() {
        if !matches!(segs[i].code, 9..=16 | 18 | 19 | 23 | 24) {
            continue;
        }
        while segs[i].start < segs[i].end {
            let s = segs[i].start;
            let edge_idx = steps[s].edge_idx;
            if !graph.edges[edge_idx as usize].is_internal() {
                break;
            }
            let deg = path_turn_degree(graph, headings, steps[s - 1].edge_idx, edge_idx);
            if !(deg >= 330 || deg <= 30) {
                break;
            }
            let prev = &mut segs[i - 1];
            prev.end = s;
            prev.length_m += steps[s].distance_m;
            prev.time_s += steps[s].time;
            let curr = &mut segs[i];
            curr.start = s + 1;
            curr.length_m -= steps[s].distance_m;
            curr.time_s -= steps[s].time;
        }
    }
}

fn ordinal(n: u32) -> String {
    if (11..=13).contains(&(n % 100)) {
        return format!("{n}th");
    }
    let suffix = match n % 10 {
        1 => "st",
        2 => "nd",
        3 => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

fn drive_start_instruction(cardinal: &str, street: &str, begin: &str) -> String {
    let phrase_id = 4 + u32::from(!street.is_empty()) + u32::from(!begin.is_empty());
    match phrase_id {
        5 => format!("Drive {cardinal} on {street}."),
        6 => format!("Drive {cardinal} on {begin}. Continue on {street}."),
        _ => format!("Drive {cardinal}."),
    }
}

fn turn_verb(code: u32) -> &'static str {
    match code {
        9 | 16 => "Bear",
        10 | 15 => "Turn",
        _ => "Make a sharp",
    }
}

fn build_instruction(seg: &Seg, start_heading: f64, _next_seg: Option<&Seg>) -> String {
    // Valhalla `UpdateObviousManeuverStreetNames` applies to start, turn and
    // exit-roundabout instructions only.
    let use_begin_as_names =
        seg.obvious && !seg.begin_names.is_empty() && matches!(seg.code, 1..=3 | 9..=16 | 27 | 29);
    let names = if use_begin_as_names {
        join_names(&seg.begin_names)
    } else {
        join_names(&seg.names)
    };
    let begin = if use_begin_as_names {
        String::new()
    } else {
        join_names(&seg.begin_names)
    };
    let signs = &seg.signs;
    match seg.code {
        1..=3 | 29 => {
            drive_start_instruction(geo::cardinal_direction(start_heading), &names, &begin)
        }
        4 => "You have arrived at your destination.".to_string(),
        5 => "Your destination is on the right.".to_string(),
        6 => "Your destination is on the left.".to_string(),
        7 => format!("{names} becomes {}.", names),
        8 => {
            if signs.has_guide() {
                format!("Continue toward {}.", signs.guide_string())
            } else if signs.has_junction_name() {
                format!("Continue at {}.", signs.junction_name_string())
            } else if !names.is_empty() {
                format!("Continue on {names}.")
            } else {
                "Continue.".to_string()
            }
        }
        9 | 10 | 11 | 14 | 15 | 16 => {
            let verb = turn_verb(seg.code);
            let dir = if matches!(seg.code, 9..=11) {
                "right"
            } else {
                "left"
            };
            if signs.has_guide() {
                format!("{verb} {dir} toward {}.", signs.guide_string())
            } else if signs.has_junction_name() {
                format!("{verb} {dir} at {}.", signs.junction_name_string())
            } else if seg.stay_on {
                format!("{verb} {dir} to stay on {names}.")
            } else if !begin.is_empty() {
                format!("{verb} {dir} onto {begin}. Continue on {names}.")
            } else if !names.is_empty() {
                format!("{verb} {dir} onto {names}.")
            } else {
                format!("{verb} {dir}.")
            }
        }
        12 | 13 => {
            let dir = if seg.code == 13 { "left" } else { "right" };
            let cross = join_names(&seg.cross_names);
            if signs.has_guide() {
                format!("Make a {dir} U-turn toward {}.", signs.guide_string())
            } else if signs.has_junction_name() {
                format!("Make a {dir} U-turn at {}.", signs.junction_name_string())
            } else {
                let mut phrase_id = 0u32;
                if !names.is_empty() {
                    phrase_id += 1;
                    if seg.stay_on {
                        phrase_id += 1;
                    }
                }
                if !cross.is_empty() {
                    phrase_id += 3;
                }
                match phrase_id {
                    0 => format!("Make a {dir} U-turn."),
                    1 => format!("Make a {dir} U-turn onto {names}."),
                    2 => format!("Make a {dir} U-turn to stay on {names}."),
                    3 => format!("Make a {dir} U-turn at {cross}."),
                    4 => format!("Make a {dir} U-turn at {cross} onto {names}."),
                    _ => format!("Make a {dir} U-turn at {cross} to stay on {names}."),
                }
            }
        }
        17 => {
            let mut phrase_id = 0u32;
            let mut branch = String::new();
            let mut toward = String::new();
            let mut name = String::new();
            if signs.has_exit_branch() {
                phrase_id += 1;
                branch = signs.exit_branch_string();
            }
            if signs.has_exit_toward() {
                phrase_id += 2;
                toward = signs.exit_toward_string();
            }
            if signs.has_exit_name() && !signs.has_exit_branch() && !signs.has_exit_toward() {
                phrase_id += 4;
                name = signs.exit_name_string();
            }
            match phrase_id {
                0 => "Stay straight to take the ramp.".to_string(),
                1 => format!("Stay straight to take the {branch} ramp."),
                2 => format!("Stay straight to take the ramp toward {toward}."),
                3 => format!("Stay straight to take the {branch} ramp toward {toward}."),
                _ => format!("Stay straight to take the {name} ramp."),
            }
        }
        18 | 19 => {
            let dir = if seg.code == 19 { "left" } else { "right" };
            let mut phrase_id = match seg.rel {
                RelDir::Right | RelDir::Left => 5u32,
                RelDir::KeepRight if seg.drive_on_right => 10,
                RelDir::KeepLeft if !seg.drive_on_right => 10,
                _ => 0,
            };
            let mut branch = String::new();
            let mut toward = String::new();
            let mut name = String::new();
            if signs.has_exit_branch() {
                phrase_id += 1;
                branch = signs.exit_branch_string();
            }
            if signs.has_exit_toward() {
                phrase_id += 2;
                toward = signs.exit_toward_string();
            }
            if signs.has_exit_name() && !signs.has_exit_branch() && !signs.has_exit_toward() {
                phrase_id += 4;
                name = signs.exit_name_string();
            }
            match phrase_id {
                0 => format!("Take the ramp on the {dir}."),
                1 => format!("Take the {branch} ramp on the {dir}."),
                2 => format!("Take the ramp on the {dir} toward {toward}."),
                3 => format!("Take the {branch} ramp on the {dir} toward {toward}."),
                4 => format!("Take the {name} ramp on the {dir}."),
                5 => format!("Turn {dir} to take the ramp."),
                6 => format!("Turn {dir} to take the {branch} ramp."),
                7 => format!("Turn {dir} to take the ramp toward {toward}."),
                8 => format!("Turn {dir} to take the {branch} ramp toward {toward}."),
                9 => format!("Turn {dir} to take the {name} ramp."),
                10 => "Take the ramp.".to_string(),
                11 => format!("Take the {branch} ramp."),
                12 => format!("Take the ramp toward {toward}."),
                13 => format!("Take the {branch} ramp toward {toward}."),
                _ => format!("Take the {name} ramp."),
            }
        }
        20 | 21 => {
            let dir = if seg.code == 21 { "left" } else { "right" };
            let mut phrase_id = if (seg.code == 20 && seg.drive_on_right)
                || (seg.code == 21 && !seg.drive_on_right)
            {
                15u32
            } else {
                0
            };
            let mut number = String::new();
            let mut branch = String::new();
            let mut toward = String::new();
            let mut name = String::new();
            if signs.has_exit_number() {
                phrase_id += 1;
                number = signs.exit_number_string();
            }
            if signs.has_exit_branch() {
                phrase_id += 2;
                branch = signs.exit_branch_string();
            }
            if signs.has_exit_toward() {
                phrase_id += 4;
                toward = signs.exit_toward_string();
            }
            if signs.has_exit_name() && !signs.has_exit_number() {
                phrase_id += 8;
                name = signs.exit_name_string();
            }
            match phrase_id {
                0 => format!("Take the exit on the {dir}."),
                1 => format!("Take exit {number} on the {dir}."),
                2 => format!("Take the {branch} exit on the {dir}."),
                3 => format!("Take exit {number} on the {dir} onto {branch}."),
                4 => format!("Take the exit on the {dir} toward {toward}."),
                5 => format!("Take exit {number} on the {dir} toward {toward}."),
                6 => format!("Take the {branch} exit on the {dir} toward {toward}."),
                7 => format!("Take exit {number} on the {dir} onto {branch} toward {toward}."),
                8 => format!("Take the {name} exit on the {dir}."),
                10 => format!("Take the {name} exit on the {dir} onto {branch}."),
                12 => format!("Take the {name} exit on the {dir} toward {toward}."),
                14 => format!("Take the {name} exit on the {dir} onto {branch} toward {toward}."),
                15 => "Take the exit.".to_string(),
                16 => format!("Take exit {number}."),
                17 => format!("Take the {branch} exit."),
                18 => format!("Take exit {number} onto {branch}."),
                19 => format!("Take the exit toward {toward}."),
                20 => format!("Take exit {number} toward {toward}."),
                21 => format!("Take the {branch} exit toward {toward}."),
                22 => format!("Take exit {number} onto {branch} toward {toward}."),
                23 => format!("Take the {name} exit."),
                25 => format!("Take the {name} exit onto {branch}."),
                27 => format!("Take the {name} exit toward {toward}."),
                29 => format!("Take the {name} exit onto {branch} toward {toward}."),
                _ => format!("Take the exit on the {dir}."),
            }
        }
        22..=24 => {
            let dir = match seg.code {
                24 => "left",
                23 => "right",
                _ => "straight",
            };
            if seg.stay_on {
                let mut toward = String::new();
                if signs.has_guide_toward() {
                    toward = signs.guide_toward_string();
                } else if signs.has_exit_toward() {
                    toward = signs.exit_toward_string();
                }
                let mut phrase_id = 0u32;
                let mut number = String::new();
                if signs.has_exit_number() {
                    phrase_id += 1;
                    number = signs.exit_number_string();
                }
                if !toward.is_empty() {
                    phrase_id += 2;
                }
                match phrase_id {
                    0 => format!("Keep {dir} to stay on {names}."),
                    1 => format!("Keep {dir} to take exit {number} to stay on {names}."),
                    2 => format!("Keep {dir} to stay on {names} toward {toward}."),
                    _ => format!(
                        "Keep {dir} to take exit {number} to stay on {names} toward {toward}."
                    ),
                }
            } else {
                let mut street_names = String::new();
                let mut toward = String::new();
                if signs.has_guide() {
                    if signs.has_guide_branch() {
                        street_names = signs.guide_branch_string();
                    }
                    if signs.has_guide_toward() {
                        toward = signs.guide_toward_string();
                    }
                } else {
                    if seg.ramp && signs.has_exit_branch() {
                        street_names = signs.exit_branch_string();
                    } else {
                        street_names = names.clone();
                        if street_names.is_empty() && signs.has_exit_branch() {
                            street_names = signs.exit_branch_string();
                        }
                    }
                    if signs.has_exit_toward() {
                        toward = signs.exit_toward_string();
                    }
                }
                let mut phrase_id = 0u32;
                let mut number = String::new();
                if signs.has_exit_number() {
                    phrase_id += 1;
                    number = signs.exit_number_string();
                }
                if !street_names.is_empty() {
                    phrase_id += 2;
                }
                if !toward.is_empty() {
                    phrase_id += 4;
                }
                match phrase_id {
                    0 => format!("Keep {dir} at the fork."),
                    1 => format!("Keep {dir} to take exit {number}."),
                    2 => format!("Keep {dir} to take {street_names}."),
                    3 => format!("Keep {dir} to take exit {number} onto {street_names}."),
                    4 => format!("Keep {dir} toward {toward}."),
                    5 => format!("Keep {dir} to take exit {number} toward {toward}."),
                    6 => format!("Keep {dir} to take {street_names} toward {toward}."),
                    _ => format!(
                        "Keep {dir} to take exit {number} onto {street_names} toward {toward}."
                    ),
                }
            }
        }
        25 | 37 | 38 => {
            let dir = match seg.code {
                38 => "left",
                37 => "right",
                _ => "straight",
            };
            let has_dir = matches!(seg.code, 37 | 38);
            if !names.is_empty() {
                if has_dir {
                    format!("Merge {dir} onto {names}.")
                } else {
                    format!("Merge onto {names}.")
                }
            } else if signs.has_guide() {
                if has_dir {
                    format!("Merge {dir} toward {}.", signs.guide_string())
                } else {
                    format!("Merge toward {}.", signs.guide_string())
                }
            } else if has_dir {
                format!("Merge {dir}.")
            } else {
                "Merge.".to_string()
            }
        }
        26 => {
            let exit_count = seg.roundabout_exit_count.unwrap_or(1);
            let exit_street_names = if !seg.roundabout_exit_begin_names.is_empty() {
                join_names(&seg.roundabout_exit_begin_names)
            } else {
                join_names(&seg.roundabout_exit_names)
            };
            let exit_signs = &seg.roundabout_exit_signs;
            let mut phrase_id = if !names.is_empty() { 8u32 } else { 0 };
            let ordinal_value = if (1..=10).contains(&exit_count) {
                phrase_id += 1;
                Some(ordinal(exit_count))
            } else {
                if !exit_street_names.is_empty() || exit_signs.has_guide() {
                    phrase_id += 4;
                }
                None
            };
            let mut guide_sign = String::new();
            if exit_signs.has_guide() {
                phrase_id += 3;
                guide_sign = exit_signs.guide_string();
            } else if !exit_street_names.is_empty() {
                phrase_id += 1;
            }
            let ord = ordinal_value.unwrap_or_default();
            match phrase_id {
                0 => "Enter the roundabout.".to_string(),
                1 => format!("Enter the roundabout and take the {ord} exit."),
                2 => format!(
                    "Enter the roundabout and take the {ord} exit onto {exit_street_names}."
                ),
                3 => format!(
                    "Enter the roundabout and take the {ord} exit onto {begin}. Continue on {exit_street_names}."
                ),
                4 => format!("Enter the roundabout and take the {ord} exit toward {guide_sign}."),
                5 => format!("Enter the roundabout and take the exit onto {exit_street_names}."),
                6 => format!(
                    "Enter the roundabout and take the exit onto {begin}. Continue on {exit_street_names}."
                ),
                7 => format!("Enter the roundabout and take the exit toward {guide_sign}."),
                8 => format!("Enter {names}"),
                9 => format!("Enter {names} and take the {ord} exit."),
                10 => format!("Enter {names} and take the {ord} exit onto {exit_street_names}."),
                11 => format!(
                    "Enter {names} and take the {ord} exit onto {begin}. Continue on {exit_street_names}."
                ),
                12 => format!("Enter {names} and take the {ord} exit toward {guide_sign}."),
                13 => format!("Enter {names} and take the exit onto {exit_street_names}."),
                14 => format!(
                    "Enter {names} and take the exit onto {begin}. Continue on {exit_street_names}."
                ),
                _ => format!("Enter {names} and take the exit toward {guide_sign}."),
            }
        }
        27 => {
            if signs.has_guide() {
                format!("Exit the roundabout toward {}.", signs.guide_string())
            } else {
                let mut phrase_id = 0u32;
                if !names.is_empty() {
                    phrase_id += 1;
                }
                if !begin.is_empty() {
                    phrase_id += 1;
                }
                match phrase_id {
                    0 => "Exit the roundabout.".to_string(),
                    1 => format!("Exit the roundabout onto {names}."),
                    _ => format!("Exit the roundabout onto {begin}. Continue on {names}."),
                }
            }
        }
        28 => {
            if signs.has_guide() {
                format!("Take the ferry toward {}.", signs.guide_string())
            } else if names.is_empty() {
                "Take the Ferry.".to_string()
            } else if names.to_ascii_lowercase().ends_with("ferry") {
                format!("Take the {names}.")
            } else {
                format!("Take the {names} Ferry.")
            }
        }
        _ => "Continue.".to_string(),
    }
}

fn build_shape_and_indices(
    graph: &Graph,
    steps: &[PathStep],
) -> (Vec<(f64, f64)>, Vec<usize>, Vec<usize>) {
    let mut shape: Vec<(f64, f64)> = Vec::new();
    let mut starts = Vec::with_capacity(steps.len());
    let mut ends = Vec::with_capacity(steps.len());
    for step in steps {
        let points = graph.edge_points(step.edge_idx);
        let pts: Vec<(f64, f64)> = points
            .iter()
            .map(|&point| geo::trip_heading_point(geo::point_f64(point)))
            .collect();
        let cum = geo::cumulative_lengths(&pts);
        let slice = geo::slice_polyline(
            &pts,
            &cum,
            step.from_frac.clamp(0.0, 1.0),
            step.to_frac.clamp(0.0, 1.0),
        );
        let slice = if slice.is_empty() {
            if let Some(first) = pts.first() {
                vec![*first]
            } else {
                vec![(0.0, 0.0)]
            }
        } else {
            slice
        };
        let (start_idx, end_idx) = if shape.is_empty() {
            shape.extend_from_slice(&slice);
            (0usize, shape.len().saturating_sub(1))
        } else {
            let last = *shape.last().unwrap();
            let first = slice[0];
            let same = (last.0 - first.0).abs() < 2e-7 && (last.1 - first.1).abs() < 2e-7;
            if same {
                let start = shape.len() - 1;
                for pt in slice.iter().skip(1) {
                    shape.push(*pt);
                }
                (start, shape.len().saturating_sub(1))
            } else {
                let start = shape.len();
                shape.extend_from_slice(&slice);
                (start, shape.len().saturating_sub(1))
            }
        };
        starts.push(start_idx);
        ends.push(end_idx);
    }
    if shape.len() < 2 {
        if let Some(&last) = shape.last() {
            shape.push(last);
        } else {
            shape.push((0.0, 0.0));
            shape.push((0.0, 0.0));
        }
    }
    (shape, starts, ends)
}

/// Valhalla `loki::get_side`: 1 = left, 2 = right relative to the directed edge.
/// Matches PathLocation::SideOfStreet enum values (NONE=0, LEFT=1, RIGHT=2).
pub fn side_of_street(graph: &Graph, edge_idx: u32, lat: f64, lon: f64) -> u8 {
    let edge = &graph.edges[edge_idx as usize];
    let points = graph.edge_points(edge_idx);
    if points.len() < 2 {
        return 0;
    }
    let pts = geo::points_f64(&points);
    let mut best: Option<(f64, f64, f64, f64)> = None; // dist, s, slat, slon
    let mut cum = vec![0.0f64; pts.len()];
    for i in 1..pts.len() {
        cum[i] = cum[i - 1] + geo::haversine_m(pts[i - 1].0, pts[i - 1].1, pts[i].0, pts[i].1);
    }
    let total = cum[pts.len() - 1];
    for (seg, pair) in pts.windows(2).enumerate() {
        let (t, slat, slon, d) =
            geo::project_segment(lat, lon, pair[0].0, pair[0].1, pair[1].0, pair[1].1);
        let seg_len = cum[seg + 1] - cum[seg];
        let s = cum[seg] + t * seg_len;
        if best.is_none_or(|b| d < b.0) {
            best = Some((d, s, slat, slon));
        }
    }
    let Some((dist, s, slat, slon)) = best else {
        return 0;
    };
    // Valhalla default street_side_tolerance / max_distance.
    if !(5.0..=1000.0).contains(&dist) {
        return 0;
    }
    let sample = match edge.road_class {
        0 | 1 => 15.0 * 1.6,
        2..=4 => 15.0 * 1.4,
        _ => 15.0,
    };
    let point_at = |target: f64| -> (f64, f64) {
        let target = target.clamp(0.0, total);
        for i in 1..pts.len() {
            if target <= cum[i] {
                let seg_len = cum[i] - cum[i - 1];
                let t = if seg_len > 0.0 {
                    (target - cum[i - 1]) / seg_len
                } else {
                    0.0
                };
                return (
                    pts[i - 1].0 + (pts[i].0 - pts[i - 1].0) * t,
                    pts[i - 1].1 + (pts[i].1 - pts[i - 1].1) * t,
                );
            }
        }
        *pts.last().unwrap()
    };
    let tangent = if s >= sample {
        let back = point_at(s - sample);
        geo::bearing_deg(back.0, back.1, slat, slon)
    } else {
        let front = point_at((s + sample - s).min(total));
        geo::bearing_deg(pts[0].0, pts[0].1, front.0, front.1)
    };
    let angle_to_point = geo::bearing_deg(slat, slon, lat, lon);
    let diff = (angle_to_point - tangent).rem_euclid(360.0);
    if diff > 10.0 && diff < 170.0 {
        2 // RIGHT
    } else if diff > 190.0 && diff < 350.0 {
        1 // LEFT
    } else {
        0
    }
}

pub fn build_route_json(graph: &Graph, solution: &RouteSolution) -> Result<Value, String> {
    build_route_json_with_sides(graph, solution, 0, 0)
}

pub fn build_route_json_with_sides(
    graph: &Graph,
    solution: &RouteSolution,
    origin_side: u8,
    destination_side: u8,
) -> Result<Value, String> {
    if solution.steps.is_empty() {
        return Err("route has no steps".to_string());
    }
    let steps = &solution.steps;
    let (shape, step_starts, step_ends) = build_shape_and_indices(graph, steps);
    let heading_shape: Vec<(f64, f64)> =
        shape.iter().map(|&p| geo::trip_heading_point(p)).collect();
    let step_tokens: Vec<Vec<NameTok>> = steps
        .iter()
        .map(|s| edge_tokens(graph, s.edge_idx))
        .collect();
    if std::env::var_os("NARR_DEBUG_STEPS").is_some() {
        for (i, step) in steps.iter().enumerate() {
            let e = &graph.edges[step.edge_idx as usize];
            let es = graph.signs_for_edge(step.edge_idx);
            if !es.is_empty() {
                eprintln!(
                    "STEP {} edge={} from={} to={} shapeidx? names={:?} signs={:?}",
                    i,
                    step.edge_idx,
                    e.from,
                    e.to,
                    names_json(&edge_tokens(graph, step.edge_idx)),
                    es.iter()
                        .map(|s| (s.sign_type, &s.text, s.is_route_number, s.tagged))
                        .collect::<Vec<_>>()
                );
            }
        }
    }
    let mut path_headings: HeadingMap = HashMap::with_capacity(steps.len());
    for (i, step) in steps.iter().enumerate() {
        let edge = &graph.edges[step.edge_idx as usize];
        let offset = geo::heading_offset_m(edge.road_class, edge.use_type);
        let begin =
            geo::heading_along_polyline(&heading_shape, offset, step_starts[i], step_ends[i])
                .round();
        let end =
            geo::heading_at_end_of_polyline(&heading_shape, offset, step_starts[i], step_ends[i])
                .round();
        path_headings.insert(step.edge_idx, (begin, end));
    }

    // Reverse pass mirroring Valhalla Produce: build maneuvers from the last
    // edge backwards and prepend edges that belong to the same maneuver.
    let mut segs_rev: Vec<Seg> = Vec::new();
    let last = steps.len() - 1;
    let total_steps = steps.len();
    let suppressed_nodes = shortcut_suppressed_nodes(graph, steps);
    let mut cur = new_seg(
        graph,
        last,
        total_steps,
        &steps[last],
        step_tokens[last].clone(),
        &path_headings,
    );
    update_internal_turn_count(graph, steps, &path_headings, last, &mut cur);
    if cur.internal {
        if let Some(names) =
            internal_usable_name(graph, steps, &step_tokens, &path_headings, cur.start)
        {
            cur.names = names;
        }
    }
    for i in (1..steps.len()).rev() {
        let join = try_include_prev(
            graph,
            steps,
            &step_tokens,
            &path_headings,
            i,
            &mut cur,
            &suppressed_nodes,
        );
        if join {
            update_internal_turn_count(graph, steps, &path_headings, i - 1, &mut cur);
            cur.start = i - 1;
            cur.begin_heading = path_begin_heading(graph, &path_headings, steps[i - 1].edge_idx);
            cur.length_m += steps[i - 1].distance_m;
            cur.time_s += steps[i - 1].time;
            let edge_signs = graph.signs_for_edge(steps[i - 1].edge_idx);
            cur.signs.add_exit_signs(edge_signs);
            cur.signs.set_guide_signs(edge_signs);
            if cur.names.is_empty() && !cur.internal && !step_tokens[i - 1].is_empty() {
                cur.names = step_tokens[i - 1].clone();
            }
        } else {
            segs_rev.push(cur);
            cur = new_seg(
                graph,
                i - 1,
                total_steps,
                &steps[i - 1],
                step_tokens[i - 1].clone(),
                &path_headings,
            );
            update_internal_turn_count(graph, steps, &path_headings, i - 1, &mut cur);
            if cur.internal {
                if let Some(names) =
                    internal_usable_name(graph, steps, &step_tokens, &path_headings, cur.start)
                {
                    cur.names = names;
                }
            }
        }
    }
    segs_rev.push(cur);
    segs_rev.reverse();
    let mut segs = segs_rev;

    classify_segments(
        graph,
        steps,
        &step_tokens,
        &path_headings,
        &mut segs,
        &suppressed_nodes,
    );
    dbg_segs("initial", &segs);
    combine_segments(
        graph,
        steps,
        &step_tokens,
        &path_headings,
        &mut segs,
        &suppressed_nodes,
    );
    dbg_segs("combined", &segs);
    count_and_sort_signs(&mut segs);
    dbg_segs("signs_sorted", &segs);
    process_roundabouts(graph, steps, &path_headings, &mut segs, &suppressed_nodes);
    dbg_segs("roundabouts", &segs);
    set_to_stay_on(&mut segs);
    dbg_segs("stay_on", &segs);
    enhance_signless_interchanges(&mut segs);
    update_internal_placement(graph, steps, &path_headings, &mut segs);
    collapse_small_end_ramp_fork(&mut segs);
    collapse_merge_maneuvers(&mut segs);

    if let Some(first) = segs.first_mut() {
        if first.code == 1 {
            if origin_side == 1 {
                first.code = 3;
            } else if origin_side == 2 {
                first.code = 2;
            }
        }
    }

    let last_shape_index = shape.len() - 1;
    let mut maneuvers = Vec::with_capacity(segs.len() + 1);
    for (idx, seg) in segs.iter().enumerate() {
        let begin_shape = step_starts[seg.start];
        let end_shape = step_ends[seg.end];
        let next_seg = segs.get(idx + 1);
        let instruction = build_instruction(seg, seg.begin_heading, next_seg);
        let mut obj = json!({
            "type": seg.code,
            "instruction": instruction,
            "street_names": names_json(&seg.names),
            "begin_street_names": names_json(&seg.begin_names),
            "begin_shape_index": begin_shape,
            "end_shape_index": end_shape,
            "length": seg.length_m / 1000.0,
            "time": seg.time_s,
        });
        if let Some(count) = seg.roundabout_exit_count {
            obj["roundabout_exit_count"] = json!(count);
        }
        if idx == 0 {
            obj["bearing_after"] = json!(seg.begin_heading.round() as i64);
        } else {
            let prev_heading =
                path_end_heading(graph, &path_headings, steps[seg.start - 1].edge_idx).round()
                    as i64;
            obj["bearing_after"] = json!(seg.begin_heading.round() as i64);
            obj["bearing_before"] = json!(prev_heading);
        }
        maneuvers.push(obj);
    }

    // Destination maneuver.
    let last_heading =
        path_end_heading(graph, &path_headings, steps[steps.len() - 1].edge_idx).round() as i64;
    let (dest_type, dest_instruction) = match destination_side {
        1 => (6, "Your destination is on the left."),
        2 => (5, "Your destination is on the right."),
        _ => (4, "You have arrived at your destination."),
    };
    maneuvers.push(json!({
        "type": dest_type,
        "instruction": dest_instruction,
        "street_names": [],
        "begin_street_names": [],
        "begin_shape_index": last_shape_index,
        "end_shape_index": last_shape_index,
        "length": 0.0,
        "time": 0.0,
        "bearing_before": last_heading,
    }));

    let total_distance_m: f64 = steps.iter().map(|s| s.distance_m).sum();
    let total_time_s: f64 = steps.iter().map(|s| s.time).sum();
    let shape_encoded = geo::encode_polyline6(&shape);
    let leg = json!({
        "shape": shape_encoded,
        "summary": {
            "length": total_distance_m / 1000.0,
            "time": total_time_s,
        },
        "maneuvers": maneuvers,
    });
    Ok(json!({
        "trip": {
            "status": 0,
            "units": "kilometers",
            "language": "en-US",
            "legs": [leg],
        }
    }))
}

pub fn _fmt_point(_p: fmt::Point) {}
