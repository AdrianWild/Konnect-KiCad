//! `edit_routing` and `find_via_sites`: hand-finishing routing on the live
//! board.
//!
//! `edit_routing` takes a list of edits (delete tracks, arcs and vias by UUID or
//! by net inside a rectangle, add a track as a polyline, add a via, move a via),
//! checks every new piece of copper against the board, and applies the whole
//! list as one KiCad commit, so a single Ctrl+Z undoes it. A dry run returns the
//! checks only.
//!
//! `find_via_sites` lists where a through via of a given size fits near a
//! point: clear of other nets' copper on every layer, inside the board, outside
//! via keepouts and, when asked, on a net's main pour.
//!
//! The checks are pure functions over a [`PourBoard`] snapshot, so they are
//! unit-tested without KiCad; only the handlers talk to it.

use super::autoroute::{
    board_edges, created_ids_of, distance_to_segment, inside, polygon_edges, segment_to_segment,
    Point,
};
use super::pour_fragments::{analyse, copper_rank, segments, zone_pieces, Piece, PourBoard};
use super::routing_blockers::copper_layers;
use crate::mcp::{error::ToolErrorKind, protocol::CallToolResult};
use crate::tool;
use crate::tools::{
    get_path, invalid_arg, with_board_ipc_classified, BoardAccess, ToolContext, ToolDef,
};
use anyhow::{bail, Context, Result};
use konnect_ipc::IpcPad;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Gaps this much under the clearance still pass: KiCad stores nanometres and
/// coordinates arrive rounded, so an exact-clearance placement can read a hair
/// short.
const TOLERANCE_MM: f64 = 0.0005;

/// How close a track end must be to copper of its net to count as joined.
const TOUCH_MM: f64 = 0.001;

/// Items per `CreateItems` request; one commit holds them all.
const CREATE_CHUNK: usize = 400;

/// Most edits accepted in one call.
const MAX_EDITS: usize = 2000;

/// Round to a micrometre for output.
fn mm(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

/// A point as `{x, y}` in output.
fn point_json(point: Point) -> Value {
    json!({ "x": mm(point.0), "y": mm(point.1) })
}

/// The point on segment `a`–`b` nearest to `p`.
fn closest_on(a: Point, b: Point, p: Point) -> Point {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let length_sq = dx * dx + dy * dy;
    if length_sq <= f64::EPSILON {
        return a;
    }
    let t = (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / length_sq).clamp(0.0, 1.0);
    (a.0 + t * dx, a.1 + t * dy)
}

/// Distance between two points.
fn apart(a: Point, b: Point) -> f64 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

// ─── Board copper (pure) ────────────────────────────────────────────────────

/// Copper layers from first to last, inclusive, by stack rank.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Span {
    first: u32,
    last: u32,
}

impl Span {
    /// Every copper layer.
    const ALL: Span = Span {
        first: 0,
        last: u32::MAX,
    };

    /// The layers between two named copper layers, in either order. A name
    /// Konnect cannot rank widens the span to every layer.
    fn between(start: &str, end: &str) -> Span {
        match (copper_rank(start), copper_rank(end)) {
            (Some(a), Some(b)) => Span {
                first: a.min(b),
                last: a.max(b),
            },
            _ => Span::ALL,
        }
    }

    /// Whether the span includes a layer (an unranked name counts as included).
    fn has(&self, layer: &str) -> bool {
        copper_rank(layer).is_none_or(|rank| self.first <= rank && rank <= self.last)
    }

    /// Whether two spans share a layer.
    fn meets(&self, other: &Span) -> bool {
        self.first <= other.last && other.first <= self.last
    }
}

/// Whether a list of layer names covers `layer`, wildcards included.
fn names_layer(layers: &[String], layer: &str) -> bool {
    layers.iter().any(|on| {
        on == layer || on == "*.Cu" || (on == "F&B.Cu" && (layer == "F.Cu" || layer == "B.Cu"))
    })
}

/// A pad's copper as a rounded rectangle: the box `core` (half sizes, in the
/// pad's own frame) grown by `round` on every side. A circle is an empty core
/// grown by its radius, an oval a line grown by half its width, a rectangle a
/// box with no rounding. Trapezoid, chamfered and custom pads use their
/// bounding rectangle (custom: the anchor pad), which can only over-report.
#[derive(Debug, Clone)]
pub(crate) struct PadShape {
    /// `REF.number`, for messages.
    pub label: String,
    pub net: String,
    pub centre: Point,
    core: (f64, f64),
    round: f64,
    rotation_deg: f64,
    /// Through-hole (plated or not): copper, or a hole, on every layer.
    every_layer: bool,
    layers: Vec<String>,
}

impl PadShape {
    /// The shape of a pad as KiCad reports it.
    pub(crate) fn from_ipc(reference: &str, pad: &IpcPad) -> Self {
        let size = pad
            .size
            .as_ref()
            .map_or((0.5, 0.5), |size| (size.x, size.y));
        let half = (size.0 / 2.0, size.1 / 2.0);
        let shorter = half.0.min(half.1);
        let round = match pad.shape.as_deref() {
            Some("circle") => half.0.max(half.1),
            Some("oval") => shorter,
            Some("roundrect") => {
                let ratio = pad
                    .copper_layers
                    .first()
                    .and_then(|layer| layer.corner_rounding_ratio)
                    .unwrap_or(0.25)
                    .clamp(0.0, 0.5);
                ratio * 2.0 * shorter
            }
            _ => 0.0,
        };
        let core = if pad.shape.as_deref() == Some("circle") {
            (0.0, 0.0)
        } else {
            ((half.0 - round).max(0.0), (half.1 - round).max(0.0))
        };
        let every_layer = matches!(pad.pad_type.as_deref(), Some("thru_hole" | "np_thru_hole"))
            || pad.layers.iter().any(|layer| layer == "*.Cu");
        Self {
            label: format!("{}.{}", reference, pad.number),
            net: pad.net.clone(),
            centre: (pad.x, pad.y),
            core,
            round,
            rotation_deg: pad.rotation_deg.unwrap_or(0.0),
            every_layer,
            layers: pad
                .layers
                .iter()
                .filter(|layer| layer.ends_with(".Cu"))
                .cloned()
                .collect(),
        }
    }

    /// Whether the pad has copper on a layer.
    fn on_layer(&self, layer: &str) -> bool {
        self.every_layer || names_layer(&self.layers, layer)
    }

    /// Whether the pad has copper on any layer of a span.
    fn on_span(&self, span: &Span) -> bool {
        self.every_layer || self.layers.iter().any(|layer| span.has(layer))
    }

    /// A board point in the pad's own frame, same convention as `PadCopper`:
    /// KiCad's Y points down and its angles turn counter-clockwise on screen.
    fn to_local(&self, p: Point) -> Point {
        let (sin, cos) = self.rotation_deg.to_radians().sin_cos();
        let (dx, dy) = (p.0 - self.centre.0, p.1 - self.centre.1);
        (dx * cos - dy * sin, dx * sin + dy * cos)
    }

    /// Distance from a point to the pad's copper; zero or less inside it.
    pub(crate) fn distance(&self, p: Point) -> f64 {
        box_distance(self.to_local(p), self.core) - self.round
    }

    /// Distance from a segment to the pad's copper; zero or less when it enters.
    pub(crate) fn segment_distance(&self, a: Point, b: Point) -> f64 {
        box_segment_distance(self.to_local(a), self.to_local(b), self.core) - self.round
    }

    /// The farthest the pad's copper reaches from its centre.
    fn reach(&self) -> f64 {
        self.core.0.hypot(self.core.1) + self.round
    }
}

/// Distance from a point to an axis-aligned box centred on the origin with
/// half sizes `half`; zero inside.
fn box_distance(p: Point, half: (f64, f64)) -> f64 {
    let qx = p.0.abs() - half.0;
    let qy = p.1.abs() - half.1;
    qx.max(0.0).hypot(qy.max(0.0))
}

/// Distance from a segment to an axis-aligned box centred on the origin; zero
/// when it touches or enters. The box is convex, so the closest pair is an end
/// of the segment against the box, or the segment against one of its sides.
fn box_segment_distance(a: Point, b: Point, half: (f64, f64)) -> f64 {
    let corners = [
        (-half.0, -half.1),
        (half.0, -half.1),
        (half.0, half.1),
        (-half.0, half.1),
    ];
    let mut best = box_distance(a, half).min(box_distance(b, half));
    for side in 0..4 {
        best = best.min(segment_to_segment(
            a,
            b,
            corners[side],
            corners[(side + 1) % 4],
        ));
    }
    best
}

/// A straight piece of track copper: an existing track, a piece of an
/// existing arc, or a segment the batch adds.
#[derive(Debug, Clone)]
struct SegmentCopper {
    label: String,
    net: String,
    layer: String,
    start: Point,
    end: Point,
    half_width: f64,
    /// Index of the edit that adds it, for new copper.
    edit: Option<usize>,
}

/// A via's copper: a disc on each layer it spans.
#[derive(Debug, Clone)]
struct ViaCopper {
    label: String,
    net: String,
    at: Point,
    radius: f64,
    span: Span,
    edit: Option<usize>,
}

/// One filled polygon of a copper pour, with its net.
#[derive(Debug, Clone)]
struct PourPiece {
    net: String,
    piece: Piece,
}

/// A rule area that keeps tracks or vias out.
#[derive(Debug, Clone)]
struct RuleArea {
    label: String,
    layers: Vec<String>,
    edges: Vec<(Point, Point)>,
    tracks: bool,
    vias: bool,
}

/// Everything on the board new copper is checked against, less what the
/// batch removes.
#[derive(Debug, Default)]
struct CopperMap {
    pads: Vec<PadShape>,
    segments: Vec<SegmentCopper>,
    vias: Vec<ViaCopper>,
    pours: Vec<PourPiece>,
    rule_areas: Vec<RuleArea>,
    edges: Vec<(Point, Point)>,
}

impl CopperMap {
    /// The board's copper, leaving out the tracks, arcs and vias in `skip`.
    fn new(board: &PourBoard, skip: &BTreeSet<String>) -> Self {
        let pads = board
            .pads
            .iter()
            .map(|(reference, pad)| PadShape::from_ipc(reference, pad))
            .collect();
        // `segments` flattens arcs; recover which item each piece came from.
        let mut owners = board
            .tracks
            .iter()
            .map(|track| (track.uuid.clone(), "track"))
            .collect::<Vec<_>>();
        for arc in &board.arcs {
            let pieces = super::autoroute::flatten_arc(
                (arc.start.x, arc.start.y),
                (arc.mid.x, arc.mid.y),
                (arc.end.x, arc.end.y),
            )
            .len()
            .saturating_sub(1);
            owners.extend(std::iter::repeat_n((arc.uuid.clone(), "arc"), pieces));
        }
        let segments = segments(board)
            .into_iter()
            .zip(owners)
            .filter(|(_, (id, _))| !skip.contains(id))
            .map(|(segment, (id, kind))| SegmentCopper {
                label: format!("{kind} {id}"),
                net: segment.net,
                layer: segment.layer,
                start: segment.start,
                end: segment.end,
                half_width: segment.half_width,
                edit: None,
            })
            .collect();
        let vias = board
            .vias
            .iter()
            .filter(|via| !skip.contains(&via.uuid))
            .map(|via| ViaCopper {
                label: format!("via {}", via.uuid),
                net: via.net_name.clone(),
                at: (via.position.x, via.position.y),
                radius: super::pour_fragments::via_radius(via),
                span: if via.via_type == "through" {
                    Span::ALL
                } else {
                    Span::between(&via.start_layer, &via.end_layer)
                },
                edit: None,
            })
            .collect();
        let mut pours = Vec::new();
        let mut rule_areas = Vec::new();
        for zone in &board.zones {
            if zone.zone_type == "copper" && !zone.net_name.is_empty() {
                pours.extend(zone_pieces(zone).into_iter().map(|piece| PourPiece {
                    net: zone.net_name.clone(),
                    piece,
                }));
            } else if let Some(keepout) = zone
                .keepout
                .as_ref()
                .filter(|keepout| keepout.tracks || keepout.vias)
            {
                if zone.outline.len() >= 3 {
                    rule_areas.push(RuleArea {
                        label: if zone.name.is_empty() {
                            format!("rule area {}", zone.uuid)
                        } else {
                            format!("rule area '{}'", zone.name)
                        },
                        layers: zone.layers.clone(),
                        edges: polygon_edges(&zone.outline),
                        tracks: keepout.tracks,
                        vias: keepout.vias,
                    });
                }
            }
        }
        Self {
            pads,
            segments,
            vias,
            pours,
            rule_areas,
            edges: board.edges.clone(),
        }
    }

