//! Length matching of the routed pairs.
//!
//! A coupled pair's two lines differ in length where it turns (the outer
//! line runs longer, about `2 * half_pitch * tan(22.5)` per 45-degree turn),
//! at its fan-outs and at a crossover. Per pair (all its legs) and then per
//! channel (pairs joined end to end through AC-coupling capacitors, P and N
//! followed through each link) the skew is measured; over the limit, the
//! shorter line gets 45-degree bumps (`length_tuning::plan_bumps`) on its
//! longest straight pieces, standing off away from its partner, each kept only
//! when the exact check finds no broken rule.

use super::check;
use super::model::Board;
use super::pairs::PairPlan;
use super::planner::{NewTrack, NewVia, Rules};
use crate::tools::autoroute::{distance_to_segment, Point};
use crate::tools::length_tuning::{plan_bumps, BumpSettings};
use serde_json::{json, Value};

/// Shortest straight piece worth putting bumps on, in mm.
const MIN_BUMP_PIECE_MM: f64 = 0.8;
/// Bump heights tried, largest first, in mm.
const BUMP_HEIGHTS_MM: [f64; 3] = [0.5, 0.3, 0.2];
/// Skew left over that is not worth another bump, in mm.
const GOOD_ENOUGH_MM: f64 = 0.01;

/// One line of a routed leg: polylines with their layer names, and vias.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct LineTracks {
    pub pieces: Vec<(String, Vec<Point>)>,
    pub vias: Vec<Point>,
    /// Where the line starts and ends past its fan-outs, for a coupled
    /// line (none for direct tracks).
    pub ends: Option<[Point; 2]>,
}

impl LineTracks {
    /// Track length in mm.
    pub(crate) fn length(&self) -> f64 {
        self.pieces
            .iter()
            .map(|(_, p)| super::coupled::polyline_length(p))
            .sum()
    }
}

/// A leg routed coupled.
#[derive(Debug, Clone)]
pub(crate) struct RoutedLeg {
    /// Index into the plan's pairs.
    pub pair: usize,
    /// P then N.
    pub nets: [String; 2],
    /// P then N.
    pub lines: [LineTracks; 2],
    pub crossovers: usize,
    pub via_pairs: usize,
    /// Length of the centre line in mm.
    pub centre_length: f64,
    /// Width of each line in mm.
    pub width: f64,
    /// How the leg was routed.
    pub kind: LegKind,
    /// Fan-outs (start, end) left for the single-net router to connect.
    pub open_ends: [bool; 2],
}

/// How a leg was routed by the pair stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LegKind {
    /// A coupled pair found by the fat-track search.
    Coupled,
    /// A short coupled pair laid out directly between its launches with a
    /// 45-degree dogleg.
    Dogleg,
    /// Two direct tracks, pad to pad, for a leg too short to couple.
    Direct,
}

impl LegKind {
    /// Its name in reports.
    pub(crate) fn name(self) -> &'static str {
        match self {
            LegKind::Coupled => "coupled",
            LegKind::Dogleg => "dogleg",
            LegKind::Direct => "direct",
        }
    }
}

impl RoutedLeg {
    /// The leg without the fan-outs at the chosen ends (start, end), so the
    /// single-net router connects those pads to the lines instead. `None`
    /// for direct tracks, which have no fan-outs.
    pub(crate) fn without_fan_outs(&self, ends: [bool; 2]) -> Option<RoutedLeg> {
        let mut leg = self.clone();
        for line in leg.lines.iter_mut() {
            let line_ends = line.ends?;
            if ends[0] {
                let first = &mut line.pieces.first_mut()?.1;
                *first = super::coupled::cut_at(first, line_ends[0], true)?;
            }
            if ends[1] {
                let last = &mut line.pieces.last_mut()?.1;
                *last = super::coupled::cut_at(last, line_ends[1], false)?;
            }
        }
        leg.open_ends = [self.open_ends[0] || ends[0], self.open_ends[1] || ends[1]];
        Some(leg)
    }

    /// The leg's tracks and vias.
    pub(crate) fn copper(&self, rules: &Rules) -> (Vec<NewTrack>, Vec<NewVia>) {
        let mut tracks = Vec::new();
        let mut vias = Vec::new();
        for (line, net) in self.lines.iter().zip(&self.nets) {
            for (layer, points) in &line.pieces {
                for w in points.windows(2) {
                    tracks.push(NewTrack {
                        net: net.clone(),
                        layer: layer.clone(),
                        start: w[0],
                        end: w[1],
                        width: self.width,
                    });
                }
            }
            for &at in &line.vias {
                vias.push(NewVia {
                    net: net.clone(),
                    at,
                    size: rules.via_size,
                    drill: rules.via_drill,
                });
            }
        }
        (tracks, vias)
    }
}

