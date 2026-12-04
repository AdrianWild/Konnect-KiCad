//! `find_pour_fragments`: pieces of a copper pour that routing has cut off from
//! the rest of their net.
//!
//! KiCad's DRC reports such a piece only as an unconnected zone-to-zone item
//! placed at the zone's origin, which does not say where the piece is. This
//! reads the fill as KiCad last computed it from the live board, joins every
//! pour piece, via, pad and track of a net that touch, and reports each group
//! that is not part of the net's largest body of copper: where it is, how big,
//! and which pads it carries. It can then add one through via per group that
//! lands on the net's main pour on another layer, in one undo step.

use super::autoroute::{
    board_edges, created_ids_of, distance_to_segment, flatten_arc, inside, polygon_edges,
    PadCopper, Point,
};
use crate::mcp::{error::ToolErrorKind, protocol::CallToolResult};
use crate::tools::{get_path, invalid_arg, with_board_ipc_classified, ToolContext};
use anyhow::{bail, Result};
use konnect_ipc::{IpcPad, IpcTrack, IpcTrackArc, IpcVector2, IpcVia, IpcZone};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// How close two pieces of copper must be to count as touching, in mm.
const TOUCH_MM: f64 = 1e-3;

/// What the board holds, as read from KiCad.
#[derive(Debug, Default)]
pub(crate) struct PourBoard {
    /// Every footprint pad, with the reference of the part it belongs to.
    pub pads: Vec<(String, IpcPad)>,
    pub tracks: Vec<IpcTrack>,
    pub arcs: Vec<IpcTrackArc>,
    pub vias: Vec<IpcVia>,
    pub zones: Vec<IpcZone>,
    /// The board outline as straight edges; empty when it was not read.
    pub edges: Vec<(Point, Point)>,
}

/// An axis-aligned box as `(min_x, min_y, max_x, max_y)`.
type BBox = (f64, f64, f64, f64);

/// The smallest box holding every point.
fn bbox_of(points: impl IntoIterator<Item = Point>) -> BBox {
    points.into_iter().fold(
        (
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        ),
        |(min_x, min_y, max_x, max_y), (x, y)| {
            (min_x.min(x), min_y.min(y), max_x.max(x), max_y.max(y))
        },
    )
}

/// Whether a point lies inside the box grown by `margin` on every side. A
/// cheap test to run before the exact polygon checks.
fn near(bbox: BBox, point: Point, margin: f64) -> bool {
    let (min_x, min_y, max_x, max_y) = bbox;
    point.0 >= min_x - margin
        && point.0 <= max_x + margin
        && point.1 >= min_y - margin
        && point.1 <= max_y + margin
}

/// Copper layer order: F.Cu, In1.Cu, In2.Cu, …, B.Cu.
pub(crate) fn copper_rank(layer: &str) -> Option<u32> {
    match layer {
        "F.Cu" => Some(0),
        "B.Cu" => Some(u32::MAX),
        _ => layer.strip_prefix("In")?.strip_suffix(".Cu")?.parse().ok(),
    }
}

/// Whether a via's barrel reaches a copper layer. A span Konnect cannot read
/// is taken as through.
pub(crate) fn via_reaches(via: &IpcVia, layer: &str) -> bool {
    if via.via_type == "through" {
        return true;
    }
    match (
        copper_rank(&via.start_layer),
        copper_rank(&via.end_layer),
        copper_rank(layer),
    ) {
        (Some(start), Some(end), Some(target)) => {
            start.min(end) <= target && target <= start.max(end)
        }
        _ => true,
    }
}

/// Half a via's outer diameter, taking 0.6 mm when KiCad does not give one.
pub(crate) fn via_radius(via: &IpcVia) -> f64 {
    via.diameter.unwrap_or(0.6) / 2.0
}

/// One filled polygon of a pour on one layer.
#[derive(Debug, Clone)]
pub(crate) struct Piece {
    /// UUID of the zone the piece belongs to.
    pub zone_uuid: String,
    pub zone_name: String,
    pub layer: String,
    /// Edges of the outer ring and of every hole, for even-odd tests.
    pub edges: Vec<(Point, Point)>,
    /// Every corner of the outer ring and the holes.
    pub vertices: Vec<Point>,
    pub bbox: BBox,
    /// Copper area: the outer ring less its holes.
    pub area_mm2: f64,
}

impl Piece {
    /// Distance from a point to the nearest edge of the piece, inside or out.
    pub(crate) fn edge_distance(&self, point: Point) -> f64 {
        self.edges
            .iter()
            .map(|&(start, end)| distance_to_segment(point, start, end))
            .fold(f64::INFINITY, f64::min)
    }

    /// Inside the copper with at least `margin` of it all round.
    pub(crate) fn holds(&self, point: Point, margin: f64) -> bool {
        near(self.bbox, point, 0.0)
            && inside(point, &self.edges)
            && self.edge_distance(point) >= margin
    }
}

/// Area of a closed ring by the shoelace formula; the sign gives the winding.
fn signed_area(ring: &[IpcVector2]) -> f64 {
    (0..ring.len())
        .map(|i| {
            let (this, next) = (&ring[i], &ring[(i + 1) % ring.len()]);
            this.x * next.y - next.x * this.y
        })
        .sum::<f64>()
        / 2.0
}

/// A track segment, or a straight piece of a flattened arc.
#[derive(Debug, Clone)]
pub(crate) struct Segment {
    pub(crate) net: String,
    pub(crate) layer: String,
    pub(crate) start: Point,
    pub(crate) end: Point,
    /// Half the track width.
    pub(crate) half_width: f64,
}

