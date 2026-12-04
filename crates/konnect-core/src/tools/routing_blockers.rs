//! `find_routing_blockers`: why a pad cannot be routed to the rest of its net.
//!
//! Lays a grid over the board around the pad, one sheet per copper layer, and
//! marks every cell a track centre cannot use: within a track half-width plus
//! clearance of another net's pad, track, via or pour, of the board edge, or
//! inside a rule area that keeps tracks out. A second sheet marks where a
//! through via fits. It then searches outward from the pad (and the copper
//! already joined to it) for copper of the same net that is not yet joined.
//!
//! If it gets there, the answer is a path at these sizes, with its length and
//! vias. If it does not, the answer is the objects that bound the area it could
//! reach, ranked by how much of that boundary each one makes, which is usually
//! the two or three things in the way.

use super::autoroute::{
    board_edges, distance_to_segment, inside, polygon_edges, segment_to_segment, PadCopper, Point,
};
use super::pour_fragments::{
    join_net, segments, via_radius, via_reaches, zone_pieces, ItemLayout, Piece, PourBoard, Segment,
};
use crate::mcp::{error::ToolErrorKind, protocol::CallToolResult};
use crate::tools::{get_path, invalid_arg, with_board_ipc_classified, ToolContext};
use anyhow::Result;
use konnect_ipc::IpcVia;
use serde_json::{json, Value};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashSet};

/// Sizes and limits for one search.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Settings {
    pub track_width_mm: f64,
    /// Clearance to other nets' copper.
    pub clearance_mm: f64,
    pub via_size_mm: f64,
    /// Clearance from copper to the board edge.
    pub edge_clearance_mm: f64,
    /// Whether the search may change layer through a via.
    pub allow_vias: bool,
    /// Other nets' pours as obstacles. Off by default: a pour gives way to a
    /// new track when it is refilled.
    pub pours_block: bool,
    /// Half the side of the square search window, centred on the pad.
    pub radius_mm: f64,
    /// Spacing of the grid cells.
    pub grid_mm: f64,
}

/// Something a track or via has to keep clear of.
#[derive(Debug, Clone)]
struct Blocker {
    /// `board_edge`, `pad`, `track`, `via`, `pour` or `rule_area`.
    kind: &'static str,
    /// How the blocker is named to the user.
    label: String,
    /// Its net; empty for the board edge and rule areas.
    net: String,
    /// Its layer, when it is on one only.
    layer: Option<String>,
    /// A point on it near the pad, to say where it is.
    at: Point,
    /// A track's centre line and half-width, or a via's centre and radius.
    shape: Option<(Point, Point, f64)>,
}

impl Blocker {
    /// The blocker as reported, with `share` its fraction of the boundary.
    fn json(&self, share: f64) -> Value {
        json!({
            "kind": self.kind,
            "what": self.label,
            "net": (!self.net.is_empty()).then_some(&self.net),
            "layer": self.layer,
            "x": mm(self.at.0),
            "y": mm(self.at.1),
            "share": (share * 1000.0).round() / 10.0,
        })
    }
}

/// Copper exactly at the clearance is allowed; this absorbs rounding so a
/// track down the middle of a fine-pitch pin is not refused by its neighbours.
const TOLERANCE_MM: f64 = 0.002;

/// Search mark of a cell with none of the net's copper on it.
const UNMARKED: u8 = 0;
/// Search mark of a cell on copper already joined to the pad: a start.
const JOINED: u8 = 1;
/// Search mark of a cell on copper of the net not yet joined: a target.
const UNJOINED: u8 = 2;

/// Most route pieces gathered into one movable group.
const MAX_ROUTE_PIECES: usize = 12;