    /// Keep only what lies within `reach` of `centre`, so that testing many
    /// candidate points near it stays quick.
    fn window(&mut self, centre: Point, reach: f64) {
        self.pads
            .retain(|pad| apart(pad.centre, centre) <= reach + pad.reach());
        self.segments.retain(|segment| {
            distance_to_segment(centre, segment.start, segment.end) <= reach + segment.half_width
        });
        self.vias
            .retain(|via| apart(via.at, centre) <= reach + via.radius);
        self.pours.retain(|pour| {
            let (min_x, min_y, max_x, max_y) = pour.piece.bbox;
            centre.0 >= min_x - reach
                && centre.0 <= max_x + reach
                && centre.1 >= min_y - reach
                && centre.1 <= max_y + reach
        });
    }
}

// ─── Checks (pure) ──────────────────────────────────────────────────────────

/// How serious a finding is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Severity {
    /// Refuses the batch unless forced.
    Problem,
    /// Reported; never refuses.
    Warning,
    /// For information: new copper over another net's pour, which gives way on
    /// the next refill.
    Note,
}

/// One result of the checks.
#[derive(Debug, Clone)]
pub(crate) struct Finding {
    pub severity: Severity,
    /// Index of the edit it concerns.
    pub edit: usize,
    /// `clearance`, `board_edge`, `rule_area`, `pour`, `dangling_end`,
    /// `via_unconnected`, `detached_track_end`, `locked`.
    pub kind: &'static str,
    pub message: String,
    pub at: Point,
    pub layer: Option<String>,
    /// What the new copper meets: a UUID, a pad, a rule area.
    pub other: Option<String>,
}

impl Finding {
    /// As reported.
    fn json(&self) -> Value {
        json!({
            "edit": self.edit,
            "kind": self.kind,
            "message": self.message,
            "at": point_json(self.at),
            "layer": self.layer,
            "other": self.other,
        })
    }
}

/// Clearances the checks hold new copper to.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CheckSettings {
    /// Copper to copper of another net.
    pub clearance_mm: f64,
    /// Copper to the board edge.
    pub edge_clearance_mm: f64,
    /// Other nets' pour fills as obstacles. Off by default: a pour is cut back
    /// around new copper when it is refilled, so overlap is only noted.
    pub pours_block: bool,
}

/// Whether two items share a net. Copper with no net shares none, so a pad
/// left unconnected is an obstacle to everything.
fn same_net(first: &str, second: &str) -> bool {
    !first.is_empty() && first == second
}

/// Checks pieces of new copper against a [`CopperMap`].
struct Checker<'a> {
    map: &'a CopperMap,
    settings: CheckSettings,
}

impl Checker<'_> {
    /// Record a clearance shortfall.
    #[allow(clippy::too_many_arguments)]
    fn clearance(
        &self,
        out: &mut Vec<Finding>,
        edit: usize,
        what: &str,
        gap: f64,
        at: Point,
        layer: Option<&str>,
        other_label: &str,
        other_net: &str,
    ) {
        out.push(Finding {
            severity: Severity::Problem,
            edit,
            kind: "clearance",
            message: format!(
                "{what} is {:.3} mm from {other_label}{}; needs {} mm",
                gap.max(0.0),
                if other_net.is_empty() {
                    " (no net)".to_string()
                } else {
                    format!(" ({other_net})")
                },
                self.settings.clearance_mm
            ),
            at,
            layer: layer.map(str::to_string),
            other: Some(other_label.to_string()),
        });
    }

    /// Whether `gap` falls short of the clearance.
    fn short(&self, gap: f64) -> bool {
        gap < self.settings.clearance_mm - TOLERANCE_MM
    }

    /// Whether another new item was already checked against this one: each
    /// pair of new items is reported once, from the lower edit.
    fn seen(own: Option<usize>, other: Option<usize>) -> bool {
        matches!((own, other), (Some(own), Some(other)) if other < own)
    }

    /// Check a new track segment.
    fn segment(&self, new: &SegmentCopper, out: &mut Vec<Finding>) {
        let edit = new.edit.unwrap_or_default();
        let (a, b, layer) = (new.start, new.end, new.layer.as_str());
        let what = format!("New track on {layer}");
        for pad in &self.map.pads {
            if same_net(&pad.net, &new.net) || !pad.on_layer(layer) {
                continue;
            }
            // Cheap reject on the pad's bounding circle first.
            if distance_to_segment(pad.centre, a, b) - pad.reach() - new.half_width
                > self.settings.clearance_mm
            {
                continue;
            }
            let gap = pad.segment_distance(a, b) - new.half_width;
            if self.short(gap) {
                let at = closest_on(a, b, pad.centre);
                self.clearance(
                    out,
                    edit,
                    &what,
                    gap,
                    at,
                    Some(layer),
                    &format!("pad {}", pad.label),
                    &pad.net,
                );
            }
        }
        for other in &self.map.segments {
            if same_net(&other.net, &new.net)
                || other.layer != layer
                || Self::seen(new.edit, other.edit)
            {
                continue;
            }
            let gap = segment_to_segment(a, b, other.start, other.end)
                - new.half_width
                - other.half_width;
            if self.short(gap) {
                // The point of the new segment nearest the other one.
                let at =
                    [
                        a,
                        b,
                        closest_on(a, b, other.start),
                        closest_on(a, b, other.end),
                    ]
                    .into_iter()
                    .min_by(|p, q| {
                        distance_to_segment(*p, other.start, other.end)
                            .total_cmp(&distance_to_segment(*q, other.start, other.end))
                    })
                    .unwrap_or(a);
                self.clearance(
                    out,
                    edit,
                    &what,
                    gap,
                    at,
                    Some(layer),
                    &other.label,
                    &other.net,
                );
            }
        }
        for via in &self.map.vias {
            if same_net(&via.net, &new.net)
                || !via.span.has(layer)
                || Self::seen(new.edit, via.edit)
            {
                continue;
            }
            let gap = distance_to_segment(via.at, a, b) - new.half_width - via.radius;
            if self.short(gap) {
                self.clearance(
                    out,
                    edit,
                    &what,
                    gap,
                    closest_on(a, b, via.at),
                    Some(layer),
                    &via.label,
                    &via.net,
                );
            }
        }
        if !self.map.edges.is_empty() {
            let to_edge = self
                .map
                .edges
                .iter()
                .map(|&(c, d)| segment_to_segment(a, b, c, d))
                .fold(f64::INFINITY, f64::min);
            let outside = !inside(a, &self.map.edges) || !inside(b, &self.map.edges);
            if outside || to_edge - new.half_width < self.settings.edge_clearance_mm - TOLERANCE_MM
            {
                out.push(Finding {
                    severity: Severity::Problem,
                    edit,
                    kind: "board_edge",
                    message: if outside {
                        format!("{what} leaves the board outline")
                    } else {
                        format!(
                            "{what} is {:.3} mm from the board edge; needs {} mm",
                            (to_edge - new.half_width).max(0.0),
                            self.settings.edge_clearance_mm
                        )
                    },
                    at: if inside(a, &self.map.edges) { b } else { a },
                    layer: Some(layer.to_string()),
                    other: None,
                });
            }
        }
        for area in self
            .map
            .rule_areas
            .iter()
            .filter(|area| area.tracks && names_layer(&area.layers, layer))
        {
            // Any of the copper inside: an end inside, or the edge within reach.
            let touches = inside(a, &area.edges)
                || inside(b, &area.edges)
                || area
                    .edges
                    .iter()
                    .any(|&(c, d)| segment_to_segment(a, b, c, d) < new.half_width);
            if touches {
                out.push(Finding {
                    severity: Severity::Problem,
                    edit,
                    kind: "rule_area",
                    message: format!("{what} enters {}, which keeps tracks out", area.label),
                    at: a,
                    layer: Some(layer.to_string()),
                    other: Some(area.label.clone()),
                });
            }
        }
        for pour in &self.map.pours {
            if same_net(&pour.net, &new.net) || pour.piece.layer != layer {
                continue;
            }
            let reach = new.half_width + self.settings.clearance_mm;
            let (min_x, min_y, max_x, max_y) = pour.piece.bbox;
            if a.0.max(b.0) < min_x - reach
                || a.0.min(b.0) > max_x + reach
                || a.1.max(b.1) < min_y - reach
                || a.1.min(b.1) > max_y + reach
            {
                continue;
            }
            let overlaps = inside(a, &pour.piece.edges)
                || inside(b, &pour.piece.edges)
                || pour
                    .piece
                    .edges
                    .iter()
                    .any(|&(c, d)| segment_to_segment(a, b, c, d) < reach - TOLERANCE_MM);
            if overlaps {
                out.push(self.pour_finding(edit, &what, pour, a, layer));
            }
        }
    }

    /// Record new copper over (or within clearance of) another net's pour.
    fn pour_finding(
        &self,
        edit: usize,
        what: &str,
        pour: &PourPiece,
        at: Point,
        layer: &str,
    ) -> Finding {
        let zone = if pour.piece.zone_name.is_empty() {
            format!("zone {}", pour.piece.zone_uuid)
        } else {
            format!("zone '{}'", pour.piece.zone_name)
        };
        Finding {
            severity: if self.settings.pours_block {
                Severity::Problem
            } else {
                Severity::Note
            },
            edit,
            kind: "pour",
            message: format!(
                "{what} is within clearance of the {} pour of {zone}{}",
                pour.net,
                if self.settings.pours_block {
                    ""
                } else {
                    "; it gives way on the next refill"
                }
            ),
            at,
            layer: Some(layer.to_string()),
            other: Some(pour.piece.zone_uuid.clone()),
        }
    }

    /// Check a new (or moved) via.
    fn via(&self, new: &ViaCopper, out: &mut Vec<Finding>) {
        let edit = new.edit.unwrap_or_default();
        let (at, radius) = (new.at, new.radius);
        let what = "New via";
        for pad in &self.map.pads {
            if same_net(&pad.net, &new.net) || !pad.on_span(&new.span) {
                continue;
            }
            if apart(pad.centre, at) - pad.reach() - radius > self.settings.clearance_mm {
                continue;
            }
            let gap = pad.distance(at) - radius;
            if self.short(gap) {
                self.clearance(
                    out,
                    edit,
                    what,
                    gap,
                    at,
                    None,
                    &format!("pad {}", pad.label),
                    &pad.net,
                );
            }
        }
        for other in &self.map.segments {
            if same_net(&other.net, &new.net)
                || !new.span.has(&other.layer)
                || Self::seen(new.edit, other.edit)
            {
                continue;
            }
            let gap = distance_to_segment(at, other.start, other.end) - radius - other.half_width;
            if self.short(gap) {
                self.clearance(
                    out,
                    edit,
                    what,
                    gap,
                    at,
                    Some(&other.layer),
                    &other.label,
                    &other.net,
                );
            }
        }
        for other in &self.map.vias {
            if same_net(&other.net, &new.net)
                || !new.span.meets(&other.span)
                || Self::seen(new.edit, other.edit)
            {
                continue;
            }
            let gap = apart(at, other.at) - radius - other.radius;
            if self.short(gap) {
                self.clearance(out, edit, what, gap, at, None, &other.label, &other.net);
            }
        }
        if !self.map.edges.is_empty() {
            let to_edge = self
                .map
                .edges
                .iter()
                .map(|&(c, d)| distance_to_segment(at, c, d))
                .fold(f64::INFINITY, f64::min);
            let outside = !inside(at, &self.map.edges);
            if outside || to_edge - radius < self.settings.edge_clearance_mm - TOLERANCE_MM {
                out.push(Finding {
                    severity: Severity::Problem,
                    edit,
                    kind: "board_edge",
                    message: if outside {
                        format!("{what} is outside the board outline")
                    } else {
                        format!(
                            "{what} is {:.3} mm from the board edge; needs {} mm",
                            (to_edge - radius).max(0.0),
                            self.settings.edge_clearance_mm
                        )
                    },
                    at,
                    layer: None,
                    other: None,
                });
            }
        }
        for area in self.map.rule_areas.iter().filter(|area| {
            area.vias && (area.layers.is_empty() || area.layers.iter().any(|on| new.span.has(on)))
        }) {
            let touches = inside(at, &area.edges)
                || area
                    .edges
                    .iter()
                    .any(|&(c, d)| distance_to_segment(at, c, d) < radius);
            if touches {
                out.push(Finding {
                    severity: Severity::Problem,
                    edit,
                    kind: "rule_area",
                    message: format!("{what} is in {}, which keeps vias out", area.label),
                    at,
                    layer: None,
                    other: Some(area.label.clone()),
                });
            }
        }
        let mut pour_layers = BTreeSet::new();
        for pour in &self.map.pours {
            if same_net(&pour.net, &new.net)
                || !new.span.has(&pour.piece.layer)
                || pour_layers.contains(&pour.piece.layer)
            {
                continue;
            }
            let reach = radius + self.settings.clearance_mm;
            let (min_x, min_y, max_x, max_y) = pour.piece.bbox;
            if at.0 < min_x - reach
                || at.0 > max_x + reach
                || at.1 < min_y - reach
                || at.1 > max_y + reach
            {
                continue;
            }
            if inside(at, &pour.piece.edges) || pour.piece.edge_distance(at) < reach - TOLERANCE_MM
            {
                pour_layers.insert(pour.piece.layer.clone());
                out.push(self.pour_finding(edit, what, pour, at, &pour.piece.layer));
            }
        }
    }

    /// Whether a point on `layer` sits on copper of `net`, leaving out the
    /// segments of edit `own` (a track's own polyline).
    fn touches_net(&self, net: &str, layer: &str, p: Point, own: Option<usize>) -> bool {
        self.map
            .pads
            .iter()
            .any(|pad| pad.net == net && pad.on_layer(layer) && pad.distance(p) <= TOUCH_MM)
            || self.map.segments.iter().any(|segment| {
                segment.net == net
                    && segment.layer == layer
                    && (own.is_none() || segment.edit != own)
                    && distance_to_segment(p, segment.start, segment.end)
                        <= segment.half_width + TOUCH_MM
            })
            || self.map.vias.iter().any(|via| {
                via.net == net && via.span.has(layer) && apart(via.at, p) <= via.radius + TOUCH_MM
            })
            || self.map.pours.iter().any(|pour| {
                pour.net == net && pour.piece.layer == layer && inside(p, &pour.piece.edges)
            })
    }

    /// Whether a via touches any other copper of its net on a layer it spans.
    fn via_joined(&self, via: &ViaCopper) -> bool {
        self.map.pads.iter().any(|pad| {
            pad.net == via.net && pad.on_span(&via.span) && pad.distance(via.at) <= via.radius
        }) || self.map.segments.iter().any(|segment| {
            segment.net == via.net
                && via.span.has(&segment.layer)
                && distance_to_segment(via.at, segment.start, segment.end)
                    <= via.radius + segment.half_width
        }) || self.map.vias.iter().any(|other| {
            other.net == via.net
                && (other.edit.is_none() || other.edit != via.edit)
                && via.span.meets(&other.span)
                && apart(via.at, other.at) <= via.radius + other.radius
        }) || self.map.pours.iter().any(|pour| {
            pour.net == via.net
                && via.span.has(&pour.piece.layer)
                && inside(via.at, &pour.piece.edges)
        })
    }
}

