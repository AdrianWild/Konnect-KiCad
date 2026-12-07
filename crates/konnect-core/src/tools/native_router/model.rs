//! The board as the native router sees it, read from `.kicad_pcb` text: pad
//! copper, existing tracks and vias, drilled holes, the outline and rule
//! areas that keep tracks or vias out.

use crate::tools::autoroute::{distance_to_segment, flatten_arc, segment_to_segment, Point};
use konnect_sexp::geometry::transform_pad;
use konnect_sexp::net::{net_id, net_name};
use konnect_sexp::SexpNode;
use std::collections::{BTreeSet, HashMap};

/// Bit mask of copper layers; bit `i` is copper layer `i` in stack order.
pub(crate) type LayerMask = u64;

/// An axis-aligned box as `(min_x, min_y, max_x, max_y)`.
pub(crate) type BBox = (f64, f64, f64, f64);

/// A convex outline: a box with half sizes `core` in its own frame, grown by
/// `round` on every side. A circle is an empty core grown by its radius, an
/// oval a line grown by half its width, a rectangle a box with no rounding.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Shape {
    pub centre: Point,
    pub rotation_deg: f64,
    pub core: (f64, f64),
    pub round: f64,
}

impl Shape {
    /// A circle of a radius.
    pub(crate) fn circle(centre: Point, radius: f64) -> Self {
        Self {
            centre,
            rotation_deg: 0.0,
            core: (0.0, 0.0),
            round: radius,
        }
    }

    /// A board point in the shape's own frame. KiCad's Y points down and its
    /// angles turn counter-clockwise on screen, the same convention as
    /// `konnect_sexp::geometry::transform_pad`.
    fn local(&self, p: Point) -> Point {
        let (sin, cos) = self.rotation_deg.to_radians().sin_cos();
        let (dx, dy) = (p.0 - self.centre.0, p.1 - self.centre.1);
        (dx * cos - dy * sin, dx * sin + dy * cos)
    }

    /// Distance from a point to the outline; zero or less inside it.
    pub(crate) fn distance(&self, p: Point) -> f64 {
        box_distance(self.local(p), self.core) - self.round
    }

    /// Distance from a segment to the outline; zero or less when it enters.
    pub(crate) fn segment_distance(&self, a: Point, b: Point) -> f64 {
        box_segment_distance(self.local(a), self.local(b), self.core) - self.round
    }

    /// The farthest the outline reaches from its centre.
    pub(crate) fn reach(&self) -> f64 {
        self.core.0.hypot(self.core.1) + self.round
    }

    /// A box that holds the outline.
    pub(crate) fn bbox(&self) -> BBox {
        let reach = self.reach();
        (
            self.centre.0 - reach,
            self.centre.1 - reach,
            self.centre.0 + reach,
            self.centre.1 + reach,
        )
    }

    /// Whether the shape's box sides run along the board axes (rotation a
    /// multiple of 90 degrees).
    pub(crate) fn axis_aligned(&self) -> bool {
        let quarter = self.rotation_deg.rem_euclid(90.0);
        !(1e-6..=90.0 - 1e-6).contains(&quarter)
    }

    /// The half sizes of the whole outline along the board's X and Y axes,
    /// for an axis-aligned shape.
    pub(crate) fn board_half(&self) -> (f64, f64) {
        let half = (self.core.0 + self.round, self.core.1 + self.round);
        let turned = (self.rotation_deg.rem_euclid(180.0) - 90.0).abs() < 1e-6;
        if turned {
            (half.1, half.0)
        } else {
            half
        }
    }
}

/// Distance from a point to an axis-aligned box centred on the origin with
/// half sizes `half`, signed: negative inside (minus the depth to the
/// nearest side).
fn box_distance(p: Point, half: (f64, f64)) -> f64 {
    let qx = p.0.abs() - half.0;
    let qy = p.1.abs() - half.1;
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0)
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

/// One footprint pad's copper.
#[derive(Debug, Clone)]
pub(crate) struct Pad {
    /// `REF.number`, for reports.
    pub label: String,
    /// `None` for a pad on no net, which every net must clear.
    pub net: Option<String>,
    pub shape: Shape,
    /// Copper layers the pad has copper on (empty for a non-plated hole).
    pub layers: LayerMask,
    /// Surface-mount (copper on one side only, no hole).
    pub smd: bool,
    /// The footprint's anchor, used to tell which way is out of a part.
    pub footprint_centre: Point,
    /// The footprint the pad belongs to, as an index into the footprints.
    pub footprint: usize,
}

