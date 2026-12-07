//! `audit_return_paths`: signal tracks whose reference plane on the next
//! copper layer has a gap, a split or a change of net under them.
//!
//! A fast signal's return current flows in the plane right next to its track.
//! Where that plane has no copper under the track (a gap between two power
//! islands, a slot, the plane's edge), the return current has to go round,
//! which radiates and breaks the line's impedance. This reads the fill as KiCad
//! last computed it on the live board, walks each chosen net's tracks in short
//! steps, and reports every stretch whose neighbouring layer is not solid
//! copper of one net under the whole track width. It also lists signal tracks
//! that run through a plane on an inner layer, cutting it.

use super::autoroute::{inside, polygon_edges, Point};
use super::board_link::net_kind;
use super::diff_pair_order::pairs_by_name;
use super::pour_fragments::{segments, zone_pieces, Piece, PourBoard, Segment};
use crate::mcp::{error::ToolErrorKind, protocol::CallToolResult};
use crate::tool;
use crate::tools::{
    get_path, invalid_arg, with_board_ipc_classified, BoardAccess, ToolContext, ToolDef,
};
use anyhow::Result;
use konnect_ipc::{IpcPad, IpcTrack, IpcTrackArc, IpcVia, IpcZone};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Tools defined in this module, registered by the toolset that owns them.
pub(crate) fn tools() -> Vec<ToolDef> {
    vec![tool!(
        "audit_return_paths",
        "Check the reference plane under signal tracks. For each chosen net (by default every \
         differential pair found by name, +/-, P/N, DP/DM, plus any `nets`), walks every \
         track segment and arc in short steps and looks at the copper layer directly above \
         and below it (stack order F.Cu, In1.Cu, ..., B.Cu): is the whole track width over \
         the fill of one plane net? Reports stretches over a gap (between two power islands, \
         a slot, off the plane's edge), along a fill edge, and places where the reference \
         changes from one net to another, with coordinates, layers, nets and lengths, plus a \
         per-net summary of length over each reference. Also lists tracks of other nets that \
         run through a plane on an inner layer and cut it. Reads the fill as KiCad last \
         computed it on the live board (refill first if stale); gaps inside the clearance \
         hole round a via or drilled pad are not reported. Read-only.",
        json!({
            "type": "object",
            "properties": {
                "board": { "type": "string", "description": "Path to the .kicad_pcb file open in KiCad" },
                "nets": { "type": "array", "items": { "type": "string" }, "description": "Nets to check, in addition to the differential pairs" },
                "include_diff_pairs": { "type": "boolean", "default": true, "description": "Also check every differential pair found by net name" },
                "plane_nets": { "type": "array", "items": { "type": "string" }, "description": "Only these nets' fills count as reference planes (default: every copper zone's net)" },
                "step_mm": { "type": "number", "default": 0.1, "description": "Sampling step along each track" },
                "min_edge_mm": { "type": "number", "default": 0.5, "description": "Shortest run along a fill edge to report" },
                "check_plane_layer_tracks": { "type": "boolean", "default": true, "description": "Also list tracks running through a plane on an inner layer" },
                "max_findings": { "type": "integer", "default": 200, "minimum": 1, "description": "Most findings listed (counts are always complete)" }
            },
            "required": ["board"]
        }),
        |args, ctx| async move { handle_audit_return_paths(args, ctx).await }
    )
    .with_board_access(BoardAccess::LiveOnly)]
}

// ─── Layers ──────────────────────────────────────────────────────────────────

/// Copper layer names top to bottom for a board with `count` copper layers.
pub(crate) fn copper_stack(count: u32) -> Vec<String> {
    let inner = count.saturating_sub(2);
    std::iter::once("F.Cu".to_string())
        .chain((1..=inner).map(|index| format!("In{index}.Cu")))
        .chain(std::iter::once("B.Cu".to_string()))
        .collect()
}

/// The copper layers directly above and below `layer` in the stack.
pub(crate) fn neighbours<'a>(stack: &'a [String], layer: &str) -> Vec<&'a str> {
    let Some(at) = stack.iter().position(|name| name == layer) else {
        return Vec::new();
    };
    [at.checked_sub(1), Some(at + 1)]
        .into_iter()
        .flatten()
        .filter_map(|index| stack.get(index).map(String::as_str))
        .collect()
}

// ─── Fill lookup ─────────────────────────────────────────────────────────────

/// Height of the horizontal bands a fill's edges are sorted into.
const BAND_MM: f64 = 0.5;

/// One filled polygon of a plane net, with its edges sorted into horizontal
/// bands so a point test only looks at the edges near the point's y.
#[derive(Debug)]
pub(crate) struct Fill {
    pub net: String,
    edges: Vec<(Point, Point)>,
    /// `(min_x, min_y, max_x, max_y)`.
    bbox: (f64, f64, f64, f64),
    /// Per band of [`BAND_MM`] from `bbox.1` down, the edges whose y range
    /// reaches into it.
    bands: Vec<Vec<usize>>,
}

impl Fill {
    /// Index a pour piece.
    pub(crate) fn new(net: &str, piece: &Piece) -> Self {
        let bbox = piece.bbox;
        let band_count = (((bbox.3 - bbox.1) / BAND_MM).floor() as usize) + 1;
        let mut bands = vec![Vec::new(); band_count];
        for (index, (start, end)) in piece.edges.iter().enumerate() {
            let low = Self::band_index(bbox, start.1.min(end.1), band_count);
            let high = Self::band_index(bbox, start.1.max(end.1), band_count);
            for band in &mut bands[low..=high] {
                band.push(index);
            }
        }
        Self {
            net: net.to_string(),
            edges: piece.edges.clone(),
            bbox,
            bands,
        }
    }

