//! `audit_diff_pair_order`: differential pairs whose P and N lines swap sides
//! between two parts, so the routed pair has to cross itself.
//!
//! A pair runs between "sites": a part with pads on both lines (an IC, a
//! connector, a common-mode choke), or two series parts side by side, one in
//! each line (AC-coupling capacitors, series resistors). Travelling from one
//! site to the next, P should be on the same side of N at both ends. Where it
//! is not, the two tracks must cross, which costs vias on one line. Two series
//! parts placed in the opposite order to the pins either side twist both legs
//! next to them; swapping the two parts untwists both.

use crate::mcp::{error::ToolErrorKind, protocol::CallToolResult};
use crate::tools::length_tuning::{board_copper, routed_path, BoardCopper};
use crate::tools::{get_path, invalid_arg, ToolContext};
use anyhow::Result;
use konnect_sexp::board::{PcbConnectivityIndex, Side};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// A position or direction on the board, in mm.
type Point = (f64, f64);

/// A pad by part reference and pad number.
type PadKey = (String, String);

/// A pad with a net.
#[derive(Debug, Clone)]
pub(crate) struct NetPad {
    /// Reference of the part the pad belongs to.
    pub reference: String,
    /// Pad number.
    pub number: String,
    pub net: String,
    pub position: Point,
    /// The pad is on the back of the board.
    pub on_back: bool,
}

/// The pads of a parsed board, with their nets.
pub(crate) fn net_pads(index: &PcbConnectivityIndex) -> Vec<NetPad> {
    index
        .nets()
        .into_iter()
        .flat_map(|net| {
            index.pads_of_net(net).iter().map(move |site| NetPad {
                reference: site.reference.clone(),
                number: site.pad_number.clone(),
                net: net.to_string(),
                position: site.at,
                on_back: site.layer_side == Side::Back,
            })
        })
        .collect()
}

/// The N line's name for a P line's, by KiCad's suffixes (`+`/`-`, `P`/`N`)
/// and USB's `DP`/`DM`.
fn partners(name: &str) -> Vec<String> {
    let mut names = Vec::new();
    if let Some(base) = name.strip_suffix("DP") {
        names.push(format!("{base}DM"));
    }
    for (p_suffix, n_suffix) in [('+', '-'), ('P', 'N'), ('p', 'n')] {
        if let Some(base) = name.strip_suffix(p_suffix) {
            if !base.is_empty() {
                names.push(format!("{base}{n_suffix}"));
            }
        }
    }
    names
}

/// Pairs found by name, as (P, N).
pub(crate) fn pairs_by_name(nets: &BTreeSet<String>) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    let mut used = BTreeSet::new();
    for net in nets {
        if used.contains(net) {
            continue;
        }
        if let Some(partner) = partners(net)
            .into_iter()
            .find(|partner| nets.contains(partner) && !used.contains(partner))
        {
            used.insert(net.clone());
            used.insert(partner.clone());
            pairs.push((net.clone(), partner));
        }
    }
    pairs
}

/// One pad of a two-pad part.
#[derive(Debug, Clone)]
struct SeriesEnd {
    net: String,
    position: Point,
    on_back: bool,
    number: String,
}

/// A two-pad part whose pads are on different nets, so it can sit in series
/// in one line of a pair.
#[derive(Debug, Clone)]
struct Series {
    reference: String,
    ends: [SeriesEnd; 2],
}

/// Every part with exactly two pads on two different nets.
fn two_pad_parts(pads: &[NetPad]) -> Vec<Series> {
    let mut by_part: BTreeMap<&str, Vec<&NetPad>> = BTreeMap::new();
    for pad in pads {
        by_part.entry(&pad.reference).or_default().push(pad);
    }
    let end_of = |pad: &NetPad| SeriesEnd {
        net: pad.net.clone(),
        position: pad.position,
        on_back: pad.on_back,
        number: pad.number.clone(),
    };
    by_part
        .into_iter()
        .filter_map(|(reference, part_pads)| {
            let [first, second] = part_pads.as_slice() else {
                return None;
            };
            (first.net != second.net).then(|| Series {
                reference: reference.to_string(),
                ends: [end_of(first), end_of(second)],
            })
        })
        .collect()
}

impl Series {
    /// Index into `ends` of the pad on `net` (the second when neither is).
    fn end_index(&self, net: &str) -> usize {
        usize::from(self.ends[0].net != net)
    }

    /// Reference and pad number of the pad on `net`.
    fn pad_key(&self, net: &str) -> PadKey {
        (
            self.reference.clone(),
            self.ends[self.end_index(net)].number.clone(),
        )
    }

    /// `REF.pad` of the pad on `net`.
    fn pin(&self, net: &str) -> String {
        format!(
            "{}.{}",
            self.reference,
            self.ends[self.end_index(net)].number
        )
    }

    /// From the far end's pad to the pad on `net`.
    fn axis(&self, net: &str) -> Point {
        let near = self.end_index(net);
        let (near, far) = (&self.ends[near].position, &self.ends[1 - near].position);
        (near.0 - far.0, near.1 - far.1)
    }

    /// The position of the pad on `net` and the net at the other end.
    fn pad_on(&self, net: &str) -> Option<(Point, &str)> {
        let [first, second] = &self.ends;
        if first.net == net {
            Some((first.position, &second.net))
        } else if second.net == net {
            Some((second.position, &first.net))
        } else {
            None
        }
    }
}

/// Where the two lines of a pair meet copper side by side.
#[derive(Debug, Clone)]
struct Site {
    parts: Vec<String>,
    /// `REF.pad` on the P line, then the N line.
    pins: [String; 2],
    /// The same pads as (reference, pad number).
    pads: [PadKey; 2],
    /// Position of the P line's pad.
    p_position: Point,
    /// Position of the N line's pad.
    n_position: Point,
    on_back: bool,
    /// The direction the pair leaves the site in, when the parts say so:
    /// outward from an IC's middle, along a series part's axis.
    exit: Option<Point>,
    /// The series-part pair this site is one end of.
    link: Option<usize>,
}

impl Site {
    /// Halfway between the P and N pads.
    fn middle(&self) -> Point {
        (
            (self.p_position.0 + self.n_position.0) / 2.0,
            (self.p_position.1 + self.n_position.1) / 2.0,
        )
    }

    fn json(&self) -> Value {
        let middle = self.middle();
        json!({
            "parts": self.parts,
            "p_pin": self.pins[0],
            "n_pin": self.pins[1],
            "x": (middle.0 * 1000.0).round() / 1000.0,
            "y": (middle.1 * 1000.0).round() / 1000.0,
            "side": if self.on_back { "back" } else { "front" },
        })
    }
}

/// Two series parts, one in each line, joining one pair to another.
#[derive(Debug, Clone)]
pub(crate) struct Link {
    pub(crate) parts: [String; 2],
    /// Index of the pair on the near side of the parts.
    pub(crate) first_pair: usize,
    /// Index of the pair on the far side.
    pub(crate) second_pair: usize,
    /// The first pair's P line carries on as the second pair's P line;
    /// false when the parts join it to the second pair's N line.
    pub(crate) same_polarity: bool,
}

/// What the audit found.
#[derive(Debug, Default)]
pub(crate) struct Report {
    /// Every pair checked, with how it was found.
    pub pairs: Vec<Value>,
    pub legs_checked: usize,
    /// Legs where P and N swap sides.
    pub twisted: Vec<Value>,
    /// Series parts to swap, each fixing every leg next to it.
    pub swaps: Vec<Value>,
    /// Legs whose pads sit in line with the travel, so not judged.
    pub undetermined: Vec<Value>,
    /// Pairs with fewer than two sites, so no leg to judge.
    pub one_site: Vec<Value>,
    /// Every leg checked, judged or not, for measuring routed lengths.
    pub legs: Vec<Leg>,
    /// Series-part links joining one pair to the next.
    pub links: Vec<Link>,
}