/// A drilled hole: a plated pad hole or a non-plated (mechanical) one.
#[derive(Debug, Clone)]
pub(crate) struct Hole {
    pub shape: Shape,
    /// Non-plated: KiCad keeps copper the board-edge clearance away from it.
    pub npth: bool,
    pub net: Option<String>,
}

/// A straight piece of existing track copper (arcs are flattened).
#[derive(Debug, Clone)]
pub(crate) struct Track {
    pub start: Point,
    pub end: Point,
    pub width: f64,
    /// Copper layer index.
    pub layer: usize,
    pub net: Option<String>,
}

/// An existing via.
#[derive(Debug, Clone)]
pub(crate) struct Via {
    pub at: Point,
    pub size: f64,
    pub drill: f64,
    /// Copper layers the via has copper on.
    pub layers: LayerMask,
    pub net: Option<String>,
}

/// A rule area (keepout) that keeps tracks and/or vias out of a polygon.
#[derive(Debug, Clone)]
pub(crate) struct Keepout {
    pub layers: LayerMask,
    pub edges: Vec<(Point, Point)>,
    pub bbox: BBox,
    pub no_tracks: bool,
    pub no_vias: bool,
}

impl Keepout {
    /// Whether a point is inside the area's polygon.
    pub(crate) fn contains(&self, p: Point) -> bool {
        crate::tools::autoroute::inside(p, &self.edges)
    }

    /// Distance from a point to the area: zero inside, else to its border.
    pub(crate) fn distance(&self, p: Point) -> f64 {
        if self.contains(p) {
            return 0.0;
        }
        self.edges
            .iter()
            .map(|&(a, b)| distance_to_segment(p, a, b))
            .fold(f64::INFINITY, f64::min)
    }

    /// Distance from a segment to the area: zero when any of it is inside.
    pub(crate) fn segment_distance(&self, a: Point, b: Point) -> f64 {
        if self.contains(a) || self.contains(b) {
            return 0.0;
        }
        self.edges
            .iter()
            .map(|&(c, d)| segment_to_segment(a, b, c, d))
            .fold(f64::INFINITY, f64::min)
    }
}

/// Everything on the board that routing must connect or avoid.
#[derive(Debug, Clone, Default)]
pub(crate) struct Board {
    /// Copper layer names in stack order (`F.Cu` first, `B.Cu` last).
    pub copper: Vec<String>,
    pub pads: Vec<Pad>,
    pub holes: Vec<Hole>,
    pub tracks: Vec<Track>,
    pub vias: Vec<Via>,
    /// Board outline and cutouts as straight edges (arcs flattened).
    pub edges: Vec<(Point, Point)>,
    pub keepouts: Vec<Keepout>,
    /// Nets that own a copper pour; they are left to their pours by default.
    pub pour_nets: BTreeSet<String>,
    /// Footprint references, indexed by `Pad::footprint`.
    pub references: Vec<String>,
}

impl Board {
    /// The copper layer index of a layer name, if it is a copper layer here.
    pub(crate) fn layer_index(&self, name: &str) -> Option<usize> {
        self.copper.iter().position(|layer| layer == name)
    }

    /// The mask of every copper layer.
    pub(crate) fn all_layers(&self) -> LayerMask {
        if self.copper.len() >= 64 {
            LayerMask::MAX
        } else {
            (1 << self.copper.len()) - 1
        }
    }

