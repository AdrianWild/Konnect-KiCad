//! Autorouting round trip for any board: export a DSN with KiCad's own
//! exporter, and import any Specctra session onto the live board.
//!
//! `export_specctra_dsn` / `apply_specctra_ses` stay as they are: a strict,
//! manifest-bound pair for the narrow board profile Konnect's own exporter
//! supports. These tools cover every other board — more than two copper
//! layers, parts on the back, curved outlines, copper zones, existing routing.

use crate::mcp::{error::ToolErrorKind, protocol::CallToolResult};
use crate::specctra_session::{parse_session, SessionRoutes};
use crate::tools::{get_path, with_board_ipc_classified, ToolContext};
use anyhow::{bail, Context, Result};
use konnect_ipc::{IpcPad, IpcTrack, IpcTrackArc, IpcVia};
use serde::Serialize;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

/// Two coordinates closer than this are the same point. A session's
/// resolution is 0.1 µm and KiCad's is 1 nm, so a round trip lands well inside.
const SAME_POINT_MM: f64 = 0.001;

/// Items per `CreateItems` request. One commit holds every request, so the
/// import is still a single undo step; the split only bounds message size.
const CREATE_CHUNK: usize = 400;

// ─── Planning (pure, no KiCad) ──────────────────────────────────────────────

/// What the live board holds, as far as an import needs to know.
#[derive(Debug, Default)]
pub(crate) struct BoardRouting {
    /// Enabled copper layers in stack order: (KiCad name, name shown in the
    /// editor). KiCad's DSN exporter writes the shown name.
    pub copper_layers: Vec<(String, Option<String>)>,
    pub net_codes: BTreeMap<String, i32>,
    pub tracks: Vec<IpcTrack>,
    pub arcs: Vec<IpcTrackArc>,
    pub vias: Vec<IpcVia>,
    pub pads: Vec<(String, IpcPad)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImportMode {
    /// Add the session's routing; keep everything already on the board.
    Add,
    /// Remove the unlocked tracks, arcs and vias of every net the session
    /// routes, then add the session's routing. Locked routing stays.
    Replace,
}

/// How an import treats what does not fit the board.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ImportOptions {
    pub mode: ImportMode,
    /// Drill for via padstacks whose name does not carry one.
    pub via_drill_mm: Option<f64>,
    /// Leave out routing on nets the board no longer has, instead of refusing.
    pub skip_unknown_nets: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PlannedTrack {
    /// Routing the session kept from before; matched, never created.
    #[serde(skip)]
    pub fixed: bool,
    pub net: String,
    #[serde(skip)]
    pub net_code: i32,
    pub layer: String,
    pub width_mm: f64,
    pub from: (f64, f64),
    pub to: (f64, f64),
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PlannedArc {
    /// Routing the session kept from before; matched, never created.
    #[serde(skip)]
    pub fixed: bool,
    pub net: String,
    #[serde(skip)]
    pub net_code: i32,
    pub layer: String,
    pub width_mm: f64,
    pub start: (f64, f64),
    pub mid: (f64, f64),
    pub end: (f64, f64),
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PlannedVia {
    /// Routing the session kept from before; matched, never created.
    #[serde(skip)]
    pub fixed: bool,
    pub net: String,
    #[serde(skip)]
    pub net_code: i32,
    pub x_mm: f64,
    pub y_mm: f64,
    pub drill_mm: f64,
    pub size_mm: f64,
    pub kind: &'static str,
    pub start_layer: String,
    pub end_layer: String,
}

#[derive(Debug, Default, Serialize)]
pub(crate) struct ImportPlan {
    pub tracks: Vec<PlannedTrack>,
    pub arcs: Vec<PlannedArc>,
    pub vias: Vec<PlannedVia>,
    /// Unlocked routing a replace removes, by KIID.
    pub delete_ids: Vec<String>,
    pub delete_tracks: usize,
    pub delete_arcs: usize,
    pub delete_vias: usize,
    /// Session items already on the board, exactly; not created twice.
    pub already_present: usize,
    /// Locked routing on the replaced nets, left in place.
    pub locked_kept: usize,
    pub nets_routed: usize,
    /// Nets whose routing touches none of that net's pads. A few mean those
    /// footprints moved after the DSN export; see `check_alignment`.
    pub nets_not_touching_a_pad: Vec<String>,
    /// Nets the session routes that the board does not have, left out because
    /// `skip_unknown_nets` was set.
    pub unknown_nets_skipped: Vec<String>,
    /// Nets with a wire end inside another net's pad or routing: a short, if
    /// imported. A few mean the board changed since the DSN export.
    pub nets_landing_on_other_nets: Vec<String>,
}

fn same(a: (f64, f64), b: (f64, f64)) -> bool {
    (a.0 - b.0).abs() <= SAME_POINT_MM && (a.1 - b.1).abs() <= SAME_POINT_MM
}

fn copper_stack_position(name: &str) -> Option<u32> {
    match name {
        "F.Cu" => Some(0),
        "B.Cu" => Some(u32::MAX),
        _ => name
            .strip_prefix("In")
            .and_then(|rest| rest.strip_suffix(".Cu"))
            .and_then(|number| number.parse().ok()),
    }
}

/// Order the enabled layers' copper subset top to bottom.
pub(crate) fn copper_in_stack_order(
    layers: &[konnect_ipc::IpcLayer],
) -> Vec<(String, Option<String>)> {
    let mut copper = layers
        .iter()
        .filter_map(|layer| {
            Some((
                copper_stack_position(&layer.name)?,
                layer.name.clone(),
                layer.display_name.clone(),
            ))
        })
        .collect::<Vec<_>>();
    copper.sort_by_key(|(position, _, _)| *position);
    copper
        .into_iter()
        .map(|(_, name, shown)| (name, shown))
        .collect()
}

/// Turn a session into the exact set of board changes, or refuse.
///
/// Refuses, before anything is sent to KiCad, when a net or layer is not on
/// the board, when a via's drill cannot be known, or when the routing does not
/// land on the board's pads at all (a session routed for another board, or a
/// coordinate mix-up).
pub(crate) fn plan_import(
    routes: &SessionRoutes,
    board: &BoardRouting,
    options: ImportOptions,
) -> Result<ImportPlan> {
    let ImportOptions {
        mode,
        via_drill_mm,
        skip_unknown_nets,
    } = options;
    // Layers: a session names a layer by what KiCad's exporter wrote, which is
    // the name shown in the editor; a hand-built DSN uses KiCad's own names.
    let mut layer_names = BTreeMap::new();
    for (name, shown) in &board.copper_layers {
        layer_names.insert(name.clone(), name.clone());
        if let Some(shown) = shown.as_ref().filter(|shown| !shown.is_empty()) {
            layer_names
                .entry(shown.clone())
                .or_insert_with(|| name.clone());
        }
    }
    let stack_index = |name: &str| board.copper_layers.iter().position(|(n, _)| n == name);

    let mut unknown_layers = BTreeSet::new();
    let mut unknown_nets = BTreeSet::new();
    let mut resolve_layer = |layer: &str| match layer_names.get(layer) {
        Some(name) => Some(name.clone()),
        None => {
            unknown_layers.insert(layer.to_string());
            None
        }
    };
    let mut resolve_net = |net: &str| match board.net_codes.get(net) {
        Some(code) => Some(*code),
        None => {
            unknown_nets.insert(net.to_string());
            None
        }
    };

    let mut plan = ImportPlan::default();
    for track in &routes.tracks {
        let (Some(layer), Some(net_code)) = (resolve_layer(&track.layer), resolve_net(&track.net))
        else {
            continue;
        };
        plan.tracks.push(PlannedTrack {
            fixed: track.fixed,
            net: track.net.clone(),
            net_code,
            layer,
            width_mm: track.width_mm,
            from: (track.x1_mm, track.y1_mm),
            to: (track.x2_mm, track.y2_mm),
        });
    }
    for arc in &routes.arcs {
        let (Some(layer), Some(net_code)) = (resolve_layer(&arc.layer), resolve_net(&arc.net))
        else {
            continue;
        };
        plan.arcs.push(PlannedArc {
            fixed: arc.fixed,
            net: arc.net.clone(),
            net_code,
            layer,
            width_mm: arc.width_mm,
            start: arc.start,
            mid: arc.mid,
            end: arc.end,
        });
    }

    let mut drill_unknown = BTreeSet::new();
    for via in &routes.vias {
        let Some(net_code) = resolve_net(&via.net) else {
            continue;
        };
        let padstack = &routes.via_padstacks[&via.padstack];
        let mut span = padstack
            .layers
            .iter()
            .filter_map(|layer| resolve_layer(layer))
            .filter_map(|layer| stack_index(&layer))
            .collect::<Vec<_>>();
        span.sort_unstable();
        span.dedup();
        let (Some(&first), Some(&last)) = (span.first(), span.last()) else {
            continue;
        };
        if first == last {
            bail!(
                "via padstack '{}' touches only one copper layer of this board",
                via.padstack
            );
        }
        let Some(drill_mm) = padstack.drill_mm.or(via_drill_mm) else {
            drill_unknown.insert(via.padstack.clone());
            continue;
        };
        if drill_mm >= padstack.diameter_mm {
            bail!(
                "via padstack '{}': drill {drill_mm} mm is not smaller than its pad {} mm",
                via.padstack,
                padstack.diameter_mm
            );
        }
        let top = 0;
        let bottom = board.copper_layers.len() - 1;
        let kind = match (first == top, last == bottom) {
            (true, true) => "through",
            (false, false) => "buried",
            _ => "blind",
        };
        plan.vias.push(PlannedVia {
            fixed: via.fixed,
            net: via.net.clone(),
            net_code,
            x_mm: via.x_mm,
            y_mm: via.y_mm,
            drill_mm,
            size_mm: padstack.diameter_mm,
            kind,
            start_layer: board.copper_layers[first].0.clone(),
            end_layer: board.copper_layers[last].0.clone(),
        });
    }

    if !unknown_layers.is_empty() {
        bail!(
            "the session routes on layer(s) this board does not have enabled: {}. Enabled copper: {}",
            unknown_layers.into_iter().collect::<Vec<_>>().join(", "),
            board
                .copper_layers
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    let mut plan_unknown_nets = Vec::new();
    if skip_unknown_nets {
        plan_unknown_nets = std::mem::take(&mut unknown_nets).into_iter().collect();
    }
    if !unknown_nets.is_empty() {
        let names = unknown_nets.into_iter().collect::<Vec<_>>();
        let shown = names
            .iter()
            .take(10)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        bail!(
            "the session routes {} net(s) this board does not have: {shown}{}. If they were \
             renamed, re-export the DSN; if a hand-built DSN used stand-in nets, rename them back \
             first; to import the rest, set skip_unknown_nets",
            names.len(),
            if names.len() > 10 { ", …" } else { "" }
        );
    }
    if !drill_unknown.is_empty() {
        bail!(
            "the drill of via padstack(s) {} is not in the session (KiCad's exporter writes it into \
             the name, e.g. 'Via[0-1]_600:300_um'). Pass via_drill_mm",
            drill_unknown.into_iter().collect::<Vec<_>>().join(", ")
        );
    }

    let routed_nets = plan
        .tracks
        .iter()
        .map(|track| track.net.clone())
        .chain(plan.arcs.iter().map(|arc| arc.net.clone()))
        .chain(plan.vias.iter().map(|via| via.net.clone()))
        .collect::<BTreeSet<_>>();
    plan.nets_routed = routed_nets.len();
    plan.unknown_nets_skipped = plan_unknown_nets;
    check_alignment(&mut plan, board, mode)?;

    // Session items already on the board are not created a second time; in a
    // replace they are the routing that survives.
    let mut kept_track_ids = BTreeSet::new();
    plan.tracks.retain(|planned| {
        let existing = board.tracks.iter().find(|track| {
            track.net_name == planned.net
                && track.layer == planned.layer
                && (track.width - planned.width_mm).abs() <= SAME_POINT_MM
                && ((same((track.start.x, track.start.y), planned.from)
                    && same((track.end.x, track.end.y), planned.to))
                    || (same((track.start.x, track.start.y), planned.to)
                        && same((track.end.x, track.end.y), planned.from)))
        });
        if let Some(track) = existing {
            kept_track_ids.insert(track.uuid.clone());
            return false;
        }
        !planned.fixed
    });
    let mut kept_arc_ids = BTreeSet::new();
    plan.arcs.retain(|planned| {
        let existing = board.arcs.iter().find(|arc| {
            arc.net_name == planned.net
                && arc.layer == planned.layer
                && same((arc.mid.x, arc.mid.y), planned.mid)
                && ((same((arc.start.x, arc.start.y), planned.start)
                    && same((arc.end.x, arc.end.y), planned.end))
                    || (same((arc.start.x, arc.start.y), planned.end)
                        && same((arc.end.x, arc.end.y), planned.start)))
        });
        if let Some(arc) = existing {
            kept_arc_ids.insert(arc.uuid.clone());
            return false;
        }
        !planned.fixed
    });
    let mut kept_via_ids = BTreeSet::new();
    plan.vias.retain(|planned| {
        let existing = board.vias.iter().find(|via| {
            via.net_name == planned.net
                && same(
                    (via.position.x, via.position.y),
                    (planned.x_mm, planned.y_mm),
                )
        });
        if let Some(via) = existing {
            kept_via_ids.insert(via.uuid.clone());
            return false;
        }
        !planned.fixed
    });
    plan.already_present = kept_track_ids.len() + kept_arc_ids.len() + kept_via_ids.len();

    if mode == ImportMode::Replace {
        for track in &board.tracks {
            if routed_nets.contains(&track.net_name) && !kept_track_ids.contains(&track.uuid) {
                if track.locked {
                    plan.locked_kept += 1;
                } else {
                    plan.delete_ids.push(track.uuid.clone());
                    plan.delete_tracks += 1;
                }
            }
        }
        for arc in &board.arcs {
            if routed_nets.contains(&arc.net_name) && !kept_arc_ids.contains(&arc.uuid) {
                if arc.locked {
                    plan.locked_kept += 1;
                } else {
                    plan.delete_ids.push(arc.uuid.clone());
                    plan.delete_arcs += 1;
                }
            }
        }
        for via in &board.vias {
            if routed_nets.contains(&via.net_name) && !kept_via_ids.contains(&via.uuid) {
                if via.locked {
                    plan.locked_kept += 1;
                } else {
                    plan.delete_ids.push(via.uuid.clone());
                    plan.delete_vias += 1;
                }
            }
        }
        if plan.delete_ids.iter().any(String::is_empty) {
            bail!("KiCad reported routing without an identifier, so a replace cannot name what to remove");
        }
    }
    Ok(plan)
}

/// A wire end and its layer; `None` for a via, which is on every layer.
type WireEnd<'a> = ((f64, f64), Option<&'a str>);

/// Does the routing land on the board's pads?
///
/// Every net's routing should end on at least one pad of that net, or on that
/// net's routing already on the board (a session that only extends existing
/// tracks and vias). When most nets touch neither, or land on another net's
/// pads or routing, the session belongs to another board or its coordinates
/// were transformed differently, and nothing is imported. When only a few
/// miss, those footprints probably moved after the export; the import goes
/// ahead and names them.
fn check_alignment(plan: &mut ImportPlan, board: &BoardRouting, mode: ImportMode) -> Result<()> {
    // Wire ends, with their layer; a via is on every layer.
    let mut endpoints: BTreeMap<&str, Vec<WireEnd>> = BTreeMap::new();
    for track in &plan.tracks {
        endpoints.entry(&track.net).or_default().extend([
            (track.from, Some(track.layer.as_str())),
            (track.to, Some(track.layer.as_str())),
        ]);
    }
    for arc in &plan.arcs {
        endpoints.entry(&arc.net).or_default().extend([
            (arc.start, Some(arc.layer.as_str())),
            (arc.end, Some(arc.layer.as_str())),
        ]);
    }
    for via in &plan.vias {
        endpoints
            .entry(&via.net)
            .or_default()
            .push(((via.x_mm, via.y_mm), None));
    }
    let mut pads_by_net: BTreeMap<&str, Vec<&IpcPad>> = BTreeMap::new();
    for (_, pad) in &board.pads {
        if !pad.net.is_empty() {
            pads_by_net.entry(&pad.net).or_default().push(pad);
        }
    }
    let pad_copper = board
        .pads
        .iter()
        .map(|(reference, pad)| (PadCopper::from_ipc(reference, pad), pad.shape.as_deref()))
        .collect::<Vec<_>>();
    let routing = existing_routing(board);
    let session_nets = endpoints.keys().copied().collect::<BTreeSet<_>>();
    let mut checked = 0;
    let mut crossed = Vec::new();
    for (net, points) in &endpoints {
        let pads = pads_by_net.get(net);
        let own_routing = routing
            .iter()
            .filter(|copper| copper.net == *net)
            .collect::<Vec<_>>();
        if pads.is_none() && own_routing.is_empty() {
            continue;
        }
        checked += 1;
        let on_own_pad = |&((x, y), _): &WireEnd| {
            pads.into_iter().flatten().any(|pad| {
                let reach = pad
                    .size
                    .as_ref()
                    .map_or(0.5, |size| size.x.max(size.y) / 2.0)
                    + SAME_POINT_MM;
                (x - pad.x).hypot(y - pad.y) <= reach
            })
        };
        let on_own_routing = |&(point, layer): &WireEnd| {
            own_routing
                .iter()
                .any(|copper| copper.reaches(point, layer, SAME_POINT_MM))
        };
        if !points
            .iter()
            .any(|end| on_own_pad(end) || on_own_routing(end))
        {
            plan.nets_not_touching_a_pad.push((*net).to_string());
            continue;
        }
        // A wire end inside another net's copper is a short. In a replace, the
        // unlocked routing of the nets being replaced is about to go, so only
        // routing that stays counts.
        let lands_on_other_net = points.iter().any(|&(point, layer)| {
            if on_own_pad(&(point, layer)) || on_own_routing(&(point, layer)) {
                return false;
            }
            let in_other_pad = pad_copper.iter().any(|(copper, shape)| {
                copper.net != *net && pad_contains(copper, *shape, point, layer)
            });
            let on_other_routing = routing.iter().any(|copper| {
                copper.net != *net
                    && !(mode == ImportMode::Replace
                        && !copper.locked
                        && session_nets.contains(copper.net))
                    && copper.reaches(point, layer, -SAME_POINT_MM)
            });
            in_other_pad || on_other_routing
        });
        if lands_on_other_net {
            crossed.push((*net).to_string());
        }
    }
    let missing = plan.nets_not_touching_a_pad.len();
    if checked >= 3 && missing * 2 > checked {
        bail!(
            "the session's routing does not land on this board's pads: {missing} of {checked} \
             routed nets touch none of their pads. The session was routed for another board, or \
             its coordinates do not match this one; nothing was imported"
        );
    }
    if checked >= 3 && (missing + crossed.len()) * 2 > checked {
        bail!(
            "the session's routing does not fit this board: {} of {checked} routed nets end \
             inside another net's pads or routing ({}){}. The session was routed for another \
             board, or this board changed since the DSN export; nothing was imported",
            crossed.len(),
            crossed
                .iter()
                .take(10)
                .cloned()
                .collect::<Vec<_>>()
                .join(", "),
            if missing > 0 {
                format!(", and {missing} touch none of their own copper")
            } else {
                String::new()
            }
        );
    }
    plan.nets_landing_on_other_nets = crossed;
    Ok(())
}

/// A piece of routing already on the board, for the alignment check.
struct ExistingCopper<'a> {
    net: &'a str,
    /// `None`: a via, on every layer.
    layer: Option<&'a str>,
    a: Point,
    b: Point,
    /// Half the track width, or the via radius.
    radius: f64,
    locked: bool,
}

impl ExistingCopper<'_> {
    /// Is the point within the copper, grown by `margin` (negative: well inside)?
    fn reaches(&self, point: Point, layer: Option<&str>, margin: f64) -> bool {
        let same_layer = match (self.layer, layer) {
            (Some(mine), Some(theirs)) => mine == theirs,
            _ => true,
        };
        same_layer && distance_to_segment(point, self.a, self.b) <= self.radius + margin
    }
}

/// The board's tracks, arcs (as short segments) and vias.
fn existing_routing(board: &BoardRouting) -> Vec<ExistingCopper<'_>> {
    let mut copper = Vec::new();
    for track in &board.tracks {
        copper.push(ExistingCopper {
            net: &track.net_name,
            layer: Some(&track.layer),
            a: (track.start.x, track.start.y),
            b: (track.end.x, track.end.y),
            radius: track.width / 2.0,
            locked: track.locked,
        });
    }
    for arc in &board.arcs {
        let points = flatten_arc(
            (arc.start.x, arc.start.y),
            (arc.mid.x, arc.mid.y),
            (arc.end.x, arc.end.y),
        );
        for pair in points.windows(2) {
            copper.push(ExistingCopper {
                net: &arc.net_name,
                layer: Some(&arc.layer),
                a: pair[0],
                b: pair[1],
                radius: arc.width / 2.0,
                locked: arc.locked,
            });
        }
    }
    for via in &board.vias {
        let at = (via.position.x, via.position.y);
        copper.push(ExistingCopper {
            net: &via.net_name,
            layer: None,
            a: at,
            b: at,
            radius: via.diameter.unwrap_or(0.6) / 2.0,
            locked: via.locked,
        });
    }
    copper
}

/// Is the point surely inside the pad's copper? A rectangle is tested exactly;
/// any other shape only within its inscribed circle, so a neighbour's wire end
/// near a round pad's corner is never taken for a short.
fn pad_contains(
    copper: &PadCopper,
    shape: Option<&str>,
    point: Point,
    layer: Option<&str>,
) -> bool {
    if layer.is_some_and(|layer| !copper.on_layer(layer)) {
        return false;
    }
    let deep = SAME_POINT_MM;
    match shape {
        Some("rectangle" | "rect") => {
            copper.half.0 > deep
                && copper.half.1 > deep
                && PadCopper {
                    half: (copper.half.0 - deep, copper.half.1 - deep),
                    ..copper.clone()
                }
                .distance(point)
                    <= 0.0
        }
        _ => {
            let radius = copper.half.0.min(copper.half.1) - deep;
            (point.0 - copper.centre.0).hypot(point.1 - copper.centre.1) <= radius
        }
    }
}

// ─── export_board_dsn ───────────────────────────────────────────────────────

/// Run by KiCad's own Python: load the board copy and write KiCad's DSN.
/// Exit 3: no `pcbnew` module; 4: KiCad's exporter reported failure.
const EXPORT_SCRIPT: &str = "import sys\n\
try:\n    import pcbnew\n\
except Exception as error:\n    print('no pcbnew module: %s' % error, file=sys.stderr)\n    sys.exit(3)\n\
board = pcbnew.LoadBoard(sys.argv[1])\n\
sys.exit(0 if pcbnew.ExportSpecctraDSN(board, sys.argv[2]) else 4)\n";

/// The Python interpreter that carries KiCad's `pcbnew` module.
///
/// `KONNECT_KICAD_PYTHON` names it outright. Otherwise it is found beside the
/// kicad-cli Konnect uses: inside the app bundle on macOS, in KiCad's `bin`
/// directory on Windows; on Linux the distribution installs `pcbnew` for the
/// system `python3`.
pub(crate) fn kicad_python(kicad_cli: &std::path::Path) -> Option<std::path::PathBuf> {
    if let Some(explicit) = std::env::var_os("KONNECT_KICAD_PYTHON") {
        return Some(explicit.into());
    }
    let cli = std::fs::canonicalize(kicad_cli).unwrap_or_else(|_| kicad_cli.to_path_buf());
    if cfg!(target_os = "macos") {
        // .../KiCad.app/Contents/MacOS/kicad-cli
        let contents = cli.parent()?.parent()?;
        let versions = contents.join("Frameworks/Python.framework/Versions");
        let mut found = std::fs::read_dir(&versions)
            .ok()?
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.join("bin/python3").exists())
            .collect::<Vec<_>>();
        found.sort();
        return found.pop().map(|version| version.join("bin/python3"));
    }
    if cfg!(target_os = "windows") {
        let python = cli.parent()?.join("python.exe");
        return python.exists().then_some(python);
    }
    Some("python3".into())
}