/// P and N lengths of each pair over its coupled legs; `None` for a pair
/// with a leg that was not routed coupled or has a fan-out left to the
/// single-net router (its length is not known here).
pub(crate) fn pair_lengths(legs: &[RoutedLeg], plan: &PairPlan) -> Vec<Option<(f64, f64)>> {
    (0..plan.pairs.len())
        .map(|pair| {
            let wanted = plan.legs.iter().filter(|l| l.pair == pair).count();
            let mine: Vec<&RoutedLeg> = legs.iter().filter(|l| l.pair == pair).collect();
            let complete = mine.iter().all(|leg| !leg.open_ends.contains(&true));
            (wanted > 0 && mine.len() == wanted && complete).then(|| {
                mine.iter().fold((0.0, 0.0), |(p, n), leg| {
                    (p + leg.lines[0].length(), n + leg.lines[1].length())
                })
            })
        })
        .collect()
}

/// The channels' P and N totals, P and N followed through each link.
pub(crate) fn channel_lengths(
    plan: &PairPlan,
    lengths: &[Option<(f64, f64)>],
) -> Vec<Option<(f64, f64)>> {
    plan.channels
        .iter()
        .map(|members| {
            members
                .iter()
                .try_fold((0.0, 0.0), |(p, n), &(pair, inverted)| {
                    let (pair_p, pair_n) = lengths.get(pair).copied().flatten()?;
                    Some(if inverted {
                        (p + pair_n, n + pair_p)
                    } else {
                        (p + pair_p, n + pair_n)
                    })
                })
        })
        .collect()
}

/// All the routed pair copper.
fn all_copper(legs: &[RoutedLeg], rules: &Rules) -> (Vec<NewTrack>, Vec<NewVia>) {
    let mut tracks = Vec::new();
    let mut vias = Vec::new();
    for leg in legs {
        let (t, v) = leg.copper(rules);
        tracks.extend(t);
        vias.extend(v);
    }
    (tracks, vias)
}

/// Distance from a point to the nearest piece of a line on a layer.
fn distance_to_line(p: Point, line: &LineTracks, layer: &str) -> f64 {
    line.pieces
        .iter()
        .filter(|(l, _)| l == layer)
        .flat_map(|(_, points)| {
            points
                .windows(2)
                .map(|w| distance_to_segment(p, w[0], w[1]))
        })
        .fold(f64::INFINITY, f64::min)
}

/// Lengthen one line of a pair by about `needed` mm with bumps on its legs'
/// longest straight pieces. Returns the length added and the bumps made.
fn lengthen(
    board: &Board,
    rules: &Rules,
    legs: &mut [RoutedLeg],
    pair: usize,
    line: usize,
    needed: f64,
) -> (f64, usize) {
    let mut remaining = needed;
    let mut bumps = 0;
    let mut tried: Vec<(usize, Point, Point)> = Vec::new();
    while remaining > GOOD_ENOUGH_MM {
        // Straight pieces long enough for a bump, longest first.
        let mut candidates: Vec<(f64, usize, usize, usize)> = Vec::new();
        for (l, leg) in legs.iter().enumerate().filter(|(_, l)| l.pair == pair) {
            for (p, (_, points)) in leg.lines[line].pieces.iter().enumerate() {
                for (s, w) in points.windows(2).enumerate() {
                    let length = (w[1].0 - w[0].0).hypot(w[1].1 - w[0].1);
                    if length >= MIN_BUMP_PIECE_MM && !tried.contains(&(l, w[0], w[1])) {
                        candidates.push((length, l, p, s));
                    }
                }
            }
        }
        candidates.sort_by(|a, b| b.0.total_cmp(&a.0));
        let mut progressed = false;
        for &(_, l, p, s) in &candidates {
            let (layer, points) = legs[l].lines[line].pieces[p].clone();
            let (a, b) = (points[s], points[s + 1]);
            tried.push((l, a, b));
            let Some(along) = super::coupled::unit((b.0 - a.0, b.1 - a.1)) else {
                continue;
            };
            // Stand off on the side away from the partner line.
            let left = super::coupled::left_of(along);
            let middle = ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
            let partner = &legs[l].lines[1 - line];
            let probe = |sign: f64| {
                distance_to_line(
                    (
                        middle.0 + sign * 0.2 * left.0,
                        middle.1 + sign * 0.2 * left.1,
                    ),
                    partner,
                    &layer,
                )
            };
            let outward = if probe(1.0) >= probe(-1.0) {
                left
            } else {
                (-left.0, -left.1)
            };
            for height in BUMP_HEIGHTS_MM {
                let settings = BumpSettings {
                    height_mm: height,
                    spacing_mm: 0.3,
                    min_straight_mm: 0.3,
                };
                let Some(plan) = plan_bumps(a, b, outward, remaining, settings) else {
                    continue;
                };
                let mut bumped = points[..=s].to_vec();
                bumped.extend_from_slice(&plan.points[1..plan.points.len() - 1]);
                bumped.extend_from_slice(&points[s + 1..]);
                let saved =
                    std::mem::replace(&mut legs[l].lines[line].pieces[p], (layer.clone(), bumped));
                let (tracks, vias) = all_copper(legs, rules);
                let nets = legs[l].nets.clone();
                let ours = |net: &str| nets.iter().any(|n| n == net);
                let broken = check::check(board, rules, &tracks, &vias)
                    .iter()
                    .any(|v| ours(&v.net) || v.other_net.as_deref().is_some_and(ours));
                if broken {
                    legs[l].lines[line].pieces[p] = saved;
                    continue;
                }
                remaining -= plan.added_mm;
                bumps += plan.bumps;
                progressed = true;
                break;
            }
            if progressed {
                break;
            }
        }
        if !progressed {
            break;
        }
    }
    (needed - remaining.max(0.0), bumps)
}

