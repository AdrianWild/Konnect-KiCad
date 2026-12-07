//! Konnect's own Specctra DSN writer for any board, from KiCad's live data.
//!
//! `export_board_dsn` normally runs KiCad's exporter through KiCad's Python.
//! KiCad 11 removes that Python module, and some installs lack it; this writer
//! covers them through KiCad's IPC API instead, which both versions serve.
//!
//! It takes every pad's copper exactly as KiCad computes it
//! (`GetPadShapeAsPolygon`, per copper layer), so no pad shape is guessed. Each
//! footprint becomes an image placed at the origin with its pins at absolute
//! board positions — the form proven on a real 4-layer board with Freerouting
//! — so parts on the back need no mirroring and the placement section of the
//! routed session means nothing (`import_specctra_session` ignores it). Via
//! padstacks are named the way KiCad names them, `Via[0-3]_600:300_um`, which
//! is how the importer learns each via's drill.

use anyhow::{bail, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

pub(crate) type Point = (f64, f64);

#[derive(Debug, Clone)]
pub(crate) struct DsnPad {
    pub reference: String,
    pub number: String,
    pub net: String,
    pub centre: Point,
    /// Copper outline per copper layer, absolute board mm.
    pub copper: Vec<(String, Vec<Point>)>,
    /// A plated or non-plated hole's diameter, for an NPTH keepout.
    pub npth_drill_mm: Option<f64>,
    /// A round pad's diameter: written as a true circle, not KiCad's
    /// segment approximation, whose edges sit inside the real copper.
    pub round_diameter_mm: Option<f64>,
}

/// How far a curved pad outline is pushed out. KiCad approximates arcs to
/// within 0.005 mm, with the vertices on the curve, so the true copper bulges
/// past each segment by up to that; 0.01 mm covers it with room.
const CURVE_MARGIN_MM: f64 = 0.01;

/// Push an outline out from its centre by `margin`, when it is a curve
/// approximation (more than the 4 to 8 vertices of a straight-sided pad).
fn expanded(points: &[Point], centre: Point, margin: f64) -> Vec<Point> {
    if points.len() <= 8 {
        return points.to_vec();
    }
    points
        .iter()
        .map(|&(x, y)| {
            let (dx, dy) = (x - centre.0, y - centre.1);
            let length = dx.hypot(dy);
            if length < 1e-9 {
                (x, y)
            } else {
                let scale = (length + margin) / length;
                (centre.0 + dx * scale, centre.1 + dy * scale)
            }
        })
        .collect()
}

#[derive(Debug, Clone)]
pub(crate) struct DsnClass {
    pub name: String,
    pub nets: Vec<String>,
    pub width_mm: f64,
    pub clearance_mm: f64,
    pub via_diameter_mm: f64,
    pub via_drill_mm: f64,
}

#[derive(Debug, Clone)]
pub(crate) struct DsnTrack {
    pub net: String,
    pub layer: String,
    pub width_mm: f64,
    pub points: Vec<Point>,
    pub locked: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct DsnVia {
    pub net: String,
    pub at: Point,
    pub diameter_mm: f64,
    pub drill_mm: f64,
    pub first_layer: usize,
    pub last_layer: usize,
    pub locked: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct DsnBoard {
    pub name: String,
    /// Copper layers top to bottom.
    pub copper_layers: Vec<String>,
    /// Board outline (and cutouts) as segments.
    pub edges: Vec<(Point, Point)>,
    pub pads: Vec<DsnPad>,
    pub classes: Vec<DsnClass>,
    /// Copper zones: net, layer, outline.
    pub zones: Vec<(String, String, Vec<Point>)>,
    pub tracks: Vec<DsnTrack>,
    pub vias: Vec<DsnVia>,
    /// Nets left out of the routing job; their pads stay as obstacles.
    pub unrouted: BTreeSet<String>,
}

/// Micrometres, Y up, to one tenth of a micrometre.
fn um(value_mm: f64) -> String {
    let value = (value_mm * 10_000.0).round() / 10.0;
    if value == value.trunc() {
        format!("{}", value as i64)
    } else {
        format!("{value:.1}")
    }
}

fn xy(p: Point) -> String {
    format!("{} {}", um(p.0), um(-p.1))
}

/// A quoted Specctra token. A double quote inside a name cannot be carried,
/// so it becomes a single quote (KiCad nets never contain one in practice).
fn q(text: &str) -> String {
    format!("\"{}\"", text.replace('"', "'"))
}

/// A token as KiCad's exporter writes it: bare when it holds only characters
/// a bare Specctra token can, quoted otherwise. Freerouting rejects a quoted
/// `"REF-PIN"` in a net's pin list, so pin references must stay bare.
fn bare(text: &str) -> String {
    let plain = !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-.+@~/:#$%&*!?=<>[]{}|^".contains(c));
    if plain {
        text.to_string()
    } else {
        q(text)
    }
}

/// Chain segments into closed loops, by endpoints within 0.1 µm.
pub(crate) fn loops(edges: &[(Point, Point)]) -> Vec<Vec<Point>> {
    let same = |a: Point, b: Point| (a.0 - b.0).abs() < 1e-4 && (a.1 - b.1).abs() < 1e-4;
    let mut left = edges.to_vec();
    let mut found = Vec::new();
    while let Some((start, next)) = left.pop() {
        let mut ring = vec![start, next];
        loop {
            let tail = *ring.last().expect("ring has points");
            if same(tail, ring[0]) && ring.len() > 3 {
                ring.pop();
                break;
            }
            let Some(index) = left
                .iter()
                .position(|(a, b)| same(*a, tail) || same(*b, tail))
            else {
                break;
            };
            let (a, b) = left.swap_remove(index);
            ring.push(if same(a, tail) { b } else { a });
        }
        if ring.len() >= 3 {
            found.push(ring);
        }
    }
    found
}

fn area(ring: &[Point]) -> f64 {
    (0..ring.len())
        .map(|i| {
            let (a, b) = (ring[i], ring[(i + 1) % ring.len()]);
            a.0 * b.1 - b.0 * a.1
        })
        .sum::<f64>()
        / 2.0
}

fn via_padstack_name(board: &DsnBoard, first: usize, last: usize, dia: f64, drill: f64) -> String {
    let _ = board;
    format!(
        "Via[{first}-{last}]_{}:{}_um",
        (dia * 1000.0).round() as i64,
        (drill * 1000.0).round() as i64
    )
}

/// Write the DSN.
pub(crate) fn write_dsn(board: &DsnBoard) -> Result<String> {
    if board.copper_layers.len() < 2 {
        bail!("the board has fewer than two copper layers");
    }
    let rings = loops(&board.edges);
    let Some(outline) = rings
        .iter()
        .max_by(|a, b| area(a).abs().total_cmp(&area(b).abs()))
    else {
        bail!("the board has no closed outline on Edge.Cuts");
    };
    let cutouts = rings
        .iter()
        .filter(|ring| !std::ptr::eq(*ring, outline))
        .collect::<Vec<_>>();
    let last_layer = board.copper_layers.len() - 1;
    let layer_index = |name: &str| board.copper_layers.iter().position(|l| l == name);

    let mut out = String::new();
    writeln!(out, "(pcb {}", q(&board.name))?;
    out.push_str(
        "  (parser\n    (string_quote \")\n    (space_in_quoted_tokens on)\n    \
         (host_cad \"KiCad's Pcbnew\")\n    (host_version \"Konnect\")\n  )\n",
    );
    out.push_str("  (resolution um 10)\n  (unit um)\n  (structure\n");
    for (index, layer) in board.copper_layers.iter().enumerate() {
        writeln!(
            out,
            "    (layer {} (type signal) (property (index {index})))",
            q(layer)
        )?;
    }
    write!(out, "    (boundary (path pcb 0")?;
    for p in outline.iter().chain(outline.first()) {
        write!(out, "  {}", xy(*p))?;
    }
    out.push_str("))\n");
    for ring in &cutouts {
        for layer in &board.copper_layers {
            write!(out, "    (keepout \"\" (polygon {} 0", q(layer))?;
            for p in ring.iter() {
                write!(out, "  {}", xy(*p))?;
            }
            out.push_str("))\n");
        }
    }
    for (net, layer, points) in &board.zones {
        if net.is_empty() || points.len() < 3 {
            continue;
        }
        write!(out, "    (plane {} (polygon {} 0", q(net), q(layer))?;
        for p in points {
            write!(out, "  {}", xy(*p))?;
        }
        out.push_str("))\n");
    }

    // Via padstacks: one per class, plus any existing via geometry.
    let mut via_stacks: BTreeMap<String, (usize, usize, f64)> = BTreeMap::new();
    for class in &board.classes {
        let name = via_padstack_name(
            board,
            0,
            last_layer,
            class.via_diameter_mm,
            class.via_drill_mm,
        );
        via_stacks.insert(name, (0, last_layer, class.via_diameter_mm));
    }
    for via in &board.vias {
        let name = via_padstack_name(
            board,
            via.first_layer,
            via.last_layer,
            via.diameter_mm,
            via.drill_mm,
        );
        via_stacks.insert(name, (via.first_layer, via.last_layer, via.diameter_mm));
    }
    write!(out, "    (via")?;
    for name in via_stacks.keys() {
        write!(out, " {}", q(name))?;
    }
    out.push_str(")\n");
    let default = board
        .classes
        .iter()
        .find(|class| class.name == "Default")
        .or(board.classes.first());
    if let Some(class) = default {
        writeln!(
            out,
            "    (rule (width {}) (clearance {}))",
            um(class.width_mm),
            um(class.clearance_mm)
        )?;
    }
    out.push_str("  )\n");

    // Images: one per footprint, at the origin, pins at absolute positions.
    let mut by_reference: BTreeMap<&str, Vec<&DsnPad>> = BTreeMap::new();
    for pad in &board.pads {
        by_reference.entry(&pad.reference).or_default().push(pad);
    }
    out.push_str("  (placement\n");
    for reference in by_reference.keys() {
        writeln!(
            out,
            "    (component {} (place {} 0 0 front 0))",
            q(&format!("IMG_{reference}")),
            q(reference)
        )?;
    }
    out.push_str("  )\n  (library\n");
    let mut padstacks: BTreeMap<String, String> = BTreeMap::new();
    let mut net_pins: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (reference, pads) in &by_reference {
        writeln!(out, "    (image {}", q(&format!("IMG_{reference}")))?;
        let mut used: BTreeMap<String, usize> = BTreeMap::new();
        for pad in pads {
            if let Some(drill) = pad.npth_drill_mm {
                for layer in &board.copper_layers {
                    writeln!(
                        out,
                        "      (keepout \"\" (circle {} {} {}))",
                        q(layer),
                        um(drill),
                        xy(pad.centre)
                    )?;
                }
                continue;
            }
            let shapes = pad
                .copper
                .iter()
                .filter(|(layer, points)| points.len() >= 3 && layer_index(layer).is_some())
                .map(|(layer, points)| {
                    if let Some(diameter) = pad.round_diameter_mm {
                        return format!("      (shape (circle {} {}))\n", q(layer), um(diameter));
                    }
                    let mut text = format!("      (shape (polygon {} 0", q(layer));
                    for p in &expanded(points, pad.centre, CURVE_MARGIN_MM) {
                        text.push_str(&format!(
                            "  {}",
                            xy((p.0 - pad.centre.0, p.1 - pad.centre.1))
                        ));
                    }
                    text.push_str("))\n");
                    text
                })
                .collect::<String>();
            if shapes.is_empty() {
                continue;
            }
            let stack_name = match padstacks.iter().find(|(_, body)| **body == shapes) {
                Some((name, _)) => name.clone(),
                None => {
                    let name = format!("PS{}", padstacks.len());
                    padstacks.insert(name.clone(), shapes);
                    name
                }
            };
            let base = if pad.number.is_empty() {
                "~".to_string()
            } else {
                pad.number.clone()
            };
            let seen = used.entry(base.clone()).or_default();
            let pin = if *seen == 0 {
                base.clone()
            } else {
                format!("{base}@{seen}")
            };
            *seen += 1;
            writeln!(
                out,
                "      (pin {} {} {})",
                q(&stack_name),
                q(&pin),
                xy(pad.centre)
            )?;
            if !pad.net.is_empty() && !board.unrouted.contains(&pad.net) {
                net_pins
                    .entry(pad.net.clone())
                    .or_default()
                    .push(format!("{reference}-{pin}"));
            }
        }
        out.push_str("    )\n");
    }
    for (name, shapes) in &padstacks {
        writeln!(out, "    (padstack {}", q(name))?;
        out.push_str(shapes);
        out.push_str("      (attach off)\n    )\n");
    }
    for (name, (first, last, diameter)) in &via_stacks {
        writeln!(out, "    (padstack {}", q(name))?;
        for layer in &board.copper_layers[*first..=*last] {
            writeln!(out, "      (shape (circle {} {}))", q(layer), um(*diameter))?;
        }
        out.push_str("      (attach off)\n    )\n");
    }
    out.push_str("  )\n  (network\n");
    let routed = net_pins
        .iter()
        .filter(|(_, pins)| pins.len() >= 2)
        .collect::<BTreeMap<_, _>>();
    for (net, pins) in &routed {
        writeln!(out, "    (net {}", q(net))?;
        out.push_str("      (pins");
        for pin in pins.iter() {
            write!(out, " {}", bare(pin))?;
        }
        out.push_str(")\n    )\n");
    }
    for class in &board.classes {
        let nets = class
            .nets
            .iter()
            .filter(|net| routed.contains_key(net))
            .collect::<Vec<_>>();
        if nets.is_empty() {
            continue;
        }
        write!(out, "    (class {}", q(&format!("kicad_{}", class.name)))?;
        for net in nets {
            write!(out, " {}", q(net))?;
        }
        writeln!(
            out,
            "\n      (circuit (use_via {}))\n      (rule (width {}) (clearance {}))\n    )",
            q(&via_padstack_name(
                board,
                0,
                last_layer,
                class.via_diameter_mm,
                class.via_drill_mm
            )),
            um(class.width_mm),
            um(class.clearance_mm)
        )?;
    }
    out.push_str("  )\n  (wiring\n");
    for track in &board.tracks {
        if track.net.is_empty() || layer_index(&track.layer).is_none() || track.points.len() < 2 {
            continue;
        }
        write!(
            out,
            "    (wire (path {} {}",
            q(&track.layer),
            um(track.width_mm)
        )?;
        for p in &track.points {
            write!(out, "  {}", xy(*p))?;
        }
        writeln!(
            out,
            ")(net {})(type {}))",
            q(&track.net),
            if track.locked { "protect" } else { "route" }
        )?;
    }
    for via in &board.vias {
        if via.net.is_empty() {
            continue;
        }
        writeln!(
            out,
            "    (via {} {} (net {})(type {}))",
            q(&via_padstack_name(
                board,
                via.first_layer,
                via.last_layer,
                via.diameter_mm,
                via.drill_mm
            )),
            xy(via.at),
            q(&via.net),
            if via.locked { "protect" } else { "route" }
        )?;
    }
    out.push_str("  )\n)\n");
    Ok(out)
}

// ─── Editing a written DSN ──────────────────────────────────────────────────
//
// `export_board_dsn` options that change what the autorouter sees. They work
// on DSN text, so the same edits apply to KiCad's exporter and to Konnect's.

/// Which nets a layer rule restricts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LayerRuleTarget {
    /// One net, by its name in the DSN.
    Net(String),
    /// A net class, by its KiCad name ("Default") or its DSN name ("kicad_default").
    Class(String),
}

/// Copper layers some nets may route on; every other layer is closed to them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LayerRule {
    pub target: LayerRuleTarget,
    /// Layer names as the DSN writes them.
    pub allowed_layers: Vec<String>,
}

/// Edits to a written DSN. The default changes nothing.
#[derive(Debug, Clone, Default)]
pub(crate) struct DsnEdits {
    /// Remove the `plane` areas (copper zones), so they no longer block vias.
    pub drop_planes: bool,
    /// Remove rule-area keepouts (`keepout`, `wire_keepout`, `via_keepout`, …).
    /// Board cutouts stay.
    pub drop_keepouts: bool,
    /// Nets whose existing wiring the autorouter must keep.
    pub protect_nets: BTreeSet<String>,
    /// Remove the unlocked existing wiring of routed nets not in `protect_nets`,
    /// so the autorouter routes them afresh.
    pub free_existing: bool,
    pub layer_rules: Vec<LayerRule>,
}

impl DsnEdits {
    /// True when the edits leave a DSN exactly as it is.
    pub(crate) fn is_empty(&self) -> bool {
        !self.drop_planes
            && !self.drop_keepouts
            && self.protect_nets.is_empty()
            && !self.free_existing
            && self.layer_rules.is_empty()
    }
}

/// A layer rule as it went into the DSN.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct AppliedLayerRule {
    /// The DSN class that carries the rule.
    pub class: String,
    pub nets: Vec<String>,
    pub allowed_layers: Vec<String>,
}