    /// The band holding height `y`, clamped to the bands there are.
    fn band_index(bbox: (f64, f64, f64, f64), y: f64, band_count: usize) -> usize {
        (((y - bbox.1) / BAND_MM).floor().max(0.0) as usize).min(band_count - 1)
    }

    /// Whether the point is in the copper: inside the outer ring and outside
    /// every hole, by counting edge crossings of a ray towards +x. Only edges
    /// that span the point's y can cross that ray, and those are all in the
    /// point's band.
    pub(crate) fn contains(&self, point: Point) -> bool {
        let (min_x, min_y, max_x, max_y) = self.bbox;
        if point.0 < min_x || point.0 > max_x || point.1 < min_y || point.1 > max_y {
            return false;
        }
        let band = Self::band_index(self.bbox, point.1, self.bands.len());
        let mut crossings = 0;
        for &index in &self.bands[band] {
            let (a, b) = self.edges[index];
            if (a.1 > point.1) != (b.1 > point.1) {
                let x = a.0 + (point.1 - a.1) * (b.0 - a.0) / (b.1 - a.1);
                if x > point.0 {
                    crossings += 1;
                }
            }
        }
        crossings % 2 == 1
    }
}

/// Every plane fill, by layer.
#[derive(Debug, Default)]
pub(crate) struct Planes {
    pub by_layer: BTreeMap<String, Vec<Fill>>,
}

impl Planes {
    /// The fills of copper zones, of `only` these nets when given.
    pub(crate) fn from_zones(zones: &[IpcZone], only: Option<&BTreeSet<String>>) -> Self {
        let mut planes = Planes::default();
        for zone in zones {
            if zone.zone_type != "copper" || zone.net_name.is_empty() {
                continue;
            }
            if only.is_some_and(|nets| !nets.contains(&zone.net_name)) {
                continue;
            }
            for piece in zone_pieces(zone) {
                planes
                    .by_layer
                    .entry(piece.layer.clone())
                    .or_default()
                    .push(Fill::new(&zone.net_name, &piece));
            }
        }
        planes
    }

    /// The net whose fill holds the point on that layer.
    pub(crate) fn net_at(&self, layer: &str, point: Point) -> Option<&str> {
        self.by_layer
            .get(layer)?
            .iter()
            .find(|fill| fill.contains(point))
            .map(|fill| fill.net.as_str())
    }
}

// ─── Walking a track ─────────────────────────────────────────────────────────

/// What lies under one point of a track on the reference layer.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Under {
    /// The whole track width is over this net's fill.
    Plane(String),
    /// The middle is over this net's fill, an edge of the track is not.
    Edge(String),
    /// The middle of the track is over no fill.
    Gap,
}

impl Under {
    /// The net of the fill, if any.
    fn net(&self) -> Option<&str> {
        match self {
            Under::Plane(net) | Under::Edge(net) => Some(net),
            Under::Gap => None,
        }
    }
}

/// A stretch of one segment with the same thing under it, as distances from
/// the segment's start.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Run {
    pub under: Under,
    pub from: f64,
    pub to: f64,
}

/// What is under a segment on `layer`, as runs from its start to its end.
///
/// Samples every `step` mm. At each sample the middle of the track and both
/// of its edges (half the width either side, square to the track) are tested.
/// A run's ends lie halfway between the last sample of one state and the
/// first of the next, so they are good to half a step.
pub(crate) fn walk(segment: &Segment, layer: &str, planes: &Planes, step: f64) -> Vec<Run> {
    let (dx, dy) = (
        segment.end.0 - segment.start.0,
        segment.end.1 - segment.start.1,
    );
    let length = dx.hypot(dy);
    let count = ((length / step).ceil() as usize).max(1);
    let spacing = length / count as f64;
    // The unit vector square to the track, scaled to half its width.
    let across = if length > 1e-9 {
        (
            -dy / length * segment.half_width,
            dx / length * segment.half_width,
        )
    } else {
        (0.0, 0.0)
    };
    let mut runs: Vec<Run> = Vec::new();
    for index in 0..=count {
        let fraction = index as f64 / count as f64;
        let middle = (
            segment.start.0 + dx * fraction,
            segment.start.1 + dy * fraction,
        );
        let under = match planes.net_at(layer, middle) {
            None => Under::Gap,
            Some(net) => {
                let side_held = |sign: f64| {
                    planes.net_at(
                        layer,
                        (middle.0 + sign * across.0, middle.1 + sign * across.1),
                    ) == Some(net)
                };
                if side_held(1.0) && side_held(-1.0) {
                    Under::Plane(net.to_string())
                } else {
                    Under::Edge(net.to_string())
                }
            }
        };
        let at = index as f64 * spacing;
        match runs.last_mut() {
            Some(run) if run.under == under => run.to = at,
            Some(run) => {
                // The change happened somewhere between the two samples.
                let boundary = at - spacing / 2.0;
                run.to = boundary;
                runs.push(Run {
                    under,
                    from: boundary,
                    to: at,
                });
            }
            None => runs.push(Run {
                under,
                from: 0.0,
                to: at,
            }),
        }
    }
    if let Some(run) = runs.last_mut() {
        run.to = length;
    }
    runs
}

/// A point `distance` mm along a segment.
fn point_along(segment: &Segment, distance: f64) -> Point {
    let (dx, dy) = (
        segment.end.0 - segment.start.0,
        segment.end.1 - segment.start.1,
    );
    let length = dx.hypot(dy).max(1e-12);
    let fraction = (distance / length).clamp(0.0, 1.0);
    (
        segment.start.0 + dx * fraction,
        segment.start.1 + dy * fraction,
    )
}

// ─── Findings ────────────────────────────────────────────────────────────────

/// What kind of trouble a finding is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Kind {
    /// No fill under the middle of the track.
    OverGap,
    /// The reference net changes, with no gap between.
    ReferenceChange,
    /// Running along the edge of a fill, partly off it.
    OnFillEdge,
}

