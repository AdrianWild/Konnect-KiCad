//! Splitting a coupled pair's centre line into its P and N lines.
//!
//! A differential pair is routed in two stages (as in the literature on
//! coupled routing, and as designers route by hand): first its centre line as
//! one "fat" track as wide as both lines and the gap between them, then the
//! centre line is split into the two real lines, each offset sideways by half
//! the pair pitch (track + gap) to its own side. This module does the second
//! stage, which is pure geometry:
//!
//! * each run of the centre line on one layer is offset to both sides
//!   (mitred corners; the router only turns by 45 degrees, so the lines stay
//!   parallel and the outer corner stays within the fat track);
//! * at a change of layer the two lines drop through a *via pair*: two vias
//!   side by side across the pair, each line jogging out to its via at 45
//!   degrees;
//! * where P and N must swap sides (a twisted leg: the pad order at the two
//!   ends disagrees) the swap is made at one via pair placed *in line* along
//!   the pair: on the first layer N drops at the near via while P swings out
//!   round it to the far via; on the second layer N swings out round P's via
//!   and both settle on their new sides. Nothing crosses on either layer;
//! * at the two ends short uncoupled fan-outs run from each pad to where its
//!   line starts.
//!
//! Sides are `+1` (left of the direction of travel, `(-dy, dx)`) or `-1`.

use crate::tools::autoroute::Point;

/// The sizes a pair is split with, in mm.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PairShape {
    /// Width of each line.
    pub track: f64,
    /// Edge-to-edge gap between the two lines.
    pub gap: f64,
    pub via_size: f64,
    /// Centre distance between the two vias of a via pair.
    pub via_pitch: f64,
    /// Clearance to copper of another net (the other line included).
    pub clearance: f64,
}

impl PairShape {
    /// Half the centre distance between the lines: each line's offset from
    /// the centre line.
    pub(crate) fn half_pitch(&self) -> f64 {
        (self.track + self.gap) / 2.0
    }

    /// Half the width of the fat track that stands for the pair: the outer
    /// edge of a line at a 45-degree corner, where the mitred offset reaches
    /// out by `1 / cos(22.5 degrees)`.
    pub(crate) fn fat_half(&self) -> f64 {
        self.half_pitch() / (std::f64::consts::PI / 8.0).cos() + self.track / 2.0
    }

    /// How far a line's centre keeps from the centre of the other line's
    /// via.
    pub(crate) fn via_keep(&self) -> f64 {
        self.via_size / 2.0 + self.clearance + self.track / 2.0
    }

    /// Radius around a via pair's centre that holds all of its copper
    /// beyond the fat track: both vias.
    pub(crate) fn via_pair_reach(&self) -> f64 {
        self.via_pitch / 2.0 + self.via_size / 2.0
    }

    /// Radius around a crossover's centre that holds all of its copper: the
    /// in-line vias and the lines swinging out round them.
    pub(crate) fn crossover_reach(&self) -> f64 {
        let a = self.via_pitch / 2.0;
        let w = self.via_keep();
        let h = self.half_pitch();
        let corners = (a + w).hypot(w);
        let swing_start = (a + w + (w - h)).hypot(h);
        corners.max(swing_start) + self.track / 2.0
    }
}

/// How the centre line passes from one run to the next at a via pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Join {
    /// Two vias side by side across the pair; each line keeps its side.
    SideBySide,
    /// Two vias in line along the pair; P and N swap sides.
    Crossover,
}

/// One line's copper: polylines (each with the index of the centre-line run
/// it belongs to, so the caller knows its layer) and via centres.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct LineCopper {
    pub pieces: Vec<(usize, Vec<Point>)>,
    pub vias: Vec<Point>,
    /// Where the line itself starts and ends: the ends of its fan-outs
    /// away from the pads.
    pub ends: [Point; 2],
}

#[cfg(test)]
impl LineCopper {
    /// Total track length in mm (vias count as zero).
    pub(crate) fn length(&self) -> f64 {
        self.pieces.iter().map(|(_, p)| polyline_length(p)).sum()
    }
}

/// The two lines of a split pair.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SplitPair {
    pub p: LineCopper,
    pub n: LineCopper,
    /// P's side on each run.
    pub p_sides: Vec<f64>,
}

fn sub(a: Point, b: Point) -> Point {
    (a.0 - b.0, a.1 - b.1)
}