/// What [`edit_dsn`] changed.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub(crate) struct DsnEditReport {
    pub planes_dropped: usize,
    pub plane_nets_dropped: Vec<String>,
    pub keepouts_dropped: usize,
    /// Keepouts that are holes in the board outline, never dropped.
    pub board_cutouts_kept: usize,
    /// Existing wires and vias marked `protect`.
    pub wiring_protected: usize,
    /// Existing wires and vias marked `normal`, which the autorouter may rip up.
    pub wiring_left_free: usize,
    /// Existing wires and vias removed by `free_existing`.
    pub wiring_dropped: usize,
    pub protect_nets_without_wiring: Vec<String>,
    pub layer_rules: Vec<AppliedLayerRule>,
    #[serde(skip)]
    pub warnings: Vec<String>,
}

/// One element of a DSN with its byte range in the text.
#[derive(Debug)]
enum DsnNode {
    Atom {
        start: usize,
        end: usize,
    },
    List {
        start: usize,
        end: usize,
        children: Vec<DsnNode>,
    },
}

impl DsnNode {
    fn start(&self) -> usize {
        match self {
            DsnNode::Atom { start, .. } | DsnNode::List { start, .. } => *start,
        }
    }

    fn end(&self) -> usize {
        match self {
            DsnNode::Atom { end, .. } | DsnNode::List { end, .. } => *end,
        }
    }