/// Remove nets from a DSN's `network` so the autorouter leaves them alone.
///
/// Their pads stay in the DSN as obstacles, and so does any copper already on
/// them. Used for plane nets: Freerouting does not connect surface-mount pads
/// to a plane, so those pads are fanned out to it afterwards instead.
pub(crate) fn drop_nets_from_dsn(
    dsn: &str,
    nets: &BTreeSet<String>,
) -> Result<(String, Vec<String>)> {
    use konnect_sexp::writer::{find_balanced_block, find_block_starts};
    if nets.is_empty() {
        return Ok((dsn.to_string(), Vec::new()));
    }
    // Specctra's `(string_quote ")` reads as an open string to any quote-aware
    // scanner; give it an escaped spelling while editing, then restore it.
    const BARE: &str = "(string_quote \")";
    const ESCAPED: &str = "(string_quote \"\\\"\")";
    let mut text = dsn.replace(BARE, ESCAPED);

    let network_start = *find_block_starts(&text, "network")
        .first()
        .context("the DSN has no network section")?;
    let (_, network_end) = find_balanced_block(&text, network_start)
        .context("the DSN network section is unbalanced")?;

    let unquote = |token: &str| token.trim_matches('"').to_string();
    let mut removals = Vec::new();
    let mut dropped = Vec::new();
    for start in find_block_starts(&text, "net") {
        if start < network_start || start >= network_end {
            continue;
        }
        let (_, end) = find_balanced_block(&text, start).context("unbalanced net in the DSN")?;
        let after = text[start + 4..end].trim_start();
        let name = match after.strip_prefix('"') {
            Some(quoted) => quoted.split('"').next().unwrap_or_default().to_string(),
            None => after
                .split(|c: char| c.is_whitespace() || c == '(' || c == ')')
                .next()
                .unwrap_or_default()
                .to_string(),
        };
        if nets.contains(&name) {
            // Take the indentation in front of the block with it.
            let line_start = text[..start].rfind('\n').map_or(start, |newline| newline);
            let from = if text[line_start..start].trim().is_empty() {
                line_start
            } else {
                start
            };
            removals.push((from, end));
            dropped.push(name);
        }
    }
    // Class membership lists name nets too: `(class NAME net net ... (circuit ...))`.
    let mut class_edits = Vec::new();
    for start in find_block_starts(&text, "class") {
        if start < network_start || start >= network_end {
            continue;
        }
        let (_, end) = find_balanced_block(&text, start).context("unbalanced class in the DSN")?;
        let body_start = start + "(class".len();
        // The membership list ends at the first `(` outside a quoted name;
        // KiCad's "unconnected-(U1-NC-Pad3)" names carry parentheses.
        let mut quoted = false;
        let header_end = text[body_start..end]
            .char_indices()
            .find(|&(_, c)| {
                if c == '"' {
                    quoted = !quoted;
                }
                c == '(' && !quoted
            })
            .map_or(end - 1, |(offset, _)| body_start + offset);
        let header = &text[body_start..header_end];
        let mut tokens = Vec::new();
        let mut rest = header;
        loop {
            rest = rest.trim_start();
            if rest.is_empty() {
                break;
            }
            let length = if let Some(stripped) = rest.strip_prefix('"') {
                stripped.find('"').map_or(rest.len(), |close| close + 2)
            } else {
                rest.find(char::is_whitespace).unwrap_or(rest.len())
            };
            tokens.push(&rest[..length]);
            rest = &rest[length..];
        }
        // The first token is the class name.
        let kept = tokens
            .iter()
            .enumerate()
            .filter(|(index, token)| *index == 0 || !nets.contains(&unquote(token)))
            .map(|(_, token)| *token)
            .collect::<Vec<_>>();
        if kept.len() != tokens.len() {
            class_edits.push((
                body_start,
                header_end,
                format!(" {}\n      ", kept.join(" ")),
            ));
        }
    }
    let mut edits = removals
        .into_iter()
        .map(|(from, to)| (from, to, String::new()))
        .chain(class_edits)
        .collect::<Vec<_>>();
    edits.sort_by_key(|edit| std::cmp::Reverse(edit.0));
    for (from, to, replacement) in edits {
        text.replace_range(from..to, &replacement);
    }
    dropped.sort();
    dropped.dedup();
    Ok((text.replace(ESCAPED, BARE), dropped))
}

