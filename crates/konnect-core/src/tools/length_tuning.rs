//! Routed length of a line, measured through its copper, and the
//! `tune_pair_length` tool, which lengthens a line with 45-degree bumps.
//!
//! A line's length is the shortest path through its net's copper between the
//! pads at its two ends: tracks and arcs are edges, vias join layers, pads are
//! where the path starts and ends. Stubs and branches that are not on that
//! path do not count, which a plain sum of every track on the net gets wrong.
//!
//! A bump (one "trombone" of an accordion) leaves the straight track at 45
//! degrees, runs parallel to it at `height` away, and comes back at 45
//! degrees. Its two diagonals are `height * sqrt(2)` long each where the
//! straight track covered `height` each, so a bump adds
//! `2 * (sqrt(2) - 1) * height`, about `0.828 * height`, whatever its top
//! length.

use crate::mcp::{error::ToolErrorKind, protocol::CallToolResult};
use crate::tool;
use crate::tools::autoroute::{distance_to_segment, segment_to_segment, PadCopper, Point};
use crate::tools::{
    get_path, invalid_arg, with_board_ipc_classified, BoardAccess, ToolContext, ToolDef,
};
use anyhow::{bail, Result};
use konnect_sexp::SexpNode;
use serde_json::{json, Value};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap};

/// Length one bump adds per mm of its height: two 45-degree diagonals in
/// place of two straight runs as long as the height.
pub(crate) const BUMP_GAIN: f64 = 2.0 * (std::f64::consts::SQRT_2 - 1.0);

/// Two copper points closer than this (mm) are the same point.
const SAME_POINT: f64 = 0.001;

// ─── Board copper ───────────────────────────────────────────────────────────

/// One straight track or arc.
#[derive(Debug, Clone)]
pub(crate) struct Run {
    /// Net name; empty for copper on no net.
    pub net: String,
    pub layer: String,
    pub start: Point,
    pub end: Point,
    /// The arc's middle point; `None` for a straight track.
    pub mid: Option<Point>,
    pub width: f64,
    pub uuid: Option<String>,
    pub locked: bool,
}

impl Run {
    /// Length along the track or arc, in mm.
    pub fn length(&self) -> f64 {
        match self.mid {
            Some(mid) => konnect_ipc::arc_length_mm(self.start, mid, self.end),
            None => distance(self.start, self.end),
        }
    }

    /// The centre line as straight pieces: the track itself, or an arc cut
    /// into short chords.
    fn outline(&self) -> Vec<Point> {
        match self.mid {
            Some(mid) => arc_points(self.start, mid, self.end, 16),
            None => vec![self.start, self.end],
        }
    }
}

/// A via, with every copper layer it joins.
#[derive(Debug, Clone)]
pub(crate) struct ViaJoint {
    pub net: String,
    pub at: Point,
    pub radius: f64,
    /// Copper layers from the via's top layer to its bottom one.
    pub layers: Vec<String>,
}

/// The copper of a board that matters for routed length and clearance.
#[derive(Debug, Clone, Default)]
pub(crate) struct BoardCopper {
    pub runs: Vec<Run>,
    pub vias: Vec<ViaJoint>,
    pub pads: Vec<PadCopper>,
    /// Depth of the middle of each copper layer below the board's top, in mm,
    /// when the stackup gives a thickness for every layer; `None` leaves via
    /// barrels out of lengths.
    pub layer_depths: Option<BTreeMap<String, f64>>,
}

impl BoardCopper {
    /// Plain words on whether lengths include via barrels.
    pub fn via_barrel_note(&self) -> &'static str {
        if self.layer_depths.is_some() {
            "included: each via adds the distance between the layers it joins, from the stackup"
        } else {
            "excluded: the board has no stackup with layer thicknesses, so vias count as zero length"
        }
    }

    /// Indices of the pads on `net` of part `reference`, and only pad
    /// `number` when given.
    pub fn pads_of(&self, net: &str, reference: &str, number: Option<&str>) -> Vec<usize> {
        (0..self.pads.len())
            .filter(|&index| {
                let pad = &self.pads[index];
                pad.net == net
                    && pad.reference == reference
                    && number.is_none_or(|number| pad.number == number)
            })
            .collect()
    }

    /// Whether any track or arc is on `net`.
    pub fn has_routing(&self, net: &str) -> bool {
        self.runs.iter().any(|run| run.net == net)
    }
}

/// Distance between two points.
fn distance(a: Point, b: Point) -> f64 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

/// Points along the arc through `start`, `mid` and `end`, `chords` pieces.
fn arc_points(start: Point, mid: Point, end: Point, chords: usize) -> Vec<Point> {
    // The circle through three points: its centre is where the perpendicular
    // bisectors of start-mid and mid-end meet.
    let (ax, ay, bx, by, cx, cy) = (start.0, start.1, mid.0, mid.1, end.0, end.1);
    let d = 2.0 * (ax * (by - cy) + bx * (cy - ay) + cx * (ay - by));
    if d.abs() < 1e-12 {
        return vec![start, end];
    }
    let (a2, b2, c2) = (ax * ax + ay * ay, bx * bx + by * by, cx * cx + cy * cy);
    let centre = (
        (a2 * (by - cy) + b2 * (cy - ay) + c2 * (ay - by)) / d,
        (a2 * (cx - bx) + b2 * (ax - cx) + c2 * (bx - ax)) / d,
    );
    let radius = distance(start, centre);
    let angle = |p: Point| (p.1 - centre.1).atan2(p.0 - centre.0);
    let (from, through, to) = (angle(start), angle(mid), angle(end));
    // Sweep from start to end the way that passes the middle point.
    let turn = |a: f64| a.rem_euclid(std::f64::consts::TAU);
    let mut sweep = turn(to - from);
    if turn(through - from) > sweep {
        sweep -= std::f64::consts::TAU;
    }
    let mut points: Vec<Point> = (0..chords)
        .map(|step| {
            let a = from + sweep * step as f64 / chords as f64;
            (centre.0 + radius * a.cos(), centre.1 + radius * a.sin())
        })
        .collect();
    points.push(end);
    points
}

/// Sort key of a copper layer from top to bottom: F.Cu, In1.Cu, In2.Cu, ...,
/// B.Cu.
fn copper_order(layer: &str) -> u32 {
    match layer {
        "F.Cu" => 0,
        "B.Cu" => u32::MAX,
        _ => layer
            .strip_prefix("In")
            .and_then(|rest| rest.strip_suffix(".Cu"))
            .and_then(|number| number.parse().ok())
            .unwrap_or(u32::MAX - 1),
    }
}

/// The board's copper layers, top to bottom, from its layer table.
fn copper_layers(tree: &SexpNode) -> Vec<String> {
    let mut layers = tree
        .find("layers")
        .and_then(SexpNode::children)
        .unwrap_or(&[])
        .iter()
        .filter_map(|layer| layer.get(1)?.as_str())
        .filter(|name| name.ends_with(".Cu"))
        .map(str::to_string)
        .collect::<Vec<_>>();
    if layers.is_empty() {
        layers = vec!["F.Cu".into(), "B.Cu".into()];
    }
    layers.sort_by_key(|layer| copper_order(layer));
    layers
}

/// The copper layers from `first` to `last` inclusive, top to bottom.
fn layer_span(all: &[String], first: &str, last: &str) -> Vec<String> {
    let (top, bottom) = {
        let (a, b) = (copper_order(first), copper_order(last));
        (a.min(b), a.max(b))
    };
    let span = all
        .iter()
        .filter(|layer| (top..=bottom).contains(&copper_order(layer)))
        .cloned()
        .collect::<Vec<_>>();
    if span.is_empty() {
        vec![first.to_string(), last.to_string()]
    } else {
        span
    }
}

/// The board's net table for formats that number nets (KiCad 9 and older).
fn net_table(tree: &SexpNode) -> HashMap<String, String> {
    tree.find_all("net")
        .into_iter()
        .filter_map(|node| {
            Some((
                konnect_sexp::net::net_id(node)?.to_string(),
                konnect_sexp::net::net_name(node)?.to_string(),
            ))
        })
        .collect()
}

/// The net name of an item's `(net ...)`, either format; empty for none.
fn net_of(item: &SexpNode, table: &HashMap<String, String>) -> String {
    let Some(node) = item.find("net") else {
        return String::new();
    };
    if let Some(name) = konnect_sexp::net::net_name(node) {
        return name.to_string();
    }
    konnect_sexp::net::net_id(node)
        .and_then(|id| table.get(id))
        .cloned()
        .unwrap_or_default()
}

/// A point from a child like `(start x y)`.
fn point_of(node: &SexpNode, tag: &str) -> Option<Point> {
    let child = node.find(tag)?;
    let point = (child.get_f64(1)?, child.get_f64(2)?);
    (point.0.is_finite() && point.1.is_finite()).then_some(point)
}