fn add(a: Point, b: Point) -> Point {
    (a.0 + b.0, a.1 + b.1)
}

fn scale(a: Point, k: f64) -> Point {
    (a.0 * k, a.1 * k)
}

fn dot(a: Point, b: Point) -> f64 {
    a.0 * b.0 + a.1 * b.1
}

/// The z component of the cross product: positive when `b` turns left of `a`.
pub(crate) fn cross(a: Point, b: Point) -> f64 {
    a.0 * b.1 - a.1 * b.0
}

/// Unit vector, or `None` when too short.
pub(crate) fn unit(a: Point) -> Option<Point> {
    let length = a.0.hypot(a.1);
    (length > 1e-12).then(|| (a.0 / length, a.1 / length))
}

/// The left normal of a unit direction.
pub(crate) fn left_of(direction: Point) -> Point {
    (-direction.1, direction.0)
}

/// Total length of a polyline.
pub(crate) fn polyline_length(points: &[Point]) -> f64 {
    points
        .windows(2)
        .map(|w| (w[1].0 - w[0].0).hypot(w[1].1 - w[0].1))
        .sum()
}

/// Drop repeated points and points in the middle of a straight run.
pub(crate) fn simplify(points: &[Point]) -> Vec<Point> {
    let mut out: Vec<Point> = Vec::with_capacity(points.len());
    for &p in points {
        if let Some(&last) = out.last() {
            if (p.0 - last.0).hypot(p.1 - last.1) < 1e-9 {
                continue;
            }
        }
        if out.len() >= 2 {
            let (a, b) = (out[out.len() - 2], out[out.len() - 1]);
            if let (Some(u), Some(v)) = (unit(sub(b, a)), unit(sub(p, b))) {
                if cross(u, v).abs() < 1e-9 && dot(u, v) > 0.0 {
                    out.pop();
                }
            }
        }
        out.push(p);
    }
    out
}

/// One straight piece of a centre line: where it starts and its unit
/// direction.
#[derive(Debug, Clone, Copy)]
struct Piece {
    start: Point,
    end: Point,
    direction: Point,
}

/// Offset a polyline sideways by `offset` (positive to the left), mitring
/// the corners. A piece shorter than its corners take back would fold over
/// on the inner side; such pieces are dropped and their neighbours meet
/// directly, repeatedly, until no piece runs backwards.
pub(crate) fn offset_polyline(points: &[Point], offset: f64) -> Vec<Point> {
    let points = simplify(points);
    let pieces: Vec<Piece> = points
        .windows(2)
        .filter_map(|w| {
            Some(Piece {
                start: w[0],
                end: w[1],
                direction: unit(sub(w[1], w[0]))?,
            })
        })
        .collect();
    if pieces.is_empty() {
        return points;
    }
    // A point on the offset line of a piece.
    let base = |p: &Piece| add(p.start, scale(left_of(p.direction), offset));
    let first = points[0];
    let last = *points.last().expect("not empty");
    let mut active: Vec<usize> = (0..pieces.len()).collect();
    loop {
        let mut vertices = Vec::with_capacity(active.len() + 1);
        // Ends: the end points of the centre line projected onto the first
        // and last offset lines.
        let project = |p: Point, piece: &Piece| {
            let b = base(piece);
            add(b, scale(piece.direction, dot(sub(p, b), piece.direction)))
        };
        vertices.push(project(first, &pieces[active[0]]));
        for k in 1..active.len() {
            let (a, b) = (&pieces[active[k - 1]], &pieces[active[k]]);
            let denominator = cross(a.direction, b.direction);
            let vertex = if denominator.abs() < 1e-9 {
                project(a.end, b)
            } else {
                // Where the two offset lines meet.
                let t = cross(sub(base(b), base(a)), b.direction) / denominator;
                add(base(a), scale(a.direction, t))
            };
            vertices.push(vertex);
        }
        vertices.push(project(last, &pieces[*active.last().expect("not empty")]));
        let folded = (0..active.len()).find(|&k| {
            active.len() > 1
                && dot(
                    sub(vertices[k + 1], vertices[k]),
                    pieces[active[k]].direction,
                ) < -1e-9
        });
        match folded {
            Some(k) => {
                active.remove(k);
            }
            None => return simplify(&vertices),
        }
    }
}