/// Every track and arc on the board as straight segments.
pub(crate) fn segments(board: &PourBoard) -> Vec<Segment> {
    let mut all = board
        .tracks
        .iter()
        .map(|track| Segment {
            net: track.net_name.clone(),
            layer: track.layer.clone(),
            start: (track.start.x, track.start.y),
            end: (track.end.x, track.end.y),
            half_width: track.width / 2.0,
        })
        .collect::<Vec<_>>();
    for arc in &board.arcs {
        let points = flatten_arc(
            (arc.start.x, arc.start.y),
            (arc.mid.x, arc.mid.y),
            (arc.end.x, arc.end.y),
        );
        all.extend(points.windows(2).map(|pair| Segment {
            net: arc.net_name.clone(),
            layer: arc.layer.clone(),
            start: pair[0],
            end: pair[1],
            half_width: arc.width / 2.0,
        }));
    }
    all
}

/// Disjoint sets over item indexes: items joined directly or through others
/// end up with the same root.
pub(crate) struct UnionFind {
    /// Each item's parent; a root is its own parent.
    parent: Vec<usize>,
}

impl UnionFind {
    /// `size` items, each in a set of its own.
    fn new(size: usize) -> Self {
        Self {
            parent: (0..size).collect(),
        }
    }

    /// The root of the set holding `item`. Halves the path on the way up so
    /// later lookups are quicker.
    pub(crate) fn find(&mut self, mut item: usize) -> usize {
        while self.parent[item] != item {
            self.parent[item] = self.parent[self.parent[item]];
            item = self.parent[item];
        }
        item
    }

    /// Put the sets holding `first` and `second` together.
    fn join(&mut self, first: usize, second: usize) {
        let (first_root, second_root) = (self.find(first), self.find(second));
        if first_root != second_root {
            self.parent[first_root] = second_root;
        }
    }
}

/// Pour pieces of one net that are joined to each other and not to the net's
/// main body of copper.
#[derive(Debug, Clone)]
pub(crate) struct CutOff {
    pub net: String,
    /// Indexes into [`Analysis::pieces`], largest first.
    pub pieces: Vec<usize>,
    /// `REF.pad` of every pad in the group.
    pub pads: Vec<String>,
    /// How many vias are joined to the group.
    pub vias: usize,
    /// How many track segments are joined to the group.
    pub tracks: usize,
}

/// The result of grouping every checked net's copper.
#[derive(Debug, Default)]
pub(crate) struct Analysis {
    /// Nets that have at least one filled pour.
    pub nets_checked: Vec<String>,
    /// Every pour piece of every checked net.
    pub pieces: Vec<Piece>,
    pub cut_off: Vec<CutOff>,
    /// Per net, the pieces of its main body of copper.
    pub main: BTreeMap<String, Vec<usize>>,
    /// Copper zones with no fill to read.
    pub unfilled: Vec<Value>,
}

/// A copper zone's fill as KiCad last computed it, one piece per filled
/// polygon on each layer.
pub(crate) fn zone_pieces(zone: &IpcZone) -> Vec<Piece> {
    let mut pieces = Vec::new();
    for (layer, polygons) in &zone.fill {
        // Each polygon is its outer ring followed by its holes.
        for rings in polygons {
            let Some(outer) = rings.first().filter(|ring| ring.len() >= 3) else {
                continue;
            };
            let vertices = rings
                .iter()
                .flatten()
                .map(|vertex| (vertex.x, vertex.y))
                .collect::<Vec<_>>();
            let area = signed_area(outer).abs()
                - rings[1..]
                    .iter()
                    .map(|hole| signed_area(hole).abs())
                    .sum::<f64>();
            pieces.push(Piece {
                zone_uuid: zone.uuid.clone(),
                zone_name: zone.name.clone(),
                layer: layer.clone(),
                edges: rings.iter().flat_map(|ring| polygon_edges(ring)).collect(),
                bbox: bbox_of(vertices.iter().copied()),
                vertices,
                area_mm2: area.max(0.0),
            });
        }
    }
    pieces
}

/// Where each kind of item starts in the single index range [`join_net`]
/// uses: pieces from 0, then vias, then pads, then segments.
pub(crate) struct ItemLayout {
    pub(crate) first_via: usize,
    pub(crate) first_pad: usize,
    pub(crate) first_segment: usize,
    /// One past the last segment: the number of items in all.
    pub(crate) item_count: usize,
}

impl ItemLayout {
    pub(crate) fn new(pieces: usize, vias: usize, pads: usize, segments: usize) -> Self {
        let first_via = pieces;
        let first_pad = first_via + vias;
        let first_segment = first_pad + pads;
        Self {
            first_via,
            first_pad,
            first_segment,
            item_count: first_segment + segments,
        }
    }
}