/// Round to a micrometre for output.
fn mm(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

/// The copper layer names of a board with `count` copper layers.
pub(crate) fn copper_layers(count: u32) -> Vec<String> {
    let mut layers = vec!["F.Cu".to_string()];
    layers.extend((1..count.saturating_sub(1)).map(|i| format!("In{i}.Cu")));
    if count >= 2 {
        layers.push("B.Cu".to_string());
    }
    layers
}

/// A square window of cells around the pad. Cells are numbered row by row:
/// `cell = row * side_cells + column`.
struct Grid {
    /// Position of the centre of cell 0, the window's first corner.
    origin_x: f64,
    origin_y: f64,
    /// Distance between neighbouring cell centres.
    step: f64,
    /// Cells along each side of the window.
    side_cells: usize,
}

impl Grid {
    /// The centre of a cell.
    fn cell_point(&self, cell: usize) -> Point {
        (
            self.origin_x + (cell % self.side_cells) as f64 * self.step,
            self.origin_y + (cell / self.side_cells) as f64 * self.step,
        )
    }

    /// The last cell centre along each axis.
    fn far_x(&self) -> f64 {
        self.origin_x + (self.side_cells - 1) as f64 * self.step
    }

    fn far_y(&self) -> f64 {
        self.origin_y + (self.side_cells - 1) as f64 * self.step
    }

    /// Cells whose centres lie within the box `(min_x, min_y, max_x, max_y)`,
    /// clipped to the window, as `(first_column, first_row, last_column,
    /// last_row)`.
    fn span(
        &self,
        (min_x, min_y, max_x, max_y): (f64, f64, f64, f64),
    ) -> Option<(usize, usize, usize, usize)> {
        let last = (self.side_cells - 1) as f64;
        let first_column = ((min_x - self.origin_x) / self.step).ceil().max(0.0);
        let last_column = ((max_x - self.origin_x) / self.step).floor().min(last);
        let first_row = ((min_y - self.origin_y) / self.step).ceil().max(0.0);
        let last_row = ((max_y - self.origin_y) / self.step).floor().min(last);
        (first_column <= last_column && first_row <= last_row).then_some((
            first_column as usize,
            first_row as usize,
            last_column as usize,
            last_row as usize,
        ))
    }

    /// Every cell within `reach` of the segment from `start` to `end`.
    fn capsule(&self, cells: &mut Vec<usize>, start: Point, end: Point, reach: f64) {
        let bbox = (
            start.0.min(end.0) - reach,
            start.1.min(end.1) - reach,
            start.0.max(end.0) + reach,
            start.1.max(end.1) + reach,
        );
        let Some((first_column, first_row, last_column, last_row)) = self.span(bbox) else {
            return;
        };
        for row in first_row..=last_row {
            for column in first_column..=last_column {
                let cell = row * self.side_cells + column;
                if distance_to_segment(self.cell_point(cell), start, end) < reach - TOLERANCE_MM {
                    cells.push(cell);
                }
            }
        }
    }

    /// Every cell inside the polygon (even-odd), row by row.
    fn interior(&self, cells: &mut Vec<usize>, edges: &[(Point, Point)]) {
        let (mut y_lo, mut y_hi) = (f64::INFINITY, f64::NEG_INFINITY);
        for &(start, end) in edges {
            y_lo = y_lo.min(start.1.min(end.1));
            y_hi = y_hi.max(start.1.max(end.1));
        }
        let Some((_, first_row, _, last_row)) =
            self.span((self.origin_x, y_lo, self.origin_x, y_hi))
        else {
            return;
        };
        // Scanline fill: on each row, find where the edges cross it. Sorted,
        // the crossings pair up into runs that are inside (even-odd rule).
        let mut crossings = Vec::new();
        for row in first_row..=last_row {
            let y = self.origin_y + row as f64 * self.step;
            crossings.clear();
            for &(start, end) in edges {
                if (start.1 > y) != (end.1 > y) {
                    crossings.push(start.0 + (y - start.1) * (end.0 - start.0) / (end.1 - start.1));
                }
            }
            crossings.sort_by(f64::total_cmp);
            for run in crossings.chunks_exact(2) {
                if let Some((first_column, _, last_column, _)) = self.span((run[0], y, run[1], y)) {
                    cells.extend(
                        (first_column..=last_column).map(|column| row * self.side_cells + column),
                    );
                }
            }
        }
    }

    /// Every cell within `reach` of the pad's copper.
    fn pad(&self, cells: &mut Vec<usize>, pad: &PadCopper, reach: f64) {
        // Centre to corner plus reach: a box round everything in range.
        let radius = pad.half.0.hypot(pad.half.1) + reach;
        let bbox = (
            pad.centre.0 - radius,
            pad.centre.1 - radius,
            pad.centre.0 + radius,
            pad.centre.1 + radius,
        );
        let Some((first_column, first_row, last_column, last_row)) = self.span(bbox) else {
            return;
        };
        for row in first_row..=last_row {
            for column in first_column..=last_column {
                let cell = row * self.side_cells + column;
                if pad.distance(self.cell_point(cell)) < (reach - TOLERANCE_MM).max(1e-9) {
                    cells.push(cell);
                }
            }
        }
    }

    /// Every cell inside a pour piece or within `reach` of its edges.
    fn piece(&self, cells: &mut Vec<usize>, piece: &Piece, reach: f64) {
        let (min_x, min_y, max_x, max_y) = piece.bbox;
        if self
            .span((min_x - reach, min_y - reach, max_x + reach, max_y + reach))
            .is_none()
        {
            return;
        }
        self.interior(cells, &piece.edges);
        if reach > 0.0 {
            for &(start, end) in &piece.edges {
                self.capsule(cells, start, end, reach);
            }
        }
    }
}

/// What the search found.
#[derive(Debug)]
pub(crate) struct Diagnosis {
    /// The tool's JSON answer.
    pub value: Value,
}

/// A net's copper, split into what is already joined to the pad and what is
/// not.
struct NetCopper {
    pieces: Vec<Piece>,
    vias: Vec<IpcVia>,
    pads: Vec<PadCopper>,
    segments: Vec<Segment>,
    /// Per item, in join order (pieces, vias, pads, segments): joined to the
    /// pad already.
    joined: Vec<bool>,
}

impl NetCopper {
    /// Whether the net's pad at `pad_index` is joined to the pad.
    fn pad_joined(&self, pad_index: usize) -> bool {
        self.joined[self.pieces.len() + self.vias.len() + pad_index]
    }
}

/// Gather the net's copper and join it, marking which items already touch
/// the pad `reference.number`.
fn net_copper(
    board: &PourBoard,
    all_pads: &[PadCopper],
    net: &str,
    reference: &str,
    number: &str,
) -> NetCopper {
    let pieces = board
        .zones
        .iter()
        .filter(|zone| zone.zone_type == "copper" && zone.net_name == net)
        .flat_map(zone_pieces)
        .collect::<Vec<_>>();
    let vias = board
        .vias
        .iter()
        .filter(|via| via.net_name == net)
        .cloned()
        .collect::<Vec<_>>();
    let pads = all_pads
        .iter()
        .filter(|pad| pad.net == net)
        .cloned()
        .collect::<Vec<_>>();
    let net_segments = segments(board)
        .into_iter()
        .filter(|segment| segment.net == net)
        .collect::<Vec<_>>();
    let mut groups = join_net(
        &pieces.iter().collect::<Vec<_>>(),
        &vias.iter().collect::<Vec<_>>(),
        &pads.iter().collect::<Vec<_>>(),
        &net_segments.iter().collect::<Vec<_>>(),
    );
    let layout = ItemLayout::new(pieces.len(), vias.len(), pads.len(), net_segments.len());
    // The pad may have several copper shapes with the same number; any of
    // their groups counts as joined.
    let roots = pads
        .iter()
        .enumerate()
        .filter(|(_, pad)| pad.reference == reference && pad.number == number)
        .map(|(pad_index, _)| groups.find(layout.first_pad + pad_index))
        .collect::<Vec<_>>();
    let joined = (0..layout.item_count)
        .map(|item| roots.contains(&groups.find(item)))
        .collect();
    NetCopper {
        pieces,
        vias,
        pads,
        segments: net_segments,
        joined,
    }
}

/// The point on the segment from `start` to `end` nearest to `to`.
fn nearest_point_on(start: Point, end: Point, to: Point) -> Point {
    let (dx, dy) = (end.0 - start.0, end.1 - start.1);
    let length_sq = dx * dx + dy * dy;
    let t = if length_sq <= f64::EPSILON {
        0.0
    } else {
        (((to.0 - start.0) * dx + (to.1 - start.1) * dy) / length_sq).clamp(0.0, 1.0)
    };
    (start.0 + t * dx, start.1 + t * dy)
}

/// Every other net's copper, the board edge and rule areas, with the cells
/// each one covers: on each layer for a track centre, and on the via sheet
/// for a via centre.
fn obstacle_cover(
    board: &PourBoard,
    all_pads: &[PadCopper],
    net: &str,
    layers: &[String],
    grid: &Grid,
    settings: Settings,
    pad_centre: Point,
) -> Cover {
    let cell_count = grid.side_cells * grid.side_cells;
    let half_width = settings.track_width_mm / 2.0;
    // How far from an obstacle's copper a track or via centre must stay.
    let track_reach = half_width + settings.clearance_mm;
    let new_via_radius = settings.via_size_mm / 2.0;
    let via_reach = new_via_radius + settings.clearance_mm;
    let via_sheet = layers.len();

    let mut cover = Cover::new(layers.len(), cell_count);
    // Reused list of cells for each mark.
    let mut cells = Vec::new();

    if !board.edges.is_empty() {
        let id = cover.add(Blocker {
            kind: "board_edge",
            label: "board edge".into(),
            net: String::new(),
            layer: None,
            at: board
                .edges
                .iter()
                .map(|&(start, end)| nearest_point_on(start, end, pad_centre))
                .min_by(|p, q| {
                    let to_pad =
                        |point: &Point| (point.0 - pad_centre.0).hypot(point.1 - pad_centre.1);
                    to_pad(p).total_cmp(&to_pad(q))
                })
                .unwrap_or(pad_centre),
            shape: None,
        });
        let outside = (0..cell_count)
            .filter(|&cell| !inside(grid.cell_point(cell), &board.edges))
            .collect::<Vec<_>>();
        cells.clear();
        cells.extend(&outside);
        for &(start, end) in &board.edges {
            grid.capsule(
                &mut cells,
                start,
                end,
                settings.edge_clearance_mm + half_width,
            );
        }
        // The same cells on every layer: mark a copy each time.
        for layer in 0..layers.len() {
            cover.mark(id, layer, &mut cells.clone());
        }
        cells.clear();
        cells.extend(&outside);
        for &(start, end) in &board.edges {
            grid.capsule(
                &mut cells,
                start,
                end,
                settings.edge_clearance_mm + new_via_radius,
            );
        }
        cover.mark(id, via_sheet, &mut cells);
    }

    for pad in all_pads.iter().filter(|pad| pad.net != net) {
        let name = if pad.number.is_empty() {
            format!("unnumbered pad of {}", pad.reference)
        } else {
            format!("pad {}.{}", pad.reference, pad.number)
        };
        let label = if pad.net.is_empty() {
            format!("{name} (no net)")
        } else {
            name
        };
        let id = cover.add(Blocker {
            kind: "pad",
            label,
            net: pad.net.clone(),
            layer: pad
                .smd
                .then(|| layers.iter().find(|layer| pad.on_layer(layer)).cloned())
                .flatten(),
            at: pad.centre,
            shape: None,
        });
        for (layer_index, layer) in layers.iter().enumerate() {
            if pad.on_layer(layer) {
                cells.clear();
                grid.pad(&mut cells, pad, track_reach);
                cover.mark(id, layer_index, &mut cells);
            }
        }
        cells.clear();
        grid.pad(&mut cells, pad, via_reach);
        cover.mark(id, via_sheet, &mut cells);
    }
    for segment in segments(board).iter().filter(|segment| segment.net != net) {
        let Some(layer_index) = layers.iter().position(|layer| *layer == segment.layer) else {
            continue;
        };
        let id = cover.add(Blocker {
            kind: "track",
            label: "track".into(),
            net: segment.net.clone(),
            layer: Some(segment.layer.clone()),
            at: nearest_point_on(segment.start, segment.end, pad_centre),
            shape: Some((segment.start, segment.end, segment.half_width)),
        });
        cells.clear();
        grid.capsule(
            &mut cells,
            segment.start,
            segment.end,
            segment.half_width + track_reach,
        );
        cover.mark(id, layer_index, &mut cells);
        cells.clear();
        grid.capsule(
            &mut cells,
            segment.start,
            segment.end,
            segment.half_width + via_reach,
        );
        cover.mark(id, via_sheet, &mut cells);
    }
    for via in board.vias.iter().filter(|via| via.net_name != net) {
        let centre = (via.position.x, via.position.y);
        let radius = via_radius(via);
        let id = cover.add(Blocker {
            kind: "via",
            label: "via".into(),
            net: via.net_name.clone(),
            layer: None,
            at: centre,
            shape: Some((centre, centre, radius)),
        });
        // A via is a capsule of zero length.
        for (layer_index, layer) in layers.iter().enumerate() {
            if via_reaches(via, layer) {
                cells.clear();
                grid.capsule(&mut cells, centre, centre, radius + track_reach);
                cover.mark(id, layer_index, &mut cells);
            }
        }
        cells.clear();
        grid.capsule(&mut cells, centre, centre, radius + via_reach);
        cover.mark(id, via_sheet, &mut cells);
    }
    for zone in &board.zones {
        let name = if zone.name.is_empty() {
            String::new()
        } else {
            format!(" '{}'", zone.name)
        };
        if zone.zone_type == "copper" && zone.net_name != net {
            if !settings.pours_block {
                continue;
            }
            for piece in zone_pieces(zone) {
                let Some(layer_index) = layers.iter().position(|layer| *layer == piece.layer)
                else {
                    continue;
                };
                let (min_x, min_y, max_x, max_y) = piece.bbox;
                let id = cover.add(Blocker {
                    kind: "pour",
                    label: format!("pour{name}"),
                    net: zone.net_name.clone(),
                    layer: Some(piece.layer.clone()),
                    at: (
                        pad_centre.0.clamp(min_x, max_x),
                        pad_centre.1.clamp(min_y, max_y),
                    ),
                    shape: None,
                });
                cells.clear();
                grid.piece(&mut cells, &piece, track_reach);
                cover.mark(id, layer_index, &mut cells);
                cells.clear();
                grid.piece(&mut cells, &piece, via_reach);
                cover.mark(id, via_sheet, &mut cells);
            }
        } else if let Some(keepout) = zone
            .keepout
            .as_ref()
            .filter(|keepout| keepout.tracks || keepout.vias)
        {
            let edges = polygon_edges(&zone.outline);
            let id = cover.add(Blocker {
                kind: "rule_area",
                label: format!("rule area{name}"),
                net: String::new(),
                layer: None,
                at: zone
                    .outline
                    .first()
                    .map_or(pad_centre, |corner| (corner.x, corner.y)),
                shape: None,
            });
            // A rule area keeps the copper out, not just the centre line.
            if keepout.tracks {
                for (layer_index, layer) in layers.iter().enumerate() {
                    if zone.layers.iter().any(|on| on == layer) {
                        cells.clear();
                        grid.interior(&mut cells, &edges);
                        for &(start, end) in &edges {
                            grid.capsule(&mut cells, start, end, half_width);
                        }
                        cover.mark(id, layer_index, &mut cells);
                    }
                }
            }
            if keepout.vias {
                cells.clear();
                grid.interior(&mut cells, &edges);
                for &(start, end) in &edges {
                    grid.capsule(&mut cells, start, end, new_via_radius);
                }
                cover.mark(id, via_sheet, &mut cells);
            }
        }
    }
    cover
}

/// Per layer and cell, a search mark ([`JOINED`], [`UNJOINED`] or
/// [`UNMARKED`]) from the net's copper; and a name for each item of it, in
/// join order.
fn search_marks(copper: &NetCopper, layers: &[String], grid: &Grid) -> (Vec<Vec<u8>>, Vec<String>) {
    let cell_count = grid.side_cells * grid.side_cells;
    let mut marks = vec![vec![UNMARKED; cell_count]; layers.len()];
    // Mark the listed cells on a layer, keeping any mark already there.
    let mut put = |layer: usize, cells: &mut Vec<usize>, mark: u8| {
        for &cell in cells.iter() {
            if marks[layer][cell] == UNMARKED {
                marks[layer][cell] = mark;
            }
        }
        cells.clear();
    };
    let mut cells = Vec::new();
    // Items run in join order, so `item` indexes `copper.joined`.
    let mut item = 0usize;
    let mut item_names: Vec<String> = Vec::new();
    let mark_of = |item: usize| {
        if copper.joined[item] {
            JOINED
        } else {
            UNJOINED
        }
    };
    for piece in &copper.pieces {
        let mark = mark_of(item);
        item_names.push(format!("pour on {}", piece.layer));
        if let Some(layer_index) = layers.iter().position(|layer| *layer == piece.layer) {
            grid.piece(&mut cells, piece, 0.0);
            put(layer_index, &mut cells, mark);
        }
        item += 1;
    }
    for via in &copper.vias {
        let mark = mark_of(item);
        item_names.push("via".into());
        let centre = (via.position.x, via.position.y);
        for (layer_index, layer) in layers.iter().enumerate() {
            if via_reaches(via, layer) {
                grid.capsule(&mut cells, centre, centre, via_radius(via));
                put(layer_index, &mut cells, mark);
            }
        }
        item += 1;
    }
    for pad in &copper.pads {
        let mark = mark_of(item);
        item_names.push(format!("pad {}.{}", pad.reference, pad.number));
        for (layer_index, layer) in layers.iter().enumerate() {
            if pad.on_layer(layer) {
                grid.pad(&mut cells, pad, 0.0);
                put(layer_index, &mut cells, mark);
            }
        }
        item += 1;
    }
    for segment in &copper.segments {
        let mark = mark_of(item);
        item_names.push(format!("track on {}", segment.layer));
        if let Some(layer_index) = layers.iter().position(|layer| *layer == segment.layer) {
            grid.capsule(&mut cells, segment.start, segment.end, segment.half_width);
            put(layer_index, &mut cells, mark);
        }
        item += 1;
    }
    (marks, item_names)
}

/// What the failed search could reach.
struct Reachable {
    /// Cells reached on each layer.
    area_cells: Vec<usize>,
    /// The search got to the edge of its window.
    touches_window: bool,
    /// Covered cells next to a reached cell, as (layer, cell).
    boundary: HashSet<(usize, usize)>,
    /// Reached cells where a via does not fit.
    via_spots: HashSet<usize>,
}

/// Walk the cells the search settled and collect the edge of that region.
fn reachable_region(
    outcome: &Outcome,
    cover: &Cover,
    marks: &[Vec<u8>],
    grid: &Grid,
    layer_count: usize,
    allow_vias: bool,
) -> Reachable {
    let side_cells = grid.side_cells;
    let cell_count = side_cells * side_cells;
    let mut region = Reachable {
        area_cells: vec![0usize; layer_count],
        touches_window: false,
        boundary: HashSet::new(),
        via_spots: HashSet::new(),
    };
    for (node, settled) in outcome.settled.iter().enumerate() {
        if !settled {
            continue;
        }
        // Search nodes are `layer * cell_count + cell`.
        let (layer, cell) = (node / cell_count, node % cell_count);
        region.area_cells[layer] += 1;
        let (column, row) = (cell % side_cells, cell / side_cells);
        if column == 0 || row == 0 || column == side_cells - 1 || row == side_cells - 1 {
            region.touches_window = true;
        }
        for (column_step, row_step) in [(1isize, 0isize), (-1, 0), (0, 1), (0, -1)] {
            let (next_column, next_row) = (column as isize + column_step, row as isize + row_step);
            if next_column < 0
                || next_row < 0
                || next_column >= side_cells as isize
                || next_row >= side_cells as isize
            {
                continue;
            }
            let next = next_row as usize * side_cells + next_column as usize;
            if cover.count[layer][next] != 0 && marks[layer][next] == UNMARKED {
                region.boundary.insert((layer, next));
            }
        }
        if allow_vias && cover.count[layer_count][cell] != 0 {
            region.via_spots.insert(cell);
        }
    }
    region
}

/// Whether two blockers are copper of one net that touch: a via and the
/// tracks leaving it, or two tracks end to end.
fn same_net_touching(first: &Blocker, second: &Blocker) -> bool {
    let (
        Some((first_start, first_end, first_radius)),
        Some((second_start, second_end, second_radius)),
    ) = (first.shape, second.shape)
    else {
        return false;
    };
    let same_layer = match (&first.layer, &second.layer) {
        (Some(first_layer), Some(second_layer)) => first_layer == second_layer,
        _ => true,
    };
    first.net == second.net
        && !first.net.is_empty()
        && same_layer
        && segment_to_segment(first_start, first_end, second_start, second_end)
            <= first_radius + second_radius + 0.001
}

/// The blocker `id` and the same-net routing joined to it, which would move
/// with it (up to [`MAX_ROUTE_PIECES`] pieces, so a stub moves whole but a
/// ground net does not).
fn joined_route(blockers: &[Blocker], id: usize) -> Vec<usize> {
    let mut members = vec![id];
    // Breadth-first: `next` is the next member whose neighbours to add.
    let mut next = 0;
    while next < members.len() && members.len() < MAX_ROUTE_PIECES {
        let here = members[next];
        next += 1;
        for (other, blocker) in blockers.iter().enumerate() {
            if members.len() < MAX_ROUTE_PIECES
                && !members.contains(&other)
                && same_net_touching(&blockers[here], blocker)
            {
                members.push(other);
            }
        }
    }
    members
}

/// Search from the pad for unjoined copper of its net; when there is no way,
/// name what boxes it in.
pub(crate) fn diagnose(
    board: &PourBoard,
    layer_count: u32,
    reference: &str,
    number: &str,
    settings: Settings,
) -> std::result::Result<Diagnosis, String> {
    let layers = copper_layers(layer_count);
    let all_pads = board
        .pads
        .iter()
        .map(|(pad_reference, pad)| PadCopper::from_ipc(pad_reference, pad))
        .collect::<Vec<_>>();
    let from = all_pads
        .iter()
        .filter(|pad| pad.reference == reference && pad.number == number)
        .collect::<Vec<_>>();
    let Some(first) = from.first() else {
        return Err(format!("the board has no pad {reference}.{number}"));
    };
    let net = first.net.clone();
    if net.is_empty() {
        return Err(format!(
            "{reference}.{number} is on no net, so there is nothing to route it to"
        ));
    }

    // The net's copper and which of it already touches the pad.
    let copper = net_copper(board, &all_pads, &net, reference, number);
    if copper.joined.iter().all(|joined| *joined) {
        return Ok(Diagnosis {
            value: json!({
                "pad": format!("{reference}.{number}"),
                "net": net,
                "already_joined": true,
                "summary": "Every piece of copper on this net is already joined to the pad; there is nothing left to route.",
            }),
        });
    }

    let step = settings.grid_mm;
    let side_cells = (2.0 * settings.radius_mm / step).round() as usize + 1;
    let grid = Grid {
        origin_x: first.centre.0 - settings.radius_mm,
        origin_y: first.centre.1 - settings.radius_mm,
        step,
        side_cells,
    };
    let cell_count = side_cells * side_cells;

    // ── Obstacles: what each one covers, on each track layer and for vias ──
    let cover = obstacle_cover(
        board,
        &all_pads,
        &net,
        &layers,
        &grid,
        settings,
        first.centre,
    );

    // ── Where the search starts and what it is looking for ──────────────
    let (marks, item_names) = search_marks(&copper, &layers, &grid);
    let joined_pads = copper
        .pads
        .iter()
        .enumerate()
        .filter(|(pad_index, _)| copper.pad_joined(*pad_index))
        .map(|(_, pad)| format!("{}.{}", pad.reference, pad.number))
        .collect::<Vec<_>>();
    // The rest of the net within the window, by pad.
    let in_window = |point: Point| {
        point.0 >= grid.origin_x
            && point.0 <= grid.far_x()
            && point.1 >= grid.origin_y
            && point.1 <= grid.far_y()
    };
    let unjoined_pads = copper
        .pads
        .iter()
        .enumerate()
        .filter(|(pad_index, pad)| !copper.pad_joined(*pad_index) && in_window(pad.centre))
        .map(|(_, pad)| format!("{}.{}", pad.reference, pad.number))
        .collect::<Vec<_>>();
    let unjoined_in_window = marks.iter().flatten().any(|mark| *mark == UNJOINED);
    if !marks.iter().flatten().any(|mark| *mark == JOINED) {
        return Err(format!(
            "{reference}.{number} has no copper on an enabled copper layer inside the search window"
        ));
    }
    let searcher = Searcher {
        side_cells,
        layer_count: layers.len(),
        marks: &marks,
        allow_vias: settings.allow_vias,
    };

    let search = json!({
        "window_mm": { "x_min": mm(grid.origin_x), "y_min": mm(grid.origin_y), "x_max": mm(grid.far_x()), "y_max": mm(grid.far_y()) },
        "grid_mm": step,
        "layers": layers,
        "track_width_mm": settings.track_width_mm,
        "clearance_mm": settings.clearance_mm,
        "via_size_mm": settings.allow_vias.then_some(settings.via_size_mm),
        "edge_clearance_mm": settings.edge_clearance_mm,
    });
    let mut value = json!({
        "pad": format!("{reference}.{number}"),
        "net": net,
        "already_joined_pads": joined_pads,
        "search": search,
    });

    let outcome = searcher.run(&cover.count, false);
    if let Some(end) = outcome.reached {
        let (path, length, vias) = path_json(&outcome.parent, end, cell_count, &grid, &layers);
        let (layer, cell) = (end / cell_count, end % cell_count);
        let end_point = grid.cell_point(cell);
        let reached_what = target_name(&copper, &item_names, &layers[layer], end_point);
        value["routable"] = json!(true);
        value["reaches"] = json!({ "what": reached_what, "layer": layers[layer], "x": mm(end_point.0), "y": mm(end_point.1) });
        if !settings.pours_block {
            value["cuts_through_pours"] = json!(pours_crossed(board, &net, &path));
        }
        value["path"] = path;
        value["summary"] =
            json!(format!(
            "There is room: a {} mm track with {} mm clearance reaches {} in about {:.1} mm{}. \
             An autorouter that failed here most likely ran out of room after routing other \
             nets first; route this one early, or by hand along the path (it follows the grid, \
             so smooth it).",
            settings.track_width_mm,
            settings.clearance_mm,
            reached_what,
            length,
            if vias == 0 { String::new() } else { format!(" with {vias} via(s)") }
        ));
        return Ok(Diagnosis { value });
    }

    // Boxed in. Every obstacle touching what it could reach is a suspect;
    // the ones that matter are those whose removal opens a way.
    let region = reachable_region(
        &outcome,
        &cover,
        &marks,
        &grid,
        layers.len(),
        settings.allow_vias,
    );
    let touches_window = region.touches_window;
    // Per blocker, how many of the boundary cells (and blocked via spots)
    // it covers.
    let mut contact = vec![0usize; cover.blockers.len()];
    for (id, covered) in cover.covered.iter().enumerate() {
        for &(sheet, cell) in covered {
            let sheet = sheet as usize;
            if (sheet < layers.len() && region.boundary.contains(&(sheet, cell as usize)))
                || (sheet == layers.len() && region.via_spots.contains(&(cell as usize)))
            {
                contact[id] += 1;
            }
        }
    }
    // The pin's own part cannot be moved out of its own way.
    let own_part = |blocker: &Blocker| {
        blocker.kind == "pad"
            && (blocker.label.starts_with(&format!("pad {reference}."))
                || blocker
                    .label
                    .starts_with(&format!("unnumbered pad of {reference} ")))
    };
    let mut suspects = (0..cover.blockers.len())
        .filter(|&id| contact[id] > 0 && !own_part(&cover.blockers[id]))
        .collect::<Vec<_>>();
    // Routing can be moved; a pad only with its whole part. Try routing first.
    suspects.sort_by(|a, b| {
        let fixed = |id: &usize| matches!(cover.blockers[*id].kind, "pad" | "board_edge");
        fixed(a).cmp(&fixed(b)).then(contact[*b].cmp(&contact[*a]))
    });
    let total_contact = suspects.iter().map(|&id| contact[id]).sum::<usize>().max(1) as f64;
    // One entry per thing to move: a route (via and tracks) counts once.
    // Each group is its leading blocker and every member.
    let mut groups: Vec<(usize, Vec<usize>)> = Vec::new();
    for &id in &suspects {
        if groups.iter().any(|(_, members)| members.contains(&id)) {
            continue;
        }
        groups.push((id, joined_route(&cover.blockers, id)));
    }
    let group_contact =
        |members: &[usize]| members.iter().map(|&member| contact[member]).sum::<usize>();

    // Removing one suspect at a time, then two, find what opens a way.
    // `opens` holds (group index, path length if it reaches the net).
    let mut opens = Vec::new();
    let mut opening_pair = None;
    if !touches_window {
        let mut count = cover.count.clone();
        // Opens a way: reaches the net, or at least gets out of the window
        // (then with no length to report).
        let mut try_without = |ids: &[usize]| -> Option<Option<f64>> {
            for &id in ids {
                cover.lift(&mut count, id, -1);
            }
            let outcome = searcher.run(&count, true);
            for &id in ids {
                cover.lift(&mut count, id, 1);
            }
            match outcome.reached {
                Some(end) => Some(Some(
                    path_json(&outcome.parent, end, cell_count, &grid, &layers).1,
                )),
                None if outcome.escaped => Some(None),
                None => None,
            }
        };
        for (group_index, (_, members)) in groups.iter().enumerate().take(16) {
            if let Some(length) = try_without(members) {
                opens.push((group_index, length));
            }
        }
        if opens.is_empty() {
            let few = groups.len().min(10);
            'pairs: for first in 0..few {
                for second in first + 1..few {
                    let mut both = groups[first].1.clone();
                    both.extend(&groups[second].1);
                    if let Some(length) = try_without(&both) {
                        opening_pair = Some((first, second, length));
                        break 'pairs;
                    }
                }
            }
        }
    }

    let blocker_json = |group_index: usize| {
        let (id, members) = &groups[group_index];
        let mut entry = cover.blockers[*id].json(group_contact(members) as f64 / total_contact);
        entry["opens_a_way_alone"] = json!(opens.iter().any(|(opened, _)| *opened == group_index));
        if members.len() > 1 {
            entry["pieces"] = json!(members.len());
            entry["route"] = json!(members
                .iter()
                .map(|&member| {
                    let blocker = &cover.blockers[member];
                    match blocker.shape {
                        Some((start, end, _)) if blocker.kind == "track" => json!({
                            "kind": "track", "layer": blocker.layer,
                            "from": { "x": mm(start.0), "y": mm(start.1) }, "to": { "x": mm(end.0), "y": mm(end.1) },
                        }),
                        _ => json!({ "kind": blocker.kind, "layer": blocker.layer, "x": mm(blocker.at.0), "y": mm(blocker.at.1) }),
                    }
                })
                .collect::<Vec<_>>());
        }
        entry
    };
    // Those that open a way come first; then routing before pads, by how
    // much of the boundary each makes.
    let mut listed = (0..groups.len()).collect::<Vec<_>>();
    listed.sort_by_key(|group_index| !opens.iter().any(|(opened, _)| opened == group_index));
    value["routable"] = json!(false);
    value["unjoined_pads_in_window"] = json!(unjoined_pads);
    value["reachable"] = json!({
        "area_mm2_by_layer": layers.iter().zip(&region.area_cells).filter(|(_, cells)| **cells > 0).map(|(layer, cells)| (layer.clone(), json!((*cells as f64 * step * step * 100.0).round() / 100.0))).collect::<serde_json::Map<_, _>>(),
        "touches_search_window": touches_window,
    });
    value["blockers"] = json!(listed
        .iter()
        .take(10)
        .map(|&group_index| blocker_json(group_index))
        .collect::<Vec<_>>());
    if let Some((first, second, length)) = opening_pair {
        value["opens_a_way_together"] = json!({
            "blockers": [blocker_json(first), blocker_json(second)],
            "then_path_mm": length.map(|length| (length * 100.0).round() / 100.0),
        });
    }
    let describe = |group_index: usize| {
        let (id, members) = &groups[group_index];
        let blocker = &cover.blockers[*id];
        let at = format!(" at ({:.2}, {:.2})", blocker.at.0, blocker.at.1);
        if members.len() > 1 {
            format!(
                "the {} routing near{} ({} pieces)",
                blocker.net,
                at.trim_start_matches(" at"),
                members.len()
            )
        } else if blocker.net.is_empty() {
            format!("{}{at}", blocker.label)
        } else {
            format!("{} of {}{at}", blocker.label, blocker.net)
        }
    };
    let area_mm2 = region.area_cells.iter().sum::<usize>() as f64 * step * step;
    value["summary"] = json!(if touches_window && unjoined_in_window {
        format!(
            "This end has room: the search spread to the edge of its {} mm window. But the \
             unjoined copper of {net} inside the window is closed off at its own end{}. Run \
             find_routing_blockers on that end to see what boxes it in.",
            settings.radius_mm,
            if unjoined_pads.is_empty() {
                " (track or via ends only, no pads)".to_string()
            } else {
                format!(" (pads {})", unjoined_pads.join(", "))
            }
        )
    } else if touches_window {
        format!(
            "Not boxed in near the pad: the search reached the edge of its {} mm window without \
             finding unjoined copper of {net}. Widen search_radius_mm, or check that the rest \
             of the net is where it is expected.",
            settings.radius_mm
        )
    } else if !opens.is_empty() {
        let mut movable = opens.clone();
        movable
            .sort_by_key(|(group_index, _)| cover.blockers[groups[*group_index].0].kind == "pad");
        format!(
            "Boxed in: at {} mm track and {} mm clearance the pad can reach only {:.2} mm². \
             Moving or rerouting any one of these opens a way: {}.",
            settings.track_width_mm,
            settings.clearance_mm,
            area_mm2,
            movable
                .iter()
                .map(|(group_index, _)| describe(*group_index))
                .collect::<Vec<_>>()
                .join("; ")
        )
    } else if let Some((first, second, _)) = opening_pair {
        format!(
            "Boxed in: at {} mm track and {} mm clearance the pad can reach only {:.2} mm². \
             No single object closes it off; moving both {} and {} opens a way.",
            settings.track_width_mm,
            settings.clearance_mm,
            area_mm2,
            describe(first),
            describe(second)
        )
    } else {
        format!(
            "Boxed in: at {} mm track and {} mm clearance the pad can reach only {:.2} mm², and \
             moving any one or two of the objects round it does not open a way. A narrower \
             track, a smaller via, or a different placement is needed.",
            settings.track_width_mm, settings.clearance_mm, area_mm2
        )
    });
    Ok(Diagnosis { value })
}