impl Kind {
    /// The kind as reported.
    fn label(self) -> &'static str {
        match self {
            Kind::OverGap => "over_gap",
            Kind::ReferenceChange => "reference_change",
            Kind::OnFillEdge => "on_fill_edge",
        }
    }
}

/// One stretch of track with a reference problem.
#[derive(Debug, Clone)]
pub(crate) struct Finding {
    pub kind: Kind,
    pub net: String,
    /// The track's layer.
    pub layer: String,
    /// The neighbouring layer checked.
    pub reference_layer: String,
    pub from: Point,
    pub to: Point,
    pub length: f64,
    /// The reference net just before the stretch, along the segment.
    pub before: Option<String>,
    /// The reference net just after it.
    pub after: Option<String>,
    /// On an inner layer, the net under the stretch's middle on the other
    /// neighbouring layer, which may carry the return current instead.
    pub other_side: Option<String>,
}

impl Finding {
    /// A plain description of the finding.
    fn description(&self) -> String {
        match (self.kind, &self.before, &self.after) {
            (Kind::OverGap, Some(before), Some(after)) if before != after => format!(
                "Crosses the split between {before} and {after} on {}",
                self.reference_layer
            ),
            (Kind::OverGap, Some(before), Some(_)) => {
                format!("Crosses a gap in {before} on {}", self.reference_layer)
            }
            (Kind::OverGap, Some(net), None) | (Kind::OverGap, None, Some(net)) => {
                format!("Runs off the edge of {net} on {}", self.reference_layer)
            }
            (Kind::OverGap, None, None) => {
                format!("No plane under the track on {}", self.reference_layer)
            }
            (Kind::ReferenceChange, before, after) => format!(
                "The reference on {} changes from {} to {}",
                self.reference_layer,
                before.as_deref().unwrap_or("?"),
                after.as_deref().unwrap_or("?")
            ),
            (Kind::OnFillEdge, before, _) => format!(
                "Runs along the edge of {} on {}, partly off it",
                before.as_deref().unwrap_or("the fill"),
                self.reference_layer
            ),
        }
    }

    /// The finding as reported.
    fn json(&self) -> Value {
        json!({
            "kind": self.kind.label(),
            "net": self.net,
            "layer": self.layer,
            "reference_layer": self.reference_layer,
            "from": { "x": round(self.from.0), "y": round(self.from.1) },
            "to": { "x": round(self.to.0), "y": round(self.to.1) },
            "length_mm": round(self.length),
            "reference_before": self.before,
            "reference_after": self.after,
            "other_side_reference": self.other_side,
            "description": self.description(),
        })
    }
}

/// A clearance hole a plane has round a via or drilled pad: its centre and
/// how far out the hole may reach.
pub(crate) type Hole = (Point, f64);

/// How far beyond a via's or pad's copper the plane's clearance hole is taken
/// to reach.
const HOLE_CLEARANCE_MM: f64 = 0.6;

/// Settings for the walk.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WalkSettings {
    pub step_mm: f64,
    /// Shortest run along a fill edge to report.
    pub min_edge_mm: f64,
}

/// Per net, track layer and reference layer, the length over each reference
/// net (`None` for no fill).
pub(crate) type Summary = BTreeMap<(String, String, String), BTreeMap<Option<String>, f64>>;

/// Everything found for the checked nets.
#[derive(Debug, Default)]
pub(crate) struct Audit {
    pub findings: Vec<Finding>,
    pub summary: Summary,
    /// Gap stretches left out because they lie in a via's or pad's clearance
    /// hole.
    pub at_holes: usize,
    /// (net, layer, reference layer) where the reference layer has no plane
    /// fill at all, with the length of track concerned.
    pub no_plane: BTreeMap<(String, String, String), f64>,
}