/// Whether an item is locked: `(locked yes)` now, a bare `locked` before.
fn is_locked(node: &SexpNode) -> bool {
    node.find_str("locked") == Some("yes")
        || node
            .children()
            .unwrap_or(&[])
            .iter()
            .any(|child| matches!(child, SexpNode::Atom(atom) if atom == "locked"))
}

/// Depth of each copper layer's middle, from `(setup (stackup ...))`.
fn stackup_depths(tree: &SexpNode, copper: &[String]) -> Option<BTreeMap<String, f64>> {
    let stackup = tree.find("setup")?.find("stackup")?;
    let mut depth = 0.0;
    let mut depths = BTreeMap::new();
    for layer in stackup.find_all("layer") {
        // A dielectric with sub-layers lists one thickness per sub-layer.
        let thickness = layer
            .find_all("thickness")
            .iter()
            .filter_map(|node| node.get_f64(1))
            .sum::<f64>();
        let name = layer.get(1).and_then(SexpNode::as_str).unwrap_or_default();
        if name.ends_with(".Cu") {
            depths.insert(name.to_string(), depth + thickness / 2.0);
        }
        depth += thickness;
    }
    (depth > 0.0 && copper.iter().all(|layer| depths.contains_key(layer))).then_some(depths)
}

/// Read tracks, arcs, vias, pads and the stackup from a parsed board.
pub(crate) fn board_copper(tree: &SexpNode) -> BoardCopper {
    let table = net_table(tree);
    let layers = copper_layers(tree);
    let mut copper = BoardCopper {
        layer_depths: stackup_depths(tree, &layers),
        ..BoardCopper::default()
    };
    for (tag, curved) in [("segment", false), ("arc", true)] {
        for node in tree.find_all(tag) {
            let run = (|| {
                Some(Run {
                    net: net_of(node, &table),
                    layer: node.find_str("layer")?.to_string(),
                    start: point_of(node, "start")?,
                    end: point_of(node, "end")?,
                    mid: if curved {
                        Some(point_of(node, "mid")?)
                    } else {
                        None
                    },
                    width: node.find_f64("width").filter(|width| *width > 0.0)?,
                    uuid: node.find_str("uuid").map(str::to_string),
                    locked: is_locked(node),
                })
            })();
            copper.runs.extend(run);
        }
    }
    for via in konnect_sexp::board::vias(tree).items {
        let span = match via.layers.as_slice() {
            [first, .., last] => layer_span(&layers, first, last),
            _ => layers.clone(),
        };
        copper.vias.push(ViaJoint {
            net: via.net.unwrap_or_default(),
            at: (via.x, via.y),
            radius: via.size / 2.0,
            layers: span,
        });
    }
    for footprint in konnect_sexp::board::footprints(tree) {
        let Some(at) = footprint.find("at") else {
            continue;
        };
        let (Some(fx), Some(fy)) = (at.get_f64(1), at.get_f64(2)) else {
            continue;
        };
        let rotation = at.get_f64(3).unwrap_or(0.0);
        let reference = footprint
            .find_all("property")
            .into_iter()
            .find(|property| property.get(1).and_then(SexpNode::as_str) == Some("Reference"))
            .and_then(|property| property.get(2)?.as_str())
            .or_else(|| {
                footprint
                    .find_all("fp_text")
                    .into_iter()
                    .find(|text| text.get(1).and_then(SexpNode::as_str) == Some("reference"))
                    .and_then(|text| text.get(2)?.as_str())
            })
            .unwrap_or_default()
            .to_string();
        for pad in footprint.find_all("pad") {
            let parsed = (|| {
                let number = pad.get(1)?.as_str()?.to_string();
                let pad_type = pad.get(2)?.as_str()?.to_string();
                let pad_at = pad.find("at")?;
                let (x, y) = konnect_sexp::geometry::transform_pad(
                    pad_at.get_f64(1)?,
                    pad_at.get_f64(2)?,
                    fx,
                    fy,
                    rotation,
                );
                let size = pad.find("size")?;
                let mut pad_layers = Vec::new();
                for layer in pad
                    .find("layers")
                    .and_then(SexpNode::children)
                    .unwrap_or(&[])
                    .iter()
                    .skip(1)
                    .filter_map(SexpNode::as_str)
                {
                    match layer {
                        "*.Cu" => pad_layers.extend(layers.iter().cloned()),
                        "F&B.Cu" => pad_layers.extend(["F.Cu".to_string(), "B.Cu".to_string()]),
                        _ => pad_layers.push(layer.to_string()),
                    }
                }
                Some(konnect_ipc::IpcPad {
                    uuid: pad.find_str("uuid").map(str::to_string),
                    number,
                    x,
                    y,
                    net: net_of(pad, &table),
                    layers: pad_layers,
                    pad_type: Some(pad_type),
                    // A pad's own angle in the file is already on the board,
                    // footprint rotation included.
                    rotation_deg: pad_at.get_f64(3),
                    shape: pad.get(3).and_then(SexpNode::as_str).map(str::to_string),
                    size: Some(konnect_ipc::IpcVector2 {
                        x: size.get_f64(1)?,
                        y: size.get_f64(2)?,
                    }),
                    drill: None,
                    copper_layers: Vec::new(),
                })
            })();
            if let Some(pad) = parsed {
                copper.pads.push(PadCopper::from_ipc(&reference, &pad));
            }
        }
    }
    copper
}

// ─── Path length through the copper ─────────────────────────────────────────

/// How one step of a path is made.
#[derive(Debug, Clone, Copy)]
enum Step {
    /// Along track or arc `runs[index]`.
    Track(usize),
    /// Down via `vias[index]` from one layer to the next.
    Barrel(usize),
    /// Between two pieces of copper that touch.
    Joint,
}

/// What a graph node stands for.
#[derive(Debug, Clone)]
enum Node {
    /// A point on a track's centre line.
    Point { layer: String, at: Point },
    /// One layer of a via.
    ViaLayer { layer: String },
    /// A pad.
    Pad,
}

/// A net's copper as a graph.
struct NetGraph {
    nodes: Vec<Node>,
    edges: Vec<Vec<(usize, f64, Step)>>,
    /// Node of each of the net's pads, by pad index.
    pad_nodes: BTreeMap<usize, usize>,
}

impl NetGraph {
    /// Add a node and return its index.
    fn add(&mut self, node: Node) -> usize {
        self.nodes.push(node);
        self.edges.push(Vec::new());
        self.nodes.len() - 1
    }

    /// The point node at `at` on `layer`, made if none is that close.
    fn point(&mut self, layer: &str, at: Point) -> usize {
        let found = self.nodes.iter().position(|node| {
            matches!(node, Node::Point { layer: on, at: there } if on == layer && distance(*there, at) <= SAME_POINT)
        });
        found.unwrap_or_else(|| {
            self.add(Node::Point {
                layer: layer.to_string(),
                at,
            })
        })
    }

    /// Join two nodes both ways.
    fn join(&mut self, a: usize, b: usize, weight: f64, step: Step) {
        if a != b {
            self.edges[a].push((b, weight, step));
            self.edges[b].push((a, weight, step));
        }
    }
}

/// Where along segment `a`-`b` the point `p` projects, from 0 to 1.
fn projection(p: Point, a: Point, b: Point) -> f64 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let length_sq = dx * dx + dy * dy;
    if length_sq <= f64::EPSILON {
        return 0.0;
    }
    (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / length_sq).clamp(0.0, 1.0)
}

/// The point a fraction `t` of the way from `a` to `b`.
fn lerp(a: Point, b: Point, t: f64) -> Point {
    (a.0 + t * (b.0 - a.0), a.1 + t * (b.1 - a.1))
}