/// One leg of a pair: from one site to the next.
#[derive(Debug, Clone)]
pub(crate) struct Leg {
    /// Index into `Report::pairs`.
    pub pair: usize,
    pub p_net: String,
    pub n_net: String,
    /// P and N pads at the leg's start, then at its end.
    pub from: [PadKey; 2],
    pub to: [PadKey; 2],
    /// `REF.pad` of the P and N pads at the start, then at the end.
    pub from_pins: [String; 2],
    pub to_pins: [String; 2],
}

/// The vector scaled to length one; `None` when it is too short to have a
/// direction.
fn unit_vector(vector: Point) -> Option<Point> {
    let length = vector.0.hypot(vector.1);
    (length > 1e-9).then(|| (vector.0 / length, vector.1 / length))
}

/// Which side of the direction of travel P lies on, as a sine; near zero
/// when the two pads sit in line with the travel.
fn side_of(direction: Point, site: &Site) -> f64 {
    let across = (
        site.p_position.0 - site.n_position.0,
        site.p_position.1 - site.n_position.1,
    );
    // The cross product of travel and N-to-P, over both lengths: the sine of
    // the angle between them. Its sign says left or right.
    let cross = direction.0 * across.1 - direction.1 * across.0;
    cross / (direction.0.hypot(direction.1) * across.0.hypot(across.1)).max(1e-12)
}

/// Below this |sine| the order of P and N across the direction of travel is
/// not called either way.
const IN_LINE: f64 = 0.25;

/// Footprint courtyard boxes `(min_x, min_y, max_x, max_y)` by reference.
pub(crate) type Outlines = BTreeMap<String, (f64, f64, f64, f64)>;

/// How far a ray from `from` along `direction` runs before leaving `outline`;
/// `None` when `from` is not inside it.
fn to_edge(outline: (f64, f64, f64, f64), from: Point, direction: Point) -> Option<f64> {
    let (min_x, min_y, max_x, max_y) = outline;
    if from.0 < min_x || from.0 > max_x || from.1 < min_y || from.1 > max_y {
        return None;
    }
    // Along one axis: how many direction lengths to the side it heads for.
    let along = |start: f64, step: f64, low: f64, high: f64| {
        if step > 1e-12 {
            (high - start) / step
        } else if step < -1e-12 {
            (low - start) / step
        } else {
            f64::INFINITY
        }
    };
    Some(along(from.0, direction.0, min_x, max_x).min(along(from.1, direction.1, min_y, max_y)))
}

/// Count of pads on each net.
fn pad_counts(pads: &[NetPad]) -> BTreeMap<&str, usize> {
    pads.iter()
        .fold(BTreeMap::<&str, usize>::new(), |mut counts, pad| {
            *counts.entry(&pad.net).or_default() += 1;
            counts
        })
}

/// Pairs carried on through series parts: when P and N each pass through a
/// two-pad part onto nets not yet paired, and those two nets meet again at a
/// common part, they are the same pair. Repeats up to three times so a pair
/// can be followed through a chain of parts. Each new pair is appended to
/// `pairs`, with `true` in `derived`.
fn follow_through_series(
    pairs: &mut Vec<(String, String)>,
    derived: &mut Vec<bool>,
    pads: &[NetPad],
    series: &[Series],
) {
    let pad_count = pad_counts(pads);
    let parts_on = |net: &str| {
        pads.iter()
            .filter(|pad| pad.net == net)
            .map(|pad| pad.reference.as_str())
            .collect::<BTreeSet<_>>()
    };
    for _ in 0..3 {
        let paired = pairs
            .iter()
            .flat_map(|(p_net, n_net)| [p_net.clone(), n_net.clone()])
            .collect::<BTreeSet<_>>();
        let mut found = Vec::new();
        for (p_net, n_net) in pairs.iter() {
            for p_part in series.iter().filter(|part| part.pad_on(p_net).is_some()) {
                let (_, p_out) = p_part.pad_on(p_net).unwrap();
                for n_part in series.iter().filter(|part| part.pad_on(n_net).is_some()) {
                    let (_, n_out) = n_part.pad_on(n_net).unwrap();
                    // Signal nets that end at a common part, not a pull-up and a
                    // pull-down onto two power nets.
                    if p_part.reference != n_part.reference
                        && p_out != n_out
                        && !paired.contains(p_out)
                        && !paired.contains(n_out)
                        && pad_count.get(p_out).is_some_and(|count| *count <= 6)
                        && pad_count.get(n_out).is_some_and(|count| *count <= 6)
                        && parts_on(p_out)
                            .intersection(&parts_on(n_out))
                            .any(|part| *part != p_part.reference && *part != n_part.reference)
                    {
                        found.push((p_out.to_string(), n_out.to_string()));
                    }
                }
            }
        }
        found.sort();
        found.dedup();
        if found.is_empty() {
            break;
        }
        derived.extend(found.iter().map(|_| true));
        pairs.extend(found);
    }
}

/// The way a pair leaves a part through its P and N pads, if the part says
/// so. The pair leaves square to the line between the two pads; of the two
/// ways that could be, take the one through the nearer edge of the part's
/// courtyard (a connector's back row leaves the same way as its front row),
/// else the one away from the middle of the part's pads.
pub(crate) fn exit_direction(
    outline: Option<&(f64, f64, f64, f64)>,
    part_pads: &[&NetPad],
    p_pad: &NetPad,
    n_pad: &NetPad,
) -> Option<Point> {
    let middle = (
        (p_pad.position.0 + n_pad.position.0) / 2.0,
        (p_pad.position.1 + n_pad.position.1) / 2.0,
    );
    // N-to-P turned a quarter turn.
    let square = unit_vector((
        -(p_pad.position.1 - n_pad.position.1),
        p_pad.position.0 - n_pad.position.0,
    ))?;
    let opposite = (-square.0, -square.1);
    // Only decided by the courtyard when one edge is at least 0.2 mm nearer.
    let by_outline = outline.and_then(|outline| {
        let ahead = to_edge(*outline, middle, square)?;
        let behind = to_edge(*outline, middle, opposite)?;
        Some(
            ((behind - ahead).abs() >= 0.2).then_some(if ahead < behind {
                square
            } else {
                opposite
            }),
        )
    });
    by_outline.unwrap_or_else(|| {
        let count = part_pads.len() as f64;
        let part_middle = (
            part_pads.iter().map(|pad| pad.position.0).sum::<f64>() / count,
            part_pads.iter().map(|pad| pad.position.1).sum::<f64>() / count,
        );
        // How far the pins sit from the part's middle, along `square`.
        let outward = square.0 * (middle.0 - part_middle.0) + square.1 * (middle.1 - part_middle.1);
        (outward.abs() >= 0.05).then(|| (square.0 * outward.signum(), square.1 * outward.signum()))
    })
}

