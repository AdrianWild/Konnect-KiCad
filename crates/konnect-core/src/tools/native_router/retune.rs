//! Length matching on the final copper, after the single-net stage.
//!
//! The pair stage matches the lengths of the pairs it routes completely. A
//! pair with a leg (or a fan-out) left to the single-net router only gets its
//! full length once that router is done, so its pair and its channel (pairs
//! joined end to end through AC-coupling capacitors) are measured here, on
//! the finished copper, with `diff_pair_order`'s own audit. Over the limit,
//! the shorter line gets 45-degree bumps on its longest straight tracks
//! (either side), each kept only when the exact check finds no broken rule;
//! after each pair or channel the lengths are measured again, and the bumps
//! are taken back out if they did not bring the skew down (a bumped track
//! that is not on the line's pad-to-pad path adds nothing).

use super::check;
use super::model::{Board, Track, Via};
use super::output;
use super::pairs::PairPlan;
use super::planner::{NewTrack, NewVia, Rules};
use crate::tools::diff_pair_order::{add_routed_lengths, check as audit, net_pads, Outlines};
use crate::tools::length_tuning::{board_copper, plan_bumps, BumpSettings};
use konnect_sexp::board::PcbConnectivityIndex;
use serde_json::{json, Value};

/// Shortest straight track worth putting bumps on, in mm.
const MIN_PIECE_MM: f64 = 0.8;
/// Bump heights tried, largest first, in mm.
const HEIGHTS_MM: [f64; 3] = [0.5, 0.3, 0.2];
/// Most tracks tried per line.
const MOST_TRIES: usize = 16;