// ─── Edits (pure) ───────────────────────────────────────────────────────────

/// One routing edit.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Edit {
    /// Remove tracks, arcs and vias by UUID.
    Delete { uuids: Vec<String> },
    /// Remove every unlocked track, arc and via of `nets` lying wholly inside
    /// the rectangle, on `layers` (every layer when empty; a via goes when it
    /// reaches one of them).
    DeleteArea {
        nets: Vec<String>,
        min: Point,
        max: Point,
        layers: Vec<String>,
    },
    /// A track through `points`, one segment per pair.
    Track {
        net: String,
        layer: String,
        width_mm: f64,
        points: Vec<Point>,
    },
    /// A via; through unless the layers say otherwise.
    Via {
        net: String,
        at: Point,
        size_mm: f64,
        drill_mm: f64,
        start_layer: String,
        end_layer: String,
    },
    /// Move a via, keeping its size, span and net.
    MoveVia { uuid: String, to: Point },
}

/// Sizes an edit takes when it names none.
#[derive(Debug, Clone, Copy)]
pub(crate) struct EditDefaults {
    pub track_width_mm: f64,
    pub via_size_mm: f64,
    pub via_drill_mm: f64,
}

/// A number field of an edit; `None` when absent.
fn edit_number(edit: &Value, field: &str, index: usize) -> Result<Option<f64>, String> {
    match edit.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_f64()
            .filter(|number| number.is_finite())
            .map(Some)
            .ok_or_else(|| format!("edits[{index}].{field} must be a number")),
    }
}

/// A required coordinate of an edit.
fn edit_coordinate(edit: &Value, field: &str, index: usize) -> Result<f64, String> {
    edit_number(edit, field, index)?.ok_or_else(|| format!("edits[{index}] needs {field}"))
}

/// A positive size of an edit, or the default.
fn edit_size(edit: &Value, field: &str, index: usize, default: f64) -> Result<f64, String> {
    match edit_number(edit, field, index)? {
        None => Ok(default),
        Some(size) if size > 0.0 => Ok(size),
        Some(_) => Err(format!("edits[{index}].{field} must be positive")),
    }
}

/// A required non-empty text field of an edit.
fn edit_text(edit: &Value, field: &str, index: usize) -> Result<String, String> {
    edit[field]
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("edits[{index}] needs {field}"))
}

/// A list of names in an edit; empty when absent.
fn edit_names(edit: &Value, field: &str, index: usize) -> Result<Vec<String>, String> {
    match edit.get(field) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(values)) => values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .filter(|text| !text.is_empty())
                    .map(str::to_string)
                    .ok_or_else(|| format!("edits[{index}].{field} must be a list of names"))
            })
            .collect(),
        Some(_) => Err(format!("edits[{index}].{field} must be a list of names")),
    }
}

/// Read the `edits` argument.
pub(crate) fn parse_edits(value: &Value, defaults: EditDefaults) -> Result<Vec<Edit>, String> {
    let Some(list) = value.as_array().filter(|list| !list.is_empty()) else {
        return Err("give at least one edit".into());
    };
    if list.len() > MAX_EDITS {
        return Err(format!("at most {MAX_EDITS} edits per call"));
    }
    let mut edits = Vec::with_capacity(list.len());
    for (index, edit) in list.iter().enumerate() {
        let op = edit["op"].as_str().unwrap_or_default();
        edits.push(match op {
            "delete" => {
                let mut uuids = edit_names(edit, "uuids", index)?;
                if let Some(uuid) = edit["uuid"].as_str().filter(|uuid| !uuid.is_empty()) {
                    uuids.push(uuid.to_string());
                }
                if uuids.is_empty() {
                    return Err(format!("edits[{index}] needs uuid or uuids"));
                }
                Edit::Delete { uuids }
            }
            "delete_area" => {
                let nets = edit_names(edit, "nets", index)?;
                if nets.is_empty() {
                    return Err(format!("edits[{index}] needs nets"));
                }
                let (x0, y0, x1, y1) = (
                    edit_coordinate(edit, "x_min", index)?,
                    edit_coordinate(edit, "y_min", index)?,
                    edit_coordinate(edit, "x_max", index)?,
                    edit_coordinate(edit, "y_max", index)?,
                );
                if x0 >= x1 || y0 >= y1 {
                    return Err(format!(
                        "edits[{index}]: x_min/y_min must be below x_max/y_max"
                    ));
                }
                Edit::DeleteArea {
                    nets,
                    min: (x0, y0),
                    max: (x1, y1),
                    layers: edit_names(edit, "layers", index)?,
                }
            }
            "track" => {
                let points = edit["points"]
                    .as_array()
                    .map(|points| {
                        points
                            .iter()
                            .map(|point| match point.as_array().map(Vec::as_slice) {
                                Some([x, y]) => match (x.as_f64(), y.as_f64()) {
                                    (Some(x), Some(y)) if x.is_finite() && y.is_finite() => {
                                        Some((x, y))
                                    }
                                    _ => None,
                                },
                                _ => None,
                            })
                            .collect::<Option<Vec<_>>>()
                    })
                    .unwrap_or_default()
                    .ok_or_else(|| format!("edits[{index}].points must be [x, y] pairs"))?;
                // Repeated points make zero-length segments; drop them.
                let mut path: Vec<Point> = Vec::with_capacity(points.len());
                for point in points {
                    if path
                        .last()
                        .is_none_or(|last| apart(*last, point) > TOUCH_MM)
                    {
                        path.push(point);
                    }
                }
                if path.len() < 2 {
                    return Err(format!(
                        "edits[{index}].points needs at least two distinct points"
                    ));
                }
                Edit::Track {
                    net: edit_text(edit, "net", index)?,
                    layer: edit_text(edit, "layer", index)?,
                    width_mm: edit_size(edit, "width_mm", index, defaults.track_width_mm)?,
                    points: path,
                }
            }
            "via" => {
                let size_mm = edit_size(edit, "size_mm", index, defaults.via_size_mm)?;
                let drill_mm = edit_size(edit, "drill_mm", index, defaults.via_drill_mm)?;
                if drill_mm >= size_mm {
                    return Err(format!(
                        "edits[{index}]: drill_mm must be smaller than size_mm"
                    ));
                }
                Edit::Via {
                    net: edit_text(edit, "net", index)?,
                    at: (
                        edit_coordinate(edit, "x", index)?,
                        edit_coordinate(edit, "y", index)?,
                    ),
                    size_mm,
                    drill_mm,
                    start_layer: edit["start_layer"].as_str().unwrap_or("F.Cu").to_string(),
                    end_layer: edit["end_layer"].as_str().unwrap_or("B.Cu").to_string(),
                }
            }
            "move_via" => Edit::MoveVia {
                uuid: edit_text(edit, "uuid", index)?,
                to: (
                    edit_coordinate(edit, "x", index)?,
                    edit_coordinate(edit, "y", index)?,
                ),
            },
            other => {
                return Err(format!(
                    "edits[{index}].op '{other}' is not one of delete, delete_area, track, via, \
                     move_via"
                ))
            }
        });
    }
    Ok(edits)
}

/// A track, arc or via the batch removes.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Removal {
    pub uuid: String,
    /// `track`, `arc` or `via`.
    pub kind: &'static str,
    pub net: String,
    pub edit: usize,
}

/// A track segment the batch adds.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NewTrack {
    pub edit: usize,
    pub net: String,
    pub layer: String,
    pub width_mm: f64,
    pub start: Point,
    pub end: Point,
}

/// A via the batch adds, or moves.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NewVia {
    pub edit: usize,
    pub net: String,
    pub at: Point,
    pub size_mm: f64,
    pub drill_mm: f64,
    /// Ends of its span; `F.Cu` and `B.Cu` for a through via.
    pub start_layer: String,
    pub end_layer: String,
    /// For a moved via: its UUID and where it was.
    pub moved_from: Option<(String, Point)>,
}

impl NewVia {
    /// `through`, `blind` (one end on an outer layer) or `buried`.
    pub(crate) fn kind(&self) -> &'static str {
        let outer = |layer: &str| layer == "F.Cu" || layer == "B.Cu";
        match (outer(&self.start_layer), outer(&self.end_layer)) {
            (true, true) => "through",
            (false, false) => "buried",
            _ => "blind",
        }
    }
}