/// Walk every segment of the checked nets against each neighbouring layer's
/// plane fills. `vias` are (centre, radius, net), for reference changes where
/// a net changes layer.
pub(crate) fn audit(
    all_segments: &[Segment],
    nets: &BTreeSet<String>,
    stack: &[String],
    planes: &Planes,
    holes: &[Hole],
    vias: &[(Point, f64, String)],
    settings: WalkSettings,
) -> Audit {
    let mut result = Audit::default();
    // Every track end of the checked nets, with its layer and the reference
    // nets found at it on the neighbouring layers.
    let mut ends: Vec<(Point, &str, &str, BTreeSet<String>)> = Vec::new();
    let in_hole = |point: Point| {
        holes
            .iter()
            .any(|(centre, reach)| (point.0 - centre.0).hypot(point.1 - centre.1) <= *reach)
    };
    for segment in all_segments
        .iter()
        .filter(|segment| nets.contains(&segment.net))
    {
        let layers = neighbours(stack, &segment.layer);
        let mut at_start = BTreeSet::new();
        let mut at_end = BTreeSet::new();
        for &reference in &layers {
            let length = (segment.end.0 - segment.start.0).hypot(segment.end.1 - segment.start.1);
            let summary_key = (
                segment.net.clone(),
                segment.layer.clone(),
                reference.to_string(),
            );
            if !planes.by_layer.contains_key(reference) {
                *result.no_plane.entry(summary_key).or_default() += length;
                continue;
            }
            let runs = walk(segment, reference, planes, settings.step_mm);
            let summary = result.summary.entry(summary_key).or_default();
            for run in &runs {
                *summary
                    .entry(run.under.net().map(str::to_string))
                    .or_default() += run.to - run.from;
            }
            // The nearest fill from each end: right at a via the plane has
            // its clearance hole, so the first run there is usually a gap.
            let from_start = runs.iter().find_map(|run| run.under.net());
            let from_end = runs.iter().rev().find_map(|run| run.under.net());
            at_start.extend(from_start.map(str::to_string));
            at_end.extend(from_end.map(str::to_string));
            // The other neighbour, for an inner layer.
            let other = layers.iter().find(|layer| **layer != reference).copied();
            let finding = |kind, index: usize, before, after| {
                let run: &Run = &runs[index];
                let (from, to) = (point_along(segment, run.from), point_along(segment, run.to));
                let middle = ((from.0 + to.0) / 2.0, (from.1 + to.1) / 2.0);
                Finding {
                    kind,
                    net: segment.net.clone(),
                    layer: segment.layer.clone(),
                    reference_layer: reference.to_string(),
                    from,
                    to,
                    length: run.to - run.from,
                    before,
                    after,
                    other_side: other
                        .and_then(|layer| planes.net_at(layer, middle))
                        .map(str::to_string),
                }
            };
            // The reference net of the nearest run before / after `index`
            // that has fill under it.
            let net_before = |index: usize| {
                runs[..index]
                    .iter()
                    .rev()
                    .find_map(|run| run.under.net())
                    .map(str::to_string)
            };
            let net_after = |index: usize| {
                runs[index + 1..]
                    .iter()
                    .find_map(|run| run.under.net())
                    .map(str::to_string)
            };
            for (index, run) in runs.iter().enumerate() {
                match &run.under {
                    Under::Gap => {
                        let (from, to) =
                            (point_along(segment, run.from), point_along(segment, run.to));
                        // A plane's clearance hole round a via or pad on the
                        // track is expected, not a split.
                        let middle = ((from.0 + to.0) / 2.0, (from.1 + to.1) / 2.0);
                        if in_hole(from) && in_hole(to) && in_hole(middle) {
                            result.at_holes += 1;
                            continue;
                        }
                        result.findings.push(finding(
                            Kind::OverGap,
                            index,
                            net_before(index),
                            net_after(index),
                        ));
                    }
                    Under::Edge(net) => {
                        if run.to - run.from < settings.min_edge_mm {
                            continue;
                        }
                        let (from, to) =
                            (point_along(segment, run.from), point_along(segment, run.to));
                        if in_hole(from) && in_hole(to) {
                            result.at_holes += 1;
                            continue;
                        }
                        result.findings.push(finding(
                            Kind::OnFillEdge,
                            index,
                            Some(net.clone()),
                            None,
                        ));
                    }
                    Under::Plane(_) => {}
                }
                // A change of net between two runs with fill and no gap
                // between them.
                if let (Some(here), Some(next)) = (
                    run.under.net(),
                    runs.get(index + 1).and_then(|next| next.under.net()),
                ) {
                    if here != next {
                        let at = point_along(segment, run.to);
                        result.findings.push(Finding {
                            kind: Kind::ReferenceChange,
                            net: segment.net.clone(),
                            layer: segment.layer.clone(),
                            reference_layer: reference.to_string(),
                            from: at,
                            to: at,
                            length: 0.0,
                            before: Some(here.to_string()),
                            after: Some(next.to_string()),
                            other_side: None,
                        });
                    }
                }
            }
        }
        ends.push((segment.start, &segment.net, &segment.layer, at_start));
        ends.push((segment.end, &segment.net, &segment.layer, at_end));
    }
    // At a via, the return current has to follow the signal from one
    // layer's reference plane to the other's. When the planes on the two
    // sides share no net, it has to cross between nets there (through a
    // stitching capacitor at best).
    for (centre, radius, net) in vias {
        if !nets.contains(net) {
            continue;
        }
        let mut by_layer: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
        for (end, end_net, layer, references) in &ends {
            if *end_net == net && (end.0 - centre.0).hypot(end.1 - centre.1) <= radius + 1e-3 {
                by_layer
                    .entry(layer)
                    .or_default()
                    .extend(references.iter().cloned());
            }
        }
        // Top to bottom, so the finding reads from the upper layer down.
        let mut layers = by_layer
            .iter()
            .filter(|(_, references)| !references.is_empty())
            .collect::<Vec<_>>();
        layers.sort_by_key(|(layer, _)| stack.iter().position(|name| name == *layer));
        let disjoint = layers.iter().enumerate().find_map(|(index, first)| {
            layers[index + 1..]
                .iter()
                .find(|second| first.1.is_disjoint(second.1))
                .map(|second| (*first, *second))
        });
        if let Some(((from_layer, from_refs), (to_layer, to_refs))) = disjoint {
            let names = |set: &BTreeSet<String>| set.iter().cloned().collect::<Vec<_>>().join("/");
            result.findings.push(Finding {
                kind: Kind::ReferenceChange,
                net: net.clone(),
                layer: format!("{from_layer} to {to_layer}"),
                reference_layer: "via".into(),
                from: *centre,
                to: *centre,
                length: 0.0,
                before: Some(names(from_refs)),
                after: Some(names(to_refs)),
                other_side: None,
            });
        }
    }
    // Gaps first, longest first.
    result
        .findings
        .sort_by(|a, b| a.kind.cmp(&b.kind).then(b.length.total_cmp(&a.length)));
    result
}

// ─── Tracks through planes ───────────────────────────────────────────────────

/// A plane zone on an inner layer, for finding tracks that cut it.
struct PlaneOutline<'a> {
    zone: &'a IpcZone,
    edges: Vec<(Point, Point)>,
}

/// Tracks of one net that run through one plane on an inner layer.
#[derive(Debug, Clone)]
pub(crate) struct ThroughPlane {
    pub net: String,
    pub plane_net: String,
    pub layer: String,
    pub length: f64,
    pub segments: usize,
    /// `(min_x, min_y, max_x, max_y)` of the samples inside the plane.
    pub bbox: (f64, f64, f64, f64),
}

