//! Differential pairs, routed as coupled pairs before any single net.
//!
//! The pairs and their *legs* (site to site: an IC's or connector's P and N
//! pins, or two AC-coupling capacitors side by side) come from
//! `diff_pair_order`, which finds pairs by name and follows them through
//! series capacitors into channels. Each leg is routed in two stages:
//!
//! 1. Its centre line, as one fat track, by the same A* as single nets but on
//!    a grid whose obstacles are grown for the fat track (half width
//!    [`PairShape::fat_half`]) and, on the via plane, for a whole via pair.
//!    The search only turns by 45 degrees and passes straight through via
//!    pairs, so the lines can be offset cleanly. It starts and ends on a short
//!    straight *launch* out of each site, so the pair leaves its pads the way
//!    the part faces.
//! 2. The centre line is split into P and N ([`super::coupled`]) with short
//!    fan-outs from the pads. P keeps the side its pads are on as the pair
//!    leaves the first site; when the pads at the far site have P on the other
//!    side (a twisted leg) the lines swap at a crossover via pair.
//!
//! The copper is checked exactly before it is kept. A leg that cannot be
//! routed coupled is left to the single-net router, which then routes its two
//! nets like any other, and is reported. Then each pair's and each channel's
//! skew is measured and over the limit the shorter line is lengthened
//! ([`super::pair_tuning`]).

use super::check;
use super::coupled::{cross, split_pair, unit, Join, PairShape};
use super::grid::{self, normalise, CellIndex, Grid, Occupancy};
use super::model::{BBox, Board, Shape};
use super::pair_tuning::{self, LegKind, LineTracks, RoutedLeg};
use super::planner::{self, cell_box, window_around, NewTrack, NewVia, Prepared, Rules, Settings};
use super::search::{CostModel, Search, Window, DIRECTIONS};
use crate::tools::autoroute::{distance_to_segment, segment_to_segment, Point};
use crate::tools::diff_pair_order::{self, NetPad, Outlines};
use konnect_sexp::board::PcbConnectivityIndex;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::time::Instant;

/// Which pairs to route coupled.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PairMode {
    /// Route every net as a single net.
    Off,
    /// Find pairs by net name and follow them through series parts.
    Auto,
    /// These pairs, as (P, N).
    Named(Vec<(String, String)>),
}

/// How to route differential pairs.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PairSettings {
    pub mode: PairMode,
    /// Edge-to-edge gap between P and N in mm.
    pub gap: f64,
    /// Edge-to-edge gap between the two vias of a via pair in mm.
    pub via_gap: f64,
    /// Skew (per pair, and per channel end to end) above which the shorter
    /// line is lengthened, in mm.
    pub max_skew: f64,
    /// Width of each line in mm; `None` uses the track width.
    pub width: Option<f64>,
    /// Lay short legs out as a coupled dogleg pair before trying the
    /// search or two direct tracks.
    pub dogleg_short: bool,
    /// Rip up the pair legs in a failed leg's way and retry, as a
    /// transaction.
    pub rip_up: bool,
    /// Via-pair sites shaped by the direction of travel (a capsule across
    /// or along the pair) rather than a disc that fits every direction.
    pub directional_sites: bool,
    /// Leg orders tried in parallel (1 or 2).
    pub orderings: usize,
    /// Keep a coupled leg whose fan-outs at one end break a rule, without
    /// them: the single-net router then connects those pads. Off by
    /// default: on snowCrash it saves two legs but pushes others into
    /// fallback, worsening the worst pair skew (1.0 to 5.6 mm).
    pub open_fan_outs: bool,
    /// After the single-net stage, lengthen lines of channels and pairs
    /// that include a fallback leg, measured on the final copper.
    pub retune: bool,
}

impl PairSettings {
    /// Pairs off.
    pub(crate) fn off() -> Self {
        Self {
            mode: PairMode::Off,
            gap: 0.15,
            via_gap: 0.1,
            max_skew: 0.5,
            width: None,
            dogleg_short: true,
            directional_sites: true,
            rip_up: false,
            orderings: 1,
            open_fan_outs: false,
            retune: true,
        }
    }
}

/// One end of a leg: the P and N pads (indices into the board's pads) and
/// the way the pair leaves the site, when the parts say so.
#[derive(Debug, Clone)]
pub(crate) struct LegEnd {
    pub p_pad: usize,
    pub n_pad: usize,
    pub exit: Option<Point>,
    /// `REF.pad` of the P and N pads.
    pub pins: [String; 2],
}

impl LegEnd {
    /// Halfway between the P and N pads.
    fn middle(&self, board: &Board) -> Point {
        let (p, n) = (
            board.pads[self.p_pad].shape.centre,
            board.pads[self.n_pad].shape.centre,
        );
        ((p.0 + n.0) / 2.0, (p.1 + n.1) / 2.0)
    }

    /// From the N pad to the P pad.
    fn across(&self, board: &Board) -> Point {
        let (p, n) = (
            board.pads[self.p_pad].shape.centre,
            board.pads[self.n_pad].shape.centre,
        );
        (p.0 - n.0, p.1 - n.1)
    }
}

/// One leg of a pair, from one site to the next.
#[derive(Debug, Clone)]
pub(crate) struct PairLeg {
    /// Index into the plan's pairs.
    pub pair: usize,
    pub p_net: String,
    pub n_net: String,
    pub from: LegEnd,
    pub to: LegEnd,
    /// `diff_pair_order`'s verdict: P and N swap sides between the two
    /// sites, judged by the way the parts face.
    pub twisted: bool,
}

/// The pairs to route and their legs.
#[derive(Debug, Clone, Default)]
pub(crate) struct PairPlan {
    /// Every pair found, as (P, N).
    pub pairs: Vec<(String, String)>,
    pub legs: Vec<PairLeg>,
    /// Pairs joined end to end through series parts, in chain order, each
    /// with whether its P line is the channel's N line.
    pub channels: Vec<Vec<(usize, bool)>>,
}

/// The way a pair leaves a site whose P and N pads are on two different
/// two-pad parts (series capacitors side by side): along the parts' axes,
/// out of each part at the pad on the pair's net.
fn series_exit(pads: &[NetPad], keys: [(&str, &str); 2]) -> Option<Point> {
    let mut sum = (0.0, 0.0);
    for (reference, number) in keys {
        let part: Vec<&NetPad> = pads.iter().filter(|p| p.reference == reference).collect();
        let [first, second] = part.as_slice() else {
            return None;
        };
        let (near, far) = if first.number == number {
            (first, second)
        } else {
            (second, first)
        };
        let axis = unit((
            near.position.0 - far.position.0,
            near.position.1 - far.position.1,
        ))?;
        sum = (sum.0 + axis.0, sum.1 + axis.1);
    }
    unit(sum)
}