/// What a batch of edits does, and what the checks found.
#[derive(Debug, Default)]
pub(crate) struct EditPlan {
    pub removals: Vec<Removal>,
    pub tracks: Vec<NewTrack>,
    /// New vias and moved ones (`moved_from` set).
    pub vias: Vec<NewVia>,
    /// Edits that cannot be applied at all (unknown UUID, net or layer).
    pub errors: Vec<String>,
    pub findings: Vec<Finding>,
    /// Locked items a `delete_area` left in place.
    pub kept_locked: Vec<String>,
    /// Items of the named nets a `delete_area` left because they cross its
    /// edge.
    pub crossing_kept: Vec<String>,
}

impl EditPlan {
    /// Findings of one severity.
    pub(crate) fn of(&self, severity: Severity) -> impl Iterator<Item = &Finding> {
        self.findings
            .iter()
            .filter(move |finding| finding.severity == severity)
    }

    /// Whether any check failed.
    pub(crate) fn has_problems(&self) -> bool {
        self.of(Severity::Problem).next().is_some()
    }
}

/// What the board offers an edit plan beyond its copper.
#[derive(Debug, Clone, Default)]
pub(crate) struct BoardFacts {
    /// Copper layers in stack order.
    pub layers: Vec<String>,
    /// Every net name the board has.
    pub nets: BTreeSet<String>,
}

/// Resolve a batch of edits against the board and check every new piece of
/// copper. Pure: nothing here talks to KiCad.
pub(crate) fn plan_edits(
    board: &PourBoard,
    facts: &BoardFacts,
    edits: &[Edit],
    settings: CheckSettings,
) -> EditPlan {
    let mut plan = EditPlan::default();
    let mut removed = BTreeSet::new();
    let mut remove = |plan: &mut EditPlan, uuid: &str, kind, net: &str, edit| {
        if removed.insert(uuid.to_string()) {
            plan.removals.push(Removal {
                uuid: uuid.to_string(),
                kind,
                net: net.to_string(),
                edit,
            });
        }
    };
    let layer_known = |layer: &str| facts.layers.iter().any(|known| known == layer);
    let in_box = |p: Point, min: Point, max: Point| {
        p.0 >= min.0 && p.0 <= max.0 && p.1 >= min.1 && p.1 <= max.1
    };
    let moved_ids = edits
        .iter()
        .filter_map(|edit| match edit {
            Edit::MoveVia { uuid, .. } => Some(uuid.as_str()),
            _ => None,
        })
        .collect::<BTreeSet<_>>();

    for (index, edit) in edits.iter().enumerate() {
        match edit {
            Edit::Delete { uuids } => {
                for uuid in uuids {
                    let (kind, net, locked) = if let Some(track) =
                        board.tracks.iter().find(|track| &track.uuid == uuid)
                    {
                        ("track", &track.net_name, track.locked)
                    } else if let Some(arc) = board.arcs.iter().find(|arc| &arc.uuid == uuid) {
                        ("arc", &arc.net_name, arc.locked)
                    } else if let Some(via) = board.vias.iter().find(|via| &via.uuid == uuid) {
                        ("via", &via.net_name, via.locked)
                    } else {
                        plan.errors.push(format!(
                            "edits[{index}]: no track, arc or via has UUID {uuid}"
                        ));
                        continue;
                    };
                    if moved_ids.contains(uuid.as_str()) {
                        plan.errors.push(format!(
                            "edits[{index}]: via {uuid} is both deleted and moved"
                        ));
                        continue;
                    }
                    if locked {
                        plan.findings.push(Finding {
                            severity: Severity::Warning,
                            edit: index,
                            kind: "locked",
                            message: format!("{kind} {uuid} is locked; it is deleted anyway"),
                            at: (0.0, 0.0),
                            layer: None,
                            other: Some(uuid.clone()),
                        });
                    }
                    remove(&mut plan, uuid, kind, net, index);
                }
            }
            Edit::DeleteArea {
                nets,
                min,
                max,
                layers,
            } => {
                for net in nets.iter().filter(|net| !facts.nets.contains(*net)) {
                    plan.errors
                        .push(format!("edits[{index}]: the board has no net named {net}"));
                }
                for layer in layers.iter().filter(|layer| !layer_known(layer)) {
                    plan.errors.push(format!(
                        "edits[{index}]: {layer} is not a copper layer of this board"
                    ));
                }
                let on_layer = |layer: &str| layers.is_empty() || layers.iter().any(|l| l == layer);
                let named = |net: &String| nets.contains(net);
                // (uuid, kind, net, locked, all points inside, any point inside)
                let mut candidates = Vec::new();
                for track in &board.tracks {
                    if named(&track.net_name) && on_layer(&track.layer) {
                        let ends = [(track.start.x, track.start.y), (track.end.x, track.end.y)];
                        candidates.push((
                            &track.uuid,
                            "track",
                            &track.net_name,
                            track.locked,
                            ends.iter().all(|p| in_box(*p, *min, *max)),
                            ends.iter().any(|p| in_box(*p, *min, *max)),
                        ));
                    }
                }
                for arc in &board.arcs {
                    if named(&arc.net_name) && on_layer(&arc.layer) {
                        let points = super::autoroute::flatten_arc(
                            (arc.start.x, arc.start.y),
                            (arc.mid.x, arc.mid.y),
                            (arc.end.x, arc.end.y),
                        );
                        candidates.push((
                            &arc.uuid,
                            "arc",
                            &arc.net_name,
                            arc.locked,
                            points.iter().all(|p| in_box(*p, *min, *max)),
                            points.iter().any(|p| in_box(*p, *min, *max)),
                        ));
                    }
                }
                for via in &board.vias {
                    let span = if via.via_type == "through" {
                        Span::ALL
                    } else {
                        Span::between(&via.start_layer, &via.end_layer)
                    };
                    let reaches = layers.is_empty() || layers.iter().any(|l| span.has(l));
                    if named(&via.net_name) && reaches && !moved_ids.contains(via.uuid.as_str()) {
                        let at = in_box((via.position.x, via.position.y), *min, *max);
                        candidates.push((&via.uuid, "via", &via.net_name, via.locked, at, at));
                    }
                }
                for (uuid, kind, net, locked, all_in, any_in) in candidates {
                    if all_in && locked {
                        plan.kept_locked.push(uuid.clone());
                    } else if all_in {
                        remove(&mut plan, uuid, kind, net, index);
                    } else if any_in {
                        plan.crossing_kept.push(uuid.clone());
                    }
                }
            }
            Edit::Track {
                net,
                layer,
                width_mm,
                points,
            } => {
                if !facts.nets.contains(net) {
                    plan.errors
                        .push(format!("edits[{index}]: the board has no net named {net}"));
                }
                if !layer_known(layer) {
                    plan.errors.push(format!(
                        "edits[{index}]: {layer} is not a copper layer of this board"
                    ));
                }
                plan.tracks.extend(points.windows(2).map(|pair| NewTrack {
                    edit: index,
                    net: net.clone(),
                    layer: layer.clone(),
                    width_mm: *width_mm,
                    start: pair[0],
                    end: pair[1],
                }));
            }
            Edit::Via {
                net,
                at,
                size_mm,
                drill_mm,
                start_layer,
                end_layer,
            } => {
                if !facts.nets.contains(net) {
                    plan.errors
                        .push(format!("edits[{index}]: the board has no net named {net}"));
                }
                for layer in [start_layer, end_layer] {
                    if !layer_known(layer) {
                        plan.errors.push(format!(
                            "edits[{index}]: {layer} is not a copper layer of this board"
                        ));
                    }
                }
                if start_layer == end_layer {
                    plan.errors
                        .push(format!("edits[{index}]: a via needs two different layers"));
                }
                // Keep the span's ends in stack order.
                let (start, end) = if copper_rank(start_layer) <= copper_rank(end_layer) {
                    (start_layer, end_layer)
                } else {
                    (end_layer, start_layer)
                };
                plan.vias.push(NewVia {
                    edit: index,
                    net: net.clone(),
                    at: *at,
                    size_mm: *size_mm,
                    drill_mm: *drill_mm,
                    start_layer: start.clone(),
                    end_layer: end.clone(),
                    moved_from: None,
                });
            }
            Edit::MoveVia { uuid, to } => {
                let Some(via) = board.vias.iter().find(|via| &via.uuid == uuid) else {
                    plan.errors
                        .push(format!("edits[{index}]: no via has UUID {uuid}"));
                    continue;
                };
                if plan
                    .vias
                    .iter()
                    .any(|other| other.moved_from.as_ref().is_some_and(|(id, _)| id == uuid))
                {
                    plan.errors
                        .push(format!("edits[{index}]: via {uuid} is moved twice"));
                    continue;
                }
                if via.locked {
                    plan.findings.push(Finding {
                        severity: Severity::Warning,
                        edit: index,
                        kind: "locked",
                        message: format!("via {uuid} is locked; it is moved anyway"),
                        at: *to,
                        layer: None,
                        other: Some(uuid.clone()),
                    });
                }
                let through = via.via_type == "through";
                plan.vias.push(NewVia {
                    edit: index,
                    net: via.net_name.clone(),
                    at: *to,
                    size_mm: via.diameter.unwrap_or(0.6),
                    drill_mm: via.drill.unwrap_or(0.3),
                    start_layer: if through {
                        "F.Cu".into()
                    } else {
                        via.start_layer.clone()
                    },
                    end_layer: if through {
                        "B.Cu".into()
                    } else {
                        via.end_layer.clone()
                    },
                    moved_from: Some((uuid.clone(), (via.position.x, via.position.y))),
                });
            }
        }
    }
    if !plan.errors.is_empty() {
        return plan;
    }

    // The board as it will be: removed and moved items out, new copper in.
    let mut skip = removed.clone();
    skip.extend(moved_ids.iter().map(|id| id.to_string()));
    let mut map = CopperMap::new(board, &skip);
    let new_segments = plan
        .tracks
        .iter()
        .map(|track| SegmentCopper {
            label: format!("new track (edit {})", track.edit),
            net: track.net.clone(),
            layer: track.layer.clone(),
            start: track.start,
            end: track.end,
            half_width: track.width_mm / 2.0,
            edit: Some(track.edit),
        })
        .collect::<Vec<_>>();
    let new_vias = plan
        .vias
        .iter()
        .map(|via| ViaCopper {
            label: match &via.moved_from {
                Some((uuid, _)) => format!("moved via {uuid} (edit {})", via.edit),
                None => format!("new via (edit {})", via.edit),
            },
            net: via.net.clone(),
            at: via.at,
            radius: via.size_mm / 2.0,
            span: Span::between(&via.start_layer, &via.end_layer),
            edit: Some(via.edit),
        })
        .collect::<Vec<_>>();
    map.segments.extend(new_segments.iter().cloned());
    map.vias.extend(new_vias.iter().cloned());

    let checker = Checker {
        map: &map,
        settings,
    };
    let mut findings = Vec::new();
    for segment in &new_segments {
        checker.segment(segment, &mut findings);
    }
    for via in &new_vias {
        checker.via(via, &mut findings);
    }

    // Each track's two ends should land on copper of its net.
    for (index, edit) in edits.iter().enumerate() {
        if let Edit::Track {
            net, layer, points, ..
        } = edit
        {
            let ends = [points[0], points[points.len() - 1]];
            for (which, end) in ["start", "end"].into_iter().zip(ends) {
                if !checker.touches_net(net, layer, end, Some(index)) {
                    findings.push(Finding {
                        severity: Severity::Warning,
                        edit: index,
                        kind: "dangling_end",
                        message: format!(
                            "The track's {which} on {layer} touches no {net} pad, track, via or pour"
                        ),
                        at: end,
                        layer: Some(layer.clone()),
                        other: None,
                    });
                }
            }
        }
    }
    for via in &new_vias {
        if !checker.via_joined(via) {
            findings.push(Finding {
                severity: Severity::Warning,
                edit: via.edit.unwrap_or_default(),
                kind: "via_unconnected",
                message: format!("{} touches no other {} copper", via.label, via.net),
                at: via.at,
                layer: None,
                other: None,
            });
        }
    }

    // Tracks that ended on a moved via and no longer reach it.
    for via in plan.vias.iter().filter(|via| via.moved_from.is_some()) {
        let Some((uuid, from)) = &via.moved_from else {
            continue;
        };
        let radius = via.size_mm / 2.0;
        let span = Span::between(&via.start_layer, &via.end_layer);
        let ends = board
            .tracks
            .iter()
            .map(|track| {
                (
                    &track.uuid,
                    &track.net_name,
                    &track.layer,
                    [(track.start.x, track.start.y), (track.end.x, track.end.y)],
                )
            })
            .chain(board.arcs.iter().map(|arc| {
                (
                    &arc.uuid,
                    &arc.net_name,
                    &arc.layer,
                    [(arc.start.x, arc.start.y), (arc.end.x, arc.end.y)],
                )
            }));
        for (track_uuid, net, layer, points) in ends {
            if net != &via.net || removed.contains(track_uuid) || !span.has(layer) {
                continue;
            }
            for point in points {
                if apart(point, *from) <= radius + TOUCH_MM
                    && apart(point, via.at) > radius + TOUCH_MM
                {
                    findings.push(Finding {
                        severity: Severity::Warning,
                        edit: via.edit,
                        kind: "detached_track_end",
                        message: format!(
                            "Track {track_uuid} on {layer} ended on via {uuid}, which moves away \
                             from it"
                        ),
                        at: point,
                        layer: Some(layer.clone()),
                        other: Some(track_uuid.clone()),
                    });
                }
            }
        }
    }
    plan.findings.extend(findings);
    plan
}