/// Obstacles and the cells each covers. Sheets `0..layers` are the copper
/// layers for track centres; sheet `layers` is the via sheet.
struct Cover {
    blockers: Vec<Blocker>,
    /// Per blocker, every (sheet, cell) it covers.
    covered: Vec<Vec<(u8, u32)>>,
    /// Per sheet and cell, how many blockers cover it; 0 is free.
    count: Vec<Vec<u16>>,
}

impl Cover {
    fn new(layers: usize, cells: usize) -> Self {
        Self {
            blockers: Vec::new(),
            covered: Vec::new(),
            count: vec![vec![0; cells]; layers + 1],
        }
    }

    /// Register a blocker and return its id.
    fn add(&mut self, blocker: Blocker) -> usize {
        self.blockers.push(blocker);
        self.covered.push(Vec::new());
        self.blockers.len() - 1
    }

    /// Record that blocker `id` covers `cells` on `sheet`, each cell once,
    /// and empty the list.
    fn mark(&mut self, id: usize, sheet: usize, cells: &mut Vec<usize>) {
        cells.sort_unstable();
        cells.dedup();
        for &cell in cells.iter() {
            self.count[sheet][cell] = self.count[sheet][cell].saturating_add(1);
            self.covered[id].push((sheet as u8, cell as u32));
        }
        cells.clear();
    }