    /// Turn a list of layer names (with KiCad's `*.Cu` and `F&B.Cu`
    /// wildcards) into a mask of copper layers.
    pub(crate) fn mask_of<'a>(&self, names: impl IntoIterator<Item = &'a str>) -> LayerMask {
        let mut mask = 0;
        for name in names {
            match name {
                "*.Cu" => mask |= self.all_layers(),
                "F&B.Cu" => {
                    mask |= 1;
                    mask |= 1 << (self.copper.len().max(1) - 1);
                }
                _ => {
                    if let Some(index) = self.layer_index(name) {
                        mask |= 1 << index;
                    }
                }
            }
        }
        mask
    }

    /// Box around the outline, or around the pads when there is no outline.
    pub(crate) fn extent(&self) -> Option<BBox> {
        let mut points: Vec<Point> = self.edges.iter().flat_map(|&(a, b)| [a, b]).collect();
        if points.is_empty() {
            for pad in &self.pads {
                let b = pad.shape.bbox();
                points.push((b.0, b.1));
                points.push((b.2, b.3));
            }
        }
        if points.is_empty() {
            return None;
        }
        Some(points.iter().fold(
            (
                f64::INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
            ),
            |b, p| (b.0.min(p.0), b.1.min(p.1), b.2.max(p.0), b.3.max(p.1)),
        ))
    }

    /// Whether a point lies on the board: inside the outline and outside
    /// every cutout. A board with no outline has no outside.
    pub(crate) fn on_board(&self, p: Point) -> bool {
        self.edges.is_empty() || crate::tools::autoroute::inside(p, &self.edges)
    }
}

/// Position of a copper layer name in the stack: `F.Cu`, `In1.Cu`, ...,
/// `B.Cu`.
fn copper_rank(name: &str) -> Option<u32> {
    match name {
        "F.Cu" => Some(0),
        "B.Cu" => Some(u32::MAX),
        _ => name.strip_prefix("In")?.strip_suffix(".Cu")?.parse().ok(),
    }
}

/// The `(x y)` of a child node such as `(start x y)`.
fn xy(node: &SexpNode, tag: &str) -> Option<Point> {
    let found = node.find(tag)?;
    Some((found.get_f64(1)?, found.get_f64(2)?))
}

/// The string atoms after the head of a child list, e.g. a `(layers ...)`.
fn strings<'a>(node: &'a SexpNode, tag: &str) -> Vec<&'a str> {
    node.find(tag)
        .and_then(SexpNode::children)
        .map(|children| {
            children
                .iter()
                .skip(1)
                .filter_map(SexpNode::as_str)
                .collect()
        })
        .unwrap_or_default()
}

/// Resolve an item's net to a name, for both KiCad 10's `(net "name")` and
/// the older `(net 3)` with a top-level table. The empty name is no net.
fn item_net(item: &SexpNode, table: &HashMap<String, String>) -> Option<String> {
    let node = item.find("net")?;
    let name = match net_name(node) {
        Some(name) => name.to_string(),
        None => table.get(net_id(node)?)?.clone(),
    };
    (!name.is_empty()).then_some(name)
}

/// The polygon edges of a zone's first outline, arcs flattened.
fn zone_edges(zone: &SexpNode) -> Vec<(Point, Point)> {
    let Some(pts) = zone.find("polygon").and_then(|p| p.find("pts")) else {
        return Vec::new();
    };
    let mut points = Vec::new();
    for child in pts.children().unwrap_or(&[]).iter().skip(1) {
        match child.head() {
            Some("xy") => {
                if let (Some(x), Some(y)) = (child.get_f64(1), child.get_f64(2)) {
                    points.push((x, y));
                }
            }
            Some("arc") => {
                if let (Some(a), Some(m), Some(b)) =
                    (xy(child, "start"), xy(child, "mid"), xy(child, "end"))
                {
                    points.extend(flatten_arc(a, m, b));
                }
            }
            _ => {}
        }
    }
    (0..points.len())
        .map(|i| (points[i], points[(i + 1) % points.len()]))
        .collect()
}