/// The polyline without its first `length` mm; `None` when it is not that
/// long.
pub(crate) fn trim_start(points: &[Point], length: f64) -> Option<Vec<Point>> {
    if length <= 0.0 {
        return Some(points.to_vec());
    }
    let mut left = length;
    for i in 0..points.len().saturating_sub(1) {
        let (a, b) = (points[i], points[i + 1]);
        let piece = (b.0 - a.0).hypot(b.1 - a.1);
        if piece > left + 1e-9 {
            let t = left / piece;
            let mut out = vec![add(a, scale(sub(b, a), t))];
            out.extend_from_slice(&points[i + 1..]);
            return Some(out);
        }
        left -= piece;
    }
    None
}

/// The polyline without its last `length` mm; `None` when it is not that
/// long.
pub(crate) fn trim_end(points: &[Point], length: f64) -> Option<Vec<Point>> {
    let reversed: Vec<Point> = points.iter().rev().copied().collect();
    let mut trimmed = trim_start(&reversed, length)?;
    trimmed.reverse();
    Some(trimmed)
}

/// A fan-out from a pad to where its line starts, leaving the pad along the
/// site's way out (`exit`, a unit vector) and turning in at 45 degrees, so it
/// stays in its pad's lane until it is past the neighbouring pads. Straight
/// when the line starts too close for that.
pub(crate) fn fan_out(pad: Point, start: Point, exit: Point) -> Vec<Point> {
    let d = sub(start, pad);
    let along = dot(d, exit);
    let lateral = cross(exit, d).abs();
    if along > lateral + 1e-6 {
        vec![pad, add(pad, scale(exit, along - lateral)), start]
    } else {
        vec![pad, start]
    }
}

/// The polyline from (`keep_after`) or up to a point on it; `None` when
/// the point is not on it.
pub(crate) fn cut_at(points: &[Point], at: Point, keep_after: bool) -> Option<Vec<Point>> {
    for i in 0..points.len().saturating_sub(1) {
        if crate::tools::autoroute::distance_to_segment(at, points[i], points[i + 1]) < 1e-6 {
            return Some(if keep_after {
                std::iter::once(at)
                    .chain(points[i + 1..].iter().copied())
                    .collect()
            } else {
                points[..=i]
                    .iter()
                    .copied()
                    .chain(std::iter::once(at))
                    .collect()
            });
        }
    }
    None
}

/// Which line of the pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Line {
    P,
    N,
}

