//! `check_board_link`: compare, pin by pin, the nets on two connectors that
//! mate between two boards (or two schematics).
//!
//! A product built from several boards joins them with connectors and cables,
//! and nothing in KiCad checks that pin n of one board carries the same net as
//! the pin it meets on the other. A flipped header puts pin 1 on its
//! neighbour's pin 2; a flat cable reverses the order of the pins. This reads
//! each side's connector, pairs the pins the way the chosen mating says, and
//! judges each pair by its net names.

use crate::mcp::{error::ToolErrorKind, protocol::CallToolResult};
use crate::tool;
use crate::tools::{get_path, invalid_arg, BoardAccess, ToolContext, ToolDef};
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// A position on a board, in mm.
type Point = (f64, f64);

/// Tools defined in this module, registered by the toolset that owns them.
pub(crate) fn tools() -> Vec<ToolDef> {
    vec![tool!(
        "check_board_link",
        "Compare, pin by pin, the nets on two connectors that mate between two boards (or two \
         schematics), to catch a flipped header or a reversed cable before the boards are \
         made. Pairs the pins by `mating`: 'direct' (pin n meets pin n), 'flat_cable' (pin n \
         meets pin count+1-n), 'pin_map' (an explicit list), or 'mirrored' (worked out from \
         where the pads sit on each board when the boards are stacked, see `stack`; this \
         also catches a header flipped by mistake). For each pair it reports both nets and a \
         verdict: match, power/ground names that differ, power on ground, a signal on a \
         supply, a pin unconnected on one side. Nets are compared by their last path \
         component ('/UI/SCL' matches 'SCL'), case-insensitively, after `net_aliases`. \
         Boards are read from KiCad when it has them open, else from the saved files; \
         schematics (.kicad_sch, single sheet) from the files. Read-only.",
        json!({
            "type": "object",
            "properties": {
                "board_a": { "type": "string", "description": "Path to the first .kicad_pcb (or .kicad_sch)" },
                "reference_a": { "type": "string", "description": "Connector reference on board_a, e.g. J3" },
                "board_b": { "type": "string", "description": "Path to the second .kicad_pcb (or .kicad_sch)" },
                "reference_b": { "type": "string", "description": "Connector reference on board_b" },
                "mating": {
                    "type": "string",
                    "enum": ["direct", "mirrored", "flat_cable", "pin_map"],
                    "default": "direct",
                    "description": "How the pins meet. 'mirrored' needs both sides to be boards"
                },
                "stack": {
                    "type": "string",
                    "enum": ["a_above_b", "b_above_a", "face_to_face"],
                    "default": "a_above_b",
                    "description": "For 'mirrored'. 'a_above_b'/'b_above_a': both boards right way up (top copper up), one above the other, their x and y axes parallel; the upper board's connector should be on its back. 'face_to_face': board A turned over left to right (about its y axis) onto board B, top faces together"
                },
                "rotation_deg": { "type": "number", "default": 0, "description": "For 'mirrored': board A's rotation relative to board B in the stack, counter-clockwise as seen on screen (applied after the turn-over of 'face_to_face')" },
                "pin_map": {
                    "type": "array",
                    "items": { "type": "array", "items": { "type": ["string", "integer"] }, "minItems": 2, "maxItems": 2 },
                    "description": "For 'pin_map': [pin on A, pin on B] pairs"
                },
                "net_aliases": {
                    "type": "object",
                    "additionalProperties": { "type": "string" },
                    "description": "Net names to treat as the same, as {name: canonical name}, e.g. {\"3V3_UI\": \"+3V3\"}; applied to both sides after the path is stripped"
                },
                "board_source": crate::tools::board_source::board_source_schema()
            },
            "required": ["board_a", "reference_a", "board_b", "reference_b"]
        }),
        |args, ctx| async move { handle_check_board_link(args, ctx).await }
    )
    .with_board_access(BoardAccess::LivePreferredWithFallback)]
}

// ─── Net names ───────────────────────────────────────────────────────────────

/// What a net is, judged by its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NetKind {
    Ground,
    Power,
    Signal,
    /// KiCad's automatic name (`Net-(R1-Pad2)`): connected, but not named.
    Unnamed,
    /// No net, or KiCad's `unconnected-(…)` name for a pin left open.
    Unconnected,
}

impl NetKind {
    /// The kind as reported.
    pub(crate) fn label(self) -> &'static str {
        match self {
            NetKind::Ground => "ground",
            NetKind::Power => "power",
            NetKind::Signal => "signal",
            NetKind::Unnamed => "unnamed",
            NetKind::Unconnected => "unconnected",
        }
    }
}

/// The last component of a hierarchical net name: `/UI/SCL` gives `SCL`.
pub(crate) fn short_name(net: &str) -> &str {
    net.rsplit('/').next().unwrap_or(net)
}

/// A voltage written in a net name: `3V3`, `+3.3V`, `1V8`, `VCC_5V`, `12V`.
pub(crate) fn voltage_of(name: &str) -> Option<f64> {
    let chars = name.to_ascii_uppercase().chars().collect::<Vec<_>>();
    let digits_from = |mut at: usize| {
        let start = at;
        while at < chars.len() && chars[at].is_ascii_digit() {
            at += 1;
        }
        (chars[start..at].iter().collect::<String>(), at)
    };
    for start in 0..chars.len() {
        // A number starts here, not in the middle of one.
        if !chars[start].is_ascii_digit() || (start > 0 && chars[start - 1].is_ascii_digit()) {
            continue;
        }
        let (whole, mut at) = digits_from(start);
        let mut fraction = String::new();
        if at + 1 < chars.len() && chars[at] == '.' && chars[at + 1].is_ascii_digit() {
            (fraction, at) = digits_from(at + 1);
        }
        if at < chars.len() && chars[at] == 'V' {
            // `3V3`: the digits after the V are the fraction.
            if fraction.is_empty() {
                fraction = digits_from(at + 1).0;
            }
            let text = if fraction.is_empty() {
                whole
            } else {
                format!("{whole}.{fraction}")
            };
            return text.parse().ok();
        }
    }
    None
}