/// Join a net's copper by what touches what. Indexes run pieces, then vias,
/// then pads, then segments (see [`ItemLayout`]).
pub(crate) fn join_net(
    pieces: &[&Piece],
    vias: &[&IpcVia],
    net_pads: &[&PadCopper],
    net_segments: &[&Segment],
) -> UnionFind {
    let layout = ItemLayout::new(pieces.len(), vias.len(), net_pads.len(), net_segments.len());
    let mut groups = UnionFind::new(layout.item_count);

    // Pour pieces against vias, pads and tracks on their layer.
    for (piece_index, piece) in pieces.iter().enumerate() {
        for (via_index, via) in vias.iter().enumerate() {
            let centre = (via.position.x, via.position.y);
            let radius = via_radius(via);
            if via_reaches(via, &piece.layer)
                && near(piece.bbox, centre, radius)
                && (inside(centre, &piece.edges) || piece.edge_distance(centre) <= radius)
            {
                groups.join(piece_index, layout.first_via + via_index);
            }
        }
        for (pad_index, pad) in net_pads.iter().enumerate() {
            // Centre to corner: no copper of the pad is further out.
            let reach = pad.half.0.hypot(pad.half.1);
            if !pad.on_layer(&piece.layer) || !near(piece.bbox, pad.centre, reach) {
                continue;
            }
            // A thermal relief leaves the pad out of the fill and reaches
            // it with spokes, whose ends lie inside the pad.
            let touches = inside(pad.centre, &piece.edges)
                || piece.vertices.iter().any(|&vertex| {
                    (vertex.0 - pad.centre.0).hypot(vertex.1 - pad.centre.1) <= reach + TOUCH_MM
                        && pad.distance(vertex) <= TOUCH_MM
                });
            if touches {
                groups.join(piece_index, layout.first_pad + pad_index);
            }
        }
        for (segment_index, segment) in net_segments.iter().enumerate() {
            if segment.layer != piece.layer {
                continue;
            }
            // A track joins the pour when either end or its middle is inside.
            let middle = (
                (segment.start.0 + segment.end.0) / 2.0,
                (segment.start.1 + segment.end.1) / 2.0,
            );
            if [segment.start, segment.end, middle]
                .into_iter()
                .any(|point| near(piece.bbox, point, 0.0) && inside(point, &piece.edges))
            {
                groups.join(piece_index, layout.first_segment + segment_index);
            }
        }
    }
    // Vias against pads and track ends.
    for (via_index, via) in vias.iter().enumerate() {
        let centre = (via.position.x, via.position.y);
        let radius = via_radius(via);
        for (pad_index, pad) in net_pads.iter().enumerate() {
            // An SMD pad is on an outer layer only, which the via must reach.
            let reaches = if pad.smd {
                ["F.Cu", "B.Cu"]
                    .into_iter()
                    .any(|layer| pad.on_layer(layer) && via_reaches(via, layer))
            } else {
                true
            };
            if reaches && pad.distance(centre) <= radius {
                groups.join(layout.first_via + via_index, layout.first_pad + pad_index);
            }
        }
        for (segment_index, segment) in net_segments.iter().enumerate() {
            if via_reaches(via, &segment.layer)
                && [segment.start, segment.end]
                    .into_iter()
                    .any(|end| (end.0 - centre.0).hypot(end.1 - centre.1) <= radius)
            {
                groups.join(
                    layout.first_via + via_index,
                    layout.first_segment + segment_index,
                );
            }
        }
    }
    // Segments against pads and against each other.
    for (segment_index, segment) in net_segments.iter().enumerate() {
        for (pad_index, pad) in net_pads.iter().enumerate() {
            if pad.on_layer(&segment.layer)
                && [segment.start, segment.end]
                    .into_iter()
                    .any(|end| pad.distance(end) <= TOUCH_MM)
            {
                groups.join(
                    layout.first_pad + pad_index,
                    layout.first_segment + segment_index,
                );
            }
        }
        // Two segments touch when an end of either lies on the other.
        for (other_index, other) in net_segments.iter().enumerate().skip(segment_index + 1) {
            if other.layer == segment.layer
                && (distance_to_segment(segment.start, other.start, other.end) <= TOUCH_MM
                    || distance_to_segment(segment.end, other.start, other.end) <= TOUCH_MM
                    || distance_to_segment(other.start, segment.start, segment.end) <= TOUCH_MM
                    || distance_to_segment(other.end, segment.start, segment.end) <= TOUCH_MM)
            {
                groups.join(
                    layout.first_segment + segment_index,
                    layout.first_segment + other_index,
                );
            }
        }
    }
    groups
}