/// Split a pair's centre line into its two lines.
///
/// `runs` are the centre line's runs, one per layer, each starting where the
/// previous one ended (at its via pair); `joins` say how each run passes to
/// the next. `p_side` is P's side on the first run. `pads` are the centres of
/// the P and N pads at the start, then at the end; each line runs from its
/// pad to where its offset line starts (the fan-out, see [`fan_out`]), and
/// from where it ends to its pad at the other end. `exits` are the ways out
/// of the start site and of the end site, as unit vectors.
pub(crate) fn split_pair(
    shape: &PairShape,
    runs: &[Vec<Point>],
    joins: &[Join],
    p_side: f64,
    pads: [Point; 4],
    exits: [Point; 2],
) -> Result<SplitPair, String> {
    if runs.is_empty() || joins.len() + 1 != runs.len() {
        return Err("a centre line needs one join between each two runs".into());
    }
    let h = shape.half_pitch();
    let a = shape.via_pitch / 2.0;
    let w = shape.via_keep();
    let swing = w - h;
    // P's side on each run: it changes at each crossover.
    let mut p_sides = Vec::with_capacity(runs.len());
    let mut side = p_side.signum();
    for (r, _) in runs.iter().enumerate() {
        p_sides.push(side);
        if r < joins.len() && joins[r] == Join::Crossover {
            side = -side;
        }
    }
    let runs: Vec<Vec<Point>> = runs.iter().map(|r| simplify(r)).collect();
    let direction_at = |points: &[Point], at_end: bool| -> Option<Point> {
        if at_end {
            unit(sub(points[points.len() - 1], points[points.len() - 2]))
        } else {
            unit(sub(points[1], points[0]))
        }
    };
    let build = |line: Line| -> Result<LineCopper, String> {
        let mut copper = LineCopper::default();
        for (r, run) in runs.iter().enumerate() {
            if run.len() < 2 {
                return Err(format!("run {r} of the centre line has no length"));
            }
            let side = match line {
                Line::P => p_sides[r],
                Line::N => -p_sides[r],
            };
            let mut body = offset_polyline(run, side * h);
            let too_short = || format!("run {r} of the centre line is too short for its via pair");
            let mut prefix: Vec<Point> = Vec::new();
            let mut suffix: Vec<Point> = Vec::new();
            // The start of the run.
            if r == 0 {
                prefix.push(if line == Line::P { pads[0] } else { pads[1] });
            } else {
                let centre = run[0];
                // The direction through the via pair: the end of the previous
                // run (the router keeps it straight through).
                let along = direction_at(&runs[r - 1], true).ok_or_else(too_short)?;
                let left = left_of(along);
                let at = |u: f64, v: f64| add(centre, add(scale(along, u), scale(left, v)));
                match (joins[r - 1], line) {
                    (Join::SideBySide, _) => {
                        body = trim_start(&body, (a - h).max(0.0)).ok_or_else(too_short)?;
                        prefix.push(at(0.0, side * a));
                    }
                    // N dropped at the near via; on this layer it swings out
                    // round P's via to its new side.
                    (Join::Crossover, Line::N) => {
                        body = trim_start(&body, a + w + swing).ok_or_else(too_short)?;
                        prefix.extend([at(-a, 0.0), at(-a + w, side * w), at(a + w, side * w)]);
                    }
                    (Join::Crossover, Line::P) => {
                        body = trim_start(&body, a + h).ok_or_else(too_short)?;
                        prefix.push(at(a, 0.0));
                    }
                }
            }
            // The end of the run.
            if r + 1 == runs.len() {
                suffix.push(if line == Line::P { pads[2] } else { pads[3] });
            } else {
                let centre = run[run.len() - 1];
                let along = direction_at(run, true).ok_or_else(too_short)?;
                let left = left_of(along);
                let at = |u: f64, v: f64| add(centre, add(scale(along, u), scale(left, v)));
                match (joins[r], line) {
                    (Join::SideBySide, _) => {
                        body = trim_end(&body, (a - h).max(0.0)).ok_or_else(too_short)?;
                        let via = at(0.0, side * a);
                        suffix.push(via);
                        copper.vias.push(via);
                    }
                    // N drops at the near via.
                    (Join::Crossover, Line::N) => {
                        body = trim_end(&body, a + h).ok_or_else(too_short)?;
                        let via = at(-a, 0.0);
                        suffix.push(via);
                        copper.vias.push(via);
                    }
                    // P swings out round N's via to the far one.
                    (Join::Crossover, Line::P) => {
                        body = trim_end(&body, a + w + swing).ok_or_else(too_short)?;
                        let via = at(a, 0.0);
                        suffix.extend([at(-a - w, side * w), at(a - w, side * w), via]);
                        copper.vias.push(via);
                    }
                }
            }
            let first = *body.first().ok_or_else(too_short)?;
            let last = *body.last().ok_or_else(too_short)?;
            let mut points = Vec::new();
            if r == 0 {
                copper.ends[0] = first;
                let mut fan = fan_out(prefix[0], first, exits[0]);
                fan.pop();
                points.extend(fan);
            } else {
                points.extend(prefix);
            }
            points.extend(body);
            if r + 1 == runs.len() {
                copper.ends[1] = last;
                let mut fan = fan_out(suffix[0], last, exits[1]);
                fan.reverse();
                points.extend(fan.into_iter().skip(1));
            } else {
                points.extend(suffix);
            }
            copper.pieces.push((r, simplify(&points)));
        }
        Ok(copper)
    };
    Ok(SplitPair {
        p: build(Line::P)?,
        n: build(Line::N)?,
        p_sides,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::autoroute::{distance_to_segment, segment_to_segment};

    /// Out of a site at the left end along +x, out of one at the right end
    /// along -x.
    const EXITS: [Point; 2] = [(1.0, 0.0), (-1.0, 0.0)];

    fn shape() -> PairShape {
        PairShape {
            track: 0.12,
            gap: 0.15,
            via_size: 0.5,
            via_pitch: 0.75,
            clearance: 0.1,
        }
    }

    /// Smallest centre distance between the two lines' tracks on each run,
    /// and between each line's tracks and the other's vias.
    fn spacing(split: &SplitPair) -> (f64, f64) {
        let mut tracks = f64::INFINITY;
        let mut to_vias = f64::INFINITY;
        for (run_p, p) in &split.p.pieces {
            for (run_n, n) in &split.n.pieces {
                if run_p != run_n {
                    continue;
                }
                for a in p.windows(2) {
                    for b in n.windows(2) {
                        tracks = tracks.min(segment_to_segment(a[0], a[1], b[0], b[1]));
                    }
                }
            }
        }
        for (line, other) in [(&split.p, &split.n), (&split.n, &split.p)] {
            for (_, points) in &line.pieces {
                for s in points.windows(2) {
                    for &via in &other.vias {
                        to_vias = to_vias.min(distance_to_segment(via, s[0], s[1]));
                    }
                }
            }
        }
        (tracks, to_vias)
    }

    #[test]
    fn offsets_keep_parallel_lines_at_the_pitch_round_45_degree_corners() {
        let centre = vec![(0.0, 0.0), (5.0, 0.0), (8.0, 3.0), (8.0, 8.0)];
        let left = offset_polyline(&centre, 0.135);
        let right = offset_polyline(&centre, -0.135);
        assert_eq!(left.len(), 4);
        // The first piece runs along +x, so left is -y... (-dy, dx) = (0, 1).
        assert!((left[0].1 - 0.135).abs() < 1e-9 && (right[0].1 + 0.135).abs() < 1e-9);
        // Each piece of one line stays exactly 0.27 from the matching piece
        // of the other.
        for k in 0..3 {
            let mid = (
                (left[k].0 + left[k + 1].0) / 2.0,
                (left[k].1 + left[k + 1].1) / 2.0,
            );
            let d = distance_to_segment(mid, right[k], right[k + 1]);
            assert!((d - 0.27).abs() < 1e-9, "piece {k}: {d}");
        }
    }

    #[test]
    fn offsets_drop_pieces_too_short_for_their_corners() {
        // A 0.05 mm jog between two 45-degree corners folds over on the inner
        // side at a 0.3 mm offset; the inner line must not run backwards.
        let centre = vec![(0.0, 0.0), (2.0, 0.0), (2.05, 0.05), (4.0, 0.05)];
        let inner = offset_polyline(&centre, -0.3);
        for (i, w) in inner.windows(2).enumerate() {
            assert!(
                w[1].0 >= w[0].0 - 1e-9,
                "piece {i} runs backwards: {inner:?}"
            );
        }
    }

    #[test]
    fn cuts_a_polyline_at_a_point_on_it() {
        let line = vec![(0.0, 0.0), (1.0, 0.0), (1.0, 1.0)];
        assert_eq!(
            cut_at(&line, (1.0, 0.5), true).unwrap(),
            vec![(1.0, 0.5), (1.0, 1.0)]
        );
        assert_eq!(
            cut_at(&line, (0.5, 0.0), false).unwrap(),
            vec![(0.0, 0.0), (0.5, 0.0)]
        );
        assert!(cut_at(&line, (3.0, 3.0), true).is_none());
    }

    #[test]
    fn trims_from_either_end() {
        let line = vec![(0.0, 0.0), (1.0, 0.0), (1.0, 1.0)];
        assert_eq!(trim_start(&line, 0.5).unwrap()[0], (0.5, 0.0));
        let end = trim_end(&line, 1.5).unwrap();
        assert_eq!(end, vec![(0.0, 0.0), (0.5, 0.0)]);
        assert!(trim_start(&line, 3.0).is_none());
    }

    #[test]
    fn splits_a_straight_pair_with_fan_outs_on_the_right_sides() {
        let s = shape();
        // Travelling +x with P on the left (+y in these coordinates).
        let pads = [(-1.0, 0.25), (-1.0, -0.25), (6.0, 0.25), (6.0, -0.25)];
        let exits = [(1.0, 0.0), (-1.0, 0.0)];
        let split = split_pair(&s, &[vec![(0.0, 0.0), (5.0, 0.0)]], &[], 1.0, pads, exits).unwrap();
        let p = &split.p.pieces[0].1;
        let n = &split.n.pieces[0].1;
        assert_eq!(p.first(), Some(&pads[0]));
        assert_eq!(p.last(), Some(&pads[2]));
        // Out of the pad along the exit, then in at 45 degrees to the line.
        assert!(
            (p[1].0 + 0.115).abs() < 1e-9 && (p[1].1 - 0.25).abs() < 1e-9,
            "{p:?}"
        );
        assert_eq!(p[2], (0.0, 0.135));
        assert_eq!(n[2], (0.0, -0.135));
        assert!(split.p.vias.is_empty());
        let (tracks, _) = spacing(&split);
        assert!(tracks >= 0.27 - 1e-9, "{tracks}");
        // The coupled part is equally long; the fan-outs are mirror images.
        assert!((split.p.length() - split.n.length()).abs() < 1e-9);
    }

    #[test]
    fn via_pairs_sit_side_by_side_and_each_line_keeps_its_side() {
        let s = shape();
        let runs = vec![vec![(0.0, 0.0), (3.0, 0.0)], vec![(3.0, 0.0), (6.0, 0.0)]];
        let pads = [(0.0, 0.135), (0.0, -0.135), (6.0, 0.135), (6.0, -0.135)];
        let split = split_pair(&s, &runs, &[Join::SideBySide], 1.0, pads, EXITS).unwrap();
        assert_eq!(split.p.vias, vec![(3.0, 0.375)]);
        assert_eq!(split.n.vias, vec![(3.0, -0.375)]);
        assert_eq!(split.p_sides, vec![1.0, 1.0]);
        // Vias of different nets one via pitch apart, each line reaches its
        // own via and keeps clear of the other's.
        let (tracks, to_vias) = spacing(&split);
        assert!(tracks >= 0.27 - 1e-9, "{tracks}");
        assert!(to_vias >= s.via_keep() - 1e-9, "{to_vias}");
        assert_eq!(split.p.pieces[0].1.last(), Some(&(3.0, 0.375)));
        assert_eq!(split.p.pieces[1].1.first(), Some(&(3.0, 0.375)));
        // The jog to each via is at 45 degrees.
        let p0 = &split.p.pieces[0].1;
        let jog = sub(p0[p0.len() - 1], p0[p0.len() - 2]);
        assert!((jog.0 - jog.1).abs() < 1e-9);
    }

    #[test]
    fn a_crossover_swaps_the_sides_without_the_lines_meeting() {
        let s = shape();
        let runs = vec![vec![(0.0, 0.0), (4.0, 0.0)], vec![(4.0, 0.0), (8.0, 0.0)]];
        // P is left at the start and right at the end.
        let pads = [(0.0, 0.135), (0.0, -0.135), (8.0, -0.135), (8.0, 0.135)];
        let split = split_pair(&s, &runs, &[Join::Crossover], 1.0, pads, EXITS).unwrap();
        assert_eq!(split.p_sides, vec![1.0, -1.0]);
        // Vias in line along the pair.
        assert_eq!(split.n.vias, vec![(3.625, 0.0)]);
        assert_eq!(split.p.vias, vec![(4.375, 0.0)]);
        let (tracks, to_vias) = spacing(&split);
        assert!(tracks >= 0.27 - 1e-9, "lines {tracks}");
        assert!(to_vias >= s.via_keep() - 1e-9, "to vias {to_vias}");
        // Everything stays within the crossover's reach of its centre or on
        // the coupled lines.
        for line in [&split.p, &split.n] {
            for (_, points) in &line.pieces {
                for &p in points {
                    let from_centre = (p.0 - 4.0).hypot(p.1);
                    assert!(
                        from_centre <= s.crossover_reach() || p.1.abs() <= s.half_pitch() + 1e-9,
                        "{p:?}"
                    );
                }
            }
        }
        // P ends on its pad on the right (-y) side.
        assert_eq!(split.p.pieces[1].1.last(), Some(&pads[2]));
        assert!(split.p.pieces[1].1[1].1 < 0.0);
    }

    #[test]
    fn a_run_too_short_for_its_via_pair_is_refused() {
        let s = shape();
        let runs = vec![vec![(0.0, 0.0), (0.1, 0.0)], vec![(0.1, 0.0), (4.0, 0.0)]];
        let pads = [(0.0, 0.135), (0.0, -0.135), (4.0, -0.135), (4.0, 0.135)];
        assert!(split_pair(&s, &runs, &[Join::Crossover], 1.0, pads, EXITS).is_err());
    }
}
