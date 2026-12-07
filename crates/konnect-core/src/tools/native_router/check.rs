//! An exact geometric legality check of new tracks and vias, independent of
//! the grid: clearance to other nets' copper, to holes, to the board edge and
//! to non-plated holes, hole-to-hole spacing, and rule areas. Run before
//! anything is written so that no short or clearance error ships.

use super::model::{BBox, Board};
use super::planner::{NewTrack, NewVia, Rules};
use crate::tools::autoroute::{distance_to_segment, segment_to_segment, Point};
use std::collections::{HashMap, HashSet};

/// Size of a spatial bucket in mm.
const BUCKET_MM: f64 = 1.0;

/// How far a distance may fall short of a rule before it counts (rounding
/// to the nanometre when written).
const SLACK_MM: f64 = 1e-6;

/// One rule broken by new copper.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Violation {
    /// The net whose new copper breaks the rule.
    pub net: String,
    /// The other net involved, when it is new copper too.
    pub other_net: Option<String>,
    pub what: String,
    pub at: Point,
}

/// Something new copper must keep clear of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Item {
    /// Index into the board's pads.
    Pad(usize),
    /// Index into the board's holes.
    Hole(usize),
    /// Index into the board's existing tracks.
    Track(usize),
    /// Index into the board's existing vias.
    Via(usize),
    /// Index into the new tracks.
    NewTrack(usize),
    /// Index into the new vias.
    NewVia(usize),
}

/// A uniform hash of item boxes.
struct Buckets {
    map: HashMap<(i64, i64), Vec<Item>>,
}

impl Buckets {
    fn key(v: f64) -> i64 {
        (v / BUCKET_MM).floor() as i64
    }

    fn insert(&mut self, bbox: BBox, item: Item) {
        for x in Self::key(bbox.0)..=Self::key(bbox.2) {
            for y in Self::key(bbox.1)..=Self::key(bbox.3) {
                self.map.entry((x, y)).or_default().push(item);
            }
        }
    }

    /// Items whose buckets meet a box, each once.
    fn near(&self, bbox: BBox) -> Vec<Item> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for x in Self::key(bbox.0)..=Self::key(bbox.2) {
            for y in Self::key(bbox.1)..=Self::key(bbox.3) {
                for item in self.map.get(&(x, y)).into_iter().flatten() {
                    if seen.insert(*item) {
                        out.push(*item);
                    }
                }
            }
        }
        out
    }
}

/// Box of a segment grown by a margin.
fn segment_box(a: Point, b: Point, margin: f64) -> BBox {
    (
        a.0.min(b.0) - margin,
        a.1.min(b.1) - margin,
        a.0.max(b.0) + margin,
        a.1.max(b.1) + margin,
    )
}