    /// Take an obstacle out of (`-1`) or put it back into (`1`) a count.
    /// A cell is free once no obstacle covers it, so lifting one out frees
    /// the cells only it covered.
    fn lift(&self, count: &mut [Vec<u16>], id: usize, by: i32) {
        for &(sheet, cell) in &self.covered[id] {
            let cell_count = &mut count[sheet as usize][cell as usize];
            *cell_count = if by < 0 {
                cell_count.saturating_sub(1)
            } else {
                cell_count.saturating_add(1)
            };
        }
    }
}

/// The result of one search.
struct Outcome {
    /// The node of unjoined copper reached, if any.
    reached: Option<usize>,
    /// The search got to the edge of its window.
    escaped: bool,
    /// Per node, the node it was reached from; `usize::MAX` for a start or
    /// an unreached node.
    parent: Vec<usize>,
    /// Per node, whether its cheapest cost is final.
    settled: Vec<bool>,
}

/// Cheapest-first search over (layer, cell) from the pad's copper to unjoined
/// copper of its net. Node `layer * cells + cell` is a cell on a layer.
struct Searcher<'a> {
    side_cells: usize,
    layer_count: usize,
    marks: &'a [Vec<u8>],
    allow_vias: bool,
}

impl Searcher<'_> {
    /// With `to_window`, a search that reaches the window's edge stops there:
    /// enough to show the pad is no longer boxed in.
    fn run(&self, count: &[Vec<u16>], to_window: bool) -> Outcome {
        let side_cells = self.side_cells;
        let cell_count = side_cells * side_cells;
        let node_count = self.layer_count * cell_count;
        // A cell is usable when nothing covers it, or the net's own copper is
        // on it (start and target cells sit inside their own clearance).
        let free = |layer: usize, cell: usize| {
            count[layer][cell] == 0 || self.marks[layer][cell] != UNMARKED
        };
        // Costs are whole numbers: 1000 per straight grid step, 1414 per
        // diagonal one, and a via costs as much as 20 straight steps.
        let straight_cost = 1000u64;
        let diagonal_cost = (straight_cost as f64 * std::f64::consts::SQRT_2).round() as u64;
        let via_cost = straight_cost * 20;
        let mut cost = vec![u64::MAX; node_count];
        let mut parent = vec![usize::MAX; node_count];
        let mut settled = vec![false; node_count];
        let mut heap = BinaryHeap::new();
        for (layer, sheet) in self.marks.iter().enumerate() {
            for (cell, mark) in sheet.iter().enumerate() {
                if *mark == JOINED {
                    let node = layer * cell_count + cell;
                    cost[node] = 0;
                    heap.push(Reverse((0u64, node)));
                }
            }
        }
        let mut reached = None;
        let mut escaped = false;
        while let Some(Reverse((node_cost, node))) = heap.pop() {
            // A node can be pushed more than once; only its cheapest counts.
            if settled[node] {
                continue;
            }
            settled[node] = true;
            let (layer, cell) = (node / cell_count, node % cell_count);
            if self.marks[layer][cell] == UNJOINED {
                reached = Some(node);
                break;
            }
            let (column, row) = ((cell % side_cells) as isize, (cell / side_cells) as isize);
            let last = side_cells as isize - 1;
            if column == 0 || row == 0 || column == last || row == last {
                escaped = true;
                if to_window {
                    break;
                }
            }
            let mut relax =
                |next: usize, extra: u64, heap: &mut BinaryHeap<Reverse<(u64, usize)>>| {
                    if !settled[next] && node_cost + extra < cost[next] {
                        cost[next] = node_cost + extra;
                        parent[next] = node;
                        heap.push(Reverse((node_cost + extra, next)));
                    }
                };
            for (column_step, row_step) in [
                (1, 0),
                (-1, 0),
                (0, 1),
                (0, -1),
                (1, 1),
                (1, -1),
                (-1, 1),
                (-1, -1),
            ] {
                let (next_column, next_row) = (column + column_step, row + row_step);
                if next_column < 0
                    || next_row < 0
                    || next_column >= side_cells as isize
                    || next_row >= side_cells as isize
                {
                    continue;
                }
                let next_cell = next_row as usize * side_cells + next_column as usize;
                if !free(layer, next_cell) {
                    continue;
                }
                // A diagonal step may not cut a corner: both cells beside it
                // must be free too.
                let diagonal = column_step != 0 && row_step != 0;
                if diagonal
                    && (!free(layer, row as usize * side_cells + next_column as usize)
                        || !free(layer, next_row as usize * side_cells + column as usize))
                {
                    continue;
                }
                relax(
                    layer * cell_count + next_cell,
                    if diagonal {
                        diagonal_cost
                    } else {
                        straight_cost
                    },
                    &mut heap,
                );
            }
            // A via to the same cell on every other layer, where one fits.
            if self.allow_vias && count[self.layer_count][cell] == 0 {
                for other in 0..self.layer_count {
                    if other != layer && free(other, cell) {
                        relax(other * cell_count + cell, via_cost, &mut heap);
                    }
                }
            }
        }
        Outcome {
            reached,
            escaped,
            parent,
            settled,
        }
    }
}