    fn children(&self) -> &[DsnNode] {
        match self {
            DsnNode::List { children, .. } => children,
            DsnNode::Atom { .. } => &[],
        }
    }

    /// An atom's text as written, quotes included.
    fn raw<'a>(&self, text: &'a str) -> Option<&'a str> {
        match self {
            DsnNode::Atom { start, end } => Some(&text[*start..*end]),
            DsnNode::List { .. } => None,
        }
    }

    /// An atom's text without its quotes.
    fn name(&self, text: &str) -> Option<String> {
        let raw = self.raw(text)?;
        Some(
            match raw.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
                Some(inner) => inner.to_string(),
                None => raw.to_string(),
            },
        )
    }

    /// A list's first atom.
    fn head<'a>(&self, text: &'a str) -> Option<&'a str> {
        self.children().first()?.raw(text)
    }

    /// The list's child lists that start with `head`.
    fn lists<'n>(&'n self, text: &str, head: &str) -> Vec<&'n DsnNode> {
        self.children()
            .iter()
            .filter(|child| matches!(child, DsnNode::List { .. }) && child.head(text) == Some(head))
            .collect()
    }

    /// The list's first child list that starts with `head`.
    fn first_list<'n>(&'n self, text: &str, head: &str) -> Option<&'n DsnNode> {
        self.lists(text, head).into_iter().next()
    }

    /// The second element's unquoted text: the name of a `(net NAME)`, `(layer NAME …)`.
    fn second_name(&self, text: &str) -> Option<String> {
        self.children().get(1)?.name(text)
    }
}