/// What a DSN holds, for the reply.
fn dsn_summary(dsn: &str) -> serde_json::Value {
    let text = dsn.replace("(string_quote \")", "(string_quote \"\\\"\")");
    let Ok(root) = konnect_sexp::parse_sexp(&text) else {
        return json!({});
    };
    let structure = root.find("structure");
    let layers = structure
        .map(|structure| {
            structure
                .find_all("layer")
                .iter()
                .filter_map(|layer| layer.get(1).and_then(konnect_sexp::SexpNode::as_str))
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let planes = structure
        .map(|structure| {
            let mut names = structure
                .find_all("plane")
                .iter()
                .filter_map(|plane| plane.get(1).and_then(konnect_sexp::SexpNode::as_str))
                .map(str::to_string)
                .collect::<Vec<_>>();
            names.sort();
            names.dedup();
            names
        })
        .unwrap_or_default();
    let places = root
        .find("placement")
        .map(|placement| {
            placement
                .find_all("component")
                .iter()
                .flat_map(|component| component.find_all("place"))
                .map(|place| place.get(4).and_then(konnect_sexp::SexpNode::as_str) == Some("back"))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let network = root.find("network");
    let wiring = root.find("wiring");
    json!({
        "copper_layers": layers,
        "components": places.len(),
        "components_on_back": places.iter().filter(|back| **back).count(),
        "nets_to_route": network.map_or(0, |network| network.find_all("net").len()),
        "net_classes": network.map_or(0, |network| network.find_all("class").len()),
        "plane_nets": planes,
        "existing_wires": wiring.map_or(0, |wiring| wiring.find_all("wire").len()),
        "existing_vias": wiring.map_or(0, |wiring| wiring.find_all("via").len()),
    })
}

/// Gather a [`crate::dsn_export::DsnBoard`] from the board KiCad holds open.
fn gather_dsn_board(
    client: &konnect_ipc::client::KiCadIpcClient,
    document: konnect_ipc::gen::kiapi::common::types::DocumentSpecifier,
    name: &str,
    unrouted: &BTreeSet<String>,
) -> Result<crate::dsn_export::DsnBoard> {
    use crate::dsn_export::{DsnBoard, DsnClass, DsnPad, DsnTrack, DsnVia};
    let layers = client.get_enabled_layers_in(document.clone())?;
    let copper = copper_in_stack_order(&layers.layers)
        .into_iter()
        .map(|(name, _)| name)
        .collect::<Vec<_>>();
    let edges = board_edges(&client.save_document_to_string_in(document.clone())?);

    let pads = client.get_all_footprint_pads_in(document.clone())?;
    let ids = pads
        .iter()
        .filter_map(|(_, pad)| pad.uuid.clone())
        .collect::<Vec<_>>();
    let mut outlines: BTreeMap<String, Vec<(String, Vec<Point>)>> = BTreeMap::new();
    for layer in &copper {
        let polygons = client.get_pad_polygons_in(
            document.clone(),
            &ids,
            konnect_ipc::builders::try_layer_from_name(layer)?,
        )?;
        for (id, points) in polygons {
            if points.len() >= 3 {
                outlines
                    .entry(id)
                    .or_default()
                    .push((layer.clone(), points));
            }
        }
    }
    let mut dsn_pads = Vec::new();
    for (reference, pad) in &pads {
        let through = matches!(
            pad.pad_type.as_deref(),
            Some("thru_hole") | Some("np_thru_hole")
        );
        let on_layer =
            |layer: &str| through || pad.layers.iter().any(|on| on == layer || on == "*.Cu");
        let npth = pad.pad_type.as_deref() == Some("np_thru_hole");
        dsn_pads.push(DsnPad {
            reference: reference.clone(),
            number: pad.number.clone(),
            net: pad.net.clone(),
            centre: (pad.x, pad.y),
            copper: pad
                .uuid
                .as_ref()
                .and_then(|id| outlines.get(id))
                .map(|list| {
                    list.iter()
                        .filter(|(layer, _)| on_layer(layer))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default(),
            npth_drill_mm: npth
                .then(|| {
                    pad.drill
                        .as_ref()
                        .and_then(|d| d.size.as_ref())
                        .map(|s| s.x.max(s.y))
                })
                .flatten(),
            round_diameter_mm: (pad.shape.as_deref() == Some("circle"))
                .then(|| pad.size.as_ref().map(|size| size.x))
                .flatten(),
        });
    }

    let rules = client.get_effective_routing_rules_in(document.clone())?;
    let mut classes: BTreeMap<String, DsnClass> = BTreeMap::new();
    for (net, rule) in &rules {
        let class = classes
            .entry(rule.class_name.clone())
            .or_insert_with(|| DsnClass {
                name: rule.class_name.clone(),
                nets: Vec::new(),
                width_mm: rule.track_width_mm.unwrap_or(0.25),
                clearance_mm: rule.clearance_mm.unwrap_or(0.2),
                via_diameter_mm: rule.via_diameter_mm.unwrap_or(0.6),
                via_drill_mm: rule.via_drill_mm.unwrap_or(0.3),
            });
        class.nets.push(net.clone());
    }

    let zones = client
        .get_zones_in(document.clone())?
        .into_iter()
        .filter(|zone| zone.zone_type == "copper" && !zone.net_name.is_empty())
        .flat_map(|zone| {
            let outline = zone.outline.iter().map(|p| (p.x, p.y)).collect::<Vec<_>>();
            zone.layers
                .iter()
                .filter(|layer| copper.contains(layer))
                .map(|layer| (zone.net_name.clone(), layer.clone(), outline.clone()))
                .collect::<Vec<_>>()
        })
        .collect();
    let mut tracks = client
        .get_tracks_in(document.clone(), None, None)?
        .into_iter()
        .map(|t| DsnTrack {
            net: t.net_name,
            layer: t.layer,
            width_mm: t.width,
            points: vec![(t.start.x, t.start.y), (t.end.x, t.end.y)],
            locked: t.locked,
        })
        .collect::<Vec<_>>();
    for arc in client.get_track_arcs_in(document.clone(), None, None)? {
        tracks.push(DsnTrack {
            points: flatten_arc(
                (arc.start.x, arc.start.y),
                (arc.mid.x, arc.mid.y),
                (arc.end.x, arc.end.y),
            ),
            net: arc.net_name,
            layer: arc.layer,
            width_mm: arc.width,
            locked: arc.locked,
        });
    }
    let index =
        |name: &str, fallback: usize| copper.iter().position(|l| l == name).unwrap_or(fallback);
    let vias = client
        .get_vias_in(document, None)?
        .into_iter()
        .map(|v| DsnVia {
            first_layer: index(&v.start_layer, 0)
                .min(index(&v.end_layer, copper.len().saturating_sub(1))),
            last_layer: index(&v.start_layer, 0)
                .max(index(&v.end_layer, copper.len().saturating_sub(1))),
            net: v.net_name,
            at: (v.position.x, v.position.y),
            diameter_mm: v.diameter.unwrap_or(0.6),
            drill_mm: v.drill.unwrap_or(0.3),
            locked: v.locked,
        })
        .collect();
    Ok(DsnBoard {
        name: name.to_string(),
        copper_layers: copper,
        edges,
        pads: dsn_pads,
        classes: classes.into_values().collect(),
        zones,
        tracks,
        vias,
        unrouted: unrouted.clone(),
    })
}

/// The DSN written by Konnect from KiCad's live data, for KiCad 11 and any
/// install without KiCad's Python.
async fn konnect_export(
    ctx: &ToolContext,
    board: &std::path::Path,
    output: &std::path::Path,
    unrouted: &BTreeSet<String>,
    edits: &crate::dsn_export::DsnEdits,
) -> Result<CallToolResult> {
    let name = board
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("board")
        .to_string();
    let unrouted_for_ipc = unrouted.clone();
    let gathered = with_board_ipc_classified(ctx, board, move |client, document| {
        gather_dsn_board(client, document, &name, &unrouted_for_ipc)
    })
    .await?;
    let dsn_board = match gathered {
        Ok(dsn_board) => dsn_board,
        Err(failure) => {
            let reason = failure.message().to_string();
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::HandlerError {
                    reason: reason.clone(),
                },
                format!(
                    "Konnect's DSN exporter reads the board from KiCad, so the board must be \
                     open in KiCad ({reason})"
                ),
            ));
        }
    };
    let dsn = match crate::dsn_export::write_dsn(&dsn_board) {
        Ok(dsn) => dsn,
        Err(error) => return Ok(CallToolResult::error(format!("{error:#}"))),
    };
    // Konnect's writer exports no rule areas: every keepout it writes is a
    // hole in the board, which must stay.
    let mut edits = edits.clone();
    let keepouts_not_written = std::mem::take(&mut edits.drop_keepouts);
    let (dsn, edit_report) = match crate::dsn_export::edit_dsn(&dsn, &edits) {
        Ok(edited) => edited,
        Err(error) => {
            return Ok(CallToolResult::error(format!(
                "{error:#}; nothing was written"
            )))
        }
    };
    if let Some(parent) = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(output, &dsn).await?;
    let missing = unrouted
        .iter()
        .filter(|net| !dsn_board.pads.iter().any(|pad| &pad.net == *net))
        .cloned()
        .collect::<Vec<_>>();
    let mut warnings = Vec::new();
    if !missing.is_empty() {
        warnings.push(format!(
            "unrouted_nets not on the board: {}",
            missing.join(", ")
        ));
    }
    if keepouts_not_written {
        warnings.push(
            "keepouts 'drop': Konnect's writer exports no rule-area keepouts, so there were none \
             to drop (board cutouts always stay)"
                .to_string(),
        );
    }
    let mut reply = json!({
        "dsn_path": output,
        "exporter": "Konnect (from KiCad's live board data)",
        "board_source": "live",
        "summary": dsn_summary(&dsn),
        "left_unrouted": unrouted.iter().filter(|net| !missing.contains(net)).collect::<Vec<_>>(),
        "warnings": warnings,
        "next": "route_specctra_dsn, then import_specctra_session with the .ses it writes",
    });
    add_edit_report(&mut reply, &edits, keepouts_not_written, edit_report);
    Ok(CallToolResult::json(&reply))
}

/// Put what the DSN options changed into an export reply, and their warnings
/// into its warnings. A reply without options stays as it always was.
fn add_edit_report(
    reply: &mut serde_json::Value,
    edits: &crate::dsn_export::DsnEdits,
    keepouts_requested: bool,
    mut report: crate::dsn_export::DsnEditReport,
) {
    if edits.is_empty() && !keepouts_requested {
        return;
    }
    if let Some(warnings) = reply["warnings"].as_array_mut() {
        warnings.extend(report.warnings.drain(..).map(serde_json::Value::String));
    }
    reply["dsn_options"] = serde_json::to_value(&report).unwrap_or_default();
    if edits.free_existing || !edits.protect_nets.is_empty() {
        reply["import_hint"] = json!(
            "Existing wiring the autorouter may rip up or was told to drop comes back changed; \
             import the session in 'replace' mode for those nets (nets / exclude_nets on \
             import_specctra_session split one session into add and replace calls)"
        );
    }
}

/// Read export_board_dsn's DSN options: planes, keepouts, protect_nets,
/// free_existing, layer_rules. None given means no edits.
fn parse_dsn_edits(
    args: &serde_json::Value,
) -> std::result::Result<crate::dsn_export::DsnEdits, CallToolResult> {
    use crate::dsn_export::{DsnEdits, LayerRule, LayerRuleTarget};
    let keep_or_drop = |field: &str| match args.get(field) {
        None | Some(serde_json::Value::Null) => Ok(false),
        Some(value) => match value.as_str() {
            Some("keep") => Ok(false),
            Some("drop") => Ok(true),
            _ => Err(invalid(field, "must be 'keep' or 'drop'")),
        },
    };
    let mut edits = DsnEdits {
        drop_planes: keep_or_drop("planes")?,
        drop_keepouts: keep_or_drop("keepouts")?,
        protect_nets: net_list(args, "protect_nets")?,
        ..DsnEdits::default()
    };
    edits.free_existing = match args.get("free_existing") {
        None | Some(serde_json::Value::Null) => false,
        Some(value) => value
            .as_bool()
            .ok_or_else(|| invalid("free_existing", "must be true or false"))?,
    };
    let rules = match args.get("layer_rules") {
        None | Some(serde_json::Value::Null) => Vec::new(),
        Some(serde_json::Value::Array(rules)) => rules.clone(),
        Some(_) => return Err(invalid("layer_rules", "must be a list of rules")),
    };
    for rule in rules {
        let text = |key: &str| {
            rule.get(key)
                .and_then(serde_json::Value::as_str)
                .filter(|t| !t.is_empty())
        };
        let target = match (text("net"), text("class")) {
            (Some(net), None) => LayerRuleTarget::Net(net.to_string()),
            (None, Some(class)) => LayerRuleTarget::Class(class.to_string()),
            _ => {
                return Err(invalid(
                    "layer_rules",
                    "each rule names exactly one of 'net' or 'class'",
                ))
            }
        };
        let allowed_layers = rule
            .get("allowed_layers")
            .and_then(serde_json::Value::as_array)
            .and_then(|layers| {
                layers
                    .iter()
                    .map(|layer| layer.as_str().filter(|l| !l.is_empty()).map(str::to_string))
                    .collect::<Option<Vec<_>>>()
            })
            .filter(|layers| !layers.is_empty())
            .ok_or_else(|| {
                invalid(
                    "layer_rules",
                    "each rule needs 'allowed_layers', a non-empty list of layer names",
                )
            })?;
        edits.layer_rules.push(LayerRule {
            target,
            allowed_layers,
        });
    }
    Ok(edits)
}

/// A list of net names from `args[field]`; absent means empty.
fn net_list(
    args: &serde_json::Value,
    field: &str,
) -> std::result::Result<BTreeSet<String>, CallToolResult> {
    match args.get(field) {
        None | Some(serde_json::Value::Null) => Ok(BTreeSet::new()),
        Some(serde_json::Value::Array(values)) => values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .filter(|net| !net.is_empty())
                    .map(str::to_string)
                    .ok_or_else(|| invalid(field, "must be a list of net names"))
            })
            .collect(),
        Some(_) => Err(invalid(field, "must be a list of net names")),
    }
}

pub(crate) async fn handle_export_board_dsn(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> Result<CallToolResult> {
    use crate::tools::board_source::{read_board, BoardRead, BoardSource};

    let board = get_path(args, "board")?;
    let output = get_path(args, "output_path")?;
    if output.extension().and_then(|ext| ext.to_str()) != Some("dsn") {
        return Ok(invalid("output_path", "must end in .dsn"));
    }
    let overwrite = args["overwrite"].as_bool().unwrap_or(false);
    if output.exists() && !overwrite {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::Conflict {
                paths: vec![output.display().to_string()],
            },
            format!(
                "{} already exists; pass overwrite: true to replace it",
                output.display()
            ),
        ));
    }
    let skip_nets = match args.get("unrouted_nets") {
        None | Some(serde_json::Value::Null) => BTreeSet::new(),
        Some(serde_json::Value::Array(values)) => {
            let mut nets = BTreeSet::new();
            for value in values {
                match value.as_str() {
                    Some(net) if !net.is_empty() => {
                        nets.insert(net.to_string());
                    }
                    _ => return Ok(invalid("unrouted_nets", "must be a list of net names")),
                }
            }
            nets
        }
        Some(_) => return Ok(invalid("unrouted_nets", "must be a list of net names")),
    };
    let edits = match parse_dsn_edits(args) {
        Ok(edits) => edits,
        Err(refusal) => return Ok(refusal),
    };
    let source = match BoardSource::from_args(args) {
        Ok(source) => source,
        Err(refusal) => return Ok(refusal),
    };
    let exporter = args["exporter"].as_str().unwrap_or("auto");
    let cli = crate::tools::cli::resolve_cli_executable(&ctx.config.kicad_cli);
    let python =
        kicad_python(&cli).filter(|python| python.components().count() == 1 || python.exists());
    match exporter {
        "konnect" => return konnect_export(ctx, &board, &output, &skip_nets, &edits).await,
        "auto" if python.is_none() => {
            return konnect_export(ctx, &board, &output, &skip_nets, &edits).await
        }
        "auto" | "kicad" => {}
        other => {
            return Ok(invalid(
                "exporter",
                format!("'{other}' is not 'auto', 'kicad' or 'konnect'"),
            ))
        }
    }

    // The live board's own serialization carries edits not yet saved.
    let (board_text, origin, saved_note) =
        match read_board(ctx, &board, source, "DSN export", |client, document| {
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

    let Some(python) = python else {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::UnsupportedCapability {
                capability: "KiCad's Python (pcbnew module)".to_string(),
                kicad_version: None,
            },
            format!(
                "Could not find KiCad's Python next to kicad-cli ({}). Set \
                 KONNECT_KICAD_PYTHON to the Python that can `import pcbnew`.",
                cli.display()
            ),
        ));
    };

    // Work on a private copy: the board text, plus the project file, which is
    // where KiCad 10 keeps the net classes (track widths and clearances).
    let work = tempfile::tempdir().context("create a working directory")?;
    let stem = board
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("board")
        .to_string();
    let copy = work.path().join(format!("{stem}.kicad_pcb"));
    tokio::fs::write(&copy, &board_text).await?;
    let project = board.with_extension("kicad_pro");
    let project_copied = if project.exists() {
        tokio::fs::copy(&project, work.path().join(format!("{stem}.kicad_pro")))
            .await
            .is_ok()
    } else {
        false
    };
    let dsn_copy = work.path().join(format!("{stem}.dsn"));

    let run = tokio::time::timeout(
        std::time::Duration::from_secs(180),
        tokio::process::Command::new(&python)
            .arg("-I")
            .arg("-c")
            .arg(EXPORT_SCRIPT)
            .arg(&copy)
            .arg(&dsn_copy)
            .current_dir(work.path())
            .kill_on_drop(true)
            .output(),
    )
    .await;
    let output_status = match run {
        Err(_) => {
            return Ok(CallToolResult::error(
                "KiCad's DSN exporter did not finish within 180 seconds",
            ))
        }
        Ok(Err(error)) => {
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::UnsupportedCapability {
                    capability: "KiCad's Python (pcbnew module)".to_string(),
                    kicad_version: None,
                },
                format!(
                    "Could not run KiCad's Python at {}: {error}. Set KONNECT_KICAD_PYTHON to \
                     the Python that can `import pcbnew`.",
                    python.display()
                ),
            ))
        }
        Ok(Ok(output)) => output,
    };
    // KiCad's Python prints a harmless wx assertion when used headless; only
    // the lines after it say anything about the export.
    let stderr = String::from_utf8_lossy(&output_status.stderr)
        .lines()
        .filter(|line| !line.contains("create wxApp before calling this"))
        .collect::<Vec<_>>()
        .join("\n");
    match output_status.status.code() {
        Some(0) => {}
        Some(3) if exporter == "auto" => {
            return konnect_export(ctx, &board, &output, &skip_nets, &edits).await;
        }
        Some(3) => {
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::UnsupportedCapability {
                    capability: "KiCad's Python (pcbnew module)".to_string(),
                    kicad_version: None,
                },
                format!(
                    "{} has no pcbnew module ({}). KiCad 11 removes it; use exporter \
                     'konnect' with the board open in KiCad.",
                    python.display(),
                    stderr.trim()
                ),
            ))
        }
        _ => {
            return Ok(CallToolResult::error(format!(
                "KiCad's DSN exporter failed for this board (usually a missing or open board \
                 outline on Edge.Cuts): {}",
                stderr.trim()
            )))
        }
    }

    let dsn = tokio::fs::read_to_string(&dsn_copy)
        .await
        .context("KiCad reported success but wrote no DSN")?;
    // KiCad names the design after the file it wrote, here a temporary path.
    let dsn = match dsn.split_once('\n') {
        Some((first, rest)) if first.starts_with("(pcb ") => format!("(pcb \"{stem}\"\n{rest}"),
        _ => dsn,
    };
    let (dsn, dropped) = match drop_nets_from_dsn(&dsn, &skip_nets) {
        Ok(result) => result,
        Err(error) => return Ok(CallToolResult::error(format!("{error:#}"))),
    };
    let (dsn, edit_report) = match crate::dsn_export::edit_dsn(&dsn, &edits) {
        Ok(edited) => edited,
        Err(error) => {
            return Ok(CallToolResult::error(format!(
                "{error:#}; nothing was written"
            )))
        }
    };
    let missing = skip_nets
        .iter()
        .filter(|net| !dropped.contains(net))
        .cloned()
        .collect::<Vec<_>>();
    // Konnect's strict DSN validator covers the narrow profile of its own
    // exporter and rejects forms KiCad writes (`outline (polygon ...)`), so the
    // check here is structural: the edited DSN still parses as one `pcb` with
    // its network.
    let structurally_whole =
        konnect_sexp::parse_sexp(&dsn.replace("(string_quote \")", "(string_quote \"\\\"\")"))
            .ok()
            .is_some_and(|root| root.head() == Some("pcb") && root.find("network").is_some());
    if !structurally_whole {
        return Ok(CallToolResult::error(
            "the DSN no longer parses after leaving nets out; nothing was written",
        ));
    }
    if let Some(parent) = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(&output, &dsn).await?;

    let mut warnings = Vec::new();
    if let Some(note) = saved_note {
        warnings.push(format!("Exported the saved file, not the editor: {note}"));
    }
    if !project_copied {
        warnings.push(
            "No .kicad_pro beside the board, so net-class widths and clearances are KiCad's defaults"
                .to_string(),
        );
    }
    if !missing.is_empty() {
        warnings.push(format!(
            "unrouted_nets not found in the DSN: {}",
            missing.join(", ")
        ));
    }
    let mut reply = json!({
        "dsn_path": output,
        "exporter": "KiCad (pcbnew.ExportSpecctraDSN)",
        "board_source": origin,
        "summary": dsn_summary(&dsn),
        "left_unrouted": dropped,
        "warnings": warnings,
        "next": "route_specctra_dsn, then import_specctra_session with the .ses it writes",
    });
    add_edit_report(&mut reply, &edits, false, edit_report);
    Ok(CallToolResult::json(&reply))
}