/// Build the graph of `net`'s copper.
fn net_graph(copper: &BoardCopper, net: &str) -> NetGraph {
    let mut graph = NetGraph {
        nodes: Vec::new(),
        edges: Vec::new(),
        pad_nodes: BTreeMap::new(),
    };
    let runs = (0..copper.runs.len())
        .filter(|&index| copper.runs[index].net == net)
        .collect::<Vec<_>>();
    let ends = |index: usize| [copper.runs[index].start, copper.runs[index].end];

    // A track whose end lands inside another track's copper joins it there
    // (a T-junction), so that track is cut at the nearest point on its
    // centre line.
    for &index in &runs {
        let run = &copper.runs[index];
        if run.mid.is_some() {
            // An arc joins only at its ends.
            let (start, end) = (
                graph.point(&run.layer, run.start),
                graph.point(&run.layer, run.end),
            );
            graph.join(start, end, run.length(), Step::Track(index));
            continue;
        }
        let mut cuts = vec![0.0, 1.0];
        for &other in runs.iter().filter(|&&other| other != index) {
            if copper.runs[other].layer != run.layer {
                continue;
            }
            for end in ends(other) {
                if distance_to_segment(end, run.start, run.end) <= run.width / 2.0 + 1e-9 {
                    cuts.push(projection(end, run.start, run.end));
                }
            }
        }
        cuts.sort_by(f64::total_cmp);
        let points = cuts
            .iter()
            .map(|&t| lerp(run.start, run.end, t))
            .collect::<Vec<_>>();
        for pair in points.windows(2) {
            let (a, b) = (
                graph.point(&run.layer, pair[0]),
                graph.point(&run.layer, pair[1]),
            );
            graph.join(a, b, distance(pair[0], pair[1]), Step::Track(index));
        }
    }
    // Each track end joins the point it touches on another track.
    for &index in &runs {
        for end in ends(index) {
            let layer = copper.runs[index].layer.clone();
            let from = graph.point(&layer, end);
            for &other in runs.iter().filter(|&&other| other != index) {
                let run = &copper.runs[other];
                if run.layer != layer || run.mid.is_some() {
                    continue;
                }
                if distance_to_segment(end, run.start, run.end) <= run.width / 2.0 + 1e-9 {
                    let on = lerp(run.start, run.end, projection(end, run.start, run.end));
                    let to = graph.point(&layer, on);
                    graph.join(from, to, distance(end, on), Step::Joint);
                }
            }
        }
    }
    let points = graph
        .nodes
        .iter()
        .enumerate()
        .filter_map(|(index, node)| match node {
            Node::Point { layer, at } => Some((index, layer.clone(), *at)),
            _ => None,
        })
        .collect::<Vec<_>>();

    // Vias: one node per layer, joined down the barrel.
    let mut via_layers: Vec<(usize, String, Point)> = Vec::new();
    for (via_index, via) in copper
        .vias
        .iter()
        .enumerate()
        .filter(|(_, via)| via.net == net)
    {
        let mut above: Option<(usize, &str)> = None;
        for layer in &via.layers {
            let node = graph.add(Node::ViaLayer {
                layer: layer.clone(),
            });
            if let Some((upper, upper_layer)) = above {
                let barrel = copper
                    .layer_depths
                    .as_ref()
                    .map_or(0.0, |depths| (depths[layer] - depths[upper_layer]).abs());
                graph.join(upper, node, barrel, Step::Barrel(via_index));
            }
            above = Some((node, layer.as_str()));
            for (point, _, at) in points.iter().filter(|(_, on, _)| on == layer) {
                if distance(*at, via.at) <= via.radius + 1e-9 {
                    graph.join(node, *point, 0.0, Step::Joint);
                }
            }
            via_layers.push((node, layer.clone(), via.at));
        }
    }

    // Pads: joined to every track end and via inside their copper on a layer
    // they are on.
    for (pad_index, pad) in copper
        .pads
        .iter()
        .enumerate()
        .filter(|(_, pad)| pad.net == net)
    {
        let node = graph.add(Node::Pad);
        graph.pad_nodes.insert(pad_index, node);
        for (other, layer, at) in points.iter().chain(via_layers.iter()) {
            if pad.on_layer(layer) && pad.distance(*at) <= SAME_POINT {
                graph.join(node, *other, 0.0, Step::Joint);
            }
        }
    }
    graph
}

/// A routed path between two pads.
#[derive(Debug, Clone)]
pub(crate) struct RoutedPath {
    /// Tracks, arcs and via barrels.
    pub length_mm: f64,
    /// Via barrels alone (zero when the stackup is unknown).
    pub via_mm: f64,
    pub vias: usize,
    /// Index into `runs` of every track and arc on the path, in order.
    pub runs: Vec<usize>,
}

/// A node waiting in the shortest-path queue, nearest first.
#[derive(PartialEq)]
struct Queued(f64, usize);

impl Eq for Queued {}

impl Ord for Queued {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reversed, so the binary heap pops the shortest distance first.
        other.0.total_cmp(&self.0).then(other.1.cmp(&self.1))
    }
}

impl PartialOrd for Queued {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Shortest distances from the pads `from` across the graph, with the step
/// that reached each node.
fn shortest_from(graph: &NetGraph, from: &[usize]) -> (Vec<f64>, Vec<Option<(usize, Step)>>) {
    let mut best = vec![f64::INFINITY; graph.nodes.len()];
    let mut came_from: Vec<Option<(usize, Step)>> = vec![None; graph.nodes.len()];
    let mut queue = BinaryHeap::new();
    for pad in from {
        if let Some(&node) = graph.pad_nodes.get(pad) {
            best[node] = 0.0;
            queue.push(Queued(0.0, node));
        }
    }
    while let Some(Queued(so_far, node)) = queue.pop() {
        if so_far > best[node] {
            continue;
        }
        for &(next, weight, step) in &graph.edges[node] {
            let through = so_far + weight;
            if through < best[next] - 1e-12 {
                best[next] = through;
                came_from[next] = Some((node, step));
                queue.push(Queued(through, next));
            }
        }
    }
    (best, came_from)
}

/// The shortest routed path on `net` from any pad in `from` to any pad in
/// `to` (indices into `copper.pads`); `None` when the routing does not join
/// them.
pub(crate) fn routed_path(
    copper: &BoardCopper,
    net: &str,
    from: &[usize],
    to: &[usize],
) -> Option<RoutedPath> {
    let graph = net_graph(copper, net);
    let (best, came_from) = shortest_from(&graph, from);
    let target = to
        .iter()
        .filter_map(|pad| graph.pad_nodes.get(pad).copied())
        .filter(|&node| best[node].is_finite())
        .min_by(|&a, &b| best[a].total_cmp(&best[b]))?;
    let mut path = RoutedPath {
        length_mm: best[target],
        via_mm: 0.0,
        vias: 0,
        runs: Vec::new(),
    };
    let mut vias = BTreeSet::new();
    let mut node = target;
    while let Some((previous, step)) = came_from[node] {
        match step {
            Step::Track(run) => {
                if path.runs.last() != Some(&run) {
                    path.runs.push(run);
                }
            }
            Step::Barrel(via) => {
                vias.insert(via);
                if let (Node::ViaLayer { layer: a, .. }, Node::ViaLayer { layer: b, .. }) =
                    (&graph.nodes[previous], &graph.nodes[node])
                {
                    path.via_mm += copper
                        .layer_depths
                        .as_ref()
                        .map_or(0.0, |depths| (depths[a] - depths[b]).abs());
                }
            }
            Step::Joint => {}
        }
        node = previous;
    }
    path.runs.reverse();
    path.vias = vias.len();
    Some(path)
}

/// The two parts at the ends of `net`: those of its only two pads, else the
/// two pads with the longest routed path between them.
pub(crate) fn end_parts(copper: &BoardCopper, net: &str) -> Option<[String; 2]> {
    let pads = (0..copper.pads.len())
        .filter(|&index| copper.pads[index].net == net)
        .collect::<Vec<_>>();
    if let [a, b] = pads.as_slice() {
        return Some([
            copper.pads[*a].reference.clone(),
            copper.pads[*b].reference.clone(),
        ]);
    }
    let graph = net_graph(copper, net);
    let mut longest: Option<(f64, usize, usize)> = None;
    for &from in &pads {
        let (best, _) = shortest_from(&graph, &[from]);
        for &to in &pads {
            let Some(&node) = graph.pad_nodes.get(&to) else {
                continue;
            };
            let length = best[node];
            if copper.pads[from].reference != copper.pads[to].reference
                && length.is_finite()
                && longest.is_none_or(|(most, _, _)| length > most)
            {
                longest = Some((length, from, to));
            }
        }
    }
    longest.map(|(_, from, to)| {
        [
            copper.pads[from].reference.clone(),
            copper.pads[to].reference.clone(),
        ]
    })
}

// ─── Bump planning ──────────────────────────────────────────────────────────

/// Shape of the bumps.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BumpSettings {
    /// Largest distance a bump stands off the track's line (centre line).
    pub height_mm: f64,
    /// Straight between two bumps, and along each bump's top.
    pub spacing_mm: f64,
    /// Straight kept at each end of the track before the first bump and
    /// after the last.
    pub min_straight_mm: f64,
}

/// Bumps planned on one straight track.
#[derive(Debug, Clone)]
pub(crate) struct BumpPlan {
    /// The new centre line from the track's start to its end.
    pub points: Vec<Point>,
    pub bumps: usize,
    pub height_mm: f64,
    /// Length added over the straight track.
    pub added_mm: f64,
}