/// Edge.Cuts graphics of one node list (board or footprint), mapped to board
/// coordinates by `place`.
fn outline_edges(
    items: &[SexpNode],
    prefix: &str,
    place: &dyn Fn(Point) -> Point,
    edges: &mut Vec<(Point, Point)>,
) {
    for item in items {
        let Some(head) = item.head() else { continue };
        let Some(kind) = head.strip_prefix(prefix) else {
            continue;
        };
        if item
            .find("layer")
            .and_then(|l| l.get(1))
            .and_then(SexpNode::as_str)
            != Some("Edge.Cuts")
        {
            continue;
        }
        let mut polyline = |points: Vec<Point>, closed: bool| {
            let points: Vec<Point> = points.into_iter().map(place).collect();
            for pair in points.windows(2) {
                edges.push((pair[0], pair[1]));
            }
            if closed && points.len() > 2 {
                edges.push((points[points.len() - 1], points[0]));
            }
        };
        match kind {
            "line" => {
                if let (Some(a), Some(b)) = (xy(item, "start"), xy(item, "end")) {
                    polyline(vec![a, b], false);
                }
            }
            "rect" => {
                if let (Some(a), Some(b)) = (xy(item, "start"), xy(item, "end")) {
                    polyline(vec![a, (b.0, a.1), b, (a.0, b.1)], true);
                }
            }
            "circle" => {
                if let (Some(c), Some(e)) = (xy(item, "center"), xy(item, "end")) {
                    let r = (e.0 - c.0).hypot(e.1 - c.1);
                    let points = (0..64)
                        .map(|i| {
                            let t = std::f64::consts::TAU * i as f64 / 64.0;
                            (c.0 + r * t.cos(), c.1 + r * t.sin())
                        })
                        .collect();
                    polyline(points, true);
                }
            }
            "arc" => {
                if let (Some(a), Some(m), Some(b)) =
                    (xy(item, "start"), xy(item, "mid"), xy(item, "end"))
                {
                    polyline(flatten_arc(a, m, b), false);
                }
            }
            "poly" => {
                if let Some(pts) = item.find("pts") {
                    let points = pts
                        .find_all("xy")
                        .iter()
                        .filter_map(|p| Some((p.get_f64(1)?, p.get_f64(2)?)))
                        .collect();
                    polyline(points, true);
                }
            }
            _ => {}
        }
    }
}

/// The pad's outline in its own frame as `(core, round, offset)`; `offset`
/// moves the outline's centre away from the pad position (drill offset, or the
/// middle of a custom pad's primitives).
fn pad_outline(pad: &SexpNode) -> Option<((f64, f64), f64, Point)> {
    let size = pad.find("size")?;
    let (w, h) = (size.get_f64(1)?, size.get_f64(2).or(size.get_f64(1))?);
    let half = (w / 2.0, h / 2.0);
    let shorter = half.0.min(half.1);
    let offset = pad
        .find("drill")
        .and_then(|drill| xy(drill, "offset"))
        .unwrap_or((0.0, 0.0));
    let shape = pad.get(3).and_then(SexpNode::as_str).unwrap_or("rect");
    Some(match shape {
        "circle" => ((0.0, 0.0), half.0, offset),
        "oval" => ((half.0 - shorter, half.1 - shorter), shorter, offset),
        "roundrect" => {
            let ratio = pad
                .find_f64("roundrect_rratio")
                .unwrap_or(0.25)
                .clamp(0.0, 0.5);
            let round = ratio * 2.0 * shorter;
            ((half.0 - round, half.1 - round), round, offset)
        }
        "trapezoid" => {
            let delta = xy(pad, "rect_delta").unwrap_or((0.0, 0.0));
            (
                (half.0 + delta.1.abs() / 4.0, half.1 + delta.0.abs() / 4.0),
                0.0,
                offset,
            )
        }
        "custom" => {
            // Conservative: the box holding the anchor and every primitive.
            let mut b = (-half.0, -half.1, half.0, half.1);
            let mut grow = |p: Point, r: f64| {
                b = (
                    b.0.min(p.0 - r),
                    b.1.min(p.1 - r),
                    b.2.max(p.0 + r),
                    b.3.max(p.1 + r),
                );
            };
            if let Some(primitives) = pad.find("primitives") {
                for primitive in primitives.children().unwrap_or(&[]).iter().skip(1) {
                    let r = primitive.find_f64("width").unwrap_or(0.0) / 2.0;
                    for tag in ["start", "end", "mid", "center"] {
                        if let Some(p) = xy(primitive, tag) {
                            grow(p, r);
                        }
                    }
                    if let (Some(c), Some(e)) = (xy(primitive, "center"), xy(primitive, "end")) {
                        let radius = (e.0 - c.0).hypot(e.1 - c.1);
                        grow(c, radius + r);
                    }
                    if let Some(pts) = primitive.find("pts") {
                        for p in pts.find_all("xy") {
                            if let (Some(x), Some(y)) = (p.get_f64(1), p.get_f64(2)) {
                                grow((x, y), r);
                            }
                        }
                    }
                }
            }
            (
                ((b.2 - b.0) / 2.0, (b.3 - b.1) / 2.0),
                0.0,
                (offset.0 + (b.0 + b.2) / 2.0, offset.1 + (b.1 + b.3) / 2.0),
            )
        }
        _ => (half, 0.0, offset),
    })
}