// ─── import_specctra_session ────────────────────────────────────────────────

fn invalid(field: &str, reason: impl Into<String>) -> CallToolResult {
    let reason = reason.into();
    CallToolResult::error_kind(
        ToolErrorKind::InvalidArgument {
            field: field.to_string(),
            reason: reason.clone(),
        },
        format!("{field}: {reason}"),
    )
}

#[derive(Debug)]
pub(crate) struct ImportOutcome {
    pub(crate) plan: ImportPlan,
    pub(crate) created: usize,
    pub(crate) deleted: usize,
}

pub(crate) async fn handle_import_specctra_session(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let ses_path = get_path(args, "ses_path")?;
    let mode = match args["mode"].as_str().unwrap_or("add") {
        "add" => ImportMode::Add,
        "replace" => ImportMode::Replace,
        other => {
            return Ok(invalid(
                "mode",
                format!("'{other}' is not 'add' or 'replace'"),
            ))
        }
    };
    let via_drill_mm = match args.get("via_drill_mm") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => match value.as_f64() {
            Some(drill) if drill.is_finite() && drill > 0.0 => Some(drill),
            _ => {
                return Ok(invalid(
                    "via_drill_mm",
                    "must be a positive number of millimetres",
                ))
            }
        },
    };
    let only_nets = match net_list(args, "nets") {
        Ok(nets) => nets,
        Err(refusal) => return Ok(refusal),
    };
    let excluded_nets = match net_list(args, "exclude_nets") {
        Ok(nets) => nets,
        Err(refusal) => return Ok(refusal),
    };
    let dry_run = args["dry_run"].as_bool().unwrap_or(false);
    let options = ImportOptions {
        mode,
        via_drill_mm,
        skip_unknown_nets: args["skip_unknown_nets"].as_bool().unwrap_or(false),
    };

    let source = match tokio::fs::read_to_string(&ses_path).await {
        Ok(source) => source,
        Err(error) => {
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::FileNotFound {
                    path: ses_path.display().to_string(),
                },
                format!(
                    "Cannot read the session file {}: {error}",
                    ses_path.display()
                ),
            ))
        }
    };
    let mut routes = match parse_session(&source) {
        Ok(routes) => routes,
        Err(error) => return Ok(invalid("ses_path", format!("{error:#}"))),
    };
    let count_new = |routes: &SessionRoutes| {
        routes.tracks.iter().filter(|track| !track.fixed).count()
            + routes.arcs.iter().filter(|arc| !arc.fixed).count()
            + routes.vias.iter().filter(|via| !via.fixed).count()
    };
    let new_items = count_new(&routes);
    if new_items == 0 {
        return Ok(invalid(
            "ses_path",
            "the session holds no new routing (only fixed wiring that is already on the board)",
        ));
    }
    let session_summary = json!({
        "name": routes.session_name,
        "new_routing_items": new_items,
        "kept_routing_items": routes.fixed_wires_skipped + routes.fixed_vias_skipped,
        "placement_ignored_for_components": routes.placement_components,
    });
    let selecting = !only_nets.is_empty() || !excluded_nets.is_empty();
    let nets_not_in_session = select_session_nets(&mut routes, &only_nets, &excluded_nets);
    if selecting && count_new(&routes) == 0 {
        return Ok(invalid(
            if only_nets.is_empty() {
                "exclude_nets"
            } else {
                "nets"
            },
            "no new routing of the session is left on the chosen nets",
        ));
    }

    let result = with_board_ipc_classified(ctx, &board, move |client, document| {
        let layers = client.get_enabled_layers_with_names_in(document.clone())?;
        let snapshot = BoardRouting {
            copper_layers: copper_in_stack_order(&layers.layers),
            net_codes: client
                .get_nets_in(document.clone())?
                .into_iter()
                .map(|net| (net.name, net.netcode))
                .collect(),
            tracks: client.get_tracks_in(document.clone(), None, None)?,
            arcs: client.get_track_arcs_in(document.clone(), None, None)?,
            vias: client.get_vias_in(document.clone(), None)?,
            pads: client.get_all_footprint_pads_in(document.clone())?,
        };
        let plan = plan_import(&routes, &snapshot, options)?;
        if dry_run {
            return Ok(ImportOutcome {
                plan,
                created: 0,
                deleted: 0,
            });
        }
        apply_plan(client, document, &snapshot, plan)
    })
    .await?;

    let outcome = match result {
        Ok(outcome) => outcome,
        Err(failure) => {
            let reason = failure.message().to_string();
            let text = if reason.contains("AS_BUSY") || reason.contains("not running") {
                crate::tools::live_board_failure_text(&reason)
            } else {
                format!("Session import refused: {reason}")
            };
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::HandlerError { reason },
                text,
            ));
        }
    };
    let plan = &outcome.plan;
    let mut warnings = Vec::new();
    if let Some(minimum) = project_min_track_width(&board) {
        let below = plan
            .tracks
            .iter()
            .map(|track| track.width_mm)
            .chain(plan.arcs.iter().map(|arc| arc.width_mm))
            .filter(|width| *width + 1e-9 < minimum)
            .count();
        if below > 0 {
            warnings.push(format!(
                "{below} new track(s) are narrower than the board's minimum track width of \
                 {minimum} mm (Freerouting narrows tracks to pass through tight gaps); DRC will \
                 flag them. Widen them, or re-route with more clearance"
            ));
        }
    }
    if !plan.unknown_nets_skipped.is_empty() {
        warnings.push(format!(
            "left out the routing of {} net(s) this board no longer has: {}",
            plan.unknown_nets_skipped.len(),
            plan.unknown_nets_skipped.join(", ")
        ));
    }
    if !nets_not_in_session.is_empty() {
        warnings.push(format!(
            "nets / exclude_nets name net(s) the session does not route: {}",
            nets_not_in_session.join(", ")
        ));
    }
    if !plan.nets_landing_on_other_nets.is_empty() {
        let names = &plan.nets_landing_on_other_nets;
        warnings.push(format!(
            "{} net(s) have a wire end inside another net's pad or routing, which shorts them, \
             usually because the board changed after the DSN was exported: {}{}. Check with \
             run_drc, or leave them out with exclude_nets",
            names.len(),
            names
                .iter()
                .take(10)
                .cloned()
                .collect::<Vec<_>>()
                .join(", "),
            if names.len() > 10 { ", …" } else { "" }
        ));
    }
    if !plan.nets_not_touching_a_pad.is_empty() {
        let names = &plan.nets_not_touching_a_pad;
        warnings.push(format!(
            "{} net(s) have routing that touches none of their pads, usually because a \
             footprint moved after the DSN was exported: {}{}",
            names.len(),
            names
                .iter()
                .take(10)
                .cloned()
                .collect::<Vec<_>>()
                .join(", "),
            if names.len() > 10 { ", …" } else { "" }
        ));
    }
    // Freerouting narrows a track to squeeze through a gap ("neck-down"); the
    // board's minimum width is in its rules, not here, so say what arrived and
    // let DRC judge it.
    let narrowest_track_mm = plan
        .tracks
        .iter()
        .map(|track| track.width_mm)
        .chain(plan.arcs.iter().map(|arc| arc.width_mm))
        .fold(None, |narrowest: Option<f64>, width| {
            Some(narrowest.map_or(width, |n| n.min(width)))
        });
    Ok(CallToolResult::json(&json!({
        "dry_run": dry_run,
        "mode": if mode == ImportMode::Add { "add" } else { "replace" },
        "narrowest_new_track_mm": narrowest_track_mm,
        "session": session_summary,
        "nets_routed": plan.nets_routed,
        "create": {
            "tracks": plan.tracks.len(),
            "arcs": plan.arcs.len(),
            "vias": plan.vias.len(),
        },
        "remove": {
            "tracks": plan.delete_tracks,
            "arcs": plan.delete_arcs,
            "vias": plan.delete_vias,
        },
        "already_on_board": plan.already_present,
        "locked_routing_kept": plan.locked_kept,
        "created": outcome.created,
        "removed": outcome.deleted,
        "footprints_moved": 0,
        "warnings": warnings,
        "undo": if dry_run { None } else { Some("One step: Ctrl+Z in the PCB editor undoes the whole import") },
        "next": if dry_run {
            "Run again without dry_run to import"
        } else {
            "Refill zones, then run_drc. The board is not saved; save it in KiCad when satisfied"
        },
    })))
}

/// Keep only the session routing of `nets` (all nets when empty), minus
/// `exclude`. Returns the named nets the session does not route at all.
pub(crate) fn select_session_nets(
    routes: &mut SessionRoutes,
    nets: &BTreeSet<String>,
    exclude: &BTreeSet<String>,
) -> Vec<String> {
    let routed = routes
        .tracks
        .iter()
        .map(|track| &track.net)
        .chain(routes.arcs.iter().map(|arc| &arc.net))
        .chain(routes.vias.iter().map(|via| &via.net))
        .cloned()
        .collect::<BTreeSet<_>>();
    let not_routed = nets
        .iter()
        .chain(exclude)
        .filter(|net| !routed.contains(*net))
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let wanted = |net: &String| (nets.is_empty() || nets.contains(net)) && !exclude.contains(net);
    routes.tracks.retain(|track| wanted(&track.net));
    routes.arcs.retain(|arc| wanted(&arc.net));
    routes.vias.retain(|via| wanted(&via.net));
    not_routed
}

/// The board's minimum track width from its project file's design rules,
/// where KiCad 10 keeps them.
fn project_min_track_width(board: &std::path::Path) -> Option<f64> {
    let text = std::fs::read_to_string(board.with_extension("kicad_pro")).ok()?;
    let project: serde_json::Value = serde_json::from_str(&text).ok()?;
    project["board"]["design_settings"]["rules"]["min_track_width"]
        .as_f64()
        .filter(|width| *width > 0.0)
}