/// The path to `end` as corners per layer; its length and via count.
fn path_json(
    parent: &[usize],
    end: usize,
    cell_count: usize,
    grid: &Grid,
    layers: &[String],
) -> (Value, f64, usize) {
    // Follow the parents back to a start, then turn the list round.
    let mut nodes = vec![end];
    while parent[*nodes.last().unwrap()] != usize::MAX {
        nodes.push(parent[*nodes.last().unwrap()]);
    }
    nodes.reverse();
    // Each leg is a run of points on one layer; a via joins one leg to the next.
    let mut legs: Vec<(usize, Vec<Point>)> = Vec::new();
    let mut vias = Vec::new();
    let mut length = 0.0;
    for (position, &node) in nodes.iter().enumerate() {
        let (layer, cell) = (node / cell_count, node % cell_count);
        let point = grid.cell_point(cell);
        match legs.last_mut() {
            Some((leg_layer, points)) if *leg_layer == layer => {
                let last = *points.last().unwrap();
                length += (point.0 - last.0).hypot(point.1 - last.1);
                // Drop the middle point of three in line (zero cross product).
                if points.len() >= 2 {
                    let before = points[points.len() - 2];
                    let cross = (last.0 - before.0) * (point.1 - last.1)
                        - (last.1 - before.1) * (point.0 - last.0);
                    if cross.abs() < 1e-9 {
                        points.pop();
                    }
                }
                points.push(point);
            }
            _ => {
                if position > 0 {
                    vias.push(json!({ "x": mm(point.0), "y": mm(point.1) }));
                }
                legs.push((layer, vec![point]));
            }
        }
    }
    let via_count = vias.len();
    (
        json!({
            "length_mm": (length * 100.0).round() / 100.0,
            "vias": vias,
            "legs": legs.iter().map(|(layer, points)| json!({
                "layer": layers[*layer],
                "points": points.iter().map(|point| json!({ "x": mm(point.0), "y": mm(point.1) })).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
        }),
        length,
        via_count,
    )
}

/// Other nets' pours the path runs through, which will be cut back round it
/// on the next refill (and may be split; `find_pour_fragments` finds pieces
/// left cut off).
fn pours_crossed(board: &PourBoard, net: &str, path: &Value) -> Vec<Value> {
    let mut found = Vec::new();
    for leg in path["legs"].as_array().into_iter().flatten() {
        let layer = leg["layer"].as_str().unwrap_or_default();
        let points = leg["points"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|point| Some((point["x"].as_f64()?, point["y"].as_f64()?)))
            .collect::<Vec<_>>();
        // Sample each stretch every 0.1 mm.
        let samples = points
            .windows(2)
            .flat_map(|stretch| {
                let (from, to) = (stretch[0], stretch[1]);
                let steps = ((to.0 - from.0).hypot(to.1 - from.1) / 0.1).ceil().max(1.0) as usize;
                (0..=steps).map(move |sample| {
                    let t = sample as f64 / steps as f64;
                    (from.0 + t * (to.0 - from.0), from.1 + t * (to.1 - from.1))
                })
            })
            .collect::<Vec<_>>();
        for zone in board
            .zones
            .iter()
            .filter(|zone| zone.zone_type == "copper" && zone.net_name != net)
        {
            if zone_pieces(zone)
                .iter()
                .filter(|piece| piece.layer == layer)
                .any(|piece| samples.iter().any(|sample| piece.holds(*sample, 0.0)))
            {
                let entry = json!({ "net": zone.net_name, "layer": layer, "zone": zone.name });
                if !found.contains(&entry) {
                    found.push(entry);
                }
            }
        }
    }
    found
}

/// The unjoined item the search reached: nearest to `point` on `layer`.
fn target_name(copper: &NetCopper, item_names: &[String], layer: &str, point: Point) -> String {
    // (distance, item) of the nearest unjoined item so far.
    let mut best: Option<(f64, usize)> = None;
    let mut consider = |item: usize, distance: f64| {
        if !copper.joined[item] && best.is_none_or(|(best_distance, _)| distance < best_distance) {
            best = Some((distance, item));
        }
    };
    // Items run in join order: pieces, vias, pads, segments.
    let mut item = 0usize;
    for piece in &copper.pieces {
        if piece.layer == layer {
            consider(
                item,
                if piece.holds(point, 0.0) {
                    0.0
                } else {
                    piece.edge_distance(point)
                },
            );
        }
        item += 1;
    }
    for via in &copper.vias {
        consider(
            item,
            (via.position.x - point.0).hypot(via.position.y - point.1) - via_radius(via),
        );
        item += 1;
    }
    for pad in &copper.pads {
        if pad.on_layer(layer) {
            consider(item, pad.distance(point));
        }
        item += 1;
    }
    for segment in &copper.segments {
        if segment.layer == layer {
            consider(
                item,
                distance_to_segment(point, segment.start, segment.end) - segment.half_width,
            );
        }
        item += 1;
    }
    best.map_or_else(
        || "copper of the net".to_string(),
        |(_, item)| item_names[item].clone(),
    )
}

/// Track width and clearance of the net's netclass, from the project file:
/// (class name, track width, clearance, via diameter if set).
fn netclass_rules(board: &std::path::Path, net: &str) -> Option<(String, f64, f64, Option<f64>)> {
    let text = std::fs::read_to_string(board.with_extension("kicad_pro")).ok()?;
    let project: Value = serde_json::from_str(&text).ok()?;
    let settings = &project["net_settings"];
    let class = settings["netclass_patterns"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|entry| {
            entry["pattern"]
                .as_str()
                .is_some_and(|pattern| super::pcb_routing::wildcard_matches(pattern, net))
        })
        .and_then(|entry| entry["netclass"].as_str())
        .unwrap_or("Default");
    let classes = settings["classes"].as_array()?;
    let class_named = |name: &str| {
        classes
            .iter()
            .find(|class_entry| class_entry["name"].as_str() == Some(name))
    };
    let found = class_named(class).or_else(|| class_named("Default"))?;
    let default_class = class_named("Default");
    // A field of the class, else of the Default class.
    let value = |field: &str| {
        found[field]
            .as_f64()
            .or_else(|| default_class.and_then(|default| default[field].as_f64()))
    };
    Some((
        found["name"].as_str().unwrap_or(class).to_string(),
        value("track_width")?,
        value("clearance")?,
        value("via_diameter"),
    ))
}

/// A positive millimetre argument, or `None` when it is absent.
fn positive(args: &Value, field: &str) -> std::result::Result<Option<f64>, CallToolResult> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => match value.as_f64() {
            Some(number) if number.is_finite() && number > 0.0 => Ok(Some(number)),
            _ => Err(invalid_arg(
                field,
                "must be a positive number of millimetres",
            )),
        },
    }
}

/// The `find_routing_blockers` tool: read the live board and diagnose one pad.
pub(crate) async fn handle_find_routing_blockers(
    args: &Value,
    ctx: &ToolContext,
) -> Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let Some(reference) = args["reference"]
        .as_str()
        .filter(|reference| !reference.is_empty())
    else {
        return Ok(invalid_arg("reference", "name the part, e.g. 'U3'"));
    };
    let Some(pad) = args["pad"].as_str().filter(|pad| !pad.is_empty()) else {
        return Ok(invalid_arg("pad", "name the pad number, e.g. '12'"));
    };
    let numbers = match (|| {
        Ok::<_, CallToolResult>((
            positive(args, "track_width_mm")?,
            positive(args, "clearance_mm")?,
            positive(args, "via_size_mm")?,
            positive(args, "edge_clearance_mm")?.unwrap_or(0.3),
            positive(args, "search_radius_mm")?.unwrap_or(8.0),
            positive(args, "grid_mm")?.unwrap_or(0.05),
        ))
    })() {
        Ok(numbers) => numbers,
        Err(refusal) => return Ok(refusal),
    };
    let (width, clearance, via, edge, radius, grid) = numbers;
    if radius > 30.0 {
        return Ok(invalid_arg("search_radius_mm", "must be at most 30 mm"));
    }
    if !(0.01..=0.5).contains(&grid) {
        return Ok(invalid_arg("grid_mm", "must be between 0.01 and 0.5 mm"));
    }
    if (2.0 * radius / grid) > 1600.0 {
        return Ok(invalid_arg(
            "grid_mm",
            "too fine for this search radius; keep search_radius_mm / grid_mm at 800 or less",
        ));
    }
    let allow_vias = args["allow_vias"].as_bool().unwrap_or(true);
    let pours_block = args["pours_block"].as_bool().unwrap_or(false);
    let (reference, pad) = (reference.to_string(), pad.to_string());
    let board_path = board.clone();

    let result = with_board_ipc_classified(ctx, &board, move |client, document| {
        let snapshot = PourBoard {
            pads: client.get_all_footprint_pads_in(document.clone())?,
            tracks: client.get_tracks_in(document.clone(), None, None)?,
            arcs: client.get_track_arcs_in(document.clone(), None, None)?,
            vias: client.get_vias_in(document.clone(), None)?,
            zones: client.get_zones_in(document.clone())?,
            edges: board_edges(&client.save_document_to_string_in(document.clone())?),
        };
        let layer_count = client.get_enabled_layers_in(document)?.copper_layer_count;
        Ok((snapshot, layer_count))
    })
    .await?;
    let (snapshot, layer_count) = match result {
        Ok(result) => result,
        Err(failure) => {
            let reason = failure.message().to_string();
            let text = if reason.contains("AS_BUSY") || reason.contains("not running") {
                crate::tools::live_board_failure_text(&reason)
            } else {
                format!("find_routing_blockers refused: {reason}")
            };
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::HandlerError { reason },
                text,
            ));
        }
    };

    let net = snapshot
        .pads
        .iter()
        .find(|(pad_reference, ipc_pad)| *pad_reference == reference && ipc_pad.number == pad)
        .map(|(_, ipc_pad)| ipc_pad.net.clone())
        .unwrap_or_default();
    // Arguments win over the netclass, which wins over the defaults.
    let rules = netclass_rules(&board_path, &net);
    let settings = Settings {
        track_width_mm: width.or(rules.as_ref().map(|rules| rules.1)).unwrap_or(0.2),
        clearance_mm: clearance
            .or(rules.as_ref().map(|rules| rules.2))
            .unwrap_or(0.2),
        via_size_mm: via
            .or(rules.as_ref().and_then(|rules| rules.3))
            .unwrap_or(0.6),
        edge_clearance_mm: edge,
        allow_vias,
        pours_block,
        radius_mm: radius,
        grid_mm: grid,
    };
    let rules_from = match (&rules, width.is_some() && clearance.is_some()) {
        (_, true) => "arguments".to_string(),
        (Some((class, ..)), false) => format!("netclass '{class}' (arguments override)"),
        (None, false) => "defaults (no netclass found in the project file)".to_string(),
    };
    let diagnosis = tokio::task::spawn_blocking(move || {
        diagnose(&snapshot, layer_count, &reference, &pad, settings)
    })
    .await?;
    match diagnosis {
        Ok(mut diagnosis) => {
            if diagnosis.value.get("search").is_some() {
                diagnosis.value["search"]["rules_from"] = json!(rules_from);
            }
            diagnosis.value["fill_note"] = json!(
                "Pours are read as KiCad last filled them; refill first if they may be stale."
            );
            Ok(CallToolResult::json(&diagnosis.value))
        }
        Err(reason) => Ok(CallToolResult::error_kind(
            ToolErrorKind::InvalidArgument {
                field: "pad".to_string(),
                reason: reason.clone(),
            },
            reason,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use konnect_ipc::{IpcPad, IpcTrack, IpcVector2, IpcVia};

    fn pad(
        reference: &str,
        number: &str,
        net: &str,
        x: f64,
        y: f64,
        layer: &str,
    ) -> (String, IpcPad) {
        (
            reference.into(),
            IpcPad {
                uuid: None,
                number: number.into(),
                x,
                y,
                net: net.into(),
                layers: vec![layer.into()],
                pad_type: Some("smd".into()),
                rotation_deg: Some(0.0),
                shape: Some("rectangle".into()),
                size: Some(IpcVector2 { x: 0.6, y: 0.6 }),
                drill: None,
                copper_layers: vec![],
            },
        )
    }

    fn track(net: &str, layer: &str, start: Point, end: Point) -> IpcTrack {
        IpcTrack {
            uuid: String::new(),
            locked: false,
            net_name: net.into(),
            layer: layer.into(),
            width: 0.2,
            start: IpcVector2 {
                x: start.0,
                y: start.1,
            },
            end: IpcVector2 { x: end.0, y: end.1 },
        }
    }

    fn via(net: &str, x: f64, y: f64) -> IpcVia {
        IpcVia {
            uuid: String::new(),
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

    fn settings(allow_vias: bool) -> Settings {
        Settings {
            track_width_mm: 0.2,
            clearance_mm: 0.2,
            via_size_mm: 0.6,
            edge_clearance_mm: 0.3,
            allow_vias,
            pours_block: false,
            radius_mm: 4.0,
            grid_mm: 0.05,
        }
    }

    /// U1.1 at the origin must reach R1.1 three millimetres to the right.
    fn open_board() -> PourBoard {
        PourBoard {
            pads: vec![
                pad("U1", "1", "SIG", 0.0, 0.0, "F.Cu"),
                pad("R1", "1", "SIG", 3.0, 0.0, "F.Cu"),
            ],
            ..PourBoard::default()
        }
    }

    #[test]
    fn a_fine_pitch_pin_escapes_between_its_neighbours() {
        // Three QFN pins at 0.4 mm pitch, 0.875 x 0.2 mm, and the net's other
        // end 2 mm out to the left.
        let mut board = PourBoard::default();
        for (offset, net) in [(-1.0, "A"), (0.0, "SIG"), (1.0, "B")] {
            let (reference, mut ipc_pad) = pad(
                "U1",
                &format!("{}", offset as i32 + 2),
                net,
                139.7625,
                129.2 + 0.4 * offset,
                "B.Cu",
            );
            ipc_pad.size = Some(IpcVector2 { x: 0.875, y: 0.2 });
            board.pads.push((reference, ipc_pad));
        }
        board.pads.push(pad("R1", "1", "SIG", 137.0, 129.2, "B.Cu"));
        let found = diagnose(&board, 2, "U1", "2", settings(false))
            .unwrap()
            .value;
        assert_eq!(found["routable"], true, "{found}");
    }

    #[test]
    fn copper_layer_names_follow_the_count() {
        assert_eq!(copper_layers(2), vec!["F.Cu", "B.Cu"]);
        assert_eq!(copper_layers(4), vec!["F.Cu", "In1.Cu", "In2.Cu", "B.Cu"]);
    }

    #[test]
    fn an_open_way_gives_a_path() {
        let found = diagnose(&open_board(), 2, "U1", "1", settings(true))
            .unwrap()
            .value;
        assert_eq!(found["routable"], true, "{found}");
        assert_eq!(found["reaches"]["what"], "pad R1.1");
        let length = found["path"]["length_mm"].as_f64().unwrap();
        assert!((2.0..3.2).contains(&length), "{length}");
        assert!(found["path"]["vias"].as_array().unwrap().is_empty());
    }

    /// A ring of GND track round U1.1 on F.Cu, with a gap only on B.Cu.
    fn ringed_board() -> PourBoard {
        let mut board = open_board();
        let ring = [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)];
        for side in 0..4 {
            board
                .tracks
                .push(track("GND", "F.Cu", ring[side], ring[(side + 1) % 4]));
        }
        board
    }

    #[test]
    fn a_ring_of_other_copper_is_named_as_the_blocker() {
        let found = diagnose(&ringed_board(), 2, "U1", "1", settings(false))
            .unwrap()
            .value;
        assert_eq!(found["routable"], false, "{found}");
        assert_eq!(found["reachable"]["touches_search_window"], false);
        // The four sides are one joined route, listed once.
        let blockers = found["blockers"].as_array().unwrap();
        assert_eq!(blockers.len(), 1, "{blockers:?}");
        let ring = &blockers[0];
        assert_eq!(ring["kind"], "track");
        assert_eq!(ring["net"], "GND");
        assert_eq!(ring["pieces"], 4);
        assert_eq!(ring["share"], 100.0);
        assert_eq!(ring["opens_a_way_alone"], true);
        assert!(found["summary"].as_str().unwrap().contains("GND routing"));
    }

    #[test]
    fn a_via_inside_the_ring_escapes_it_and_a_via_in_the_way_is_named() {
        let found = diagnose(&ringed_board(), 2, "U1", "1", settings(true))
            .unwrap()
            .value;
        assert_eq!(found["routable"], true, "{found}");
        assert_eq!(found["path"]["vias"].as_array().unwrap().len(), 2);

        // Crowd the inside of the ring with other-net vias so no via fits.
        let mut board = ringed_board();
        for (x, y) in [(-0.55, -0.55), (0.55, -0.55), (-0.55, 0.55), (0.55, 0.55)] {
            board.vias.push(via("VCC", x, y));
        }
        let found = diagnose(&board, 2, "U1", "1", settings(true))
            .unwrap()
            .value;
        assert_eq!(found["routable"], false, "{found}");
        let blockers = found["blockers"].as_array().unwrap();
        assert!(
            blockers
                .iter()
                .any(|b| b["kind"] == "via" && b["net"] == "VCC"),
            "{blockers:?}"
        );
    }

    #[test]
    fn only_objects_whose_removal_opens_a_way_are_called_decisive() {
        // U1.1 in a corridor of GND track closed at the left; two VCC vias
        // close it at the right, each covering the whole width. Moving one
        // via leaves the other in the way; moving a wall opens it.
        let mut board = open_board();
        board.pads[1].1.x = 5.0;
        board
            .tracks
            .push(track("GND", "F.Cu", (-1.0, -0.7), (3.0, -0.7)));
        board
            .tracks
            .push(track("GND", "F.Cu", (-1.0, 0.7), (3.0, 0.7)));
        board
            .tracks
            .push(track("GND", "F.Cu", (-1.0, -0.7), (-1.0, 0.7)));
        board.vias.push(via("VCC", 2.5, -0.25));
        board.vias.push(via("VDD", 2.5, 0.25));
        let found = diagnose(&board, 2, "U1", "1", settings(false))
            .unwrap()
            .value;
        assert_eq!(found["routable"], false, "{found}");
        let blockers = found["blockers"].as_array().unwrap();
        for b in blockers {
            let decisive = b["opens_a_way_alone"] == true;
            assert_eq!(decisive, b["kind"] == "track", "{b}");
        }
        assert_eq!(blockers[0]["kind"], "track");
    }

    #[test]
    fn a_pad_already_joined_to_everything_is_said_so() {
        let mut board = open_board();
        board
            .tracks
            .push(track("SIG", "F.Cu", (0.0, 0.0), (3.0, 0.0)));
        let found = diagnose(&board, 2, "U1", "1", settings(true))
            .unwrap()
            .value;
        assert_eq!(found["already_joined"], true);
    }

    #[test]
    fn a_missing_or_netless_pad_is_refused() {
        assert!(diagnose(&open_board(), 2, "U9", "1", settings(true)).is_err());
        let mut board = open_board();
        board.pads.push(pad("H1", "1", "", 5.0, 5.0, "F.Cu"));
        assert!(diagnose(&board, 2, "H1", "1", settings(true))
            .unwrap_err()
            .contains("no net"));
    }
}