/// The hole of a pad in its own frame as `(core, round)`: `(drill d)` is
/// round, `(drill oval w h)` a slot.
fn pad_drill(pad: &SexpNode) -> Option<((f64, f64), f64)> {
    let drill = pad.find("drill")?;
    let children = drill.children()?;
    let numbers: Vec<f64> = children
        .iter()
        .skip(1)
        .filter_map(|c| c.as_str()?.parse::<f64>().ok())
        .collect();
    let oval = children.iter().any(|c| c.as_str() == Some("oval"));
    let (w, h) = match (numbers.first(), numbers.get(1)) {
        (Some(&w), Some(&h)) if oval => (w, h),
        (Some(&d), _) => (d, d),
        _ => return None,
    };
    if w <= 0.0 {
        return None;
    }
    let r = w.min(h) / 2.0;
    Some(((w / 2.0 - r, h / 2.0 - r), r))
}

/// Read the board model from the text of a `.kicad_pcb` file.
pub(crate) fn read_board(text: &str) -> Result<Board, String> {
    let tree = konnect_sexp::parse_sexp(text).map_err(|e| format!("cannot parse board: {e}"))?;
    if tree.head() != Some("kicad_pcb") {
        return Err("not a .kicad_pcb file".into());
    }
    let mut board = Board::default();

    let mut copper: Vec<(u32, String)> = tree
        .find("layers")
        .and_then(SexpNode::children)
        .unwrap_or(&[])
        .iter()
        .filter_map(|layer| {
            let name = layer.get(1)?.as_str()?;
            Some((copper_rank(name)?, name.to_string()))
        })
        .collect();
    copper.sort();
    board.copper = copper.into_iter().map(|(_, name)| name).collect();
    if board.copper.is_empty() {
        return Err("the board has no copper layers".into());
    }

    let table: HashMap<String, String> = tree
        .find_all("net")
        .into_iter()
        .filter_map(|n| Some((net_id(n)?.to_string(), net_name(n)?.to_string())))
        .collect();

    let identity = |p: Point| p;
    outline_edges(
        tree.children().unwrap_or(&[]),
        "gr_",
        &identity,
        &mut board.edges,
    );

    for footprint in tree.find_all("footprint") {
        let Some(at) = footprint.find("at") else {
            continue;
        };
        let (fx, fy) = (at.get_f64(1).unwrap_or(0.0), at.get_f64(2).unwrap_or(0.0));
        let frot = at.get_f64(3).unwrap_or(0.0);
        let reference = footprint
            .find_all("property")
            .into_iter()
            .find(|p| p.get(1).and_then(SexpNode::as_str) == Some("Reference"))
            .and_then(|p| p.get(2)?.as_str().map(str::to_string))
            .or_else(|| {
                footprint
                    .find_all("fp_text")
                    .into_iter()
                    .find(|t| t.get(1).and_then(SexpNode::as_str) == Some("reference"))
                    .and_then(|t| t.get(2)?.as_str().map(str::to_string))
            })
            .unwrap_or_else(|| "?".into());
        let footprint_index = board.references.len();
        board.references.push(reference.clone());
        let place = move |p: Point| transform_pad(p.0, p.1, fx, fy, frot);
        outline_edges(
            footprint.children().unwrap_or(&[]),
            "fp_",
            &place,
            &mut board.edges,
        );

        for pad in footprint.find_all("pad") {
            let number = pad.get(1).and_then(SexpNode::as_str).unwrap_or("");
            let kind = pad.get(2).and_then(SexpNode::as_str).unwrap_or("smd");
            let Some(pad_at) = pad.find("at") else {
                continue;
            };
            let (px, py) = (
                pad_at.get_f64(1).unwrap_or(0.0),
                pad_at.get_f64(2).unwrap_or(0.0),
            );
            let angle = pad_at.get_f64(3).unwrap_or(0.0);
            let position = transform_pad(px, py, fx, fy, frot);
            let net = item_net(pad, &table);
            let Some((core, round, offset)) = pad_outline(pad) else {
                continue;
            };
            // The offset turns with the pad.
            let moved = transform_pad(offset.0, offset.1, 0.0, 0.0, angle);
            let shape = Shape {
                centre: (position.0 + moved.0, position.1 + moved.1),
                rotation_deg: angle,
                core: (core.0.max(0.0), core.1.max(0.0)),
                round: round.max(0.0),
            };
            let npth = kind == "np_thru_hole";
            let layers = if npth {
                0
            } else {
                board.mask_of(strings(pad, "layers"))
            };
            if matches!(kind, "thru_hole" | "np_thru_hole") {
                if let Some((hole_core, hole_round)) = pad_drill(pad) {
                    let mut hole = Shape {
                        centre: position,
                        rotation_deg: angle,
                        core: hole_core,
                        round: hole_round,
                    };
                    if npth {
                        // Conservative: a non-plated pad larger than its
                        // drill is treated as a hole of the pad's size.
                        if shape.reach() > hole.reach() {
                            hole = shape;
                        }
                    }
                    board.holes.push(Hole {
                        shape: hole,
                        npth,
                        net: net.clone(),
                    });
                }
            }
            if npth {
                continue;
            }
            board.pads.push(Pad {
                label: format!("{reference}.{number}"),
                net,
                shape,
                layers,
                smd: matches!(kind, "smd" | "connect"),
                footprint_centre: (fx, fy),
                footprint: footprint_index,
            });
        }

        for zone in footprint.find_all("zone") {
            read_zone(zone, &board.clone_layers(), &table, &mut board);
        }
    }

    for track in konnect_sexp::board::tracks(&tree).items {
        if let Some(layer) = board.layer_index(&track.layer) {
            board.tracks.push(Track {
                start: (track.x1, track.y1),
                end: (track.x2, track.y2),
                width: track.width,
                layer,
                net: track.net,
            });
        }
    }
    for arc in tree.find_all("arc") {
        let (Some(a), Some(m), Some(b)) = (xy(arc, "start"), xy(arc, "mid"), xy(arc, "end")) else {
            continue;
        };
        let Some(layer) = arc.find_str("layer").and_then(|l| board.layer_index(l)) else {
            continue;
        };
        let width = arc.find_f64("width").unwrap_or(0.2);
        let net = item_net(arc, &table);
        for pair in flatten_arc(a, m, b).windows(2) {
            board.tracks.push(Track {
                start: pair[0],
                end: pair[1],
                width,
                layer,
                net: net.clone(),
            });
        }
    }
    for via in konnect_sexp::board::vias(&tree).items {
        // A through via names only its end layers; it has copper on every
        // layer between them.
        let ends: Vec<usize> = via
            .layers
            .iter()
            .filter_map(|l| board.layer_index(l))
            .collect();
        let layers = match (ends.iter().min(), ends.iter().max()) {
            (Some(&low), Some(&high)) => (low..=high).fold(0, |m, i| m | (1 << i)),
            _ => board.all_layers(),
        };
        board.vias.push(Via {
            at: (via.x, via.y),
            size: via.size,
            drill: via.drill,
            layers,
            net: via.net,
        });
    }
    for zone in tree.find_all("zone") {
        read_zone(zone, &board.clone_layers(), &table, &mut board);
    }
    Ok(board)
}