/// Group every net's pour pieces, vias, pads and tracks by what touches what,
/// and list the groups of pour pieces cut off from each net's main body.
pub(crate) fn analyse(board: &PourBoard, only: Option<&BTreeSet<String>>) -> Analysis {
    let mut analysis = Analysis::default();
    // Per net, indexes into `analysis.pieces`.
    let mut pieces_by_net: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for zone in &board.zones {
        if zone.zone_type != "copper" || zone.net_name.is_empty() {
            continue;
        }
        if only.is_some_and(|nets| !nets.contains(&zone.net_name)) {
            continue;
        }
        if zone.fill.is_empty() {
            analysis.unfilled.push(json!({
                "zone": zone.uuid,
                "name": zone.name,
                "net": zone.net_name,
                "layers": zone.layers,
            }));
            continue;
        }
        for piece in zone_pieces(zone) {
            pieces_by_net
                .entry(zone.net_name.clone())
                .or_default()
                .push(analysis.pieces.len());
            analysis.pieces.push(piece);
        }
    }

    let pads = board
        .pads
        .iter()
        .map(|(reference, pad)| PadCopper::from_ipc(reference, pad))
        .collect::<Vec<_>>();
    let all_segments = segments(board);

    for (net, piece_ids) in &pieces_by_net {
        analysis.nets_checked.push(net.clone());
        let vias = board
            .vias
            .iter()
            .filter(|via| &via.net_name == net)
            .collect::<Vec<_>>();
        let net_pads = pads
            .iter()
            .filter(|pad| &pad.net == net)
            .collect::<Vec<_>>();
        let net_segments = all_segments
            .iter()
            .filter(|segment| &segment.net == net)
            .collect::<Vec<_>>();
        let layout = ItemLayout::new(
            piece_ids.len(),
            vias.len(),
            net_pads.len(),
            net_segments.len(),
        );
        let net_pieces = piece_ids
            .iter()
            .map(|&id| &analysis.pieces[id])
            .collect::<Vec<_>>();
        let mut groups = join_net(&net_pieces, &vias, &net_pads, &net_segments);

        // The main body is the group holding the most poured copper. Pieces
        // come first in the join order, so piece `i` of the net is item `i`.
        let mut area_by_root: BTreeMap<usize, f64> = BTreeMap::new();
        for (item, &id) in piece_ids.iter().enumerate() {
            *area_by_root.entry(groups.find(item)).or_default() += analysis.pieces[id].area_mm2;
        }
        let Some(main_root) = area_by_root
            .iter()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(root, _)| *root)
        else {
            continue;
        };
        let mut cut_off_by_root: BTreeMap<usize, CutOff> = BTreeMap::new();
        let mut main = Vec::new();
        for (item, &id) in piece_ids.iter().enumerate() {
            let root = groups.find(item);
            if root == main_root {
                main.push(id);
                continue;
            }
            cut_off_by_root
                .entry(root)
                .or_insert_with(|| CutOff {
                    net: net.clone(),
                    pieces: Vec::new(),
                    pads: Vec::new(),
                    vias: 0,
                    tracks: 0,
                })
                .pieces
                .push(id);
        }
        analysis.main.insert(net.clone(), main);
        // Count what each cut-off group carries besides its pour.
        for via_index in 0..vias.len() {
            let root = groups.find(layout.first_via + via_index);
            if let Some(group) = cut_off_by_root.get_mut(&root) {
                group.vias += 1;
            }
        }
        for (pad_index, pad) in net_pads.iter().enumerate() {
            let root = groups.find(layout.first_pad + pad_index);
            if let Some(group) = cut_off_by_root.get_mut(&root) {
                group.pads.push(format!("{}.{}", pad.reference, pad.number));
            }
        }
        for segment_index in 0..net_segments.len() {
            let root = groups.find(layout.first_segment + segment_index);
            if let Some(group) = cut_off_by_root.get_mut(&root) {
                group.tracks += 1;
            }
        }
        for mut group in cut_off_by_root.into_values() {
            group.pieces.sort_by(|a, b| {
                analysis.pieces[*b]
                    .area_mm2
                    .total_cmp(&analysis.pieces[*a].area_mm2)
            });
            group.pads.sort();
            group.pads.dedup();
            analysis.cut_off.push(group);
        }
    }
    analysis
}

/// Via size and the clearances a joining via must keep.
#[derive(Debug, Clone, Copy)]
pub(crate) struct JoinSettings {
    pub via_size_mm: f64,
    pub via_drill_mm: f64,
    /// Clearance to other nets' copper.
    pub clearance_mm: f64,
    /// Clearance from the via's copper to the board edge.
    pub edge_clearance_mm: f64,
}

/// One via that joins a cut-off group to its net's main pour.
#[derive(Debug, Clone)]
pub(crate) struct Join {
    /// Index into [`Analysis::cut_off`].
    pub group: usize,
    /// Where the via goes.
    pub via: Point,
    /// Layer of the cut-off piece the via sits in.
    pub layer: String,
    /// Layer of the main pour the via lands on.
    pub lands_on: String,
}

/// Everything a joining via has to keep clear of, gathered once for the board.
struct ViaObstacles<'a> {
    board: &'a PourBoard,
    pads: Vec<PadCopper>,
    segments: Vec<Segment>,
    /// Edges of each rule area that keeps vias out.
    keepouts: Vec<Vec<(Point, Point)>>,
    via_radius: f64,
    settings: JoinSettings,
}

impl ViaObstacles<'_> {
    /// Whether a via of `net` at `spot` is inside the board, clear of its
    /// edge, of via keepouts, of every other net's copper and of the vias
    /// already planned.
    fn clears(&self, net: &str, spot: Point, planned: &[Join]) -> bool {
        let radius = self.via_radius;
        let clearance = self.settings.clearance_mm;
        let board = self.board;
        if !board.edges.is_empty() {
            if !inside(spot, &board.edges) {
                return false;
            }
            let to_edge = board
                .edges
                .iter()
                .map(|&(start, end)| distance_to_segment(spot, start, end))
                .fold(f64::INFINITY, f64::min);
            if to_edge < radius + self.settings.edge_clearance_mm {
                return false;
            }
        }
        if self.keepouts.iter().any(|edges| inside(spot, edges)) {
            return false;
        }
        for pad in self.pads.iter().filter(|pad| pad.net != net) {
            // Quick distance to the centre first, then the pad's exact copper.
            let reach = pad.half.0.hypot(pad.half.1) + radius + clearance;
            if (pad.centre.0 - spot.0).hypot(pad.centre.1 - spot.1) <= reach
                && pad.distance(spot) < radius + clearance
            {
                return false;
            }
        }
        for segment in self.segments.iter().filter(|segment| segment.net != net) {
            if distance_to_segment(spot, segment.start, segment.end)
                < radius + segment.half_width + clearance
            {
                return false;
            }
        }
        for via in board.vias.iter().filter(|via| via.net_name != net) {
            let at = (via.position.x, via.position.y);
            if (at.0 - spot.0).hypot(at.1 - spot.1) < radius + via_radius(via) + clearance {
                return false;
            }
        }
        !planned
            .iter()
            .any(|join| (join.via.0 - spot.0).hypot(join.via.1 - spot.1) < 2.0 * radius + clearance)
    }
}