/// Per pair, the parts with pads on both its lines, each as a list of ports.
///
/// Each site is one or more ports: a part with several pins on each line (a
/// flow-through protection part, a USB-C receptacle) offers each P pin with
/// its nearest N pin, and each leg is judged at the port facing it.
fn part_sites(
    pads: &[NetPad],
    outlines: &Outlines,
    pairs: &[(String, String)],
) -> Vec<Vec<Vec<Site>>> {
    let mut sites: Vec<Vec<Vec<Site>>> = vec![Vec::new(); pairs.len()];
    let mut by_part: BTreeMap<&str, Vec<&NetPad>> = BTreeMap::new();
    for pad in pads {
        by_part.entry(&pad.reference).or_default().push(pad);
    }
    for (reference, part_pads) in &by_part {
        for (pair_index, (p_net, n_net)) in pairs.iter().enumerate() {
            let mut ports = Vec::new();
            for p_pad in part_pads.iter().filter(|pad| &pad.net == p_net) {
                let Some(n_pad) =
                    part_pads
                        .iter()
                        .filter(|pad| &pad.net == n_net)
                        .min_by(|a, b| {
                            let to_p_pad = |pad: &&&NetPad| {
                                (p_pad.position.0 - pad.position.0)
                                    .hypot(p_pad.position.1 - pad.position.1)
                            };
                            to_p_pad(a).total_cmp(&to_p_pad(b))
                        })
                else {
                    continue;
                };
                let exit = exit_direction(outlines.get(*reference), part_pads, p_pad, n_pad);
                ports.push(Site {
                    parts: vec![reference.to_string()],
                    pins: [
                        format!("{reference}.{}", p_pad.number),
                        format!("{reference}.{}", n_pad.number),
                    ],
                    pads: [
                        (reference.to_string(), p_pad.number.clone()),
                        (reference.to_string(), n_pad.number.clone()),
                    ],
                    p_position: p_pad.position,
                    n_position: n_pad.position,
                    on_back: p_pad.on_back,
                    exit,
                    link: None,
                });
            }
            if !ports.is_empty() {
                sites[pair_index].push(ports);
            }
        }
    }
    sites
}

/// Two series parts side by side, one per line, make a site at each end: one
/// on the pair they come from and one on the pair they lead to. Adds those
/// sites to `sites` and returns the links.
fn series_links(
    pairs: &[(String, String)],
    series: &[Series],
    sites: &mut [Vec<Vec<Site>>],
) -> Vec<Link> {
    // Each net in a pair: (pair index, whether it is the P line).
    let pair_of = pairs
        .iter()
        .enumerate()
        .flat_map(|(pair_index, (p_net, n_net))| {
            [
                (p_net.clone(), (pair_index, true)),
                (n_net.clone(), (pair_index, false)),
            ]
        })
        .collect::<BTreeMap<_, _>>();
    let mut links = Vec::new();
    for (first_pair, (p_net, n_net)) in pairs.iter().enumerate() {
        for p_part in series.iter() {
            let Some((p_part_at, p_out)) = p_part.pad_on(p_net) else {
                continue;
            };
            let Some(&(second_pair, _)) = pair_of.get(p_out) else {
                continue;
            };
            if second_pair == first_pair {
                continue;
            }
            for n_part in series
                .iter()
                .filter(|part| part.reference != p_part.reference)
            {
                let Some((n_part_at, n_out)) = n_part.pad_on(n_net) else {
                    continue;
                };
                if pair_of.get(n_out).map(|(pair, _)| *pair) != Some(second_pair) || n_out == p_out
                {
                    continue;
                }
                // Each link once, from its lower-numbered pair.
                if second_pair < first_pair {
                    continue;
                }
                let link = links.len();
                links.push(Link {
                    parts: [p_part.reference.clone(), n_part.reference.clone()],
                    first_pair,
                    second_pair,
                    same_polarity: p_out == pairs[second_pair].0,
                });
                let parts = vec![p_part.reference.clone(), n_part.reference.clone()];
                let on_back = p_part.ends[0].on_back;
                // The pair leaves along the two parts' axes, towards this pair.
                sites[first_pair].push(vec![Site {
                    parts: parts.clone(),
                    pins: [p_part.pin(p_net), n_part.pin(n_net)],
                    pads: [p_part.pad_key(p_net), n_part.pad_key(n_net)],
                    p_position: p_part_at,
                    n_position: n_part_at,
                    on_back,
                    exit: unit_vector((
                        p_part.axis(p_net).0 + n_part.axis(n_net).0,
                        p_part.axis(p_net).1 + n_part.axis(n_net).1,
                    )),
                    link: Some(link),
                }]);
                // On the second pair, its P line is whichever of the two it holds.
                let (second_p, _) = &pairs[second_pair];
                let (second_p_at, second_n_at, second_pins, second_pads) = if p_out == second_p {
                    (
                        p_part.pad_on(p_out).unwrap().0,
                        n_part.pad_on(n_out).unwrap().0,
                        [p_part.pin(p_out), n_part.pin(n_out)],
                        [p_part.pad_key(p_out), n_part.pad_key(n_out)],
                    )
                } else {
                    (
                        n_part.pad_on(n_out).unwrap().0,
                        p_part.pad_on(p_out).unwrap().0,
                        [n_part.pin(n_out), p_part.pin(p_out)],
                        [n_part.pad_key(n_out), p_part.pad_key(p_out)],
                    )
                };
                sites[second_pair].push(vec![Site {
                    parts,
                    pins: second_pins,
                    pads: second_pads,
                    p_position: second_p_at,
                    n_position: second_n_at,
                    on_back,
                    exit: unit_vector((
                        p_part.axis(p_out).0 + n_part.axis(n_out).0,
                        p_part.axis(p_out).1 + n_part.axis(n_out).1,
                    )),
                    link: Some(link),
                }]);
            }
        }
    }
    links
}

/// The middle of a site's ports.
fn ports_centre(ports: &[Site]) -> Point {
    let count = ports.len() as f64;
    (
        ports.iter().map(|port| port.middle().0).sum::<f64>() / count,
        ports.iter().map(|port| port.middle().1).sum::<f64>() / count,
    )
}

/// Index of the port nearest to `towards`.
fn port_facing(ports: &[Site], towards: Point) -> usize {
    (0..ports.len())
        .min_by(|&a, &b| {
            let distance = |port: usize| {
                let middle = ports[port].middle();
                (middle.0 - towards.0).hypot(middle.1 - towards.1)
            };
            distance(a).total_cmp(&distance(b))
        })
        .unwrap_or(0)
}