/// Make the planned changes in one commit, then prove them by readback.
pub(crate) fn apply_plan(
    client: &konnect_ipc::client::KiCadIpcClient,
    document: konnect_ipc::gen::kiapi::common::types::DocumentSpecifier,
    snapshot: &BoardRouting,
    plan: ImportPlan,
) -> Result<ImportOutcome> {
    use konnect_ipc::builders::{
        build_track, build_track_arc, build_via_spanning, pack_any, try_layer_from_name, ViaKind,
    };

    let mut items = Vec::with_capacity(plan.tracks.len() + plan.arcs.len() + plan.vias.len());
    for track in &plan.tracks {
        try_layer_from_name(&track.layer)?;
        items.push(pack_any(
            &build_track(
                &track.net,
                track.net_code,
                &track.layer,
                track.width_mm,
                track.from.0,
                track.from.1,
                track.to.0,
                track.to.1,
            ),
            "kiapi.board.types.Track",
        ));
    }
    for arc in &plan.arcs {
        try_layer_from_name(&arc.layer)?;
        items.push(pack_any(
            &build_track_arc(
                &arc.net,
                arc.net_code,
                &arc.layer,
                arc.width_mm,
                arc.start.0,
                arc.start.1,
                arc.mid.0,
                arc.mid.1,
                arc.end.0,
                arc.end.1,
            ),
            "kiapi.board.types.Arc",
        ));
    }
    for via in &plan.vias {
        let first = snapshot
            .copper_layers
            .iter()
            .position(|(name, _)| *name == via.start_layer)
            .context("via start layer vanished")?;
        let last = snapshot
            .copper_layers
            .iter()
            .position(|(name, _)| *name == via.end_layer)
            .context("via end layer vanished")?;
        let span = snapshot.copper_layers[first..=last]
            .iter()
            .map(|(name, _)| try_layer_from_name(name))
            .collect::<Result<Vec<_>>>()?;
        let kind = match via.kind {
            "through" => ViaKind::Through,
            "buried" => ViaKind::Buried,
            _ => ViaKind::Blind,
        };
        items.push(pack_any(
            &build_via_spanning(
                &via.net,
                via.net_code,
                via.x_mm,
                via.y_mm,
                via.drill_mm,
                via.size_mm,
                kind,
                &span,
            ),
            "kiapi.board.types.Via",
        ));
    }

    let expected = items.len();
    let delete_ids = plan.delete_ids.clone();
    let created_ids = client.run_commit("Import Specctra session", |client| {
        client.delete_items_in(document.clone(), delete_ids.clone())?;
        let mut ids = Vec::with_capacity(expected);
        let mut remaining = items;
        while !remaining.is_empty() {
            let rest = remaining.split_off(remaining.len().min(CREATE_CHUNK));
            let chunk_len = remaining.len();
            let created = client.create_items_in_returning(document.clone(), remaining)?;
            if created.len() != chunk_len {
                bail!(
                    "KiCad created {} of {chunk_len} route items in one request",
                    created.len()
                );
            }
            ids.extend(created_ids_of(&created)?);
            remaining = rest;
        }
        Ok(ids)
    })?;

    // Readback, after the commit: KiCad publishes nothing while one is open.
    let present = client
        .get_tracks_in(document.clone(), None, None)?
        .into_iter()
        .map(|track| track.uuid)
        .chain(
            client
                .get_track_arcs_in(document.clone(), None, None)?
                .into_iter()
                .map(|arc| arc.uuid),
        )
        .chain(
            client
                .get_vias_in(document, None)?
                .into_iter()
                .map(|via| via.uuid),
        )
        .collect::<BTreeSet<_>>();
    let missing = created_ids
        .iter()
        .filter(|id| !present.contains(*id))
        .count();
    let lingering = plan
        .delete_ids
        .iter()
        .filter(|id| present.contains(*id))
        .count();
    if missing > 0 || lingering > 0 {
        bail!(
            "KiCad accepted the import but the readback does not match: {missing} created item(s) \
             missing, {lingering} removed item(s) still present. Press Ctrl+Z once in the PCB \
             editor to undo the whole import, then retry"
        );
    }
    Ok(ImportOutcome {
        created: created_ids.len(),
        deleted: plan.delete_ids.len(),
        plan,
    })
}

pub(crate) fn created_ids_of(items: &[prost_types::Any]) -> Result<Vec<String>> {
    use konnect_ipc::gen::kiapi::board::types::{Arc, Track, Via};
    use prost::Message;
    items
        .iter()
        .map(|item| {
            let id = if item.type_url.ends_with("kiapi.board.types.Track") {
                Track::decode(item.value.as_slice())?.id
            } else if item.type_url.ends_with("kiapi.board.types.Arc") {
                Arc::decode(item.value.as_slice())?.id
            } else if item.type_url.ends_with("kiapi.board.types.Via") {
                Via::decode(item.value.as_slice())?.id
            } else {
                bail!("KiCad returned an unexpected item type '{}'", item.type_url);
            };
            let id = id
                .context("KiCad returned a created item without an identifier")?
                .value;
            if id.is_empty() {
                bail!("KiCad returned a created item with an empty identifier");
            }
            Ok(id)
        })
        .collect()
}

// ─── fanout_plane_pads ──────────────────────────────────────────────────────

pub(crate) type Point = (f64, f64);

pub(crate) fn distance_to_segment(p: Point, a: Point, b: Point) -> f64 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let length_sq = dx * dx + dy * dy;
    let t = if length_sq <= f64::EPSILON {
        0.0
    } else {
        (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / length_sq).clamp(0.0, 1.0)
    };
    (p.0 - a.0 - t * dx).hypot(p.1 - a.1 - t * dy)
}

fn segments_cross(a: Point, b: Point, c: Point, d: Point) -> bool {
    let orient =
        |p: Point, q: Point, r: Point| (q.0 - p.0) * (r.1 - p.1) - (q.1 - p.1) * (r.0 - p.0);
    let (d1, d2) = (orient(c, d, a), orient(c, d, b));
    let (d3, d4) = (orient(a, b, c), orient(a, b, d));
    (d1 > 0.0) != (d2 > 0.0) && (d3 > 0.0) != (d4 > 0.0)
}

pub(crate) fn segment_to_segment(a: Point, b: Point, c: Point, d: Point) -> f64 {
    if segments_cross(a, b, c, d) {
        return 0.0;
    }
    distance_to_segment(a, c, d)
        .min(distance_to_segment(b, c, d))
        .min(distance_to_segment(c, a, b))
        .min(distance_to_segment(d, a, b))
}

/// A pad's copper as a rotated rectangle (a round pad is its own square; the
/// corners make that conservative).
#[derive(Debug, Clone)]
pub(crate) struct PadCopper {
    pub(crate) reference: String,
    pub(crate) number: String,
    pub(crate) net: String,
    pub(crate) centre: Point,
    pub(crate) half: (f64, f64),
    rotation_deg: f64,
    /// Copper layers the pad is on; a through-hole pad is on all of them.
    layers: Vec<String>,
    pub(crate) smd: bool,
}

impl PadCopper {
    pub(crate) fn from_ipc(reference: &str, pad: &IpcPad) -> Self {
        let size = pad
            .size
            .as_ref()
            .map_or((0.5, 0.5), |size| (size.x, size.y));
        let smd = pad.pad_type.as_deref() == Some("smd");
        Self {
            reference: reference.to_string(),
            number: pad.number.clone(),
            net: pad.net.clone(),
            centre: (pad.x, pad.y),
            half: (size.0 / 2.0, size.1 / 2.0),
            rotation_deg: pad.rotation_deg.unwrap_or(0.0),
            layers: pad
                .layers
                .iter()
                .filter(|layer| layer.ends_with(".Cu"))
                .cloned()
                .collect(),
            smd,
        }
    }

    pub(crate) fn on_layer(&self, layer: &str) -> bool {
        !self.smd || self.layers.iter().any(|on| on == layer)
    }

    /// Distance from a point to the pad's copper; zero inside.
    pub(crate) fn distance(&self, p: Point) -> f64 {
        let (sin, cos) = self.rotation_deg.to_radians().sin_cos();
        let (dx, dy) = (p.0 - self.centre.0, p.1 - self.centre.1);
        // KiCad's Y points down and its angles turn counter-clockwise on screen.
        let local = (dx * cos - dy * sin, dx * sin + dy * cos);
        let qx = local.0.abs() - self.half.0;
        let qy = local.1.abs() - self.half.1;
        qx.max(0.0).hypot(qy.max(0.0))
    }

    /// Distance from a segment to the pad's copper, sampled every 25 µm.
    fn distance_to_segment(&self, a: Point, b: Point) -> f64 {
        let steps = (((b.0 - a.0).hypot(b.1 - a.1)) / 0.025).ceil().max(1.0) as usize;
        (0..=steps)
            .map(|step| {
                let t = step as f64 / steps as f64;
                self.distance((a.0 + t * (b.0 - a.0), a.1 + t * (b.1 - a.1)))
            })
            .fold(f64::INFINITY, f64::min)
    }

    /// How far the pad's copper reaches from its centre in a direction.
    fn reach(&self, direction: Point) -> f64 {
        let (sin, cos) = self.rotation_deg.to_radians().sin_cos();
        let local = (
            direction.0 * cos - direction.1 * sin,
            direction.0 * sin + direction.1 * cos,
        );
        let tx = if local.0.abs() > 1e-12 {
            self.half.0 / local.0.abs()
        } else {
            f64::INFINITY
        };
        let ty = if local.1.abs() > 1e-12 {
            self.half.1 / local.1.abs()
        } else {
            f64::INFINITY
        };
        tx.min(ty)
    }
}

/// Copper of another net that a new via or track must clear.
#[derive(Debug, Clone)]
struct Obstacle {
    net: String,
    /// `None` means every copper layer (a via).
    layer: Option<String>,
    a: Point,
    b: Point,
    /// Half the track width, or the via radius.
    radius: f64,
}

/// Board Edge.Cuts as straight segments, arcs and circles flattened.
pub(crate) fn board_edges(board_text: &str) -> Vec<(Point, Point)> {
    let Ok(tree) = konnect_sexp::parse_sexp(board_text) else {
        return Vec::new();
    };
    let xy = |node: &konnect_sexp::SexpNode, tag: &str| -> Option<Point> {
        let found = node.find(tag)?;
        Some((found.get_f64(1)?, found.get_f64(2)?))
    };
    let mut edges = Vec::new();
    for child in tree.children().unwrap_or(&[]) {
        let Some(head) = child.head() else { continue };
        if child.find_str("layer") != Some("Edge.Cuts") {
            continue;
        }
        match head {
            "gr_line" => {
                if let (Some(a), Some(b)) = (xy(child, "start"), xy(child, "end")) {
                    edges.push((a, b));
                }
            }
            "gr_rect" => {
                if let (Some(a), Some(b)) = (xy(child, "start"), xy(child, "end")) {
                    let corners = [a, (b.0, a.1), b, (a.0, b.1)];
                    for i in 0..4 {
                        edges.push((corners[i], corners[(i + 1) % 4]));
                    }
                }
            }
            "gr_circle" => {
                if let (Some(c), Some(e)) = (xy(child, "center"), xy(child, "end")) {
                    let r = (e.0 - c.0).hypot(e.1 - c.1);
                    let points = (0..=64)
                        .map(|i| {
                            let t = std::f64::consts::TAU * i as f64 / 64.0;
                            (c.0 + r * t.cos(), c.1 + r * t.sin())
                        })
                        .collect::<Vec<_>>();
                    edges.extend(points.windows(2).map(|w| (w[0], w[1])));
                }
            }
            "gr_arc" => {
                if let (Some(a), Some(m), Some(b)) =
                    (xy(child, "start"), xy(child, "mid"), xy(child, "end"))
                {
                    edges.extend(flatten_arc(a, m, b).windows(2).map(|w| (w[0], w[1])));
                }
            }
            "gr_poly" => {
                if let Some(pts) = child.find("pts") {
                    let points = pts
                        .find_all("xy")
                        .iter()
                        .filter_map(|p| Some((p.get_f64(1)?, p.get_f64(2)?)))
                        .collect::<Vec<_>>();
                    for i in 0..points.len() {
                        edges.push((points[i], points[(i + 1) % points.len()]));
                    }
                }
            }
            _ => {}
        }
    }
    edges
}

/// An arc through three points, as a polyline.
pub(crate) fn flatten_arc(a: Point, m: Point, b: Point) -> Vec<Point> {
    let d = 2.0 * (a.0 * (m.1 - b.1) + m.0 * (b.1 - a.1) + b.0 * (a.1 - m.1));
    if d.abs() < 1e-12 {
        return vec![a, b];
    }
    let sq = |p: Point| p.0 * p.0 + p.1 * p.1;
    let c = (
        (sq(a) * (m.1 - b.1) + sq(m) * (b.1 - a.1) + sq(b) * (a.1 - m.1)) / d,
        (sq(a) * (b.0 - m.0) + sq(m) * (a.0 - b.0) + sq(b) * (m.0 - a.0)) / d,
    );
    let r = (a.0 - c.0).hypot(a.1 - c.1);
    let angle = |p: Point| (p.1 - c.1).atan2(p.0 - c.0);
    let (start, mid, end) = (angle(a), angle(m), angle(b));
    let tau = std::f64::consts::TAU;
    let norm = |x: f64| x.rem_euclid(tau);
    // Sweep from start to end the way that passes through mid.
    let mut sweep = norm(end - start);
    if norm(mid - start) > sweep {
        sweep -= tau;
    }
    (0..=32)
        .map(|i| {
            let t = start + sweep * i as f64 / 32.0;
            (c.0 + r * t.cos(), c.1 + r * t.sin())
        })
        .collect()
}

/// Even-odd containment against a set of edges: inside the outline and
/// outside any cutout.
pub(crate) fn inside(p: Point, edges: &[(Point, Point)]) -> bool {
    let mut crossings = 0;
    for &(a, b) in edges {
        if (a.1 > p.1) != (b.1 > p.1) {
            let x = a.0 + (p.1 - a.1) * (b.0 - a.0) / (b.1 - a.1);
            if x > p.0 {
                crossings += 1;
            }
        }
    }
    crossings % 2 == 1
}

pub(crate) fn ring_area(points: &[konnect_ipc::IpcVector2]) -> f64 {
    (0..points.len())
        .map(|i| {
            let (a, b) = (&points[i], &points[(i + 1) % points.len()]);
            a.x * b.y - b.x * a.y
        })
        .sum::<f64>()
        .abs()
        / 2.0
}