/// What a net is, by the usual ways of naming ground and supply nets.
pub(crate) fn net_kind(net: &str) -> NetKind {
    let short = short_name(net).trim();
    if short.is_empty() || short.starts_with("unconnected-") {
        return NetKind::Unconnected;
    }
    if short.starts_with("Net-(") {
        return NetKind::Unnamed;
    }
    let upper = short.to_ascii_uppercase().replace(['-', '_', ' '], "");
    if upper == "0"
        || upper == "0V"
        || upper.starts_with("GND")
        || upper.ends_with("GND")
        || upper.starts_with("VSS")
        || upper == "EARTH"
        || upper.starts_with("CHASSIS")
    {
        return NetKind::Ground;
    }
    const SUPPLY_PREFIXES: [&str; 14] = [
        "VCC", "VDD", "VBUS", "VIN", "VBAT", "VSYS", "VEE", "VPP", "PWR", "VMOT", "VLED", "VOUT",
        "VSUP", "V+",
    ];
    let signed = short.starts_with('+')
        || (short.starts_with('-') && short[1..].starts_with(|c: char| c.is_ascii_digit()));
    // A name that starts with a voltage (`3V3`, `5V_USB`, `12V`).
    let starts_with_voltage =
        short.starts_with(|c: char| c.is_ascii_digit()) && voltage_of(short).is_some();
    if signed || starts_with_voltage || SUPPLY_PREFIXES.iter().any(|p| upper.starts_with(p)) {
        return NetKind::Power;
    }
    NetKind::Signal
}

/// The name nets are compared by: the last path component, through the
/// aliases, upper-cased.
fn canonical(net: &str, aliases: &BTreeMap<String, String>) -> String {
    let short = short_name(net);
    let upper = short.to_ascii_uppercase();
    aliases
        .iter()
        .find(|(from, _)| short_name(from).eq_ignore_ascii_case(&upper))
        .map(|(_, to)| short_name(to).to_ascii_uppercase())
        .unwrap_or(upper)
}

/// How a pair of mated pins is judged.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Verdict {
    /// Machine-readable outcome, e.g. `match` or `power_ground_short`.
    pub code: &'static str,
    /// `ok`, `warning` or `error`.
    pub severity: &'static str,
    pub note: String,
}

/// Judge two nets that meet at a pair of mated pins.
pub(crate) fn judge(
    net_a: Option<&str>,
    net_b: Option<&str>,
    aliases: &BTreeMap<String, String>,
) -> Verdict {
    let verdict = |code, severity, note: String| Verdict {
        code,
        severity,
        note,
    };
    let (name_a, name_b) = (net_a.unwrap_or(""), net_b.unwrap_or(""));
    let (kind_a, kind_b) = (net_kind(name_a), net_kind(name_b));
    use NetKind::*;
    match (kind_a, kind_b) {
        (Unconnected, Unconnected) => {
            return verdict("both_unconnected", "ok", "Open on both sides".into())
        }
        (Unconnected, _) | (_, Unconnected) => {
            return verdict(
                "unconnected_on_one_side",
                "warning",
                "Connected on one side only".into(),
            )
        }
        _ => {}
    }
    if canonical(name_a, aliases) == canonical(name_b, aliases) {
        return verdict("match", "ok", String::new());
    }
    match (kind_a, kind_b) {
        (Unnamed, _) | (_, Unnamed) => verdict(
            "unnamed_net",
            "warning",
            "One side is on an automatically named net, so it cannot be compared by name; \
             name it in the schematic"
                .into(),
        ),
        (Ground, Ground) => verdict(
            "ground_names_differ",
            "warning",
            "Both ground, under different names; check they are meant to join".into(),
        ),
        (Power, Power) => match (
            voltage_of(short_name(name_a)),
            voltage_of(short_name(name_b)),
        ) {
            (Some(volts_a), Some(volts_b)) if (volts_a - volts_b).abs() > 1e-6 => verdict(
                "power_voltage_mismatch",
                "error",
                format!("{volts_a} V meets {volts_b} V"),
            ),
            (Some(_), Some(_)) => verdict(
                "same_voltage_names_differ",
                "warning",
                "Same voltage under different names; add a net alias if intended".into(),
            ),
            _ => verdict(
                "power_names_differ",
                "warning",
                "Two supply nets with different names".into(),
            ),
        },
        (Power, Ground) | (Ground, Power) => verdict(
            "power_ground_short",
            "error",
            "A supply meets ground: this shorts the supply".into(),
        ),
        (Signal, _) | (_, Signal) if kind_a != kind_b => verdict(
            "signal_on_supply",
            "error",
            format!(
                "A signal meets a {} net",
                if kind_a == Signal { kind_b } else { kind_a }.label()
            ),
        ),
        _ => verdict(
            "signal_names_differ",
            "warning",
            "Two signals with different names: an error unless it is a deliberate crossover \
             (TX to RX); add a net alias if intended"
                .into(),
        ),
    }
}

// ─── Connectors ──────────────────────────────────────────────────────────────

