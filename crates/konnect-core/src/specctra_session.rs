//! Manifest-free reading of a Specctra session (`.ses`) file.
//!
//! [`crate::specctra_ses`] imports only a session routed from a DSN that
//! Konnect itself exported, bound to that export by a manifest. This module
//! reads any session — one routed from KiCad's own DSN export, from Konnect's
//! `export_board_dsn`, or from a hand-built DSN — and returns the routing in
//! KiCad millimetres, for `import_specctra_session` to place on the live board.
//!
//! It never decides anything about the board. Placement is ignored entirely
//! (a session's `placement` section may move every footprint, which is why a
//! hand-built DSN with images at the origin cannot go through KiCad's own
//! File > Import); layer, net and via names are passed through for the caller
//! to resolve against the live board.

use anyhow::{bail, Context, Result};
use konnect_sexp::{parse_sexp, SexpNode};
use serde::Serialize;
use std::collections::BTreeMap;

/// The routing a session carries, in KiCad coordinates (millimetres, Y down).
#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct SessionRoutes {
    pub session_name: String,
    /// Components the session's placement section lists. Reported, never
    /// applied: an import does not move footprints.
    pub placement_components: usize,
    pub tracks: Vec<SessionTrack>,
    pub arcs: Vec<SessionArc>,
    pub vias: Vec<SessionVia>,
    /// Via padstacks from the session's `library_out`, by name.
    pub via_padstacks: BTreeMap<String, SessionViaPadstack>,
    /// Wires and vias marked `protect` or `fix`: routing that was on the board
    /// before routing. Freerouting writes every such item back. They are never
    /// re-created; they mark which existing routing the session keeps.
    pub fixed_wires_skipped: usize,
    pub fixed_vias_skipped: usize,
    /// Zero-length segments in a path (a repeated point), dropped.
    pub zero_length_segments_dropped: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct SessionTrack {
    /// Pre-existing routing the session kept (`protect` / `fix`).
    pub fixed: bool,
    pub net: String,
    pub layer: String,
    pub width_mm: f64,
    pub x1_mm: f64,
    pub y1_mm: f64,
    pub x2_mm: f64,
    pub y2_mm: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct SessionArc {
    pub fixed: bool,
    pub net: String,
    pub layer: String,
    pub width_mm: f64,
    pub start: (f64, f64),
    pub mid: (f64, f64),
    pub end: (f64, f64),
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct SessionVia {
    pub fixed: bool,
    pub net: String,
    pub padstack: String,
    pub x_mm: f64,
    pub y_mm: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct SessionViaPadstack {
    /// Layer names in the order the padstack lists its shapes.
    pub layers: Vec<String>,
    /// Pad diameter, from the largest circle shape.
    pub diameter_mm: f64,
    /// Drill, when the padstack name carries it. A Specctra padstack has no
    /// drill; KiCad's exporter writes it into the name, `Via[0-1]_600:300_um`
    /// meaning a 600 µm pad with a 300 µm drill.
    pub drill_mm: Option<f64>,
}

/// Millimetres per unit of a Specctra resolution unit.
fn mm_per_unit(unit: &str) -> Result<f64> {
    Ok(match unit.to_ascii_lowercase().as_str() {
        "um" => 0.001,
        "mm" => 1.0,
        "cm" => 10.0,
        "mil" => 0.0254,
        "inch" => 25.4,
        other => bail!("unsupported Specctra resolution unit '{other}'"),
    })
}

/// Read a session. Fails on anything it cannot place faithfully rather than
/// guessing: an unknown wire shape, a via whose padstack the session does not
/// define, a path with an odd number of coordinates.
pub(crate) fn parse_session(source: &str) -> Result<SessionRoutes> {
    let root = parse_sexp(source).context("the file is not a readable Specctra session")?;
    if root.head() != Some("session") {
        bail!(
            "not a Specctra session: the file starts with '{}', not 'session'",
            root.head().unwrap_or("?")
        );
    }
    let mut out = SessionRoutes {
        session_name: root
            .get(1)
            .and_then(SexpNode::as_str)
            .unwrap_or("")
            .to_string(),
        ..SessionRoutes::default()
    };
    out.placement_components = root
        .find_all("placement")
        .iter()
        .flat_map(|placement| placement.find_all("component"))
        .map(|component| component.find_all("place").len())
        .sum();

    let routes = root
        .find_all("routes")
        .into_iter()
        .next()
        .context("the session has no 'routes' section, so there is nothing to import")?;
    let resolution = routes
        .find_all("resolution")
        .into_iter()
        .next()
        .context("the session's routes have no 'resolution'")?;
    let unit = resolution
        .get(1)
        .and_then(SexpNode::as_str)
        .context("the session's resolution has no unit")?;
    let per_unit = resolution
        .get(2)
        .and_then(SexpNode::as_str)
        .context("the session's resolution has no value")?
        .parse::<f64>()
        .context("the session's resolution is not a number")?;
    if !(per_unit.is_finite() && per_unit > 0.0) {
        bail!("the session's resolution must be positive");
    }
    let scale = mm_per_unit(unit)? / per_unit;
    let to_mm = |text: &str, what: &str| -> Result<f64> {
        let value = text
            .parse::<f64>()
            .with_context(|| format!("{what} '{text}' is not a number"))?;
        if !value.is_finite() {
            bail!("{what} is not finite");
        }
        Ok(value * scale)
    };

    for library in routes.find_all("library_out") {
        for padstack in library.find_all("padstack") {
            let name = padstack
                .get(1)
                .and_then(SexpNode::as_str)
                .context("a library_out padstack has no name")?
                .to_string();
            let mut layers = Vec::new();
            let mut diameter_mm: f64 = 0.0;
            for shape in padstack.find_all("shape") {
                for circle in shape.find_all("circle") {
                    let layer = circle.get(1).and_then(SexpNode::as_str).with_context(|| {
                        format!("via padstack '{name}' has a shape with no layer")
                    })?;
                    let diameter = to_mm(
                        circle.get(2).and_then(SexpNode::as_str).with_context(|| {
                            format!("via padstack '{name}' has a circle with no diameter")
                        })?,
                        "via diameter",
                    )?;
                    if !layers.iter().any(|known| known == layer) {
                        layers.push(layer.to_string());
                    }
                    diameter_mm = diameter_mm.max(diameter);
                }
                if shape.find_all("circle").is_empty() {
                    bail!("via padstack '{name}' is not round; only round vias can be imported");
                }
            }
            if layers.len() < 2 || diameter_mm <= 0.0 {
                bail!("via padstack '{name}' does not span two copper layers with a pad size");
            }
            let drill_mm = drill_from_padstack_name(&name);
            out.via_padstacks.insert(
                name,
                SessionViaPadstack {
                    layers,
                    diameter_mm,
                    drill_mm,
                },
            );
        }
    }

    for network in routes.find_all("network_out") {
        for net_node in network.find_all("net") {
            let net = net_node
                .get(1)
                .and_then(SexpNode::as_str)
                .context("a network_out net has no name")?
                .to_string();
            for wire in net_node.find_all("wire") {
                let fixed = is_fixed(wire);
                if fixed {
                    out.fixed_wires_skipped += 1;
                }
                let paths = wire.find_all("path");
                let qarcs = wire.find_all("qarc");
                match (paths.as_slice(), qarcs.as_slice()) {
                    ([path], []) => {
                        let values = atoms(path)?;
                        // Freerouting sometimes writes a one-point path: a
                        // wire with no length. Nothing to place.
                        if values.len() == 4 {
                            out.zero_length_segments_dropped += 1;
                            continue;
                        }
                        if values.len() < 6 || values.len() % 2 != 0 {
                            bail!("a wire on net '{net}' has an incomplete coordinate list");
                        }
                        let layer = values[0].to_string();
                        let width_mm = to_mm(values[1], "wire width")?;
                        if width_mm <= 0.0 {
                            bail!("a wire on net '{net}' has no width");
                        }
                        let mut points = Vec::new();
                        for pair in values[2..].chunks_exact(2) {
                            points.push((to_mm(pair[0], "x")?, -to_mm(pair[1], "y")?));
                        }
                        for segment in points.windows(2) {
                            let ((x1, y1), (x2, y2)) = (segment[0], segment[1]);
                            if (x1 - x2).abs() < 1e-9 && (y1 - y2).abs() < 1e-9 {
                                out.zero_length_segments_dropped += 1;
                                continue;
                            }
                            out.tracks.push(SessionTrack {
                                fixed,
                                net: net.clone(),
                                layer: layer.clone(),
                                width_mm,
                                x1_mm: x1,
                                y1_mm: y1,
                                x2_mm: x2,
                                y2_mm: y2,
                            });
                        }
                    }
                    ([], [qarc]) => {
                        let mut arc = parse_qarc(qarc, &net, &to_mm)?;
                        arc.fixed = fixed;
                        out.arcs.push(arc);
                    }
                    _ => {
                        let kinds = wire
                            .children()
                            .unwrap_or(&[])
                            .iter()
                            .filter_map(SexpNode::head)
                            .collect::<Vec<_>>()
                            .join(", ");
                        bail!(
                            "a wire on net '{net}' is not one path or quarter-arc ({kinds}); \
                             nothing was imported"
                        );
                    }
                }
            }
            for via in net_node.find_all("via") {
                let fixed = is_fixed(via);
                if fixed {
                    out.fixed_vias_skipped += 1;
                }
                let padstack = via
                    .get(1)
                    .and_then(SexpNode::as_str)
                    .with_context(|| format!("a via on net '{net}' has no padstack"))?
                    .to_string();
                let x = via
                    .get(2)
                    .and_then(SexpNode::as_str)
                    .with_context(|| format!("a via on net '{net}' has no position"))?;
                let y = via
                    .get(3)
                    .and_then(SexpNode::as_str)
                    .with_context(|| format!("a via on net '{net}' has no position"))?;
                out.vias.push(SessionVia {
                    fixed,
                    net: net.clone(),
                    padstack,
                    x_mm: to_mm(x, "via x")?,
                    y_mm: -to_mm(y, "via y")?,
                });
            }
        }
    }

    if let Some(via) = out
        .vias
        .iter()
        .find(|via| !out.via_padstacks.contains_key(&via.padstack))
    {
        bail!(
            "a via on net '{}' uses padstack '{}', which the session's library_out does not define",
            via.net,
            via.padstack
        );
    }
    Ok(out)
}

/// `(type protect)` and `(type fix)` mark routing that came from the DSN's
/// fixed wiring; it is already on the board.
fn is_fixed(node: &SexpNode) -> bool {
    node.find_all("type").iter().any(|kind| {
        matches!(
            kind.get(1).and_then(SexpNode::as_str),
            Some("protect" | "fix")
        )
    })
}

fn atoms(node: &SexpNode) -> Result<Vec<&str>> {
    node.children()
        .context("expected a list")?
        .iter()
        .skip(1)
        .map(|child| child.as_str().context("unexpected nested list in a wire"))
        .collect()
}

/// A Specctra quarter arc: layer, width, start, end, centre.
fn parse_qarc(
    qarc: &SexpNode,
    net: &str,
    to_mm: &dyn Fn(&str, &str) -> Result<f64>,
) -> Result<SessionArc> {
    let values = atoms(qarc)?;
    if values.len() != 8 {
        bail!("a quarter-arc on net '{net}' does not have layer, width, start, end and centre");
    }
    let point = |x: &str, y: &str| -> Result<(f64, f64)> { Ok((to_mm(x, "x")?, -to_mm(y, "y")?)) };
    let width_mm = to_mm(values[1], "arc width")?;
    let start = point(values[2], values[3])?;
    let end = point(values[4], values[5])?;
    let centre = point(values[6], values[7])?;
    let (sx, sy) = (start.0 - centre.0, start.1 - centre.1);
    let (ex, ey) = (end.0 - centre.0, end.1 - centre.1);
    let radius = sx.hypot(sy);
    let (bx, by) = (sx + ex, sy + ey);
    let bisector = bx.hypot(by);
    if radius <= 1e-9 || bisector <= 1e-9 || width_mm <= 0.0 {
        bail!("a quarter-arc on net '{net}' has no unique midpoint");
    }
    Ok(SessionArc {
        fixed: false,
        net: net.to_string(),
        layer: values[0].to_string(),
        width_mm,
        start,
        mid: (
            centre.0 + radius * bx / bisector,
            centre.1 + radius * by / bisector,
        ),
        end,
    })
}

/// The drill KiCad's DSN exporter writes into a via padstack's name:
/// `Via[0-1]_600:300_um` is a 600 µm pad with a 300 µm drill. Returns `None`
/// for any other name.
pub(crate) fn drill_from_padstack_name(name: &str) -> Option<f64> {
    let (rest, unit) = name.rsplit_once('_')?;
    let per_unit = match unit {
        "um" => 0.001,
        "mm" => 1.0,
        "mil" => 0.0254,
        _ => return None,
    };
    let (_, sizes) = rest.rsplit_once('_')?;
    let (_, drill) = sizes.split_once(':')?;
    let drill = drill.parse::<f64>().ok()?;
    (drill.is_finite() && drill > 0.0).then_some(drill * per_unit)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KICAD_STYLE: &str = r#"(session route
  (base_design route)
  (placement
    (resolution um 10)
    (component "Capacitor_SMD:C_0603_1608Metric"
      (place C23 1226000 -1250000 front 0)
      (place C46 920000 -766000 front 270)
    )
  )
  (was_is
  )
  (routes
    (resolution um 10)
    (parser
      (host_cad "KiCad's Pcbnew")
      (host_version "10.0.7")
    )
    (library_out
      (padstack "Via[0-3]_600:300_um"
        (shape
          (circle F.Cu 6000 0 0)
        )
        (shape
          (circle In1.Cu 6000 0 0)
        )
        (shape
          (circle B.Cu 6000 0 0)
        )
        (attach off)
      )
    )
    (network_out
      (net "/USIM_VDD"
        (wire
          (path F.Cu 3000
            1136693 -1183883
            1136693 -1194264
            1136693 -1194264
            1148447 -1206018
          )
        )
        (wire
          (path B.Cu 2000
            100000 -200000
            110000 -200000
          )
          (type protect)
        )
        (via "Via[0-3]_600:300_um" 1076385 -1193495
        )
        (via "Via[0-3]_600:300_um" 1047389 -1312564
          (type protect)
        )
      )
    )
  )
)"#;

    #[test]
    fn a_kicad_session_reads_in_kicad_millimetres_with_y_down() {
        let routes = parse_session(KICAD_STYLE).unwrap();
        assert_eq!(routes.session_name, "route");
        assert_eq!(routes.placement_components, 2);
        assert_eq!(routes.tracks.len(), 3, "{:?}", routes.tracks);
        assert_eq!(routes.tracks.iter().filter(|track| track.fixed).count(), 1);
        assert_eq!(routes.zero_length_segments_dropped, 1);
        let first = &routes.tracks[0];
        assert_eq!(first.net, "/USIM_VDD");
        assert_eq!(first.layer, "F.Cu");
        assert!((first.width_mm - 0.3).abs() < 1e-9);
        assert!((first.x1_mm - 113.6693).abs() < 1e-9);
        assert!(
            (first.y1_mm - 118.3883).abs() < 1e-9,
            "Y is flipped to KiCad's"
        );
        assert_eq!(routes.fixed_wires_skipped, 1);
        assert_eq!(routes.fixed_vias_skipped, 1);
        assert_eq!(routes.vias.len(), 2);
        assert!(!routes.vias[0].fixed && routes.vias[1].fixed);
        assert!((routes.vias[0].x_mm - 107.6385).abs() < 1e-9);
        assert!((routes.vias[0].y_mm - 119.3495).abs() < 1e-9);
        let padstack = &routes.via_padstacks["Via[0-3]_600:300_um"];
        assert_eq!(padstack.layers, ["F.Cu", "In1.Cu", "B.Cu"]);
        assert!((padstack.diameter_mm - 0.6).abs() < 1e-9);
        assert_eq!(padstack.drill_mm, Some(0.3));
    }

    #[test]
    fn the_drill_is_read_from_kicads_padstack_name() {
        assert_eq!(drill_from_padstack_name("Via[0-1]_600:300_um"), Some(0.3));
        assert_eq!(drill_from_padstack_name("Via[0-3]_0.8:0.4_mm"), Some(0.4));
        assert_eq!(drill_from_padstack_name("via_round"), None);
        assert_eq!(drill_from_padstack_name("Via[0-1]_600_um"), None);
    }

    #[test]
    fn other_resolution_units_scale_to_millimetres() {
        let session = r#"(session s (routes (resolution mil 10)
            (network_out (net A (wire (path F.Cu 100 0 0 1000 0))))))"#;
        let routes = parse_session(session).unwrap();
        assert!((routes.tracks[0].width_mm - 0.254).abs() < 1e-9);
        assert!((routes.tracks[0].x2_mm - 2.54).abs() < 1e-9);
    }

    #[test]
    fn a_one_point_wire_is_dropped_not_refused() {
        let session = r#"(session s (routes (resolution um 10)
            (network_out (net GND (wire (path F.Cu 4000 731487 -970481))
                                  (wire (path F.Cu 4000 0 0 10 0))))))"#;
        let routes = parse_session(session).unwrap();
        assert_eq!(routes.tracks.len(), 1);
        assert_eq!(routes.zero_length_segments_dropped, 1);
    }

    #[test]
    fn a_via_without_a_padstack_definition_is_refused() {
        let session = r#"(session s (routes (resolution um 10)
            (network_out (net A (via missing 0 0)))))"#;
        let error = parse_session(session).unwrap_err().to_string();
        assert!(error.contains("'missing'"), "{error}");
    }

    #[test]
    fn an_unknown_wire_shape_is_refused_not_skipped() {
        let session = r#"(session s (routes (resolution um 10)
            (network_out (net A (wire (polyline_path F.Cu 100 0 0 10 10))))))"#;
        let error = parse_session(session).unwrap_err().to_string();
        assert!(error.contains("polyline_path"), "{error}");
    }

    #[test]
    fn a_file_that_is_not_a_session_is_refused() {
        let error = parse_session("(pcb board)").unwrap_err().to_string();
        assert!(error.contains("not a Specctra session"), "{error}");
    }

    #[test]
    fn a_quarter_arc_gets_its_midpoint() {
        let session = r#"(session s (routes (resolution um 1)
            (network_out (net A (wire (qarc F.Cu 200 1000 0 0 1000 0 0))))))"#;
        let routes = parse_session(session).unwrap();
        let arc = &routes.arcs[0];
        let expected = std::f64::consts::FRAC_1_SQRT_2;
        assert!((arc.mid.0 - expected).abs() < 1e-9);
        assert!((arc.mid.1 + expected).abs() < 1e-9);
    }
}