/// Check new tracks and vias against the board and each other.
pub(crate) fn check(
    board: &Board,
    rules: &Rules,
    tracks: &[NewTrack],
    vias: &[NewVia],
) -> Vec<Violation> {
    let reach = rules
        .clearance
        .max(rules.edge_clearance)
        .max(rules.hole_clearance)
        .max(rules.hole_to_hole)
        + rules.via_size;
    let mut buckets = Buckets {
        map: HashMap::new(),
    };
    for (i, pad) in board.pads.iter().enumerate() {
        buckets.insert(pad.shape.bbox(), Item::Pad(i));
    }
    for (i, hole) in board.holes.iter().enumerate() {
        buckets.insert(hole.shape.bbox(), Item::Hole(i));
    }
    for (i, t) in board.tracks.iter().enumerate() {
        buckets.insert(segment_box(t.start, t.end, t.width / 2.0), Item::Track(i));
    }
    for (i, v) in board.vias.iter().enumerate() {
        buckets.insert(segment_box(v.at, v.at, v.size / 2.0), Item::Via(i));
    }
    for (i, t) in tracks.iter().enumerate() {
        buckets.insert(
            segment_box(t.start, t.end, t.width / 2.0),
            Item::NewTrack(i),
        );
    }
    for (i, v) in vias.iter().enumerate() {
        buckets.insert(segment_box(v.at, v.at, v.size / 2.0), Item::NewVia(i));
    }
    let foreign = |mine: &str, other: &Option<String>| other.as_deref() != Some(mine);
    let mut found = Vec::new();
    let mut report = |net: &str, other: Option<&str>, what: String, at: Point| {
        found.push(Violation {
            net: net.to_string(),
            other_net: other.map(str::to_string),
            what,
            at,
        });
    };

    for (i, t) in tracks.iter().enumerate() {
        let half = t.width / 2.0;
        let Some(layer) = board.layer_index(&t.layer) else {
            report(&t.net, None, format!("unknown layer {}", t.layer), t.start);
            continue;
        };
        let bit = 1u64 << layer;
        let near = |d: f64, need: f64| d < need - SLACK_MM;
        for item in buckets.near(segment_box(t.start, t.end, half + reach)) {
            match item {
                Item::Pad(p) => {
                    let pad = &board.pads[p];
                    if pad.layers & bit != 0
                        && foreign(&t.net, &pad.net)
                        && near(
                            pad.shape.segment_distance(t.start, t.end),
                            rules.clearance + half,
                        )
                    {
                        report(
                            &t.net,
                            None,
                            format!("track too close to pad {}", pad.label),
                            t.start,
                        );
                    }
                }
                Item::Hole(h) => {
                    let hole = &board.holes[h];
                    let need = if hole.npth {
                        rules.edge_clearance
                    } else if foreign(&t.net, &hole.net) {
                        rules.hole_clearance
                    } else {
                        continue;
                    };
                    if near(hole.shape.segment_distance(t.start, t.end), need + half) {
                        report(&t.net, None, "track too close to a hole".into(), t.start);
                    }
                }
                Item::Track(k) => {
                    let other = &board.tracks[k];
                    if other.layer == layer
                        && foreign(&t.net, &other.net)
                        && near(
                            segment_to_segment(t.start, t.end, other.start, other.end),
                            rules.clearance + half + other.width / 2.0,
                        )
                    {
                        report(&t.net, None, "track too close to a track".into(), t.start);
                    }
                }
                Item::Via(k) => {
                    let via = &board.vias[k];
                    if via.layers & bit != 0
                        && foreign(&t.net, &via.net)
                        && near(
                            distance_to_segment(via.at, t.start, t.end),
                            rules.clearance + half + via.size / 2.0,
                        )
                    {
                        report(&t.net, None, "track too close to a via".into(), t.start);
                    }
                }
                Item::NewTrack(k) => {
                    let other = &tracks[k];
                    if k > i
                        && other.layer == t.layer
                        && other.net != t.net
                        && near(
                            segment_to_segment(t.start, t.end, other.start, other.end),
                            rules.clearance + half + other.width / 2.0,
                        )
                    {
                        report(
                            &t.net,
                            Some(&other.net),
                            "two new tracks too close".into(),
                            t.start,
                        );
                    }
                }
                Item::NewVia(k) => {
                    let via = &vias[k];
                    if via.net != t.net
                        && near(
                            distance_to_segment(via.at, t.start, t.end),
                            (rules.clearance + via.size / 2.0)
                                .max(rules.hole_clearance + via.drill / 2.0)
                                + half,
                        )
                    {
                        report(
                            &t.net,
                            Some(&via.net),
                            "new track too close to a new via".into(),
                            t.start,
                        );
                    }
                }
            }
        }
        for &(a, b) in &board.edges {
            if near(
                segment_to_segment(t.start, t.end, a, b),
                rules.edge_clearance + half,
            ) {
                report(
                    &t.net,
                    None,
                    "track too close to the board edge".into(),
                    t.start,
                );
                break;
            }
        }
        if !board.on_board(t.start) || !board.on_board(t.end) {
            report(&t.net, None, "track off the board".into(), t.start);
        }
        for keepout in &board.keepouts {
            if keepout.no_tracks
                && keepout.layers & bit != 0
                && near(keepout.segment_distance(t.start, t.end), half)
            {
                report(&t.net, None, "track in a rule area".into(), t.start);
            }
        }
    }

    for (i, v) in vias.iter().enumerate() {
        let r = v.size / 2.0;
        let hole = v.drill / 2.0;
        let near = |d: f64, need: f64| d < need - SLACK_MM;
        for item in buckets.near(segment_box(v.at, v.at, r + reach)) {
            match item {
                Item::Pad(p) => {
                    let pad = &board.pads[p];
                    if pad.layers != 0
                        && foreign(&v.net, &pad.net)
                        && near(pad.shape.distance(v.at), rules.clearance + r)
                    {
                        report(
                            &v.net,
                            None,
                            format!("via too close to pad {}", pad.label),
                            v.at,
                        );
                    }
                }
                Item::Hole(h) => {
                    let other = &board.holes[h];
                    let d = other.shape.distance(v.at);
                    let copper = if other.npth {
                        rules.edge_clearance
                    } else if foreign(&v.net, &other.net) {
                        rules.hole_clearance
                    } else {
                        0.0
                    };
                    if near(d, copper + r) || near(d, rules.hole_to_hole + hole) {
                        report(&v.net, None, "via too close to a hole".into(), v.at);
                    }
                }
                Item::Track(k) => {
                    let t = &board.tracks[k];
                    if foreign(&v.net, &t.net)
                        && near(
                            distance_to_segment(v.at, t.start, t.end),
                            rules.clearance + r + t.width / 2.0,
                        )
                    {
                        report(&v.net, None, "via too close to a track".into(), v.at);
                    }
                }
                Item::Via(k) => {
                    let other = &board.vias[k];
                    let d = (other.at.0 - v.at.0).hypot(other.at.1 - v.at.1);
                    let copper = foreign(&v.net, &other.net)
                        && near(d, rules.clearance + r + other.size / 2.0);
                    if copper || near(d, rules.hole_to_hole + hole + other.drill / 2.0) {
                        report(&v.net, None, "via too close to a via".into(), v.at);
                    }
                }
                Item::NewTrack(_) => {}
                Item::NewVia(k) => {
                    let other = &vias[k];
                    if k <= i {
                        continue;
                    }
                    let d = (other.at.0 - v.at.0).hypot(other.at.1 - v.at.1);
                    let copper =
                        other.net != v.net && near(d, rules.clearance + r + other.size / 2.0);
                    if copper || near(d, rules.hole_to_hole + hole + other.drill / 2.0) {
                        report(
                            &v.net,
                            Some(&other.net),
                            "two new vias too close".into(),
                            v.at,
                        );
                    }
                }
            }
        }
        for &(a, b) in &board.edges {
            if near(distance_to_segment(v.at, a, b), rules.edge_clearance + r) {
                report(&v.net, None, "via too close to the board edge".into(), v.at);
                break;
            }
        }
        if !board.on_board(v.at) {
            report(&v.net, None, "via off the board".into(), v.at);
        }
        for keepout in &board.keepouts {
            if keepout.no_vias && near(keepout.distance(v.at), r) {
                report(&v.net, None, "via in a rule area".into(), v.at);
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::native_router::model::read_board;
    use crate::tools::native_router::planner::tests::{board_text, rules, smd};

    fn track(net: &str, a: Point, b: Point) -> NewTrack {
        NewTrack {
            net: net.into(),
            layer: "F.Cu".into(),
            start: a,
            end: b,
            width: 0.2,
        }
    }

    #[test]
    fn finds_shorts_and_clearance_errors() {
        let board = read_board(&board_text(&smd("A", (5.0, 5.0), "P"))).unwrap();
        let rules = rules();
        // Clear of the pad: edge at 5.4, track edge at 5.4 + 0.2 = 5.6.
        let fine = track("N", (5.7, 2.0), (5.7, 8.0));
        assert!(check(&board, &rules, &[fine], &[]).is_empty());
        let close = track("N", (5.65, 2.0), (5.65, 8.0));
        let found = check(&board, &rules, &[close], &[]);
        assert_eq!(found.len(), 1);
        assert!(found[0].what.contains("pad A.1"));
        // Same net may touch.
        let own = track("P", (5.0, 5.0), (5.0, 8.0));
        assert!(check(&board, &rules, &[own], &[]).is_empty());
        // Two new tracks of different nets crossing.
        let a = track("N", (8.0, 2.0), (8.0, 8.0));
        let b = track("M", (7.0, 5.0), (9.0, 5.0));
        let found = check(&board, &rules, &[a, b], &[]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].other_net.as_deref(), Some("M"));
    }

    #[test]
    fn checks_vias_edges_and_holes() {
        let board = read_board(&board_text("")).unwrap();
        let rules = rules();
        let via = |net: &str, at: Point| NewVia {
            net: net.into(),
            at,
            size: 0.6,
            drill: 0.3,
        };
        assert!(check(&board, &rules, &[], &[via("N", (10.0, 5.0))]).is_empty());
        // 0.5 from the edge: via edge 0.2 from it, under 0.3.
        assert_eq!(
            check(&board, &rules, &[], &[via("N", (10.0, 0.5))]).len(),
            1
        );
        // Same-net vias still keep hole to hole: centres 0.5 apart leave 0.2.
        let pair = [via("N", (10.0, 5.0)), via("N", (10.5, 5.0))];
        assert_eq!(check(&board, &rules, &[], &pair).len(), 1);
        // A track off the board.
        let off = track("N", (-1.0, 5.0), (2.0, 5.0));
        assert!(!check(&board, &rules, &[off], &[]).is_empty());
    }
}