/// The plan and checks as reported.
pub(crate) fn plan_json(plan: &EditPlan) -> Value {
    let list = |severity| plan.of(severity).map(Finding::json).collect::<Vec<_>>();
    json!({
        "problems": list(Severity::Problem),
        "warnings": list(Severity::Warning),
        "pour_overlaps": list(Severity::Note),
        "to_delete": plan.removals.iter().map(|removal| json!({
            "uuid": removal.uuid,
            "kind": removal.kind,
            "net": removal.net,
            "edit": removal.edit,
        })).collect::<Vec<_>>(),
        "to_add": {
            "track_segments": plan.tracks.len(),
            "vias": plan.vias.iter().filter(|via| via.moved_from.is_none()).count(),
        },
        "to_move": plan.vias.iter().filter_map(|via| {
            let (uuid, from) = via.moved_from.as_ref()?;
            Some(json!({ "uuid": uuid, "from": point_json(*from), "to": point_json(via.at) }))
        }).collect::<Vec<_>>(),
        "locked_kept": plan.kept_locked,
        "crossing_area_kept": plan.crossing_kept,
    })
}

// ─── Via sites (pure) ───────────────────────────────────────────────────────

/// What `find_via_sites` looks for.
#[derive(Debug, Clone)]
pub(crate) struct SiteQuery {
    pub centre: Point,
    /// The via's net; empty for none, when every net's copper is in the way.
    pub net: String,
    pub radius_mm: f64,
    pub via_size_mm: f64,
    pub grid_mm: f64,
    /// Least distance between two sites listed.
    pub spacing_mm: f64,
    pub max_results: usize,
    /// Layers on which the via must land on the net's main pour.
    pub on_pour_layers: Vec<String>,
    pub checks: CheckSettings,
}

/// One legal via position.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Site {
    pub at: Point,
    pub distance_mm: f64,
    /// The same-net pad it sits in, if any (a via in a pad).
    pub in_pad: Option<String>,
    /// Whether it touches copper of its net (pad, track, via or pour).
    pub joined: bool,
}

/// The sites found, and why the others were turned down.
#[derive(Debug, Default)]
pub(crate) struct SiteSearch {
    pub sites: Vec<Site>,
    pub candidates: usize,
    /// Candidates turned down, by first reason.
    pub rejected: BTreeMap<&'static str, usize>,
}

/// Through-via positions near a point, nearest first.
pub(crate) fn find_via_sites(board: &PourBoard, query: &SiteQuery) -> SiteSearch {
    let radius = query.via_size_mm / 2.0;
    let mut map = CopperMap::new(board, &BTreeSet::new());
    map.window(
        query.centre,
        query.radius_mm + radius + query.checks.clearance_mm,
    );
    let checker = Checker {
        map: &map,
        settings: query.checks,
    };
    // The net's main pour pieces on each layer the via must land on.
    let landing = if query.on_pour_layers.is_empty() {
        Vec::new()
    } else {
        let only = BTreeSet::from([query.net.clone()]);
        let analysis = analyse(board, Some(&only));
        let main = analysis.main.get(&query.net).cloned().unwrap_or_default();
        query
            .on_pour_layers
            .iter()
            .map(|layer| {
                main.iter()
                    .map(|&id| analysis.pieces[id].clone())
                    .filter(|piece| &piece.layer == layer)
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    };

    // Grid points in the circle, nearest the centre first.
    let steps = (query.radius_mm / query.grid_mm).floor() as i64;
    let mut points = Vec::new();
    for row in -steps..=steps {
        for column in -steps..=steps {
            let offset = (column as f64 * query.grid_mm, row as f64 * query.grid_mm);
            let distance = offset.0.hypot(offset.1);
            if distance <= query.radius_mm + 1e-9 {
                points.push((
                    distance,
                    (query.centre.0 + offset.0, query.centre.1 + offset.1),
                ));
            }
        }
    }
    points.sort_by(|a, b| a.0.total_cmp(&b.0));

    let mut search = SiteSearch::default();
    let mut found = Vec::new();
    for (distance, at) in points {
        if search.sites.len() >= query.max_results {
            break;
        }
        if search
            .sites
            .iter()
            .any(|site: &Site| apart(site.at, at) < query.spacing_mm)
        {
            continue;
        }
        search.candidates += 1;
        let via = ViaCopper {
            label: "via".into(),
            net: query.net.clone(),
            at,
            radius,
            span: Span::ALL,
            edit: None,
        };
        found.clear();
        checker.via(&via, &mut found);
        if let Some(blocker) = found
            .iter()
            .find(|finding| finding.severity == Severity::Problem)
        {
            *search.rejected.entry(blocker.kind).or_default() += 1;
            continue;
        }
        if !landing
            .iter()
            .all(|pieces| pieces.iter().any(|piece| piece.holds(at, radius)))
        {
            *search.rejected.entry("not_on_pour").or_default() += 1;
            continue;
        }
        let in_pad = map
            .pads
            .iter()
            .find(|pad| !query.net.is_empty() && pad.net == query.net && pad.distance(at) <= 0.0)
            .map(|pad| pad.label.clone());
        search.sites.push(Site {
            at,
            distance_mm: distance,
            in_pad,
            joined: !query.net.is_empty() && checker.via_joined(&via),
        });
    }
    search
}

// ─── Handlers ───────────────────────────────────────────────────────────────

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

/// The failure reply for a live-board error.
fn live_failure(tool: &str, failure: konnect_ipc::IpcFailure) -> CallToolResult {
    let reason = failure.message().to_string();
    let text = if reason.contains("AS_BUSY") || reason.contains("not running") {
        crate::tools::live_board_failure_text(&reason)
    } else {
        format!("{tool} refused: {reason}")
    };
    CallToolResult::error_kind(ToolErrorKind::HandlerError { reason }, text)
}

/// Read what the checks need from the live board.
fn read_board(
    client: &konnect_ipc::client::KiCadIpcClient,
    document: &konnect_ipc::gen::kiapi::common::types::DocumentSpecifier,
) -> Result<(PourBoard, BoardFacts, BTreeMap<String, i32>)> {
    let snapshot = PourBoard {
        pads: client.get_all_footprint_pads_in(document.clone())?,
        tracks: client.get_tracks_in(document.clone(), None, None)?,
        arcs: client.get_track_arcs_in(document.clone(), None, None)?,
        vias: client.get_vias_in(document.clone(), None)?,
        zones: client.get_zones_in(document.clone())?,
        edges: board_edges(&client.save_document_to_string_in(document.clone())?),
    };
    let net_codes = client
        .get_nets_in(document.clone())?
        .into_iter()
        .map(|net| (net.name, net.netcode))
        .collect::<BTreeMap<_, _>>();
    let layer_count = client
        .get_enabled_layers_in(document.clone())?
        .copper_layer_count;
    let facts = BoardFacts {
        layers: copper_layers(layer_count),
        nets: net_codes.keys().cloned().collect(),
    };
    Ok((snapshot, facts, net_codes))
}

/// UUIDs the commit created, removed and moved.
#[derive(Debug, Default)]
struct Applied {
    created: Vec<String>,
    deleted: Vec<String>,
    moved: Vec<String>,
}

/// Apply a checked plan as one commit and read the result back.
fn apply_edits(
    client: &konnect_ipc::client::KiCadIpcClient,
    document: konnect_ipc::gen::kiapi::common::types::DocumentSpecifier,
    plan: &EditPlan,
    net_codes: &BTreeMap<String, i32>,
) -> Result<Applied> {
    use konnect_ipc::builders::{
        build_track, build_via_spanning, pack_any, try_layer_from_name, vec2, ViaKind,
    };
    use konnect_ipc::gen::kiapi::board::types::Via;
    use konnect_ipc::gen::kiapi::common::types::KiCadObjectType;
    use prost::Message;

    let code = |net: &str| {
        net_codes
            .get(net)
            .copied()
            .with_context(|| format!("KiCad no longer lists the net {net}"))
    };
    let mut items = Vec::new();
    for track in &plan.tracks {
        try_layer_from_name(&track.layer)?;
        items.push(pack_any(
            &build_track(
                &track.net,
                code(&track.net)?,
                &track.layer,
                track.width_mm,
                track.start.0,
                track.start.1,
                track.end.0,
                track.end.1,
            ),
            "kiapi.board.types.Track",
        ));
    }
    let copper = client
        .get_enabled_layers_in(document.clone())?
        .copper_layer_count;
    let layers = copper_layers(copper);
    for via in plan.vias.iter().filter(|via| via.moved_from.is_none()) {
        let first = layers.iter().position(|layer| *layer == via.start_layer);
        let last = layers.iter().position(|layer| *layer == via.end_layer);
        let (Some(first), Some(last)) = (first, last) else {
            bail!(
                "via layers {} to {} are not on this board",
                via.start_layer,
                via.end_layer
            );
        };
        let span = layers[first.min(last)..=first.max(last)]
            .iter()
            .map(|layer| try_layer_from_name(layer))
            .collect::<Result<Vec<_>>>()?;
        let kind = match via.kind() {
            "through" => ViaKind::Through,
            "buried" => ViaKind::Buried,
            _ => ViaKind::Blind,
        };
        items.push(pack_any(
            &build_via_spanning(
                &via.net,
                code(&via.net)?,
                via.at.0,
                via.at.1,
                via.drill_mm,
                via.size_mm,
                kind,
                &span,
            ),
            "kiapi.board.types.Via",
        ));
    }

    // Moved vias: KiCad's own via message with only the position changed, so
    // its size, span, net and flags stay as they are.
    let moves = plan
        .vias
        .iter()
        .filter_map(|via| {
            via.moved_from
                .as_ref()
                .map(|(uuid, _)| (uuid.clone(), via.at))
        })
        .collect::<BTreeMap<_, _>>();
    let mut updates = Vec::new();
    if !moves.is_empty() {
        for item in client.get_items_in(document.clone(), KiCadObjectType::KotPcbVia)? {
            let mut via = Via::decode(item.value.as_slice())?;
            let Some(to) = via.id.as_ref().and_then(|id| moves.get(&id.value)) else {
                continue;
            };
            via.position = Some(vec2(to.0, to.1));
            updates.push(pack_any(&via, "kiapi.board.types.Via"));
        }
        if updates.len() != moves.len() {
            bail!(
                "found {} of the {} vias to move on the live board",
                updates.len(),
                moves.len()
            );
        }
    }

    let delete_ids = plan
        .removals
        .iter()
        .map(|removal| removal.uuid.clone())
        .collect::<Vec<_>>();
    let expected = items.len();
    let created = client.run_commit("Edit routing", |client| {
        client.delete_items_in(document.clone(), delete_ids.clone())?;
        client.update_items_in(document.clone(), updates)?;
        let mut ids = Vec::with_capacity(expected);
        let mut remaining = items;
        while !remaining.is_empty() {
            let rest = remaining.split_off(remaining.len().min(CREATE_CHUNK));
            let chunk = remaining.len();
            let created = client.create_items_in_returning(document.clone(), remaining)?;
            if created.len() != chunk {
                bail!(
                    "KiCad created {} of {chunk} items in one request",
                    created.len()
                );
            }
            ids.extend(created_ids_of(&created)?);
            remaining = rest;
        }
        Ok(ids)
    })?;

    // Readback, after the commit: KiCad publishes nothing while one is open.
    let vias = client.get_vias_in(document.clone(), None)?;
    let present = client
        .get_tracks_in(document.clone(), None, None)?
        .into_iter()
        .map(|track| track.uuid)
        .chain(
            client
                .get_track_arcs_in(document, None, None)?
                .into_iter()
                .map(|arc| arc.uuid),
        )
        .chain(vias.iter().map(|via| via.uuid.clone()))
        .collect::<BTreeSet<_>>();
    let missing = created.iter().filter(|id| !present.contains(*id)).count();
    let lingering = delete_ids.iter().filter(|id| present.contains(*id)).count();
    let unmoved = moves
        .iter()
        .filter(|(uuid, to)| {
            !vias.iter().any(|via| {
                &via.uuid == *uuid && apart((via.position.x, via.position.y), **to) <= TOUCH_MM
            })
        })
        .count();
    if missing + lingering + unmoved > 0 {
        bail!(
            "KiCad accepted the edits but the readback does not match: {missing} new item(s) \
             missing, {lingering} deleted item(s) still present, {unmoved} via(s) not at their \
             new place. Press Ctrl+Z once in the PCB editor to undo the whole batch, then retry"
        );
    }
    Ok(Applied {
        created,
        deleted: delete_ids,
        moved: moves.into_keys().collect(),
    })
}

/// The `edit_routing` tool.
pub(crate) async fn handle_edit_routing(args: &Value, ctx: &ToolContext) -> Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let numbers = (|| {
        Ok::<_, CallToolResult>((
            EditDefaults {
                track_width_mm: positive(args, "track_width_mm", 0.2)?,
                via_size_mm: positive(args, "via_size_mm", 0.6)?,
                via_drill_mm: positive(args, "via_drill_mm", 0.3)?,
            },
            CheckSettings {
                clearance_mm: positive(args, "clearance_mm", 0.2)?,
                edge_clearance_mm: positive(args, "edge_clearance_mm", 0.5)?,
                pours_block: args["pours_block"].as_bool().unwrap_or(false),
            },
        ))
    })();
    let (defaults, settings) = match numbers {
        Ok(numbers) => numbers,
        Err(refusal) => return Ok(refusal),
    };
    let edits = match parse_edits(&args["edits"], defaults) {
        Ok(edits) => edits,
        Err(reason) => return Ok(invalid_arg("edits", &reason)),
    };
    let dry_run = args["dry_run"].as_bool().unwrap_or(false);
    let force = args["force"].as_bool().unwrap_or(false);

    let result = with_board_ipc_classified(ctx, &board, move |client, document| {
        let (snapshot, facts, net_codes) = read_board(client, &document)?;
        let plan = plan_edits(&snapshot, &facts, &edits, settings);
        let blocked = !plan.errors.is_empty() || (plan.has_problems() && !force);
        if dry_run || blocked {
            return Ok((plan, None));
        }
        let applied = apply_edits(client, document, &plan, &net_codes)?;
        Ok((plan, Some(applied)))
    })
    .await?;
    let (plan, applied) = match result {
        Ok(result) => result,
        Err(failure) => return Ok(live_failure("edit_routing", failure)),
    };

    if !plan.errors.is_empty() {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::InvalidArgument {
                field: "edits".into(),
                reason: plan.errors.join("; "),
            },
            format!("Nothing was changed: {}", plan.errors.join("; ")),
        ));
    }
    let mut reply = plan_json(&plan);
    reply["checks"] = json!({
        "clearance_mm": settings.clearance_mm,
        "edge_clearance_mm": settings.edge_clearance_mm,
        "pours_block": settings.pours_block,
        "note": "Pads are checked as rounded rectangles (custom pads by their anchor); pours are \
                 read as KiCad last filled them.",
    });
    reply["dry_run"] = json!(dry_run);
    reply["forced"] = json!(force && plan.has_problems());
    match applied {
        Some(applied) => {
            reply["applied"] = json!(true);
            reply["created"] = json!(applied.created);
            reply["deleted"] = json!(applied.deleted);
            reply["moved"] = json!(applied.moved);
            reply["undo"] = json!("One step: Ctrl+Z in the PCB editor");
            reply["next"] = json!("Refill zones, then run_drc");
            Ok(CallToolResult::json(&reply))
        }
        None if dry_run => {
            reply["applied"] = json!(false);
            reply["next"] = json!(if plan.has_problems() {
                "Fix the problems listed, or run with force: true to apply anyway"
            } else {
                "Run again without dry_run to apply"
            });
            Ok(CallToolResult::json(&reply))
        }
        None => {
            let reasons = plan
                .of(Severity::Problem)
                .map(|finding| {
                    format!(
                        "edit {}: {} at ({:.3}, {:.3})",
                        finding.edit, finding.message, finding.at.0, finding.at.1
                    )
                })
                .collect::<Vec<_>>();
            Ok(CallToolResult::error_kind(
                ToolErrorKind::PlanBlocked {
                    operation: "edit_routing".into(),
                    reasons,
                },
                format!(
                    "Nothing was changed: the checks failed. Fix the problems, or pass force: \
                     true to apply anyway. {}",
                    reply
                ),
            ))
        }
    }
}