/// Grid points over a piece's box, nearest the pads it carries (or its
/// middle, when it carries none) first.
fn candidate_spots(piece: &Piece, pads: &[PadCopper], net: &str) -> Vec<Point> {
    let (min_x, min_y, max_x, max_y) = piece.bbox;
    let held = pads
        .iter()
        .filter(|pad| pad.net == net && inside(pad.centre, &piece.edges))
        .map(|pad| pad.centre)
        .collect::<Vec<_>>();
    let anchor = if held.is_empty() {
        ((min_x + max_x) / 2.0, (min_y + max_y) / 2.0)
    } else {
        let held_count = held.len() as f64;
        (
            held.iter().map(|centre| centre.0).sum::<f64>() / held_count,
            held.iter().map(|centre| centre.1).sum::<f64>() / held_count,
        )
    };
    // About 40,000 points over the box, but never finer than 0.05 mm.
    let (width, height) = (max_x - min_x, max_y - min_y);
    let step = (width * height / 40_000.0).sqrt().max(0.05);
    let (columns, rows) = ((width / step) as usize, (height / step) as usize);
    let mut spots = (0..=columns)
        .flat_map(|column| {
            (0..=rows).map(move |row| (min_x + column as f64 * step, min_y + row as f64 * step))
        })
        .collect::<Vec<_>>();
    spots.sort_by(|a, b| {
        let to_anchor = |spot: &Point| (spot.0 - anchor.0).hypot(spot.1 - anchor.1);
        to_anchor(a).total_cmp(&to_anchor(b))
    });
    spots
}

/// A through via for each cut-off group: inside one of its pieces and inside
/// the net's main pour on another layer, with a via radius of copper round it
/// on both, clear of every other net's copper on every layer, of the board
/// edge and of rule areas that keep vias out.
///
/// Returns the vias found and, per group with none, its index and why.
pub(crate) fn plan_joins(
    board: &PourBoard,
    analysis: &Analysis,
    settings: JoinSettings,
) -> (Vec<Join>, Vec<(usize, String)>) {
    let join_radius = settings.via_size_mm / 2.0;
    let obstacles = ViaObstacles {
        board,
        pads: board
            .pads
            .iter()
            .map(|(reference, pad)| PadCopper::from_ipc(reference, pad))
            .collect(),
        segments: segments(board),
        keepouts: board
            .zones
            .iter()
            .filter(|zone| zone.keepout.as_ref().is_some_and(|keepout| keepout.vias))
            .map(|zone| polygon_edges(&zone.outline))
            .collect(),
        via_radius: join_radius,
        settings,
    };

    let mut joins: Vec<Join> = Vec::new();
    let mut not_done = Vec::new();
    for (group_index, group) in analysis.cut_off.iter().enumerate() {
        // The net's main pour pieces, any of which the via may land on.
        let targets = analysis
            .main
            .get(&group.net)
            .map(|ids| {
                ids.iter()
                    .map(|&id| &analysis.pieces[id])
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        let mut found = None;
        'pieces: for &id in &group.pieces {
            let piece = &analysis.pieces[id];
            let landing = targets
                .iter()
                .filter(|target| target.layer != piece.layer)
                .collect::<Vec<_>>();
            if landing.is_empty() {
                continue;
            }
            for spot in candidate_spots(piece, &obstacles.pads, &group.net) {
                if !piece.holds(spot, join_radius) {
                    continue;
                }
                let Some(target) = landing
                    .iter()
                    .find(|target| target.holds(spot, join_radius))
                else {
                    continue;
                };
                if obstacles.clears(&group.net, spot, &joins) {
                    found = Some(Join {
                        group: group_index,
                        via: spot,
                        layer: piece.layer.clone(),
                        lands_on: target.layer.clone(),
                    });
                    break 'pieces;
                }
            }
        }
        match found {
            Some(join) => joins.push(join),
            // Every main pour is on the same layer as the group's pieces.
            None if targets.iter().all(|target| {
                group
                    .pieces
                    .iter()
                    .all(|&id| analysis.pieces[id].layer == target.layer)
            }) =>
            {
                not_done.push((
                    group_index,
                    "the net has no main pour on another layer for a via to reach; join it with \
                     a track"
                        .to_string(),
                ))
            }
            None => not_done.push((
                group_index,
                format!(
                    "no spot for a {} mm via that is inside both this piece and the main pour, \
                     and clear of other nets, the board edge and via keepouts",
                    settings.via_size_mm
                ),
            )),
        }
    }
    (joins, not_done)
}

/// Round to a micrometre for output.
fn mm(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

/// One cut-off group as reported: its pieces, layers and what it carries.
fn group_json(analysis: &Analysis, group: &CutOff) -> Value {
    let pieces = group
        .pieces
        .iter()
        .map(|&id| {
            let piece = &analysis.pieces[id];
            let (min_x, min_y, max_x, max_y) = piece.bbox;
            json!({
                "zone": piece.zone_uuid,
                "zone_name": piece.zone_name,
                "layer": piece.layer,
                "area_mm2": (piece.area_mm2 * 100.0).round() / 100.0,
                "centre": { "x": mm((min_x + max_x) / 2.0), "y": mm((min_y + max_y) / 2.0) },
                "bbox": { "x_min": mm(min_x), "y_min": mm(min_y), "x_max": mm(max_x), "y_max": mm(max_y) },
            })
        })
        .collect::<Vec<_>>();
    let layers = group
        .pieces
        .iter()
        .map(|&id| analysis.pieces[id].layer.clone())
        .collect::<BTreeSet<_>>();
    /// Most pads listed per group.
    const SHOWN: usize = 20;
    json!({
        "net": group.net,
        "layers": layers,
        "pieces": pieces,
        "pad_count": group.pads.len(),
        "pads": group.pads.iter().take(SHOWN).collect::<Vec<_>>(),
        "pads_truncated": group.pads.len() > SHOWN,
        "vias": group.vias,
        "track_segments": group.tracks,
    })
}

/// A positive millimetre argument, or `default` when it is absent.
fn positive(args: &Value, field: &str, default: f64) -> Result<f64, CallToolResult> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => match value.as_f64() {
            Some(number) if number.is_finite() && number > 0.0 => Ok(number),
            _ => Err(invalid_arg(
                field,
                "must be a positive number of millimetres",
            )),
        },
    }
}

