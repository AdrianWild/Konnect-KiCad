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
use crate::tools::{get_path, invalid_arg, ToolContext};
use anyhow::Result;
use konnect_sexp::board::{PcbConnectivityIndex, Side};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// A position or direction on the board, in mm.
type Point = (f64, f64);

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
struct Link {
    parts: [String; 2],
    /// Index of the pair on the near side of the parts.
    first_pair: usize,
    /// Index of the pair on the far side.
    second_pair: usize,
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
fn exit_direction(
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
                });
                let parts = vec![p_part.reference.clone(), n_part.reference.clone()];
                let on_back = p_part.ends[0].on_back;
                // The pair leaves along the two parts' axes, towards this pair.
                sites[first_pair].push(vec![Site {
                    parts: parts.clone(),
                    pins: [p_part.pin(p_net), n_part.pin(n_net)],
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
                let (second_p_at, second_n_at, second_pins) = if p_out == second_p {
                    (
                        p_part.pad_on(p_out).unwrap().0,
                        n_part.pad_on(n_out).unwrap().0,
                        [p_part.pin(p_out), n_part.pin(n_out)],
                    )
                } else {
                    (
                        n_part.pad_on(n_out).unwrap().0,
                        p_part.pad_on(p_out).unwrap().0,
                        [n_part.pin(n_out), p_part.pin(p_out)],
                    )
                };
                sites[second_pair].push(vec![Site {
                    parts,
                    pins: second_pins,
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
    report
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
    let report = check(&pads, &outlines, explicit);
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