/// Signal tracks on inner layers that lie inside a plane zone of another net,
/// which the fill has to clear round them: a cut in the plane.
///
/// Where zones overlap, the one KiCad fills first (highest priority) is taken
/// as the plane at that point. Only each zone's first outline is known.
pub(crate) fn tracks_through_planes(
    all_segments: &[Segment],
    zones: &[IpcZone],
    stack: &[String],
    step: f64,
) -> Vec<ThroughPlane> {
    let inner = &stack[1..stack.len().saturating_sub(1).max(1)];
    let mut by_layer: BTreeMap<&str, Vec<PlaneOutline>> = BTreeMap::new();
    for zone in zones {
        if zone.zone_type != "copper" || zone.net_name.is_empty() || zone.outline.len() < 3 {
            continue;
        }
        for layer in &zone.layers {
            if inner.contains(layer) {
                by_layer.entry(layer).or_default().push(PlaneOutline {
                    zone,
                    edges: polygon_edges(&zone.outline),
                });
            }
        }
    }
    for outlines in by_layer.values_mut() {
        outlines.sort_by_key(|outline| std::cmp::Reverse(outline.zone.priority));
    }
    let mut found: BTreeMap<(String, String, String), ThroughPlane> = BTreeMap::new();
    for segment in all_segments {
        let Some(outlines) = by_layer.get(segment.layer.as_str()) else {
            continue;
        };
        let length = (segment.end.0 - segment.start.0).hypot(segment.end.1 - segment.start.1);
        let count = ((length / step).ceil() as usize).max(1);
        let spacing = length / count as f64;
        let mut counted = false;
        for index in 0..=count {
            let point = point_along(segment, index as f64 * spacing);
            let Some(outline) = outlines
                .iter()
                .find(|outline| inside(point, &outline.edges))
            else {
                continue;
            };
            if outline.zone.net_name == segment.net {
                continue;
            }
            let entry = found
                .entry((
                    segment.net.clone(),
                    outline.zone.net_name.clone(),
                    segment.layer.clone(),
                ))
                .or_insert_with(|| ThroughPlane {
                    net: segment.net.clone(),
                    plane_net: outline.zone.net_name.clone(),
                    layer: segment.layer.clone(),
                    length: 0.0,
                    segments: 0,
                    bbox: (point.0, point.1, point.0, point.1),
                });
            // Each sample stands for the step around it; the end samples for
            // half a step.
            let share = if index == 0 || index == count {
                spacing / 2.0
            } else {
                spacing
            };
            entry.length += share;
            entry.bbox = (
                entry.bbox.0.min(point.0),
                entry.bbox.1.min(point.1),
                entry.bbox.2.max(point.0),
                entry.bbox.3.max(point.1),
            );
            if !counted {
                entry.segments += 1;
                counted = true;
            }
        }
    }
    let mut list = found.into_values().collect::<Vec<_>>();
    list.sort_by(|a, b| b.length.total_cmp(&a.length));
    list
}

// ─── Handler ─────────────────────────────────────────────────────────────────

/// What is read from KiCad.
struct Snapshot {
    copper_layers: u32,
    tracks: Vec<IpcTrack>,
    arcs: Vec<IpcTrackArc>,
    vias: Vec<IpcVia>,
    pads: Vec<(String, IpcPad)>,
    zones: Vec<IpcZone>,
}

/// The clearance holes planes have round vias and drilled pads.
fn holes_of(vias: &[IpcVia], pads: &[(String, IpcPad)]) -> Vec<Hole> {
    let via_holes = vias.iter().map(|via| {
        (
            (via.position.x, via.position.y),
            via.diameter.unwrap_or(0.6) / 2.0 + HOLE_CLEARANCE_MM,
        )
    });
    let pad_holes = pads
        .iter()
        .filter(|(_, pad)| pad.drill.is_some())
        .map(|(_, pad)| {
            let half = pad
                .size
                .as_ref()
                .map_or(0.5, |size| size.x.max(size.y) / 2.0);
            ((pad.x, pad.y), half + HOLE_CLEARANCE_MM)
        });
    via_holes.chain(pad_holes).collect()
}

/// Round to a micrometre for output.
fn round(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

/// A list of non-empty net names, or `None` when absent.
fn net_list(args: &Value, field: &str) -> Result<Option<BTreeSet<String>>, CallToolResult> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(values)) => {
            let mut nets = BTreeSet::new();
            for value in values {
                match value.as_str() {
                    Some(net) if !net.is_empty() => {
                        nets.insert(net.to_string());
                    }
                    _ => return Err(invalid_arg(field, "must be a list of net names")),
                }
            }
            Ok((!nets.is_empty()).then_some(nets))
        }
        Some(_) => Err(invalid_arg(field, "must be a list of net names")),
    }
}

/// A positive number argument, or `default` when absent.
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