/// Find the pairs, their sites and the legs between them, and judge whether
/// P and N keep their sides along each leg.
pub(crate) fn check(
    pads: &[NetPad],
    outlines: &Outlines,
    explicit: Option<Vec<(String, String)>>,
) -> Report {
    let nets = pads
        .iter()
        .map(|pad| pad.net.clone())
        .collect::<BTreeSet<_>>();
    let mut pairs = explicit.unwrap_or_else(|| pairs_by_name(&nets));
    // Per pair, whether it was found through series parts, not by name.
    let mut derived = vec![false; pairs.len()];
    let series = two_pad_parts(pads);

    // A pair carried on through two series parts onto nets that are not named
    // as a pair is still that pair.
    follow_through_series(&mut pairs, &mut derived, pads, &series);

    let mut sites = part_sites(pads, outlines, &pairs);
    let links = series_links(&pairs, &series, &mut sites);

    let mut report = Report::default();
    // Per link, the verdict of every leg touching each of its two sites.
    let mut link_legs: BTreeMap<usize, Vec<bool>> = BTreeMap::new();
    // Each twisted leg, with the links at its two ends.
    let mut leg_findings: Vec<(Vec<usize>, Value)> = Vec::new();
    for (pair_index, (p_net, n_net)) in pairs.iter().enumerate() {
        report.pairs.push(json!({
            "p": p_net,
            "n": n_net,
            "sites": sites[pair_index].len(),
            "found_by": if derived[pair_index] { "series parts from a named pair" } else { "net names" },
        }));
        let pair_sites = &sites[pair_index];
        if pair_sites.len() < 2 {
            report
                .one_site
                .push(json!({ "p": p_net, "n": n_net, "sites": pair_sites.len() }));
            continue;
        }
        // The legs: the shortest tree joining the sites, which is how the pair
        // would be routed site to site. Grown one site at a time by the
        // shortest step from a joined site to one not yet joined.
        let mut joined = vec![false; pair_sites.len()];
        joined[0] = true;
        for _ in 1..pair_sites.len() {
            let (from, to) = (0..pair_sites.len())
                .filter(|&site| joined[site])
                .flat_map(|site| {
                    (0..pair_sites.len())
                        .filter(|&other| !joined[other])
                        .map(move |other| (site, other))
                })
                .min_by(|&(from_a, to_a), &(from_b, to_b)| {
                    let distance = |from: usize, to: usize| {
                        let (start, end) = (
                            ports_centre(&pair_sites[from]),
                            ports_centre(&pair_sites[to]),
                        );
                        (start.0 - end.0).hypot(start.1 - end.1)
                    };
                    distance(from_a, to_a).total_cmp(&distance(from_b, to_b))
                })
                .expect("an unjoined site remains");
            joined[to] = true;
            report.legs_checked += 1;
            let from_port =
                &pair_sites[from][port_facing(&pair_sites[from], ports_centre(&pair_sites[to]))];
            let to_port = &pair_sites[to][port_facing(&pair_sites[to], from_port.middle())];
            report.legs.push(Leg {
                pair: pair_index,
                p_net: p_net.clone(),
                n_net: n_net.clone(),
                from: from_port.pads.clone(),
                to: to_port.pads.clone(),
                from_pins: from_port.pins.clone(),
                to_pins: to_port.pins.clone(),
            });
            let (from_middle, to_middle) = (from_port.middle(), to_port.middle());
            // Leaving the first site and arriving at the second, P keeps to
            // one side of the pair unless the two lines cross. A site's exit
            // points out of it, so arriving runs against the second's exit;
            // with no exit, the straight line between the sites stands in.
            let direction = (to_middle.0 - from_middle.0, to_middle.1 - from_middle.1);
            let leaving = from_port.exit.unwrap_or(direction);
            let arriving = to_port.exit.map_or(direction, |exit| (-exit.0, -exit.1));
            let (side_leaving, side_arriving) =
                (side_of(leaving, from_port), side_of(arriving, to_port));
            let leg =
                json!({ "p": p_net, "n": n_net, "from": from_port.json(), "to": to_port.json() });
            let leg_links = [from_port.link, to_port.link];
            if side_leaving.abs() < IN_LINE || side_arriving.abs() < IN_LINE {
                report.undetermined.push(leg);
                for link in leg_links.into_iter().flatten() {
                    link_legs.entry(link).or_default().push(false);
                }
                continue;
            }
            let twisted = (side_leaving > 0.0) != (side_arriving > 0.0);
            for link in leg_links.into_iter().flatten() {
                link_legs.entry(link).or_default().push(twisted);
            }
            if twisted {
                let mut finding = leg;
                finding["layer_change"] = json!(from_port.on_back != to_port.on_back);
                let touching = leg_links.into_iter().flatten().collect();
                leg_findings.push((touching, finding));
            }
        }
    }

    // A link whose every leg is twisted is fixed by swapping its two parts.
    let fixes = link_legs
        .iter()
        .filter(|(link, legs)| {
            let link = &links[**link];
            legs.len() >= 2
                && legs.iter().all(|twisted| *twisted)
                && link.first_pair != link.second_pair
        })
        .map(|(link, legs)| (*link, legs.len()))
        .collect::<BTreeMap<_, _>>();
    for (link, legs) in &fixes {
        let parts = &links[*link].parts;
        report.swaps.push(json!({
            "parts": parts,
            "untwists_legs": legs,
            "recommendation": format!(
                "Swap the positions of {} and {}: they are in the opposite order to the pins \
                 on both sides, so each leg next to them has to cross over",
                parts[0], parts[1]
            ),
        }));
    }
    for (touching, mut finding) in leg_findings {
        let swap = touching.iter().find(|link| fixes.contains_key(link));
        finding["recommendation"] = json!(match swap {
            Some(link) => format!(
                "Fixed by swapping {} and {} (see swaps)",
                links[*link].parts[0], links[*link].parts[1]
            ),
            None if finding["layer_change"] == json!(true) => "P and N swap sides on this leg. \
                It changes board side anyway, so make the crossover at those vias"
                .to_string(),
            None => "P and N swap sides on this leg, so it needs a crossover (vias on one line). \
                Avoid it by mirroring the placement of one end, or by swapping P and N at a \
                part that allows polarity inversion (USB, PCIe and many SerDes lanes do)"
                .to_string(),
        });
        report.twisted.push(finding);
    }
    report.links = links;
    report
}