/// Plan bumps on the straight track `start`-`end`, standing off towards
/// `side` (a unit vector square to the track), to add `needed_mm`. All bumps
/// share one height: the fewest bumps of at most `settings.height_mm` that
/// add the length exactly, or as many as fit when they cannot. `None` when no
/// bump fits.
pub(crate) fn plan_bumps(
    start: Point,
    end: Point,
    side: Point,
    needed_mm: f64,
    settings: BumpSettings,
) -> Option<BumpPlan> {
    let length = distance(start, end);
    if length <= 0.0 || needed_mm <= 0.0 {
        return None;
    }
    let along = ((end.0 - start.0) / length, (end.1 - start.1) / length);
    let spacing = settings.spacing_mm;
    let room = length - 2.0 * settings.min_straight_mm;
    // Each bump covers 2 * height + spacing of the track; a spacing lies
    // between neighbours.
    let fit = |height: f64| {
        ((room + spacing) / (2.0 * height + 2.0 * spacing))
            .floor()
            .max(0.0) as usize
    };
    let wanted = (needed_mm / (BUMP_GAIN * settings.height_mm)).ceil() as usize;
    let most = fit(settings.height_mm);
    let bumps = wanted.min(most);
    if bumps == 0 {
        return None;
    }
    let height = if wanted <= most {
        needed_mm / (bumps as f64 * BUMP_GAIN)
    } else {
        settings.height_mm
    };
    // Centre the bumps on the track.
    let covered = bumps as f64 * (2.0 * height + spacing) + (bumps - 1) as f64 * spacing;
    let first = (length - covered) / 2.0;
    let on_line = |distance_along: f64, off: f64| {
        (
            start.0 + along.0 * distance_along + side.0 * off,
            start.1 + along.1 * distance_along + side.1 * off,
        )
    };
    let mut points = vec![start];
    for bump in 0..bumps {
        let from = first + bump as f64 * (2.0 * height + 2.0 * spacing);
        // Up at 45 degrees, along the top, down at 45 degrees.
        points.push(on_line(from, 0.0));
        points.push(on_line(from + height, height));
        points.push(on_line(from + height + spacing, height));
        points.push(on_line(from + 2.0 * height + spacing, 0.0));
    }
    points.push(end);
    Some(BumpPlan {
        points,
        bumps,
        height_mm: height,
        added_mm: bumps as f64 * BUMP_GAIN * height,
    })
}

/// Total length of a polyline.
pub(crate) fn polyline_length(points: &[Point]) -> f64 {
    points
        .windows(2)
        .map(|pair| distance(pair[0], pair[1]))
        .sum()
}

/// Everything closer than `clearance_mm` to the parts of `points` that leave
/// the straight track `original` they replace (same net, layer and width),
/// including `edges` (the board outline). Empty when clear.
pub(crate) fn clearance_conflicts(
    copper: &BoardCopper,
    original: &Run,
    points: &[Point],
    clearance_mm: f64,
    edges: &[(Point, Point)],
) -> Vec<String> {
    let (net, layer) = (original.net.as_str(), original.layer.as_str());
    let half = original.width / 2.0;
    let on_baseline = |p: Point| distance_to_segment(p, original.start, original.end) <= 1e-6;
    let mut conflicts = BTreeSet::new();
    let round = |p: Point| format!("({:.3}, {:.3})", p.0, p.1);
    for pair in points.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if on_baseline(a) && on_baseline(b) {
            continue;
        }
        for run in copper
            .runs
            .iter()
            .filter(|run| run.net != net && run.layer == layer)
        {
            let outline = run.outline();
            let gap = outline
                .windows(2)
                .map(|piece| segment_to_segment(a, b, piece[0], piece[1]))
                .fold(f64::INFINITY, f64::min);
            if gap - half - run.width / 2.0 < clearance_mm - 1e-9 {
                conflicts.insert(format!(
                    "track of {} near {}",
                    display_net(&run.net),
                    round(run.start)
                ));
            }
        }
        for via in copper
            .vias
            .iter()
            .filter(|via| via.net != net && via.layers.iter().any(|on| on == layer))
        {
            if distance_to_segment(via.at, a, b) - half - via.radius < clearance_mm - 1e-9 {
                conflicts.insert(format!(
                    "via of {} at {}",
                    display_net(&via.net),
                    round(via.at)
                ));
            }
        }
        for pad in copper
            .pads
            .iter()
            .filter(|pad| pad.net != net && pad.on_layer(layer))
        {
            // Sampled every 25 µm along the new piece.
            let steps = (distance(a, b) / 0.025).ceil().max(1.0) as usize;
            let gap = (0..=steps)
                .map(|step| pad.distance(lerp(a, b, step as f64 / steps as f64)))
                .fold(f64::INFINITY, f64::min);
            if gap - half < clearance_mm - 1e-9 {
                conflicts.insert(format!(
                    "pad {}.{} of {}",
                    pad.reference,
                    pad.number,
                    display_net(&pad.net)
                ));
            }
        }
        for edge in edges {
            if segment_to_segment(a, b, edge.0, edge.1) - half < clearance_mm - 1e-9 {
                conflicts.insert("the board edge".to_string());
            }
        }
    }
    conflicts.into_iter().collect()
}

/// A net name for messages.
fn display_net(net: &str) -> &str {
    if net.is_empty() {
        "no net"
    } else {
        net
    }
}

// ─── Tuning plan ────────────────────────────────────────────────────────────

/// Which way the bumps stand off the track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SideChoice {
    /// Away from the partner line for a pair; else whichever side is clear.
    Auto,
    Left,
    Right,
}

/// What to tune.
#[derive(Debug, Clone)]
pub(crate) struct TuningRequest {
    /// The line to lengthen, or for a pair the two lines (the shorter one is
    /// lengthened).
    pub nets: Vec<String>,
    /// Required with one net.
    pub target_length_mm: Option<f64>,
    /// Parts at the two ends; found from the routing when absent.
    pub ends: Option<[String; 2]>,
    pub segment_uuid: Option<String>,
    pub side: SideChoice,
    pub bumps: BumpSettings,
    pub clearance_mm: f64,
    pub tolerance_mm: f64,
}

/// One line's measured length.
#[derive(Debug, Clone)]
pub(crate) struct LineLength {
    pub net: String,
    pub path: RoutedPath,
}

/// A planned tuning.
#[derive(Debug, Clone)]
pub(crate) struct TuningPlan {
    pub tuned: LineLength,
    pub partner: Option<LineLength>,
    pub ends: [String; 2],
    pub target_length_mm: f64,
    /// `None` when the line is already within tolerance.
    pub change: Option<TrackChange>,
}

/// The track to replace and its bumped replacement.
#[derive(Debug, Clone)]
pub(crate) struct TrackChange {
    /// Index into `runs`.
    pub run: usize,
    pub side: &'static str,
    pub plan: BumpPlan,
    /// Length after the change.
    pub planned_length_mm: f64,
    /// Still missing after the change (zero when it reaches the target).
    pub shortfall_mm: f64,
}

/// Whether other copper of the track's net joins it part way along (not at
/// its ends), which replacing it with bumps would cut off.
fn has_branch(copper: &BoardCopper, index: usize) -> bool {
    let run = &copper.runs[index];
    let inside = |p: Point, reach: f64| {
        distance_to_segment(p, run.start, run.end) <= reach + 1e-9
            && distance(p, run.start) > reach + SAME_POINT
            && distance(p, run.end) > reach + SAME_POINT
    };
    let half = run.width / 2.0;
    copper.runs.iter().enumerate().any(|(other, track)| {
        other != index
            && track.net == run.net
            && track.layer == run.layer
            && (inside(track.start, half + track.width / 2.0)
                || inside(track.end, half + track.width / 2.0))
    }) || copper
        .vias
        .iter()
        .any(|via| via.net == run.net && inside(via.at, half + via.radius))
        || copper.pads.iter().any(|pad| {
            pad.net == run.net
                && pad.on_layer(&run.layer)
                && pad.distance(run.start) > SAME_POINT
                && pad.distance(run.end) > SAME_POINT
                && inside(pad.centre, half + pad.half.0.max(pad.half.1))
        })
}

/// Unit vectors square to the track `start`-`end`: (left, right) as seen on
/// screen walking from start to end, with KiCad's Y pointing down.
fn sides_of(start: Point, end: Point) -> (Point, Point) {
    let length = distance(start, end).max(1e-12);
    let along = ((end.0 - start.0) / length, (end.1 - start.1) / length);
    ((along.1, -along.0), (-along.1, along.0))
}

/// Of `left` and `right`, the side facing away from `partner`'s nearest
/// copper on `layer` (any layer when it has none there).
fn side_away_from(
    copper: &BoardCopper,
    partner: &str,
    layer: &str,
    start: Point,
    end: Point,
) -> Option<(&'static str, Point)> {
    let middle = lerp(start, end, 0.5);
    let nearest = |same_layer: bool| {
        copper
            .runs
            .iter()
            .filter(|run| run.net == partner && (!same_layer || run.layer == layer))
            .flat_map(|run| {
                run.outline()
                    .windows(2)
                    .map(|piece| lerp(piece[0], piece[1], projection(middle, piece[0], piece[1])))
                    .collect::<Vec<_>>()
            })
            .min_by(|a, b| distance(*a, middle).total_cmp(&distance(*b, middle)))
    };
    let towards = nearest(true).or_else(|| nearest(false))?;
    let (left, right) = sides_of(start, end);
    let partner_left = left.0 * (towards.0 - middle.0) + left.1 * (towards.1 - middle.1) > 0.0;
    Some(if partner_left {
        ("right", right)
    } else {
        ("left", left)
    })
}