/// The `audit_return_paths` tool: read the live board and report reference
/// plane trouble under the chosen nets' tracks.
pub(crate) async fn handle_audit_return_paths(
    args: &Value,
    ctx: &ToolContext,
) -> Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let parsed = (|| {
        let named = net_list(args, "nets")?;
        let plane_nets = net_list(args, "plane_nets")?;
        let step = positive(args, "step_mm", 0.1)?;
        if step > 5.0 {
            return Err(invalid_arg("step_mm", "must be at most 5 mm"));
        }
        let min_edge = positive(args, "min_edge_mm", 0.5)?;
        Ok((named, plane_nets, step, min_edge))
    })();
    let (named, plane_nets, step, min_edge) = match parsed {
        Ok(parsed) => parsed,
        Err(refusal) => return Ok(refusal),
    };
    let include_pairs = args["include_diff_pairs"].as_bool().unwrap_or(true);
    let check_planes = args["check_plane_layer_tracks"].as_bool().unwrap_or(true);
    let max_findings = args["max_findings"].as_u64().unwrap_or(200).max(1) as usize;

    let result = with_board_ipc_classified(ctx, &board, move |client, document| {
        Ok(Snapshot {
            copper_layers: client
                .get_enabled_layers_in(document.clone())?
                .copper_layer_count,
            tracks: client.get_tracks_in(document.clone(), None, None)?,
            arcs: client.get_track_arcs_in(document.clone(), None, None)?,
            vias: client.get_vias_in(document.clone(), None)?,
            pads: client.get_all_footprint_pads_in(document.clone())?,
            zones: client.get_zones_in(document)?,
        })
    })
    .await?;
    let snapshot = match result {
        Ok(snapshot) => snapshot,
        Err(failure) => {
            let reason = failure.message().to_string();
            let text = if reason.contains("AS_BUSY") || reason.contains("not running") {
                crate::tools::live_board_failure_text(&reason)
            } else {
                format!("audit_return_paths refused: {reason}")
            };
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::HandlerError { reason },
                text,
            ));
        }
    };

    let stack = copper_stack(snapshot.copper_layers.max(2));
    let board_tracks = PourBoard {
        tracks: snapshot.tracks,
        arcs: snapshot.arcs,
        ..PourBoard::default()
    };
    let all_segments = segments(&board_tracks);
    let routed = all_segments
        .iter()
        .map(|segment| segment.net.clone())
        .filter(|net| !net.is_empty())
        .collect::<BTreeSet<_>>();
    let pairs = if include_pairs {
        pairs_by_name(&routed)
    } else {
        Vec::new()
    };
    let mut nets = pairs
        .iter()
        .flat_map(|(p_net, n_net)| [p_net.clone(), n_net.clone()])
        .collect::<BTreeSet<_>>();
    nets.extend(named.iter().flatten().cloned());
    let without_tracks = nets
        .iter()
        .filter(|net| !routed.contains(*net))
        .cloned()
        .collect::<Vec<_>>();

    let planes = Planes::from_zones(&snapshot.zones, plane_nets.as_ref());
    let holes = holes_of(&snapshot.vias, &snapshot.pads);
    let found = audit(
        &all_segments,
        &nets,
        &stack,
        &planes,
        &holes,
        &snapshot
            .vias
            .iter()
            .map(|via| {
                (
                    (via.position.x, via.position.y),
                    via.diameter.unwrap_or(0.6) / 2.0,
                    via.net_name.clone(),
                )
            })
            .collect::<Vec<_>>(),
        WalkSettings {
            step_mm: step,
            min_edge_mm: min_edge,
        },
    );
    let through = if check_planes {
        tracks_through_planes(&all_segments, &snapshot.zones, &stack, step)
    } else {
        Vec::new()
    };

    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for finding in &found.findings {
        *counts.entry(finding.kind.label()).or_default() += 1;
    }
    let references = found
        .summary
        .iter()
        .map(|((net, layer, reference), by_net)| {
            let over = by_net
                .iter()
                .map(|(plane, length)| {
                    json!({
                        "reference": plane.as_deref().unwrap_or("none"),
                        "kind": plane.as_deref().map(|name| net_kind(name).label()),
                        "length_mm": round(*length),
                    })
                })
                .collect::<Vec<_>>();
            json!({ "net": net, "layer": layer, "reference_layer": reference, "over": over })
        })
        .collect::<Vec<_>>();
    let no_plane = found
        .no_plane
        .iter()
        .map(|((net, layer, reference), length)| {
            json!({ "net": net, "layer": layer, "reference_layer": reference, "length_mm": round(*length) })
        })
        .collect::<Vec<_>>();
    let plane_fills = planes
        .by_layer
        .iter()
        .map(|(layer, fills)| {
            let nets = fills
                .iter()
                .map(|fill| fill.net.clone())
                .collect::<BTreeSet<_>>();
            (layer.clone(), json!(nets))
        })
        .collect::<serde_json::Map<_, _>>();
    let unfilled = snapshot
        .zones
        .iter()
        .filter(|zone| zone.zone_type == "copper" && !zone.net_name.is_empty() && zone.fill.is_empty())
        .map(|zone| json!({ "zone": zone.uuid, "name": zone.name, "net": zone.net_name, "layers": zone.layers }))
        .collect::<Vec<_>>();
    let through_json = through
        .iter()
        .take(max_findings)
        .map(|cut| {
            json!({
                "net": cut.net,
                "plane_net": cut.plane_net,
                "layer": cut.layer,
                "length_mm": round(cut.length),
                "segments": cut.segments,
                "bbox": { "x_min": round(cut.bbox.0), "y_min": round(cut.bbox.1), "x_max": round(cut.bbox.2), "y_max": round(cut.bbox.3) },
            })
        })
        .collect::<Vec<_>>();
    Ok(CallToolResult::json(&json!({
        "board_state": "live",
        "copper_layers": stack,
        "pairs": pairs.iter().map(|(p_net, n_net)| json!([p_net, n_net])).collect::<Vec<_>>(),
        "nets_checked": nets,
        "nets_without_tracks": without_tracks,
        "plane_fills": plane_fills,
        "finding_counts": counts,
        "findings": found.findings.iter().take(max_findings).map(Finding::json).collect::<Vec<_>>(),
        "findings_truncated": found.findings.len() > max_findings,
        "gaps_ignored_at_via_or_pad_holes": found.at_holes,
        "references": references,
        "no_reference_plane": no_plane,
        "tracks_through_planes": through_json,
        "tracks_through_planes_count": through.len(),
        "unfilled_zones": unfilled,
        "fill_note": "Read from the fill as KiCad last computed it; refill zones first if it may be stale.",
        "note": "Each track is checked against the copper layer directly above and below it. \
                 Stretches are good to half of step_mm. A gap inside the clearance hole round a \
                 via or drilled pad (its copper plus 0.6 mm) is not reported. On an inner \
                 layer, other_side_reference names the plane on the other neighbouring layer, \
                 which may carry the return current there. tracks_through_planes uses each \
                 zone's first outline and zone priority, not the fill.",
    })))
}