/// One pad (or schematic pin) of a connector.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ConnectorPad {
    pub number: String,
    /// `None` when the pad is on no net.
    pub net: Option<String>,
    /// Where the pad sits in board coordinates; `None` from a schematic.
    pub position: Option<Point>,
}

/// A connector as read from one board or schematic.
#[derive(Debug, Clone, Default)]
pub(crate) struct Connector {
    pub pads: Vec<ConnectorPad>,
    /// The footprint is on the back of its board; `None` from a schematic.
    pub on_back: Option<bool>,
}

impl Connector {
    /// The net of each pad number, the first pad's when several share one.
    fn net_by_number(&self) -> BTreeMap<&str, Option<&str>> {
        let mut nets = BTreeMap::new();
        for pad in self.pads.iter().filter(|pad| !pad.number.is_empty()) {
            nets.entry(pad.number.as_str())
                .or_insert(pad.net.as_deref());
        }
        nets
    }

    /// Pad numbers in natural order (2 before 10), without blanks.
    fn numbers(&self) -> Vec<&str> {
        let mut numbers = self
            .pads
            .iter()
            .map(|pad| pad.number.as_str())
            .filter(|number| !number.is_empty())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        numbers.sort_by(|a, b| natural_order(a, b));
        numbers
    }
}

/// Numbers by value, then other pad names alphabetically.
fn natural_order(a: &str, b: &str) -> std::cmp::Ordering {
    match (a.parse::<u64>(), b.parse::<u64>()) {
        (Ok(x), Ok(y)) => x.cmp(&y),
        (Ok(_), Err(_)) => std::cmp::Ordering::Less,
        (Err(_), Ok(_)) => std::cmp::Ordering::Greater,
        _ => a.cmp(b),
    }
}

/// A connector's pads from a parsed board; `None` when no footprint has that
/// reference.
pub(crate) fn connector_on_board(
    index: &konnect_sexp::board::PcbConnectivityIndex,
    reference: &str,
) -> Option<Connector> {
    use konnect_sexp::board::Side;
    let mut connector = Connector::default();
    for pad in super::diff_pair_order::net_pads(index)
        .into_iter()
        .filter(|pad| pad.reference == reference)
    {
        connector.on_back = Some(pad.on_back);
        connector.pads.push(ConnectorPad {
            number: pad.number,
            net: Some(pad.net),
            position: Some(pad.position),
        });
    }
    for site in index
        .pads_without_net()
        .iter()
        .filter(|site| site.reference == reference)
    {
        connector.on_back = Some(site.layer_side == Side::Back);
        connector.pads.push(ConnectorPad {
            number: site.pad_number.clone(),
            net: None,
            position: Some(site.at),
        });
    }
    (!connector.pads.is_empty()).then_some(connector)
}

/// A connector's pins and their nets from a single schematic sheet; `None`
/// when no symbol has that reference.
fn connector_in_schematic(tree: &konnect_sexp::SexpNode, reference: &str) -> Option<Connector> {
    use konnect_sexp::schematic::{extract_all_net_labels, extract_wires, pin_endpoint};
    let wires = extract_wires(tree);
    let labels = extract_all_net_labels(tree);
    let mut graph = super::sch_connectivity::net_graph_for(tree, &wires, &labels);
    let mut connector = Connector::default();
    for (_, pins) in crate::tools::placed_pins_by_reference(tree)
        .into_iter()
        .filter(|(instance, _)| instance.reference == reference)
    {
        for (pin, transform) in pins {
            let (x, y) = pin_endpoint(&pin, transform);
            connector.pads.push(ConnectorPad {
                number: pin.number.clone(),
                net: graph.net_at(x, y),
                position: None,
            });
        }
    }
    (!connector.pads.is_empty()).then_some(connector)
}

// ─── Mating ──────────────────────────────────────────────────────────────────

/// How two boards sit for a geometric ('mirrored') mating.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Stack {
    /// Both right way up, A above B.
    AAboveB,
    /// Both right way up, B above A.
    BAboveA,
    /// A turned over left to right onto B, top faces together.
    FaceToFace,
}

/// How the pins of the two connectors are paired.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Mating {
    Direct,
    FlatCable,
    PinMap(Vec<(String, String)>),
    Mirrored { stack: Stack, rotation_deg: f64 },
}

/// The pins paired up, and what could not be.
#[derive(Debug, Clone, Default)]
pub(crate) struct Pairing {
    /// (pin on A, pin on B).
    pub pairs: Vec<(String, String)>,
    pub unmatched_a: Vec<String>,
    pub unmatched_b: Vec<String>,
    pub notes: Vec<String>,
    /// For a geometric mating: what was found, as reported.
    pub geometry: Option<Value>,
}

/// Board A's pad position as seen in board B's coordinates, before the
/// translation between the two boards: turned over for a face-to-face stack,
/// then rotated.
///
/// KiCad's y axis points down the screen, so a counter-clockwise turn on
/// screen by θ maps (x, y) to (x cos θ + y sin θ, −x sin θ + y cos θ).
fn place_on_b(point: Point, stack: Stack, rotation_deg: f64) -> Point {
    // Turning a board over about its own y axis mirrors x; positions on the
    // other board are then read through the board, from B's side.
    let (x, y) = match stack {
        Stack::FaceToFace => (-point.0, point.1),
        Stack::AAboveB | Stack::BAboveA => point,
    };
    let (sin, cos) = rotation_deg.to_radians().sin_cos();
    (x * cos + y * sin, -x * sin + y * cos)
}