pub(crate) fn polygon_edges(points: &[konnect_ipc::IpcVector2]) -> Vec<(Point, Point)> {
    (0..points.len())
        .map(|i| {
            let (a, b) = (&points[i], &points[(i + 1) % points.len()]);
            ((a.x, a.y), (b.x, b.y))
        })
        .collect()
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct FanoutSettings {
    pub via_size_mm: f64,
    pub via_drill_mm: f64,
    /// A smaller via (size, drill) tried where the main one does not fit.
    pub fallback_via: Option<(f64, f64)>,
    /// Where no via fits beside the pad, put it in the pad. Needs filled and
    /// capped vias from the fabricator, so it is only done when asked.
    pub via_in_pad: bool,
    pub track_width_mm: f64,
    pub clearance_mm: f64,
    pub edge_clearance_mm: f64,
    pub max_distance_mm: f64,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Fanout {
    pub reference: String,
    pub pad: String,
    pub net: String,
    pub layer: String,
    pub plane_layer: String,
    pub via: Point,
    pub via_size_mm: f64,
    pub via_drill_mm: f64,
    /// The via sits in the pad, with no track.
    pub in_pad: bool,
    #[serde(skip)]
    pub pad_centre: Point,
}

#[derive(Debug, Default, Serialize)]
pub(crate) struct FanoutPlan {
    pub fanouts: Vec<Fanout>,
    /// Pads already joined to their net by a track, via or zone on their layer.
    pub already_connected: usize,
    /// Pads that could not be fanned out, with why.
    pub not_done: Vec<serde_json::Value>,
}

/// What the board holds, for a fan-out.
#[derive(Debug, Default)]
pub(crate) struct FanoutBoard {
    pub pads: Vec<(String, IpcPad)>,
    pub tracks: Vec<IpcTrack>,
    pub arcs: Vec<IpcTrackArc>,
    pub vias: Vec<IpcVia>,
    pub zones: Vec<konnect_ipc::IpcZone>,
    pub edges: Vec<(Point, Point)>,
}

/// Find a via spot for every surface-mount pad of `nets` that is not yet
/// joined to its plane.
pub(crate) fn plan_fanout(
    board: &FanoutBoard,
    nets: &BTreeSet<String>,
    settings: FanoutSettings,
) -> FanoutPlan {
    let pads = board
        .pads
        .iter()
        .map(|(reference, pad)| PadCopper::from_ipc(reference, pad))
        .collect::<Vec<_>>();
    let half_track = settings.track_width_mm / 2.0;

    let mut obstacles = Vec::new();
    for track in &board.tracks {
        obstacles.push(Obstacle {
            net: track.net_name.clone(),
            layer: Some(track.layer.clone()),
            a: (track.start.x, track.start.y),
            b: (track.end.x, track.end.y),
            radius: track.width / 2.0,
        });
    }
    for arc in &board.arcs {
        let points = flatten_arc(
            (arc.start.x, arc.start.y),
            (arc.mid.x, arc.mid.y),
            (arc.end.x, arc.end.y),
        );
        for pair in points.windows(2) {
            obstacles.push(Obstacle {
                net: arc.net_name.clone(),
                layer: Some(arc.layer.clone()),
                a: pair[0],
                b: pair[1],
                radius: arc.width / 2.0,
            });
        }
    }
    for via in &board.vias {
        let p = (via.position.x, via.position.y);
        obstacles.push(Obstacle {
            net: via.net_name.clone(),
            layer: None,
            a: p,
            b: p,
            radius: via.diameter.unwrap_or(0.6) / 2.0,
        });
    }

    let copper_zones = board
        .zones
        .iter()
        .filter(|zone| zone.zone_type == "copper" && zone.outline.len() >= 3)
        .collect::<Vec<_>>();
    // Each zone's outline and main filled body as edges, built once: building
    // them per candidate via spot was most of a fan-out's time.
    let shapes = copper_zones
        .iter()
        .map(|zone| {
            let main = zone
                .fill
                .iter()
                .filter_map(|(on, polygons)| {
                    let main = polygons.iter().max_by(|a, b| {
                        ring_area(a.first().map_or(&[][..], Vec::as_slice))
                            .total_cmp(&ring_area(b.first().map_or(&[][..], Vec::as_slice)))
                    })?;
                    Some((
                        on.clone(),
                        main.iter()
                            .flat_map(|ring| polygon_edges(ring))
                            .collect::<Vec<_>>(),
                    ))
                })
                .collect::<Vec<_>>();
            (*zone, polygon_edges(&zone.outline), main)
        })
        .collect::<Vec<_>>();

    let mut plan = FanoutPlan::default();
    for pad in pads.iter().filter(|pad| pad.smd && nets.contains(&pad.net)) {
        let Some(layer) = ["F.Cu", "B.Cu"]
            .into_iter()
            .find(|layer| pad.layers.iter().any(|on| on == layer))
        else {
            continue;
        };
        let not_done = |reason: &str| json!({ "reference": pad.reference, "pad": pad.number, "net": pad.net, "reason": reason });

        // Already joined: a same-net track ending on it, a via on it, or a
        // same-net zone poured on its own layer around it.
        let joined_by_track = board.tracks.iter().any(|track| {
            track.net_name == pad.net
                && track.layer == layer
                && (pad.distance((track.start.x, track.start.y)) <= 0.0
                    || pad.distance((track.end.x, track.end.y)) <= 0.0)
        });
        let joined_by_via = board.vias.iter().any(|via| {
            via.net_name == pad.net && pad.distance((via.position.x, via.position.y)) <= 0.0
        });
        let joined_by_zone = copper_zones.iter().any(|zone| {
            if zone.net_name != pad.net || !zone.layers.iter().any(|on| on == layer) {
                return false;
            }
            if zone.fill.is_empty() {
                return inside(pad.centre, &polygon_edges(&zone.outline));
            }
            // Joined only if KiCad's fill on the pad's layer reaches it.
            zone.fill
                .iter()
                .filter(|(on, _)| on == layer)
                .any(|(_, polygons)| {
                    polygons.iter().any(|rings| {
                        let edges = rings
                            .iter()
                            .flat_map(|ring| polygon_edges(ring))
                            .collect::<Vec<_>>();
                        inside(pad.centre, &edges)
                    })
                })
        });
        if joined_by_track || joined_by_via || joined_by_zone {
            plan.already_connected += 1;
            continue;
        }

        let planes = shapes
            .iter()
            .filter(|(zone, _, _)| {
                zone.net_name == pad.net && zone.layers.iter().any(|on| on != layer)
            })
            .collect::<Vec<_>>();
        if planes.is_empty() {
            plan.not_done.push(not_done(
                "no zone of this net on another copper layer to reach",
            ));
            continue;
        }

        // Fan out away from the footprint's middle first.
        let siblings = pads.iter().filter(|other| other.reference == pad.reference);
        let (sum, count) = siblings.fold(((0.0, 0.0), 0.0), |(sum, n), other| {
            ((sum.0 + other.centre.0, sum.1 + other.centre.1), n + 1.0)
        });
        let middle = (sum.0 / count, sum.1 / count);
        let outward = (pad.centre.0 - middle.0, pad.centre.1 - middle.1);
        let mut directions = (0..8)
            .map(|i| {
                let t = std::f64::consts::FRAC_PI_4 * i as f64;
                (t.cos(), t.sin())
            })
            .collect::<Vec<_>>();
        directions.sort_by(|a, b| {
            let score = |d: &Point| -(d.0 * outward.0 + d.1 * outward.1);
            score(a).total_cmp(&score(b))
        });

        let clears = |via: Point, via_radius: f64, plane_layer: &mut Option<String>| -> bool {
            if !board.edges.is_empty() {
                if !inside(via, &board.edges) {
                    return false;
                }
                let to_edge = board
                    .edges
                    .iter()
                    .map(|&(a, b)| distance_to_segment(via, a, b))
                    .fold(f64::INFINITY, f64::min);
                if to_edge < via_radius + settings.edge_clearance_mm {
                    return false;
                }
            }
            // On the plane's copper as KiCad filled it, not just inside its
            // outline: a fill is cut back around other nets' copper, and a via
            // in such a gap would reach nothing.
            let Some(plane_on) = planes.iter().find_map(|(zone, outline, main)| {
                if !inside(via, outline) {
                    return None;
                }
                if main.is_empty() {
                    return zone.layers.iter().find(|on| **on != layer).cloned();
                }
                // The plane's main body: its largest filled polygon on each
                // layer. Smaller pieces are islands, cut off from the rest of
                // the plane by other copper, and a via on one reaches nothing.
                main.iter()
                    .filter(|(on, _)| on != layer)
                    .find(|(_, edges)| {
                        inside(via, edges)
                            && edges
                                .iter()
                                .all(|&(a, b)| distance_to_segment(via, a, b) >= via_radius)
                    })
                    .map(|(on, _)| on.clone())
            }) else {
                return false;
            };
            *plane_layer = Some(plane_on);
            // The via against everything of another net, on every layer.
            // Pads too far from both the via and the track to matter are
            // skipped before the exact (and costlier) distance checks.
            let reach = (via.0 - pad.centre.0).hypot(via.1 - pad.centre.1)
                + via_radius.max(half_track)
                + settings.clearance_mm;
            for other in pads.iter().filter(|other| {
                other.net != pad.net
                    && (other.centre.0 - pad.centre.0).hypot(other.centre.1 - pad.centre.1)
                        <= reach + other.half.0.hypot(other.half.1)
            }) {
                if other.distance(via) < via_radius + settings.clearance_mm {
                    return false;
                }
                if other.on_layer(layer)
                    && other.distance_to_segment(pad.centre, via)
                        < half_track + settings.clearance_mm
                {
                    return false;
                }
            }
            for obstacle in obstacles.iter().filter(|o| o.net != pad.net) {
                if distance_to_segment(via, obstacle.a, obstacle.b)
                    < via_radius + obstacle.radius + settings.clearance_mm
                {
                    return false;
                }
                if obstacle.layer.as_deref().is_none_or(|on| on == layer)
                    && segment_to_segment(pad.centre, via, obstacle.a, obstacle.b)
                        < half_track + obstacle.radius + settings.clearance_mm
                {
                    return false;
                }
            }
            // And against the vias this fan-out has already placed.
            !plan.fanouts.iter().any(|placed| {
                (placed.via.0 - via.0).hypot(placed.via.1 - via.1)
                    < placed.via_size_mm / 2.0 + via_radius + settings.clearance_mm
            })
        };

        let mut sizes = vec![(settings.via_size_mm, settings.via_drill_mm)];
        sizes.extend(settings.fallback_via);
        let mut found = None;
        'sizes: for &(size, drill) in &sizes {
            let radius = size / 2.0;
            for step in 0..=((settings.max_distance_mm / 0.05).round() as usize) {
                for direction in &directions {
                    let distance = pad.reach(*direction)
                        + radius
                        + settings.clearance_mm * 0.5
                        + step as f64 * 0.05;
                    let via = (
                        pad.centre.0 + direction.0 * distance,
                        pad.centre.1 + direction.1 * distance,
                    );
                    let mut plane_layer = None;
                    if clears(via, radius, &mut plane_layer) {
                        found = Some((via, plane_layer.unwrap_or_default(), size, drill, false));
                        break 'sizes;
                    }
                }
            }
        }
        if found.is_none() && settings.via_in_pad {
            for &(size, drill) in sizes.iter().rev() {
                let mut plane_layer = None;
                if pad.half.0.min(pad.half.1) * 2.0 >= size
                    && clears(pad.centre, size / 2.0, &mut plane_layer)
                {
                    found = Some((
                        pad.centre,
                        plane_layer.unwrap_or_default(),
                        size,
                        drill,
                        true,
                    ));
                    break;
                }
            }
        }
        match found {
            Some((via, plane_layer, via_size_mm, via_drill_mm, in_pad)) => {
                plan.fanouts.push(Fanout {
                    reference: pad.reference.clone(),
                    pad: pad.number.clone(),
                    net: pad.net.clone(),
                    layer: layer.to_string(),
                    plane_layer,
                    via,
                    via_size_mm,
                    via_drill_mm,
                    in_pad,
                    pad_centre: pad.centre,
                })
            }
            None => plan.not_done.push(not_done(&format!(
                "no clear spot for a via within {} mm that is inside the board and over the \
                 plane{}",
                settings.max_distance_mm,
                match (settings.fallback_via.is_some(), settings.via_in_pad) {
                    (false, false) => "; fallback_via_size_mm or via_in_pad may fit one",
                    (true, false) => ", even with the fallback via; via_in_pad may fit one",
                    _ => ", in the pad either",
                }
            ))),
        }
    }
    plan
}

pub(crate) async fn handle_fanout_plane_pads(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let nets = match args["nets"].as_array() {
        Some(values) if !values.is_empty() => {
            let mut nets = BTreeSet::new();
            for value in values {
                match value.as_str() {
                    Some(net) if !net.is_empty() => {
                        nets.insert(net.to_string());
                    }
                    _ => return Ok(invalid("nets", "must be a list of net names")),
                }
            }
            nets
        }
        _ => return Ok(invalid("nets", "name at least one plane net, e.g. ['GND']")),
    };
    let number = |field: &str, default: f64| -> std::result::Result<f64, CallToolResult> {
        match args.get(field) {
            None | Some(serde_json::Value::Null) => Ok(default),
            Some(value) => match value.as_f64() {
                Some(v) if v.is_finite() && v > 0.0 => Ok(v),
                _ => Err(invalid(field, "must be a positive number of millimetres")),
            },
        }
    };
    let settings = match (|| {
        Ok::<_, CallToolResult>(FanoutSettings {
            via_size_mm: number("via_size_mm", 0.6)?,
            via_drill_mm: number("via_drill_mm", 0.3)?,
            fallback_via: match (
                args.get("fallback_via_size_mm"),
                args.get("fallback_via_drill_mm"),
            ) {
                (None, None) => None,
                _ => Some((
                    number("fallback_via_size_mm", 0.45)?,
                    number("fallback_via_drill_mm", 0.2)?,
                )),
            },
            via_in_pad: args["via_in_pad"].as_bool().unwrap_or(false),
            track_width_mm: number("track_width_mm", 0.3)?,
            clearance_mm: number("clearance_mm", 0.2)?,
            edge_clearance_mm: number("edge_clearance_mm", 0.5)?,
            max_distance_mm: number("max_distance_mm", 1.5)?,
        })
    })() {
        Ok(settings) => settings,
        Err(refusal) => return Ok(refusal),
    };
    if settings.via_drill_mm >= settings.via_size_mm {
        return Ok(invalid("via_drill_mm", "must be smaller than via_size_mm"));
    }
    if let Some((size, drill)) = settings.fallback_via {
        if drill >= size || size >= settings.via_size_mm {
            return Ok(invalid(
                "fallback_via_size_mm",
                "the fallback via must be smaller than via_size_mm, with a smaller drill",
            ));
        }
    }
    let dry_run = args["dry_run"].as_bool().unwrap_or(false);

    let result = with_board_ipc_classified(ctx, &board, move |client, document| {
        let net_codes = client
            .get_nets_in(document.clone())?
            .into_iter()
            .map(|net| (net.name, net.netcode))
            .collect::<BTreeMap<_, _>>();
        let unknown = nets
            .iter()
            .filter(|net| !net_codes.contains_key(*net))
            .cloned()
            .collect::<Vec<_>>();
        if !unknown.is_empty() {
            bail!("the board has no net named {}", unknown.join(", "));
        }
        // The plan uses the zone fills as KiCad last computed them; nothing is
        // changed before the one commit below (a dry run changes nothing).
        let snapshot = FanoutBoard {
            pads: client.get_all_footprint_pads_in(document.clone())?,
            tracks: client.get_tracks_in(document.clone(), None, None)?,
            arcs: client.get_track_arcs_in(document.clone(), None, None)?,
            vias: client.get_vias_in(document.clone(), None)?,
            zones: client.get_zones_in(document.clone())?,
            edges: board_edges(&client.save_document_to_string_in(document.clone())?),
        };
        let plan = plan_fanout(&snapshot, &nets, settings);
        if dry_run || plan.fanouts.is_empty() {
            return Ok((plan, 0usize));
        }

        use konnect_ipc::builders::{build_track, build_via, pack_any};
        let mut items = Vec::new();
        for fanout in &plan.fanouts {
            let code = net_codes[&fanout.net];
            if !fanout.in_pad {
                items.push(pack_any(
                    &build_track(
                        &fanout.net,
                        code,
                        &fanout.layer,
                        settings.track_width_mm,
                        fanout.pad_centre.0,
                        fanout.pad_centre.1,
                        fanout.via.0,
                        fanout.via.1,
                    ),
                    "kiapi.board.types.Track",
                ));
            }
            items.push(pack_any(
                &build_via(
                    &fanout.net,
                    code,
                    fanout.via.0,
                    fanout.via.1,
                    fanout.via_drill_mm,
                    fanout.via_size_mm,
                ),
                "kiapi.board.types.Via",
            ));
        }
        let expected = items.len();
        let created = client.run_commit("Fan out pads to plane", |client| {
            let created = client.create_items_in_returning(document.clone(), items)?;
            if created.len() != expected {
                bail!(
                    "KiCad created {} of {expected} fan-out items",
                    created.len()
                );
            }
            created_ids_of(&created)
        })?;
        let present = client
            .get_tracks_in(document.clone(), None, None)?
            .into_iter()
            .map(|track| track.uuid)
            .chain(
                client
                    .get_vias_in(document, None)?
                    .into_iter()
                    .map(|via| via.uuid),
            )
            .collect::<BTreeSet<_>>();
        let missing = created.iter().filter(|id| !present.contains(*id)).count();
        if missing > 0 {
            bail!(
                "KiCad accepted the fan-out but {missing} new item(s) are missing on readback. \
                 Press Ctrl+Z once in the PCB editor to undo it, then retry"
            );
        }
        Ok((plan, created.len()))
    })
    .await?;

    let (plan, created) = match result {
        Ok(result) => result,
        Err(failure) => {
            let reason = failure.message().to_string();
            let text = if reason.contains("AS_BUSY") || reason.contains("not running") {
                crate::tools::live_board_failure_text(&reason)
            } else {
                format!("Fan-out refused: {reason}")
            };
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::HandlerError { reason },
                text,
            ));
        }
    };
    Ok(CallToolResult::json(&json!({
        "dry_run": dry_run,
        "fanned_out": plan.fanouts.len(),
        "already_connected": plan.already_connected,
        "not_done": plan.not_done,
        "items_created": created,
        "fanouts": if dry_run { serde_json::to_value(&plan.fanouts)? } else { serde_json::Value::Null },
        "undo": if dry_run || created == 0 { None } else { Some("One step: Ctrl+Z in the PCB editor") },
        "next": "Refill zones, then run_drc",
    })))
}

