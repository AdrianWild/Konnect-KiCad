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