/// Pair the pins of two connectors as the mating says.
pub(crate) fn pair_pins(a: &Connector, b: &Connector, mating: &Mating) -> Pairing {
    let mut pairing = Pairing::default();
    let (numbers_a, numbers_b) = (a.numbers(), b.numbers());
    match mating {
        Mating::Direct => {
            for number in &numbers_a {
                if numbers_b.contains(number) {
                    pairing.pairs.push((number.to_string(), number.to_string()));
                }
            }
        }
        Mating::FlatCable => {
            // The cable's conductors run straight, and the two plugs face each
            // other, so conductor 1 at one end lands on the last pin at the
            // other: n meets count + 1 - n.
            let highest = |numbers: &[&str]| {
                numbers
                    .iter()
                    .filter_map(|number| number.parse::<u64>().ok())
                    .max()
            };
            match (highest(&numbers_a), highest(&numbers_b)) {
                (Some(count_a), Some(count_b)) => {
                    if count_a != count_b {
                        pairing.notes.push(format!(
                            "A has {count_a} numbered pins and B has {count_b}; pins are \
                             reversed over A's count"
                        ));
                    }
                    for number in &numbers_a {
                        let Ok(n) = number.parse::<u64>() else {
                            continue;
                        };
                        let other = (count_a + 1 - n).to_string();
                        if numbers_b.contains(&other.as_str()) {
                            pairing.pairs.push((number.to_string(), other));
                        }
                    }
                }
                _ => pairing
                    .notes
                    .push("A flat cable needs numbered pins on both connectors".into()),
            }
        }
        Mating::PinMap(map) => {
            for (pin_a, pin_b) in map {
                let known_a = numbers_a.contains(&pin_a.as_str());
                let known_b = numbers_b.contains(&pin_b.as_str());
                if !known_a || !known_b {
                    pairing.notes.push(format!(
                        "pin_map entry [{pin_a}, {pin_b}] names a pin the connector does not have"
                    ));
                }
                pairing.pairs.push((pin_a.clone(), pin_b.clone()));
            }
        }
        Mating::Mirrored {
            stack,
            rotation_deg,
        } => pair_by_position(a, b, *stack, *rotation_deg, &mut pairing),
    }
    let paired_a = pairing
        .pairs
        .iter()
        .map(|(pin, _)| pin.as_str())
        .collect::<BTreeSet<_>>();
    let paired_b = pairing
        .pairs
        .iter()
        .map(|(_, pin)| pin.as_str())
        .collect::<BTreeSet<_>>();
    pairing.unmatched_a = numbers_a
        .iter()
        .filter(|number| !paired_a.contains(*number))
        .map(|number| number.to_string())
        .collect();
    pairing.unmatched_b = numbers_b
        .iter()
        .filter(|number| !paired_b.contains(*number))
        .map(|number| number.to_string())
        .collect();
    pairing
}

/// A connector's numbered pads with their board positions.
fn placed(connector: &Connector) -> Vec<(&str, Point)> {
    connector
        .pads
        .iter()
        .filter(|pad| !pad.number.is_empty())
        .filter_map(|pad| Some((pad.number.as_str(), pad.position?)))
        .collect()
}

/// Pair pads that sit over each other when the boards are stacked.
///
/// Where the two boards are relative to each other is not in either file, so
/// the translation between them is found: every way of putting one A pad on
/// one B pad is tried, and the one under which the most A pads land on a B pad
/// wins (ties go to the one nearest to lining up the two connectors' middles).
/// The rotation between the boards is not searched; it is `rotation_deg`.
fn pair_by_position(
    a: &Connector,
    b: &Connector,
    stack: Stack,
    rotation_deg: f64,
    pairing: &mut Pairing,
) {
    let pads_a = placed(a)
        .into_iter()
        .map(|(number, at)| (number, place_on_b(at, stack, rotation_deg)))
        .collect::<Vec<_>>();
    let pads_b = placed(b);
    if pads_a.is_empty() || pads_b.is_empty() {
        pairing
            .notes
            .push("A 'mirrored' mating needs pad positions on both boards".into());
        return;
    }
    // Three tenths of the closest spacing between B's pads, within
    // 0.05..0.5 mm: close enough that no pad can land on two.
    let mut pitch = f64::INFINITY;
    for (index, (_, first)) in pads_b.iter().enumerate() {
        for (_, second) in &pads_b[index + 1..] {
            let gap = (first.0 - second.0).hypot(first.1 - second.1);
            if gap > 1e-3 {
                pitch = pitch.min(gap);
            }
        }
    }
    let tolerance = (pitch * 0.3).clamp(0.05, 0.5);
    let middle = |pads: &[(&str, Point)]| {
        let count = pads.len() as f64;
        (
            pads.iter().map(|(_, at)| at.0).sum::<f64>() / count,
            pads.iter().map(|(_, at)| at.1).sum::<f64>() / count,
        )
    };
    let (middle_a, middle_b) = (middle(&pads_a), middle(&pads_b));
    let nearest_b = |at: Point| {
        pads_b
            .iter()
            .map(|(number, spot)| (*number, (at.0 - spot.0).hypot(at.1 - spot.1)))
            .filter(|(_, distance)| *distance <= tolerance)
            .min_by(|x, y| x.1.total_cmp(&y.1))
    };
    let mut best: Option<(usize, f64, Point)> = None;
    for (_, from) in &pads_a {
        for (_, to) in &pads_b {
            let shift = (to.0 - from.0, to.1 - from.1);
            let landed = pads_a
                .iter()
                .filter(|(_, at)| nearest_b((at.0 + shift.0, at.1 + shift.1)).is_some())
                .count();
            // How far this shift is from lining up the two middles.
            let off_middle =
                (middle_a.0 + shift.0 - middle_b.0).hypot(middle_a.1 + shift.1 - middle_b.1);
            let better = match best {
                None => true,
                Some((count, distance, _)) => {
                    landed > count || (landed == count && off_middle < distance - 1e-9)
                }
            };
            if better {
                best = Some((landed, off_middle, shift));
            }
        }
    }
    let Some((landed, off_middle, shift)) = best else {
        return;
    };
    let mut seen = BTreeSet::new();
    for (number, at) in &pads_a {
        if let Some((other, _)) = nearest_b((at.0 + shift.0, at.1 + shift.1)) {
            if seen.insert((number.to_string(), other.to_string())) {
                pairing.pairs.push((number.to_string(), other.to_string()));
            }
        }
    }
    pairing.pairs.sort_by(|x, y| natural_order(&x.0, &y.0));
    if landed < pads_a.len().min(pads_b.len()) {
        pairing.notes.push(format!(
            "Only {landed} of A's {} pads land on a pad of B; check the stack and rotation_deg",
            pads_a.len()
        ));
    }
    if off_middle > 1.0 {
        pairing.notes.push(format!(
            "The best fit sets the connectors {:.2} mm off centre from each other: the \
             connectors are not the same size, or the stack or rotation is not the real one",
            off_middle
        ));
    }
    pairing.geometry = Some(json!({
        "pads_landed": landed,
        "tolerance_mm": round(tolerance),
        "off_centre_mm": round(off_middle),
    }));
}