/// Read a DSN into nodes with byte ranges, for editing in place.
fn scan_dsn(text: &str) -> Result<DsnNode> {
    let bytes = text.as_bytes();
    let mut stack: Vec<(usize, Vec<DsnNode>)> = Vec::new();
    let mut root = None;
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        if byte.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if byte == b')' {
            let Some((start, children)) = stack.pop() else {
                bail!("the DSN has an unbalanced ')' at byte {i}");
            };
            let node = DsnNode::List {
                start,
                end: i + 1,
                children,
            };
            match stack.last_mut() {
                Some((_, siblings)) => siblings.push(node),
                None if root.is_none() => root = Some(node),
                None => bail!("the DSN holds more than one top-level list"),
            }
            i += 1;
            continue;
        }
        if byte == b'(' {
            stack.push((i, Vec::new()));
            i += 1;
            continue;
        }
        let Some((_, siblings)) = stack.last_mut() else {
            bail!("the DSN has text outside its top-level list at byte {i}");
        };
        let start = i;
        // `(string_quote ")` names the quote character itself: that lone `"`
        // is an atom, not the start of a quoted name.
        let names_the_quote =
            siblings.len() == 1 && siblings[0].raw(text) == Some("string_quote") && byte == b'"';
        if byte == b'"' && !names_the_quote {
            let close = text[i + 1..]
                .find('"')
                .ok_or_else(|| anyhow::anyhow!("the DSN has an unterminated quoted name"))?;
            i += close + 2;
        } else if names_the_quote {
            i += 1;
        } else {
            while i < bytes.len()
                && !bytes[i].is_ascii_whitespace()
                && bytes[i] != b'('
                && bytes[i] != b')'
            {
                i += 1;
            }
        }
        siblings.push(DsnNode::Atom { start, end: i });
    }
    if !stack.is_empty() {
        bail!("the DSN ends inside an open list");
    }
    root.ok_or_else(|| anyhow::anyhow!("the DSN is empty"))
}

/// The range that removes a node, with the line's indentation and line break
/// when nothing else stands before it on its line.
fn removal_range(text: &str, node: &DsnNode) -> (usize, usize) {
    let start = node.start();
    let line_start = text[..start].rfind('\n').unwrap_or(start);
    if text[line_start..start].trim().is_empty() {
        (line_start, node.end())
    } else {
        (start, node.end())
    }
}

/// Keepout kinds a rule area exports as. Freerouting 2.5 reads `keepout`
/// (no wires, no vias) and `via_keepout`; KiCad also writes `wire_keepout`.
const KEEPOUT_HEADS: [&str; 5] = [
    "keepout",
    "wire_keepout",
    "via_keepout",
    "bend_keepout",
    "elongate_keepout",
];

/// Apply [`DsnEdits`] to a DSN. Edits that change nothing return the text as is.
///
/// Refuses, writing nothing, when a layer rule names a layer, net or class the
/// DSN does not have.
pub(crate) fn edit_dsn(dsn: &str, edits: &DsnEdits) -> Result<(String, DsnEditReport)> {
    let mut report = DsnEditReport::default();
    if edits.is_empty() {
        return Ok((dsn.to_string(), report));
    }
    let root = scan_dsn(dsn)?;
    if root.head(dsn) != Some("pcb") {
        bail!("not a Specctra design: the DSN does not start with 'pcb'");
    }
    let section = |head: &str| root.first_list(dsn, head);
    let structure =
        section("structure").ok_or_else(|| anyhow::anyhow!("the DSN has no structure section"))?;
    let network =
        section("network").ok_or_else(|| anyhow::anyhow!("the DSN has no network section"))?;
    // (start, end, replacement), applied back to front.
    let mut changes: Vec<(usize, usize, String)> = Vec::new();

    // Layers as the DSN names them, top to bottom, with their Specctra type.
    let layers = structure
        .lists(dsn, "layer")
        .into_iter()
        .filter_map(|layer| {
            let raw = layer.children().get(1)?.raw(dsn)?.to_string();
            let name = layer.second_name(dsn)?;
            let kind = layer
                .first_list(dsn, "type")
                .and_then(|kind| kind.second_name(dsn))
                .unwrap_or_else(|| "signal".to_string());
            Some((name, raw, kind))
        })
        .collect::<Vec<_>>();

    if edits.drop_planes {
        for plane in structure.lists(dsn, "plane") {
            let (from, to) = removal_range(dsn, plane);
            changes.push((from, to, String::new()));
            report.planes_dropped += 1;
            if let Some(net) = plane.second_name(dsn) {
                report.plane_nets_dropped.push(net);
            }
        }
        report.plane_nets_dropped.sort();
        report.plane_nets_dropped.dedup();
        let power = layers
            .iter()
            .filter(|(_, _, kind)| kind == "power")
            .map(|(name, _, _)| name.as_str())
            .collect::<Vec<_>>();
        if !power.is_empty() {
            report.warnings.push(format!(
                "layer(s) {} are typed 'power' in the DSN (KiCad's layer type), and Freerouting \
                 routes no wires on a power layer even with its planes dropped",
                power.join(", ")
            ));
        }
    }

    if edits.drop_keepouts {
        for keepout in structure.children() {
            if !matches!(keepout, DsnNode::List { .. })
                || !keepout
                    .head(dsn)
                    .is_some_and(|head| KEEPOUT_HEADS.contains(&head))
            {
                continue;
            }
            // KiCad writes a hole in the board outline as a keepout on the
            // layer `signal` (Specctra for "every signal layer"); a rule area
            // names its copper layers one by one.
            let board_cutout = keepout.children().iter().any(|shape| {
                shape.children().get(1).and_then(|layer| layer.raw(dsn)) == Some("signal")
            });
            if board_cutout {
                report.board_cutouts_kept += 1;
                continue;
            }
            let (from, to) = removal_range(dsn, keepout);
            changes.push((from, to, String::new()));
            report.keepouts_dropped += 1;
        }
    }

    let routed_nets = network
        .lists(dsn, "net")
        .into_iter()
        .filter_map(|net| net.second_name(dsn))
        .collect::<BTreeSet<_>>();

    if !edits.protect_nets.is_empty() || edits.free_existing {
        let mut protected_seen = BTreeSet::new();
        if let Some(wiring) = section("wiring") {
            for item in wiring.children() {
                if !matches!(item.head(dsn), Some("wire" | "via")) {
                    continue;
                }
                let Some(net) = item
                    .first_list(dsn, "net")
                    .and_then(|net| net.second_name(dsn))
                else {
                    continue;
                };
                let kind_node = item.first_list(dsn, "type");
                let kind = kind_node.and_then(|kind| kind.children().get(1));
                // `fix` and `protect` are routing locked in KiCad; Freerouting
                // never rips either up. Any other type but `normal` (KiCad
                // writes `route`) Freerouting 2.5 also reads as user-fixed, so
                // only `normal` leaves a wire free to be ripped up.
                let locked = kind
                    .and_then(|kind| kind.raw(dsn))
                    .is_some_and(|kind| matches!(kind, "fix" | "protect"));
                let set_type =
                    |new_kind: &str, changes: &mut Vec<(usize, usize, String)>| match kind {
                        Some(atom) => {
                            changes.push((atom.start(), atom.end(), new_kind.to_string()))
                        }
                        None => changes.push((
                            item.end() - 1,
                            item.end() - 1,
                            format!("(type {new_kind})"),
                        )),
                    };
                if edits.protect_nets.contains(&net) {
                    protected_seen.insert(net);
                    if !locked {
                        set_type("protect", &mut changes);
                        report.wiring_protected += 1;
                    }
                } else if routed_nets.contains(&net) && !locked {
                    // Only nets the autorouter routes: wiring of a net left
                    // out of the job stays as an obstacle it must respect.
                    if edits.free_existing {
                        let (from, to) = removal_range(dsn, item);
                        changes.push((from, to, String::new()));
                        report.wiring_dropped += 1;
                    } else if !edits.protect_nets.is_empty() {
                        set_type("normal", &mut changes);
                        report.wiring_left_free += 1;
                    }
                }
            }
        }
        report.protect_nets_without_wiring = edits
            .protect_nets
            .iter()
            .filter(|net| !protected_seen.contains(*net))
            .cloned()
            .collect();
    }

    if !edits.layer_rules.is_empty() {
        apply_layer_rules(
            dsn,
            network,
            &layers,
            &routed_nets,
            edits,
            &mut changes,
            &mut report,
        )?;
    }

    changes.sort_by_key(|change| std::cmp::Reverse((change.0, change.1)));
    let mut text = dsn.to_string();
    for (from, to, replacement) in changes {
        text.replace_range(from..to, &replacement);
    }
    Ok((text, report))
}