/// Measure the line(s), pick a track and plan bumps that bring the line to
/// its target, clear of other copper. An `Err` says why it cannot.
pub(crate) fn plan_tuning(
    copper: &BoardCopper,
    request: &TuningRequest,
    edges: &[(Point, Point)],
) -> std::result::Result<TuningPlan, String> {
    let first = &request.nets[0];
    let ends = match &request.ends {
        Some(ends) => ends.clone(),
        None => end_parts(copper, first)
            .ok_or_else(|| format!("{first} is not routed between two parts; name them in ends"))?,
    };
    let measure = |net: &str| -> std::result::Result<LineLength, String> {
        let from = copper.pads_of(net, &ends[0], None);
        let to = copper.pads_of(net, &ends[1], None);
        if from.is_empty() || to.is_empty() {
            return Err(format!(
                "{net} has no pad on {}",
                if from.is_empty() { &ends[0] } else { &ends[1] }
            ));
        }
        let path = routed_path(copper, net, &from, &to).ok_or_else(|| {
            format!(
                "{net} is not routed all the way from {} to {}",
                ends[0], ends[1]
            )
        })?;
        Ok(LineLength {
            net: net.to_string(),
            path,
        })
    };
    let (tuned, partner, target) = match request.nets.as_slice() {
        [_] => {
            let target = request
                .target_length_mm
                .ok_or("give target_length_mm for one net, or a pair to match")?;
            (measure(first)?, None, target)
        }
        [p_net, n_net] => {
            let (p_line, n_line) = (measure(p_net)?, measure(n_net)?);
            if p_line.path.length_mm <= n_line.path.length_mm {
                let target = n_line.path.length_mm;
                (p_line, Some(n_line), target)
            } else {
                let target = p_line.path.length_mm;
                (n_line, Some(p_line), target)
            }
        }
        _ => return Err("name one net or a pair of two".into()),
    };
    let needed = target - tuned.path.length_mm;
    let mut plan = TuningPlan {
        tuned,
        partner,
        ends,
        target_length_mm: target,
        change: None,
    };
    if needed.abs() <= request.tolerance_mm {
        return Ok(plan);
    }
    if needed < 0.0 {
        return Err(format!(
            "{} is already {:.3} mm longer than the target; bumps only add length",
            plan.tuned.net, -needed
        ));
    }

    // Candidate tracks: the one named, else the path's straight tracks,
    // longest first.
    let candidates = match &request.segment_uuid {
        Some(uuid) => {
            let index = (0..copper.runs.len())
                .find(|&index| copper.runs[index].uuid.as_deref() == Some(uuid.as_str()))
                .ok_or_else(|| format!("no track has uuid {uuid}"))?;
            let run = &copper.runs[index];
            if run.net != plan.tuned.net {
                return Err(format!(
                    "track {uuid} is on {}, not {}",
                    display_net(&run.net),
                    plan.tuned.net
                ));
            }
            if run.mid.is_some() {
                return Err(format!("track {uuid} is an arc; pick a straight track"));
            }
            if run.locked {
                return Err(format!("track {uuid} is locked"));
            }
            if has_branch(copper, index) {
                return Err(format!(
                    "another track, via or pad joins track {uuid} part way along; bumps there would cut it off"
                ));
            }
            if !plan.tuned.path.runs.contains(&index) {
                return Err(format!(
                    "track {uuid} is not on the path from {} to {}, so bumps there would not change the length",
                    plan.ends[0], plan.ends[1]
                ));
            }
            vec![index]
        }
        None => {
            let mut runs = plan
                .tuned
                .path
                .runs
                .iter()
                .copied()
                .filter(|&index| {
                    let run = &copper.runs[index];
                    run.mid.is_none() && !run.locked && !has_branch(copper, index)
                })
                .collect::<Vec<_>>();
            runs.sort_by(|&a, &b| copper.runs[b].length().total_cmp(&copper.runs[a].length()));
            runs
        }
    };

    let partner_net = plan.partner.as_ref().map(|line| line.net.clone());
    let mut best: Option<TrackChange> = None;
    let mut refusals: Vec<String> = Vec::new();
    for index in candidates {
        let run = &copper.runs[index];
        let (left, right) = sides_of(run.start, run.end);
        let sides: Vec<(&'static str, Point)> = match (request.side, &partner_net) {
            (SideChoice::Left, _) => vec![("left", left)],
            (SideChoice::Right, _) => vec![("right", right)],
            (SideChoice::Auto, Some(partner)) => {
                side_away_from(copper, partner, &run.layer, run.start, run.end)
                    .into_iter()
                    .collect()
            }
            (SideChoice::Auto, None) => vec![("left", left), ("right", right)],
        };
        let uuid = run.uuid.clone().unwrap_or_default();
        'heights: for scale in [1.0, 0.75, 0.5] {
            let settings = BumpSettings {
                height_mm: request.bumps.height_mm * scale,
                ..request.bumps
            };
            for &(side_name, side) in &sides {
                let Some(bumps) = plan_bumps(run.start, run.end, side, needed, settings) else {
                    // Lower bumps are shorter, so they may still fit.
                    refusals.push(format!(
                        "track {uuid} ({:.2} mm) is too short for a bump",
                        run.length()
                    ));
                    continue 'heights;
                };
                if bumps.height_mm < run.width / 2.0 {
                    refusals.push(format!(
                        "{needed:.3} mm needs a bump only {:.3} mm high, under half the track width",
                        bumps.height_mm
                    ));
                    break 'heights;
                }
                let conflicts =
                    clearance_conflicts(copper, run, &bumps.points, request.clearance_mm, edges);
                if !conflicts.is_empty() {
                    refusals.push(format!(
                        "track {uuid}, {side_name} side, bumps {:.2} mm high: too close to {}",
                        settings.height_mm,
                        conflicts.join(", ")
                    ));
                    continue;
                }
                let change = TrackChange {
                    run: index,
                    side: side_name,
                    planned_length_mm: plan.tuned.path.length_mm - run.length()
                        + polyline_length(&bumps.points),
                    shortfall_mm: (needed - bumps.added_mm).max(0.0),
                    plan: bumps,
                };
                if change.shortfall_mm <= request.tolerance_mm {
                    plan.change = Some(change);
                    return Ok(plan);
                }
                // Not enough room here: keep the best so far and try the
                // next track (lower bumps would add even less).
                if best
                    .as_ref()
                    .is_none_or(|best| change.plan.added_mm > best.plan.added_mm + 1e-9)
                {
                    best = Some(change);
                }
                break 'heights;
            }
        }
    }
    match best {
        Some(change) => {
            plan.change = Some(change);
            Ok(plan)
        }
        None => Err(if refusals.is_empty() {
            format!(
                "{} has no straight unlocked track on its path to put bumps on",
                plan.tuned.net
            )
        } else {
            refusals.dedup();
            format!("no track takes the bumps: {}", refusals.join("; "))
        }),
    }
}

// ─── Tool ───────────────────────────────────────────────────────────────────

/// Tools defined in this module, registered by the toolset that owns them.
pub(crate) fn tools() -> Vec<ToolDef> {
    vec![tool!(
        "tune_pair_length",
        "Lengthen a routed line with 45-degree bumps (an accordion) so it reaches a target \
         length, or so the shorter line of a differential pair matches its partner. Length is \
         measured through the copper from pad to pad (the shortest path through tracks, arcs and \
         vias; stubs do not count; via barrels count when the stackup gives layer thicknesses). \
         The bumps replace one straight track, the one named or else the longest straight track \
         on the path, all of equal height (at most height_mm), each adding about 0.828 x its \
         height. For a pair only the shorter line is bumped, on the side away from its partner. \
         Bumps must clear other nets' tracks, vias and pads and the board edge by clearance_mm; \
         if not, smaller bumps and other tracks are tried. Removing the old track and adding the \
         new ones is one undo step on the live board; run with dry_run first.",
        json!({
            "type": "object",
            "properties": {
                "board": { "type": "string", "description": "Path to the .kicad_pcb file open in KiCad" },
                "net": { "type": "string", "description": "The line to lengthen to target_length_mm" },
                "pair": {
                    "type": "array", "items": { "type": "string" }, "minItems": 2, "maxItems": 2,
                    "description": "[P net, N net]: lengthen the shorter to match the other (instead of net)"
                },
                "target_length_mm": { "type": "number", "description": "With net: the length to reach" },
                "ends": {
                    "type": "array", "items": { "type": "string" }, "minItems": 2, "maxItems": 2,
                    "description": "References of the parts at the two ends of the line, e.g. ['U1', 'J1'] (default: the net's two pads, else the two pads furthest apart through the routing)"
                },
                "segment_uuid": { "type": "string", "description": "The straight track to put the bumps on (default: the longest that takes them)" },
                "side": { "type": "string", "enum": ["auto", "left", "right"], "default": "auto", "description": "Side of the track for the bumps, looking from its start to its end. auto: away from the partner for a pair, else whichever is clear" },
                "height_mm": { "type": "number", "default": 1.0, "description": "Largest bump height, centre line to centre line" },
                "spacing_mm": { "type": "number", "description": "Straight between bumps and along each bump's top (default: 3 x the track width)" },
                "min_straight_mm": { "type": "number", "default": 0.5, "description": "Straight kept at each end of the track" },
                "clearance_mm": { "type": "number", "default": 0.2, "description": "Clearance from the bumps to other nets and the board edge" },
                "tolerance_mm": { "type": "number", "default": 0.02, "description": "A line this close to its target is left alone" },
                "dry_run": { "type": "boolean", "default": false, "description": "Return the planned bumps and resulting length without changing the board" }
            },
            "required": ["board"]
        }),
        |args, ctx| async move { handle_tune_pair_length(args, ctx).await }
    )
    .with_board_access(BoardAccess::LiveOnly)]
}