/// The `find_via_sites` tool.
pub(crate) async fn handle_find_via_sites(
    args: &Value,
    ctx: &ToolContext,
) -> Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let (Some(x), Some(y)) = (args["x"].as_f64(), args["y"].as_f64()) else {
        return Ok(invalid_arg("x", "give x and y in millimetres"));
    };
    let net = args["net"].as_str().unwrap_or_default().to_string();
    let on_pour_layers = args["on_pour_layers"]
        .as_array()
        .map(|layers| {
            layers
                .iter()
                .filter_map(|layer| layer.as_str().map(str::to_string))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if !on_pour_layers.is_empty() && net.is_empty() {
        return Ok(invalid_arg("net", "on_pour_layers needs the via's net"));
    }
    let numbers = (|| {
        Ok::<_, CallToolResult>((
            positive(args, "radius_mm", 2.0)?,
            positive(args, "via_size_mm", 0.6)?,
            positive(args, "via_drill_mm", 0.3)?,
            positive(args, "grid_mm", 0.05)?,
            CheckSettings {
                clearance_mm: positive(args, "clearance_mm", 0.2)?,
                edge_clearance_mm: positive(args, "edge_clearance_mm", 0.5)?,
                pours_block: args["pours_block"].as_bool().unwrap_or(false),
            },
        ))
    })();
    let (radius, size, drill, grid, checks) = match numbers {
        Ok(numbers) => numbers,
        Err(refusal) => return Ok(refusal),
    };
    if drill >= size {
        return Ok(invalid_arg(
            "via_drill_mm",
            "must be smaller than via_size_mm",
        ));
    }
    if radius > 20.0 {
        return Ok(invalid_arg("radius_mm", "must be at most 20 mm"));
    }
    if !(0.01..=0.5).contains(&grid) || radius / grid > 400.0 {
        return Ok(invalid_arg(
            "grid_mm",
            "must be 0.01 to 0.5 mm, and radius_mm / grid_mm at most 400",
        ));
    }
    let max_results = args["max_results"].as_u64().unwrap_or(10).clamp(1, 100) as usize;
    let spacing = match positive(args, "spacing_mm", size) {
        Ok(spacing) => spacing,
        Err(refusal) => return Ok(refusal),
    };
    let query = SiteQuery {
        centre: (x, y),
        net,
        radius_mm: radius,
        via_size_mm: size,
        grid_mm: grid,
        spacing_mm: spacing,
        max_results,
        on_pour_layers,
        checks,
    };

    let result = with_board_ipc_classified(ctx, &board, move |client, document| {
        read_board(client, &document)
    })
    .await?;
    let (snapshot, facts, _) = match result {
        Ok(result) => result,
        Err(failure) => return Ok(live_failure("find_via_sites", failure)),
    };
    if !query.net.is_empty() && !facts.nets.contains(&query.net) {
        return Ok(invalid_arg("net", "the board has no net of that name"));
    }
    if let Some(layer) = query
        .on_pour_layers
        .iter()
        .find(|layer| !facts.layers.contains(layer))
    {
        return Ok(invalid_arg(
            "on_pour_layers",
            &format!("{layer} is not a copper layer of this board"),
        ));
    }
    let search_query = query.clone();
    let search =
        tokio::task::spawn_blocking(move || find_via_sites(&snapshot, &search_query)).await?;
    Ok(CallToolResult::json(&json!({
        "sites": search.sites.iter().map(|site| json!({
            "x": mm(site.at.0),
            "y": mm(site.at.1),
            "distance_mm": mm(site.distance_mm),
            "in_pad": site.in_pad,
            "joined": site.joined,
        })).collect::<Vec<_>>(),
        "via": { "size_mm": size, "drill_mm": drill, "kind": "through" },
        "candidates_checked": search.candidates,
        "rejected": search.rejected,
        "checks": {
            "clearance_mm": checks.clearance_mm,
            "edge_clearance_mm": checks.edge_clearance_mm,
            "pours_block": checks.pours_block,
            "on_pour_layers": query.on_pour_layers,
        },
        "fill_note": "Pours are read as KiCad last filled them; refill first if they may be stale.",
        "next": if search.sites.is_empty() {
            "No site found; widen radius_mm, use a smaller via, or clear the area with edit_routing"
        } else {
            "Place one with edit_routing (op: via), dry_run first"
        },
    })))
}

// ─── Tool definitions ───────────────────────────────────────────────────────

/// Tools defined in this module, registered by the toolset that owns them.
pub(crate) fn tools() -> Vec<ToolDef> {
    vec![
        tool!(
            "edit_routing",
            "Apply a batch of routing edits to the live board as ONE KiCad commit (one Ctrl+Z), \
             after checking them. Edits, in `edits`, by `op`: 'delete' (uuid or uuids of tracks, \
             arcs, vias), 'delete_area' (every unlocked track, arc and via of `nets` lying wholly \
             inside x_min..x_max, y_min..y_max, optionally only on `layers`), 'track' (net, \
             layer, points [[x,y],...], width_mm), 'via' (net, x, y, size_mm, drill_mm, and \
             start_layer/end_layer for a blind or buried via), 'move_via' (uuid, x, y). Every new \
             or moved piece of copper is checked against other nets' pads (rounded rectangles), \
             tracks, arcs and vias by clearance_mm, against the board edge by edge_clearance_mm, \
             and against rule areas keeping tracks or vias out; removed items no longer count. \
             Other nets' pours are only noted (they give way on refill) unless pours_block. \
             Track ends that touch no copper of their net, unconnected vias and tracks left \
             behind by a moved via are warnings. Any problem refuses the whole batch unless \
             force; dry_run reports the checks without changing anything. The reply lists \
             created, deleted and moved UUIDs, and every finding with its coordinates.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to the .kicad_pcb file open in KiCad" },
                    "edits": {
                        "type": "array",
                        "description": "Edits applied in one commit",
                        "items": {
                            "type": "object",
                            "properties": {
                                "op": { "type": "string", "enum": ["delete", "delete_area", "track", "via", "move_via"] },
                                "uuid": { "type": "string", "description": "delete / move_via: the item's UUID" },
                                "uuids": { "type": "array", "items": { "type": "string" }, "description": "delete: several UUIDs" },
                                "nets": { "type": "array", "items": { "type": "string" }, "description": "delete_area: nets whose routing is removed" },
                                "x_min": { "type": "number" },
                                "y_min": { "type": "number" },
                                "x_max": { "type": "number" },
                                "y_max": { "type": "number" },
                                "layers": { "type": "array", "items": { "type": "string" }, "description": "delete_area: only these copper layers (default all)" },
                                "net": { "type": "string", "description": "track / via: net name" },
                                "layer": { "type": "string", "description": "track: copper layer, e.g. 'In2.Cu'" },
                                "width_mm": { "type": "number", "description": "track: width (default track_width_mm)" },
                                "points": {
                                    "type": "array",
                                    "items": { "type": "array", "items": { "type": "number" }, "minItems": 2, "maxItems": 2 },
                                    "description": "track: [x, y] points in mm, two or more; one segment per pair"
                                },
                                "x": { "type": "number", "description": "via / move_via: position in mm" },
                                "y": { "type": "number" },
                                "size_mm": { "type": "number", "description": "via: diameter (default via_size_mm)" },
                                "drill_mm": { "type": "number", "description": "via: drill (default via_drill_mm)" },
                                "start_layer": { "type": "string", "description": "via: first layer (default F.Cu)" },
                                "end_layer": { "type": "string", "description": "via: last layer (default B.Cu)" }
                            },
                            "required": ["op"]
                        }
                    },
                    "track_width_mm": { "type": "number", "default": 0.2 },
                    "via_size_mm": { "type": "number", "default": 0.6 },
                    "via_drill_mm": { "type": "number", "default": 0.3 },
                    "clearance_mm": { "type": "number", "default": 0.2, "description": "Copper clearance to other nets" },
                    "edge_clearance_mm": { "type": "number", "default": 0.5, "description": "Copper clearance to the board edge" },
                    "pours_block": { "type": "boolean", "default": false, "description": "Treat other nets' pour fills as obstacles instead of noting them" },
                    "dry_run": { "type": "boolean", "default": false, "description": "Check only; change nothing" },
                    "force": { "type": "boolean", "default": false, "description": "Apply even if checks fail (unknown UUIDs, nets or layers still refuse)" }
                },
                "required": ["board", "edits"]
            }),
            |args, ctx| async move { handle_edit_routing(args, ctx).await }
        )
        .with_board_access(BoardAccess::LiveOnly),
        tool!(
            "find_via_sites",
            "List legal through-via positions near a point on the live board, nearest first: \
             clear of every other net's pads, tracks, arcs and vias on every layer by \
             clearance_mm, inside the board by edge_clearance_mm, outside rule areas that keep \
             vias out and, with on_pour_layers, on the net's main pour (as last filled) on each \
             of those layers. Sites are on a grid_mm grid within radius_mm, at least spacing_mm \
             apart; each says whether it touches copper of the net or sits in one of its pads. \
             Read-only; place one with edit_routing.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to the .kicad_pcb file open in KiCad" },
                    "x": { "type": "number", "description": "Where to look, in mm" },
                    "y": { "type": "number" },
                    "net": { "type": "string", "description": "The via's net; its own copper is not an obstacle" },
                    "radius_mm": { "type": "number", "default": 2.0, "description": "How far from the point to look (at most 20)" },
                    "via_size_mm": { "type": "number", "default": 0.6 },
                    "via_drill_mm": { "type": "number", "default": 0.3 },
                    "clearance_mm": { "type": "number", "default": 0.2, "description": "Copper clearance to other nets" },
                    "edge_clearance_mm": { "type": "number", "default": 0.5, "description": "Copper clearance to the board edge" },
                    "on_pour_layers": { "type": "array", "items": { "type": "string" }, "description": "Layers on which the via must land on the net's main pour" },
                    "pours_block": { "type": "boolean", "default": false, "description": "Treat other nets' pour fills as obstacles" },
                    "grid_mm": { "type": "number", "default": 0.05 },
                    "spacing_mm": { "type": "number", "description": "Least distance between sites listed (default via_size_mm)" },
                    "max_results": { "type": "integer", "default": 10, "minimum": 1, "maximum": 100 }
                },
                "required": ["board", "x", "y"]
            }),
            |args, ctx| async move { handle_find_via_sites(args, ctx).await }
        )
        .with_board_access(BoardAccess::LiveOnly),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use konnect_ipc::{IpcKeepout, IpcTrack, IpcVector2, IpcVia, IpcZone};

    fn rect(x0: f64, y0: f64, x1: f64, y1: f64) -> Vec<IpcVector2> {
        [(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
            .iter()
            .map(|&(x, y)| IpcVector2 { x, y })
            .collect()
    }

    fn pad(reference: &str, net: &str, at: Point, size: Point, shape: &str) -> (String, IpcPad) {
        (
            reference.into(),
            IpcPad {
                uuid: None,
                number: "1".into(),
                x: at.0,
                y: at.1,
                net: net.into(),
                layers: vec!["F.Cu".into()],
                pad_type: Some("smd".into()),
                rotation_deg: Some(0.0),
                shape: Some(shape.into()),
                size: Some(IpcVector2 {
                    x: size.0,
                    y: size.1,
                }),
                drill: None,
                copper_layers: vec![],
            },
        )
    }

    fn track(uuid: &str, net: &str, layer: &str, start: Point, end: Point) -> IpcTrack {
        IpcTrack {
            uuid: uuid.into(),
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

    fn via(uuid: &str, net: &str, at: Point) -> IpcVia {
        IpcVia {
            uuid: uuid.into(),
            net_name: net.into(),
            position: IpcVector2 { x: at.0, y: at.1 },
            drill: Some(0.3),
            diameter: Some(0.6),
            via_type: "through".into(),
            start_layer: "F.Cu".into(),
            end_layer: "B.Cu".into(),
            locked: false,
        }
    }

    fn zone(net: &str, layer: &str, outline: Vec<IpcVector2>) -> IpcZone {
        IpcZone {
            uuid: format!("{net}-{layer}"),
            zone_type: "copper".into(),
            name: String::new(),
            net_name: net.into(),
            layers: vec![layer.into()],
            priority: 0,
            filled: true,
            locked: false,
            outline: outline.clone(),
            outline_count: 1,
            clearance: None,
            min_thickness: None,
            keepout: None,
            fill: vec![(layer.into(), vec![vec![outline]])],
        }
    }

    fn keepout(layer: &str, outline: Vec<IpcVector2>, tracks: bool, vias: bool) -> IpcZone {
        IpcZone {
            uuid: "keepout".into(),
            zone_type: "rule_area".into(),
            name: "K".into(),
            net_name: String::new(),
            layers: vec![layer.into()],
            priority: 0,
            filled: false,
            locked: false,
            outline,
            outline_count: 1,
            clearance: None,
            min_thickness: None,
            keepout: Some(IpcKeepout {
                copper: false,
                vias,
                tracks,
                pads: false,
                footprints: false,
            }),
            fill: vec![],
        }
    }

    fn square_board(size: f64) -> Vec<(Point, Point)> {
        let corners = [(0.0, 0.0), (size, 0.0), (size, size), (0.0, size)];
        (0..4).map(|i| (corners[i], corners[(i + 1) % 4])).collect()
    }

    fn facts() -> BoardFacts {
        BoardFacts {
            layers: copper_layers(4),
            nets: ["A", "B", "GND"]
                .iter()
                .map(|net| net.to_string())
                .collect(),
        }
    }

    fn settings() -> CheckSettings {
        CheckSettings {
            clearance_mm: 0.2,
            edge_clearance_mm: 0.5,
            pours_block: false,
        }
    }

    /// Net A pads at (5,10) and (15,10); net B track along y = 12 on F.Cu.
    fn board() -> PourBoard {
        PourBoard {
            pads: vec![
                pad("R1", "A", (5.0, 10.0), (1.0, 1.0), "rectangle"),
                pad("R2", "A", (15.0, 10.0), (1.0, 1.0), "rectangle"),
            ],
            tracks: vec![track("tb", "B", "F.Cu", (2.0, 12.0), (18.0, 12.0))],
            edges: square_board(20.0),
            ..PourBoard::default()
        }
    }

    fn add_track(net: &str, layer: &str, points: &[Point]) -> Edit {
        Edit::Track {
            net: net.into(),
            layer: layer.into(),
            width_mm: 0.2,
            points: points.to_vec(),
        }
    }

    fn add_via(net: &str, at: Point) -> Edit {
        Edit::Via {
            net: net.into(),
            at,
            size_mm: 0.6,
            drill_mm: 0.3,
            start_layer: "F.Cu".into(),
            end_layer: "B.Cu".into(),
        }
    }

    fn kinds(plan: &EditPlan, severity: Severity) -> Vec<&'static str> {
        plan.of(severity).map(|finding| finding.kind).collect()
    }

    #[test]
    fn pad_shapes_measure_their_own_outline() {
        let (_, square) = pad("U1", "A", (0.0, 0.0), (2.0, 1.0), "rectangle");
        let square = PadShape::from_ipc("U1", &square);
        assert!((square.distance((2.0, 0.0)) - 1.0).abs() < 1e-9);
        // A corner of a rectangle is reached diagonally.
        assert!((square.distance((2.0, 1.5)) - 2f64.sqrt()).abs() < 1e-9);

        let (_, round) = pad("U1", "A", (0.0, 0.0), (1.0, 1.0), "circle");
        let round = PadShape::from_ipc("U1", &round);
        let diagonal = (1.0, 1.0);
        assert!((round.distance(diagonal) - (2f64.sqrt() - 0.5)).abs() < 1e-9);

        let (_, oval) = pad("U1", "A", (0.0, 0.0), (2.0, 1.0), "oval");
        let oval = PadShape::from_ipc("U1", &oval);
        // The oval's end is a half circle round (0.5, 0).
        assert!((oval.distance((1.0, 0.5)) - (0.5f64.hypot(0.5) - 0.5)).abs() < 1e-9);

        // Turned 90°, a 2 x 1 pad is 1 wide along x.
        let (_, mut turned) = pad("U1", "A", (0.0, 0.0), (2.0, 1.0), "rectangle");
        turned.rotation_deg = Some(90.0);
        let turned = PadShape::from_ipc("U1", &turned);
        assert!((turned.distance((1.0, 0.0)) - 0.5).abs() < 1e-9);
        assert!(turned.distance((0.0, 0.9)) <= 0.0);
        assert!((turned.segment_distance((1.0, -3.0), (1.0, 3.0)) - 0.5).abs() < 1e-9);
        // A segment passing through the pad meets it.
        assert!(turned.segment_distance((-3.0, 0.0), (3.0, 0.0)) <= 0.0);
    }

    #[test]
    fn a_clean_track_between_two_pads_passes_with_no_findings() {
        let edits = [add_track("A", "F.Cu", &[(5.0, 10.0), (15.0, 10.0)])];
        let plan = plan_edits(&board(), &facts(), &edits, settings());
        assert!(plan.errors.is_empty(), "{:?}", plan.errors);
        assert!(plan.findings.is_empty(), "{:?}", plan.findings);
        assert_eq!(plan.tracks.len(), 1);
    }

    #[test]
    fn a_track_too_close_to_another_net_is_a_problem_with_its_place() {
        // Centre 0.35 mm from B's centre line: copper gap 0.15 < 0.2.
        let edits = [add_track(
            "A",
            "F.Cu",
            &[(5.0, 10.0), (10.0, 11.65), (15.0, 10.0)],
        )];
        let plan = plan_edits(&board(), &facts(), &edits, settings());
        let problems = plan.of(Severity::Problem).collect::<Vec<_>>();
        assert!(!problems.is_empty());
        assert!(problems.iter().all(|finding| finding.kind == "clearance"));
        assert!(problems
            .iter()
            .all(|finding| finding.other.as_deref() == Some("track tb")));
        assert!(problems
            .iter()
            .any(|finding| apart(finding.at, (10.0, 11.65)) < 1e-6));
        // The same track on another layer does not meet it.
        let edits = [add_track(
            "A",
            "In1.Cu",
            &[(5.0, 10.0), (10.0, 11.65), (15.0, 10.0)],
        )];
        let plan = plan_edits(&board(), &facts(), &edits, settings());
        assert!(!plan.has_problems(), "{:?}", plan.findings);
    }

    #[test]
    fn deleting_the_blocker_in_the_same_batch_clears_the_way() {
        let crossing = add_track("A", "F.Cu", &[(5.0, 10.0), (5.0, 14.0)]);
        let plan = plan_edits(
            &board(),
            &facts(),
            std::slice::from_ref(&crossing),
            settings(),
        );
        assert_eq!(kinds(&plan, Severity::Problem), ["clearance"]);
        let edits = [
            Edit::Delete {
                uuids: vec!["tb".into()],
            },
            crossing,
        ];
        let plan = plan_edits(&board(), &facts(), &edits, settings());
        assert!(!plan.has_problems(), "{:?}", plan.findings);
        assert_eq!(plan.removals[0].uuid, "tb");
        assert_eq!(plan.removals[0].kind, "track");
    }

    #[test]
    fn a_track_end_in_free_space_is_a_dangling_warning() {
        let edits = [add_track("A", "F.Cu", &[(5.0, 10.0), (10.0, 8.0)])];
        let plan = plan_edits(&board(), &facts(), &edits, settings());
        assert!(!plan.has_problems());
        let dangling = plan.of(Severity::Warning).collect::<Vec<_>>();
        assert_eq!(dangling.len(), 1);
        assert_eq!(dangling[0].kind, "dangling_end");
        assert_eq!(dangling[0].at, (10.0, 8.0));
        // A via of the net at that end joins it.
        let edits = [edits[0].clone(), add_via("A", (10.0, 8.0))];
        let plan = plan_edits(&board(), &facts(), &edits, settings());
        assert!(
            plan.of(Severity::Warning).next().is_none(),
            "{:?}",
            plan.findings
        );
    }

    #[test]
    fn edge_and_rule_areas_are_checked() {
        let mut board = board();
        board
            .zones
            .push(keepout("F.Cu", rect(8.0, 4.0, 12.0, 6.0), true, false));
        board
            .zones
            .push(keepout("F.Cu", rect(2.0, 2.0, 4.0, 4.0), false, true));
        let edits = [
            add_via("A", (0.5, 10.0)),
            add_track("A", "F.Cu", &[(10.0, 3.0), (10.0, 7.0)]),
            add_track("A", "In1.Cu", &[(10.0, 3.0), (10.0, 7.0)]),
            add_via("A", (3.0, 3.0)),
        ];
        let plan = plan_edits(&board, &facts(), &edits, settings());
        let by_edit = |edit| {
            plan.of(Severity::Problem)
                .filter(|finding| finding.edit == edit)
                .map(|finding| finding.kind)
                .collect::<Vec<_>>()
        };
        assert_eq!(by_edit(0), ["board_edge"]);
        assert_eq!(by_edit(1), ["rule_area"]);
        assert!(by_edit(2).is_empty());
        assert_eq!(by_edit(3), ["rule_area"]);
    }

    #[test]
    fn another_nets_pour_is_noted_unless_it_blocks() {
        let mut board = board();
        board
            .zones
            .push(zone("GND", "In1.Cu", rect(1.0, 1.0, 19.0, 19.0)));
        let edits = [add_via("A", (10.0, 5.0))];
        let plan = plan_edits(&board, &facts(), &edits, settings());
        assert!(!plan.has_problems());
        assert_eq!(kinds(&plan, Severity::Note), ["pour"]);
        let blocking = CheckSettings {
            pours_block: true,
            ..settings()
        };
        let plan = plan_edits(&board, &facts(), &edits, blocking);
        assert_eq!(kinds(&plan, Severity::Problem), ["pour"]);
    }

    #[test]
    fn unknown_uuids_nets_and_layers_are_errors() {
        let edits = [
            Edit::Delete {
                uuids: vec!["nope".into()],
            },
            add_track("Z", "In5.Cu", &[(1.0, 1.0), (2.0, 2.0)]),
            Edit::MoveVia {
                uuid: "tb".into(),
                to: (1.0, 1.0),
            },
        ];
        let plan = plan_edits(&board(), &facts(), &edits, settings());
        assert_eq!(plan.errors.len(), 4, "{:?}", plan.errors);
    }

    #[test]
    fn delete_area_takes_what_lies_wholly_inside_of_the_named_nets() {
        let mut board = board();
        board.tracks = vec![
            track("in", "A", "F.Cu", (5.0, 5.0), (6.0, 5.0)),
            track("across", "A", "F.Cu", (6.0, 5.0), (12.0, 5.0)),
            track("other_net", "B", "F.Cu", (5.0, 6.0), (6.0, 6.0)),
            track("other_layer", "A", "B.Cu", (5.0, 5.0), (6.0, 5.0)),
            IpcTrack {
                locked: true,
                ..track("locked", "A", "F.Cu", (5.0, 7.0), (6.0, 7.0))
            },
        ];
        board.vias = vec![via("v_in", "A", (6.0, 5.0)), via("v_out", "A", (12.0, 5.0))];
        let edits = [Edit::DeleteArea {
            nets: vec!["A".into()],
            min: (4.0, 4.0),
            max: (8.0, 8.0),
            layers: vec!["F.Cu".into()],
        }];
        let plan = plan_edits(&board, &facts(), &edits, settings());
        let removed = plan
            .removals
            .iter()
            .map(|removal| removal.uuid.as_str())
            .collect::<Vec<_>>();
        assert_eq!(removed, ["in", "v_in"]);
        assert_eq!(plan.crossing_kept, ["across"]);
        assert_eq!(plan.kept_locked, ["locked"]);
    }

    #[test]
    fn a_moved_via_is_checked_where_it_lands_and_reports_tracks_left_behind() {
        let mut board = board();
        board.vias = vec![via("v1", "A", (10.0, 8.0))];
        board
            .tracks
            .push(track("t1", "A", "F.Cu", (5.0, 10.0), (10.0, 8.0)));
        // Onto B's track: a clearance problem, and t1 is left behind.
        let edits = [Edit::MoveVia {
            uuid: "v1".into(),
            to: (10.0, 12.0),
        }];
        let plan = plan_edits(&board, &facts(), &edits, settings());
        assert_eq!(kinds(&plan, Severity::Problem), ["clearance"]);
        let warnings = kinds(&plan, Severity::Warning);
        assert!(warnings.contains(&"detached_track_end"), "{warnings:?}");
        assert_eq!(plan.vias[0].moved_from, Some(("v1".into(), (10.0, 8.0))));
        // A new B via where v1 was is no longer blocked by it.
        let edits = [
            Edit::MoveVia {
                uuid: "v1".into(),
                to: (10.0, 6.0),
            },
            add_via("B", (10.0, 8.0)),
        ];
        let plan = plan_edits(&board, &facts(), &edits, settings());
        let blockers = plan
            .of(Severity::Problem)
            .filter_map(|finding| finding.other.clone())
            .collect::<Vec<_>>();
        assert!(
            blockers.iter().all(|other| !other.contains("v1")),
            "{blockers:?}"
        );
        // It still meets t1, which keeps ending at (10, 8).
        assert!(blockers.iter().any(|other| other == "track t1"));
    }

    #[test]
    fn a_buried_via_ignores_copper_on_outer_layers() {
        let edits = [Edit::Via {
            net: "A".into(),
            at: (10.0, 12.0),
            size_mm: 0.6,
            drill_mm: 0.3,
            start_layer: "In2.Cu".into(),
            end_layer: "In1.Cu".into(),
        }];
        let plan = plan_edits(&board(), &facts(), &edits, settings());
        assert!(!plan.has_problems(), "{:?}", plan.findings);
        assert_eq!(plan.vias[0].start_layer, "In1.Cu");
        assert_eq!(plan.vias[0].kind(), "buried");
    }

    #[test]
    fn two_new_items_of_different_nets_are_reported_once() {
        let edits = [
            add_track("A", "In1.Cu", &[(5.0, 5.0), (15.0, 5.0)]),
            add_track("B", "In1.Cu", &[(5.0, 5.3), (15.0, 5.3)]),
        ];
        let plan = plan_edits(&board(), &facts(), &edits, settings());
        let clearance = plan
            .of(Severity::Problem)
            .filter(|finding| finding.kind == "clearance")
            .collect::<Vec<_>>();
        assert_eq!(clearance.len(), 1);
        assert_eq!(clearance[0].edit, 0);
    }

    #[test]
    fn edits_parse_with_defaults_and_refuse_bad_input() {
        let defaults = EditDefaults {
            track_width_mm: 0.15,
            via_size_mm: 0.5,
            via_drill_mm: 0.25,
        };
        let edits = parse_edits(
            &json!([
                { "op": "delete", "uuid": "a", "uuids": ["b"] },
                { "op": "track", "net": "A", "layer": "F.Cu", "points": [[0, 0], [0, 0], [1, 0]] },
                { "op": "via", "net": "A", "x": 1, "y": 2 },
                { "op": "move_via", "uuid": "v", "x": 3, "y": 4 }
            ]),
            defaults,
        )
        .unwrap();
        assert_eq!(
            edits[0],
            Edit::Delete {
                uuids: vec!["b".into(), "a".into()]
            }
        );
        assert_eq!(
            edits[1],
            Edit::Track {
                net: "A".into(),
                layer: "F.Cu".into(),
                width_mm: 0.15,
                points: vec![(0.0, 0.0), (1.0, 0.0)],
            }
        );
        assert!(
            matches!(edits[2], Edit::Via { size_mm, drill_mm, .. } if size_mm == 0.5 && drill_mm == 0.25)
        );
        for bad in [
            json!([]),
            json!([{ "op": "paint" }]),
            json!([{ "op": "track", "net": "A", "layer": "F.Cu", "points": [[0, 0]] }]),
            json!([{ "op": "via", "net": "A", "x": 1, "y": 2, "size_mm": 0.3, "drill_mm": 0.4 }]),
            json!([{ "op": "delete_area", "nets": ["A"], "x_min": 2, "y_min": 0, "x_max": 1, "y_max": 1 }]),
        ] {
            assert!(parse_edits(&bad, defaults).is_err(), "{bad}");
        }
    }

    fn query(centre: Point) -> SiteQuery {
        SiteQuery {
            centre,
            net: "A".into(),
            radius_mm: 1.5,
            via_size_mm: 0.6,
            grid_mm: 0.05,
            spacing_mm: 0.6,
            max_results: 5,
            on_pour_layers: Vec::new(),
            checks: settings(),
        }
    }

    #[test]
    fn via_sites_come_nearest_first_and_clear_of_other_nets() {
        // Right on B's track: the nearest legal spots are 0.6 mm off it.
        let search = find_via_sites(&board(), &query((10.0, 12.0)));
        assert!(!search.sites.is_empty());
        let first = &search.sites[0];
        // Copper gap: |dy| - 0.1 (track) - 0.3 (via) >= 0.2.
        assert!((first.at.1 - 12.0).abs() >= 0.6 - TOLERANCE_MM, "{first:?}");
        assert!(search.rejected["clearance"] > 0);
        for pair in search.sites.windows(2) {
            assert!(pair[0].distance_mm <= pair[1].distance_mm);
            assert!(apart(pair[0].at, pair[1].at) >= 0.6 - 1e-9);
        }
        // In net A's own pad, the via is in the pad and joined.
        let search = find_via_sites(&board(), &query((5.0, 10.0)));
        assert_eq!(search.sites[0].at, (5.0, 10.0));
        assert_eq!(search.sites[0].in_pad.as_deref(), Some("R1.1"));
        assert!(search.sites[0].joined);
    }

    #[test]
    fn a_via_with_no_net_keeps_clear_of_unconnected_pads() {
        let mut board = board();
        board
            .pads
            .push(pad("H1", "", (10.0, 5.0), (1.0, 1.0), "circle"));
        let mut netless = query((10.0, 5.0));
        netless.net = String::new();
        let search = find_via_sites(&board, &netless);
        // Pad radius 0.5 + clearance 0.2 + via radius 0.3.
        assert!(search.sites[0].distance_mm >= 1.0 - TOLERANCE_MM);
        assert!(!search.sites[0].joined);
    }

    #[test]
    fn via_sites_can_be_held_to_the_nets_main_pour() {
        let mut board = board();
        board
            .zones
            .push(zone("A", "In2.Cu", rect(1.0, 1.0, 9.0, 19.0)));
        let mut wanted = query((10.0, 5.0));
        wanted.on_pour_layers = vec!["In2.Cu".into()];
        let search = find_via_sites(&board, &wanted);
        assert!(!search.sites.is_empty());
        // Inside the pour by a via radius: x <= 9 - 0.3.
        assert!(search.sites.iter().all(|site| site.at.0 <= 8.7 + 1e-9));
        assert!(search.rejected["not_on_pour"] > 0);
        assert!(search.sites[0].joined);
    }
}