/// Round to the micrometre for replies.
fn mm(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

/// Skew findings of [`add_routed_lengths`].
#[derive(Debug, Default)]
pub(crate) struct SkewFindings {
    /// Pairs over the limit: by their channel's skew when they belong to a
    /// channel of two or more pairs, else by their own.
    pub pairs_over: Vec<Value>,
    /// Pairs joined end to end by series parts, with end-to-end lengths.
    pub channels: Vec<Value>,
    /// Channels whose end-to-end skew is over the limit.
    pub channels_over: Vec<Value>,
}

/// A channel: pairs joined end to end through series links, in chain order,
/// each with whether its P line is the channel's N line (polarity swapped at
/// a link on the way).
pub(crate) fn channels_of(pair_count: usize, links: &[Link]) -> Vec<Vec<(usize, bool)>> {
    // Neighbours of each pair: (other pair, same polarity).
    let mut next: Vec<Vec<(usize, bool)>> = vec![Vec::new(); pair_count];
    for link in links {
        next[link.first_pair].push((link.second_pair, link.same_polarity));
        next[link.second_pair].push((link.first_pair, link.same_polarity));
    }
    let mut seen = vec![false; pair_count];
    let mut channels = Vec::new();
    for first in 0..pair_count {
        if seen[first] || next[first].is_empty() {
            continue;
        }
        // The whole group, to find an end of the chain to start from.
        let mut group = vec![first];
        let mut index = 0;
        seen[first] = true;
        while index < group.len() {
            for &(other, _) in &next[group[index]] {
                if !seen[other] {
                    seen[other] = true;
                    group.push(other);
                }
            }
            index += 1;
        }
        let start = group
            .iter()
            .copied()
            .filter(|&pair| next[pair].len() == 1)
            .min()
            .unwrap_or(first);
        // Walk out from that end; a pair's polarity flips across each link
        // that joins P to N.
        let mut order = vec![(start, false)];
        let mut placed = BTreeSet::from([start]);
        let mut index = 0;
        while index < order.len() {
            let (pair, inverted) = order[index];
            for &(other, same) in &next[pair] {
                if placed.insert(other) {
                    // Swapped once more when this link joins P to N.
                    order.push((other, inverted == same));
                }
            }
            index += 1;
        }
        channels.push(order);
    }
    channels
}

/// Measure P and N of every leg through the routing (pad to pad, the shortest
/// path through the net's copper) and add the lengths and skew to each routed
/// pair in `report.pairs`; sum them end to end over each channel of pairs
/// joined by series parts, following polarity through each link.
pub(crate) fn add_routed_lengths(
    report: &mut Report,
    copper: &BoardCopper,
    max_skew_mm: Option<f64>,
) -> SkewFindings {
    /// Per leg: the leg's reply, and the P and N lengths when routed.
    type Measured = (Value, Option<f64>, Option<f64>);
    let mut by_pair: BTreeMap<usize, Vec<Measured>> = BTreeMap::new();
    for leg in &report.legs {
        let measure = |net: &str, from: &PadKey, to: &PadKey| {
            let from = copper.pads_of(net, &from.0, Some(&from.1));
            let to = copper.pads_of(net, &to.0, Some(&to.1));
            routed_path(copper, net, &from, &to).map(|path| path.length_mm)
        };
        let p_length = measure(&leg.p_net, &leg.from[0], &leg.to[0]);
        let n_length = measure(&leg.n_net, &leg.from[1], &leg.to[1]);
        let skew = p_length.zip(n_length).map(|(p, n)| mm((p - n).abs()));
        let reply = json!({
            "from_pins": leg.from_pins,
            "to_pins": leg.to_pins,
            "p_length_mm": p_length.map(mm),
            "n_length_mm": n_length.map(mm),
            "skew_mm": skew,
            "fully_routed": skew.is_some(),
        });
        by_pair
            .entry(leg.pair)
            .or_default()
            .push((reply, p_length, n_length));
    }
    let names = report
        .pairs
        .iter()
        .map(|pair| {
            [&pair["p"], &pair["n"]].map(|net| net.as_str().unwrap_or_default().to_string())
        })
        .collect::<Vec<_>>();
    // Per pair, P and N totals when every leg is routed.
    let mut totals: Vec<Option<(f64, f64)>> = vec![None; report.pairs.len()];
    for (pair_index, pair) in report.pairs.iter_mut().enumerate() {
        let routed = names[pair_index].iter().any(|net| copper.has_routing(net));
        pair["routed"] = json!(routed);
        let Some(legs) = by_pair.remove(&pair_index).filter(|_| routed) else {
            continue;
        };
        let fully_routed = legs.iter().all(|(_, p, n)| p.is_some() && n.is_some());
        let total = |pick: fn(&Measured) -> Option<f64>| {
            fully_routed.then(|| legs.iter().filter_map(pick).sum::<f64>())
        };
        let (p_total, n_total) = (total(|leg| leg.1), total(|leg| leg.2));
        totals[pair_index] = p_total.zip(n_total);
        let skew = p_total.zip(n_total).map(|(p, n)| mm((p - n).abs()));
        pair["fully_routed"] = json!(fully_routed);
        pair["p_length_mm"] = json!(p_total.map(mm));
        pair["n_length_mm"] = json!(n_total.map(mm));
        pair["skew_mm"] = json!(skew);
        pair["legs"] = json!(legs
            .into_iter()
            .map(|(reply, _, _)| reply)
            .collect::<Vec<_>>());
    }

    let mut findings = SkewFindings::default();
    // Per pair in a channel: (channel index, channel skew when measured).
    let mut in_channel: BTreeMap<usize, (usize, Option<f64>)> = BTreeMap::new();
    for (channel_index, members) in channels_of(report.pairs.len(), &report.links)
        .into_iter()
        .enumerate()
    {
        // The channel's P line is the first pair's P, carried through links.
        let lines = members
            .iter()
            .map(|&(pair, inverted)| {
                totals[pair].map(|(p, n)| if inverted { (n, p) } else { (p, n) })
            })
            .collect::<Option<Vec<_>>>();
        let lengths = lines.map(|lines| {
            lines
                .iter()
                .fold((0.0, 0.0), |(p, n), line| (p + line.0, n + line.1))
        });
        let skew = lengths.map(|(p, n)| mm((p - n).abs()));
        let over_limit = max_skew_mm.zip(skew).map(|(limit, skew)| skew > limit);
        for &(pair, _) in &members {
            in_channel.insert(pair, (channel_index, skew));
            report.pairs[pair]["channel"] = json!(channel_index);
        }
        let member_replies = members
            .iter()
            .map(|&(pair, inverted)| {
                json!({ "p": names[pair][0], "n": names[pair][1], "inverted": inverted })
            })
            .collect::<Vec<_>>();
        let channel = json!({
            "channel": channel_index,
            "pairs": member_replies,
            "p_length_mm": lengths.map(|(p, _)| mm(p)),
            "n_length_mm": lengths.map(|(_, n)| mm(n)),
            "skew_mm": skew,
            "fully_routed": lengths.is_some(),
            "over_max_skew": over_limit,
        });
        if let (Some(true), Some((p, n)), Some(skew)) = (over_limit, lengths, skew) {
            // Lengthen the shorter line on the first pair, by the whole skew.
            let (first, inverted) = members[0];
            let channel_p_is_shorter = p < n;
            let net = &names[first][usize::from(channel_p_is_shorter == inverted)];
            let (first_p, first_n) = totals[first].unwrap_or_default();
            let current = if net == &names[first][0] {
                first_p
            } else {
                first_n
            };
            let mut over = channel.clone();
            over["recommendation"] = json!(format!(
                "Lengthen the shorter line of the channel by {skew:.3} mm on any one of its pairs, \
                 e.g. tune_pair_length with net {net} and target_length_mm {:.3}",
                current + skew
            ));
            findings.channels_over.push(over);
        }
        findings.channels.push(channel);
    }

    if let Some(limit) = max_skew_mm {
        for (pair_index, pair) in report.pairs.iter_mut().enumerate() {
            let Some((p_total, n_total)) = totals[pair_index] else {
                continue;
            };
            let own_skew = mm((p_total - n_total).abs());
            let channel = in_channel.get(&pair_index).copied();
            // A pair in a channel is judged by the channel's end-to-end skew.
            let judged_skew = match channel {
                Some((_, skew)) => skew,
                None => Some(own_skew),
            };
            let Some(judged_skew) = judged_skew else {
                continue;
            };
            let over_limit = judged_skew > limit;
            pair["over_max_skew"] = json!(over_limit);
            if !over_limit {
                continue;
            }
            let nets = &names[pair_index];
            let longer = if p_total > n_total {
                &nets[0]
            } else {
                &nets[1]
            };
            let mut finding = json!({
                "p": nets[0],
                "n": nets[1],
                "skew_mm": own_skew,
                "longer": longer,
                "recommendation": format!(
                    "Lengthen the shorter line by {own_skew:.3} mm (tune_pair_length with pair \
                     [{}, {}])",
                    nets[0], nets[1]
                ),
            });
            if let Some((channel_index, _)) = channel {
                finding["channel"] = json!(channel_index);
                finding["channel_skew_mm"] = json!(judged_skew);
                finding["recommendation"] = json!(format!(
                    "The channel this pair is part of is {judged_skew:.3} mm out end to end; \
                     see channels_over_max_skew"
                ));
            }
            findings.pairs_over.push(finding);
        }
    }
    findings
}

/// The `audit_diff_pair_order` tool: read the board's pads and courtyards and
/// report twisted legs and the swaps that fix them.
pub(crate) async fn handle_audit_diff_pair_order(
    args: &Value,
    ctx: &ToolContext,
) -> Result<CallToolResult> {
    use crate::tools::board_source::{read_board, BoardRead, BoardSource};

    let board = get_path(args, "board")?;
    let source = match BoardSource::from_args(args) {
        Ok(source) => source,
        Err(refusal) => return Ok(refusal),
    };
    let explicit = match args.get("pairs") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => {
            let mut pairs = Vec::new();
            for item in items {
                match item.as_array().map(Vec::as_slice) {
                    Some([Value::String(p_net), Value::String(n_net)])
                        if !p_net.is_empty() && !n_net.is_empty() && p_net != n_net =>
                    {
                        pairs.push((p_net.clone(), n_net.clone()))
                    }
                    _ => {
                        return Ok(invalid_arg(
                            "pairs",
                            "must be a list of [P net, N net] name pairs",
                        ))
                    }
                }
            }
            (!pairs.is_empty()).then_some(pairs)
        }
        Some(_) => {
            return Ok(invalid_arg(
                "pairs",
                "must be a list of [P net, N net] name pairs",
            ))
        }
    };

    let max_skew_mm = match args.get("max_skew_mm") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_f64() {
            Some(limit) if limit.is_finite() && limit >= 0.0 => Some(limit),
            _ => {
                return Ok(invalid_arg(
                    "max_skew_mm",
                    "must be a number of millimetres, zero or more",
                ))
            }
        },
    };

    let (text, state, saved_note) =
        match read_board(ctx, &board, source, "pad read", |client, document| {
            client.save_document_to_string_in(document)
        })
        .await?
        {
            BoardRead::Live(text) => (text, "live", None),
            BoardRead::Saved(why) => match tokio::fs::read_to_string(&board).await {
                Ok(text) => (text, "saved_file", Some(why.detail().to_string())),
                Err(error) => {
                    return Ok(CallToolResult::error_kind(
                        ToolErrorKind::FileNotFound {
                            path: board.display().to_string(),
                        },
                        format!("Cannot read {}: {error}", board.display()),
                    ))
                }
            },
            BoardRead::Refused(refusal) => return Ok(refusal),
        };
    let tree = konnect_sexp::parse_sexp(&text)?;
    let index = PcbConnectivityIndex::build(&tree);
    let pads = net_pads(&index);
    let outlines = konnect_sexp::board::footprint_courtyards(&tree)
        .items
        .into_iter()
        .filter_map(|courtyard| Some((courtyard.reference?, courtyard.bbox)))
        .collect::<Outlines>();
    if let Some(pairs) = &explicit {
        let nets = pads
            .iter()
            .map(|pad| pad.net.as_str())
            .collect::<BTreeSet<_>>();
        let unknown = pairs
            .iter()
            .flat_map(|(p_net, n_net)| [p_net, n_net])
            .filter(|net| !nets.contains(net.as_str()))
            .cloned()
            .collect::<Vec<_>>();
        if !unknown.is_empty() {
            return Ok(invalid_arg(
                "pairs",
                &format!("no pad on the board is on {}", unknown.join(", ")),
            ));
        }
    }
    let mut report = check(&pads, &outlines, explicit);
    let copper = board_copper(&tree);
    let skew = add_routed_lengths(&mut report, &copper, max_skew_mm);
    let routing_measured = report
        .pairs
        .iter()
        .any(|pair| pair["routed"] == json!(true));
    /// Most undetermined legs listed.
    const SHOWN: usize = 50;
    Ok(CallToolResult::json(&json!({
        "board_state": state,
        "saved_file_note": saved_note,
        "pairs_checked": report.pairs.len(),
        "pairs": report.pairs,
        "legs_checked": report.legs_checked,
        "twisted_legs": report.twisted.len(),
        "twisted": report.twisted,
        "swaps": report.swaps,
        "undetermined_legs": report.undetermined.len(),
        "undetermined": report.undetermined.iter().take(SHOWN).collect::<Vec<_>>(),
        "pairs_with_one_site": report.one_site,
        "routing_measured": routing_measured,
        "via_barrels": copper.via_barrel_note(),
        "max_skew_mm": max_skew_mm,
        "pairs_over_max_skew": skew.pairs_over,
        "channels": skew.channels,
        "channels_over_max_skew": skew.channels_over,
        "length_note": "Routed pairs carry p_length_mm, n_length_mm and skew_mm per leg and in \
                        total: the shortest path through each net's tracks, arcs and vias from \
                        the pad at one end of the leg to the pad at the other, so stubs and \
                        branches do not count. Zones are not followed; a leg that is not \
                        routed all the way has fully_routed false and no length. Pairs joined \
                        end to end by series parts (AC-coupling capacitors) form a channel; its \
                        lengths are summed end to end, following P and N through each part, \
                        and a pair in a channel of two or more pairs is judged against \
                        max_skew_mm by the channel's skew, not its own.",
        "note": "Pairs are found by net name (+/-, P/N, DP/DM) and carried on through series \
                 parts; pass pairs to name them yourself. A leg whose pads sit in line with \
                 its direction is listed as undetermined, not judged.",
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pad(reference: &str, number: &str, net: &str, x: f64, y: f64) -> NetPad {
        NetPad {
            reference: reference.into(),
            number: number.into(),
            net: net.into(),
            position: (x, y),
            on_back: false,
        }
    }

    #[test]
    fn pairs_are_found_by_kicad_and_usb_suffixes() {
        let nets = [
            "USB_DP", "USB_DM", "TX+", "TX-", "LVDS_P", "LVDS_N", "+5V", "GND", "VP",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let pairs = pairs_by_name(&nets);
        assert!(pairs.contains(&("USB_DP".into(), "USB_DM".into())));
        assert!(pairs.contains(&("TX+".into(), "TX-".into())));
        assert!(pairs.contains(&("LVDS_P".into(), "LVDS_N".into())));
        assert_eq!(pairs.len(), 3, "{pairs:?}");
    }

    /// U1 drives TX_P/TX_N at the left, U2 receives at the right, with an
    /// AC-coupling capacitor in each line in the middle. P is above N at both
    /// ICs (smaller y).
    fn link_board(cap_p_y: f64, cap_n_y: f64) -> Vec<NetPad> {
        vec![
            pad("U1", "1", "TX_P", 0.0, 0.0),
            pad("U1", "2", "TX_N", 0.0, 1.0),
            pad("C1", "1", "TX_P", 5.0, cap_p_y),
            pad("C1", "2", "TX_C_P", 6.0, cap_p_y),
            pad("C2", "1", "TX_N", 5.0, cap_n_y),
            pad("C2", "2", "TX_C_N", 6.0, cap_n_y),
            pad("U2", "1", "TX_C_P", 11.0, 0.0),
            pad("U2", "2", "TX_C_N", 11.0, 1.0),
        ]
    }

    #[test]
    fn capacitors_in_the_pins_order_twist_nothing() {
        let report = check(&link_board(0.0, 1.0), &Outlines::new(), None);
        assert_eq!(report.pairs.len(), 2);
        assert_eq!(report.legs_checked, 2);
        assert!(report.twisted.is_empty(), "{:?}", report.twisted);
        assert!(report.swaps.is_empty());
    }

    #[test]
    fn capacitors_placed_the_other_way_round_twist_both_legs_and_a_swap_fixes_them() {
        let report = check(&link_board(1.0, 0.0), &Outlines::new(), None);
        assert_eq!(report.twisted.len(), 2, "{:?}", report.twisted);
        assert_eq!(report.swaps.len(), 1);
        let parts = report.swaps[0]["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 2);
        assert!(report.twisted[0]["recommendation"]
            .as_str()
            .unwrap()
            .contains("swapping"));
    }

    #[test]
    fn unnamed_nets_beyond_the_capacitors_are_followed() {
        let mut board = link_board(1.0, 0.0);
        for pad in &mut board {
            pad.net = pad
                .net
                .replace("TX_C_P", "Net-(C1-Pad2)")
                .replace("TX_C_N", "Net-(C2-Pad2)");
        }
        let report = check(&board, &Outlines::new(), None);
        assert_eq!(report.pairs.len(), 2);
        assert_eq!(
            report.pairs[1]["found_by"],
            "series parts from a named pair"
        );
        assert_eq!(report.swaps.len(), 1, "{:?}", report.twisted);
    }

    #[test]
    fn ics_with_opposite_pin_order_need_one_crossover_that_no_swap_fixes() {
        let mut board = link_board(0.0, 1.0);
        // U2's pins the other way round: the right leg twists, the left does not.
        board[6].position = (11.0, 1.0);
        board[7].position = (11.0, 0.0);
        let report = check(&board, &Outlines::new(), None);
        assert_eq!(report.twisted.len(), 1, "{:?}", report.twisted);
        assert!(report.swaps.is_empty());
        assert!(report.twisted[0]["recommendation"]
            .as_str()
            .unwrap()
            .contains("crossover"));
    }

    #[test]
    fn pads_in_line_with_the_travel_are_not_judged() {
        let board = vec![
            pad("U1", "1", "D+", 0.0, 0.0),
            pad("U1", "2", "D-", 1.0, 0.0),
            pad("J1", "1", "D+", 10.0, 0.0),
            pad("J1", "2", "D-", 11.0, 0.0),
        ];
        let report = check(&board, &Outlines::new(), None);
        assert!(report.twisted.is_empty());
        assert_eq!(report.undetermined.len(), 1);
    }

    /// U1's pins sit side by side on its lower edge, so the pair leaves it
    /// downwards; it turns right to J1, whose pins face left.
    fn turning_board(j1_p_y: f64, j1_n_y: f64) -> Vec<NetPad> {
        vec![
            pad("U1", "1", "D+", 0.0, 0.0),
            pad("U1", "2", "D-", 0.5, 0.0),
            pad("U1", "3", "A", 0.0, -3.0),
            pad("U1", "4", "B", 0.5, -3.0),
            pad("J1", "1", "D+", 10.0, j1_p_y),
            pad("J1", "2", "D-", 10.0, j1_n_y),
            pad("J1", "3", "C", 13.0, 5.0),
            pad("J1", "4", "E", 13.0, 5.5),
        ]
    }

    #[test]
    fn the_side_is_judged_by_the_way_the_pair_leaves_each_part() {
        // Heading down out of U1, P (left on screen) is on the traveller's
        // right; turning east to J1 it stays on the right, the larger y.
        let report = check(&turning_board(5.5, 5.0), &Outlines::new(), None);
        assert!(report.undetermined.is_empty(), "{:?}", report.undetermined);
        assert!(report.twisted.is_empty(), "{:?}", report.twisted);
        let report = check(&turning_board(5.0, 5.5), &Outlines::new(), None);
        assert_eq!(report.twisted.len(), 1);
    }

    #[test]
    fn a_connectors_back_row_leaves_through_the_nearer_courtyard_edge() {
        // J1's pins are in two rows near its top edge; the body runs a long
        // way below them. Its back-row pair (y = 1.7) still leaves upwards, to
        // U1 above, even though the pads' middle is above that row.
        let board = vec![
            pad("J1", "A1", "X", 0.0, 0.0),
            pad("J1", "A2", "Y", 0.5, 0.0),
            pad("J1", "B1", "RX+", 0.25, 1.7),
            pad("J1", "B2", "RX-", 0.75, 1.7),
            pad("U1", "1", "RX+", 0.25, -5.0),
            pad("U1", "2", "RX-", 0.75, -5.0),
            pad("U1", "3", "Z", 0.25, -8.0),
            pad("U1", "4", "W", 0.75, -8.0),
        ];
        let outlines: Outlines = [("J1".to_string(), (-1.0, -0.5, 2.0, 8.0))]
            .into_iter()
            .collect();
        // Without the courtyard the back row is taken to leave downwards and
        // the leg looks twisted; with it, it is not.
        assert_eq!(check(&board, &Outlines::new(), None).twisted.len(), 1);
        let report = check(&board, &outlines, None);
        assert!(report.twisted.is_empty(), "{:?}", report.twisted);
    }

    #[test]
    fn a_flow_through_part_is_judged_at_the_pins_facing_the_leg() {
        // U11 passes D+ along its top row and D- along its bottom row; J1 is
        // to its right, so the leg from J1 lands on pins 6 and 4.
        let board = vec![
            pad("U11", "1", "D+", 0.0, 0.0),
            pad("U11", "3", "D-", 0.0, 2.0),
            pad("U11", "6", "D+", 2.0, 0.0),
            pad("U11", "4", "D-", 2.0, 2.0),
            pad("J1", "1", "D+", 8.0, 0.0),
            pad("J1", "2", "D-", 8.0, 2.0),
            pad("J1", "3", "S", 10.0, 0.0),
            pad("J1", "4", "S", 10.0, 2.0),
        ];
        let outlines: Outlines = [("U11".to_string(), (-0.5, -0.5, 2.5, 2.5))]
            .into_iter()
            .collect();
        let report = check(&board, &outlines, None);
        assert!(report.twisted.is_empty(), "{:?}", report.twisted);
        assert!(report.undetermined.is_empty(), "{:?}", report.undetermined);
    }

    /// A straight track on F.Cu.
    fn track(net: &str, start: Point, end: Point) -> crate::tools::length_tuning::Run {
        crate::tools::length_tuning::Run {
            net: net.into(),
            layer: "F.Cu".into(),
            start,
            end,
            mid: None,
            width: 0.2,
            uuid: None,
            locked: false,
        }
    }

    /// A horizontal line from `from` to `to` with a detour that makes it
    /// `extra` mm longer (a square bump `extra / 2` high, 1 mm in).
    fn line(
        net: &str,
        from: Point,
        to: Point,
        extra: f64,
    ) -> Vec<crate::tools::length_tuning::Run> {
        if extra <= 0.0 {
            return vec![track(net, from, to)];
        }
        let (x, y, high) = (from.0, from.1, from.1 - extra / 2.0);
        vec![
            track(net, from, (x + 1.0, y)),
            track(net, (x + 1.0, y), (x + 1.0, high)),
            track(net, (x + 1.0, high), (x + 2.0, high)),
            track(net, (x + 2.0, high), (x + 2.0, y)),
            track(net, (x + 2.0, y), to),
        ]
    }

    /// The board's pads as copper, with `runs`.
    fn copper_of(board: &[NetPad], runs: Vec<crate::tools::length_tuning::Run>) -> BoardCopper {
        let pads = board
            .iter()
            .map(|pad| {
                crate::tools::autoroute::PadCopper::from_ipc(
                    &pad.reference,
                    &konnect_ipc::IpcPad {
                        uuid: None,
                        number: pad.number.clone(),
                        x: pad.position.0,
                        y: pad.position.1,
                        net: pad.net.clone(),
                        layers: vec!["F.Cu".into()],
                        pad_type: Some("smd".into()),
                        rotation_deg: None,
                        shape: None,
                        size: Some(konnect_ipc::IpcVector2 { x: 0.4, y: 0.4 }),
                        drill: None,
                        copper_layers: Vec::new(),
                    },
                )
            })
            .collect();
        BoardCopper {
            runs,
            pads,
            ..BoardCopper::default()
        }
    }

    /// A routed copy of a two-site pair: U1 at x = 0 to J1 at x = 10, P
    /// straight, N with a 1.5 mm detour and a stub to a test point.
    fn routed_copper(board: &[NetPad]) -> BoardCopper {
        copper_of(
            board,
            vec![
                track("D+", (0.0, 0.0), (10.0, 0.0)),
                track("D-", (0.0, 1.0), (4.0, 1.0)),
                track("D-", (4.0, 1.0), (4.0, 1.75)),
                track("D-", (4.0, 1.75), (5.0, 1.75)),
                track("D-", (5.0, 1.75), (5.0, 1.0)),
                track("D-", (5.0, 1.0), (10.0, 1.0)),
                // A stub that a sum of every track would count.
                track("D-", (7.0, 1.0), (7.0, 3.0)),
            ],
        )
    }

    #[test]
    fn routed_legs_report_pad_to_pad_lengths_and_skew() {
        let board = vec![
            pad("U1", "1", "D+", 0.0, 0.0),
            pad("U1", "2", "D-", 0.0, 1.0),
            pad("U1", "3", "A", -3.0, 0.0),
            pad("U1", "4", "B", -3.0, 1.0),
            pad("J1", "1", "D+", 10.0, 0.0),
            pad("J1", "2", "D-", 10.0, 1.0),
            pad("J1", "3", "C", 13.0, 0.0),
            pad("J1", "4", "E", 13.0, 1.0),
        ];
        let copper = routed_copper(&board);
        let mut report = check(&board, &Outlines::new(), None);
        assert_eq!(report.legs.len(), 1);
        let over = add_routed_lengths(&mut report, &copper, Some(1.0)).pairs_over;
        let pair = &report.pairs[0];
        assert_eq!(pair["routed"], json!(true));
        assert_eq!(pair["fully_routed"], json!(true));
        assert_eq!(pair["p_length_mm"], json!(10.0));
        assert_eq!(pair["n_length_mm"], json!(11.5));
        assert_eq!(pair["skew_mm"], json!(1.5));
        assert_eq!(pair["legs"][0]["skew_mm"], json!(1.5));
        assert_eq!(over.len(), 1);
        assert_eq!(over[0]["longer"], json!("D-"));
        // A pair in no channel is judged by its own skew.
        assert!(over[0].get("channel").is_none());
        assert!(channels_of(1, &[]).is_empty());
        assert!(report.pairs[0].get("channel").is_none());

        // Within a looser limit nothing is flagged.
        let mut report = check(&board, &Outlines::new(), None);
        assert!(add_routed_lengths(&mut report, &copper, Some(2.0))
            .pairs_over
            .is_empty());
        assert_eq!(report.pairs[0]["over_max_skew"], json!(false));

        // A break in N: the leg is not fully routed and has no skew.
        let mut broken = copper.clone();
        broken.runs.remove(5);
        let mut report = check(&board, &Outlines::new(), None);
        add_routed_lengths(&mut report, &broken, None);
        assert_eq!(report.pairs[0]["fully_routed"], json!(false));
        assert_eq!(report.pairs[0]["legs"][0]["n_length_mm"], Value::Null);
        assert_eq!(report.pairs[0]["legs"][0]["p_length_mm"], json!(10.0));
    }

    #[test]
    fn an_unrouted_board_adds_no_lengths() {
        let mut report = check(&link_board(0.0, 1.0), &Outlines::new(), None);
        let findings = add_routed_lengths(&mut report, &BoardCopper::default(), Some(0.1));
        assert!(findings.pairs_over.is_empty() && findings.channels_over.is_empty());
        assert_eq!(report.pairs[0]["routed"], json!(false));
        assert!(report.pairs[0].get("skew_mm").is_none());
        // The capacitors still make the two pairs one channel, not measured.
        assert_eq!(findings.channels.len(), 1);
        assert_eq!(findings.channels[0]["fully_routed"], json!(false));
        assert_eq!(findings.channels[0]["skew_mm"], Value::Null);
    }

    #[test]
    fn a_channel_follows_polarity_through_capacitors_that_swap_p_and_n() {
        // C1 carries TX_P on to TX_C_N and C2 carries TX_N on to TX_C_P, so
        // the line that is P before the capacitors is N after them.
        let board = vec![
            pad("U1", "1", "TX_P", 0.0, 0.0),
            pad("U1", "2", "TX_N", 0.0, 1.0),
            pad("C1", "1", "TX_P", 5.0, 0.0),
            pad("C1", "2", "TX_C_N", 6.0, 0.0),
            pad("C2", "1", "TX_N", 5.0, 1.0),
            pad("C2", "2", "TX_C_P", 6.0, 1.0),
            pad("U2", "1", "TX_C_N", 11.0, 0.0),
            pad("U2", "2", "TX_C_P", 11.0, 1.0),
        ];
        // Each pair is 1 mm out, but on opposite lines end to end.
        let mut runs = line("TX_P", (0.0, 0.0), (5.0, 0.0), 0.0);
        runs.extend(line("TX_N", (0.0, 1.0), (5.0, 1.0), 1.0));
        runs.extend(line("TX_C_N", (6.0, 0.0), (11.0, 0.0), 1.0));
        runs.extend(line("TX_C_P", (6.0, 1.0), (11.0, 1.0), 0.0));
        let copper = copper_of(&board, runs);
        let mut report = check(&board, &Outlines::new(), None);
        let findings = add_routed_lengths(&mut report, &copper, Some(0.5));
        for pair in &report.pairs {
            assert_eq!(pair["skew_mm"], json!(1.0), "{pair}");
            assert_eq!(pair["channel"], json!(0));
            assert_eq!(pair["over_max_skew"], json!(false));
        }
        assert_eq!(findings.channels.len(), 1);
        let channel = &findings.channels[0];
        assert_eq!(channel["pairs"].as_array().unwrap().len(), 2);
        assert_eq!(channel["pairs"][1]["inverted"], json!(true));
        assert_eq!(channel["p_length_mm"], json!(11.0));
        assert_eq!(channel["n_length_mm"], json!(11.0));
        assert_eq!(channel["skew_mm"], json!(0.0));
        assert!(findings.pairs_over.is_empty(), "{:?}", findings.pairs_over);
        assert!(findings.channels_over.is_empty());
    }

    /// U1 to J1 through two capacitors (C1, C2) then two resistors (R1, R2):
    /// three pairs in a chain, P 0.1 mm shorter end to end.
    fn chain_board() -> (Vec<NetPad>, BoardCopper) {
        let mut board = vec![
            pad("U1", "1", "A_P", 0.0, 0.0),
            pad("U1", "2", "A_N", 0.0, 1.0),
            pad("J1", "1", "C_P", 17.0, 0.0),
            pad("J1", "2", "C_N", 17.0, 1.0),
        ];
        for (p_part, n_part, x, from, to) in
            [("C1", "C2", 5.0, "A", "B"), ("R1", "R2", 11.0, "B", "C")]
        {
            board.push(pad(p_part, "1", &format!("{from}_P"), x, 0.0));
            board.push(pad(p_part, "2", &format!("{to}_P"), x + 1.0, 0.0));
            board.push(pad(n_part, "1", &format!("{from}_N"), x, 1.0));
            board.push(pad(n_part, "2", &format!("{to}_N"), x + 1.0, 1.0));
        }
        let mut runs = line("A_P", (0.0, 0.0), (5.0, 0.0), 0.0);
        runs.extend(line("A_N", (0.0, 1.0), (5.0, 1.0), 1.0));
        runs.extend(line("B_P", (6.0, 0.0), (11.0, 0.0), 0.5));
        runs.extend(line("B_N", (6.0, 1.0), (11.0, 1.0), 0.0));
        runs.extend(line("C_P", (12.0, 0.0), (17.0, 0.0), 0.4));
        runs.extend(line("C_N", (12.0, 1.0), (17.0, 1.0), 0.0));
        let copper = copper_of(&board, runs);
        (board, copper)
    }

    #[test]
    fn a_three_pair_chain_is_one_channel_judged_end_to_end() {
        let (board, copper) = chain_board();
        let mut report = check(&board, &Outlines::new(), None);
        let findings = add_routed_lengths(&mut report, &copper, Some(0.3));
        assert_eq!(findings.channels.len(), 1);
        let channel = &findings.channels[0];
        let members = channel["pairs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|pair| pair["p"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(members, ["A_P", "B_P", "C_P"]);
        assert_eq!(channel["p_length_mm"], json!(15.9));
        assert_eq!(channel["n_length_mm"], json!(16.0));
        assert_eq!(channel["skew_mm"], json!(0.1));
        assert_eq!(channel["fully_routed"], json!(true));
        // Every pair is over 0.3 mm on its own, none end to end.
        assert!(findings.pairs_over.is_empty(), "{:?}", findings.pairs_over);

        // Tighter than the channel's skew: the channel and its pairs are
        // flagged, and the advice lengthens the channel's P line.
        let mut report = check(&board, &Outlines::new(), None);
        let findings = add_routed_lengths(&mut report, &copper, Some(0.05));
        assert_eq!(findings.channels_over.len(), 1);
        assert_eq!(findings.pairs_over.len(), 3);
        assert_eq!(findings.pairs_over[0]["channel_skew_mm"], json!(0.1));
        let advice = findings.channels_over[0]["recommendation"]
            .as_str()
            .unwrap();
        assert!(
            advice.contains("net A_P") && advice.contains("5.100"),
            "{advice}"
        );
    }

    #[test]
    fn named_pairs_override_the_names() {
        let board = vec![
            pad("U1", "1", "A", 0.0, 0.0),
            pad("U1", "2", "B", 0.0, 1.0),
            pad("J1", "1", "A", 10.0, 1.0),
            pad("J1", "2", "B", 10.0, 0.0),
        ];
        assert!(check(&board, &Outlines::new(), None).pairs.is_empty());
        let report = check(
            &board,
            &Outlines::new(),
            Some(vec![("A".into(), "B".into())]),
        );
        assert_eq!(report.twisted.len(), 1);
    }
}