impl Board {
    /// A copy of just the layer table, so a zone can be read while the board
    /// is being filled.
    fn clone_layers(&self) -> Board {
        Board {
            copper: self.copper.clone(),
            ..Board::default()
        }
    }
}

/// Record a zone: a rule area becomes a keepout, a copper pour marks its net
/// as a pour net.
fn read_zone(zone: &SexpNode, layers: &Board, table: &HashMap<String, String>, board: &mut Board) {
    let mut names = strings(zone, "layers");
    if names.is_empty() {
        names = strings(zone, "layer");
    }
    let mask = layers.mask_of(names.iter().copied());
    if let Some(keepout) = zone.find("keepout") {
        let forbids = |tag: &str| keepout.find_str(tag) == Some("not_allowed");
        let (no_tracks, no_vias) = (forbids("tracks"), forbids("vias"));
        let edges = zone_edges(zone);
        if (no_tracks || no_vias) && mask != 0 && edges.len() >= 3 {
            let bbox = edges.iter().fold(
                (
                    f64::INFINITY,
                    f64::INFINITY,
                    f64::NEG_INFINITY,
                    f64::NEG_INFINITY,
                ),
                |b, &(p, _)| (b.0.min(p.0), b.1.min(p.1), b.2.max(p.0), b.3.max(p.1)),
            );
            board.keepouts.push(Keepout {
                layers: mask,
                edges,
                bbox,
                no_tracks,
                no_vias,
            });
        }
        return;
    }
    if let Some(net) = item_net(zone, table) {
        board.pour_nets.insert(net);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounded_box_distances() {
        let pad = Shape {
            centre: (10.0, 10.0),
            rotation_deg: 90.0,
            core: (1.0, 0.0),
            round: 0.5,
        };
        // Turned a quarter, the oval's long axis runs along board Y.
        assert!((pad.distance((10.0, 12.0)) - 0.5).abs() < 1e-9);
        assert!((pad.distance((11.0, 10.0)) - 0.5).abs() < 1e-9);
        assert!(pad.distance((10.0, 10.0)) < 0.0);
        assert_eq!(pad.board_half(), (0.5, 1.5));
        let d = pad.segment_distance((12.0, 8.0), (12.0, 12.0));
        assert!((d - 1.5).abs() < 1e-9);
    }

    #[test]
    fn reads_pads_tracks_outline_and_keepouts() {
        let text = r#"(kicad_pcb (version 20260206)
  (layers (0 "F.Cu" signal) (2 "B.Cu" signal) (25 "Edge.Cuts" user))
  (gr_rect (start 0 0) (end 20 10) (layer "Edge.Cuts"))
  (footprint "R" (layer "F.Cu") (at 5 5 90)
    (property "Reference" "R1")
    (pad "1" smd roundrect (at -1 0 90) (size 1 0.6) (layers "F.Cu" "F.Mask") (roundrect_rratio 0.25) (net "A"))
    (pad "2" thru_hole circle (at 1 0 90) (size 1.2 1.2) (drill 0.6) (layers "*.Cu" "*.Mask") (net "B"))
    (pad "" np_thru_hole circle (at 3 0) (size 1 1) (drill 1) (layers "*.Cu")))
  (segment (start 1 1) (end 4 1) (width 0.2) (layer "B.Cu") (net "A"))
  (via (at 2 2) (size 0.6) (drill 0.3) (layers "F.Cu" "B.Cu") (net "B"))
  (zone (net "GND") (layers "F.Cu") (polygon (pts (xy 0 0) (xy 1 0) (xy 1 1))))
  (zone (layers "B.Cu") (keepout (tracks not_allowed) (vias allowed))
    (polygon (pts (xy 10 0) (xy 12 0) (xy 12 2) (xy 10 2)))))"#;
        let board = read_board(text).unwrap();
        assert_eq!(board.copper, vec!["F.Cu", "B.Cu"]);
        assert_eq!(board.pads.len(), 2);
        // Footprint turned 90: local (-1, 0) lands at (5, 6).
        let first = &board.pads[0];
        assert!((first.shape.centre.0 - 5.0).abs() < 1e-9);
        assert!((first.shape.centre.1 - 6.0).abs() < 1e-9);
        assert_eq!(first.layers, 1);
        assert!(first.smd);
        assert_eq!(board.pads[1].layers, 3);
        assert_eq!(board.holes.len(), 2);
        assert!(board.holes.iter().any(|h| h.npth));
        assert_eq!(board.tracks.len(), 1);
        assert_eq!(board.tracks[0].layer, 1);
        assert_eq!(board.vias[0].layers, 3);
        assert_eq!(board.edges.len(), 4);
        assert!(board.pour_nets.contains("GND"));
        assert_eq!(board.keepouts.len(), 1);
        assert!(board.keepouts[0].no_tracks && !board.keepouts[0].no_vias);
        assert!(board.keepouts[0].contains((11.0, 1.0)));
        assert!(board.on_board((5.0, 5.0)) && !board.on_board((25.0, 5.0)));
    }
}
