//! Measuring routed differential pairs on a board's text: per-pair and
//! per-channel skew through `diff_pair_order`'s audit (pad to pad through the
//! copper, summed end to end through AC-coupling capacitors), and how much of
//! each pair runs coupled, judged from the geometry alone so it can be
//! compared between routers.

use super::model::{read_board, Track};
use crate::tools::autoroute::{distance_to_segment, Point};
use crate::tools::diff_pair_order::{add_routed_lengths, check, net_pads, Outlines};
use crate::tools::length_tuning::board_copper;
use konnect_sexp::board::PcbConnectivityIndex;
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// Sample spacing along a track when judging coupling, in mm.
const SAMPLE_MM: f64 = 0.02;
/// How far the distance between the lines may stray from the pair pitch and
/// still count as coupled, in mm.
const PITCH_TOLERANCE_MM: f64 = 0.031;

/// Round to the micrometre.
fn mm(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

/// Length of each line of a pair, and how much of it runs beside the other
/// line at the pair's pitch on the same layer: `(total, coupled)` in mm.
pub(crate) fn coupled_length(
    tracks: &[Track],
    line: &str,
    partner: &str,
    pitch: f64,
) -> (f64, f64) {
    let partner_tracks: Vec<&Track> = tracks
        .iter()
        .filter(|t| t.net.as_deref() == Some(partner))
        .collect();
    let mut total = 0.0;
    let mut coupled = 0.0;
    for track in tracks.iter().filter(|t| t.net.as_deref() == Some(line)) {
        let length = (track.end.0 - track.start.0).hypot(track.end.1 - track.start.1);
        total += length;
        if length < 1e-9 {
            continue;
        }
        let along = (
            (track.end.0 - track.start.0) / length,
            (track.end.1 - track.start.1) / length,
        );
        let samples = (length / SAMPLE_MM).ceil().max(1.0) as usize;
        let piece = length / samples as f64;
        for k in 0..samples {
            let t = (k as f64 + 0.5) * piece;
            let p: Point = (track.start.0 + along.0 * t, track.start.1 + along.1 * t);
            let beside = partner_tracks.iter().any(|other| {
                if other.layer != track.layer {
                    return false;
                }
                let other_length = (other.end.0 - other.start.0).hypot(other.end.1 - other.start.1);
                if other_length < 1e-9 {
                    return false;
                }
                let other_along = (
                    (other.end.0 - other.start.0) / other_length,
                    (other.end.1 - other.start.1) / other_length,
                );
                let parallel = (along.0 * other_along.1 - along.1 * other_along.0).abs() < 0.05;
                // Square across from the partner: the foot of the
                // perpendicular falls on its track.
                let foot =
                    (p.0 - other.start.0) * other_along.0 + (p.1 - other.start.1) * other_along.1;
                parallel
                    && (0.0..=other_length).contains(&foot)
                    && (distance_to_segment(p, other.start, other.end) - pitch).abs()
                        <= PITCH_TOLERANCE_MM
            });
            if beside {
                coupled += piece;
            }
        }
    }
    (total, coupled)
}

/// Audit the pairs of a routed board's text: the `diff_pair_order` pair,
/// leg and channel lengths and skew, plus the coupled share of each pair at
/// `pitch` (track width plus gap). `explicit` names the pairs instead of
/// finding them by name.
pub(crate) fn audit_pairs(
    text: &str,
    explicit: Option<Vec<(String, String)>>,
    max_skew_mm: f64,
    pitch: f64,
) -> Result<Value, String> {
    let tree = konnect_sexp::parse_sexp(text).map_err(|e| format!("cannot parse board: {e}"))?;
    let index = PcbConnectivityIndex::build(&tree);
    let pads = net_pads(&index);
    let outlines = konnect_sexp::board::footprint_courtyards(&tree)
        .items
        .into_iter()
        .filter_map(|courtyard| Some((courtyard.reference?, courtyard.bbox)))
        .collect::<Outlines>();
    let mut report = check(&pads, &outlines, explicit);
    let copper = board_copper(&tree);
    let skew = add_routed_lengths(&mut report, &copper, Some(max_skew_mm));
    let board = read_board(text)?;

    let mut pairs = Vec::new();
    let mut worst_pair_skew: Option<f64> = None;
    let (mut all_total, mut all_coupled) = (0.0, 0.0);
    for pair in &report.pairs {
        let (Some(p), Some(n)) = (pair["p"].as_str(), pair["n"].as_str()) else {
            continue;
        };
        let (p_total, p_coupled) = coupled_length(&board.tracks, p, n, pitch);
        let (n_total, n_coupled) = coupled_length(&board.tracks, n, p, pitch);
        let total = p_total + n_total;
        all_total += total;
        all_coupled += p_coupled + n_coupled;
        let pair_skew = pair["skew_mm"].as_f64();
        if let Some(s) = pair_skew {
            worst_pair_skew = Some(worst_pair_skew.map_or(s, |w: f64| w.max(s)));
        }
        pairs.push(json!({
            "p": p,
            "n": n,
            "p_length_mm": pair["p_length_mm"],
            "n_length_mm": pair["n_length_mm"],
            "skew_mm": pair_skew,
            "fully_routed": pair["fully_routed"],
            "channel": pair["channel"],
            "coupled_fraction": if total > 0.0 { json!(mm((p_coupled + n_coupled) / total)) } else { Value::Null },
        }));
    }
    let mut worst_channel_skew: Option<f64> = None;
    let mut channels = Vec::new();
    for channel in &skew.channels {
        if let Some(s) = channel["skew_mm"].as_f64() {
            worst_channel_skew = Some(worst_channel_skew.map_or(s, |w: f64| w.max(s)));
        }
        channels.push(json!({
            "channel": channel["channel"],
            "pairs": channel["pairs"].as_array().map(|members| members.iter()
                .map(|m| format!("{}/{}", m["p"].as_str().unwrap_or(""), m["n"].as_str().unwrap_or("")))
                .collect::<Vec<_>>()),
            "p_length_mm": channel["p_length_mm"],
            "n_length_mm": channel["n_length_mm"],
            "skew_mm": channel["skew_mm"],
        }));
    }
    let over: BTreeMap<&str, usize> = BTreeMap::from([
        ("pairs", skew.pairs_over.len()),
        ("channels", skew.channels_over.len()),
    ]);
    Ok(json!({
        "pairs_found": report.pairs.len(),
        "twisted_legs": report.twisted.len(),
        "worst_pair_skew_mm": worst_pair_skew,
        "worst_channel_skew_mm": worst_channel_skew,
        "coupled_fraction": if all_total > 0.0 { json!(mm(all_coupled / all_total)) } else { Value::Null },
        "max_skew_mm": max_skew_mm,
        "over_max_skew": over,
        "via_barrels": copper.via_barrel_note(),
        "pairs": pairs,
        "channels": channels,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(net: &str, a: Point, b: Point) -> Track {
        Track {
            start: a,
            end: b,
            width: 0.12,
            layer: 0,
            net: Some(net.into()),
        }
    }

    #[test]
    fn coupled_length_counts_only_parallel_runs_at_the_pitch() {
        let tracks = vec![
            track("P", (0.0, 0.0), (10.0, 0.0)),
            // Beside P for the first 4 mm at the pitch, then far away.
            track("N", (0.0, 0.27), (4.0, 0.27)),
            track("N", (4.0, 0.27), (4.0, 3.0)),
            track("N", (4.0, 3.0), (10.0, 3.0)),
        ];
        let (total, coupled) = coupled_length(&tracks, "P", "N", 0.27);
        assert!((total - 10.0).abs() < 1e-9);
        assert!((coupled - 4.0).abs() < 0.05, "coupled {coupled}");
    }
}