/// Round to the micrometre.
fn mm(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

/// A channel's member pairs as (pair, inverted), and its (P, N) lengths
/// when fully routed.
type Channel = (Vec<(usize, bool)>, Option<(f64, f64)>);

/// Something to length-match: a label, the nets of its shorter line (one
/// per pair of a channel, in chain order), and the channel or pair it is.
type Target = (String, Vec<String>, Option<usize>, Option<usize>);

/// Measured skew of the pairs and channels on the finished copper.
struct Measured {
    /// Per pair: (P length, N length) when fully routed.
    pairs: Vec<Option<(f64, f64)>>,
    /// Per channel: members as (pair, inverted), and (P, N) lengths.
    channels: Vec<Channel>,
}

/// Measure every pair of the plan on a board's text.
fn measure(text: &str, plan: &PairPlan) -> Option<Measured> {
    let tree = konnect_sexp::parse_sexp(text).ok()?;
    let index = PcbConnectivityIndex::build(&tree);
    let pads = net_pads(&index);
    let outlines = konnect_sexp::board::footprint_courtyards(&tree)
        .items
        .into_iter()
        .filter_map(|courtyard| Some((courtyard.reference?, courtyard.bbox)))
        .collect::<Outlines>();
    let mut report = audit(&pads, &outlines, Some(plan.pairs.clone()));
    let copper = board_copper(&tree);
    let findings = add_routed_lengths(&mut report, &copper, None);
    let index_of = |p: &str| plan.pairs.iter().position(|(pp, _)| pp == p);
    let pairs = plan
        .pairs
        .iter()
        .map(|(p, _)| {
            let reply = report.pairs.iter().find(|r| r["p"].as_str() == Some(p))?;
            Some((
                reply["p_length_mm"].as_f64()?,
                reply["n_length_mm"].as_f64()?,
            ))
        })
        .collect();
    let channels = findings
        .channels
        .iter()
        .map(|channel| {
            let members = channel["pairs"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| Some((index_of(m["p"].as_str()?)?, m["inverted"].as_bool()?)))
                .collect();
            let lengths = channel["p_length_mm"]
                .as_f64()
                .zip(channel["n_length_mm"].as_f64());
            (members, lengths)
        })
        .collect();
    Some(Measured { pairs, channels })
}

/// The board with all the new copper on it as existing copper, but for one
/// track left out, so that a bumped replacement can be checked on its own.
fn board_with(original: &Board, tracks: &[NewTrack], vias: &[NewVia], skip: usize) -> Board {
    let mut board = original.clone();
    for (i, t) in tracks.iter().enumerate() {
        if i == skip {
            continue;
        }
        if let Some(layer) = board.layer_index(&t.layer) {
            board.tracks.push(Track {
                start: t.start,
                end: t.end,
                width: t.width,
                layer,
                net: Some(t.net.clone()),
            });
        }
    }
    let all = board.all_layers();
    for v in vias {
        board.vias.push(Via {
            at: v.at,
            size: v.size,
            drill: v.drill,
            layers: all,
            net: Some(v.net.clone()),
        });
    }
    board
}

/// Lengthen a net by about `needed` mm with bumps on its longest straight
/// tracks. Returns the length the bumps add.
fn lengthen(
    original: &Board,
    rules: &Rules,
    tracks: &mut Vec<NewTrack>,
    vias: &[NewVia],
    net: &str,
    needed: f64,
) -> f64 {
    let mut remaining = needed;
    let mut candidates: Vec<(f64, usize)> = tracks
        .iter()
        .enumerate()
        .filter(|(_, t)| t.net == net)
        .map(|(i, t)| ((t.end.0 - t.start.0).hypot(t.end.1 - t.start.1), i))
        .filter(|(length, _)| *length >= MIN_PIECE_MM)
        .collect();
    candidates.sort_by(|a, b| b.0.total_cmp(&a.0));
    // Indices shift as tracks are replaced: work from the highest index
    // down within the chosen set.
    let mut chosen: Vec<(usize, Vec<NewTrack>, f64)> = Vec::new();
    for &(_, i) in candidates.iter().take(MOST_TRIES) {
        if remaining <= 0.01 {
            break;
        }
        let track = tracks[i].clone();
        let along = ((track.end.0 - track.start.0), (track.end.1 - track.start.1));
        let length = along.0.hypot(along.1);
        let left = (-along.1 / length, along.0 / length);
        let board = board_with(original, tracks, vias, i);
        'sides: for side in [left, (-left.0, -left.1)] {
            for height in HEIGHTS_MM {
                let settings = BumpSettings {
                    height_mm: height,
                    spacing_mm: 0.3,
                    min_straight_mm: 0.3,
                };
                let Some(plan) = plan_bumps(track.start, track.end, side, remaining, settings)
                else {
                    continue;
                };
                let pieces: Vec<NewTrack> = plan
                    .points
                    .windows(2)
                    .map(|w| NewTrack {
                        start: w[0],
                        end: w[1],
                        ..track.clone()
                    })
                    .collect();
                if check::check(&board, rules, &pieces, &[]).is_empty() {
                    remaining -= plan.added_mm;
                    chosen.push((i, pieces, plan.added_mm));
                    break 'sides;
                }
            }
        }
    }
    chosen.sort_by_key(|c| std::cmp::Reverse(c.0));
    let mut added = 0.0;
    for (i, pieces, gain) in chosen {
        tracks.splice(i..=i, pieces);
        added += gain;
    }
    added
}