#[cfg(test)]
mod tests {
    use super::super::autoroute::flatten_arc;
    use super::*;
    use konnect_ipc::IpcVector2;

    fn rect(x0: f64, y0: f64, x1: f64, y1: f64) -> Vec<IpcVector2> {
        [(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
            .into_iter()
            .map(|(x, y)| IpcVector2 { x, y })
            .collect()
    }

    fn zone(
        net: &str,
        layer: &str,
        outline: Vec<IpcVector2>,
        fill: Vec<Vec<Vec<IpcVector2>>>,
    ) -> IpcZone {
        IpcZone {
            uuid: format!("{net}-{layer}"),
            zone_type: "copper".into(),
            name: String::new(),
            net_name: net.into(),
            layers: vec![layer.into()],
            priority: 0,
            filled: true,
            locked: false,
            outline,
            outline_count: 1,
            clearance: None,
            min_thickness: None,
            keepout: None,
            fill: vec![(layer.into(), fill)],
        }
    }

    fn segment(net: &str, layer: &str, start: Point, end: Point) -> Segment {
        Segment {
            net: net.into(),
            layer: layer.into(),
            start,
            end,
            half_width: 0.1,
        }
    }

    /// Four layers: In1 a solid GND plane, In2 split into +5V (x < 10) and
    /// +3V3 (x > 10.5), with a 0.5 mm gap between, and a slot in +3V3 from
    /// x 14 to 15.
    fn planes() -> (Vec<IpcZone>, Planes) {
        let zones = vec![
            zone(
                "GND",
                "In1.Cu",
                rect(0.0, 0.0, 30.0, 20.0),
                vec![vec![rect(0.0, 0.0, 30.0, 20.0)]],
            ),
            zone(
                "+5V",
                "In2.Cu",
                rect(0.0, 0.0, 10.0, 20.0),
                vec![vec![rect(0.0, 0.0, 10.0, 20.0)]],
            ),
            zone(
                "+3V3",
                "In2.Cu",
                rect(10.5, 0.0, 30.0, 20.0),
                vec![vec![
                    rect(10.5, 0.0, 30.0, 20.0),
                    rect(14.0, 5.0, 15.0, 15.0),
                ]],
            ),
        ];
        let planes = Planes::from_zones(&zones, None);
        (zones, planes)
    }

    fn settings() -> WalkSettings {
        WalkSettings {
            step_mm: 0.1,
            min_edge_mm: 0.5,
        }
    }

    fn stack() -> Vec<String> {
        copper_stack(4)
    }

    #[test]
    fn the_stack_and_its_neighbours() {
        assert_eq!(stack(), ["F.Cu", "In1.Cu", "In2.Cu", "B.Cu"]);
        assert_eq!(neighbours(&stack(), "F.Cu"), ["In1.Cu"]);
        assert_eq!(neighbours(&stack(), "In1.Cu"), ["F.Cu", "In2.Cu"]);
        assert_eq!(neighbours(&stack(), "B.Cu"), ["In2.Cu"]);
        assert_eq!(copper_stack(2), ["F.Cu", "B.Cu"]);
    }

    #[test]
    fn a_banded_fill_agrees_with_the_plain_point_test() {
        let (zones, _) = planes();
        let piece = &zone_pieces(&zones[2])[0];
        let fill = Fill::new("+3V3", piece);
        for x in 0..60 {
            for y in 0..40 {
                let point = (x as f64 * 0.5 + 0.01, y as f64 * 0.5 + 0.01);
                assert_eq!(
                    fill.contains(point),
                    inside(point, &piece.edges),
                    "{point:?}"
                );
            }
        }
    }

    #[test]
    fn a_track_over_a_solid_plane_has_nothing_to_report() {
        let (_, planes) = planes();
        let tracks = vec![segment("USB_DP", "F.Cu", (1.0, 10.0), (29.0, 10.0))];
        let nets = ["USB_DP".to_string()].into_iter().collect();
        let found = audit(&tracks, &nets, &stack(), &planes, &[], &[], settings());
        assert!(found.findings.is_empty(), "{:?}", found.findings);
        let over = &found.summary[&("USB_DP".into(), "F.Cu".into(), "In1.Cu".into())];
        assert!((over[&Some("GND".to_string())] - 28.0).abs() < 1e-9);
    }

    #[test]
    fn a_bottom_track_across_the_power_split_and_a_slot_is_reported() {
        let (_, planes) = planes();
        let tracks = vec![segment("USB_DP", "B.Cu", (1.0, 10.0), (29.0, 10.0))];
        let nets = ["USB_DP".to_string()].into_iter().collect();
        let found = audit(&tracks, &nets, &stack(), &planes, &[], &[], settings());
        let gaps = found
            .findings
            .iter()
            .filter(|finding| finding.kind == Kind::OverGap)
            .collect::<Vec<_>>();
        assert_eq!(gaps.len(), 2, "{:?}", found.findings);
        // The split: about 0.5 mm wide, between +5V and +3V3, near x 10..10.5.
        let split = gaps
            .iter()
            .find(|gap| gap.before.as_deref() == Some("+5V"))
            .expect("the split");
        assert_eq!(split.after.as_deref(), Some("+3V3"));
        assert!((split.length - 0.5).abs() <= 0.1, "{split:?}");
        assert!((split.from.0 - 10.0).abs() <= 0.06 && (split.to.0 - 10.5).abs() <= 0.06);
        assert!(split.description().contains("split between +5V and +3V3"));
        // The slot: 1 mm, +3V3 both sides.
        let slot = gaps
            .iter()
            .find(|gap| gap.before.as_deref() == Some("+3V3"))
            .expect("the slot");
        assert!((slot.length - 1.0).abs() <= 0.1);
        assert!(slot.description().contains("gap in +3V3"));
    }

    #[test]
    fn a_change_of_reference_with_no_gap_between_is_reported() {
        // Two islands whose fills abut at x = 10.
        let zones = vec![
            zone(
                "+5V",
                "In2.Cu",
                rect(0.0, 0.0, 10.0, 20.0),
                vec![vec![rect(0.0, 0.0, 10.0, 20.0)]],
            ),
            zone(
                "+3V3",
                "In2.Cu",
                rect(10.0, 0.0, 30.0, 20.0),
                vec![vec![rect(10.0, 0.0, 30.0, 20.0)]],
            ),
        ];
        let planes = Planes::from_zones(&zones, None);
        let tracks = vec![
            segment("CLK", "B.Cu", (2.0, 10.0), (10.0, 10.0)),
            segment("CLK", "B.Cu", (10.0, 10.0), (20.0, 10.0)),
        ];
        let nets = ["CLK".to_string()].into_iter().collect();
        let found = audit(&tracks, &nets, &stack(), &planes, &[], &[], settings());
        assert_eq!(found.findings.len(), 1, "{:?}", found.findings);
        let change = &found.findings[0];
        assert_eq!(change.kind, Kind::ReferenceChange);
        assert!((change.from.0 - 10.0).abs() <= 0.1, "{change:?}");
        assert_eq!(change.before.as_deref(), Some("+5V"));
        assert_eq!(change.after.as_deref(), Some("+3V3"));
    }

    #[test]
    fn a_via_from_a_ground_referenced_layer_to_a_power_referenced_one_is_reported() {
        // In2's +5V has its clearance hole round the via, so the B.Cu track
        // starts over a gap.
        let (mut zones, _) = planes();
        zones[1].fill[0].1[0].push(rect(4.6, 9.6, 5.4, 10.4));
        let planes = Planes::from_zones(&zones, None);
        // F.Cu over In1 GND, through a via to B.Cu over In2 +5V.
        let tracks = vec![
            segment("USB_DP", "F.Cu", (2.0, 10.0), (5.0, 10.0)),
            segment("USB_DP", "B.Cu", (5.0, 10.0), (8.0, 10.0)),
        ];
        let nets = ["USB_DP".to_string()].into_iter().collect();
        let vias = [((5.0, 10.0), 0.3, "USB_DP".to_string())];
        let holes = [((5.0, 10.0), 0.9)];
        let found = audit(&tracks, &nets, &stack(), &planes, &holes, &vias, settings());
        assert_eq!(found.findings.len(), 1, "{:?}", found.findings);
        let change = &found.findings[0];
        assert_eq!(change.reference_layer, "via");
        assert_eq!(change.before.as_deref(), Some("GND"));
        assert_eq!(change.after.as_deref(), Some("+5V"));
    }

    #[test]
    fn a_track_along_a_fill_edge_and_a_gap_in_a_via_hole() {
        let (_, planes) = planes();
        // Along the edge of +5V at x = 10, half on and half off.
        let along = vec![segment("SIG", "B.Cu", (10.0, 2.0), (10.0, 8.0))];
        let nets = ["SIG".to_string()].into_iter().collect();
        let found = audit(&along, &nets, &stack(), &planes, &[], &[], settings());
        // The middle sits on the edge itself, so either kind may be seen;
        // there is trouble either way.
        assert!(!found.findings.is_empty());
        let beside = vec![segment("SIG", "B.Cu", (9.95, 2.0), (9.95, 8.0))];
        let found = audit(&beside, &nets, &stack(), &planes, &[], &[], settings());
        assert_eq!(found.findings.len(), 1, "{:?}", found.findings);
        assert_eq!(found.findings[0].kind, Kind::OnFillEdge);
        // A short gap inside a via's clearance hole is left out.
        let crossing = vec![segment("SIG", "B.Cu", (9.0, 10.0), (11.0, 10.0))];
        let hole = [((10.25, 10.0), 0.9)];
        let found = audit(&crossing, &nets, &stack(), &planes, &hole, &[], settings());
        assert!(
            found.findings.iter().all(|f| f.kind != Kind::OverGap),
            "{:?}",
            found.findings
        );
        assert_eq!(found.at_holes, 1);
    }

    #[test]
    fn a_layer_with_no_plane_is_summarised_not_reported_stretch_by_stretch() {
        let (_, planes) = planes();
        let stack = copper_stack(6);
        // In4's neighbours, In3 and B.Cu, have no fill at all.
        let tracks = vec![segment("SIG", "In4.Cu", (1.0, 1.0), (5.0, 1.0))];
        let nets = ["SIG".to_string()].into_iter().collect();
        let found = audit(&tracks, &nets, &stack, &planes, &[], &[], settings());
        assert!(found.findings.is_empty());
        assert_eq!(found.no_plane.len(), 2);
    }

    #[test]
    fn a_signal_track_through_an_inner_plane_is_listed() {
        let (zones, _) = planes();
        let tracks = vec![
            segment("I2C_SCL", "In2.Cu", (2.0, 5.0), (8.0, 5.0)),
            segment("+5V", "In2.Cu", (2.0, 6.0), (8.0, 6.0)),
            segment("I2C_SCL", "F.Cu", (2.0, 5.0), (8.0, 5.0)),
        ];
        let cuts = tracks_through_planes(&tracks, &zones, &stack(), 0.1);
        assert_eq!(cuts.len(), 1, "{cuts:?}");
        assert_eq!(cuts[0].net, "I2C_SCL");
        assert_eq!(cuts[0].plane_net, "+5V");
        assert!((cuts[0].length - 6.0).abs() < 1e-6);
    }

    #[test]
    fn arcs_are_walked_as_their_flattened_pieces() {
        let points = flatten_arc((0.0, 0.0), (1.0, 1.0), (2.0, 0.0));
        assert_eq!(points.len(), 33);
    }
}