/// A class made for net layer rules: its nets' old class (by position among
/// the DSN's classes) and their allowed layers.
type NewClassKey = (Option<usize>, Vec<String>);

/// A class's member nets: the atoms after its name, up to its first list.
fn class_members(class: &DsnNode) -> Vec<&DsnNode> {
    class
        .children()
        .iter()
        .skip(2)
        .take_while(|child| matches!(child, DsnNode::Atom { .. }))
        .collect()
}

/// Write layer rules as `(circuit (use_layer …))` in net classes, the form
/// Freerouting reads: it closes every other layer to the class's nets.
/// Freerouting reads `use_layer` only in a class, so a rule for one net moves
/// that net into a class of its own, which copies its old class's rules.
fn apply_layer_rules(
    dsn: &str,
    network: &DsnNode,
    layers: &[(String, String, String)],
    routed_nets: &BTreeSet<String>,
    edits: &DsnEdits,
    changes: &mut Vec<(usize, usize, String)>,
    report: &mut DsnEditReport,
) -> Result<()> {
    let classes = network.lists(dsn, "class");
    let class_name = |class: &DsnNode| class.second_name(dsn).unwrap_or_default();
    // The `use_layer` list in stack order, spelled as the DSN spells layers.
    let mut use_layer = |rule: &LayerRule| -> Result<(Vec<String>, String)> {
        if rule.allowed_layers.is_empty() {
            bail!("a layer rule allows no layers");
        }
        for layer in &rule.allowed_layers {
            if !layers.iter().any(|(name, _, _)| name == layer) {
                bail!(
                    "layer rule: '{layer}' is not a layer of this DSN. Its layers: {}",
                    layers
                        .iter()
                        .map(|(name, _, _)| name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
        }
        let allowed = layers
            .iter()
            .filter(|(name, _, _)| rule.allowed_layers.contains(name))
            .collect::<Vec<_>>();
        let power = allowed
            .iter()
            .filter(|(_, _, kind)| kind == "power")
            .map(|(name, _, _)| name.as_str())
            .collect::<Vec<_>>();
        if !power.is_empty() {
            report.warnings.push(format!(
                "layer rule allows {}, typed 'power' in the DSN: Freerouting routes no wires there",
                power.join(", ")
            ));
        }
        Ok((
            allowed.iter().map(|(name, _, _)| name.clone()).collect(),
            format!(
                "(circuit (use_layer {}))",
                allowed
                    .iter()
                    .map(|(_, raw, _)| raw.as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
        ))
    };

    // Net rules: nets grouped by (old class, allowed layers) into new classes.
    let mut new_classes: BTreeMap<NewClassKey, (String, Vec<String>)> = BTreeMap::new();
    let mut ruled_nets = BTreeSet::new();
    for rule in &edits.layer_rules {
        let LayerRuleTarget::Net(net) = &rule.target else {
            continue;
        };
        if !routed_nets.contains(net) {
            bail!("layer rule: net '{net}' is not routed in this DSN (left unrouted, or not on the board)");
        }
        if !ruled_nets.insert(net.clone()) {
            bail!("layer rule: net '{net}' has more than one rule");
        }
        let (allowed, circuit) = use_layer(rule)?;
        let mut old_class = None;
        for (index, class) in classes.iter().enumerate() {
            for member in class_members(class) {
                if member.name(dsn).as_deref() == Some(net.as_str()) {
                    // Take the space in front of the name with it.
                    let gap_start = dsn[..member.start()].trim_end().len();
                    changes.push((gap_start, member.end(), String::new()));
                    old_class.get_or_insert(index);
                }
            }
        }
        let spelled = network
            .lists(dsn, "net")
            .into_iter()
            .find(|node| node.second_name(dsn).as_deref() == Some(net.as_str()))
            .and_then(|node| node.children().get(1)?.raw(dsn))
            .unwrap_or(net)
            .to_string();
        new_classes
            .entry((old_class, allowed))
            .or_insert_with(|| (circuit, Vec::new()))
            .1
            .push(spelled);
    }
    let mut added = String::new();
    for (number, ((old_class, allowed), (circuit, nets))) in new_classes.into_iter().enumerate() {
        let name = format!("konnect_layers_{}", number + 1);
        write!(added, "\n    (class {name} {}", nets.join(" "))?;
        if let Some(index) = old_class {
            // Keep the old class's widths, clearances and via.
            for block in classes[index].children().iter().skip(2) {
                if matches!(block, DsnNode::List { .. }) {
                    write!(added, "\n      {}", &dsn[block.start()..block.end()])?;
                }
            }
        }
        write!(added, "\n      {circuit}\n    )")?;
        report.layer_rules.push(AppliedLayerRule {
            class: name,
            nets: nets
                .iter()
                .map(|net| net.trim_matches('"').to_string())
                .collect(),
            allowed_layers: allowed,
        });
    }
    if !added.is_empty() {
        // After the network's last entry, before its closing parenthesis.
        let at = network
            .children()
            .last()
            .map_or(network.end() - 1, DsnNode::end);
        changes.push((at, at, added));
    }

    // Class rules: the class's own nets, minus any a net rule moved out.
    let mut ruled_classes = BTreeSet::new();
    for rule in &edits.layer_rules {
        let LayerRuleTarget::Class(wanted) = &rule.target else {
            continue;
        };
        let wanted_lower = wanted.to_lowercase();
        let Some(class) = classes.iter().find(|class| {
            let name = class_name(class).to_lowercase();
            name == wanted_lower || name == format!("kicad_{wanted_lower}")
        }) else {
            bail!(
                "layer rule: class '{wanted}' is not in this DSN. Its classes: {}",
                classes
                    .iter()
                    .map(|class| class_name(class))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        };
        if !ruled_classes.insert(class.start()) {
            bail!("layer rule: class '{wanted}' has more than one rule");
        }
        let (allowed, circuit) = use_layer(rule)?;
        let at = class
            .children()
            .last()
            .map_or(class.end() - 1, DsnNode::end);
        changes.push((at, at, format!("\n      {circuit}")));
        report.layer_rules.push(AppliedLayerRule {
            class: class_name(class),
            nets: class_members(class)
                .iter()
                .filter_map(|member| member.name(dsn))
                .filter(|net| !ruled_nets.contains(net))
                .collect(),
            allowed_layers: allowed,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn square(x0: f64, y0: f64, size: f64) -> Vec<(Point, Point)> {
        let c = [
            (x0, y0),
            (x0 + size, y0),
            (x0 + size, y0 + size),
            (x0, y0 + size),
        ];
        (0..4).map(|i| (c[i], c[(i + 1) % 4])).collect()
    }

    fn pad(reference: &str, number: &str, net: &str, at: Point, layer: &str) -> DsnPad {
        DsnPad {
            reference: reference.into(),
            number: number.into(),
            net: net.into(),
            centre: at,
            copper: vec![(
                layer.into(),
                vec![
                    (at.0 - 0.5, at.1 - 0.3),
                    (at.0 + 0.5, at.1 - 0.3),
                    (at.0 + 0.5, at.1 + 0.3),
                    (at.0 - 0.5, at.1 + 0.3),
                ],
            )],
            npth_drill_mm: None,
            round_diameter_mm: None,
        }
    }

    fn board() -> DsnBoard {
        let mut edges = square(0.0, 0.0, 20.0);
        edges.extend(square(8.0, 8.0, 2.0));
        DsnBoard {
            name: "t".into(),
            copper_layers: vec![
                "F.Cu".into(),
                "In1.Cu".into(),
                "In2.Cu".into(),
                "B.Cu".into(),
            ],
            edges,
            pads: vec![
                pad("R1", "1", "A", (2.0, 2.0), "F.Cu"),
                pad("R1", "2", "GND", (4.0, 2.0), "F.Cu"),
                pad("R2", "1", "A", (2.0, 15.0), "B.Cu"),
                pad("R2", "2", "GND", (4.0, 15.0), "B.Cu"),
            ],
            classes: vec![DsnClass {
                name: "Default".into(),
                nets: vec!["A".into(), "GND".into()],
                width_mm: 0.25,
                clearance_mm: 0.2,
                via_diameter_mm: 0.6,
                via_drill_mm: 0.3,
            }],
            zones: vec![(
                "GND".into(),
                "In1.Cu".into(),
                vec![(0.0, 0.0), (20.0, 0.0), (20.0, 20.0)],
            )],
            tracks: vec![DsnTrack {
                net: "A".into(),
                layer: "F.Cu".into(),
                width_mm: 0.25,
                points: vec![(2.0, 2.0), (2.0, 5.0)],
                locked: true,
            }],
            vias: vec![],
            unrouted: ["GND".to_string()].into_iter().collect(),
        }
    }

    #[test]
    fn the_dsn_carries_layers_outline_cutout_planes_and_both_sides() {
        let dsn = write_dsn(&board()).unwrap();
        assert!(dsn.contains("(layer \"In2.Cu\" (type signal) (property (index 2)))"));
        assert!(dsn.contains("(boundary (path pcb 0"));
        assert_eq!(
            dsn.matches("(keepout \"\" (polygon").count(),
            4,
            "the cutout on every layer"
        );
        assert!(dsn.contains("(plane \"GND\" (polygon \"In1.Cu\" 0"));
        assert!(
            dsn.contains("(shape (polygon \"B.Cu\" 0"),
            "a back-side pad keeps its layer"
        );
        assert!(
            dsn.contains("(net \"A\"\n      (pins R1-1 R2-1)"),
            "pin references are bare, as KiCad writes them"
        );
        assert!(
            !dsn.contains("(net \"GND\"\n"),
            "unrouted nets leave the network"
        );
        assert!(dsn.contains("\"Via[0-3]_600:300_um\""));
        assert!(dsn.contains("(type protect)"), "locked routing is fixed");
        // Y is flipped: a pad at y=15 mm sits at -15000 µm.
        assert!(dsn.contains("2000 -15000"), "{dsn}");
    }

    #[test]
    fn the_session_parser_reads_back_a_via_drill_from_the_padstack_name() {
        assert_eq!(
            crate::specctra_session::drill_from_padstack_name("Via[0-3]_600:300_um"),
            Some(0.3)
        );
    }

    #[test]
    fn round_pads_are_circles_and_curved_outlines_are_pushed_out() {
        let mut board = board();
        board.pads[0].round_diameter_mm = Some(1.7);
        let dsn = write_dsn(&board).unwrap();
        assert!(dsn.contains("(shape (circle \"F.Cu\" 1700))"), "{dsn}");
        let ring = (0..16)
            .map(|i| {
                let t = std::f64::consts::TAU * i as f64 / 16.0;
                (t.cos(), t.sin())
            })
            .collect::<Vec<_>>();
        let out = expanded(&ring, (0.0, 0.0), 0.01);
        assert!(out.iter().all(|p| (p.0.hypot(p.1) - 1.01).abs() < 1e-9));
        let square = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)];
        assert_eq!(
            expanded(&square, (0.5, 0.5), 0.01),
            square,
            "straight pads stay exact"
        );
    }

    #[test]
    fn an_open_outline_is_refused() {
        let mut board = board();
        board.edges = vec![((0.0, 0.0), (10.0, 0.0)), ((10.0, 0.0), (10.0, 10.0))];
        assert!(write_dsn(&board).is_err());
    }

    /// A DSN in the shape KiCad 10's exporter writes, with one of everything
    /// the edits touch.
    const KICAD_DSN: &str = r#"(pcb "b"
  (parser
    (string_quote ")
    (space_in_quoted_tokens on)
  )
  (resolution um 10)
  (unit um)
  (structure
    (layer F.Cu
      (type signal)
    )
    (layer In1.Cu
      (type power)
    )
    (layer In2.Cu
      (type signal)
    )
    (layer B.Cu
      (type signal)
    )
    (boundary (path pcb 0  0 0  20000 0  20000 -20000  0 0))
    (plane GND (polygon In1.Cu 0  0 0  20000 0  20000 -20000))
    (keepout "" (polygon signal 0  8000 -8000  10000 -8000  10000 -10000))
    (wire_keepout "antenna" (polygon In2.Cu 0  1000 -1000  2000 -1000  2000 -2000))
    (via_keepout "" (polygon F.Cu 0  3000 -3000  4000 -3000  4000 -4000))
    (via "Via[0-3]_600:300_um")
    (rule
      (width 200)
      (clearance 200)
    )
  )
  (library
    (image MH
      (keepout "" (circle F.Cu 3700))
    )
  )
  (network
    (net GND
      (pins R1-1 R2-1)
    )
    (net /USB_DP
      (pins R1-2 R2-2)
    )
    (net "Net-(U1-PA1)"
      (pins U1-1 R3-1)
    )
    (class kicad_default GND /USB_DP "Net-(U1-PA1)"
      (circuit
        (use_via "Via[0-3]_600:300_um")
      )
      (rule
        (width 200)
        (clearance 200)
      )
    )
  )
  (wiring
    (wire (path F.Cu 200  0 0  1000 0)(net GND)(type route))
    (wire (path F.Cu 200  0 -5000  1000 -5000)(net /USB_DP)(type route))
    (wire (path B.Cu 200  0 -7000  1000 -7000)(net "Net-(U1-PA1)")(type fix))
    (wire (path B.Cu 200  0 -9000  1000 -9000)(net "Net-(U1-PA1)"))
    (wire (path F.Cu 200  5000 0  6000 0)(net /PLANE_ONLY)(type route))
    (via "Via[0-3]_600:300_um"  1000 0 (net GND)(type route))
  )
)
"#;

    fn parses(dsn: &str) -> konnect_sexp::SexpNode {
        konnect_sexp::parse_sexp(&dsn.replace("(string_quote \")", "(string_quote \"\\\"\")"))
            .unwrap_or_else(|error| panic!("{error}\n{dsn}"))
    }

    fn edit(edits: DsnEdits) -> (String, DsnEditReport) {
        let (text, report) = edit_dsn(KICAD_DSN, &edits).unwrap();
        parses(&text);
        (text, report)
    }

    #[test]
    fn no_options_leave_the_dsn_byte_for_byte() {
        let (text, report) = edit_dsn(KICAD_DSN, &DsnEdits::default()).unwrap();
        assert_eq!(text, KICAD_DSN);
        assert_eq!(report.planes_dropped, 0);
        let konnect = write_dsn(&board()).unwrap();
        assert_eq!(edit_dsn(&konnect, &DsnEdits::default()).unwrap().0, konnect);
    }

    #[test]
    fn the_scanner_reads_the_string_quote_token_and_quoted_names() {
        let root = scan_dsn(KICAD_DSN).unwrap();
        assert_eq!(root.head(KICAD_DSN), Some("pcb"));
        let parser = root.first_list(KICAD_DSN, "parser").unwrap();
        let quote = parser.first_list(KICAD_DSN, "string_quote").unwrap();
        assert_eq!(quote.children()[1].raw(KICAD_DSN), Some("\""));
        let network = root.first_list(KICAD_DSN, "network").unwrap();
        let names = network
            .lists(KICAD_DSN, "net")
            .iter()
            .filter_map(|net| net.second_name(KICAD_DSN))
            .collect::<Vec<_>>();
        assert_eq!(names, ["GND", "/USB_DP", "Net-(U1-PA1)"]);
    }

    #[test]
    fn dropping_planes_removes_them_and_warns_about_power_layers() {
        let (text, report) = edit(DsnEdits {
            drop_planes: true,
            ..DsnEdits::default()
        });
        assert!(!text.contains("(plane "), "{text}");
        assert_eq!(report.planes_dropped, 1);
        assert_eq!(report.plane_nets_dropped, ["GND"]);
        assert!(
            report.warnings[0].contains("In1.Cu"),
            "{:?}",
            report.warnings
        );
        assert!(
            text.contains("(wire_keepout"),
            "keepouts are a separate option"
        );
    }

    #[test]
    fn dropping_keepouts_keeps_board_cutouts_and_footprint_holes() {
        let (text, report) = edit(DsnEdits {
            drop_keepouts: true,
            ..DsnEdits::default()
        });
        assert!(!text.contains("wire_keepout"), "{text}");
        assert!(!text.contains("via_keepout"), "{text}");
        assert!(
            text.contains("(keepout \"\" (polygon signal 0"),
            "the hole in the board stays"
        );
        assert!(
            text.contains("(keepout \"\" (circle F.Cu 3700))"),
            "a mounting hole in a footprint image stays"
        );
        assert_eq!(report.keepouts_dropped, 2);
        assert_eq!(report.board_cutouts_kept, 1);
        assert!(text.contains("(plane GND"), "planes are a separate option");
    }

    #[test]
    fn protected_nets_stay_fixed_and_the_rest_may_be_ripped_up() {
        let (text, report) = edit(DsnEdits {
            protect_nets: ["GND".to_string()].into_iter().collect(),
            ..DsnEdits::default()
        });
        assert!(text.contains("(net GND)(type protect))"), "{text}");
        assert!(
            text.contains("1000 0 (net GND)(type protect))"),
            "the via too"
        );
        assert!(text.contains("(net /USB_DP)(type normal))"), "{text}");
        assert!(
            text.contains("(net \"Net-(U1-PA1)\")(type fix))"),
            "locked routing stays fixed"
        );
        assert!(
            text.contains("-9000)(net \"Net-(U1-PA1)\")(type normal))"),
            "a wire without a type gets one: {text}"
        );
        assert!(
            text.contains("(net /PLANE_ONLY)(type route))"),
            "wiring of a net outside the routing job stays an obstacle"
        );
        assert_eq!(report.wiring_protected, 2);
        assert_eq!(report.wiring_left_free, 2);
        assert!(report.protect_nets_without_wiring.is_empty());

        let (_, report) = edit(DsnEdits {
            protect_nets: ["/NOWHERE".to_string()].into_iter().collect(),
            ..DsnEdits::default()
        });
        assert_eq!(report.protect_nets_without_wiring, ["/NOWHERE"]);
    }

    #[test]
    fn free_existing_drops_unlocked_wiring_of_unprotected_routed_nets() {
        let (text, report) = edit(DsnEdits {
            protect_nets: ["GND".to_string()].into_iter().collect(),
            free_existing: true,
            ..DsnEdits::default()
        });
        assert!(!text.contains("(net /USB_DP)(type"), "{text}");
        assert!(!text.contains("-9000"), "{text}");
        assert!(text.contains("(type fix))"), "locked routing stays");
        assert!(text.contains("(net /PLANE_ONLY)(type route))"));
        assert!(text.contains("(net GND)(type protect))"));
        assert_eq!(report.wiring_dropped, 2);
        assert_eq!(report.wiring_protected, 2);

        let (text, _) = edit(DsnEdits {
            free_existing: true,
            ..DsnEdits::default()
        });
        assert!(
            !text.contains("(net GND)(type"),
            "without protect_nets every routed net is freed"
        );
    }

    #[test]
    fn a_class_layer_rule_becomes_use_layer_in_that_class() {
        let (text, report) = edit(DsnEdits {
            layer_rules: vec![LayerRule {
                target: LayerRuleTarget::Class("Default".into()),
                allowed_layers: vec!["B.Cu".into(), "F.Cu".into()],
            }],
            ..DsnEdits::default()
        });
        let root = parses(&text);
        let class = root.find("network").unwrap().find("class").unwrap();
        let uses = class
            .find_all("circuit")
            .into_iter()
            .flat_map(|circuit| circuit.find_all("use_layer"))
            .collect::<Vec<_>>();
        assert_eq!(uses.len(), 1, "{text}");
        assert!(
            text.contains("(circuit (use_layer F.Cu B.Cu))"),
            "stack order: {text}"
        );
        assert_eq!(report.layer_rules[0].class, "kicad_default");
        assert_eq!(
            report.layer_rules[0].nets,
            ["GND", "/USB_DP", "Net-(U1-PA1)"]
        );
    }

    #[test]
    fn a_net_layer_rule_moves_the_net_into_its_own_class() {
        let (text, report) = edit(DsnEdits {
            layer_rules: vec![
                LayerRule {
                    target: LayerRuleTarget::Net("Net-(U1-PA1)".into()),
                    allowed_layers: vec!["F.Cu".into(), "In2.Cu".into()],
                },
                LayerRule {
                    target: LayerRuleTarget::Class("kicad_default".into()),
                    allowed_layers: vec!["F.Cu".into(), "B.Cu".into()],
                },
            ],
            ..DsnEdits::default()
        });
        assert!(
            text.contains("(class kicad_default GND /USB_DP\n"),
            "the net leaves its old class: {text}"
        );
        let start = text.find("(class konnect_layers_1").expect(&text);
        let length = text[start..].find("\n    )").expect(&text);
        let new_class = &text[start..start + length];
        assert!(
            new_class.starts_with("(class konnect_layers_1 \"Net-(U1-PA1)\"\n"),
            "{new_class}"
        );
        assert!(
            new_class.contains("(use_via \"Via[0-3]_600:300_um\")"),
            "keeps its via"
        );
        assert!(new_class.contains("(width 200)"), "keeps its width");
        assert!(
            new_class.contains("(circuit (use_layer F.Cu In2.Cu))"),
            "{new_class}"
        );
        assert!(
            !new_class.contains("B.Cu"),
            "the class rule does not leak into the moved net: {new_class}"
        );
        assert_eq!(report.layer_rules.len(), 2);
        assert_eq!(report.layer_rules[0].nets, ["Net-(U1-PA1)"]);
        assert_eq!(report.layer_rules[1].nets, ["GND", "/USB_DP"]);
        let root = parses(&text);
        assert_eq!(root.find("network").unwrap().find_all("class").len(), 2);
    }

    #[test]
    fn layer_rules_naming_what_the_dsn_lacks_are_refused() {
        let rule = |target, layer: &str| DsnEdits {
            layer_rules: vec![LayerRule {
                target,
                allowed_layers: vec![layer.into()],
            }],
            ..DsnEdits::default()
        };
        let error = edit_dsn(
            KICAD_DSN,
            &rule(LayerRuleTarget::Class("Default".into()), "In7.Cu"),
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("In7.Cu") && error.contains("In2.Cu"),
            "{error}"
        );
        let error = edit_dsn(
            KICAD_DSN,
            &rule(LayerRuleTarget::Net("/PLANE_ONLY".into()), "F.Cu"),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("not routed"), "{error}");
        let error = edit_dsn(
            KICAD_DSN,
            &rule(LayerRuleTarget::Class("HS".into()), "F.Cu"),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("kicad_default"), "{error}");
        let warned = edit_dsn(
            KICAD_DSN,
            &rule(LayerRuleTarget::Class("Default".into()), "In1.Cu"),
        )
        .unwrap()
        .1;
        assert!(
            warned.warnings[0].contains("power"),
            "{:?}",
            warned.warnings
        );
    }

    #[test]
    fn konnect_dsns_take_the_same_edits() {
        let mut board = board();
        board.tracks[0].locked = false;
        board.unrouted.clear();
        let dsn = write_dsn(&board).unwrap();
        let (text, report) = edit_dsn(
            &dsn,
            &DsnEdits {
                drop_planes: true,
                protect_nets: ["A".to_string()].into_iter().collect(),
                layer_rules: vec![LayerRule {
                    target: LayerRuleTarget::Net("GND".into()),
                    allowed_layers: vec!["B.Cu".into()],
                }],
                ..DsnEdits::default()
            },
        )
        .unwrap();
        parses(&text);
        assert!(text.contains("(net \"A\")(type protect))"), "{text}");
        assert!(!text.contains("(plane "), "{text}");
        assert!(text.contains("(class \"kicad_Default\" \"A\"\n"), "{text}");
        assert!(text.contains("(circuit (use_layer \"B.Cu\"))"), "{text}");
        assert_eq!(report.layer_rules[0].nets, ["GND"]);
    }

    #[test]
    fn a_native_kicad_10_dsn_takes_every_edit_and_still_parses() {
        let native =
            include_str!("../tests/fixtures/specctra_two_resistors_locked_arc.native-kicad-10.dsn");
        let (text, report) = edit_dsn(
            native,
            &DsnEdits {
                drop_planes: true,
                drop_keepouts: true,
                protect_nets: ["VCC".to_string()].into_iter().collect(),
                free_existing: true,
                layer_rules: vec![LayerRule {
                    target: LayerRuleTarget::Net("GND".into()),
                    allowed_layers: vec!["B.Cu".into()],
                }],
            },
        )
        .unwrap();
        parses(&text);
        assert_eq!(
            report.wiring_dropped, 0,
            "locked (type fix) wiring is never dropped"
        );
        assert_eq!(text.matches("(type fix)").count(), 3);
        // The fixture has Windows line ends; the edits keep them.
        assert!(text.contains("(class kicad_default VCC\r\n"), "{text}");
        assert!(text.contains("(class konnect_layers_1 GND\n"), "{text}");
        assert!(text.contains("(circuit (use_layer B.Cu))"), "{text}");
    }

    #[test]
    fn segments_in_any_order_and_direction_close_into_loops() {
        let mut edges = square(0.0, 0.0, 5.0);
        edges.swap(0, 2);
        let (a, b) = edges[1];
        edges[1] = (b, a);
        let found = loops(&edges);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].len(), 4);
        assert!((area(&found[0]).abs() - 25.0).abs() < 1e-9);
    }
}