/// The `find_pour_fragments` tool: read the board, report cut-off pour
/// pieces and, when asked, add one joining via per group.
pub(crate) async fn handle_find_pour_fragments(
    args: &Value,
    ctx: &ToolContext,
) -> Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let nets = match args.get("nets") {
        None | Some(Value::Null) => None,
        Some(Value::Array(values)) => {
            let mut nets = BTreeSet::new();
            for value in values {
                match value.as_str() {
                    Some(net) if !net.is_empty() => {
                        nets.insert(net.to_string());
                    }
                    _ => return Ok(invalid_arg("nets", "must be a list of net names")),
                }
            }
            (!nets.is_empty()).then_some(nets)
        }
        Some(_) => return Ok(invalid_arg("nets", "must be a list of net names")),
    };
    let add_vias = args["add_vias"].as_bool().unwrap_or(false);
    let dry_run = args["dry_run"].as_bool().unwrap_or(false);
    let settings = match (|| {
        Ok::<_, CallToolResult>(JoinSettings {
            via_size_mm: positive(args, "via_size_mm", 0.6)?,
            via_drill_mm: positive(args, "via_drill_mm", 0.3)?,
            clearance_mm: positive(args, "clearance_mm", 0.2)?,
            edge_clearance_mm: positive(args, "edge_clearance_mm", 0.5)?,
        })
    })() {
        Ok(settings) => settings,
        Err(refusal) => return Ok(refusal),
    };
    if settings.via_drill_mm >= settings.via_size_mm {
        return Ok(invalid_arg(
            "via_drill_mm",
            "must be smaller than via_size_mm",
        ));
    }

    // Read the board, analyse it and, unless only reporting, add the vias in
    // one commit. Returns the analysis, named nets with no pour, the planned
    // joins, the groups left unjoined and how many vias were created.
    let result = with_board_ipc_classified(ctx, &board, move |client, document| {
        let snapshot = PourBoard {
            pads: client.get_all_footprint_pads_in(document.clone())?,
            tracks: client.get_tracks_in(document.clone(), None, None)?,
            arcs: client.get_track_arcs_in(document.clone(), None, None)?,
            vias: client.get_vias_in(document.clone(), None)?,
            zones: client.get_zones_in(document.clone())?,
            edges: if add_vias {
                board_edges(&client.save_document_to_string_in(document.clone())?)
            } else {
                Vec::new()
            },
        };
        let analysis = analyse(&snapshot, nets.as_ref());
        let without_pour = nets
            .iter()
            .flatten()
            .filter(|net| !analysis.nets_checked.contains(net))
            .cloned()
            .collect::<Vec<_>>();
        if !add_vias || analysis.cut_off.is_empty() {
            return Ok((analysis, without_pour, Vec::new(), Vec::new(), 0usize));
        }
        let (joins, not_done) = plan_joins(&snapshot, &analysis, settings);
        if dry_run || joins.is_empty() {
            return Ok((analysis, without_pour, joins, not_done, 0));
        }

        let net_codes = client
            .get_nets_in(document.clone())?
            .into_iter()
            .map(|net| (net.name, net.netcode))
            .collect::<BTreeMap<_, _>>();
        use konnect_ipc::builders::{build_via, pack_any};
        let mut items = Vec::new();
        for join in &joins {
            let net = &analysis.cut_off[join.group].net;
            let Some(&code) = net_codes.get(net) else {
                bail!("KiCad no longer lists the net {net}");
            };
            items.push(pack_any(
                &build_via(
                    net,
                    code,
                    join.via.0,
                    join.via.1,
                    settings.via_drill_mm,
                    settings.via_size_mm,
                ),
                "kiapi.board.types.Via",
            ));
        }
        let expected = items.len();
        let created = client.run_commit("Join cut-off pour pieces", |client| {
            let created = client.create_items_in_returning(document.clone(), items)?;
            if created.len() != expected {
                bail!("KiCad created {} of {expected} vias", created.len());
            }
            created_ids_of(&created)
        })?;
        // Read the vias back to be sure every one is there.
        let present = client
            .get_vias_in(document, None)?
            .into_iter()
            .map(|via| via.uuid)
            .collect::<BTreeSet<_>>();
        let missing = created.iter().filter(|id| !present.contains(*id)).count();
        if missing > 0 {
            bail!(
                "KiCad accepted the vias but {missing} of them are missing on readback. Press \
                 Ctrl+Z once in the PCB editor to undo it, then retry"
            );
        }
        Ok((analysis, without_pour, joins, not_done, created.len()))
    })
    .await?;

    let (analysis, without_pour, joins, not_done, created) = match result {
        Ok(result) => result,
        Err(failure) => {
            let reason = failure.message().to_string();
            let text = if reason.contains("AS_BUSY") || reason.contains("not running") {
                crate::tools::live_board_failure_text(&reason)
            } else {
                format!("find_pour_fragments refused: {reason}")
            };
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::HandlerError { reason },
                text,
            ));
        }
    };

    let groups = analysis
        .cut_off
        .iter()
        .enumerate()
        .map(|(group_index, group)| {
            let mut value = group_json(&analysis, group);
            if let Some(join) = joins.iter().find(|join| join.group == group_index) {
                value["join_via"] = json!({
                    "x": mm(join.via.0),
                    "y": mm(join.via.1),
                    "size_mm": settings.via_size_mm,
                    "drill_mm": settings.via_drill_mm,
                    "piece_layer": join.layer,
                    "lands_on": join.lands_on,
                });
            }
            if let Some((_, reason)) = not_done.iter().find(|(group, _)| *group == group_index) {
                value["join_not_done"] = json!(reason);
            }
            value
        })
        .collect::<Vec<_>>();
    let next = if created > 0 {
        "Refill zones, then call find_pour_fragments again and run_drc"
    } else if analysis.cut_off.is_empty() {
        "Nothing to join"
    } else if add_vias && dry_run {
        "Run again without dry_run to add these vias, then refill zones and run_drc"
    } else if add_vias {
        "No via could be placed; join the pieces listed by hand"
    } else {
        "Run again with add_vias: true (and dry_run: true first) to join each group with one \
         via, or join them by hand; then refill zones and run_drc"
    };
    Ok(CallToolResult::json(&json!({
        "nets_checked": analysis.nets_checked,
        "nets_without_pour": without_pour,
        "pour_pieces": analysis.pieces.len(),
        "cut_off_groups": analysis.cut_off.len(),
        "cut_off": groups,
        "unfilled_zones": analysis.unfilled,
        "fill_note": "Read from the fill as KiCad last computed it; refill zones first if it may be stale.",
        "add_vias": add_vias,
        "dry_run": dry_run,
        "vias_added": created,
        "undo": (created > 0).then_some("One step: Ctrl+Z in the PCB editor"),
        "next": next,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ring(points: &[(f64, f64)]) -> Vec<IpcVector2> {
        points.iter().map(|&(x, y)| IpcVector2 { x, y }).collect()
    }

    fn rect(x0: f64, y0: f64, x1: f64, y1: f64) -> Vec<IpcVector2> {
        ring(&[(x0, y0), (x1, y0), (x1, y1), (x0, y1)])
    }

    fn pour(net: &str, layer: &str, polygons: Vec<Vec<Vec<IpcVector2>>>) -> IpcZone {
        IpcZone {
            uuid: format!("{net}-{layer}"),
            zone_type: "copper".into(),
            name: String::new(),
            net_name: net.into(),
            layers: vec![layer.into()],
            priority: 0,
            filled: true,
            locked: false,
            outline: rect(0.0, 0.0, 30.0, 30.0),
            outline_count: 1,
            clearance: None,
            min_thickness: None,
            keepout: None,
            fill: vec![(layer.into(), polygons)],
        }
    }

    fn pad(
        reference: &str,
        net: &str,
        x: f64,
        y: f64,
        smd_layer: Option<&str>,
    ) -> (String, IpcPad) {
        (
            reference.into(),
            IpcPad {
                uuid: None,
                number: "1".into(),
                x,
                y,
                net: net.into(),
                layers: match smd_layer {
                    Some(layer) => vec![layer.into()],
                    None => vec!["F.Cu".into(), "B.Cu".into()],
                },
                pad_type: Some(
                    if smd_layer.is_some() {
                        "smd"
                    } else {
                        "thru_hole"
                    }
                    .into(),
                ),
                rotation_deg: Some(0.0),
                shape: Some("rectangle".into()),
                size: Some(IpcVector2 { x: 1.0, y: 1.0 }),
                drill: None,
                copper_layers: vec![],
            },
        )
    }

    fn via(net: &str, x: f64, y: f64) -> IpcVia {
        IpcVia {
            uuid: format!("v{x}{y}"),
            net_name: net.into(),
            position: IpcVector2 { x, y },
            drill: Some(0.3),
            diameter: Some(0.6),
            via_type: "through".into(),
            start_layer: "F.Cu".into(),
            end_layer: "B.Cu".into(),
            locked: false,
        }
    }

    fn track(net: &str, layer: &str, start: Point, end: Point) -> IpcTrack {
        IpcTrack {
            uuid: String::new(),
            locked: false,
            net_name: net.into(),
            layer: layer.into(),
            width: 0.25,
            start: IpcVector2 {
                x: start.0,
                y: start.1,
            },
            end: IpcVector2 { x: end.0, y: end.1 },
        }
    }

    fn square_board(size: f64) -> Vec<(Point, Point)> {
        let corners = [(0.0, 0.0), (size, 0.0), (size, size), (0.0, size)];
        (0..4).map(|i| (corners[i], corners[(i + 1) % 4])).collect()
    }

    /// GND on In1 is a full plane with a via joining the big top piece; a
    /// small top piece carrying C1 has no via.
    fn cut_board() -> PourBoard {
        PourBoard {
            pads: vec![pad("C1", "GND", 25.0, 25.0, Some("F.Cu"))],
            vias: vec![via("GND", 5.0, 5.0)],
            zones: vec![
                pour(
                    "GND",
                    "F.Cu",
                    vec![
                        vec![rect(1.0, 1.0, 20.0, 20.0)],
                        vec![rect(22.0, 22.0, 29.0, 29.0)],
                    ],
                ),
                pour("GND", "In1.Cu", vec![vec![rect(1.0, 1.0, 29.0, 29.0)]]),
            ],
            edges: square_board(30.0),
            ..PourBoard::default()
        }
    }

    #[test]
    fn a_piece_with_no_way_to_the_plane_is_reported_with_its_pads() {
        let analysis = analyse(&cut_board(), None);
        assert_eq!(analysis.nets_checked, vec!["GND"]);
        assert_eq!(analysis.cut_off.len(), 1, "{:?}", analysis.cut_off);
        let group = &analysis.cut_off[0];
        assert_eq!(group.pads, vec!["C1.1"]);
        let piece = &analysis.pieces[group.pieces[0]];
        assert_eq!(piece.layer, "F.Cu");
        assert_eq!(piece.bbox, (22.0, 22.0, 29.0, 29.0));
        assert!((piece.area_mm2 - 49.0).abs() < 1e-9);
    }

    #[test]
    fn a_piece_joined_by_a_track_to_a_via_is_not_cut_off() {
        let mut board = cut_board();
        board.vias.push(via("GND", 21.0, 21.0));
        board
            .tracks
            .push(track("GND", "F.Cu", (21.0, 21.0), (23.0, 23.0)));
        let analysis = analyse(&board, None);
        assert!(analysis.cut_off.is_empty(), "{:?}", analysis.cut_off);
    }

    #[test]
    fn a_through_hole_pad_joins_layers_and_a_thermal_spoke_reaches_its_pad() {
        let mut board = cut_board();
        // A through-hole GND pad inside the cut-off piece, its fill reaching
        // it only through a spoke whose end lies inside the pad: the pad's own
        // area is a hole in the fill.
        board.pads = vec![pad("J1", "GND", 25.0, 25.0, None)];
        board.zones[0].fill[0].1[1] = vec![
            rect(22.0, 22.0, 29.0, 29.0),
            ring(&[(24.0, 24.0), (26.0, 24.0), (26.0, 26.0), (24.0, 26.0)]),
        ];
        // The spoke: a vertex just inside the pad edge.
        board.zones[0].fill[0].1[1][1] = ring(&[
            (24.0, 24.0),
            (26.0, 24.0),
            (26.0, 26.0),
            (25.0, 25.4),
            (24.0, 26.0),
        ]);
        let analysis = analyse(&board, None);
        assert!(analysis.cut_off.is_empty(), "{:?}", analysis.cut_off);
    }

    #[test]
    fn only_the_named_nets_and_unfilled_zones_are_reported() {
        let mut board = cut_board();
        let mut unfilled = pour("VCC", "B.Cu", Vec::new());
        unfilled.fill.clear();
        board.zones.push(unfilled);
        let analysis = analyse(&board, Some(&["VCC".to_string()].into_iter().collect()));
        assert!(analysis.nets_checked.is_empty());
        assert_eq!(analysis.unfilled.len(), 1);
    }

    fn settings() -> JoinSettings {
        JoinSettings {
            via_size_mm: 0.6,
            via_drill_mm: 0.3,
            clearance_mm: 0.2,
            edge_clearance_mm: 0.5,
        }
    }

    #[test]
    fn the_join_via_sits_in_the_piece_and_on_the_plane_clear_of_other_nets() {
        let mut board = cut_board();
        // Another net's track crosses the piece on B.Cu, through which the via
        // must also pass.
        board
            .tracks
            .push(track("SIG", "B.Cu", (22.0, 25.0), (29.0, 25.0)));
        let analysis = analyse(&board, None);
        let (joins, not_done) = plan_joins(&board, &analysis, settings());
        assert!(not_done.is_empty(), "{not_done:?}");
        let join = &joins[0];
        assert_eq!(join.lands_on, "In1.Cu");
        let piece = &analysis.pieces[analysis.cut_off[0].pieces[0]];
        assert!(piece.holds(join.via, 0.3));
        assert!(distance_to_segment(join.via, (22.0, 25.0), (29.0, 25.0)) >= 0.3 + 0.125 + 0.2);
        let c1 = PadCopper::from_ipc("C1", &board.pads[0].1);
        assert!(
            c1.distance(join.via) < 3.0,
            "near the pad it serves: {:?}",
            join.via
        );
    }

    #[test]
    fn no_plane_on_another_layer_is_reported_not_guessed() {
        let mut board = cut_board();
        board.zones.truncate(1);
        let analysis = analyse(&board, None);
        assert_eq!(analysis.cut_off.len(), 1);
        let (joins, not_done) = plan_joins(&board, &analysis, settings());
        assert!(joins.is_empty());
        assert!(not_done[0].1.contains("no main pour on another layer"));
    }

    #[test]
    fn a_via_keepout_over_the_piece_is_respected() {
        let mut board = cut_board();
        let mut keepout = pour("", "F.Cu", Vec::new());
        keepout.zone_type = "rule_area".into();
        keepout.outline = rect(21.0, 21.0, 30.0, 30.0);
        keepout.keepout = Some(konnect_ipc::IpcKeepout {
            copper: false,
            vias: true,
            tracks: false,
            pads: false,
            footprints: false,
        });
        board.zones.push(keepout);
        let analysis = analyse(&board, None);
        let (joins, not_done) = plan_joins(&board, &analysis, settings());
        assert!(joins.is_empty(), "{joins:?}");
        assert_eq!(not_done.len(), 1);
    }

    #[test]
    fn a_blind_via_joins_only_the_layers_it_spans() {
        let mut blind = via("GND", 0.0, 0.0);
        blind.via_type = "blind".into();
        blind.start_layer = "F.Cu".into();
        blind.end_layer = "In1.Cu".into();
        assert!(via_reaches(&blind, "F.Cu"));
        assert!(via_reaches(&blind, "In1.Cu"));
        assert!(!via_reaches(&blind, "In2.Cu"));
        assert!(!via_reaches(&blind, "B.Cu"));
    }
}