/// Re-tune the pairs and channels that include a pair the single-net
/// router finished (`fallback_pairs`), on the final copper. Changes
/// `tracks` in place; returns a report.
#[allow(clippy::too_many_arguments)]
pub(crate) fn retune(
    text: &str,
    original: &Board,
    rules: &Rules,
    tracks: &mut Vec<NewTrack>,
    vias: &[NewVia],
    plan: &PairPlan,
    fallback_pairs: &[usize],
    max_skew: f64,
) -> Value {
    let first = original.copper.first().cloned().unwrap_or_default();
    let last = original.copper.last().cloned().unwrap_or_default();
    let text_of = |tracks: &[NewTrack]| output::add_copper(text, tracks, vias, &first, &last).ok();
    let Some(measured) = text_of(tracks).and_then(|t| measure(&t, plan)) else {
        return json!({ "error": "could not measure the routed pairs" });
    };
    // What to tune: a label, the nets of the shorter line (one per pair of
    // a channel, in chain order), and the channel or pair it is.
    let mut targets: Vec<Target> = Vec::new();
    let in_channel: Vec<bool> = (0..plan.pairs.len())
        .map(|p| {
            measured
                .channels
                .iter()
                .any(|(m, _)| m.iter().any(|&(q, _)| q == p))
        })
        .collect();
    for (c, (members, lengths)) in measured.channels.iter().enumerate() {
        let Some((p, n)) = *lengths else { continue };
        if (p - n).abs() <= max_skew || !members.iter().any(|(q, _)| fallback_pairs.contains(q)) {
            continue;
        }
        let p_shorter = p < n;
        let nets = members
            .iter()
            .map(|&(q, inverted)| {
                let (pp, nn) = &plan.pairs[q];
                if p_shorter != inverted {
                    pp.clone()
                } else {
                    nn.clone()
                }
            })
            .collect();
        targets.push((format!("channel {c}"), nets, Some(c), None));
    }
    for &q in fallback_pairs {
        if in_channel[q] {
            continue;
        }
        let Some((p, n)) = measured.pairs[q] else {
            continue;
        };
        if (p - n).abs() <= max_skew {
            continue;
        }
        let (pp, nn) = &plan.pairs[q];
        let net = if p < n { pp.clone() } else { nn.clone() };
        targets.push((format!("{pp}/{nn}"), vec![net], None, Some(q)));
    }
    let skew_of = |m: &Measured, channel: Option<usize>, pair: Option<usize>| -> Option<f64> {
        let lengths = match (channel, pair) {
            (Some(c), _) => m.channels.get(c)?.1,
            (_, Some(q)) => *m.pairs.get(q)?,
            _ => None,
        };
        lengths.map(|(p, n)| (p - n).abs())
    };
    let mut results = Vec::new();
    let mut current = measured;
    for (label, nets, channel, pair) in targets {
        let Some(before) = skew_of(&current, channel, pair) else {
            continue;
        };
        let saved = tracks.clone();
        let mut remaining = before;
        for net in &nets {
            if remaining <= max_skew / 2.0 {
                break;
            }
            remaining -= lengthen(original, rules, tracks, vias, net, remaining);
        }
        let after = text_of(tracks).and_then(|t| measure(&t, plan));
        let after_skew = after.as_ref().and_then(|m| skew_of(m, channel, pair));
        match (after, after_skew) {
            (Some(m), Some(skew)) if skew < before - 1e-6 => {
                results.push(json!({ "target": label, "skew_before_mm": mm(before), "skew_after_mm": mm(skew) }));
                current = m;
            }
            _ => {
                *tracks = saved;
                results.push(json!({ "target": label, "skew_before_mm": mm(before), "skew_after_mm": mm(before), "note": "no room for bumps that shorten the skew" }));
            }
        }
    }
    json!({ "targets": results })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::native_router::model::read_board;
    use crate::tools::native_router::planner::tests::{board_text, rules, smd};

    #[test]
    fn lengthens_a_net_with_bumps_that_keep_every_rule() {
        let board = read_board(&board_text(
            &(smd("A", (3.0, 5.0), "N") + &smd("B", (17.0, 5.0), "N")),
        ))
        .unwrap();
        // A neighbour 0.7 mm below: the bumps must keep clear of it.
        let track = |net: &str, y: f64| NewTrack {
            net: net.into(),
            layer: "F.Cu".into(),
            start: (3.0, y),
            end: (17.0, y),
            width: 0.2,
        };
        let mut tracks = vec![track("N", 5.0), track("M", 5.7)];
        let rules = rules();
        let added = lengthen(&board, &rules, &mut tracks, &[], "N", 0.6);
        assert!((added - 0.6).abs() < 1e-6, "added {added}");
        assert!(tracks.len() > 2);
        assert!(check::check(&board, &rules, &tracks, &[]).is_empty());
        let length: f64 = tracks
            .iter()
            .filter(|t| t.net == "N")
            .map(|t| (t.end.0 - t.start.0).hypot(t.end.1 - t.start.1))
            .sum();
        assert!((length - 14.6).abs() < 1e-6, "length {length}");
    }
}
