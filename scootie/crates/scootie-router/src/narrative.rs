//! Maneuver generation and route JSON response.
//!
//! The sequencing mirrors Valhalla's Odin maneuver builder for motor_scooter:
//! consecutive edges of one road collapse into one maneuver, straight
//! transitions merge into the preceding maneuver, forks/roundabouts/ramps stay
//! distinct, and instructions use the en-US narrative templates.

use scootie_router_format as fmt;
use scootie_router_format::{edge_flags, road_class, turn_type, use_type};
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
    edge_idx: u32,
    turn_deg: u32,
    road_class: u8,
    use_type: u8,
    is_ramp: bool,
    is_turn_channel: bool,
    is_ferry: bool,
    traversable_outbound: bool,
    traversable: bool,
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
    ramp: bool,
    ferry: bool,
    turn_channel: bool,
    collapsed_merge: bool,
    obvious: bool,
    code: u32,
    rel: RelDir,
    base_rel: RelDir,
    turn_deg: u32,
    stay_on: bool,
    length_m: f64,
    time_s: f64,
    roundabout_exit_count: Option<u32>,
    drive_on_right: bool,
}

fn split_tokens(text: &str) -> Vec<String> {
    text.split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn edge_tokens(graph: &Graph, edge_idx: u32) -> Vec<NameTok> {
    let edge = &graph.edges[edge_idx as usize];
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
        if b.iter()
            .any(|other| other.text.eq_ignore_ascii_case(&name.text))
            && !out
                .iter()
                .any(|n: &NameTok| n.text.eq_ignore_ascii_case(&name.text))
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

fn node_ctx(graph: &Graph, prev_idx: u32, curr_idx: u32) -> NodeCtx {
    let prev = &graph.edges[prev_idx as usize];
    let node_idx = prev.to as usize;
    let from_heading = graph.edge_end_heading(prev_idx);
    let turn_deg = graph.turn_degree(prev_idx, curr_idx);
    let mut xedges = Vec::new();
    if let Some(node) = graph.nodes.get(node_idx) {
        for &oe in &node.outgoing {
            if oe == curr_idx || oe == prev_idx || is_reverse_of(graph, oe, prev_idx) {
                continue;
            }
            let e = &graph.edges[oe as usize];
            if e.is_barrier() {
                continue;
            }
            let xdeg = turn_deg_between(from_heading, graph.edge_start_heading(oe));
            xedges.push(XEdge {
                edge_idx: oe,
                turn_deg: xdeg,
                road_class: e.road_class,
                use_type: e.use_type,
                is_ramp: e.is_ramp(),
                is_turn_channel: e.is_turn_channel(),
                is_ferry: e.is_ferry(),
                traversable_outbound: e.access_forward & 1 != 0,
                traversable: (e.access_forward | e.access_reverse) & 1 != 0,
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

fn edges_share_name(graph: &Graph, a: u32, b: u32) -> bool {
    !common_base_names(&edge_tokens(graph, a), &edge_tokens(graph, b)).is_empty()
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

fn has_road_fork_xedge(graph: &Graph, ctx: &NodeCtx, prev_idx: u32, allow_service: bool) -> bool {
    ctx.xedges.iter().any(|x| {
        x.traversable_outbound
            && is_fork_forward(x.turn_deg)
            && !x.is_ramp
            && !x.is_turn_channel
            && !x.is_ferry
            && (allow_service || x.road_class != road_class::SERVICE_OTHER)
            && edges_share_name(graph, prev_idx, x.edge_idx)
    })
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

fn is_fork(graph: &Graph, ctx: &NodeCtx, prev_idx: u32, curr_idx: u32) -> bool {
    if ctx.xedges.is_empty() || ctx.xedges.len() > 2 {
        return false;
    }
    let prev = &graph.edges[prev_idx as usize];
    let curr = &graph.edges[curr_idx as usize];
    let turn_deg = ctx.turn_deg;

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
            graph,
            ctx,
            prev_idx,
            prev.road_class == road_class::SERVICE_OTHER
                || curr.road_class == road_class::SERVICE_OTHER,
        )
    {
        return true;
    }
    false
}

fn is_tee(graph: &Graph, ctx: &NodeCtx, prev_idx: u32, curr_idx: u32) -> bool {
    if ctx.xedges.len() != 1 {
        return false;
    }
    let prev_tokens = edge_tokens(graph, prev_idx);
    let curr_tokens = edge_tokens(graph, curr_idx);
    let has_common = !common_base_names(&prev_tokens, &curr_tokens).is_empty();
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
    if ctx.xedges.is_empty() {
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

fn right_most_turn_degree(ctx: &NodeCtx) -> u32 {
    let mut best = ctx.turn_deg;
    let mut best_delta = right_delta(ctx.turn_deg);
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

fn left_most_turn_degree(ctx: &NodeCtx) -> u32 {
    let mut best = ctx.turn_deg;
    let mut best_delta = left_delta(ctx.turn_deg);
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
    graph: &Graph,
    ctx: &NodeCtx,
    prev_idx: u32,
    path_turn_degree: u32,
) -> bool {
    ctx.xedges.iter().any(|x| {
        x.traversable_outbound
            && is_relative_straight(path_turn_degree)
            && is_relative_straight(x.turn_deg)
            && turn_delta(path_turn_degree, x.turn_deg) <= 30
            && (!x.is_ramp || edges_share_name(graph, prev_idx, x.edge_idx))
    })
}

fn simple_directional_type(
    graph: &Graph,
    ctx: &NodeCtx,
    prev_idx: u32,
    curr_idx: u32,
    turn_deg: u32,
    rel: RelDir,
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
                    if has_similar_straight_nonramp_or_samename_ramp_xedge(
                        graph, ctx, prev_idx, turn_deg,
                    ) {
                        return 23;
                    }
                } else {
                    return 9;
                }
            } else if rel == RelDir::KeepLeft
                && has_similar_straight_sig_xedge(ctx, turn_deg, prev.road_class)
            {
                if is_highway(curr) || has_forward_ramp_xedge(ctx) {
                    if has_similar_straight_nonramp_or_samename_ramp_xedge(
                        graph, ctx, prev_idx, turn_deg,
                    ) {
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
                let right_most = right_most_turn_degree(ctx);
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
            if rel == RelDir::KeepLeft {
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
                let left_most = left_most_turn_degree(ctx);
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
) -> Seg {
    let e = &graph.edges[step.edge_idx as usize];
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
        internal: e.is_internal() && step_idx > 0 && step_idx + 1 < total_steps,
        ramp: e.is_ramp(),
        ferry: edge_is_ferry(e),
        turn_channel: e.is_turn_channel(),
        collapsed_merge: false,
        obvious: false,
        code: 0,
        rel: RelDir::KeepStraight,
        base_rel: RelDir::KeepStraight,
        turn_deg: 0,
        stay_on: false,
        length_m: step.distance_m,
        time_s: step.time,
        roundabout_exit_count: None,
        drive_on_right: graph.nodes[e.from as usize].drive_on_right(),
    }
}

fn try_include_prev(
    graph: &Graph,
    steps: &[PathStep],
    step_tokens: &[Vec<NameTok>],
    i: usize,
    cur: &mut Seg,
) -> bool {
    let prev_idx = steps[i - 1].edge_idx;
    let curr_idx = steps[i].edge_idx;
    if prev_idx == curr_idx {
        return true;
    }
    let prev = &graph.edges[prev_idx as usize];
    let curr = &graph.edges[curr_idx as usize];

    let prev_round = prev.is_roundabout();
    let curr_round = curr.is_roundabout();
    if prev_round != curr_round {
        return false;
    }
    if curr_round {
        return true;
    }

    let ctx = node_ctx(graph, prev_idx, curr_idx);
    if is_fork(graph, &ctx, prev_idx, curr_idx) {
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

    if is_tee(graph, &ctx, prev_idx, curr_idx) {
        cur.tee = true;
        return false;
    }

    let common = common_base_names(&step_tokens[i - 1], &cur.names);
    if !common.is_empty() {
        cur.names = common;
        return true;
    }

    if cur.names.is_empty() && step_tokens[i - 1].is_empty() && include_unnamed_prev_edge(&ctx) {
        return true;
    }
    false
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

fn classify_one(
    graph: &Graph,
    steps: &[PathStep],
    seg: &mut Seg,
    prev_idx: u32,
    curr_idx: u32,
    adjust_rel: bool,
) {
    let prev = &graph.edges[prev_idx as usize];
    let curr = &graph.edges[curr_idx as usize];
    let ctx = node_ctx(graph, prev_idx, curr_idx);
    let turn_deg = ctx.turn_deg;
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
                && ctx
                    .xedges
                    .iter()
                    .any(|x| edges_share_name(graph, curr_idx, x.edge_idx)));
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
                seg.length_m,
            );
        }
    } else {
        seg.code =
            simple_directional_type(graph, &ctx, prev_idx, curr_idx, turn_deg, rel, seg.length_m);
    }
}

fn classify_segments(
    graph: &Graph,
    steps: &[PathStep],
    step_tokens: &[Vec<NameTok>],
    segs: &mut [Seg],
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
        classify_one(graph, steps, seg, prev_idx, curr_idx, true);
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
    segs: &mut Vec<Seg>,
    curr_idx: usize,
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
        if (!has_similar_names(prev, next) || !has_similar_names(next, prev))
            && (next.names.is_empty()
                || common_base_names(&prev.names, &next.names).len() != next.names.len())
        {
            return false;
        }
        let curr_left = base_rel(curr.turn_deg) == RelDir::Left;
        let curr_right = base_rel(curr.turn_deg) == RelDir::Right;
        let next_left = base_rel(next.turn_deg) == RelDir::Left;
        let next_right = base_rel(next.turn_deg) == RelDir::Right;
        if !((curr_left && next_left) || (curr_right && next_right)) {
            return false;
        }
        let combined_deg = graph.turn_degree(steps[prev.end].edge_idx, steps[next.start].edge_idx);
        if base_rel(combined_deg) != RelDir::Reverse {
            return false;
        }
        let new_type = if curr_left && next_left { 13 } else { 12 };
        let curr = segs.remove(curr_idx);
        let next = &mut segs[curr_idx];
        next.start = curr.start;
        next.length_m += curr.length_m;
        next.time_s += curr.time_s;
        next.cross_names = curr.names;
        next.turn_deg = combined_deg;
        next.base_rel = base_rel(combined_deg);
        next.rel = next.base_rel;
        next.code = new_type;
        true
    }
}

fn try_combine_pair(
    graph: &Graph,
    steps: &[PathStep],
    step_tokens: &[Vec<NameTok>],
    segs: &mut Vec<Seg>,
    i: usize,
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
        let internal_names = segs[i].names.clone();
        let internal_len = segs[i].length_m;
        let internal_time = segs[i].time_s;
        let internal_drive_right = segs[i].drive_on_right;
        let next_orig_start = segs[next_i].start;
        let prev_idx = match prev_end_step {
            Some(e) => steps[e].edge_idx,
            None => steps[next_orig_start - 1].edge_idx,
        };
        let curr_idx = steps[next_orig_start].edge_idx;
        segs.remove(i);
        let next = &mut segs[i];
        next.start = internal_start;
        next.length_m += internal_len;
        next.time_s += internal_time;
        next.forced_type = None;
        if !internal_names.is_empty() {
            let into_deg = graph.turn_degree(prev_idx, steps[internal_start].edge_idx);
            let into_rel = base_rel(into_deg);
            if (internal_drive_right && into_rel == RelDir::Left)
                || (!internal_drive_right && into_rel == RelDir::Right)
            {
                next.cross_names = internal_names;
            }
        }
        classify_one(graph, steps, next, prev_idx, curr_idx, false);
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
            graph.turn_degree(p, next_first)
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
        let ctx = node_ctx(graph, tc_end_edge, next_first);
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
            next.begin_names = curr.begin_names;
            next.forced_type = None;
            let prev_edge = if next.start > 0 {
                Some(steps[next.start - 1].edge_idx)
            } else {
                None
            };
            if let Some(p) = prev_edge {
                classify_one(graph, steps, next, p, steps[next.start].edge_idx, true);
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
        let ctx = node_ctx(graph, prev_idx, curr_idx);
        let straight_rev =
            ctx.straightest_traversable_xdeg > 124 && ctx.straightest_traversable_xdeg < 236;
        if !has_traversable_xedge(&ctx) || straight_rev || segs[next_i].code == 17 {
            merge_next_into_curr(segs, i);
            return true;
        }
    }

    // Continue maneuvers are obvious and fold into the preceding maneuver.
    // An internal maneuver keeps type kNone until after Combine in Valhalla.
    if segs[next_i].code == 8 && !segs[next_i].internal {
        if segs[i].names.is_empty() && !segs[next_i].names.is_empty() {
            segs[i].names = segs[next_i].names.clone();
        }
        segs[i].obvious = true;
        segs[i].turn_channel = false;
        merge_next_into_curr(segs, i);
        return true;
    }

    let _ = step_tokens;
    false
}

fn combine_segments(
    graph: &Graph,
    steps: &[PathStep],
    step_tokens: &[Vec<NameTok>],
    segs: &mut Vec<Seg>,
) {
    loop {
        let mut changed = false;
        let mut i = 0;
        while i < segs.len() {
            if try_combine_internal(graph, steps, segs, i) {
                changed = true;
                continue;
            }
            if try_combine_pair(graph, steps, step_tokens, segs, i) {
                changed = true;
                continue;
            }
            i += 1;
        }
        if !changed {
            break;
        }
    }
    // Collapse merge maneuvers into the preceding ramp maneuver.
    let mut i = 0;
    while i + 1 < segs.len() {
        if segs[i].ramp && matches!(segs[i + 1].code, 25 | 37 | 38) && !segs[i].collapsed_merge {
            if !segs[i + 1].names.is_empty() {
                segs[i].names = segs[i + 1].names.clone();
            }
            merge_next_into_curr(segs, i);
            segs[i].collapsed_merge = true;
        } else {
            i += 1;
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

fn process_roundabouts(graph: &Graph, steps: &[PathStep], segs: &mut [Seg]) {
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
        // Count exits encountered while traversing the roundabout edges.
        let mut count = 0u32;
        let start = segs[i].start;
        let end = segs[i].end;
        for step in steps.iter().take(end + 1).skip(start) {
            let edge = &graph.edges[step.edge_idx as usize];
            let node = &graph.nodes[edge.to as usize];
            let exits_here = node
                .outgoing
                .iter()
                .filter(|&&eidx| {
                    let e = &graph.edges[eidx as usize];
                    !e.is_roundabout() && !e.is_barrier()
                })
                .count() as u32;
            count += exits_here;
        }
        if count == 0 {
            count = 1;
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
fn update_internal_placement(graph: &Graph, steps: &[PathStep], segs: &mut [Seg]) {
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
            let deg = graph.turn_degree(steps[s - 1].edge_idx, edge_idx);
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

fn heading_for_maneuver(shape: &[(f64, f64)], begin_shape: usize, fallback: f64) -> f64 {
    for pair in shape[begin_shape..].windows(2) {
        if geo::haversine_m(pair[0].0, pair[0].1, pair[1].0, pair[1].1) >= 1e-6 {
            return geo::bearing_deg(pair[0].0, pair[0].1, pair[1].0, pair[1].1);
        }
    }
    fallback
}

fn drive_start_instruction(cardinal: &str, seg: &Seg) -> String {
    let street = join_names(&seg.names);
    let begin = join_names(&seg.begin_names);
    if !street.is_empty() && !begin.is_empty() {
        format!("Drive {cardinal} on {begin}. Continue on {street}.")
    } else if !street.is_empty() {
        format!("Drive {cardinal} on {street}.")
    } else if !begin.is_empty() {
        format!("Drive {cardinal} on {begin}.")
    } else {
        format!("Drive {cardinal}.")
    }
}

fn build_instruction(
    seg: &Seg,
    shape: &[(f64, f64)],
    begin_shape: usize,
    fallback_heading: f64,
    next_seg: Option<&Seg>,
) -> String {
    let names = join_names(&seg.names);
    let begin = join_names(&seg.begin_names);
    match seg.code {
        1..=3 => {
            let heading = heading_for_maneuver(shape, begin_shape, fallback_heading);
            drive_start_instruction(geo::cardinal_direction(heading), seg)
        }
        29 => {
            let heading = heading_for_maneuver(shape, begin_shape, fallback_heading);
            drive_start_instruction(geo::cardinal_direction(heading), seg)
        }
        4 => "You have arrived at your destination.".to_string(),
        5 => "Your destination is on the right.".to_string(),
        6 => "Your destination is on the left.".to_string(),
        7 => format!("{names} becomes {}.", names),
        8 => {
            if names.is_empty() {
                "Continue.".to_string()
            } else {
                format!("Continue on {names}.")
            }
        }
        9 | 10 | 11 | 14 | 15 | 16 => {
            let verb = match seg.code {
                9 | 16 => "Bear",
                10 | 15 => "Turn",
                _ => "Make a sharp",
            };
            let dir = if matches!(seg.code, 9..=11) {
                "right"
            } else {
                "left"
            };
            if seg.stay_on {
                format!("{verb} {dir} to stay on {names}.")
            } else if !begin.is_empty() && !names.is_empty() {
                format!("{verb} {dir} onto {begin}. Continue on {names}.")
            } else if !begin.is_empty() {
                format!("{verb} {dir} onto {begin}.")
            } else if !names.is_empty() {
                format!("{verb} {dir} onto {names}.")
            } else {
                format!("{verb} {dir}.")
            }
        }
        12 | 13 => {
            let dir = if seg.code == 13 { "left" } else { "right" };
            let cross = join_names(&seg.cross_names);
            if !cross.is_empty() && !names.is_empty() && seg.stay_on {
                format!("Make a {dir} U-turn at {cross} to stay on {names}.")
            } else if !cross.is_empty() && !names.is_empty() {
                format!("Make a {dir} U-turn at {cross} onto {names}.")
            } else if !cross.is_empty() {
                format!("Make a {dir} U-turn at {cross}.")
            } else if !names.is_empty() && seg.stay_on {
                format!("Make a {dir} U-turn to stay on {names}.")
            } else if !names.is_empty() {
                format!("Make a {dir} U-turn onto {names}.")
            } else {
                format!("Make a {dir} U-turn.")
            }
        }
        17 => "Stay straight to take the ramp.".to_string(),
        18 | 19 => {
            let dir = if seg.code == 19 { "left" } else { "right" };
            match seg.rel {
                RelDir::Right | RelDir::Left => format!("Turn {dir} to take the ramp."),
                RelDir::KeepRight => {
                    if seg.drive_on_right {
                        "Take the ramp.".to_string()
                    } else {
                        format!("Take the ramp on the {dir}.")
                    }
                }
                RelDir::KeepLeft => {
                    if seg.drive_on_right {
                        format!("Take the ramp on the {dir}.")
                    } else {
                        "Take the ramp.".to_string()
                    }
                }
                _ => "Take the ramp.".to_string(),
            }
        }
        20 | 21 => {
            let dir = if seg.code == 21 { "left" } else { "right" };
            if (seg.code == 20 && seg.drive_on_right) || (seg.code == 21 && !seg.drive_on_right) {
                "Take the exit.".to_string()
            } else {
                format!("Take the exit on the {dir}.")
            }
        }
        22..=24 => {
            let dir = match seg.code {
                24 => "left",
                23 => "right",
                _ => "straight",
            };
            if seg.stay_on {
                format!("Keep {dir} to stay on {names}.")
            } else if !names.is_empty() {
                format!("Keep {dir} to take {names}.")
            } else {
                format!("Keep {dir} at the fork.")
            }
        }
        25 | 37 | 38 => {
            let dir = match seg.code {
                38 => Some("left"),
                37 => Some("right"),
                _ => None,
            };
            match (dir, names.is_empty()) {
                (Some(d), false) => format!("Merge {d} onto {names}."),
                (Some(d), true) => format!("Merge {d}."),
                (None, false) => format!("Merge onto {names}."),
                (None, true) => "Merge.".to_string(),
            }
        }
        26 => {
            let exit_count = seg.roundabout_exit_count.unwrap_or(1);
            let exit_names = next_seg
                .map(|n| {
                    let b = join_names(&n.begin_names);
                    if !b.is_empty() {
                        b
                    } else {
                        join_names(&n.names)
                    }
                })
                .unwrap_or_default();
            let ordinal_value = if (1..=10).contains(&exit_count) {
                Some(ordinal(exit_count))
            } else {
                None
            };
            let base = if !names.is_empty() {
                format!("Enter {names}")
            } else {
                "Enter the roundabout".to_string()
            };
            match (ordinal_value, exit_names.is_empty()) {
                (Some(ord), false) => {
                    format!("{base} and take the {ord} exit onto {exit_names}.")
                }
                (Some(ord), true) => format!("{base} and take the {ord} exit."),
                (None, false) => format!("{base} and take the exit onto {exit_names}."),
                (None, true) => format!("{base}."),
            }
        }
        27 => {
            if !begin.is_empty() && !names.is_empty() {
                format!("Exit the roundabout onto {begin}. Continue on {names}.")
            } else if !begin.is_empty() {
                format!("Exit the roundabout onto {begin}.")
            } else if !names.is_empty() {
                format!("Exit the roundabout onto {names}.")
            } else {
                "Exit the roundabout.".to_string()
            }
        }
        28 => {
            if names.is_empty() {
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
        let pts = geo::points_f64(&points);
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
    let step_tokens: Vec<Vec<NameTok>> = steps
        .iter()
        .map(|s| edge_tokens(graph, s.edge_idx))
        .collect();

    // Reverse pass mirroring Valhalla Produce: build maneuvers from the last
    // edge backwards and prepend edges that belong to the same maneuver.
    let mut segs_rev: Vec<Seg> = Vec::new();
    let last = steps.len() - 1;
    let total_steps = steps.len();
    let mut cur = new_seg(
        graph,
        last,
        total_steps,
        &steps[last],
        step_tokens[last].clone(),
    );
    for i in (1..steps.len()).rev() {
        let join = try_include_prev(graph, steps, &step_tokens, i, &mut cur);
        if join {
            cur.start = i - 1;
            cur.length_m += steps[i - 1].distance_m;
            cur.time_s += steps[i - 1].time;
            if cur.names.is_empty() && !step_tokens[i - 1].is_empty() {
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
            );
        }
    }
    segs_rev.push(cur);
    segs_rev.reverse();
    let mut segs = segs_rev;

    classify_segments(graph, steps, &step_tokens, &mut segs);
    combine_segments(graph, steps, &step_tokens, &mut segs);
    process_roundabouts(graph, steps, &mut segs);
    set_to_stay_on(&mut segs);
    update_internal_placement(graph, steps, &mut segs);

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
        let instruction = build_instruction(
            seg,
            &shape,
            begin_shape,
            graph.edge_start_heading(steps[seg.start].edge_idx),
            next_seg,
        );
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
            let heading = heading_for_maneuver(
                &shape,
                begin_shape,
                graph.edge_start_heading(steps[seg.start].edge_idx),
            )
            .round() as i64;
            obj["bearing_after"] = json!(heading);
        } else {
            let prev_heading = graph
                .edge_end_heading(steps[seg.start - 1].edge_idx)
                .round() as i64;
            let out_heading = graph.edge_start_heading(steps[seg.start].edge_idx).round() as i64;
            obj["bearing_before"] = json!(prev_heading);
            obj["bearing_after"] = json!(out_heading);
        }
        maneuvers.push(obj);
    }

    // Destination maneuver.
    let last_heading = graph
        .edge_end_heading(steps[steps.len() - 1].edge_idx)
        .round() as i64;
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