#[cfg(test)]
mod kicad_python_tests {
    use super::kicad_python;

    #[cfg(target_os = "macos")]
    #[test]
    fn the_newest_bundled_python_beside_kicad_cli_is_found() {
        let app = tempfile::tempdir().unwrap();
        let contents = app.path().join("KiCad.app/Contents");
        let cli = contents.join("MacOS/kicad-cli");
        std::fs::create_dir_all(cli.parent().unwrap()).unwrap();
        std::fs::write(&cli, "").unwrap();
        for version in ["3.8", "3.9"] {
            let bin = contents.join(format!(
                "Frameworks/Python.framework/Versions/{version}/bin"
            ));
            std::fs::create_dir_all(&bin).unwrap();
            std::fs::write(bin.join("python3"), "").unwrap();
        }
        if std::env::var_os("KONNECT_KICAD_PYTHON").is_some() {
            return;
        }
        let found = kicad_python(&cli).unwrap();
        assert!(
            found.ends_with("Versions/3.9/bin/python3"),
            "{}",
            found.display()
        );
        assert!(kicad_python(&app.path().join("elsewhere/kicad-cli")).is_none());
    }
}

#[cfg(test)]
mod fanout_tests {
    use super::*;
    use konnect_ipc::{IpcVector2, IpcZone};

    fn smd(reference: &str, number: &str, net: &str, x: f64, y: f64) -> (String, IpcPad) {
        (
            reference.to_string(),
            IpcPad {
                uuid: None,
                number: number.into(),
                x,
                y,
                net: net.into(),
                layers: vec!["F.Cu".into(), "F.Mask".into(), "F.Paste".into()],
                pad_type: Some("smd".into()),
                rotation_deg: Some(0.0),
                shape: Some("rectangle".into()),
                size: Some(IpcVector2 { x: 1.0, y: 0.6 }),
                drill: None,
                copper_layers: vec![],
            },
        )
    }

    fn plane(net: &str, layer: &str, (x0, y0, x1, y1): (f64, f64, f64, f64)) -> IpcZone {
        IpcZone {
            uuid: format!("{net}-{layer}"),
            zone_type: "copper".into(),
            name: String::new(),
            net_name: net.into(),
            layers: vec![layer.into()],
            priority: 0,
            filled: true,
            locked: false,
            outline: [(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
                .into_iter()
                .map(|(x, y)| IpcVector2 { x, y })
                .collect(),
            outline_count: 1,
            clearance: None,
            min_thickness: None,
            keepout: None,
            fill: Vec::new(),
        }
    }

    fn square_board(size: f64) -> Vec<(Point, Point)> {
        let c = [(0.0, 0.0), (size, 0.0), (size, size), (0.0, size)];
        (0..4).map(|i| (c[i], c[(i + 1) % 4])).collect()
    }

    fn settings() -> FanoutSettings {
        FanoutSettings {
            via_size_mm: 0.6,
            via_drill_mm: 0.3,
            fallback_via: None,
            via_in_pad: false,
            track_width_mm: 0.3,
            clearance_mm: 0.2,
            edge_clearance_mm: 0.5,
            max_distance_mm: 1.5,
        }
    }

    fn gnd() -> BTreeSet<String> {
        ["GND".to_string()].into_iter().collect()
    }

    #[test]
    fn a_lone_gnd_pad_gets_a_via_inside_the_plane_and_clear_of_its_neighbour() {
        let board = FanoutBoard {
            pads: vec![
                smd("C1", "1", "GND", 10.0, 10.0),
                smd("C1", "2", "VCC", 11.6, 10.0),
            ],
            zones: vec![plane("GND", "In1.Cu", (0.0, 0.0, 20.0, 20.0))],
            edges: square_board(20.0),
            ..FanoutBoard::default()
        };
        let plan = plan_fanout(&board, &gnd(), settings());
        assert_eq!(plan.fanouts.len(), 1, "{:?}", plan.not_done);
        let fanout = &plan.fanouts[0];
        assert_eq!(fanout.plane_layer, "In1.Cu");
        assert!(
            fanout.via.0 < 10.0,
            "fanned out away from the VCC pad: {:?}",
            fanout.via
        );
        let neighbour = PadCopper::from_ipc("C1", &board.pads[1].1);
        assert!(neighbour.distance(fanout.via) >= 0.3 + 0.2 - 1e-9);
    }

    #[test]
    fn a_pad_already_joined_is_left_alone() {
        let mut board = FanoutBoard {
            pads: vec![smd("C1", "1", "GND", 10.0, 10.0)],
            zones: vec![plane("GND", "In1.Cu", (0.0, 0.0, 20.0, 20.0))],
            edges: square_board(20.0),
            ..FanoutBoard::default()
        };
        board
            .zones
            .push(plane("GND", "F.Cu", (5.0, 5.0, 15.0, 15.0)));
        let plan = plan_fanout(&board, &gnd(), settings());
        assert!(plan.fanouts.is_empty());
        assert_eq!(plan.already_connected, 1);
    }

    #[test]
    fn no_plane_and_no_room_are_reported_not_guessed() {
        let board = FanoutBoard {
            pads: vec![smd("C1", "1", "GND", 10.0, 10.0)],
            edges: square_board(20.0),
            ..FanoutBoard::default()
        };
        let plan = plan_fanout(&board, &gnd(), settings());
        assert!(plan.fanouts.is_empty());
        assert!(plan.not_done[0]["reason"]
            .as_str()
            .unwrap()
            .contains("no zone"));

        // A pad at the very edge of a small board has nowhere to put a via.
        let board = FanoutBoard {
            pads: vec![smd("C1", "1", "GND", 0.8, 0.8)],
            zones: vec![plane("GND", "In1.Cu", (0.0, 0.0, 1.6, 1.6))],
            edges: square_board(1.6),
            ..FanoutBoard::default()
        };
        let plan = plan_fanout(&board, &gnd(), settings());
        assert!(plan.fanouts.is_empty());
        assert!(plan.not_done[0]["reason"]
            .as_str()
            .unwrap()
            .contains("no clear spot"));
    }

    #[test]
    fn a_crowded_pad_takes_the_fallback_via_then_the_pad_itself_when_allowed() {
        // A GND pad between two VCC pads at 0.8 mm pitch, on a board edge:
        // there is no room beside it for a 0.6 mm via.
        let mut pads = vec![smd("J1", "2", "GND", 10.0, 1.2)];
        for (number, x) in [("1", 9.2), ("3", 10.8)] {
            pads.push(smd("J1", number, "VCC", x, 1.2));
        }
        for pad in &mut pads {
            pad.1.size = Some(IpcVector2 { x: 0.5, y: 1.4 });
        }
        // And a VCC track just below the connector.
        let below = IpcTrack {
            uuid: "vcc".into(),
            locked: false,
            net_name: "VCC".into(),
            layer: "F.Cu".into(),
            width: 0.25,
            start: IpcVector2 { x: 5.0, y: 2.4 },
            end: IpcVector2 { x: 15.0, y: 2.4 },
        };
        let board = FanoutBoard {
            pads,
            tracks: vec![below],
            zones: vec![plane("GND", "In1.Cu", (0.0, 0.0, 20.0, 20.0))],
            edges: square_board(20.0),
            ..FanoutBoard::default()
        };
        let plain = plan_fanout(
            &board,
            &gnd(),
            FanoutSettings {
                max_distance_mm: 0.3,
                ..settings()
            },
        );
        assert!(plain.fanouts.is_empty());
        assert!(plain.not_done[0]["reason"]
            .as_str()
            .unwrap()
            .contains("via_in_pad"));

        let in_pad = plan_fanout(
            &board,
            &gnd(),
            FanoutSettings {
                max_distance_mm: 0.3,
                fallback_via: Some((0.45, 0.2)),
                via_in_pad: true,
                ..settings()
            },
        );
        let fanout = &in_pad.fanouts[0];
        assert!(fanout.in_pad, "{fanout:?}");
        assert_eq!(fanout.via, (10.0, 1.2));
        assert_eq!(
            fanout.via_size_mm, 0.45,
            "the smaller via fits the 0.5 mm pad"
        );
    }

    #[test]
    fn a_via_lands_on_the_planes_fill_not_in_a_gap_cut_into_it() {
        let ring = |x0: f64, y0: f64, x1: f64, y1: f64| {
            [(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
                .into_iter()
                .map(|(x, y)| IpcVector2 { x, y })
                .collect::<Vec<_>>()
        };
        let mut ground = plane("GND", "In1.Cu", (0.0, 0.0, 20.0, 20.0));
        // The fill has a gap left of the pad, where the via would otherwise go.
        ground.fill = vec![(
            "In1.Cu".into(),
            vec![
                // The main plane, with a gap left of the pad...
                vec![ring(0.0, 0.0, 20.0, 20.0), ring(7.0, 7.0, 10.0, 13.0)],
                // ...and an island inside the gap, cut off from it.
                vec![ring(8.0, 8.0, 9.4, 12.0)],
            ],
        )];
        let board = FanoutBoard {
            pads: vec![
                smd("C1", "1", "GND", 10.0, 10.0),
                smd("C1", "2", "VCC", 11.6, 10.0),
            ],
            zones: vec![ground],
            edges: square_board(20.0),
            ..FanoutBoard::default()
        };
        let plan = plan_fanout(&board, &gnd(), settings());
        let via = plan.fanouts[0].via;
        let in_gap =
            via.0 > 7.0 - 0.3 && via.0 < 10.0 + 0.3 && via.1 > 7.0 - 0.3 && via.1 < 13.0 + 0.3;
        assert!(!in_gap, "{via:?}");
    }

    #[test]
    fn a_via_never_lands_in_a_cutout() {
        // A 20 mm board with a 6 mm square hole just left of the pad.
        let mut edges = square_board(20.0);
        let hole = [(3.0, 7.0), (9.0, 7.0), (9.0, 13.0), (3.0, 13.0)];
        edges.extend((0..4).map(|i| (hole[i], hole[(i + 1) % 4])));
        let board = FanoutBoard {
            pads: vec![
                smd("C1", "1", "GND", 10.0, 10.0),
                smd("C1", "2", "VCC", 11.6, 10.0),
            ],
            zones: vec![plane("GND", "In1.Cu", (0.0, 0.0, 20.0, 20.0))],
            edges,
            ..FanoutBoard::default()
        };
        assert!(
            !inside((6.0, 10.0), &board.edges),
            "the hole is outside the board"
        );
        let plan = plan_fanout(&board, &gnd(), settings());
        let via = plan.fanouts[0].via;
        assert!(inside(via, &board.edges), "{via:?}");
        assert!(via.0 > 9.0 || via.1 < 7.0 || via.1 > 13.0, "{via:?}");
    }

    #[test]
    fn an_arc_outline_is_flattened_through_its_midpoint() {
        let points = flatten_arc((10.0, 0.0), (0.0, 10.0), (-10.0, 0.0));
        assert!(points.iter().all(|p| (p.0.hypot(p.1) - 10.0).abs() < 1e-9));
        assert!(points.iter().any(|p| p.1 > 9.9), "passes through the top");
    }

    #[test]
    fn edges_are_read_from_a_board_file() {
        let board = r#"(kicad_pcb (version 20260206)
          (gr_circle (center 50 50) (end 90 50) (layer "Edge.Cuts"))
          (gr_rect (start 45 45) (end 55 55) (layer "Edge.Cuts"))
          (gr_line (start 0 0) (end 1 1) (layer "F.SilkS")))"#;
        let edges = board_edges(board);
        assert!(inside((70.0, 50.0), &edges));
        assert!(!inside((50.0, 50.0), &edges), "the square is a cutout");
        assert!(!inside((95.0, 50.0), &edges));
    }
}

#[cfg(test)]
mod dsn_edit_tests {
    use super::*;

    const DSN: &str = r#"(pcb "b"
  (parser
    (string_quote ")
    (space_in_quoted_tokens on)
  )
  (structure (layer F.Cu (type signal)))
  (network
    (net GND
      (pins R1-1 R2-1)
    )
    (net "unconnected-(U1-NC-Pad3)"
      (pins U1-3)
    )
    (net /SIG
      (pins R1-2 R2-2)
    )
    (class kicad_default GND /SIG "unconnected-(U1-NC-Pad3)"
      (circuit
        (use_via "Via[0-1]_600:300_um")
      )
      (rule (width 200))
    )
  )
  (wiring
    (wire (path F.Cu 400  0 0  10 0)(net GND)(type route))
  )
)"#;

    #[test]
    fn nets_left_unrouted_leave_the_network_and_their_classes() {
        let nets = ["GND".to_string()].into_iter().collect();
        let (edited, dropped) = drop_nets_from_dsn(DSN, &nets).unwrap();
        assert_eq!(dropped, ["GND"]);
        assert!(!edited.contains("(net GND\n"), "{edited}");
        assert!(
            edited.contains("(class kicad_default /SIG \"unconnected-(U1-NC-Pad3)\""),
            "{edited}"
        );
        assert!(
            edited.contains("(string_quote \")"),
            "the quote token is restored"
        );
        assert!(
            edited.contains("(wire (path F.Cu 400  0 0  10 0)(net GND)"),
            "existing copper stays"
        );
        assert!(edited.contains("(net \"unconnected-(U1-NC-Pad3)\""));
    }

    #[test]
    fn a_quoted_net_name_with_parentheses_can_be_left_unrouted() {
        let nets = ["unconnected-(U1-NC-Pad3)".to_string()]
            .into_iter()
            .collect();
        let (edited, dropped) = drop_nets_from_dsn(DSN, &nets).unwrap();
        assert_eq!(dropped, ["unconnected-(U1-NC-Pad3)"]);
        assert!(
            edited.contains("(class kicad_default GND /SIG\n"),
            "{edited}"
        );
    }
}

#[cfg(test)]
mod plan_tests {
    use super::*;
    use crate::specctra_session::{SessionTrack, SessionVia, SessionViaPadstack};
    use konnect_ipc::{IpcVector2, IpcVia};

    fn opts(mode: ImportMode, via_drill_mm: Option<f64>) -> ImportOptions {
        ImportOptions {
            mode,
            via_drill_mm,
            skip_unknown_nets: false,
        }
    }

    fn pad(reference: &str, net: &str, x: f64, y: f64) -> (String, IpcPad) {
        (
            reference.to_string(),
            IpcPad {
                uuid: None,
                number: "1".into(),
                x,
                y,
                net: net.into(),
                layers: vec!["F.Cu".into()],
                pad_type: Some("smd".into()),
                rotation_deg: None,
                shape: Some("rectangle".into()),
                size: Some(IpcVector2 { x: 1.0, y: 1.0 }),
                drill: None,
                copper_layers: vec![],
            },
        )
    }

    fn track(uuid: &str, net: &str, from: (f64, f64), to: (f64, f64), locked: bool) -> IpcTrack {
        IpcTrack {
            uuid: uuid.into(),
            locked,
            net_name: net.into(),
            layer: "F.Cu".into(),
            width: 0.25,
            start: IpcVector2 {
                x: from.0,
                y: from.1,
            },
            end: IpcVector2 { x: to.0, y: to.1 },
        }
    }

    fn four_layer_board() -> BoardRouting {
        BoardRouting {
            copper_layers: vec![
                ("F.Cu".into(), Some("Top".into())),
                ("In1.Cu".into(), None),
                ("In2.Cu".into(), None),
                ("B.Cu".into(), None),
            ],
            net_codes: [("A", 1), ("B", 2), ("C", 3)]
                .into_iter()
                .map(|(name, code)| (name.to_string(), code))
                .collect(),
            pads: vec![
                pad("R1", "A", 0.0, 0.0),
                pad("R2", "A", 10.0, 0.0),
                pad("R3", "B", 0.0, 5.0),
                pad("R4", "B", 10.0, 5.0),
                pad("R5", "C", 0.0, 9.0),
                pad("R6", "C", 10.0, 9.0),
            ],
            ..BoardRouting::default()
        }
    }

    fn session_track(net: &str, layer: &str, from: (f64, f64), to: (f64, f64)) -> SessionTrack {
        SessionTrack {
            fixed: false,
            net: net.into(),
            layer: layer.into(),
            width_mm: 0.25,
            x1_mm: from.0,
            y1_mm: from.1,
            x2_mm: to.0,
            y2_mm: to.1,
        }
    }

    fn routes() -> SessionRoutes {
        let mut routes = SessionRoutes {
            tracks: vec![
                session_track("A", "Top", (0.0, 0.0), (10.0, 0.0)),
                session_track("B", "F.Cu", (0.0, 5.0), (5.0, 5.0)),
                session_track("B", "B.Cu", (5.0, 5.0), (10.0, 5.0)),
                session_track("C", "In2.Cu", (0.0, 9.0), (10.0, 9.0)),
            ],
            vias: vec![SessionVia {
                fixed: false,
                net: "B".into(),
                padstack: "Via[0-3]_600:300_um".into(),
                x_mm: 5.0,
                y_mm: 5.0,
            }],
            ..SessionRoutes::default()
        };
        routes.via_padstacks.insert(
            "Via[0-3]_600:300_um".into(),
            SessionViaPadstack {
                layers: vec![
                    "F.Cu".into(),
                    "In1.Cu".into(),
                    "In2.Cu".into(),
                    "B.Cu".into(),
                ],
                diameter_mm: 0.6,
                drill_mm: Some(0.3),
            },
        );
        routes.via_padstacks.insert(
            "Via[1-2]".into(),
            SessionViaPadstack {
                layers: vec!["In1.Cu".into(), "In2.Cu".into()],
                diameter_mm: 0.5,
                drill_mm: None,
            },
        );
        routes
    }

    #[test]
    fn a_session_maps_shown_layer_names_and_via_spans() {
        let plan =
            plan_import(&routes(), &four_layer_board(), opts(ImportMode::Add, None)).unwrap();
        assert_eq!(plan.tracks.len(), 4);
        assert_eq!(
            plan.tracks[0].layer, "F.Cu",
            "the shown name 'Top' maps to F.Cu"
        );
        assert_eq!(plan.vias.len(), 1);
        assert_eq!(plan.vias[0].kind, "through");
        assert_eq!(plan.vias[0].drill_mm, 0.3);
        assert_eq!(plan.nets_routed, 3);
        assert!(plan.nets_not_touching_a_pad.is_empty());
    }

    #[test]
    fn a_buried_via_needs_a_drill_and_spans_only_its_layers() {
        let mut routes = routes();
        routes.vias.push(SessionVia {
            fixed: false,
            net: "C".into(),
            padstack: "Via[1-2]".into(),
            x_mm: 3.0,
            y_mm: 9.0,
        });
        let error = plan_import(&routes, &four_layer_board(), opts(ImportMode::Add, None))
            .unwrap_err()
            .to_string();
        assert!(error.contains("via_drill_mm"), "{error}");

        let plan = plan_import(
            &routes,
            &four_layer_board(),
            opts(ImportMode::Add, Some(0.2)),
        )
        .unwrap();
        let buried = &plan.vias[1];
        assert_eq!(buried.kind, "buried");
        assert_eq!(
            (buried.start_layer.as_str(), buried.end_layer.as_str()),
            ("In1.Cu", "In2.Cu")
        );
    }

    #[test]
    fn unknown_nets_and_layers_refuse_the_whole_import() {
        let mut routes = routes();
        routes
            .tracks
            .push(session_track("GHOST", "F.Cu", (0.0, 0.0), (1.0, 0.0)));
        let error = plan_import(&routes, &four_layer_board(), opts(ImportMode::Add, None))
            .unwrap_err()
            .to_string();
        assert!(error.contains("GHOST"), "{error}");

        let mut routes = self::routes();
        routes
            .tracks
            .push(session_track("A", "In5.Cu", (0.0, 0.0), (1.0, 0.0)));
        let error = plan_import(&routes, &four_layer_board(), opts(ImportMode::Add, None))
            .unwrap_err()
            .to_string();
        assert!(error.contains("In5.Cu"), "{error}");
    }

    #[test]
    fn routing_that_misses_every_pad_is_refused() {
        let mut routes = routes();
        // The same routing with the Y axis not flipped lands nowhere near.
        for track in &mut routes.tracks {
            track.y1_mm = -track.y1_mm - 50.0;
            track.y2_mm = -track.y2_mm - 50.0;
        }
        routes.vias.clear();
        let error = plan_import(&routes, &four_layer_board(), opts(ImportMode::Add, None))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("does not land on this board's pads"),
            "{error}"
        );
    }

    #[test]
    fn routing_already_on_the_board_is_not_created_twice() {
        let mut board = four_layer_board();
        board.tracks = vec![track("t1", "A", (10.0, 0.0), (0.0, 0.0), false)];
        let plan = plan_import(&routes(), &board, opts(ImportMode::Add, None)).unwrap();
        assert_eq!(plan.tracks.len(), 3);
        assert_eq!(plan.already_present, 1);
        assert!(plan.delete_ids.is_empty());
    }

    #[test]
    fn routing_the_session_kept_is_neither_created_nor_removed() {
        let mut board = four_layer_board();
        board.tracks = vec![
            track("kept", "A", (0.0, 0.0), (0.0, 3.0), false),
            track("ripped", "A", (0.0, 3.0), (0.0, 6.0), false),
        ];
        let mut routes = routes();
        let mut kept = session_track("A", "F.Cu", (0.0, 3.0), (0.0, 0.0));
        kept.fixed = true;
        routes.tracks.push(kept);
        let mut stale = session_track("A", "F.Cu", (50.0, 50.0), (51.0, 50.0));
        stale.fixed = true;
        routes.tracks.push(stale);
        let plan = plan_import(&routes, &board, opts(ImportMode::Replace, None)).unwrap();
        assert_eq!(plan.tracks.len(), 4, "only the four new tracks are created");
        assert_eq!(plan.delete_ids, ["ripped"]);
        assert_eq!(plan.already_present, 1);
    }

    /// A session that only extends each net's existing routing, ending on
    /// tracks and vias rather than pads, as a session from a DSN whose wiring
    /// was stripped or protected looks.
    fn board_with_stubs() -> (BoardRouting, SessionRoutes) {
        let mut board = four_layer_board();
        board.tracks = vec![
            track("a-stub", "A", (0.0, 0.0), (3.0, 0.0), false),
            track("b-stub", "B", (0.0, 5.0), (3.0, 5.0), false),
        ];
        board.vias = vec![IpcVia {
            uuid: "c-via".into(),
            net_name: "C".into(),
            position: IpcVector2 { x: 4.0, y: 9.0 },
            drill: Some(0.3),
            diameter: Some(0.6),
            via_type: "through".into(),
            start_layer: "F.Cu".into(),
            end_layer: "B.Cu".into(),
            locked: false,
        }];
        let routes = SessionRoutes {
            tracks: vec![
                session_track("A", "F.Cu", (3.0, 0.0), (3.0, 2.0)),
                session_track("B", "F.Cu", (1.5, 5.0), (1.5, 7.0)),
                session_track("C", "In2.Cu", (4.0, 9.0), (6.0, 9.0)),
            ],
            ..SessionRoutes::default()
        };
        (board, routes)
    }

    #[test]
    fn routing_that_ends_on_the_nets_existing_tracks_and_vias_is_accepted() {
        let (board, routes) = board_with_stubs();
        let plan = plan_import(&routes, &board, opts(ImportMode::Add, None)).unwrap();
        assert_eq!(plan.tracks.len(), 3);
        assert!(
            plan.nets_not_touching_a_pad.is_empty(),
            "{:?}",
            plan.nets_not_touching_a_pad
        );
        assert!(plan.nets_landing_on_other_nets.is_empty());

        // The same session moved off the stubs lands on nothing.
        let mut lost = routes.clone();
        for track in &mut lost.tracks {
            track.x1_mm += 40.0;
            track.x2_mm += 40.0;
        }
        let error = plan_import(&lost, &board, opts(ImportMode::Add, None))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("does not land on this board's pads"),
            "{error}"
        );
    }

    #[test]
    fn routing_that_ends_on_another_nets_copper_is_refused_or_named() {
        let (board, mut routes) = board_with_stubs();
        // Each net reaches its own copper and runs on into the next net's pad.
        routes.tracks = vec![
            session_track("A", "F.Cu", (3.0, 0.0), (0.0, 5.0)),
            session_track("B", "F.Cu", (3.0, 5.0), (10.0, 9.0)),
            session_track("C", "F.Cu", (0.0, 9.0), (10.0, 0.0)),
        ];
        let error = plan_import(&routes, &board, opts(ImportMode::Add, None))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("inside another net's pads or routing"),
            "{error}"
        );

        // One of three: imported, and named.
        routes.tracks[1] = session_track("B", "F.Cu", (3.0, 5.0), (3.0, 7.0));
        routes.tracks[2] = session_track("C", "F.Cu", (0.0, 9.0), (2.0, 9.0));
        let plan = plan_import(&routes, &board, opts(ImportMode::Add, None)).unwrap();
        assert_eq!(plan.nets_landing_on_other_nets, ["A"]);
    }