/// Warnings about which face each connector is on, for a stacked mating:
/// the upper board's connector should be on its back face, the lower one's on
/// its front; face to face, both on the front.
fn side_notes(a: &Connector, b: &Connector, stack: Stack) -> Vec<String> {
    let (want_a_back, want_b_back) = match stack {
        Stack::AAboveB => (true, false),
        Stack::BAboveA => (false, true),
        Stack::FaceToFace => (false, false),
    };
    let mut notes = Vec::new();
    for (name, connector, want_back) in [("A", a, want_a_back), ("B", b, want_b_back)] {
        if let Some(on_back) = connector.on_back {
            if on_back != want_back {
                notes.push(format!(
                    "The connector on board {name} is on its {} face, but in this stack it has \
                     to face the other board from its {} face. Fine for a through-hole part \
                     whose body is on the other face; otherwise the stack is not the real one \
                     or the footprint is on the wrong side",
                    if on_back { "back" } else { "front" },
                    if want_back { "back" } else { "front" },
                ));
            }
        }
    }
    notes
}

/// Round to a micrometre for output.
fn round(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

/// One mated pin pair as reported.
fn pair_json(
    pin_a: &str,
    pin_b: &str,
    nets_a: &BTreeMap<&str, Option<&str>>,
    nets_b: &BTreeMap<&str, Option<&str>>,
    aliases: &BTreeMap<String, String>,
) -> (Value, Verdict) {
    let net_a = nets_a.get(pin_a).copied().flatten();
    let net_b = nets_b.get(pin_b).copied().flatten();
    let verdict = judge(net_a, net_b, aliases);
    let value = json!({
        "pin_a": pin_a,
        "pin_b": pin_b,
        "net_a": net_a,
        "net_b": net_b,
        "kind_a": net_kind(net_a.unwrap_or("")).label(),
        "kind_b": net_kind(net_b.unwrap_or("")).label(),
        "verdict": verdict.code,
        "severity": verdict.severity,
        "note": (!verdict.note.is_empty()).then_some(&verdict.note),
    });
    (value, verdict)
}

// ─── Handler ─────────────────────────────────────────────────────────────────

/// Read one side's connector: a schematic from its file, a board live or
/// saved. Returns the connector and how it was read, or the refusal to hand
/// back.
async fn read_side(
    ctx: &ToolContext,
    path: &Path,
    reference: &str,
    field: &str,
    source: crate::tools::board_source::BoardSource,
) -> Result<Result<(Connector, Value), CallToolResult>> {
    use crate::tools::board_source::{read_board, BoardRead};
    let not_found = |what: &str| {
        Ok(Err(invalid_arg(
            field,
            &format!("no {what} with reference {reference} in {}", path.display()),
        )))
    };
    if path.extension().is_some_and(|ext| ext == "kicad_sch") {
        let (_, tree) = match konnect_sexp::schematic::read_schematic(path) {
            Ok(read) => read,
            Err(error) => {
                return Ok(Err(CallToolResult::error_kind(
                    ToolErrorKind::FileNotFound {
                        path: path.display().to_string(),
                    },
                    format!("Cannot read {}: {error}", path.display()),
                )))
            }
        };
        return match connector_in_schematic(&tree, reference) {
            Some(connector) => Ok(Ok((
                connector,
                json!({ "source": "schematic_file", "note": "This sheet only: nets reach the pins through its own wires, labels and power symbols" }),
            ))),
            None => not_found("symbol"),
        };
    }
    let (text, state) = match read_board(ctx, path, source, "pad read", |client, document| {
        client.save_document_to_string_in(document)
    })
    .await?
    {
        BoardRead::Live(text) => (text, json!({ "source": "live" })),
        BoardRead::Saved(why) => match tokio::fs::read_to_string(path).await {
            Ok(text) => (
                text,
                json!({ "source": "saved_file", "note": why.detail() }),
            ),
            Err(error) => {
                return Ok(Err(CallToolResult::error_kind(
                    ToolErrorKind::FileNotFound {
                        path: path.display().to_string(),
                    },
                    format!("Cannot read {}: {error}", path.display()),
                )))
            }
        },
        BoardRead::Refused(refusal) => return Ok(Err(refusal)),
    };
    let tree = konnect_sexp::parse_sexp(&text)?;
    let index = konnect_sexp::board::PcbConnectivityIndex::build(&tree);
    match connector_on_board(&index, reference) {
        Some(connector) => Ok(Ok((connector, state))),
        None => not_found("footprint"),
    }
}

/// Read the mating from the arguments.
fn mating_from_args(args: &Value) -> Result<Mating, CallToolResult> {
    match args["mating"].as_str().unwrap_or("direct") {
        "direct" => Ok(Mating::Direct),
        "flat_cable" => Ok(Mating::FlatCable),
        "mirrored" => {
            let stack = match args["stack"].as_str().unwrap_or("a_above_b") {
                "a_above_b" => Stack::AAboveB,
                "b_above_a" => Stack::BAboveA,
                "face_to_face" => Stack::FaceToFace,
                _ => {
                    return Err(invalid_arg(
                        "stack",
                        "must be 'a_above_b', 'b_above_a' or 'face_to_face'",
                    ))
                }
            };
            let rotation_deg = match args.get("rotation_deg") {
                None | Some(Value::Null) => 0.0,
                Some(value) => match value.as_f64() {
                    Some(angle) if angle.is_finite() => angle,
                    _ => return Err(invalid_arg("rotation_deg", "must be a number of degrees")),
                },
            };
            Ok(Mating::Mirrored {
                stack,
                rotation_deg,
            })
        }
        "pin_map" => {
            let refusal = || invalid_arg("pin_map", "must be a list of [pin on A, pin on B] pairs");
            let Some(items) = args["pin_map"].as_array().filter(|items| !items.is_empty()) else {
                return Err(refusal());
            };
            let pin = |value: &Value| match value {
                Value::String(text) if !text.is_empty() => Some(text.clone()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            };
            let mut map = Vec::new();
            for item in items {
                match item.as_array().map(Vec::as_slice) {
                    Some([first, second]) => match (pin(first), pin(second)) {
                        (Some(pin_a), Some(pin_b)) => map.push((pin_a, pin_b)),
                        _ => return Err(refusal()),
                    },
                    _ => return Err(refusal()),
                }
            }
            Ok(Mating::PinMap(map))
        }
        _ => Err(invalid_arg(
            "mating",
            "must be 'direct', 'mirrored', 'flat_cable' or 'pin_map'",
        )),
    }
}

/// The `check_board_link` tool: read both connectors, pair their pins and
/// judge each pair.
pub(crate) async fn handle_check_board_link(
    args: &Value,
    ctx: &ToolContext,
) -> Result<CallToolResult> {
    use crate::tools::board_source::BoardSource;
    let board_a = get_path(args, "board_a")?;
    let board_b = get_path(args, "board_b")?;
    let mut references = Vec::new();
    for field in ["reference_a", "reference_b"] {
        match args[field].as_str().filter(|text| !text.is_empty()) {
            Some(reference) => references.push(reference.to_string()),
            None => {
                return Ok(invalid_arg(
                    field,
                    "must be a footprint reference such as J3",
                ))
            }
        }
    }
    let (reference_a, reference_b) = (references[0].clone(), references[1].clone());
    let mating = match mating_from_args(args) {
        Ok(mating) => mating,
        Err(refusal) => return Ok(refusal),
    };
    let aliases = match args.get("net_aliases") {
        None | Some(Value::Null) => BTreeMap::new(),
        Some(Value::Object(map)) => {
            let mut aliases = BTreeMap::new();
            for (from, to) in map {
                match to.as_str() {
                    Some(to) => {
                        aliases.insert(from.clone(), to.to_string());
                    }
                    None => {
                        return Ok(invalid_arg(
                            "net_aliases",
                            "must map net names to net names",
                        ))
                    }
                }
            }
            aliases
        }
        Some(_) => {
            return Ok(invalid_arg(
                "net_aliases",
                "must map net names to net names",
            ))
        }
    };
    let source = match BoardSource::from_args(args) {
        Ok(source) => source,
        Err(refusal) => return Ok(refusal),
    };

    let (connector_a, read_a) =
        match read_side(ctx, &board_a, &reference_a, "reference_a", source).await? {
            Ok(read) => read,
            Err(refusal) => return Ok(refusal),
        };
    let (connector_b, read_b) =
        match read_side(ctx, &board_b, &reference_b, "reference_b", source).await? {
            Ok(read) => read,
            Err(refusal) => return Ok(refusal),
        };
    if matches!(mating, Mating::Mirrored { .. })
        && (connector_a.on_back.is_none() || connector_b.on_back.is_none())
    {
        return Ok(invalid_arg(
            "mating",
            "'mirrored' works from pad positions, so both sides must be boards",
        ));
    }

    let mut pairing = pair_pins(&connector_a, &connector_b, &mating);
    if let Mating::Mirrored { stack, .. } = &mating {
        pairing
            .notes
            .extend(side_notes(&connector_a, &connector_b, *stack));
    }
    let (nets_a, nets_b) = (connector_a.net_by_number(), connector_b.net_by_number());
    let mut pins = Vec::new();
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for (pin_a, pin_b) in &pairing.pairs {
        let (value, verdict) = pair_json(pin_a, pin_b, &nets_a, &nets_b, &aliases);
        *counts.entry(verdict.severity).or_default() += 1;
        pins.push(value);
    }
    let unmatched = |pins: &[String], nets: &BTreeMap<&str, Option<&str>>| {
        pins.iter()
            .map(|pin| json!({ "pin": pin, "net": nets.get(pin.as_str()).copied().flatten() }))
            .collect::<Vec<_>>()
    };
    // A geometric mating that lands pin n on pin n is a direct one.
    let mirrored_is_direct = matches!(mating, Mating::Mirrored { .. })
        && !pairing.pairs.is_empty()
        && pairing.pairs.iter().all(|(pin_a, pin_b)| pin_a == pin_b);
    let errors = counts.get("error").copied().unwrap_or(0);
    let warnings = counts.get("warning").copied().unwrap_or(0);
    Ok(CallToolResult::json(&json!({
        "board_a": { "path": board_a.display().to_string(), "reference": reference_a, "read": read_a,
                     "side": connector_a.on_back.map(|back| if back { "back" } else { "front" }) },
        "board_b": { "path": board_b.display().to_string(), "reference": reference_b, "read": read_b,
                     "side": connector_b.on_back.map(|back| if back { "back" } else { "front" }) },
        "mating": args["mating"].as_str().unwrap_or("direct"),
        "geometry": pairing.geometry,
        "pins_mated_as_numbered": matches!(mating, Mating::Mirrored { .. }).then_some(mirrored_is_direct),
        "pairs_checked": pins.len(),
        "errors": errors,
        "warnings": warnings,
        "ok": counts.get("ok").copied().unwrap_or(0),
        "pins": pins,
        "unmatched_a": unmatched(&pairing.unmatched_a, &nets_a),
        "unmatched_b": unmatched(&pairing.unmatched_b, &nets_b),
        "notes": pairing.notes,
        "verdict": if errors > 0 { "mismatch" } else if warnings > 0 { "check_warnings" } else { "ok" },
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pad(number: &str, net: &str, x: f64, y: f64) -> ConnectorPad {
        ConnectorPad {
            number: number.into(),
            net: (!net.is_empty()).then(|| net.to_string()),
            position: Some((x, y)),
        }
    }

    /// A 2x10 header: odd pins in the left column, pin 1 at the top left,
    /// 2.54 mm pitch, centred on `centre`. `flipped` mirrors it left to right
    /// about its centre, as KiCad flips a footprint to the back.
    fn header(nets: &[&str; 20], centre: Point, flipped: bool) -> Connector {
        let pads = (0..20)
            .map(|index| {
                let column = if index % 2 == 0 { -1.27 } else { 1.27 };
                let row = (index / 2) as f64 * 2.54 - 11.43;
                let x = if flipped { -column } else { column };
                pad(
                    &(index + 1).to_string(),
                    nets[index],
                    centre.0 + x,
                    centre.1 + row,
                )
            })
            .collect();
        Connector {
            pads,
            on_back: Some(flipped),
        }
    }

    const MAIN: [&str; 20] = [
        "/+3V3", "GND", "/SDA", "/SCL", "+5V", "GND", "/INT", "/RST", "", "", "", "", "", "", "",
        "", "", "", "", "GND",
    ];

    fn aliases() -> BTreeMap<String, String> {
        BTreeMap::new()
    }

    #[test]
    fn net_kinds_and_voltages_are_read_from_names() {
        assert_eq!(net_kind("/UI/GND"), NetKind::Ground);
        assert_eq!(net_kind("AGND"), NetKind::Ground);
        assert_eq!(net_kind("+3V3"), NetKind::Power);
        assert_eq!(net_kind("3V3_UI"), NetKind::Power);
        assert_eq!(net_kind("VBUS"), NetKind::Power);
        assert_eq!(net_kind("/UI/SCL"), NetKind::Signal);
        assert_eq!(net_kind("USB3_RX_P"), NetKind::Signal);
        assert_eq!(net_kind("Net-(J1-Pad3)"), NetKind::Unnamed);
        assert_eq!(net_kind("unconnected-(J1-Pad3)"), NetKind::Unconnected);
        assert_eq!(voltage_of("3V3"), Some(3.3));
        assert_eq!(voltage_of("+3.3V"), Some(3.3));
        assert_eq!(voltage_of("VCC_1V8"), Some(1.8));
        assert_eq!(voltage_of("+12V"), Some(12.0));
        assert_eq!(voltage_of("USB3_DP"), None);
    }

    #[test]
    fn verdicts_cover_matches_shorts_and_open_pins() {
        let judge_codes = |a: &str, b: &str| judge(Some(a), Some(b), &aliases()).code;
        assert_eq!(judge_codes("/UI/SCL", "SCL"), "match");
        assert_eq!(judge_codes("+3V3", "GND"), "power_ground_short");
        assert_eq!(judge_codes("SDA", "GND"), "signal_on_supply");
        assert_eq!(judge_codes("+3V3", "+5V"), "power_voltage_mismatch");
        assert_eq!(judge_codes("+3V3", "3V3_UI"), "same_voltage_names_differ");
        assert_eq!(judge_codes("GND", "AGND"), "ground_names_differ");
        assert_eq!(judge_codes("TX", "RX"), "signal_names_differ");
        assert_eq!(
            judge(Some("SDA"), None, &aliases()).code,
            "unconnected_on_one_side"
        );
        assert_eq!(judge(None, None, &aliases()).code, "both_unconnected");
        let aliased = [("3V3_UI".to_string(), "+3V3".to_string())]
            .into_iter()
            .collect();
        assert_eq!(
            judge(Some("+3V3"), Some("/UI/3V3_UI"), &aliased).code,
            "match"
        );
    }

    #[test]
    fn direct_mating_pairs_equal_numbers() {
        let a = header(&MAIN, (0.0, 0.0), false);
        let b = header(&MAIN, (50.0, 50.0), false);
        let pairing = pair_pins(&a, &b, &Mating::Direct);
        assert_eq!(pairing.pairs.len(), 20);
        assert!(pairing.pairs.iter().all(|(x, y)| x == y));
        assert_eq!(pairing.pairs[1], ("2".to_string(), "2".to_string()));
    }

    #[test]
    fn a_flat_cable_reverses_the_pins() {
        let a = header(&MAIN, (0.0, 0.0), false);
        let b = header(&MAIN, (0.0, 0.0), false);
        let pairing = pair_pins(&a, &b, &Mating::FlatCable);
        assert!(pairing.pairs.contains(&("1".into(), "20".into())));
        assert!(pairing.pairs.contains(&("20".into(), "1".into())));
        assert!(pairing.pairs.contains(&("7".into(), "14".into())));
        assert!(pairing.unmatched_a.is_empty());
    }

    #[test]
    fn a_pin_map_is_taken_as_given_and_unknown_pins_noted() {
        let a = header(&MAIN, (0.0, 0.0), false);
        let b = header(&MAIN, (0.0, 0.0), false);
        let map = Mating::PinMap(vec![("1".into(), "3".into()), ("2".into(), "99".into())]);
        let pairing = pair_pins(&a, &b, &map);
        assert_eq!(pairing.pairs.len(), 2);
        assert_eq!(pairing.notes.len(), 1);
        assert_eq!(pairing.unmatched_a.len(), 18);
    }

    #[test]
    fn a_header_flipped_by_mistake_puts_pin_1_on_pin_2() {
        // The UI board sits above the main board, its header on its back. The
        // same footprint was flipped without swapping the columns, so pin 1
        // lands where the main board has pin 2: 3V3 on GND.
        let ui = header(&MAIN, (10.0, 20.0), true);
        let main = header(&MAIN, (80.0, 40.0), false);
        let mating = Mating::Mirrored {
            stack: Stack::AAboveB,
            rotation_deg: 0.0,
        };
        let pairing = pair_pins(&ui, &main, &mating);
        assert_eq!(pairing.pairs.len(), 20, "{pairing:?}");
        assert!(pairing.pairs.contains(&("1".into(), "2".into())));
        assert!(pairing.pairs.contains(&("2".into(), "1".into())));
        assert!(side_notes(&ui, &main, Stack::AAboveB).is_empty());
        let (nets_a, nets_b) = (ui.net_by_number(), main.net_by_number());
        let (_, verdict) = pair_json("1", "2", &nets_a, &nets_b, &aliases());
        assert_eq!(verdict.code, "power_ground_short");
    }

    #[test]
    fn a_back_footprint_drawn_to_line_up_mates_pin_for_pin() {
        // The upper board's footprint is on its back but its pads, seen from
        // above, sit where the lower board's do: pins meet by number.
        let upper = Connector {
            on_back: Some(true),
            ..header(&MAIN, (0.0, 0.0), false)
        };
        let lower = header(&MAIN, (30.0, -5.0), false);
        let pairing = pair_pins(
            &upper,
            &lower,
            &Mating::Mirrored {
                stack: Stack::AAboveB,
                rotation_deg: 0.0,
            },
        );
        assert_eq!(pairing.pairs.len(), 20);
        assert!(pairing.pairs.iter().all(|(x, y)| x == y), "{pairing:?}");
        assert!(pairing.notes.is_empty(), "{:?}", pairing.notes);
    }

    #[test]
    fn face_to_face_turns_board_a_over() {
        // A front-side header on A, turned over onto B's identical front-side
        // header: the turn-over mirrors A, so pin 1 meets pin 2.
        let a = header(&MAIN, (0.0, 0.0), false);
        let b = header(&MAIN, (5.0, 5.0), false);
        let stacked = Mating::Mirrored {
            stack: Stack::FaceToFace,
            rotation_deg: 0.0,
        };
        let pairing = pair_pins(&a, &b, &stacked);
        assert!(pairing.pairs.contains(&("1".into(), "2".into())));
        // Drawn as the mirror image on A, it mates pin for pin.
        let mirrored = header(&MAIN, (0.0, 0.0), true);
        let pairing = pair_pins(&mirrored, &b, &stacked);
        assert!(pairing.pairs.iter().all(|(x, y)| x == y), "{pairing:?}");
    }

    #[test]
    fn rotation_is_applied_before_matching() {
        // B is A turned a quarter turn on screen; with that rotation given,
        // the pins meet by number.
        let a = header(&MAIN, (0.0, 0.0), false);
        let mut b = a.clone();
        for pad in &mut b.pads {
            pad.position = Some(place_on_b(pad.position.unwrap(), Stack::AAboveB, 90.0));
        }
        let pairing = pair_pins(
            &a,
            &b,
            &Mating::Mirrored {
                stack: Stack::AAboveB,
                rotation_deg: 90.0,
            },
        );
        assert_eq!(pairing.pairs.len(), 20);
        assert!(pairing.pairs.iter().all(|(x, y)| x == y));
    }

    #[test]
    fn the_side_check_flags_a_connector_facing_away() {
        let a = header(&MAIN, (0.0, 0.0), false);
        let b = header(&MAIN, (0.0, 0.0), false);
        let notes = side_notes(&a, &b, Stack::AAboveB);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("board A"));
    }
}