/// Round to the micrometre for replies.
fn mm(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

/// A list of exactly two non-empty, different names, or `None` when absent.
fn two_names(
    args: &Value,
    field: &str,
) -> std::result::Result<Option<[String; 2]>, CallToolResult> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => match items.as_slice() {
            [Value::String(a), Value::String(b)] if !a.is_empty() && !b.is_empty() && a != b => {
                Ok(Some([a.clone(), b.clone()]))
            }
            _ => Err(invalid_arg(field, "must be two different names")),
        },
        Some(_) => Err(invalid_arg(field, "must be two different names")),
    }
}

/// Read the arguments into a request (the spacing default needs the track,
/// so `spacing_mm` stays `None` until then).
fn read_request(args: &Value) -> std::result::Result<(TuningRequest, Option<f64>), CallToolResult> {
    let number =
        |field: &str, default: Option<f64>| -> std::result::Result<Option<f64>, CallToolResult> {
            match args.get(field) {
                None | Some(Value::Null) => Ok(default),
                Some(value) => match value.as_f64() {
                    Some(v) if v.is_finite() && v > 0.0 => Ok(Some(v)),
                    _ => Err(invalid_arg(
                        field,
                        "must be a positive number of millimetres",
                    )),
                },
            }
        };
    let net = match args.get("net") {
        None | Some(Value::Null) => None,
        Some(Value::String(net)) if !net.is_empty() => Some(net.clone()),
        Some(_) => return Err(invalid_arg("net", "must be a net name")),
    };
    let pair = two_names(args, "pair")?;
    let target_length_mm = number("target_length_mm", None)?;
    let nets = match (net, pair) {
        (Some(net), None) => {
            if target_length_mm.is_none() {
                return Err(invalid_arg(
                    "target_length_mm",
                    "give the length to reach for net",
                ));
            }
            vec![net]
        }
        (None, Some(pair)) => {
            if target_length_mm.is_some() {
                return Err(invalid_arg(
                    "target_length_mm",
                    "a pair is matched to its longer line; give net to tune one line to a length",
                ));
            }
            pair.to_vec()
        }
        _ => {
            return Err(invalid_arg(
                "net",
                "give either net (with target_length_mm) or pair",
            ))
        }
    };
    let side = match args.get("side").and_then(Value::as_str) {
        None | Some("auto") => SideChoice::Auto,
        Some("left") => SideChoice::Left,
        Some("right") => SideChoice::Right,
        Some(_) => return Err(invalid_arg("side", "must be auto, left or right")),
    };
    let segment_uuid = match args.get("segment_uuid") {
        None | Some(Value::Null) => None,
        Some(Value::String(uuid)) if !uuid.is_empty() => Some(uuid.clone()),
        Some(_) => return Err(invalid_arg("segment_uuid", "must be a track uuid")),
    };
    let request = TuningRequest {
        nets,
        target_length_mm,
        ends: two_names(args, "ends")?,
        segment_uuid,
        side,
        bumps: BumpSettings {
            height_mm: number("height_mm", Some(1.0))?.unwrap_or(1.0),
            spacing_mm: 0.0,
            min_straight_mm: number("min_straight_mm", Some(0.5))?.unwrap_or(0.5),
        },
        clearance_mm: number("clearance_mm", Some(0.2))?.unwrap_or(0.2),
        tolerance_mm: number("tolerance_mm", Some(0.02))?.unwrap_or(0.02),
    };
    Ok((request, number("spacing_mm", None)?))
}

/// The spacing to use: as given, else three track widths of the line's
/// widest track on its path (the same for every candidate track).
fn plan_with_spacing(
    copper: &BoardCopper,
    mut request: TuningRequest,
    spacing: Option<f64>,
    edges: &[(Point, Point)],
) -> std::result::Result<TuningPlan, String> {
    request.bumps.spacing_mm = spacing.unwrap_or_else(|| {
        let widest = copper
            .runs
            .iter()
            .filter(|run| request.nets.contains(&run.net))
            .map(|run| run.width)
            .fold(0.0, f64::max);
        (3.0 * widest).max(0.1)
    });
    plan_tuning(copper, &request, edges)
}

/// What the live call did.
struct Outcome {
    plan: TuningPlan,
    copper: BoardCopper,
    via_note: &'static str,
    created: Vec<String>,
    /// The line re-measured after the change.
    after: Option<(f64, Option<f64>)>,
}

/// The `tune_pair_length` tool.
pub(crate) async fn handle_tune_pair_length(
    args: &Value,
    ctx: &ToolContext,
) -> Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let (request, spacing) = match read_request(args) {
        Ok(read) => read,
        Err(refusal) => return Ok(refusal),
    };
    let dry_run = args["dry_run"].as_bool().unwrap_or(false);

    let result = with_board_ipc_classified(ctx, &board, move |client, document| {
        let text = client.save_document_to_string_in(document.clone())?;
        let tree = konnect_sexp::parse_sexp(&text)?;
        let copper = board_copper(&tree);
        let edges = crate::tools::autoroute::board_edges(&text);
        let plan = match plan_with_spacing(&copper, request, spacing, &edges) {
            Ok(plan) => plan,
            Err(reason) => return Ok(Err(reason)),
        };
        let via_note = copper.via_barrel_note();
        let Some(change) = plan.change.clone().filter(|_| !dry_run) else {
            return Ok(Ok(Outcome {
                plan,
                copper,
                via_note,
                created: Vec::new(),
                after: None,
            }));
        };

        let run = copper.runs[change.run].clone();
        let uuid = run.uuid.clone().unwrap_or_default();
        if uuid.is_empty() {
            bail!("the track to replace has no uuid in KiCad's board text");
        }
        // The track must still be there, unchanged, as KiCad holds it now.
        let live = client
            .get_tracks_in(
                document.clone(),
                Some(run.net.as_str()),
                Some(run.layer.as_str()),
            )?
            .into_iter()
            .find(|track| track.uuid == uuid);
        let Some(live) = live else {
            bail!("track {uuid} is no longer on the board");
        };
        if live.locked {
            bail!("track {uuid} is locked");
        }
        let code = client
            .get_nets_in(document.clone())?
            .into_iter()
            .find(|net| net.name == run.net)
            .map(|net| net.netcode)
            .ok_or_else(|| anyhow::anyhow!("KiCad has no net named {}", run.net))?;

        use konnect_ipc::builders::{build_track, pack_any};
        let items = change
            .plan
            .points
            .windows(2)
            .map(|piece| {
                pack_any(
                    &build_track(
                        &run.net, code, &run.layer, run.width, piece[0].0, piece[0].1, piece[1].0,
                        piece[1].1,
                    ),
                    "kiapi.board.types.Track",
                )
            })
            .collect::<Vec<_>>();
        let expected = items.len();
        // The old track goes and the bumped one comes in the same commit, so
        // it is one undo step and the line is never left broken.
        let created = client.run_commit(&format!("Tune length of {}", run.net), |client| {
            client.delete_items_in(document.clone(), vec![uuid.clone()])?;
            let created = client.create_items_in_returning(document.clone(), items)?;
            if created.len() != expected {
                bail!("KiCad created {} of {expected} bump tracks", created.len());
            }
            crate::tools::autoroute::created_ids_of(&created)
        })?;

        // Readback: the new tracks are there, the old one is gone, and the
        // line measures what was planned.
        let present = client
            .get_tracks_in(document.clone(), Some(run.net.as_str()), None)?
            .into_iter()
            .map(|track| track.uuid)
            .collect::<BTreeSet<_>>();
        let missing = created.iter().filter(|id| !present.contains(*id)).count();
        if missing > 0 || present.contains(&uuid) {
            bail!(
                "KiCad accepted the change but the readback does not match ({missing} new track(s) \
                 missing{}). Press Ctrl+Z once in the PCB editor to undo it, then retry",
                if present.contains(&uuid) { ", old track still present" } else { "" }
            );
        }
        let after_tree = konnect_sexp::parse_sexp(&client.save_document_to_string_in(document)?)?;
        let after_copper = board_copper(&after_tree);
        let remeasure = |net: &str| {
            let from = after_copper.pads_of(net, &plan.ends[0], None);
            let to = after_copper.pads_of(net, &plan.ends[1], None);
            routed_path(&after_copper, net, &from, &to).map(|path| path.length_mm)
        };
        let after = remeasure(&plan.tuned.net).map(|tuned| {
            (
                tuned,
                plan.partner
                    .as_ref()
                    .and_then(|partner| remeasure(&partner.net)),
            )
        });
        Ok(Ok(Outcome {
            plan,
            copper,
            via_note,
            created,
            after,
        }))
    })
    .await?;

    let outcome = match result {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(reason)) => {
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::HandlerError {
                    reason: reason.clone(),
                },
                format!("Length tuning not possible: {reason}. Nothing was changed."),
            ))
        }
        Err(failure) => {
            let reason = failure.message().to_string();
            let text = if reason.contains("AS_BUSY") || reason.contains("not running") {
                crate::tools::live_board_failure_text(&reason)
            } else {
                format!("Length tuning refused: {reason}")
            };
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::HandlerError { reason },
                text,
            ));
        }
    };
    Ok(CallToolResult::json(&tuning_reply(&outcome, dry_run)))
}