    #[test]
    fn landing_on_another_nets_track_counts_only_when_that_track_stays() {
        let (mut board, mut routes) = board_with_stubs();
        // Net B's old stub runs where net A's new wire ends.
        board
            .tracks
            .push(track("b-old", "B", (3.0, 2.0), (6.0, 2.0), false));
        routes
            .tracks
            .push(session_track("B", "F.Cu", (0.0, 5.0), (10.0, 5.0)));
        let plan = plan_import(&routes, &board, opts(ImportMode::Add, None)).unwrap();
        assert_eq!(
            plan.nets_landing_on_other_nets,
            ["A"],
            "in add mode the old track stays"
        );
        let plan = plan_import(&routes, &board, opts(ImportMode::Replace, None)).unwrap();
        assert!(
            plan.nets_landing_on_other_nets.is_empty(),
            "a replace removes B's old track first"
        );
    }

    #[test]
    fn a_wire_end_beside_a_round_pad_is_not_taken_for_a_short() {
        let (_, mut pad) = pad("R9", "B", 0.0, 0.0);
        pad.shape = Some("circle".into());
        pad.size = Some(IpcVector2 { x: 1.7, y: 1.7 });
        let copper = PadCopper::from_ipc("R9", &pad);
        // In the corner of the pad's bounding square, outside the circle.
        assert!(!pad_contains(
            &copper,
            Some("circle"),
            (0.8, 0.8),
            Some("F.Cu")
        ));
        assert!(pad_contains(
            &copper,
            Some("circle"),
            (0.5, 0.0),
            Some("F.Cu")
        ));
        assert!(
            !pad_contains(&copper, Some("circle"), (0.5, 0.0), Some("B.Cu")),
            "SMD: front only"
        );
        let (_, square) = self::pad("R8", "B", 0.0, 0.0);
        let copper = PadCopper::from_ipc("R8", &square);
        assert!(pad_contains(
            &copper,
            Some("rectangle"),
            (0.45, 0.45),
            Some("F.Cu")
        ));
        assert!(
            !pad_contains(&copper, Some("rectangle"), (0.5, 0.45), Some("F.Cu")),
            "the edge is not inside"
        );
    }

    #[test]
    fn nets_and_exclude_nets_choose_what_is_imported() {
        let mut chosen = routes();
        let missing = select_session_nets(
            &mut chosen,
            &["B".to_string(), "GHOST".to_string()].into_iter().collect(),
            &BTreeSet::new(),
        );
        assert_eq!(missing, ["GHOST"]);
        assert!(chosen.tracks.iter().all(|track| track.net == "B"));
        assert_eq!(chosen.tracks.len(), 2);
        assert_eq!(chosen.vias.len(), 1);

        let mut rest = routes();
        select_session_nets(
            &mut rest,
            &BTreeSet::new(),
            &["B".to_string()].into_iter().collect(),
        );
        assert!(rest.tracks.iter().all(|track| track.net != "B"));
        assert!(rest.vias.is_empty());

        // A replace of the chosen nets removes only their old routing.
        let mut board = four_layer_board();
        board.tracks = vec![
            track("old-a", "A", (0.0, 0.0), (0.0, 3.0), false),
            track("old-b", "B", (0.0, 5.0), (0.0, 7.0), false),
        ];
        let mut only_a = routes();
        select_session_nets(
            &mut only_a,
            &["A".to_string()].into_iter().collect(),
            &BTreeSet::new(),
        );
        let plan = plan_import(&only_a, &board, opts(ImportMode::Replace, None)).unwrap();
        assert_eq!(plan.delete_ids, ["old-a"]);
        assert_eq!(plan.nets_routed, 1);
    }

    #[test]
    fn replace_removes_unlocked_routing_of_routed_nets_only() {
        let mut board = four_layer_board();
        board.tracks = vec![
            track("same", "A", (0.0, 0.0), (10.0, 0.0), false),
            track("old-a", "A", (0.0, 0.0), (0.0, 3.0), false),
            track("locked-b", "B", (0.0, 5.0), (0.0, 7.0), true),
            track("other-net", "D", (0.0, 20.0), (5.0, 20.0), false),
        ];
        board.net_codes.insert("D".into(), 4);
        let plan = plan_import(&routes(), &board, opts(ImportMode::Replace, None)).unwrap();
        assert_eq!(plan.delete_ids, ["old-a"]);
        assert_eq!(plan.locked_kept, 1);
        assert_eq!(plan.already_present, 1);
    }
}