/// Match lengths: each pair over `max_skew` gets its shorter line
/// lengthened by its whole skew; then each channel over `max_skew` end to end
/// gets the channel's shorter line lengthened on one of its pairs.
pub(crate) fn match_lengths(
    board: &Board,
    rules: &Rules,
    legs: &mut [RoutedLeg],
    plan: &PairPlan,
    max_skew: f64,
) -> Value {
    let mut tuned = Vec::new();
    let mut short_of_target = Vec::new();
    let lengths = pair_lengths(legs, plan);
    for (pair, total) in lengths.iter().enumerate() {
        let Some((p, n)) = *total else { continue };
        let skew = (p - n).abs();
        if skew <= max_skew {
            continue;
        }
        let line = usize::from(n < p);
        let (added, bumps) = lengthen(board, rules, legs, pair, line, skew);
        tuned.push(json!({
            "pair": format!("{}/{}", plan.pairs[pair].0, plan.pairs[pair].1),
            "lengthened": if line == 0 { &plan.pairs[pair].0 } else { &plan.pairs[pair].1 },
            "skew_mm": round(skew), "added_mm": round(added), "bumps": bumps,
        }));
        if skew - added > max_skew {
            short_of_target.push(json!({
                "pair": format!("{}/{}", plan.pairs[pair].0, plan.pairs[pair].1),
                "skew_left_mm": round(skew - added),
                "why": "no room for more bumps on the shorter line",
            }));
        }
    }
    // Channels, end to end.
    let lengths = pair_lengths(legs, plan);
    for (channel, total) in channel_lengths(plan, &lengths).into_iter().enumerate() {
        let Some((p, n)) = total else { continue };
        let skew = (p - n).abs();
        if skew <= max_skew {
            continue;
        }
        // The channel's shorter line, on each member pair in turn.
        let channel_line = usize::from(n < p);
        let mut remaining = skew;
        let mut bumps_made = 0;
        for &(pair, inverted) in &plan.channels[channel] {
            if remaining <= GOOD_ENOUGH_MM {
                break;
            }
            let line = if inverted {
                1 - channel_line
            } else {
                channel_line
            };
            let (added, bumps) = lengthen(board, rules, legs, pair, line, remaining);
            remaining -= added;
            bumps_made += bumps;
        }
        tuned.push(json!({
            "channel": channel, "skew_mm": round(skew),
            "added_mm": round(skew - remaining.max(0.0)), "bumps": bumps_made,
        }));
        if remaining > max_skew {
            short_of_target.push(json!({
                "channel": channel, "skew_left_mm": round(remaining),
                "why": "no room for more bumps on the channel's shorter line",
            }));
        }
    }
    json!({ "tuned": tuned, "short_of_target": short_of_target })
}

/// Round to the micrometre.
fn round(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}