/// The reply for a planned or applied tuning.
fn tuning_reply(outcome: &Outcome, dry_run: bool) -> Value {
    let plan = &outcome.plan;
    let partner_length = plan.partner.as_ref().map(|line| line.path.length_mm);
    let change = plan.change.as_ref().map(|change| {
        let run = &outcome.copper.runs[change.run];
        json!({
            "segment": {
                "uuid": run.uuid,
                "layer": run.layer,
                "width_mm": run.width,
                "start": [mm(run.start.0), mm(run.start.1)],
                "end": [mm(run.end.0), mm(run.end.1)],
                "length_mm": mm(run.length()),
            },
            "side": change.side,
            "bumps": change.plan.bumps,
            "bump_height_mm": mm(change.plan.height_mm),
            "added_length_mm": mm(change.plan.added_mm),
            "planned_length_mm": mm(change.planned_length_mm),
            "planned_skew_mm": partner_length.map(|partner| mm((partner - change.planned_length_mm).abs())),
            "shortfall_mm": mm(change.shortfall_mm),
            "path": change.plan.points.iter().map(|p| [mm(p.0), mm(p.1)]).collect::<Vec<_>>(),
        })
    });
    let after = outcome.after.map(|(tuned, partner)| {
        json!({
            "length_mm": mm(tuned),
            "partner_length_mm": partner.map(mm),
            "skew_mm": partner.map(|partner| mm((partner - tuned).abs())),
        })
    });
    json!({
        "dry_run": dry_run,
        "net": plan.tuned.net,
        "partner": plan.partner.as_ref().map(|line| &line.net),
        "ends": plan.ends,
        "length_mm": mm(plan.tuned.path.length_mm),
        "partner_length_mm": partner_length.map(mm),
        "skew_mm": partner_length.map(|partner| mm((partner - plan.tuned.path.length_mm).abs())),
        "target_length_mm": mm(plan.target_length_mm),
        "via_barrels": outcome.via_note,
        "already_within_tolerance": plan.change.is_none(),
        "change": change,
        "tracks_created": outcome.created.len(),
        "after": after,
        "undo": if outcome.created.is_empty() { None } else { Some("One step: Ctrl+Z in the PCB editor") },
        "next": if plan.change.is_some() && dry_run {
            "Run again without dry_run to make the change, then run_drc"
        } else {
            "run_drc"
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A square SMD pad on F.Cu.
    fn pad(reference: &str, number: &str, net: &str, at: Point) -> PadCopper {
        PadCopper::from_ipc(
            reference,
            &konnect_ipc::IpcPad {
                uuid: None,
                number: number.into(),
                x: at.0,
                y: at.1,
                net: net.into(),
                layers: vec!["F.Cu".into()],
                pad_type: Some("smd".into()),
                rotation_deg: None,
                shape: Some("rect".into()),
                size: Some(konnect_ipc::IpcVector2 { x: 0.5, y: 0.5 }),
                drill: None,
                copper_layers: Vec::new(),
            },
        )
    }

    fn track(net: &str, layer: &str, start: Point, end: Point, uuid: &str) -> Run {
        Run {
            net: net.into(),
            layer: layer.into(),
            start,
            end,
            mid: None,
            width: 0.2,
            uuid: Some(uuid.into()),
            locked: false,
        }
    }

    #[test]
    fn a_stub_does_not_add_to_the_length() {
        let copper = BoardCopper {
            runs: vec![
                track("A", "F.Cu", (0.0, 0.0), (10.0, 0.0), "t1"),
                // A stub off the middle of t1, to a test point.
                track("A", "F.Cu", (5.0, 0.0), (5.0, 4.0), "stub"),
            ],
            pads: vec![
                pad("U1", "1", "A", (0.0, 0.0)),
                pad("J1", "1", "A", (10.0, 0.0)),
                pad("TP1", "1", "A", (5.0, 4.0)),
            ],
            ..BoardCopper::default()
        };
        let path = routed_path(&copper, "A", &[0], &[1]).unwrap();
        assert!((path.length_mm - 10.0).abs() < 1e-9, "{path:?}");
        assert_eq!(path.runs, vec![0]);
        // The test point is reached through the T-junction.
        let to_stub = routed_path(&copper, "A", &[0], &[2]).unwrap();
        assert!((to_stub.length_mm - 9.0).abs() < 1e-9);
        // The ends are the two pads furthest apart through the routing.
        assert_eq!(
            end_parts(&copper, "A").unwrap(),
            ["U1".to_string(), "J1".to_string()]
        );
    }

    #[test]
    fn a_gap_in_the_routing_has_no_length() {
        let copper = BoardCopper {
            runs: vec![
                track("A", "F.Cu", (0.0, 0.0), (4.0, 0.0), "t1"),
                track("A", "F.Cu", (6.0, 0.0), (10.0, 0.0), "t2"),
            ],
            pads: vec![
                pad("U1", "1", "A", (0.0, 0.0)),
                pad("J1", "1", "A", (10.0, 0.0)),
            ],
            ..BoardCopper::default()
        };
        assert!(routed_path(&copper, "A", &[0], &[1]).is_none());
    }

    #[test]
    fn vias_join_layers_and_add_their_barrel_when_the_stackup_is_known() {
        let mut copper = BoardCopper {
            runs: vec![
                track("A", "F.Cu", (0.0, 0.0), (5.0, 0.0), "t1"),
                track("A", "B.Cu", (5.0, 0.0), (5.0, 3.0), "t2"),
                track("A", "F.Cu", (5.0, 3.0), (8.0, 3.0), "t3"),
            ],
            vias: vec![
                ViaJoint {
                    net: "A".into(),
                    at: (5.0, 0.0),
                    radius: 0.3,
                    layers: vec!["F.Cu".into(), "In1.Cu".into(), "B.Cu".into()],
                },
                ViaJoint {
                    net: "A".into(),
                    at: (5.0, 3.0),
                    radius: 0.3,
                    layers: vec!["F.Cu".into(), "In1.Cu".into(), "B.Cu".into()],
                },
            ],
            pads: vec![
                pad("U1", "1", "A", (0.0, 0.0)),
                pad("J1", "1", "A", (8.0, 3.0)),
            ],
            layer_depths: None,
        };
        let path = routed_path(&copper, "A", &[0], &[1]).unwrap();
        assert!((path.length_mm - 11.0).abs() < 1e-9);
        assert_eq!(path.vias, 2);
        copper.layer_depths = Some(
            [("F.Cu", 0.0), ("In1.Cu", 0.5), ("B.Cu", 1.5)]
                .into_iter()
                .map(|(layer, depth)| (layer.to_string(), depth))
                .collect(),
        );
        let path = routed_path(&copper, "A", &[0], &[1]).unwrap();
        assert!((path.length_mm - 14.0).abs() < 1e-9, "{path:?}");
        assert!((path.via_mm - 3.0).abs() < 1e-9);
    }

    #[test]
    fn an_arc_counts_its_length_along_the_curve() {
        let mut arc = track("A", "F.Cu", (0.0, 0.0), (2.0, 0.0), "a1");
        arc.mid = Some((1.0, -1.0));
        let copper = BoardCopper {
            runs: vec![arc],
            pads: vec![
                pad("U1", "1", "A", (0.0, 0.0)),
                pad("J1", "1", "A", (2.0, 0.0)),
            ],
            ..BoardCopper::default()
        };
        let path = routed_path(&copper, "A", &[0], &[1]).unwrap();
        assert!((path.length_mm - std::f64::consts::PI).abs() < 1e-9);
    }

    #[test]
    fn bumps_add_their_gain_and_keep_45_degree_corners() {
        let settings = BumpSettings {
            height_mm: 1.0,
            spacing_mm: 0.6,
            min_straight_mm: 0.5,
        };
        let plan = plan_bumps((0.0, 0.0), (20.0, 0.0), (0.0, -1.0), 2.0, settings).unwrap();
        // 2.0 mm needs three bumps of 1 mm (0.828 each); all three are made
        // lower to add exactly 2.0.
        assert_eq!(plan.bumps, 3);
        assert!((plan.added_mm - 2.0).abs() < 1e-9);
        assert!((polyline_length(&plan.points) - 22.0).abs() < 1e-9);
        assert_eq!(plan.points.first(), Some(&(0.0, 0.0)));
        assert_eq!(plan.points.last(), Some(&(20.0, 0.0)));
        for piece in plan.points.windows(2) {
            let (dx, dy) = (piece[1].0 - piece[0].0, piece[1].1 - piece[0].1);
            let flat = dy.abs() < 1e-9;
            let diagonal = (dx.abs() - dy.abs()).abs() < 1e-9;
            assert!(flat || diagonal, "{piece:?}");
            // Every bump stands off to the given side (negative y here).
            assert!(piece[0].1 <= 1e-9);
        }
        assert!(plan.points[0].0 + 0.5 <= plan.points[1].0 + 1e-9);
    }

    #[test]
    fn a_short_track_takes_what_fits() {
        let settings = BumpSettings {
            height_mm: 1.0,
            spacing_mm: 0.5,
            min_straight_mm: 0.5,
        };
        // Room for one 1 mm bump (2.5 mm long) in 3.5 mm minus the ends.
        let plan = plan_bumps((0.0, 0.0), (3.5, 0.0), (0.0, 1.0), 5.0, settings).unwrap();
        assert_eq!(plan.bumps, 1);
        assert!((plan.added_mm - BUMP_GAIN).abs() < 1e-9);
        assert!(plan_bumps((0.0, 0.0), (2.0, 0.0), (0.0, 1.0), 5.0, settings).is_none());
    }

    /// A pair from U1 to J1: P straight along y = 0, N along y = 0.5 with a
    /// 2 mm detour at its far end, so P is the shorter.
    fn pair_board() -> BoardCopper {
        BoardCopper {
            runs: vec![
                track("D_P", "F.Cu", (0.0, 0.0), (20.0, 0.0), "p1"),
                track("D_N", "F.Cu", (0.0, 0.5), (20.0, 0.5), "n1"),
                track("D_N", "F.Cu", (20.0, 0.5), (21.0, 0.5), "n2"),
                track("D_N", "F.Cu", (21.0, 0.5), (21.0, 1.5), "n3"),
                track("D_N", "F.Cu", (21.0, 1.5), (20.0, 1.5), "n4"),
            ],
            pads: vec![
                pad("U1", "1", "D_P", (0.0, 0.0)),
                pad("U1", "2", "D_N", (0.0, 0.5)),
                pad("J1", "1", "D_P", (20.0, 0.0)),
                pad("J1", "2", "D_N", (20.0, 1.5)),
            ],
            ..BoardCopper::default()
        }
    }

    fn pair_request() -> TuningRequest {
        TuningRequest {
            nets: vec!["D_P".into(), "D_N".into()],
            target_length_mm: None,
            ends: None,
            segment_uuid: None,
            side: SideChoice::Auto,
            bumps: BumpSettings {
                height_mm: 1.0,
                spacing_mm: 0.6,
                min_straight_mm: 0.5,
            },
            clearance_mm: 0.15,
            tolerance_mm: 0.02,
        }
    }

    #[test]
    fn the_shorter_line_of_a_pair_is_bumped_away_from_its_partner() {
        let copper = pair_board();
        let plan = plan_tuning(&copper, &pair_request(), &[]).unwrap();
        assert_eq!(plan.tuned.net, "D_P");
        assert!((plan.tuned.path.length_mm - 20.0).abs() < 1e-9);
        assert!((plan.target_length_mm - 23.0).abs() < 1e-9);
        let change = plan.change.unwrap();
        assert_eq!(copper.runs[change.run].uuid.as_deref(), Some("p1"));
        // N is below (larger y), so the bumps go up (smaller y): "left"
        // walking from x = 0 to x = 20.
        assert_eq!(change.side, "left");
        assert!(change.plan.points.iter().all(|p| p.1 <= 1e-9));
        assert!((change.planned_length_mm - 23.0).abs() < 1e-9);
        assert!(change.shortfall_mm < 1e-9);
    }

    #[test]
    fn bumps_that_would_hit_other_copper_are_refused_or_made_smaller() {
        let mut copper = pair_board();
        // Another net 1 mm above P: full 1 mm bumps would touch it.
        copper
            .runs
            .push(track("X", "F.Cu", (0.0, -1.0), (20.0, -1.0), "x1"));
        let plan = plan_tuning(&copper, &pair_request(), &[]).unwrap();
        let change = plan.change.unwrap();
        assert!(change.plan.height_mm <= 0.5 + 1e-9, "{:?}", change.plan);
        let conflicts =
            clearance_conflicts(&copper, &copper.runs[0], &change.plan.points, 0.15, &[]);
        assert!(conflicts.is_empty(), "{conflicts:?}");
        // With X at 0.4 mm nothing fits.
        copper.runs.last_mut().unwrap().start.1 = -0.4;
        copper.runs.last_mut().unwrap().end.1 = -0.4;
        let refusal = plan_tuning(&copper, &pair_request(), &[]).unwrap_err();
        assert!(refusal.contains("too close to track of X"), "{refusal}");
    }

    #[test]
    fn a_track_with_a_branch_part_way_along_is_not_bumped() {
        let mut copper = pair_board();
        // A stub upwards off the middle of P, to a test point.
        copper
            .runs
            .push(track("D_P", "F.Cu", (10.0, 0.0), (10.0, -3.0), "stub"));
        copper.pads.push(pad("TP1", "1", "D_P", (10.0, -3.0)));
        let mut request = pair_request();
        request.ends = Some(["U1".into(), "J1".into()]);
        assert!(plan_tuning(&copper, &request, &[]).is_err());
        request.segment_uuid = Some("p1".into());
        assert!(plan_tuning(&copper, &request, &[])
            .unwrap_err()
            .contains("part way"));
    }

    #[test]
    fn one_net_needs_a_target_and_cannot_be_shortened() {
        let copper = pair_board();
        let mut request = pair_request();
        request.nets = vec!["D_P".into()];
        request.target_length_mm = Some(21.0);
        let plan = plan_tuning(&copper, &request, &[]).unwrap();
        assert!((plan.change.unwrap().planned_length_mm - 21.0).abs() < 1e-9);
        request.target_length_mm = Some(19.0);
        assert!(plan_tuning(&copper, &request, &[])
            .unwrap_err()
            .contains("longer"));
    }

    #[test]
    fn the_board_text_is_read_into_copper() {
        let text = r#"(kicad_pcb
          (layers (0 "F.Cu" signal) (4 "In1.Cu" signal) (2 "B.Cu" signal))
          (setup (stackup
            (layer "F.Cu" (type "copper") (thickness 0.035))
            (layer "dielectric 1" (type "prepreg") (thickness 0.1))
            (layer "In1.Cu" (type "copper") (thickness 0.035))
            (layer "dielectric 2" (type "core") (thickness 1.2) (thickness 0.1))
            (layer "B.Cu" (type "copper") (thickness 0.035))))
          (footprint "R" (layer "F.Cu") (at 10 10 90)
            (property "Reference" "R1")
            (pad "1" smd rect (at -1 0 90) (size 0.6 0.5) (layers "F.Cu" "F.Mask") (net "A"))
            (pad "2" thru_hole circle (at 1 0 90) (size 1 1) (layers "*.Cu") (net "B")))
          (segment (start 10 9) (end 20 9) (width 0.2) (layer "F.Cu") (net "A") (uuid "s1"))
          (arc (start 20 9) (mid 21 10) (end 20 11) (width 0.2) (layer "F.Cu") (net "A") (uuid "a1") (locked yes))
          (via (at 20 11) (size 0.6) (drill 0.3) (layers "F.Cu" "B.Cu") (net "A") (uuid "v1")))"#;
        let copper = board_copper(&konnect_sexp::parse_sexp(text).unwrap());
        assert_eq!(copper.runs.len(), 2);
        assert!(copper.runs[1].mid.is_some() && copper.runs[1].locked);
        assert_eq!(copper.vias[0].layers, vec!["F.Cu", "In1.Cu", "B.Cu"]);
        let depths = copper.layer_depths.as_ref().unwrap();
        assert!((depths["B.Cu"] - (0.035 + 0.1 + 0.035 + 1.3 + 0.0175)).abs() < 1e-9);
        assert_eq!(copper.pads.len(), 2);
        // Pad 1 at local (-1, 0) of a part turned 90 degrees lands above it.
        assert!((copper.pads[0].centre.0 - 10.0).abs() < 1e-9);
        assert!(
            (copper.pads[0].centre.1 - 11.0).abs() < 1e-9
                || (copper.pads[0].centre.1 - 9.0).abs() < 1e-9
        );
        assert!(copper.pads[1].on_layer("In1.Cu"));
        assert_eq!(copper.pads[0].net, "A");
    }
}