/// Find the pairs and legs to route coupled: every leg whose two nets are
/// both being routed.
pub(crate) fn plan_pairs(
    text: &str,
    board: &Board,
    settings: &Settings,
) -> Result<PairPlan, String> {
    let explicit = match &settings.pairs.mode {
        PairMode::Off => return Ok(PairPlan::default()),
        PairMode::Auto => None,
        PairMode::Named(list) => Some(list.clone()),
    };
    let tree = konnect_sexp::parse_sexp(text).map_err(|e| format!("cannot parse board: {e}"))?;
    let index = PcbConnectivityIndex::build(&tree);
    let pads = diff_pair_order::net_pads(&index);
    let outlines = konnect_sexp::board::footprint_courtyards(&tree)
        .items
        .into_iter()
        .filter_map(|courtyard| Some((courtyard.reference?, courtyard.bbox)))
        .collect::<Outlines>();
    let report = diff_pair_order::check(&pads, &outlines, explicit);
    let pairs: Vec<(String, String)> = report
        .pairs
        .iter()
        .map(|pair| {
            (
                pair["p"].as_str().unwrap_or_default().to_string(),
                pair["n"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    let channels = diff_pair_order::channels_of(pairs.len(), &report.links);
    // Board pads by `REF.pad` and net.
    let pad_index: HashMap<(&str, &str), usize> = board
        .pads
        .iter()
        .enumerate()
        .filter_map(|(i, pad)| Some(((pad.label.as_str(), pad.net.as_deref()?), i)))
        .collect();
    let mut legs = Vec::new();
    for leg in &report.legs {
        if !settings.nets.contains(&leg.p_net) || !settings.nets.contains(&leg.n_net) {
            continue;
        }
        let end = |keys: &[(String, String); 2], pins: &[String; 2]| -> Option<LegEnd> {
            let p_pad = *pad_index.get(&(pins[0].as_str(), leg.p_net.as_str()))?;
            let n_pad = *pad_index.get(&(pins[1].as_str(), leg.n_net.as_str()))?;
            let exit = if keys[0].0 == keys[1].0 {
                let part: Vec<&NetPad> = pads.iter().filter(|p| p.reference == keys[0].0).collect();
                let find = |number: &str, net: &str| {
                    part.iter()
                        .copied()
                        .find(|p| p.number == number && p.net == net)
                };
                let (p, n) = (find(&keys[0].1, &leg.p_net)?, find(&keys[1].1, &leg.n_net)?);
                diff_pair_order::exit_direction(outlines.get(&keys[0].0), &part, p, n)
            } else {
                series_exit(
                    &pads,
                    [
                        (keys[0].0.as_str(), keys[0].1.as_str()),
                        (keys[1].0.as_str(), keys[1].1.as_str()),
                    ],
                )
            };
            Some(LegEnd {
                p_pad,
                n_pad,
                exit,
                pins: pins.clone(),
            })
        };
        let (Some(from), Some(to)) = (end(&leg.from, &leg.from_pins), end(&leg.to, &leg.to_pins))
        else {
            continue;
        };
        let twisted = report.twisted.iter().any(|t| {
            t["from"]["p_pin"].as_str() == Some(&leg.from_pins[0])
                && t["to"]["p_pin"].as_str() == Some(&leg.to_pins[0])
        });
        legs.push(PairLeg {
            pair: leg.pair,
            p_net: leg.p_net.clone(),
            n_net: leg.n_net.clone(),
            from,
            to,
            twisted,
        });
    }
    Ok(PairPlan {
        pairs,
        legs,
        channels,
    })
}

/// The pair shape for the board's rules and the pair settings.
pub(crate) fn pair_shape(rules: &Rules, pairs: &PairSettings) -> PairShape {
    // Two vias of different nets: copper clearance (or the pair's via gap)
    // between them, and hole to hole.
    let via_pitch = (rules.via_size + pairs.via_gap.max(rules.clearance))
        .max(rules.via_drill + rules.hole_to_hole);
    PairShape {
        track: pairs.width.unwrap_or(rules.track),
        gap: pairs.gap.max(rules.clearance),
        via_size: rules.via_size,
        via_pitch,
        clearance: rules.clearance,
    }
}

/// The index into [`DIRECTIONS`] closest to a vector.
fn nearest_direction(v: Point) -> u8 {
    (0..8u8)
        .max_by(|&a, &b| {
            let score = |d: u8| {
                let (dx, dy) = DIRECTIONS[d as usize];
                (v.0 * dx as f64 + v.1 * dy as f64) / (dx as f64).hypot(dy as f64)
            };
            score(a).total_cmp(&score(b))
        })
        .expect("eight directions")
}

/// The opposite of one of the 8 directions.
fn opposite(direction: u8) -> u8 {
    let (dx, dy) = DIRECTIONS[direction as usize];
    DIRECTIONS
        .iter()
        .position(|&(x, y)| x == -dx && y == -dy)
        .expect("every direction has an opposite") as u8
}

/// A grid direction as a unit vector.
fn direction_vector(direction: u8) -> Point {
    let (dx, dy) = DIRECTIONS[direction as usize];
    unit((dx as f64, dy as f64)).expect("non-zero")
}

/// A straight launch out of a site: the grid cells along the way out, from
/// the first one a fat track may use, outwards.
#[derive(Debug, Clone)]
struct Launch {
    plane: usize,
    direction: u8,
    cells: Vec<CellIndex>,
}

/// How far out of a site to look for room to launch, and how long a launch
/// is, in mm.
const LAUNCH_SEARCH_MM: f64 = 3.0;
const LAUNCH_LENGTH_MM: f64 = 1.2;
/// How long the centre line runs straight out of a launch before it may
/// turn, in mm.
const END_STRAIGHT_MM: f64 = 0.4;
/// Legs shorter than this (site to site, mm) are first tried as two direct
/// tracks, pad to pad: too short to be worth coupling.
const DIRECT_SPAN_MM: f64 = 2.5;

/// The launch from `middle` along `direction` on `plane`: the first free
/// cell out of the site and the free cells after it, up to
/// [`LAUNCH_LENGTH_MM`].
fn launch(
    grid: &Grid,
    occupancy: &Occupancy,
    plane: usize,
    middle: Point,
    direction: u8,
    min_distance: f64,
) -> Option<Launch> {
    let (dx, dy) = DIRECTIONS[direction as usize];
    let (x0, y0) = grid.nearest(middle)?;
    let cell_length = grid.step * (dx as f64).hypot(dy as f64);
    let search = ((LAUNCH_SEARCH_MM + min_distance) / cell_length).ceil() as i64;
    let keep = (LAUNCH_LENGTH_MM / cell_length).ceil() as usize;
    let out = direction_vector(direction);
    let mut cells = Vec::new();
    // The shortest free stretch worth starting from: the straight run the
    // pair needs before it may turn, and a little more.
    let enough = (((END_STRAIGHT_MM + 0.2) / cell_length).ceil() as usize).min(keep);
    let mut best: Vec<CellIndex> = Vec::new();
    for j in 0..search + keep as i64 {
        let (x, y) = (x0 as i64 + j * dx as i64, y0 as i64 + j * dy as i64);
        if x < 0 || y < 0 || x as usize >= grid.nx || y as usize >= grid.ny {
            break;
        }
        let at = grid.centre(x as usize, y as usize);
        if (at.0 - middle.0) * out.0 + (at.1 - middle.1) * out.1 < min_distance {
            continue;
        }
        let cell = grid.index(plane, x as usize, y as usize);
        if occupancy.fixed[cell as usize] == 0 {
            cells.push(cell);
            if cells.len() >= keep {
                break;
            }
        } else if cells.len() >= enough {
            break;
        } else if j >= search {
            // Only a pocket too short to start coupling in: keep it if
            // nothing better lies further out.
            break;
        } else {
            // A pocket between parts too short for the pair to leave from
            // (the fan-outs run on through it): look further out.
            if cells.len() > best.len() {
                best = std::mem::take(&mut cells);
            }
            cells.clear();
        }
    }
    if cells.len() < best.len() {
        cells = best;
    }
    (!cells.is_empty()).then_some(Launch {
        plane,
        direction,
        cells,
    })
}

/// How far out of a site the pair's lines may start: past the far edge of
/// both pads along the way out, plus room for each fan-out to turn in at 45
/// degrees from its pad's lane to its line after clearing the pad row.
fn launch_distance(board: &Board, end: &LegEnd, direction: u8, shape: &PairShape) -> f64 {
    let out = direction_vector(direction);
    let middle = end.middle(board);
    [end.p_pad, end.n_pad]
        .iter()
        .map(|&i| {
            let pad = &board.pads[i];
            let offset = (pad.shape.centre.0 - middle.0, pad.shape.centre.1 - middle.1);
            let along = offset.0 * out.0 + offset.1 * out.1;
            let half = if pad.shape.axis_aligned() {
                let (hx, hy) = pad.shape.board_half();
                out.0.abs() * hx + out.1.abs() * hy
            } else {
                pad.shape.reach()
            };
            let lateral = cross(out, offset).abs();
            along
                + half
                + shape.clearance
                + shape.track / 2.0
                + (lateral - shape.half_pitch()).abs()
        })
        .fold(0.0, f64::max)
}

/// The kinds of via site a pair can drop through.
const SIDE_BY_SIDE: usize = 0;
const CROSSOVER: usize = 1;

/// The unit direction of a direction class (see `grid::DIRECTION_CLASS`).
fn class_direction(class: usize) -> Point {
    use std::f64::consts::FRAC_1_SQRT_2 as R;
    match class {
        0 => (1.0, 0.0),
        1 => (0.0, 1.0),
        2 => (R, R),
        _ => (R, -R),
    }
}

/// Where a via pair's copper and drills lie, for one kind and one direction
/// of travel: around a segment through the site's centre along `axis`.
/// A side-by-side pair has its two vias across the travel; a crossover has
/// them in line, with the lines swinging out round them, all within
/// `copper_radius` of the segment.
#[derive(Debug, Clone, Copy)]
struct ViaSite {
    axis: Point,
    copper_half: f64,
    copper_radius: f64,
    drill_half: f64,
    drill_radius: f64,
}

/// The eight via sites: side by side, then crossover, each for the four
/// direction classes, indexed by `grid::direction_plane`.
///
/// With `directional` false every site is a disc round its centre that
/// holds all of its copper whatever the direction (the pair stage's first
/// version), kept for comparison.
fn via_sites(shape: &PairShape, drill: f64, directional: bool) -> [ViaSite; 8] {
    let a = shape.via_pitch / 2.0;
    let w = shape.via_keep();
    std::array::from_fn(|k| {
        let d = class_direction(k % 4);
        match (directional, k / 4 == SIDE_BY_SIDE) {
            (true, true) => ViaSite {
                axis: (-d.1, d.0),
                copper_half: a,
                copper_radius: shape.via_size / 2.0,
                drill_half: a,
                drill_radius: drill / 2.0,
            },
            (true, false) => ViaSite {
                axis: d,
                copper_half: a + w,
                copper_radius: w + shape.track / 2.0,
                drill_half: a,
                drill_radius: drill / 2.0,
            },
            (false, side_by_side) => ViaSite {
                axis: d,
                copper_half: 0.0,
                copper_radius: if side_by_side {
                    shape.via_pair_reach()
                } else {
                    shape.crossover_reach()
                },
                drill_half: 0.0,
                drill_radius: a + drill / 2.0,
            },
        }
    })
}

/// Grow a box by a margin.
fn grown(b: BBox, margin: f64) -> BBox {
    (b.0 - margin, b.1 - margin, b.2 + margin, b.3 + margin)
}

/// Box of a segment.
fn segment_box(a: Point, b: Point) -> BBox {
    (a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1))
}

/// A grid for the pair's fat centre line: obstacles grown for the fat track
/// on the routing layers, and on eight directional planes, the cells where a
/// via pair of each kind, for each direction of travel, would come too close
/// to something. Routed pair copper is added to it as it is routed.
struct FatMap<'b> {
    prep: Prepared<'b>,
    occupancy: Occupancy,
    fat_half: f64,
    sites: [ViaSite; 8],
    rules: Rules,
}

impl<'b> FatMap<'b> {
    fn new(board: &'b Board, settings: &Settings, shape: &PairShape) -> Result<Self, String> {
        let rules = settings.rules;
        let fat = Settings {
            rules: Rules {
                track: 2.0 * shape.fat_half(),
                ..rules
            },
            nets: BTreeSet::new(),
            orderings: 1,
            escape: planner::EscapeMode::Off,
            pairs: PairSettings::off(),
            ..settings.clone()
        };
        let prep = planner::prepare(board, &fat)?;
        let occupancy = prep.base.clone();
        let mut map = Self {
            prep,
            occupancy,
            fat_half: shape.fat_half(),
            sites: via_sites(shape, rules.via_drill, settings.pairs.directional_sites),
            rules,
        };
        let cells = map.prep.grid.cells();
        // The board's obstacles on each directional plane, a thread each.
        let planes: Vec<Vec<CellIndex>> = std::thread::scope(|scope| {
            let map = &map;
            let handles: Vec<_> = (0..8)
                .map(|k| scope.spawn(move || map.board_sites(board, k)))
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("a site thread panicked"))
                .collect()
        });
        map.occupancy.directional = vec![0; 8 * cells];
        for plane in planes {
            map.occupancy.add_directional(&plane);
        }
        Ok(map)
    }

    /// Append the cells of directional plane `k` whose via site comes
    /// closer than `extra` to something (`distance` from a segment to it):
    /// the site's copper when `drill` is false, else its drills.
    fn cover_site(
        &self,
        k: usize,
        bbox: BBox,
        extra: f64,
        drill: bool,
        distance: impl Fn(Point, Point) -> f64,
        out: &mut Vec<CellIndex>,
    ) {
        let site = &self.sites[k];
        let (half, radius) = if drill {
            (site.drill_half, site.drill_radius)
        } else {
            (site.copper_half, site.copper_radius)
        };
        let (ax, ay) = (site.axis.0 * half, site.axis.1 * half);
        self.prep.grid.cover(
            k,
            grown(bbox, half),
            radius + extra,
            |p| distance((p.0 - ax, p.1 - ay), (p.0 + ax, p.1 + ay)),
            out,
        );
    }

    /// The board's obstacles on directional plane `k`.
    fn board_sites(&self, board: &Board, k: usize) -> Vec<CellIndex> {
        let r = &self.rules;
        let mut out = Vec::new();
        for pad in board.pads.iter().filter(|p| p.layers != 0) {
            self.cover_site(
                k,
                pad.shape.bbox(),
                r.clearance,
                false,
                |a, b| pad.shape.segment_distance(a, b),
                &mut out,
            );
        }
        for hole in &board.holes {
            let copper = if hole.npth {
                r.edge_clearance
            } else {
                r.hole_clearance
            };
            let distance = |a, b| hole.shape.segment_distance(a, b);
            self.cover_site(k, hole.shape.bbox(), copper, false, distance, &mut out);
            self.cover_site(
                k,
                hole.shape.bbox(),
                r.hole_to_hole,
                true,
                distance,
                &mut out,
            );
        }
        for track in &board.tracks {
            let distance = |a, b| segment_to_segment(a, b, track.start, track.end);
            let bbox = segment_box(track.start, track.end);
            self.cover_site(
                k,
                bbox,
                r.clearance + track.width / 2.0,
                false,
                distance,
                &mut out,
            );
        }
        for via in &board.vias {
            let distance = |a, b| distance_to_segment(via.at, a, b);
            let bbox = segment_box(via.at, via.at);
            self.cover_site(
                k,
                bbox,
                r.clearance + via.size / 2.0,
                false,
                distance,
                &mut out,
            );
            self.cover_site(
                k,
                bbox,
                r.hole_to_hole + via.drill / 2.0,
                true,
                distance,
                &mut out,
            );
        }
        for &(a, b) in &board.edges {
            // In pieces of at most a millimetre, so a long edge does not scan
            // its whole box.
            let pieces = ((a.0 - b.0).hypot(a.1 - b.1)).ceil().max(1.0) as usize;
            for piece in 0..pieces {
                let t0 = piece as f64 / pieces as f64;
                let t1 = (piece + 1) as f64 / pieces as f64;
                let p = (a.0 + t0 * (b.0 - a.0), a.1 + t0 * (b.1 - a.1));
                let q = (a.0 + t1 * (b.0 - a.0), a.1 + t1 * (b.1 - a.1));
                let distance = |s, e| segment_to_segment(s, e, p, q);
                self.cover_site(
                    k,
                    segment_box(p, q),
                    r.edge_clearance,
                    false,
                    distance,
                    &mut out,
                );
            }
        }
        for keepout in board.keepouts.iter().filter(|k| k.no_vias) {
            self.cover_site(
                k,
                keepout.bbox,
                0.0,
                false,
                |a, b| keepout.segment_distance(a, b),
                &mut out,
            );
        }
        out
    }

    /// Cells where a fat centre line or a via pair site would come too
    /// close to some copper: on the routing planes, and on the directional
    /// planes.
    fn footprint(
        &self,
        board: &Board,
        tracks: &[NewTrack],
        vias: &[NewVia],
    ) -> (Vec<CellIndex>, Vec<CellIndex>) {
        let grid = &self.prep.grid;
        let c = self.rules.clearance;
        let mut cells = Vec::new();
        let mut sites = Vec::new();
        for track in tracks {
            let half = track.width / 2.0;
            if let Some(plane) = board
                .layer_index(&track.layer)
                .and_then(|layer| self.prep.routing.iter().position(|&l| l == layer))
            {
                grid.cover_segment(
                    plane,
                    track.start,
                    track.end,
                    c + self.fat_half + half,
                    &mut cells,
                );
            }
            let distance = |a, b| segment_to_segment(a, b, track.start, track.end);
            for k in 0..8 {
                self.cover_site(
                    k,
                    segment_box(track.start, track.end),
                    c + half,
                    false,
                    distance,
                    &mut sites,
                );
            }
        }
        for via in vias {
            let dot = Shape::circle(via.at, 0.0);
            let radius = via.size / 2.0;
            for plane in 0..grid.layers {
                grid.cover_shape(plane, &dot, c + self.fat_half + radius, &mut cells);
            }
            let distance = |a, b| distance_to_segment(via.at, a, b);
            let bbox = segment_box(via.at, via.at);
            for k in 0..8 {
                self.cover_site(k, bbox, c + radius, false, distance, &mut sites);
                self.cover_site(
                    k,
                    bbox,
                    self.rules.hole_to_hole + via.drill / 2.0,
                    true,
                    distance,
                    &mut sites,
                );
            }
        }
        normalise(&mut cells);
        normalise(&mut sites);
        (cells, sites)
    }

    /// Cells a launch keeps for itself: where another fat line or via pair
    /// would come too close to a fat line along it.
    fn launch_footprint(&self, launch: &Launch) -> (Vec<CellIndex>, Vec<CellIndex>) {
        let grid = &self.prep.grid;
        let c = self.rules.clearance;
        let (Some(&first), Some(&last)) = (launch.cells.first(), launch.cells.last()) else {
            return (Vec::new(), Vec::new());
        };
        let (a, b) = (grid.centre_of(first), grid.centre_of(last));
        let mut cells = Vec::new();
        grid.cover_segment(launch.plane, a, b, c + 2.0 * self.fat_half, &mut cells);
        let mut sites = Vec::new();
        for k in 0..8 {
            self.cover_site(
                k,
                segment_box(a, b),
                c + self.fat_half,
                false,
                |s, e| segment_to_segment(s, e, a, b),
                &mut sites,
            );
        }
        normalise(&mut cells);
        normalise(&mut sites);
        (cells, sites)
    }

    /// Count (or stop counting) cells on both kinds of plane.
    fn apply(&mut self, cells: &(Vec<CellIndex>, Vec<CellIndex>), add: bool) {
        if add {
            self.occupancy.add_fixed(&cells.0);
            self.occupancy.add_directional(&cells.1);
        } else {
            self.occupancy.remove_fixed(&cells.0);
            self.occupancy.remove_directional(&cells.1);
        }
    }
}

/// Everything the pair stage produced.
pub(crate) struct PairOutcome {
    pub tracks: Vec<NewTrack>,
    pub vias: Vec<NewVia>,
    pub report: Value,
    /// Pairs (indices into the plan's pairs) with a leg left to the
    /// single-net router.
    pub fallback_pairs: Vec<usize>,
}

/// The first routing plane both pads of a site have copper on.
fn site_plane(board: &Board, routing: &[usize], end: &LegEnd) -> Option<usize> {
    let both = board.pads[end.p_pad].layers & board.pads[end.n_pad].layers;
    routing.iter().position(|&layer| both & (1 << layer) != 0)
}

/// The sign of the side P is on, travelling along `direction` past a site:
/// `+1` left, `-1` right, `0` when the pads sit in line with the travel.
fn p_side(direction: Point, across: Point) -> f64 {
    let length = across.0.hypot(across.1).max(1e-12);
    let sine = cross(direction, across) / length;
    if sine.abs() < 0.25 {
        0.0
    } else {
        sine.signum()
    }
}

/// Route one leg's centre line on a fat map and split it into P and N.
#[allow(clippy::too_many_arguments)]
fn route_leg(
    board: &Board,
    shape: &PairShape,
    map: &FatMap,
    search: &mut Search,
    leg: &PairLeg,
    from: &Launch,
    to: &Launch,
    twisted: bool,
) -> Result<RoutedLeg, String> {
    let grid = &map.prep.grid;
    let free = |cells: &[CellIndex]| -> Vec<CellIndex> {
        cells
            .iter()
            .copied()
            .take_while(|&c| map.occupancy.fixed[c as usize] == 0)
            .collect()
    };
    let (from_cells, to_cells) = (free(&from.cells), free(&to.cells));
    if from_cells.is_empty() || to_cells.is_empty() {
        return Err("no room left to launch the pair at one of its ends".into());
    }
    // The route leaves each launch only after running straight along it for
    // `END_STRAIGHT_MM`, so the fan-outs meet straight lines.
    let skip = |cells: &[CellIndex]| {
        let wanted = (END_STRAIGHT_MM / grid.step).ceil() as usize;
        wanted.min(cells.len() - 1)
    };
    let (from_skip, to_skip) = (skip(&from_cells), skip(&to_cells));
    let (sources, targets) = (&from_cells[from_skip..], &to_cells[to_skip..]);
    let mut costs: CostModel = map.prep.costs.clone();
    costs.via *= 2;
    costs.turn = 20;
    costs.max_turn_45 = true;
    costs.straight_vias = true;
    costs.source_direction = Some(from.direction);
    costs.target_direction = Some(opposite(to.direction));
    // Straight track either side of a via pair: room for each line's jog
    // to its via, or for a crossover's swing, plus a corner's mitre.
    let around_via = if twisted {
        shape.via_pitch / 2.0 + shape.via_keep() + (shape.via_keep() - shape.half_pitch())
    } else {
        (shape.via_pitch / 2.0 - shape.half_pitch()).max(0.0)
    } + shape.half_pitch();
    costs.via_straight_moves = (around_via / grid.step).ceil() as u32;
    // Turns far enough apart that a U-turn (four 45-degree turns) brings
    // the pair back no closer than a fat track's width and a clearance.
    let u_turn = (2.0 * shape.fat_half() + shape.clearance) / (1.0 + std::f64::consts::SQRT_2);
    costs.turn_straight_moves = (u_turn / grid.step).ceil() as u32;
    // Via pairs are checked against the site of their kind for the
    // direction they are entered in.
    costs.via_sites = Some(if twisted { CROSSOVER } else { SIDE_BY_SIDE });
    let (Some(source_box), Some(target_box)) = (cell_box(grid, sources), cell_box(grid, targets))
    else {
        return Err("no launch".into());
    };
    let limit = map.prep.expansion_limit;
    let window = window_around(grid, source_box, target_box);
    let whole = Window {
        x0: 0,
        y0: 0,
        x1: grid.nx - 1,
        y1: grid.ny - 1,
    };
    // The search only judges the arrival direction at a target when it
    // reaches it first, so a cramped far end can be missed; searching the
    // other way round puts that end at the start, where it is never missed.
    let mut reverse = costs.clone();
    reverse.source_direction = Some(to.direction);
    reverse.target_direction = Some(opposite(from.direction));
    let mut path = None;
    for (window, limit) in [(window, limit), (whole, limit / 3)] {
        path = search.find_path(
            grid,
            &map.occupancy,
            &costs,
            sources,
            targets,
            window,
            limit,
        );
        if path.is_none() {
            path = search
                .find_path(
                    grid,
                    &map.occupancy,
                    &reverse,
                    targets,
                    sources,
                    window,
                    limit,
                )
                .map(|mut p| {
                    p.reverse();
                    p
                });
        }
        if path.is_some() || window == whole {
            break;
        }
    }
    let path = path.ok_or("no room for the coupled pair between its sites")?;
    // Run out through the launches at both ends.
    let start = from_cells.iter().position(|&c| c == path[0]).unwrap_or(0);
    let end = to_cells
        .iter()
        .position(|&c| Some(&c) == path.last())
        .unwrap_or(0);
    let mut full: Vec<CellIndex> = from_cells[..start].to_vec();
    full.extend_from_slice(&path);
    full.extend(to_cells[..end].iter().rev());

    // Runs of the centre line, one per layer.
    let mut runs: Vec<Vec<Point>> = vec![Vec::new()];
    let mut run_planes = vec![grid.split(full[0]).0];
    for (i, &state) in full.iter().enumerate() {
        let (plane, x, y) = grid.split(state);
        let point = grid.centre(x, y);
        if plane != *run_planes.last().expect("one run") {
            runs.push(vec![point]);
            run_planes.push(plane);
            continue;
        }
        let run = runs.last_mut().expect("one run");
        if i == 0 || run.last() != Some(&point) {
            run.push(point);
        }
    }
    let first_direction = unit((runs[0][1].0 - runs[0][0].0, runs[0][1].1 - runs[0][0].1))
        .ok_or("the centre line has no length")?;
    let last_run = runs.last().expect("one run");
    let last_direction = unit((
        last_run[last_run.len() - 1].0 - last_run[last_run.len() - 2].0,
        last_run[last_run.len() - 1].1 - last_run[last_run.len() - 2].1,
    ))
    .ok_or("the centre line has no length")?;
    let side_from = p_side(first_direction, leg.from.across(board));
    let side_to = p_side(last_direction, leg.to.across(board));
    let mut joins = vec![Join::SideBySide; runs.len() - 1];
    let swap = twisted || (side_from != 0.0 && side_to != 0.0 && side_from != side_to);
    if swap {
        // Cross where the runs either side are longest and straightest.
        let straight_room = |points: &[Point], at_end: bool| -> f64 {
            let simple = super::coupled::simplify(points);
            let (a, b) = if at_end {
                (simple[simple.len() - 2], simple[simple.len() - 1])
            } else {
                (simple[0], simple[1])
            };
            (b.0 - a.0).hypot(b.1 - a.1)
        };
        let best = (0..joins.len()).max_by(|&a, &b| {
            let room =
                |j: usize| straight_room(&runs[j], true).min(straight_room(&runs[j + 1], false));
            room(a).total_cmp(&room(b))
        });
        match best {
            Some(j) => joins[j] = Join::Crossover,
            None => {
                // No via on the route: dive to another layer on its longest
                // straight piece, crossing over on the way down and coming
                // back up through a side-by-side via pair.
                let (dived, planes) = dive(grid, map, shape, &runs[0], run_planes[0])
                    .ok_or("P and N swap sides on this leg (twisted), the route has no via pair to cross at and no straight piece with room to dive under for one")?;
                runs = dived;
                run_planes = planes;
                joins = vec![Join::Crossover, Join::SideBySide];
            }
        }
    }
    let side = if side_from != 0.0 {
        side_from
    } else if side_to != 0.0 {
        // In line at the start: take the end's side, through any crossover.
        if swap {
            -side_to
        } else {
            side_to
        }
    } else {
        1.0
    };
    let centre = |pad: usize| board.pads[pad].shape.centre;
    let split = split_pair(
        shape,
        &runs,
        &joins,
        side,
        [
            centre(leg.from.p_pad),
            centre(leg.from.n_pad),
            centre(leg.to.p_pad),
            centre(leg.to.n_pad),
        ],
        [
            direction_vector(from.direction),
            direction_vector(to.direction),
        ],
    )?;
    let layer_of = |run: usize| board.copper[map.prep.routing[run_planes[run]]].clone();
    let line = |copper: &super::coupled::LineCopper| LineTracks {
        pieces: copper
            .pieces
            .iter()
            .map(|(run, points)| (layer_of(*run), points.clone()))
            .collect(),
        vias: copper.vias.clone(),
        ends: Some(copper.ends),
    };
    Ok(RoutedLeg {
        pair: leg.pair,
        nets: [leg.p_net.clone(), leg.n_net.clone()],
        lines: [line(&split.p), line(&split.n)],
        crossovers: joins.iter().filter(|j| **j == Join::Crossover).count(),
        via_pairs: joins.len(),
        centre_length: runs
            .iter()
            .map(|r| super::coupled::polyline_length(r))
            .sum(),
        width: shape.track,
        kind: LegKind::Coupled,
        open_ends: [false; 2],
    })
}

/// Split a single-layer centre line (one point per grid cell) into three
/// runs: down to another routing layer and back up, on its longest straight
/// piece with room for a crossover going down and a via pair coming back up,
/// and free cells for the fat track and both via sites. Returns the runs and
/// their planes.
fn dive(
    grid: &Grid,
    map: &FatMap,
    shape: &PairShape,
    run: &[Point],
    plane: usize,
) -> Option<(Vec<Vec<Point>>, Vec<usize>)> {
    let a = shape.via_pitch / 2.0;
    let h = shape.half_pitch();
    let w = shape.via_keep();
    let cells = |length: f64| (length / grid.step).ceil() as usize;
    let crossing = cells(a + w + (w - h) + h);
    let side_by_side = cells((a - h).max(0.0) + h);
    let needed = 2 * crossing + 2 * side_by_side;
    // Straight pieces as index ranges of equal steps.
    let step = |i: usize| (run[i + 1].0 - run[i].0, run[i + 1].1 - run[i].1);
    let same = |p: Point, q: Point| (p.0 - q.0).abs() < 1e-9 && (p.1 - q.1).abs() < 1e-9;
    let mut pieces: Vec<(usize, usize)> = Vec::new();
    let mut start = 0;
    for i in 1..run.len().saturating_sub(1) {
        if !same(step(i), step(i - 1)) {
            pieces.push((start, i));
            start = i;
        }
    }
    pieces.push((start, run.len() - 1));
    pieces.sort_by_key(|&(s, e)| std::cmp::Reverse(e - s));
    let cell_of = |p: Point, plane: usize| {
        let (x, y) = grid.nearest(p)?;
        Some(grid.index(plane, x, y) as usize)
    };
    // The directional site plane of a kind for the piece's direction.
    let site_plane = |kind: usize, i: usize| {
        let (dx, dy) = step(i);
        let direction = nearest_direction((dx, dy));
        grid::direction_plane(kind, grid::DIRECTION_CLASS[direction as usize])
    };
    for (s, e) in pieces {
        if e - s < needed {
            break;
        }
        // Centre the dive on the piece.
        let down = s + crossing + (e - s - needed) / 2;
        let up = down + crossing + side_by_side;
        for other in (0..grid.layers).filter(|&p| p != plane) {
            let free = (down..=up)
                .all(|i| cell_of(run[i], other).is_some_and(|c| map.occupancy.fixed[c] == 0))
                && [(down, CROSSOVER), (up, SIDE_BY_SIDE)]
                    .iter()
                    .all(|&(i, kind)| {
                        cell_of(run[i], site_plane(kind, i.min(run.len() - 2)))
                            .is_some_and(|c| map.occupancy.directional[c] == 0)
                    });
            if free {
                return Some((
                    vec![
                        run[..=down].to_vec(),
                        run[down..=up].to_vec(),
                        run[up..].to_vec(),
                    ],
                    vec![plane, other, plane],
                ));
            }
        }
    }
    None
}

/// Where a short leg's coupled lines start and end, and the ways out of
/// its two sites.
#[derive(Debug, Clone, Copy)]
struct ShortEnds {
    start: Point,
    end: Point,
    out_a: Point,
    out_b: Point,
    plane: usize,
}

/// Ends for a short leg laid out without a search: each site faces the
/// other (its part's way out when that points towards the other site, else
/// straight at it), and the lines start either where the fan-outs can turn
/// in at 45 degrees (`tight` false) or just past the pads, the fan-outs
/// converging straight (`tight` true).
fn short_ends(
    board: &Board,
    routing: &[usize],
    shape: &PairShape,
    leg: &PairLeg,
    tight: bool,
) -> Option<ShortEnds> {
    let plane = site_plane(board, routing, &leg.from)?;
    if site_plane(board, routing, &leg.to)? != plane {
        return None;
    }
    let (a, b) = (leg.from.middle(board), leg.to.middle(board));
    let towards = unit((b.0 - a.0, b.1 - a.1))?;
    let facing = |exit: Option<Point>, towards: Point| -> u8 {
        match exit {
            Some(e) if e.0 * towards.0 + e.1 * towards.1 > 0.3 => nearest_direction(e),
            _ => nearest_direction(towards),
        }
    };
    let (way_a, way_b) = (
        facing(leg.from.exit, towards),
        facing(leg.to.exit, (-towards.0, -towards.1)),
    );
    let distance = |end: &LegEnd, way: u8| {
        if tight {
            let out = direction_vector(way);
            let middle = end.middle(board);
            [end.p_pad, end.n_pad]
                .iter()
                .map(|&i| {
                    let pad = &board.pads[i];
                    let offset = (pad.shape.centre.0 - middle.0, pad.shape.centre.1 - middle.1);
                    let (hx, hy) = pad.shape.board_half();
                    offset.0 * out.0 + offset.1 * out.1 + out.0.abs() * hx + out.1.abs() * hy
                })
                .fold(0.0, f64::max)
                + shape.clearance
                + shape.track / 2.0
        } else {
            launch_distance(board, end, way, shape)
        }
    };
    let (out_a, out_b) = (direction_vector(way_a), direction_vector(way_b));
    let (da, db) = (distance(&leg.from, way_a), distance(&leg.to, way_b));
    Some(ShortEnds {
        start: (a.0 + out_a.0 * da, a.1 + out_a.1 * da),
        end: (b.0 + out_b.0 * db, b.1 + out_b.1 * db),
        out_a,
        out_b,
        plane,
    })
}

/// A short leg laid out directly as a coupled pair, without a search:
/// from one launch to the other straight, with a 45-degree dogleg when the
/// two sites face each other off line, or through the corner where the two
/// launches' rays meet. The exact check decides whether it fits.
fn dogleg_pair(
    board: &Board,
    routing: &[usize],
    shape: &PairShape,
    leg: &PairLeg,
    ends: &ShortEnds,
) -> Result<RoutedLeg, String> {
    let ShortEnds {
        start,
        end,
        out_a,
        out_b,
        plane,
    } = *ends;
    let gap = (end.0 - start.0, end.1 - start.1);
    let centre = if out_a.0 * out_b.0 + out_a.1 * out_b.1 < -0.99 {
        // Facing each other: straight, or a dogleg across the offset.
        let along = gap.0 * out_a.0 + gap.1 * out_a.1;
        let lateral = cross(out_a, gap).abs();
        if along <= 0.0 {
            return Err("the launches overlap".into());
        }
        if lateral < 1e-6 {
            vec![start, end]
        } else if along > lateral + 1e-6 {
            let s = (along - lateral) / 2.0;
            vec![
                start,
                (start.0 + out_a.0 * s, start.1 + out_a.1 * s),
                (end.0 + out_b.0 * s, end.1 + out_b.1 * s),
                end,
            ]
        } else {
            // Too far off line for 45 degrees: straight across, steeper.
            vec![start, end]
        }
    } else {
        // Through the corner where the two launch rays meet.
        let denominator = cross(out_a, out_b);
        if denominator.abs() < 1e-9 {
            return Err("the launches run side by side".into());
        }
        let t = cross(gap, out_b) / denominator;
        let u = cross(gap, out_a) / denominator;
        if t <= 0.0 || u <= 0.0 {
            return Err("the launches' rays do not meet ahead of both sites".into());
        }
        vec![start, (start.0 + out_a.0 * t, start.1 + out_a.1 * t), end]
    };
    let first = unit((centre[1].0 - centre[0].0, centre[1].1 - centre[0].1)).ok_or("no length")?;
    let n = centre.len();
    let last = unit((
        centre[n - 1].0 - centre[n - 2].0,
        centre[n - 1].1 - centre[n - 2].1,
    ))
    .ok_or("no length")?;
    let (side_from, side_to) = (
        p_side(first, leg.from.across(board)),
        p_side(last, leg.to.across(board)),
    );
    if side_from != 0.0 && side_to != 0.0 && side_from != side_to {
        return Err("P and N swap sides and a short leg has no room for a crossover".into());
    }
    let side = if side_from != 0.0 {
        side_from
    } else if side_to != 0.0 {
        side_to
    } else {
        1.0
    };
    let pad = |i: usize| board.pads[i].shape.centre;
    let split = split_pair(
        shape,
        std::slice::from_ref(&centre),
        &[],
        side,
        [
            pad(leg.from.p_pad),
            pad(leg.from.n_pad),
            pad(leg.to.p_pad),
            pad(leg.to.n_pad),
        ],
        [out_a, out_b],
    )?;
    let layer = board.copper[routing[plane]].clone();
    let line = |copper: &super::coupled::LineCopper| LineTracks {
        pieces: copper
            .pieces
            .iter()
            .map(|(_, points)| (layer.clone(), points.clone()))
            .collect(),
        vias: Vec::new(),
        ends: Some(copper.ends),
    };
    Ok(RoutedLeg {
        pair: leg.pair,
        nets: [leg.p_net.clone(), leg.n_net.clone()],
        lines: [line(&split.p), line(&split.n)],
        crossovers: 0,
        via_pairs: 0,
        centre_length: super::coupled::polyline_length(&centre),
        width: shape.track,
        kind: LegKind::Dogleg,
        open_ends: [false; 2],
    })
}

/// Two straight tracks, P pad to P pad and N pad to N pad, for a leg too
/// short to be worth coupling (a capacitor right beside its pins).
fn direct_leg(
    board: &Board,
    routing: &[usize],
    leg: &PairLeg,
    width: f64,
) -> Result<RoutedLeg, String> {
    let pads = [leg.from.p_pad, leg.from.n_pad, leg.to.p_pad, leg.to.n_pad];
    let common = pads.iter().fold(u64::MAX, |m, &p| m & board.pads[p].layers);
    let plane = routing
        .iter()
        .position(|&layer| common & (1 << layer) != 0)
        .ok_or("the two sites share no routing layer for direct tracks")?;
    let layer = board.copper[routing[plane]].clone();
    // Each track leaves its pad straight out of the site until clear of the
    // pad row, then runs across to the other site's pad the same way.
    let (from_middle, to_middle) = (leg.from.middle(board), leg.to.middle(board));
    let towards =
        unit((to_middle.0 - from_middle.0, to_middle.1 - from_middle.1)).unwrap_or((1.0, 0.0));
    let from_out = leg
        .from
        .exit
        .filter(|e| e.0 * towards.0 + e.1 * towards.1 > 0.0);
    let to_out = leg
        .to
        .exit
        .filter(|e| e.0 * towards.0 + e.1 * towards.1 < 0.0);
    let clear_of_row = |pad: usize, out: Point| {
        let shape = &board.pads[pad].shape;
        let half = if shape.axis_aligned() {
            let (hx, hy) = shape.board_half();
            out.0.abs() * hx + out.1.abs() * hy
        } else {
            shape.reach()
        };
        half + width
    };
    let line = |a: usize, b: usize| {
        let (start, end) = (board.pads[a].shape.centre, board.pads[b].shape.centre);
        let mut points = vec![start];
        let gap = (end.0 - start.0) * towards.0 + (end.1 - start.1) * towards.1;
        let lead = |pad: usize, out: Option<Point>| {
            out.map(|o| (o, clear_of_row(pad, o)))
                .filter(|(_, d)| *d < gap / 2.0)
        };
        if let Some((out, d)) = lead(a, from_out) {
            points.push((start.0 + out.0 * d, start.1 + out.1 * d));
        }
        if let Some((out, d)) = lead(b, to_out) {
            points.push((end.0 + out.0 * d, end.1 + out.1 * d));
        }
        points.push(end);
        LineTracks {
            pieces: vec![(layer.clone(), points)],
            vias: Vec::new(),
            ends: None,
        }
    };
    let (a, b) = (leg.from.middle(board), leg.to.middle(board));
    Ok(RoutedLeg {
        pair: leg.pair,
        nets: [leg.p_net.clone(), leg.n_net.clone()],
        lines: [
            line(leg.from.p_pad, leg.to.p_pad),
            line(leg.from.n_pad, leg.to.n_pad),
        ],
        crossovers: 0,
        via_pairs: 0,
        centre_length: (a.0 - b.0).hypot(a.1 - b.1),
        width,
        kind: LegKind::Direct,
        open_ends: [false; 2],
    })
}

/// Round to the micrometre.
fn mm(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

/// Names of the 8 grid directions, for reports.
const DIRECTION_NAMES: [&str; 8] = ["+x", "-x", "+y", "-y", "+x+y", "+x-y", "-x+y", "-x-y"];

/// Most pair legs ripped up to let one failed leg through.
const MAX_BLOCKERS: usize = 3;
/// Rounds of rip-up and retry over the failed legs.
const RIP_UP_ROUNDS: usize = 2;

/// A leg kept on the fat map, with the cells its copper takes there.
#[derive(Debug, Clone)]
struct Committed {
    leg: RoutedLeg,
    cells: (Vec<CellIndex>, Vec<CellIndex>),
}

/// The pair stage's working state for one order of the legs.
struct PairRouter<'a, 'b> {
    board: &'b Board,
    plan: &'a PairPlan,
    shape: PairShape,
    rules: Rules,
    map: FatMap<'b>,
    search: Search,
    launches: Vec<Option<(Launch, Launch)>>,
    /// Each leg's launch footprints, reserved while it waits to be routed.
    launch_cells: Vec<(Vec<CellIndex>, Vec<CellIndex>)>,
    reserved: Vec<bool>,
    /// Whether P and N must swap sides between the launches as placed.
    crossover_needed: Vec<bool>,
    routed: Vec<Option<Committed>>,
    reasons: Vec<Vec<String>>,
    /// The map with every launch reserved and nothing routed, for probing
    /// which legs block a failed one.
    clean: Occupancy,
    /// Rip-up transactions kept, and tried.
    rip_ups: (usize, usize),
}

impl<'a, 'b> PairRouter<'a, 'b> {
    /// The fat map and every leg's launches, reserved.
    fn new(
        board: &'b Board,
        settings: &Settings,
        plan: &'a PairPlan,
        shape: PairShape,
    ) -> Result<Self, String> {
        let mut map = FatMap::new(board, settings, &shape)?;
        let grid = map.prep.grid;
        let routing = map.prep.routing.clone();
        let mut launches = Vec::with_capacity(plan.legs.len());
        let mut launch_cells = Vec::with_capacity(plan.legs.len());
        let mut crossover_needed = Vec::with_capacity(plan.legs.len());
        for leg in &plan.legs {
            let (from_middle, to_middle) = (leg.from.middle(board), leg.to.middle(board));
            let towards = (to_middle.0 - from_middle.0, to_middle.1 - from_middle.1);
            // Each end launches the way its part faces, else (a connector
            // whose mating side is nearer the board edge than its pins' far
            // side) the opposite way, else straight towards the other end.
            let ways = |exit: Option<Point>, towards: Point| -> Vec<u8> {
                let mut ways: Vec<u8> = Vec::new();
                if let Some(exit) = exit {
                    ways.push(nearest_direction(exit));
                    ways.push(opposite(nearest_direction(exit)));
                }
                ways.push(nearest_direction(towards));
                ways.dedup();
                ways
            };
            let planes =
                site_plane(board, &routing, &leg.from).zip(site_plane(board, &routing, &leg.to));
            let launch_one = |end: &LegEnd, plane: usize, way: u8| {
                let distance = launch_distance(board, end, way, &shape);
                launch(
                    &grid,
                    &map.occupancy,
                    plane,
                    end.middle(board),
                    way,
                    distance,
                )
            };
            let found = planes.and_then(|(from_plane, to_plane)| {
                let from = ways(leg.from.exit, towards)
                    .into_iter()
                    .find_map(|way| launch_one(&leg.from, from_plane, way))?;
                let to = ways(leg.to.exit, (-towards.0, -towards.1))
                    .into_iter()
                    .find_map(|way| launch_one(&leg.to, to_plane, way))?;
                Some((from, to))
            });
            let needed = found.as_ref().is_some_and(|(from, to)| {
                let side_from = p_side(direction_vector(from.direction), leg.from.across(board));
                let side_to = p_side(
                    direction_vector(opposite(to.direction)),
                    leg.to.across(board),
                );
                side_from != 0.0 && side_to != 0.0 && side_from != side_to
            });
            crossover_needed.push(needed);
            let mut cells = (Vec::new(), Vec::new());
            if let Some((from, to)) = &found {
                for launch in [from, to] {
                    let (fixed, sites) = map.launch_footprint(launch);
                    cells.0.extend(fixed);
                    cells.1.extend(sites);
                }
                map.apply(&cells, true);
            }
            launch_cells.push(cells);
            launches.push(found);
        }
        let clean = map.occupancy.clone();
        let legs = plan.legs.len();
        Ok(Self {
            board,
            plan,
            shape,
            rules: settings.rules,
            search: Search::new(&grid),
            map,
            reserved: launches.iter().map(Option::is_some).collect(),
            launches,
            launch_cells,
            crossover_needed,
            routed: vec![None; legs],
            reasons: vec![Vec::new(); legs],
            clean,
            rip_ups: (0, 0),
        })
    }

    /// Site-to-site distance of a leg.
    fn span(&self, i: usize) -> f64 {
        let leg = &self.plan.legs[i];
        let (a, b) = (leg.from.middle(self.board), leg.to.middle(self.board));
        (a.0 - b.0).hypot(a.1 - b.1)
    }

    /// Stop reserving a leg's launches.
    fn release(&mut self, i: usize) {
        if self.reserved[i] {
            let cells = std::mem::take(&mut self.launch_cells[i]);
            self.map.apply(&cells, false);
            self.launch_cells[i] = cells;
            self.reserved[i] = false;
        }
    }

    /// The rule a candidate breaks against the board and the other legs'
    /// copper, if any.
    fn breaks(&self, i: usize, candidate: &RoutedLeg) -> Option<String> {
        let (mut tracks, mut vias) = candidate.copper(&self.rules);
        for (j, committed) in self.routed.iter().enumerate() {
            if let (true, Some(c)) = (j != i, committed) {
                let (t, v) = c.leg.copper(&self.rules);
                tracks.extend(t);
                vias.extend(v);
            }
        }
        let leg = &self.plan.legs[i];
        let ours = |net: &str| net == leg.p_net || net == leg.n_net;
        check::check(self.board, &self.rules, &tracks, &vias)
            .into_iter()
            .find(|v| ours(&v.net) || v.other_net.as_deref().is_some_and(ours))
            .map(|v| {
                format!(
                    "the split pair breaks a rule ({} at {:.3}, {:.3})",
                    v.what, v.at.0, v.at.1
                )
            })
    }

    /// The first candidate route of a leg that keeps every rule, against
    /// the map as it stands. Short legs try a dogleg pair first and two
    /// direct tracks last; every leg tries the coupled search.
    fn candidate(&mut self, i: usize, settings: &PairSettings) -> Result<RoutedLeg, Vec<String>> {
        let leg = &self.plan.legs[i];
        let short = self.span(i) < DIRECT_SPAN_MM;
        let mut reasons = Vec::new();
        for attempt in 0..3 {
            let found = match (attempt, short) {
                (0, true) if settings.dogleg_short => {
                    let mut found = Err("the two sites share no layer".to_string());
                    for tight in [false, true] {
                        let Some(ends) =
                            short_ends(self.board, &self.map.prep.routing, &self.shape, leg, tight)
                        else {
                            continue;
                        };
                        found = dogleg_pair(
                            self.board,
                            &self.map.prep.routing,
                            &self.shape,
                            leg,
                            &ends,
                        )
                        .and_then(|c| match self.breaks(i, &c) {
                            None => Ok(c),
                            Some(reason) => Err(reason),
                        });
                        if found.is_ok() {
                            break;
                        }
                    }
                    found
                }
                (1, _) => match &self.launches[i] {
                    Some((from, to)) => route_leg(
                        self.board,
                        &self.shape,
                        &self.map,
                        &mut self.search,
                        leg,
                        from,
                        to,
                        self.crossover_needed[i],
                    ),
                    None => Err("no room to launch the pair out of one of its sites".into()),
                },
                (2, true) => direct_leg(self.board, &self.map.prep.routing, leg, self.shape.track),
                _ => continue,
            };
            match found {
                Ok(candidate) => match self.breaks(i, &candidate) {
                    None => return Ok(candidate),
                    Some(reason) => {
                        reasons.push(reason);
                        // A fan-out squeezed between parts may be what
                        // breaks the rule: keep the coupled lines and leave
                        // that end's fan-outs to the single-net router.
                        if settings.open_fan_outs && candidate.kind != LegKind::Direct {
                            for ends in [[true, false], [false, true], [true, true]] {
                                if let Some(open) = candidate.without_fan_outs(ends) {
                                    if self.breaks(i, &open).is_none() {
                                        return Ok(open);
                                    }
                                }
                            }
                        }
                    }
                },
                Err(reason) => reasons.push(reason),
            }
        }
        Err(reasons)
    }

    /// Keep a leg's route on the map.
    fn commit(&mut self, i: usize, leg: RoutedLeg) {
        let (tracks, vias) = leg.copper(&self.rules);
        let cells = self.map.footprint(self.board, &tracks, &vias);
        self.map.apply(&cells, true);
        self.routed[i] = Some(Committed { leg, cells });
        self.reasons[i].clear();
    }

    /// Take a leg's route off the map.
    fn rip(&mut self, i: usize) -> Option<Committed> {
        let committed = self.routed[i].take()?;
        self.map.apply(&committed.cells, false);
        Some(committed)
    }

    /// Route a leg against the map as it stands; false when it falls back.
    fn route(&mut self, i: usize, settings: &PairSettings) -> bool {
        self.release(i);
        match self.candidate(i, settings) {
            Ok(leg) => {
                self.commit(i, leg);
                true
            }
            Err(reasons) => {
                self.reasons[i] = reasons;
                false
            }
        }
    }

    /// A route for a failed leg on the map with no pair routed (launches
    /// still reserved), to see which legs stand in its way.
    fn probe(&mut self, i: usize) -> Option<RoutedLeg> {
        let leg = &self.plan.legs[i];
        let (from, to) = self.launches[i].as_ref()?;
        if self.span(i) < DIRECT_SPAN_MM {
            let routing = &self.map.prep.routing;
            if let Some(dogleg) = short_ends(self.board, routing, &self.shape, leg, false)
                .and_then(|ends| dogleg_pair(self.board, routing, &self.shape, leg, &ends).ok())
            {
                return Some(dogleg);
            }
        }
        let mut clean = self.clean.clone();
        clean.remove_fixed(&self.launch_cells[i].0);
        clean.remove_directional(&self.launch_cells[i].1);
        std::mem::swap(&mut self.map.occupancy, &mut clean);
        let found = route_leg(
            self.board,
            &self.shape,
            &self.map,
            &mut self.search,
            leg,
            from,
            to,
            self.crossover_needed[i],
        );
        std::mem::swap(&mut self.map.occupancy, &mut clean);
        found.ok()
    }

    /// Routed legs whose copper breaks a rule against a candidate's.
    fn blockers(&self, i: usize, candidate: &RoutedLeg) -> Vec<usize> {
        let leg = &self.plan.legs[i];
        let ours = |net: &str| net == leg.p_net || net == leg.n_net;
        let (tracks, vias) = candidate.copper(&self.rules);
        (0..self.routed.len())
            .filter(|&j| {
                let Some(other) = &self.routed[j] else {
                    return false;
                };
                let (mut t, mut v) = other.leg.copper(&self.rules);
                t.extend(tracks.iter().cloned());
                v.extend(vias.iter().cloned());
                check::check(self.board, &self.rules, &t, &v)
                    .iter()
                    .any(|x| {
                        ours(&x.net) != x.other_net.as_deref().is_some_and(ours)
                            && x.other_net.is_some()
                    })
            })
            .collect()
    }

    /// Rip-up and retry, as a transaction: for each failed leg, find the
    /// pair legs in its way, take them up, route the failed leg, then route
    /// them again. Kept only if every one of them routes again (one fewer
    /// fallback); otherwise everything goes back as it was.
    fn rip_up_and_retry(&mut self, settings: &PairSettings) {
        for _ in 0..RIP_UP_ROUNDS {
            let mut improved = false;
            for i in 0..self.plan.legs.len() {
                if self.routed[i].is_some() || self.launches[i].is_none() {
                    continue;
                }
                let Some(probe) = self.probe(i) else {
                    continue;
                };
                let blockers = self.blockers(i, &probe);
                if blockers.is_empty() || blockers.len() > MAX_BLOCKERS {
                    continue;
                }
                self.rip_ups.1 += 1;
                let saved: Vec<(usize, Committed)> = blockers
                    .iter()
                    .filter_map(|&j| Some((j, self.rip(j)?)))
                    .collect();
                let mut done = Vec::new();
                let mut kept = false;
                if self.route(i, settings) {
                    done.push(i);
                    kept = true;
                    for &j in &blockers {
                        if self.route(j, settings) {
                            done.push(j);
                        } else {
                            kept = false;
                            break;
                        }
                    }
                }
                if kept {
                    self.rip_ups.0 += 1;
                    improved = true;
                } else {
                    for j in done {
                        self.rip(j);
                    }
                    for (j, committed) in saved {
                        self.map.apply(&committed.cells, true);
                        self.routed[j] = Some(committed);
                        self.reasons[j].clear();
                    }
                    if self.routed[i].is_none() && self.reasons[i].is_empty() {
                        self.reasons[i]
                            .push("no room for the coupled pair between its sites".into());
                    }
                }
            }
            if !improved {
                break;
            }
        }
    }

    /// Legs that fall back, then legs routed as direct tracks, then the
    /// length of the coupled centre lines: lower is better.
    fn score(&self) -> (usize, usize, u64) {
        let fallbacks = self.routed.iter().filter(|r| r.is_none()).count();
        let direct = self
            .routed
            .iter()
            .flatten()
            .filter(|c| c.leg.kind == LegKind::Direct)
            .count();
        let length: f64 = self
            .routed
            .iter()
            .flatten()
            .map(|c| c.leg.centre_length)
            .sum();
        (fallbacks, direct, (length * 1000.0) as u64)
    }
}

/// Route every leg of the plan as a coupled pair, then match lengths. The
/// legs are routed in two orders (shortest first, longest first) on their
/// own threads, each followed by rip-up and retry, and the better result is
/// kept. Legs that fail are reported and left for the single-net router.
pub(crate) fn route_pairs(
    board: &Board,
    settings: &Settings,
    plan: &PairPlan,
) -> Result<PairOutcome, String> {
    let started = Instant::now();
    if plan.legs.is_empty() {
        return Ok(PairOutcome {
            tracks: Vec::new(),
            vias: Vec::new(),
            report: json!({ "pairs_found": plan.pairs.len(), "legs": 0 }),
            fallback_pairs: Vec::new(),
        });
    }
    let rules = settings.rules;
    let pairs = &settings.pairs;
    let shape = pair_shape(&rules, pairs);
    let span = |i: usize| {
        let (a, b) = (
            plan.legs[i].from.middle(board),
            plan.legs[i].to.middle(board),
        );
        (a.0 - b.0).hypot(a.1 - b.1)
    };
    let mut shortest_first: Vec<usize> = (0..plan.legs.len()).collect();
    shortest_first.sort_by(|&a, &b| span(a).total_cmp(&span(b)));
    let longest_first: Vec<usize> = shortest_first.iter().rev().copied().collect();
    let orders = [
        ("shortest legs first", shortest_first),
        ("longest legs first", longest_first),
    ];
    let runs: Vec<Result<(PairRouter, &str), String>> = std::thread::scope(|scope| {
        let handles: Vec<_> = orders
            .iter()
            .take(pairs.orderings.clamp(1, 2))
            .map(|(name, order)| {
                scope.spawn(move || -> Result<(PairRouter, &str), String> {
                    let mut router = PairRouter::new(board, settings, plan, shape)?;
                    for &i in order {
                        router.route(i, pairs);
                    }
                    if pairs.rip_up {
                        router.rip_up_and_retry(pairs);
                    }
                    Ok((router, *name))
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("a pair thread panicked"))
            .collect()
    });
    let mut tried = Vec::new();
    let mut best: Option<(PairRouter, &str)> = None;
    for run in runs {
        let (router, name) = run?;
        tried.push(json!({ "ordering": name, "legs_fallback": router.score().0, "legs_direct": router.score().1 }));
        if best
            .as_ref()
            .is_none_or(|(b, _)| router.score() < b.score())
        {
            best = Some((router, name));
        }
    }
    let (router, ordering) = best.ok_or("no pair ordering ran")?;
    let routing_seconds = started.elapsed().as_secs_f64();

    // Length matching: per pair, then per channel end to end.
    let tuning_started = Instant::now();
    let leg_of: Vec<usize> = (0..plan.legs.len())
        .filter(|&i| router.routed[i].is_some())
        .collect();
    let mut routed: Vec<RoutedLeg> = leg_of
        .iter()
        .map(|&i| router.routed[i].as_ref().expect("routed").leg.clone())
        .collect();
    let before = pair_tuning::pair_lengths(&routed, plan);
    let tuning = pair_tuning::match_lengths(board, &rules, &mut routed, plan, pairs.max_skew);
    let after = pair_tuning::pair_lengths(&routed, plan);
    let tuning_seconds = tuning_started.elapsed().as_secs_f64();

    let (mut tracks, mut vias) = (Vec::new(), Vec::new());
    for leg in &routed {
        let (t, v) = leg.copper(&rules);
        tracks.extend(t);
        vias.extend(v);
    }
    let final_leg = |i: usize| leg_of.iter().position(|&l| l == i).map(|k| &routed[k]);
    let count = |kind: LegKind| routed.iter().filter(|l| l.kind == kind).count();
    let leg_reports: Vec<Value> = (0..plan.legs.len())
        .map(|i| {
            let leg = &plan.legs[i];
            let mut reply = json!({
                "p": leg.p_net,
                "n": leg.n_net,
                "from_pins": leg.from.pins,
                "to_pins": leg.to.pins,
                "twisted": leg.twisted,
                "launch": router.launches[i].as_ref().map(|(from, to)| json!({
                    "from": DIRECTION_NAMES[from.direction as usize],
                    "to": DIRECTION_NAMES[to.direction as usize],
                    "crossover_needed": router.crossover_needed[i],
                })),
                "coupled": final_leg(i).is_some(),
            });
            match final_leg(i) {
                Some(r) => {
                    reply["kind"] = json!(r.kind.name());
                    reply["direct"] = json!(r.kind == LegKind::Direct);
                    reply["via_pairs"] = json!(r.via_pairs);
                    reply["crossovers"] = json!(r.crossovers);
                    reply["centre_length_mm"] = json!(mm(r.centre_length));
                    if r.open_ends.contains(&true) {
                        reply["fan_outs_left_to_single_nets"] = json!(r.open_ends);
                    }
                }
                None => {
                    reply["fallback"] = json!("routed as two single nets");
                    reply["reason"] = json!(router.reasons[i].join("; "));
                }
            }
            reply
        })
        .collect();
    let pair_reports: Vec<Value> = plan
        .pairs
        .iter()
        .enumerate()
        .map(|(i, (p, n))| {
            let legs = plan.legs.iter().filter(|l| l.pair == i).count();
            let coupled = (0..plan.legs.len())
                .filter(|&l| plan.legs[l].pair == i && router.routed[l].is_some())
                .count();
            json!({
                "p": p,
                "n": n,
                "legs": legs,
                "legs_routed_by_pair_stage": coupled,
                "skew_before_tuning_mm": before[i].map(|(p, n)| mm((p - n).abs())),
                "skew_after_tuning_mm": after[i].map(|(p, n)| mm((p - n).abs())),
            })
        })
        .collect();
    // Pairs the single-net router finishes: a leg left to it, or a fan-out.
    let fallback_pairs: Vec<usize> = (0..plan.pairs.len())
        .filter(|&p| {
            (0..plan.legs.len()).any(|l| {
                plan.legs[l].pair == p
                    && router.routed[l]
                        .as_ref()
                        .is_none_or(|c| c.leg.open_ends.contains(&true))
            })
        })
        .collect();
    let report = json!({
        "pairs_found": plan.pairs.len(),
        "legs": plan.legs.len(),
        "legs_coupled": count(LegKind::Coupled) + count(LegKind::Dogleg),
        "legs_dogleg": count(LegKind::Dogleg),
        "legs_direct": count(LegKind::Direct),
        "legs_fallback": plan.legs.len() - routed.len(),
        "ordering": ordering,
        "orderings_tried": tried,
        "rip_ups": { "kept": router.rip_ups.0, "tried": router.rip_ups.1 },
        "pair_shape": {
            "track_mm": shape.track,
            "gap_mm": shape.gap,
            "via_pitch_mm": mm(shape.via_pitch),
            "fat_track_mm": mm(2.0 * shape.fat_half()),
        },
        "max_skew_mm": pairs.max_skew,
        "tuning": tuning,
        "pairs": pair_reports,
        "leg_details": leg_reports,
        "seconds": {
            "routing": mm(routing_seconds),
            "tuning": mm(tuning_seconds),
        },
    });
    Ok(PairOutcome {
        tracks,
        vias,
        report,
        fallback_pairs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::native_router::planner::tests::{board_text, settings, smd};
    use crate::tools::native_router::{check as exact, model::read_board, route_text};

    /// A part with a P pad, an N pad and an unconnected pad behind them, so
    /// the pair leaves the part away from that pad (`facing` +1: towards +x).
    fn part(reference: &str, at: Point, facing: f64, p_y: f64, n_y: f64) -> String {
        format!(
            r#"(footprint "Q" (layer "F.Cu") (at {} {})
    (property "Reference" "{reference}")
    (pad "1" smd rect (at 0 {p_y}) (size 0.3 0.25) (layers "F.Cu") (net "DP"))
    (pad "2" smd rect (at 0 {n_y}) (size 0.3 0.25) (layers "F.Cu") (net "DM"))
    (pad "3" smd rect (at {} 0) (size 0.3 0.3) (layers "F.Cu")))"#,
            at.0,
            at.1,
            -0.8 * facing
        )
    }

    /// Rule breaks of all the copper a routed board added to the original.
    fn breaks(original: &str, routed: &str, rules: &Rules) -> Vec<exact::Violation> {
        let (before, after) = (read_board(original).unwrap(), read_board(routed).unwrap());
        let tracks: Vec<NewTrack> = after.tracks[before.tracks.len()..]
            .iter()
            .map(|t| NewTrack {
                net: t.net.clone().unwrap_or_default(),
                layer: after.copper[t.layer].clone(),
                start: t.start,
                end: t.end,
                width: t.width,
            })
            .collect();
        let vias: Vec<NewVia> = after.vias[before.vias.len()..]
            .iter()
            .map(|v| NewVia {
                net: v.net.clone().unwrap_or_default(),
                at: v.at,
                size: v.size,
                drill: v.drill,
            })
            .collect();
        assert!(!tracks.is_empty());
        exact::check(&before, rules, &tracks, &vias)
    }

    fn pair_settings(layers: &[&str]) -> Settings {
        let mut s = settings(&["DP", "DM"], layers);
        s.step = 0.05;
        s.rules = Rules {
            track: 0.12,
            clearance: 0.1,
            via_size: 0.5,
            via_drill: 0.2,
            edge_clearance: 0.3,
            hole_clearance: 0.2,
            hole_to_hole: 0.25,
        };
        s.pairs = PairSettings {
            mode: PairMode::Named(vec![("DP".into(), "DM".into())]),
            gap: 0.15,
            via_gap: 0.1,
            max_skew: 0.05,
            width: None,
            ..PairSettings::off()
        };
        s
    }

    #[test]
    fn plans_the_leg_between_two_sites() {
        let text = board_text(
            &(part("A", (3.0, 5.0), 1.0, -0.2, 0.2) + &part("B", (17.0, 5.0), -1.0, -0.2, 0.2)),
        );
        let board = read_board(&text).unwrap();
        let plan = plan_pairs(&text, &board, &pair_settings(&["F.Cu"])).unwrap();
        assert_eq!(plan.pairs, vec![("DP".to_string(), "DM".to_string())]);
        assert_eq!(plan.legs.len(), 1);
        let leg = &plan.legs[0];
        let exits = [leg.from.exit.unwrap(), leg.to.exit.unwrap()];
        // Each site faces the other.
        assert!(exits[0].0 * exits[1].0 < 0.0, "{exits:?}");
    }

    #[test]
    fn routes_a_pair_coupled_with_p_on_its_pads_side() {
        let text = board_text(
            &(part("A", (3.0, 5.0), 1.0, -0.2, 0.2) + &part("B", (17.0, 5.0), -1.0, -0.2, 0.2)),
        );
        let settings = pair_settings(&["F.Cu"]);
        let run = route_text(&text, &settings).unwrap();
        let pairs = &run.report["pairs"];
        assert_eq!(pairs["legs_coupled"], 1, "{pairs}");
        assert_eq!(pairs["leg_details"][0]["direct"], false);
        assert_eq!(run.report["unrouted_connections"], 0);
        let routed = run.routed_text.unwrap();
        assert!(breaks(&text, &routed, &settings.rules).is_empty());
        let board = read_board(&routed).unwrap();
        // Most of each line runs beside the other at the pair pitch.
        let quality = &run.report["pair_quality"];
        assert!(
            quality["coupled_fraction"].as_f64().unwrap() > 0.8,
            "{quality}"
        );
        // P (pads at -y) stays on the -y side all the way.
        for track in board
            .tracks
            .iter()
            .filter(|t| t.net.as_deref() == Some("DP"))
        {
            let x = (track.start.0 + track.end.0) / 2.0;
            let y = (track.start.1 + track.end.1) / 2.0;
            let partner = board
                .tracks
                .iter()
                .filter(|t| t.net.as_deref() == Some("DM"))
                .filter(|t| (t.start.0.min(t.end.0)..=t.start.0.max(t.end.0)).contains(&x))
                .map(|t| (t.start.1 + t.end.1) / 2.0)
                .next();
            if let Some(n_y) = partner {
                assert!(y < n_y, "P at {y} should be above N at {n_y}");
            }
        }
        let skew = quality["worst_pair_skew_mm"].as_f64().unwrap();
        assert!(skew < 0.06, "skew {skew}");
    }

    #[test]
    fn a_twisted_leg_swaps_sides_at_a_crossover_via_pair() {
        // P is at -y on A and at +y on B: the lines must cross over once.
        let text = board_text(
            &(part("A", (3.0, 5.0), 1.0, -0.2, 0.2) + &part("B", (17.0, 5.0), -1.0, 0.2, -0.2)),
        );
        let settings = pair_settings(&["F.Cu", "B.Cu"]);
        let run = route_text(&text, &settings).unwrap();
        let pairs = &run.report["pairs"];
        let leg = &pairs["leg_details"][0];
        assert_eq!(leg["twisted"], true, "{pairs}");
        assert_eq!(leg["coupled"], true, "{pairs}");
        assert_eq!(leg["crossovers"], 1, "{pairs}");
        assert_eq!(run.report["unrouted_connections"], 0);
        let routed = run.routed_text.unwrap();
        assert!(breaks(&text, &routed, &settings.rules).is_empty());
        // On one layer's worth of room the pair dives under for the swap: a
        // crossover via pair going down, a side-by-side one coming back up.
        assert_eq!(read_board(&routed).unwrap().vias.len(), 4);
        assert_eq!(leg["via_pairs"], 2);
    }

    #[test]
    fn a_pair_with_no_room_to_couple_falls_back_to_single_nets() {
        // A wall of another net across the board with two gaps, each wide
        // enough for one track but not for the coupled pair.
        let wall = r#"
  (segment (start 10 0.4) (end 10 4.0) (width 0.2) (layer "F.Cu") (net "W"))
  (segment (start 10 4.65) (end 10 5.35) (width 0.2) (layer "F.Cu") (net "W"))
  (segment (start 10 6.0) (end 10 9.6) (width 0.2) (layer "F.Cu") (net "W"))"#;
        let text = board_text(
            &(part("A", (3.0, 5.0), 1.0, -0.2, 0.2)
                + &part("B", (17.0, 5.0), -1.0, -0.2, 0.2)
                + wall),
        );
        let settings = pair_settings(&["F.Cu"]);
        let run = route_text(&text, &settings).unwrap();
        let pairs = &run.report["pairs"];
        assert_eq!(pairs["legs_fallback"], 1, "{pairs}");
        assert_eq!(
            pairs["leg_details"][0]["fallback"],
            "routed as two single nets"
        );
        assert_eq!(run.report["unrouted_connections"], 0, "{}", run.report);
        let routed = run.routed_text.unwrap();
        assert!(breaks(&text, &routed, &settings.rules).is_empty());
    }

    #[test]
    fn directional_via_sites_fit_where_a_disc_does_not() {
        // A lone pad; a via pair centred 0.65 mm above it. Travelling along
        // x, its vias sit across the travel (one 0.35 mm from the pad's
        // centre): too close. Travelling along y they sit beside each other
        // along x, clear of it. A disc that fits every direction is too close
        // either way.
        let text = board_text(&smd("P", (10.0, 5.0), "Z").replace("0.8 0.8", "0.3 0.3"));
        let board = read_board(&text).unwrap();
        let mut settings = pair_settings(&["F.Cu", "B.Cu"]);
        let shape = pair_shape(&settings.rules, &settings.pairs);
        let site = |map: &FatMap, class: usize| {
            let grid = &map.prep.grid;
            let (x, y) = grid.nearest((10.0, 5.65)).unwrap();
            let k = grid::direction_plane(SIDE_BY_SIDE, class);
            map.occupancy.directional[grid.index(k, x, y) as usize]
        };
        let map = FatMap::new(&board, &settings, &shape).unwrap();
        assert!(site(&map, 0) > 0, "across the travel, too close");
        assert_eq!(site(&map, 1), 0, "along x beside each other, clear");
        settings.pairs.directional_sites = false;
        let discs = FatMap::new(&board, &settings, &shape).unwrap();
        assert!(site(&discs, 0) > 0 && site(&discs, 1) > 0);
    }

    #[test]
    fn a_short_leg_is_laid_out_as_a_coupled_dogleg() {
        // Sites 2.2 mm apart and 0.3 mm off line, facing each other.
        let text = board_text(
            &(part("A", (5.0, 5.0), 1.0, -0.2, 0.2) + &part("B", (7.2, 5.3), -1.0, -0.2, 0.2)),
        );
        let settings = pair_settings(&["F.Cu"]);
        let run = route_text(&text, &settings).unwrap();
        let leg = &run.report["pairs"]["leg_details"][0];
        assert_eq!(leg["kind"], "dogleg", "{leg}");
        assert_eq!(run.report["unrouted_connections"], 0);
        let routed = run.routed_text.unwrap();
        assert!(breaks(&text, &routed, &settings.rules).is_empty());
        let quality = &run.report["pair_quality"];
        assert!(
            quality["coupled_fraction"].as_f64().unwrap() > 0.3,
            "{quality}"
        );
    }

    #[test]
    fn a_rolled_back_rip_up_leaves_the_map_as_it_was() {
        let text = board_text(
            &(part("A", (3.0, 5.0), 1.0, -0.2, 0.2) + &part("B", (17.0, 5.0), -1.0, -0.2, 0.2)),
        );
        let board = read_board(&text).unwrap();
        let settings = pair_settings(&["F.Cu"]);
        let plan = plan_pairs(&text, &board, &settings).unwrap();
        let shape = pair_shape(&settings.rules, &settings.pairs);
        let mut router = PairRouter::new(&board, &settings, &plan, shape).unwrap();
        assert!(router.route(0, &settings.pairs));
        let before = (
            router.map.occupancy.fixed.clone(),
            router.map.occupancy.directional.clone(),
        );
        // Take the leg up and put it back, as a failed transaction does.
        let saved = router.rip(0).unwrap();
        assert_ne!(router.map.occupancy.fixed, before.0);
        router.map.apply(&saved.cells, true);
        router.routed[0] = Some(saved);
        assert_eq!(router.map.occupancy.fixed, before.0);
        assert_eq!(router.map.occupancy.directional, before.1);
        // With nothing in its way, rip-up has nothing to do.
        router.rip_up_and_retry(&settings.pairs);
        assert_eq!(router.rip_ups, (0, 0));
    }

    #[test]
    fn a_leg_can_leave_its_fan_outs_to_the_single_net_router() {
        let text = board_text(
            &(part("A", (3.0, 5.0), 1.0, -0.2, 0.2) + &part("B", (17.0, 5.0), -1.0, -0.2, 0.2)),
        );
        let board = read_board(&text).unwrap();
        let settings = pair_settings(&["F.Cu"]);
        let plan = plan_pairs(&text, &board, &settings).unwrap();
        let shape = pair_shape(&settings.rules, &settings.pairs);
        let mut router = PairRouter::new(&board, &settings, &plan, shape).unwrap();
        router.release(0);
        let leg = router.candidate(0, &settings.pairs).unwrap();
        let open = leg.without_fan_outs([true, false]).unwrap();
        let p = &open.lines[0];
        let ends = p.ends.unwrap();
        // The P line now starts where coupling starts, and still ends on
        // its pad.
        assert_eq!(p.pieces[0].1[0], ends[0]);
        let pad = board.pads[plan.legs[0].to.p_pad].shape.centre;
        assert_eq!(*p.pieces.last().unwrap().1.last().unwrap(), pad);
        assert_eq!(open.open_ends, [true, false]);
        assert!(open.lines[0].length() < leg.lines[0].length());
    }
}
