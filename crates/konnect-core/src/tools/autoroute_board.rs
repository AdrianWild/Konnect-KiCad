//! `autoroute_board`: route a whole board with KiCadRoutingTools.
//!
//! KiCadRoutingTools (KRT) is an open-source router — Python with a Rust A*
//! core — installed separately. This tool never lets it near the user's files:
//! the board text and copies of the project's `.kicad_pro` / `.kicad_dru` go
//! into a private temporary folder (KRT rewrites a project file's DRC settings
//! to match what it routed, which would hide its own errors). There it fans
//! out the fine-pitch parts, routes once per net ordering in parallel, scores
//! every result with KiCad's own DRC, and keeps the best. Only the new tracks
//! and vias come back: as one commit on the live board, or as one conditional
//! write of the saved file when KiCad does not hold the board.

use crate::mcp::{error::ToolErrorKind, protocol::CallToolResult};
use crate::specctra_session::{SessionRoutes, SessionTrack, SessionVia, SessionViaPadstack};
use crate::tool;
use crate::tools::autoroute::{
    apply_plan, copper_in_stack_order, plan_import, BoardRouting, ImportMode, ImportOptions,
};
use crate::tools::board_source::{read_board, BoardRead, BoardSource};
use crate::tools::pcb_board::{attempt_ipc_write_in, BoardWrite};
use crate::tools::{with_board_ipc_classified, BoardAccess, ToolContext, ToolDef};
use konnect_sexp::board::{Track, Via};
use konnect_sexp::{parse_sexp, SexpNode};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The net orderings KRT offers; each gives a different result.
const ORDERINGS: [&str; 3] = ["mps", "inside_out", "original"];
/// Routing grid when the caller gives none. Fine-pitch escapes need it.
const DEFAULT_GRID_MM: f64 = 0.05;
/// Overall time budget when the caller gives none.
const DEFAULT_TIME_LIMIT_SECONDS: u64 = 600;
/// Longest time budget a caller may ask for.
const MAX_TIME_LIMIT_SECONDS: u64 = 3600;
/// Two coordinates closer than this are the same point. KRT writes 1 nm.
const SAME_POINT_MM: f64 = 0.001;
/// A part is fine-pitch when its pads are this close or closer.
const FINE_PITCH_MAX_MM: f64 = 0.5;
/// A fine-pitch part needs at least this many pads to be worth a fan-out.
const ESCAPE_MIN_PADS: usize = 16;
/// An inner layer whose single net's zones cover at least this share of the
/// board is a plane, not a routing layer.
const PLANE_COVERAGE: f64 = 0.5;
/// How many remaining connections or new errors a reply lists in full.
const LISTED_LIMIT: usize = 50;
/// Lines of a failing run's log quoted in the reply.
const LOG_TAIL_LINES: usize = 12;

/// Where to get KRT, shown whenever it cannot be found.
const INSTALL_HELP: &str = "Install KiCadRoutingTools: `git clone \
     https://github.com/drandyhaas/KiCadRoutingTools.git`, then in that folder `python3 -m venv \
     venv`, `venv/bin/pip install -r requirements.txt` and `venv/bin/python build_router.py`. \
     Pass its folder as router_dir (or set KONNECT_KRT_DIR) and, if its Python is not \
     venv/bin/python inside it, pass python (or set KONNECT_KRT_PYTHON)";

/// Tools defined in this module, registered by the toolset that owns them.
pub(crate) fn tools() -> Vec<ToolDef> {
    vec![tool!(
        "autoroute_board",
        "Route a whole board with KiCadRoutingTools (an open-source router, installed \
         separately: router_dir / python, or KONNECT_KRT_DIR / KONNECT_KRT_PYTHON). Works on a \
         private copy — the user's project files are never touched: fans out the fine-pitch \
         QFN/QFP/DFN parts first, then routes once per net ordering in parallel, scores each \
         result with KiCad's DRC (unconnected items on the routed nets, then DRC errors the \
         routing added, then vias) and keeps the best. Only the new tracks and vias come back: \
         one undo step on the live board, or one conditional write of the saved file when KiCad \
         does not hold it. Nets with copper pours are left out by default (use \
         fanout_plane_pads for them), and so are inner layers that are mostly one net's plane. \
         Sizes default to the board's Default net class; values below the board's DRC minimums \
         are refused. Takes tens of seconds to minutes; run with dry_run first to compare the \
         orderings, then refill zones and run_drc after applying.",
        json!({
            "type": "object",
            "properties": {
                "board": { "type": "string", "description": "Path to the .kicad_pcb file; the live board is used when KiCad has it open" },
                "nets": { "type": "array", "items": { "type": "string", "minLength": 1 }, "description": "Net names or patterns (* and ?; '!NAME' leaves a net out), e.g. ['*', '!GND']. Default: every net except those with a copper pour" },
                "layers": { "type": "array", "items": { "type": "string", "minLength": 1 }, "description": "Copper layers to route on, e.g. ['F.Cu', 'In2.Cu', 'B.Cu']. Default: every copper layer except inner layers that are mostly a single net's plane (or marked 'power')" },
                "track_width_mm": { "type": "number", "exclusiveMinimum": 0, "description": "Default: the Default net class's track width" },
                "clearance_mm": { "type": "number", "exclusiveMinimum": 0, "description": "Default: the Default net class's clearance" },
                "via_size_mm": { "type": "number", "exclusiveMinimum": 0, "description": "Default: the Default net class's via diameter" },
                "via_drill_mm": { "type": "number", "exclusiveMinimum": 0, "description": "Default: the Default net class's via drill" },
                "grid_mm": { "type": "number", "exclusiveMinimum": 0, "default": DEFAULT_GRID_MM, "description": "Routing grid; 0.05 lets 0.4 mm pitch parts escape" },
                "edge_clearance_mm": { "type": "number", "exclusiveMinimum": 0, "description": "Copper to board edge. Default: the board's minimum edge clearance, else clearance_mm" },
                "escape_parts": { "type": "array", "items": { "type": "string", "minLength": 1 }, "description": "References to fan out before routing, e.g. ['U3', 'U4']. Default: fine-pitch QFN/QFP/DFN parts (pitch <= 0.5 mm, >= 16 pads). [] skips the fan-out" },
                "orderings": { "type": "array", "items": { "type": "string", "enum": ORDERINGS }, "minItems": 1, "description": "Net orderings to try, one router process each, in parallel. Default: all three" },
                "time_limit_seconds": { "type": "integer", "minimum": 10, "maximum": MAX_TIME_LIMIT_SECONDS, "default": DEFAULT_TIME_LIMIT_SECONDS, "description": "Budget for fan-out and routing; a router still running then is stopped" },
                "dry_run": { "type": "boolean", "default": false, "description": "Route and compare, but change nothing" },
                "router_dir": { "type": "string", "description": "KiCadRoutingTools folder (holds route.py). Default: KONNECT_KRT_DIR" },
                "python": { "type": "string", "description": "Python with KRT's requirements. Default: KONNECT_KRT_PYTHON, else venv/bin/python in router_dir, else python3" }
            },
            "required": ["board"]
        }),
        |args, ctx| async move { handle_autoroute_board(args, ctx).await }
    )
    .with_board_access(BoardAccess::LivePreferredWithFallback)]
}

// ─── Arguments ──────────────────────────────────────────────────────────────

/// An invalid-argument refusal naming the field.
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

/// What the caller asked for, checked but not yet resolved against the board.
#[derive(Debug, Clone)]
struct Request {
    board: PathBuf,
    nets: Option<Vec<String>>,
    layers: Option<Vec<String>>,
    track_width_mm: Option<f64>,
    clearance_mm: Option<f64>,
    via_size_mm: Option<f64>,
    via_drill_mm: Option<f64>,
    grid_mm: f64,
    edge_clearance_mm: Option<f64>,
    escape_parts: Option<Vec<String>>,
    orderings: Vec<String>,
    time_limit: Duration,
    dry_run: bool,
    router_dir: Option<PathBuf>,
    python: Option<PathBuf>,
}

/// A positive length in millimetres, or `None` when absent.
fn optional_mm(args: &Value, field: &str) -> Result<Option<f64>, CallToolResult> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => match value.as_f64() {
            Some(mm) if mm.is_finite() && mm > 0.0 => Ok(Some(mm)),
            _ => Err(invalid(field, "must be a positive number of millimetres")),
        },
    }
}

/// A list of non-empty strings, or `None` when absent.
fn optional_strings(args: &Value, field: &str) -> Result<Option<Vec<String>>, CallToolResult> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(values)) => values
            .iter()
            .map(|value| match value.as_str() {
                Some(text) if !text.trim().is_empty() => Ok(text.to_string()),
                _ => Err(invalid(field, "must be a list of non-empty strings")),
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(_) => Err(invalid(field, "must be a list of strings")),
    }
}

/// A path argument, or `None` when absent or empty.
fn optional_path(args: &Value, field: &str) -> Result<Option<PathBuf>, CallToolResult> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.trim().is_empty() => Ok(None),
        Some(Value::String(text)) => Ok(Some(PathBuf::from(text))),
        Some(_) => Err(invalid(field, "must be a path")),
    }
}

/// Check the arguments; nothing here looks at the board.
fn parse_request(args: &Value) -> Result<Request, CallToolResult> {
    let board = match args["board"].as_str() {
        Some(path) if !path.trim().is_empty() => PathBuf::from(path),
        _ => return Err(invalid("board", "give the path of the .kicad_pcb file")),
    };
    let nets = optional_strings(args, "nets")?;
    if let Some(patterns) = &nets {
        if patterns.is_empty() {
            return Err(invalid(
                "nets",
                "name at least one net or pattern, or leave it out",
            ));
        }
        // KRT reads its arguments with argparse: a leading '-' is an option.
        if let Some(pattern) = patterns.iter().find(|pattern| pattern.starts_with('-')) {
            return Err(invalid(
                "nets",
                format!("'{pattern}' starts with '-', which the router reads as an option"),
            ));
        }
    }
    let layers = optional_strings(args, "layers")?;
    if layers.as_ref().is_some_and(Vec::is_empty) {
        return Err(invalid(
            "layers",
            "name at least one copper layer, or leave it out",
        ));
    }
    let grid_mm = optional_mm(args, "grid_mm")?.unwrap_or(DEFAULT_GRID_MM);
    if grid_mm > 1.0 {
        return Err(invalid("grid_mm", "must be at most 1 mm"));
    }
    let orderings = match optional_strings(args, "orderings")? {
        None => ORDERINGS.iter().map(|o| o.to_string()).collect(),
        Some(list) => {
            let mut unique = Vec::new();
            for ordering in list {
                if !ORDERINGS.contains(&ordering.as_str()) {
                    return Err(invalid(
                        "orderings",
                        format!("'{ordering}' is not one of {}", ORDERINGS.join(", ")),
                    ));
                }
                if !unique.contains(&ordering) {
                    unique.push(ordering);
                }
            }
            if unique.is_empty() {
                return Err(invalid("orderings", "name at least one ordering"));
            }
            unique
        }
    };
    let time_limit = match args.get("time_limit_seconds") {
        None | Some(Value::Null) => DEFAULT_TIME_LIMIT_SECONDS,
        Some(value) => match value.as_u64() {
            Some(seconds) if (10..=MAX_TIME_LIMIT_SECONDS).contains(&seconds) => seconds,
            _ => {
                return Err(invalid(
                    "time_limit_seconds",
                    format!("must be a whole number from 10 to {MAX_TIME_LIMIT_SECONDS}"),
                ))
            }
        },
    };
    Ok(Request {
        board,
        nets,
        layers,
        track_width_mm: optional_mm(args, "track_width_mm")?,
        clearance_mm: optional_mm(args, "clearance_mm")?,
        via_size_mm: optional_mm(args, "via_size_mm")?,
        via_drill_mm: optional_mm(args, "via_drill_mm")?,
        grid_mm,
        edge_clearance_mm: optional_mm(args, "edge_clearance_mm")?,
        escape_parts: optional_strings(args, "escape_parts")?,
        orderings,
        time_limit: Duration::from_secs(time_limit),
        dry_run: args["dry_run"].as_bool().unwrap_or(false),
        router_dir: optional_path(args, "router_dir")?,
        python: optional_path(args, "python")?,
    })
}

// ─── Design rules ───────────────────────────────────────────────────────────

/// The board's DRC floors; `None` where it sets none.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct Minimums {
    track_width: Option<f64>,
    clearance: Option<f64>,
    via_diameter: Option<f64>,
    via_drill: Option<f64>,
    annular_width: Option<f64>,
    edge_clearance: Option<f64>,
    /// Drill edge to drill edge.
    hole_to_hole: Option<f64>,
}

/// The Default net class's sizes, as the project file states them.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct NetclassSizes {
    track_width: Option<f64>,
    clearance: Option<f64>,
    via_diameter: Option<f64>,
    via_drill: Option<f64>,
}

/// What the project's rule files say about routing sizes.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct BoardRules {
    default_class: NetclassSizes,
    minimums: Minimums,
}

/// Read the Default net class and the DRC floors.
///
/// A floor comes from the last unconditional `.kicad_dru` rule that sets it
/// (custom rules take precedence over Board Setup in KiCad's DRC), else from
/// the `.kicad_pro` constraints. A zero in the project file means "no floor".
fn board_rules(pro: Option<&str>, dru: Option<&str>) -> BoardRules {
    let mut rules = BoardRules::default();
    let positive = |value: &Value| value.as_f64().filter(|v| v.is_finite() && *v > 0.0);
    if let Some(project) = pro.and_then(|text| serde_json::from_str::<Value>(text).ok()) {
        let floors = &project["board"]["design_settings"]["rules"];
        rules.minimums = Minimums {
            track_width: positive(&floors["min_track_width"]),
            clearance: positive(&floors["min_clearance"]),
            via_diameter: positive(&floors["min_via_diameter"]),
            via_drill: positive(&floors["min_through_hole_diameter"]),
            annular_width: positive(&floors["min_via_annular_width"]),
            edge_clearance: positive(&floors["min_copper_edge_clearance"]),
            hole_to_hole: positive(&floors["min_hole_to_hole"]),
        };
        if let Some(class) = project["net_settings"]["classes"]
            .as_array()
            .and_then(|classes| classes.iter().find(|class| class["name"] == "Default"))
        {
            rules.default_class = NetclassSizes {
                track_width: positive(&class["track_width"]),
                clearance: positive(&class["clearance"]),
                via_diameter: positive(&class["via_diameter"]),
                via_drill: positive(&class["via_drill"]),
            };
        }
    }
    for (constraint, value) in dru.map(unconditional_dru_minimums).unwrap_or_default() {
        let floor = match constraint.as_str() {
            "track_width" => &mut rules.minimums.track_width,
            "clearance" => &mut rules.minimums.clearance,
            "via_diameter" => &mut rules.minimums.via_diameter,
            "hole_size" => &mut rules.minimums.via_drill,
            "annular_width" => &mut rules.minimums.annular_width,
            "edge_clearance" => &mut rules.minimums.edge_clearance,
            "hole_to_hole" => &mut rules.minimums.hole_to_hole,
            _ => continue,
        };
        *floor = Some(value);
    }
    rules
}

/// `(constraint, min)` of every rule with no condition and no layer, in file
/// order, so a later rule overrides an earlier one when folded.
fn unconditional_dru_minimums(text: &str) -> Vec<(String, f64)> {
    // Comments start with '#'; the file is a sequence of top-level lists.
    let body = text
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    let Ok(tree) = parse_sexp(&format!("(dru\n{body}\n)")) else {
        return Vec::new();
    };
    let mut minimums = Vec::new();
    for rule in tree.find_all("rule") {
        if rule.find("condition").is_some() || rule.find("layer").is_some() {
            continue;
        }
        for constraint in rule.find_all("constraint") {
            let Some(kind) = constraint.get(1).and_then(SexpNode::as_str) else {
                continue;
            };
            let Some(min) = constraint
                .find("min")
                .and_then(|min| min.get(1))
                .and_then(SexpNode::as_str)
                .and_then(dru_length_mm)
            else {
                continue;
            };
            minimums.push((kind.to_string(), min));
        }
    }
    minimums
}

/// A rule-language length such as `0.1mm`, `4mil` or `100um`, in mm.
fn dru_length_mm(text: &str) -> Option<f64> {
    let text = text.trim();
    let (number, scale) = if let Some(n) = text.strip_suffix("mm") {
        (n, 1.0)
    } else if let Some(n) = text.strip_suffix("mil") {
        (n, 0.0254)
    } else if let Some(n) = text.strip_suffix("um") {
        (n, 0.001)
    } else if let Some(n) = text.strip_suffix("in") {
        (n, 25.4)
    } else {
        (text, 1.0)
    };
    number
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .map(|v| v * scale)
}

/// The sizes the router uses.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
struct RouteSettings {
    track_width_mm: f64,
    clearance_mm: f64,
    via_size_mm: f64,
    via_drill_mm: f64,
    grid_mm: f64,
    edge_clearance_mm: f64,
}

/// Fill in the sizes from the Default net class and refuse any below the
/// board's DRC floors: routing that DRC rejects wholesale helps nobody.
fn resolve_settings(
    request: &Request,
    rules: &BoardRules,
) -> Result<RouteSettings, CallToolResult> {
    let size = |field: &str, given: Option<f64>, class: Option<f64>| {
        given.or(class).ok_or_else(|| {
            invalid(
                field,
                "the project has no Default net class value for it (no .kicad_pro beside the \
                 board?); pass it",
            )
        })
    };
    let class = rules.default_class;
    let track_width_mm = size("track_width_mm", request.track_width_mm, class.track_width)?;
    let clearance_mm = size("clearance_mm", request.clearance_mm, class.clearance)?;
    let via_size_mm = size("via_size_mm", request.via_size_mm, class.via_diameter)?;
    let via_drill_mm = size("via_drill_mm", request.via_drill_mm, class.via_drill)?;
    let floors = rules.minimums;
    let edge_clearance_mm = request
        .edge_clearance_mm
        .or(floors.edge_clearance)
        .unwrap_or(clearance_mm);

    let below = |field: &str, value: f64, floor: Option<f64>, what: &str| match floor {
        Some(floor) if value + 1e-9 < floor => Err(invalid(
            field,
            format!("{value} mm is below the board's minimum {what} of {floor} mm"),
        )),
        _ => Ok(()),
    };
    below(
        "track_width_mm",
        track_width_mm,
        floors.track_width,
        "track width",
    )?;
    below("clearance_mm", clearance_mm, floors.clearance, "clearance")?;
    below(
        "via_size_mm",
        via_size_mm,
        floors.via_diameter,
        "via diameter",
    )?;
    below("via_drill_mm", via_drill_mm, floors.via_drill, "hole size")?;
    below(
        "edge_clearance_mm",
        edge_clearance_mm,
        floors.edge_clearance,
        "copper-to-edge clearance",
    )?;
    if via_drill_mm >= via_size_mm {
        return Err(invalid("via_drill_mm", "must be smaller than via_size_mm"));
    }
    below(
        "via_size_mm",
        (via_size_mm - via_drill_mm) / 2.0,
        floors.annular_width,
        "via annular width (half of size minus drill)",
    )?;
    Ok(RouteSettings {
        track_width_mm,
        clearance_mm,
        via_size_mm,
        via_drill_mm,
        grid_mm: request.grid_mm,
        edge_clearance_mm,
    })
}

/// KRT's fab floor, pinned to the board's own DRC minimums (or the chosen
/// sizes where the board sets none). KRT otherwise shrinks a last-resort via
/// to its "advanced" fab tier (0.25/0.15 mm), below what the board allows.
/// An override file also turns that escalation off.
fn fab_floors(settings: &RouteSettings, floors: &Minimums) -> Vec<(&'static str, f64)> {
    let mut lines = vec![
        (
            "via_diameter",
            floors.via_diameter.unwrap_or(settings.via_size_mm),
        ),
        (
            "via_drill",
            floors.via_drill.unwrap_or(settings.via_drill_mm),
        ),
        (
            "track_width",
            floors.track_width.unwrap_or(settings.track_width_mm),
        ),
        (
            "clearance",
            floors.clearance.unwrap_or(settings.clearance_mm),
        ),
    ];
    if let Some(hole_to_hole) = floors.hole_to_hole {
        lines.push(("hole_to_hole", hole_to_hole));
    }
    lines
}

/// The `--fab-overrides` file text.
fn fab_overrides_text(floors: &[(&str, f64)]) -> String {
    floors
        .iter()
        .map(|(key, value)| format!("{key} = {value}\n"))
        .collect()
}

// ─── Board analysis (pure) ──────────────────────────────────────────────────

/// A part worth fanning out before routing.
#[derive(Debug, Clone, PartialEq, Serialize)]
struct FinePitchPart {
    reference: String,
    footprint: String,
    pitch_mm: f64,
    pads: usize,
}

/// What the tool needs to know about the board before routing.
#[derive(Debug, Default)]
struct BoardFacts {
    /// Every real net, without KiCad's `unconnected-…` pin nets.
    nets: BTreeSet<String>,
    /// Nets with a copper pour; left to the planes by default.
    pour_nets: BTreeSet<String>,
    /// Copper layers, top to bottom.
    copper_layers: Vec<String>,
    /// Inner layers that are a plane rather than a routing layer.
    plane_layers: BTreeSet<String>,
    references: BTreeSet<String>,
    fine_pitch_parts: Vec<FinePitchPart>,
}

/// Position of a copper layer in the stack: F.Cu, In1.Cu … InN.Cu, B.Cu.
fn stack_position(name: &str) -> Option<u32> {
    match name {
        "F.Cu" => Some(0),
        "B.Cu" => Some(u32::MAX),
        _ => name
            .strip_prefix("In")
            .and_then(|rest| rest.strip_suffix(".Cu"))
            .and_then(|number| number.parse().ok()),
    }
}

/// Area of a closed polygon (shoelace).
fn polygon_area(points: &[(f64, f64)]) -> f64 {
    let n = points.len();
    (0..n)
        .map(|i| {
            let (a, b) = (points[i], points[(i + 1) % n]);
            a.0 * b.1 - b.0 * a.1
        })
        .sum::<f64>()
        .abs()
        / 2.0
}

/// A footprint's reference, from its property or legacy `fp_text`.
fn footprint_reference(footprint: &SexpNode) -> Option<String> {
    footprint
        .find_all("property")
        .into_iter()
        .find(|property| property.get(1).and_then(SexpNode::as_str) == Some("Reference"))
        .or_else(|| {
            footprint
                .find_all("fp_text")
                .into_iter()
                .find(|text| text.get(1).and_then(SexpNode::as_str) == Some("reference"))
        })
        .and_then(|node| node.get(2))
        .and_then(SexpNode::as_str)
        .map(str::to_string)
}

fn board_facts(tree: &SexpNode) -> BoardFacts {
    let mut facts = BoardFacts {
        nets: konnect_sexp::net::collect_net_keys(tree)
            .into_iter()
            .filter(|net| !net.is_empty() && !net.to_ascii_lowercase().starts_with("unconnected-"))
            .collect(),
        ..BoardFacts::default()
    };
    let stack = konnect_sexp::layers::layers(tree);
    let mut copper = stack
        .iter()
        .filter_map(|layer| Some((stack_position(&layer.name)?, layer)))
        .collect::<Vec<_>>();
    copper.sort_by_key(|(position, _)| *position);
    facts.copper_layers = copper.iter().map(|(_, layer)| layer.name.clone()).collect();

    let zones = konnect_sexp::board::zones(tree).items;
    for zone in &zones {
        if let Some(net) = &zone.net {
            facts.pour_nets.insert(net.clone());
        }
    }
    // An inner layer is a plane when the user marked it 'power', or when one
    // net's pours cover most of the board there.
    let board_area = konnect_sexp::board::board_outline_bbox(tree)
        .map(|(x0, y0, x1, y1)| (x1 - x0) * (y1 - y0))
        .filter(|area| *area > 0.0);
    for (_, layer) in &copper {
        if layer.name == "F.Cu" || layer.name == "B.Cu" {
            continue;
        }
        let mut per_net: BTreeMap<&str, f64> = BTreeMap::new();
        for zone in &zones {
            if let Some(net) = &zone.net {
                if zone.layers.iter().any(|name| name == &layer.name) {
                    *per_net.entry(net).or_default() += polygon_area(&zone.points);
                }
            }
        }
        let covered = board_area.is_some_and(|area| {
            per_net
                .values()
                .any(|covered| *covered >= PLANE_COVERAGE * area)
        });
        if layer.kind == "power" || covered {
            facts.plane_layers.insert(layer.name.clone());
        }
    }

    for footprint in konnect_sexp::board::footprints(tree) {
        if let Some(reference) = footprint_reference(footprint) {
            if let Some(part) = fine_pitch_part(footprint, &reference) {
                facts.fine_pitch_parts.push(part);
            }
            facts.references.insert(reference);
        }
    }
    facts
}

/// The footprint as a fine-pitch QFN/QFP/DFN, or `None`.
///
/// Geometry decides: copper pads in rows on all four sides of the package
/// (QFN/QFP), or on two opposite sides when the footprint name says
/// DFN/SON — two rows alone also describe a connector, which must not be
/// fanned out. Pitch is the closest spacing within a row.
fn fine_pitch_part(footprint: &SexpNode, reference: &str) -> Option<FinePitchPart> {
    let name = footprint.get(1).and_then(SexpNode::as_str).unwrap_or("");
    let mut centres = Vec::new();
    let mut numbers = BTreeSet::new();
    for pad in footprint.find_all("pad") {
        let number = pad.get(1).and_then(SexpNode::as_str).unwrap_or("");
        let on_copper = pad
            .find("layers")
            .and_then(SexpNode::children)
            .is_some_and(|layers| {
                layers
                    .iter()
                    .filter_map(SexpNode::as_str)
                    .any(|layer| layer.ends_with(".Cu"))
            });
        // Unnumbered pads are paste apertures or mechanical.
        if number.is_empty() || !on_copper {
            continue;
        }
        let at = pad.find("at")?;
        centres.push((at.get_f64(1)?, at.get_f64(2)?));
        numbers.insert(number.to_string());
    }
    if numbers.len() < ESCAPE_MIN_PADS {
        return None;
    }
    let (min_x, max_x, min_y, max_y) = centres.iter().fold(
        (f64::MAX, f64::MIN, f64::MAX, f64::MIN),
        |(a, b, c, d), &(x, y)| (a.min(x), b.max(x), c.min(y), d.max(y)),
    );
    const ROW: f64 = 0.05;
    // Each side: the coordinates along that side of the pads in its row.
    let side = |on_side: &dyn Fn(&(f64, f64)) -> bool, along: &dyn Fn(&(f64, f64)) -> f64| {
        let mut row = centres
            .iter()
            .filter(|c| on_side(c))
            .map(along)
            .collect::<Vec<_>>();
        row.sort_by(f64::total_cmp);
        row
    };
    let sides = [
        side(&|c| (c.0 - min_x).abs() < ROW, &|c| c.1),
        side(&|c| (c.0 - max_x).abs() < ROW, &|c| c.1),
        side(&|c| (c.1 - min_y).abs() < ROW, &|c| c.0),
        side(&|c| (c.1 - max_y).abs() < ROW, &|c| c.0),
    ];
    let full = |row: &Vec<f64>| row.len() >= 3;
    let four_sided = sides.iter().all(full);
    let upper = name.rsplit(':').next().unwrap_or(name).to_ascii_uppercase();
    let named_two_sided = ["DFN", "SON"].iter().any(|kind| upper.contains(kind))
        && ((full(&sides[0]) && full(&sides[1])) || (full(&sides[2]) && full(&sides[3])));
    if !four_sided && !named_two_sided {
        return None;
    }
    let pitch = sides
        .iter()
        .filter(|row| full(row))
        .flat_map(|row| row.windows(2).map(|pair| pair[1] - pair[0]))
        .filter(|gap| *gap > 0.01)
        .fold(f64::MAX, f64::min);
    (pitch <= FINE_PITCH_MAX_MM + 1e-6).then(|| FinePitchPart {
        reference: reference.to_string(),
        footprint: name.to_string(),
        pitch_mm: (pitch * 1000.0).round() / 1000.0,
        pads: numbers.len(),
    })
}

/// fnmatch-style match with `*` and `?`, as KRT matches net patterns.
fn glob_match(pattern: &str, text: &str) -> bool {
    let (p, t) = (
        pattern.chars().collect::<Vec<_>>(),
        text.chars().collect::<Vec<_>>(),
    );
    let (mut pi, mut ti) = (0, 0);
    // Where the last '*' was, and the text position it is matched up to.
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((star_p, star_t)) = star {
            pi = star_p + 1;
            ti = star_t + 1;
            star = Some((star_p, star_t + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

/// The nets the patterns select, the way KRT expands them: in order, `!X`
/// removes (unless `!X` is itself a net name), `\!X` is a literal `!X`.
fn expand_net_patterns(patterns: &[String], nets: &BTreeSet<String>) -> BTreeSet<String> {
    let mut selected = BTreeSet::new();
    for raw in patterns {
        let (pattern, exclude) = if let Some(literal) = raw.strip_prefix('\\') {
            (literal, false)
        } else if raw.starts_with('!') && !nets.contains(raw) {
            (&raw[1..], true)
        } else {
            (raw.as_str(), false)
        };
        let matching = nets
            .iter()
            .filter(|net| glob_match(pattern, net))
            .cloned()
            .collect::<Vec<_>>();
        for net in matching {
            if exclude {
                selected.remove(&net);
            } else {
                selected.insert(net);
            }
        }
    }
    selected
}

/// The default patterns: every net but the poured ones.
fn default_net_patterns(facts: &BoardFacts) -> Vec<String> {
    std::iter::once("*".to_string())
        .chain(facts.pour_nets.iter().map(|net| format!("!{net}")))
        .collect()
}

// ─── The router install ─────────────────────────────────────────────────────

/// Where KRT and the Python that runs it are.
#[derive(Debug, Clone, PartialEq)]
struct RouterInstall {
    dir: PathBuf,
    python: PathBuf,
}

/// Find KRT from the arguments, then the environment; `Err` says what is
/// missing, with install instructions.
fn locate_router(
    dir: Option<&Path>,
    python: Option<&Path>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<RouterInstall, String> {
    let from_env = |name: &str| {
        env(name)
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
    };
    let Some(dir) = dir
        .map(Path::to_path_buf)
        .or_else(|| from_env("KONNECT_KRT_DIR"))
    else {
        return Err(format!(
            "KiCadRoutingTools is not configured (no router_dir, no KONNECT_KRT_DIR). {INSTALL_HELP}"
        ));
    };
    for script in ["route.py", "qfn_fanout.py"] {
        if !dir.join(script).is_file() {
            return Err(format!(
                "{} has no {script}, so it is not a KiCadRoutingTools folder. {INSTALL_HELP}",
                dir.display()
            ));
        }
    }
    // The Rust core is a Python extension module built into rust_router/.
    let built = std::fs::read_dir(dir.join("rust_router"))
        .map(|entries| {
            entries.flatten().any(|entry| {
                let name = entry.file_name().to_string_lossy().to_string();
                name.starts_with("grid_router") && (name.ends_with(".so") || name.ends_with(".pyd"))
            })
        })
        .unwrap_or(false);
    if !built {
        return Err(format!(
            "KiCadRoutingTools in {} is not built (no rust_router/grid_router module): run \
             `python build_router.py` there with its Python. {INSTALL_HELP}",
            dir.display()
        ));
    }
    let python = match python
        .map(Path::to_path_buf)
        .or_else(|| from_env("KONNECT_KRT_PYTHON"))
    {
        Some(python) => {
            if python.components().count() > 1 && !python.is_file() {
                return Err(format!(
                    "Python {} does not exist. {INSTALL_HELP}",
                    python.display()
                ));
            }
            python
        }
        None => [
            "venv/bin/python",
            ".venv/bin/python",
            "venv/Scripts/python.exe",
            ".venv/Scripts/python.exe",
        ]
        .iter()
        .map(|candidate| dir.join(candidate))
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| PathBuf::from("python3")),
    };
    Ok(RouterInstall { dir, python })
}

/// Prove the Python can load KRT's dependencies, so a broken install is a
/// clear refusal rather than three failed routing runs.
async fn probe_router(install: &RouterInstall) -> Result<(), String> {
    let output = tokio::process::Command::new(&install.python)
        .arg("-c")
        .arg("import numpy, scipy, shapely")
        .current_dir(&install.dir)
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(Duration::from_secs(60), output).await {
        Ok(Ok(output)) if output.status.success() => Ok(()),
        Ok(Ok(output)) => Err(format!(
            "{} cannot import KiCadRoutingTools' requirements (numpy, scipy, shapely): {}. \
             {INSTALL_HELP}",
            install.python.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )),
        Ok(Err(error)) => Err(format!(
            "cannot run {}: {error}. {INSTALL_HELP}",
            install.python.display()
        )),
        Err(_) => Err(format!(
            "{} did not answer within 60 s",
            install.python.display()
        )),
    }
}

// ─── Running processes ──────────────────────────────────────────────────────

/// How a router process ended.
#[derive(Debug, Clone, PartialEq)]
enum RunEnd {
    Finished { success: bool },
    TimedOut,
    NotStarted(String),
}

/// Run one KRT script with output to `log`, stopping it at `limit`.
async fn run_script(
    install: &RouterInstall,
    script: &str,
    args: Vec<OsString>,
    log: &Path,
    limit: Duration,
) -> (RunEnd, f64) {
    let started = Instant::now();
    let spawned = (|| {
        let out = std::fs::File::create(log)?;
        let err = out.try_clone()?;
        tokio::process::Command::new(&install.python)
            .arg(script)
            .args(args)
            .current_dir(&install.dir)
            // Complete logs even when a run is stopped at the time limit.
            .env("PYTHONUNBUFFERED", "1")
            .stdin(std::process::Stdio::null())
            .stdout(out)
            .stderr(err)
            .kill_on_drop(true)
            .spawn()
    })();
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => return (RunEnd::NotStarted(error.to_string()), 0.0),
    };
    let end = match tokio::time::timeout(limit, child.wait()).await {
        Ok(Ok(status)) => RunEnd::Finished {
            success: status.success(),
        },
        Ok(Err(error)) => RunEnd::NotStarted(error.to_string()),
        Err(_) => {
            let _ = child.kill().await;
            RunEnd::TimedOut
        }
    };
    (end, started.elapsed().as_secs_f64())
}

/// The first `JSON_SUMMARY:` line KRT printed. (A route run can print a
/// second one covering only its final reconciliation pass.)
fn json_summary(log: &str) -> Option<Value> {
    log.lines()
        .find_map(|line| line.trim().strip_prefix("JSON_SUMMARY:"))
        .and_then(|json| serde_json::from_str(json.trim()).ok())
}

/// The last lines of a log, for a failure report.
fn log_tail(log: &Path) -> String {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    let lines = text.lines().collect::<Vec<_>>();
    lines[lines.len().saturating_sub(LOG_TAIL_LINES)..].join("\n")
}

/// Round to 0.1 s for the reply.
fn tenths(seconds: f64) -> f64 {
    (seconds * 10.0).round() / 10.0
}

// ─── DRC scoring ────────────────────────────────────────────────────────────

/// One item of a DRC entry.
#[derive(Debug, Clone, PartialEq, Serialize)]
struct DrcItem {
    description: String,
    x_mm: f64,
    y_mm: f64,
}

/// A connection KiCad still reports missing.
#[derive(Debug, Clone, PartialEq, Serialize)]
struct Unconnected {
    net: String,
    items: Vec<DrcItem>,
}

/// One DRC error.
#[derive(Debug, Clone, PartialEq, Serialize)]
struct DrcError {
    #[serde(rename = "type")]
    kind: String,
    description: String,
    items: Vec<DrcItem>,
}

impl DrcError {
    /// What makes two errors the same error on two runs of one board.
    fn key(&self) -> String {
        let mut items = self
            .items
            .iter()
            .map(|item| format!("{}@{:.3},{:.3}", item.description, item.x_mm, item.y_mm))
            .collect::<Vec<_>>();
        items.sort();
        format!("{}|{}", self.kind, items.join("|"))
    }
}

/// A DRC report reduced to what the scoring needs.
#[derive(Debug, Default, Clone)]
struct DrcSummary {
    /// Missing connections on the routed nets only.
    unconnected: Vec<Unconnected>,
    /// Every error-severity violation.
    errors: Vec<DrcError>,
}

/// The net an item description names, e.g. `Pad 1 [VCC] of R1 on B.Cu`.
fn net_in_description(description: &str) -> Option<&str> {
    let open = description.find('[')?;
    let close = description.rfind(']')?;
    (close > open).then(|| &description[open + 1..close])
}

fn drc_items(entry: &Value) -> Vec<DrcItem> {
    entry["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| DrcItem {
                    description: item["description"].as_str().unwrap_or("").to_string(),
                    x_mm: item["pos"]["x"].as_f64().unwrap_or(0.0),
                    y_mm: item["pos"]["y"].as_f64().unwrap_or(0.0),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Read kicad-cli's JSON DRC report.
fn summarize_drc(report: &Value, routed_nets: &BTreeSet<String>) -> DrcSummary {
    let mut summary = DrcSummary::default();
    for entry in report["unconnected_items"].as_array().into_iter().flatten() {
        let items = drc_items(entry);
        let Some(net) = items
            .first()
            .and_then(|item| net_in_description(&item.description))
            .map(str::to_string)
        else {
            continue;
        };
        if routed_nets.contains(&net) {
            summary.unconnected.push(Unconnected { net, items });
        }
    }
    for entry in report["violations"].as_array().into_iter().flatten() {
        if entry["severity"] != "error" {
            continue;
        }
        summary.errors.push(DrcError {
            kind: entry["type"].as_str().unwrap_or("").to_string(),
            description: entry["description"].as_str().unwrap_or("").to_string(),
            items: drc_items(entry),
        });
    }
    summary
}

/// The errors of `result` the baseline does not have (counted as a multiset,
/// so a second copy of a baseline error is new).
fn new_errors(baseline: &[DrcError], result: &[DrcError]) -> Vec<DrcError> {
    let mut known = BTreeMap::<String, usize>::new();
    for error in baseline {
        *known.entry(error.key()).or_default() += 1;
    }
    result
        .iter()
        .filter(|error| match known.get_mut(&error.key()) {
            Some(count) if *count > 0 => {
                *count -= 1;
                false
            }
            _ => true,
        })
        .cloned()
        .collect()
}

/// Run kicad-cli DRC, with refilled zones, on a board in the workspace.
async fn run_drc(cli: &Path, board: &Path) -> Result<Value, String> {
    let report = board.with_extension("drc.json");
    let output = tokio::process::Command::new(cli)
        .args(["pcb", "drc", "--refill-zones", "--format", "json", "-o"])
        .arg(&report)
        .arg(board)
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(Duration::from_secs(300), output)
        .await
        .map_err(|_| "kicad-cli DRC did not finish within 300 s".to_string())?
        .map_err(|error| format!("cannot run {}: {error}", cli.display()))?;
    let text = std::fs::read_to_string(&report).map_err(|_| {
        format!(
            "kicad-cli DRC wrote no report: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )
    })?;
    serde_json::from_str(&text).map_err(|error| format!("unreadable DRC report: {error}"))
}

// ─── Choosing ───────────────────────────────────────────────────────────────

/// One ordering's run, as the reply shows it.
#[derive(Debug, Clone, PartialEq, Serialize)]
struct OrderingResult {
    ordering: String,
    /// `ok`, `failed` or `timed_out`.
    status: &'static str,
    router_seconds: f64,
    unconnected: Option<usize>,
    new_errors: Option<usize>,
    vias_added: Option<usize>,
    tracks_added: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

/// The best scored run: fewest unconnected, then fewest new DRC errors, then
/// fewest vias, then the fastest.
fn best_ordering(results: &[OrderingResult]) -> Option<usize> {
    results
        .iter()
        .enumerate()
        .filter_map(|(index, result)| {
            Some((
                index,
                result.unconnected?,
                result.new_errors?,
                result.vias_added?,
                result.router_seconds,
            ))
        })
        .min_by(|a, b| {
            (a.1, a.2, a.3)
                .cmp(&(b.1, b.2, b.3))
                .then(a.4.total_cmp(&b.4))
        })
        .map(|(index, ..)| index)
}

// ─── New copper ─────────────────────────────────────────────────────────────

/// Tracks and vias the router added.
#[derive(Debug, Default, Clone)]
struct NewCopper {
    tracks: Vec<Track>,
    vias: Vec<Via>,
}

fn same_point(a: (f64, f64), b: (f64, f64)) -> bool {
    (a.0 - b.0).abs() <= SAME_POINT_MM && (a.1 - b.1).abs() <= SAME_POINT_MM
}

/// Copper in `after` that `before` does not have, by net, layer, width and
/// end points (either direction). Items with no net are left out.
fn new_copper(before: &SexpNode, after: &SexpNode) -> NewCopper {
    let mut old_tracks: BTreeMap<String, Vec<Track>> = BTreeMap::new();
    for track in konnect_sexp::board::tracks(before).items {
        if let Some(net) = track.net.clone() {
            old_tracks.entry(net).or_default().push(track);
        }
    }
    let mut old_vias: BTreeMap<String, Vec<Via>> = BTreeMap::new();
    for via in konnect_sexp::board::vias(before).items {
        if let Some(net) = via.net.clone() {
            old_vias.entry(net).or_default().push(via);
        }
    }
    let tracks = konnect_sexp::board::tracks(after)
        .items
        .into_iter()
        .filter(|track| {
            let Some(net) = &track.net else { return false };
            let (a, b) = ((track.x1, track.y1), (track.x2, track.y2));
            !old_tracks.get(net).into_iter().flatten().any(|old| {
                let (c, d) = ((old.x1, old.y1), (old.x2, old.y2));
                old.layer == track.layer
                    && (old.width - track.width).abs() <= SAME_POINT_MM
                    && ((same_point(a, c) && same_point(b, d))
                        || (same_point(a, d) && same_point(b, c)))
            })
        })
        .collect();
    let vias = konnect_sexp::board::vias(after)
        .items
        .into_iter()
        .filter(|via| {
            let Some(net) = &via.net else { return false };
            !old_vias
                .get(net)
                .into_iter()
                .flatten()
                .any(|old| same_point((old.x, old.y), (via.x, via.y)))
        })
        .collect();
    NewCopper { tracks, vias }
}

/// The new copper as session routing, so the live board gets it through the
/// same planning and single commit as `import_specctra_session`.
fn session_routes(copper: &NewCopper) -> SessionRoutes {
    let mut routes = SessionRoutes {
        session_name: "autoroute_board".to_string(),
        ..SessionRoutes::default()
    };
    for track in &copper.tracks {
        routes.tracks.push(SessionTrack {
            fixed: false,
            net: track.net.clone().unwrap_or_default(),
            layer: track.layer.clone(),
            width_mm: track.width,
            x1_mm: track.x1,
            y1_mm: track.y1,
            x2_mm: track.x2,
            y2_mm: track.y2,
        });
    }
    for via in &copper.vias {
        let padstack = format!("{}_{}_{}", via.layers.join("-"), via.size, via.drill);
        routes
            .via_padstacks
            .entry(padstack.clone())
            .or_insert_with(|| SessionViaPadstack {
                layers: via.layers.clone(),
                diameter_mm: via.size,
                drill_mm: Some(via.drill),
            });
        routes.vias.push(SessionVia {
            fixed: false,
            net: via.net.clone().unwrap_or_default(),
            padstack,
            x_mm: via.x,
            y_mm: via.y,
        });
    }
    routes
}

/// A KiCad quoted string.
fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Add the new copper to the board text, just before its closing paren,
/// leaving every other byte as it was. Nets are written the way the file
/// writes them: by name (KiCad 10) or by number (older formats).
fn splice_new_copper(
    board_text: &str,
    tree: &SexpNode,
    copper: &NewCopper,
) -> anyhow::Result<String> {
    let by_name = konnect_sexp::net::names_nets_in_place(tree);
    let numbers = tree
        .find_all("net")
        .into_iter()
        .filter_map(|node| {
            Some((
                konnect_sexp::net::net_name(node)?.to_string(),
                konnect_sexp::net::net_id(node)?.to_string(),
            ))
        })
        .collect::<BTreeMap<_, _>>();
    let net_ref = |net: &str| -> anyhow::Result<String> {
        if by_name {
            return Ok(format!("(net {})", quoted(net)));
        }
        numbers
            .get(net)
            .map(|id| format!("(net {id})"))
            .ok_or_else(|| anyhow::anyhow!("the board's net table has no net '{net}'"))
    };
    let mut added = String::new();
    for track in &copper.tracks {
        let net = net_ref(track.net.as_deref().unwrap_or(""))?;
        added.push_str(&format!(
            "\t(segment\n\t\t(start {:.6} {:.6})\n\t\t(end {:.6} {:.6})\n\t\t(width {})\n\t\t\
             (layer {})\n\t\t{net}\n\t\t(uuid \"{}\")\n\t)\n",
            track.x1,
            track.y1,
            track.x2,
            track.y2,
            track.width,
            quoted(&track.layer),
            uuid::Uuid::new_v4()
        ));
    }
    for via in &copper.vias {
        let net = net_ref(via.net.as_deref().unwrap_or(""))?;
        let layers = via
            .layers
            .iter()
            .map(|l| quoted(l))
            .collect::<Vec<_>>()
            .join(" ");
        added.push_str(&format!(
            "\t(via\n\t\t(at {:.6} {:.6})\n\t\t(size {})\n\t\t(drill {})\n\t\t(layers {layers})\n\t\t\
             {net}\n\t\t(uuid \"{}\")\n\t)\n",
            via.x,
            via.y,
            via.size,
            via.drill,
            uuid::Uuid::new_v4()
        ));
    }
    let close = board_text
        .rfind(')')
        .ok_or_else(|| anyhow::anyhow!("the board file has no closing parenthesis"))?;
    let mut text = String::with_capacity(board_text.len() + added.len());
    text.push_str(&board_text[..close]);
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&added);
    text.push_str(&board_text[close..]);
    // Prove the result reads back with exactly the added copper.
    let check = parse_sexp(&text)?;
    let tracks = konnect_sexp::board::tracks(&check);
    let vias = konnect_sexp::board::vias(&check);
    let before = (
        konnect_sexp::board::tracks(tree).items.len(),
        konnect_sexp::board::vias(tree).items.len(),
    );
    if tracks.skipped > 0
        || vias.skipped > 0
        || tracks.items.len() != before.0 + copper.tracks.len()
        || vias.items.len() != before.1 + copper.vias.len()
    {
        anyhow::bail!("the routed board text did not read back with exactly the new copper");
    }
    Ok(text)
}

// ─── The pipeline (workspace only; no KiCad editor) ─────────────────────────

/// Everything the routing needs, resolved.
#[derive(Debug, Clone)]
struct PipelineInput {
    board_text: String,
    /// File name stem the copies use, so KiCad pairs board and project.
    stem: String,
    /// The project's `.kicad_pro` and `.kicad_dru` text, when present.
    project: Option<String>,
    rules: Option<String>,
    install: RouterInstall,
    cli: PathBuf,
    settings: RouteSettings,
    /// KRT's `--fab-overrides` file and its text, written by `run_pipeline`.
    fab_overrides: PathBuf,
    fab_floors: Vec<(&'static str, f64)>,
    net_patterns: Vec<String>,
    routed_nets: BTreeSet<String>,
    layers: Vec<String>,
    escape_parts: Vec<String>,
    orderings: Vec<String>,
    time_limit: Duration,
}

/// How one part's fan-out went.
#[derive(Debug, Clone, Serialize)]
struct EscapeReport {
    reference: String,
    status: &'static str,
    escaped: Option<u64>,
    failed: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

/// What routing produced.
#[derive(Debug)]
struct PipelineOutcome {
    escapes: Vec<EscapeReport>,
    orderings: Vec<OrderingResult>,
    chosen: Option<usize>,
    /// The chosen run's new copper, its remaining connections and new errors.
    copper: NewCopper,
    unconnected: Vec<Unconnected>,
    added_errors: Vec<DrcError>,
    /// Unconnected items on the routed nets before routing.
    unconnected_before: usize,
}

/// Put a board and pristine project copies, named alike, into `dir`.
fn stage_board(input: &PipelineInput, dir: &Path, board_text: &str) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let board = dir.join(format!("{}.kicad_pcb", input.stem));
    std::fs::write(&board, board_text)?;
    stage_project(input, dir)?;
    Ok(board)
}

/// (Re)write pristine `.kicad_pro` / `.kicad_dru` copies into `dir`.
fn stage_project(input: &PipelineInput, dir: &Path) -> std::io::Result<()> {
    if let Some(project) = &input.project {
        std::fs::write(dir.join(format!("{}.kicad_pro", input.stem)), project)?;
    }
    if let Some(rules) = &input.rules {
        std::fs::write(dir.join(format!("{}.kicad_dru", input.stem)), rules)?;
    }
    Ok(())
}

fn mm_arg(value: f64) -> OsString {
    OsString::from(value.to_string())
}

/// Fan out each part in turn, each step reading the previous one's board.
/// A part that fails is reported and skipped; the board stays as it was.
async fn escape_parts(
    input: &PipelineInput,
    work: &Path,
    start: PathBuf,
    deadline: Instant,
) -> (PathBuf, Vec<EscapeReport>) {
    let settings = input.settings;
    let mut current = start;
    let mut reports = Vec::new();
    for (step, reference) in input.escape_parts.iter().enumerate() {
        let output = work.join(format!("escape{step}_{}.kicad_pcb", input.stem));
        let log = work.join(format!("escape{step}.log"));
        let mut args = vec![
            current.clone().into_os_string(),
            "-o".into(),
            output.clone().into_os_string(),
            "-c".into(),
            reference.into(),
            "-w".into(),
            mm_arg(settings.track_width_mm),
            "--clearance".into(),
            mm_arg(settings.clearance_mm),
            "--grid-step".into(),
            mm_arg(settings.grid_mm),
            "--via-size".into(),
            mm_arg(settings.via_size_mm),
            "--via-drill".into(),
            mm_arg(settings.via_drill_mm),
            "--board-edge-clearance".into(),
            mm_arg(settings.edge_clearance_mm),
            "--fab-overrides".into(),
            input.fab_overrides.clone().into_os_string(),
            "--nets".into(),
        ];
        args.extend(input.net_patterns.iter().map(OsString::from));
        let remaining = deadline.saturating_duration_since(Instant::now());
        let (end, _) = run_script(&input.install, "qfn_fanout.py", args, &log, remaining).await;
        let summary = json_summary(&std::fs::read_to_string(&log).unwrap_or_default());
        let mut report = EscapeReport {
            reference: reference.clone(),
            status: "ok",
            escaped: summary.as_ref().and_then(|s| s["escaped"].as_u64()),
            failed: summary.as_ref().and_then(|s| s["failed"].as_u64()),
            detail: None,
        };
        match end {
            RunEnd::Finished { success: true } if output.is_file() => current = output,
            RunEnd::TimedOut => {
                report.status = "timed_out";
                report.detail = Some("stopped at the time limit".to_string());
            }
            RunEnd::NotStarted(reason) => {
                report.status = "failed";
                report.detail = Some(reason);
            }
            RunEnd::Finished { .. } => {
                report.status = "failed";
                report.detail = Some(log_tail(&log));
            }
        }
        reports.push(report);
    }
    (current, reports)
}

/// One ordering's raw outcome, before it is compared with the baseline.
struct OrderingRun {
    ordering: String,
    status: &'static str,
    seconds: f64,
    detail: Option<String>,
    routed: Option<(String, DrcSummary)>,
}

/// Route the escaped board with one ordering, then DRC the result.
async fn route_ordering(
    input: PipelineInput,
    work: PathBuf,
    escaped: PathBuf,
    ordering: String,
    deadline: Instant,
) -> OrderingRun {
    let settings = input.settings;
    let dir = work.join(&ordering);
    let mut run = OrderingRun {
        ordering: ordering.clone(),
        status: "failed",
        seconds: 0.0,
        detail: None,
        routed: None,
    };
    let staged = std::fs::read_to_string(&escaped)
        .and_then(|text| stage_board(&input, &dir.join("in"), &text))
        .and_then(|board| std::fs::create_dir_all(dir.join("out")).map(|()| board));
    let source = match staged {
        Ok(source) => source,
        Err(error) => {
            run.detail = Some(format!("cannot stage the board: {error}"));
            return run;
        }
    };
    let output = dir.join("out").join(format!("{}.kicad_pcb", input.stem));
    let mut args: Vec<OsString> = vec![
        source.into_os_string(),
        output.clone().into_os_string(),
        "--nets".into(),
    ];
    args.extend(input.net_patterns.iter().map(OsString::from));
    args.push("--layers".into());
    args.extend(input.layers.iter().map(OsString::from));
    for (flag, value) in [
        ("--track-width", settings.track_width_mm),
        ("--clearance", settings.clearance_mm),
        ("--via-size", settings.via_size_mm),
        ("--via-drill", settings.via_drill_mm),
        ("--grid-step", settings.grid_mm),
        ("--board-edge-clearance", settings.edge_clearance_mm),
    ] {
        args.push(flag.into());
        args.push(mm_arg(value));
    }
    args.extend([
        "--fab-overrides".into(),
        input.fab_overrides.clone().into_os_string(),
        "--ordering".into(),
        ordering.into(),
        "--no-fix-drc-settings".into(),
    ]);
    let log = dir.join("route.log");
    let remaining = deadline.saturating_duration_since(Instant::now());
    let (end, seconds) = run_script(&input.install, "route.py", args, &log, remaining).await;
    run.seconds = seconds;
    match end {
        RunEnd::Finished { success: true } if output.is_file() => {}
        RunEnd::TimedOut => {
            run.status = "timed_out";
            run.detail = Some("stopped at the time limit".to_string());
            return run;
        }
        RunEnd::NotStarted(reason) => {
            run.detail = Some(reason);
            return run;
        }
        RunEnd::Finished { .. } => {
            run.detail = Some(log_tail(&log));
            return run;
        }
    }
    // Score against the project as the user has it, not as KRT left it.
    if let Err(error) = stage_project(&input, &dir.join("out")) {
        run.detail = Some(format!("cannot stage the project for DRC: {error}"));
        return run;
    }
    let text = match std::fs::read_to_string(&output) {
        Ok(text) => text,
        Err(error) => {
            run.detail = Some(format!("cannot read the routed board: {error}"));
            return run;
        }
    };
    match run_drc(&input.cli, &output).await {
        Ok(report) => {
            run.status = "ok";
            run.routed = Some((text, summarize_drc(&report, &input.routed_nets)));
        }
        Err(reason) => run.detail = Some(format!("DRC of the result failed: {reason}")),
    }
    run
}

/// Fan out, route every ordering in parallel, score, and choose.
async fn run_pipeline(input: PipelineInput, work: &Path) -> anyhow::Result<PipelineOutcome> {
    let deadline = Instant::now() + input.time_limit;
    std::fs::write(&input.fab_overrides, fab_overrides_text(&input.fab_floors))?;
    let original = stage_board(&input, &work.join("base"), &input.board_text)?;
    let before = parse_sexp(&input.board_text)?;

    // The unrouted board's DRC is the baseline; it runs during the fan-out.
    let fan_dir = work.join("escape");
    std::fs::create_dir_all(&fan_dir)?;
    let (baseline, (escaped, escapes)) = tokio::join!(
        run_drc(&input.cli, &original),
        escape_parts(&input, &fan_dir, original.clone(), deadline)
    );
    let baseline = summarize_drc(
        &baseline
            .map_err(|reason| anyhow::anyhow!("DRC of the unrouted board failed: {reason}"))?,
        &input.routed_nets,
    );

    let mut tasks = tokio::task::JoinSet::new();
    for (index, ordering) in input.orderings.iter().enumerate() {
        let task = route_ordering(
            input.clone(),
            work.to_path_buf(),
            escaped.clone(),
            ordering.clone(),
            deadline,
        );
        tasks.spawn(async move { (index, task.await) });
    }
    let mut runs = Vec::new();
    while let Some(joined) = tasks.join_next().await {
        runs.push(joined?);
    }
    runs.sort_by_key(|(index, _)| *index);

    let mut orderings = Vec::new();
    let mut scored = Vec::new();
    for (_, run) in runs {
        let mut result = OrderingResult {
            ordering: run.ordering,
            status: run.status,
            router_seconds: tenths(run.seconds),
            unconnected: None,
            new_errors: None,
            vias_added: None,
            tracks_added: None,
            detail: run.detail,
        };
        let mut kept = None;
        if let Some((text, drc)) = run.routed {
            match parse_sexp(&text) {
                Ok(after) => {
                    let copper = new_copper(&before, &after);
                    let added = new_errors(&baseline.errors, &drc.errors);
                    result.unconnected = Some(drc.unconnected.len());
                    result.new_errors = Some(added.len());
                    result.vias_added = Some(copper.vias.len());
                    result.tracks_added = Some(copper.tracks.len());
                    kept = Some((copper, drc.unconnected, added));
                }
                Err(error) => {
                    result.status = "failed";
                    result.detail = Some(format!("the routed board does not parse: {error}"));
                }
            }
        }
        orderings.push(result);
        scored.push(kept);
    }
    let chosen = best_ordering(&orderings);
    let (copper, unconnected, added_errors) = chosen
        .and_then(|index| scored[index].take())
        .unwrap_or_default();
    Ok(PipelineOutcome {
        escapes,
        orderings,
        chosen,
        copper,
        unconnected,
        added_errors,
        unconnected_before: baseline.unconnected.len(),
    })
}

/// What to route, resolved against the board.
#[derive(Debug)]
struct RoutingScope {
    /// The patterns handed to KRT.
    net_patterns: Vec<String>,
    /// The nets those patterns select, for scoring.
    routed_nets: BTreeSet<String>,
    layers: Vec<String>,
    escape_parts: Vec<String>,
}

/// Resolve nets, layers and parts against the board, refusing what it lacks.
fn plan_inputs(request: &Request, facts: &BoardFacts) -> Result<RoutingScope, CallToolResult> {
    let net_patterns = request
        .nets
        .clone()
        .unwrap_or_else(|| default_net_patterns(facts));
    let routed_nets = expand_net_patterns(&net_patterns, &facts.nets);
    if routed_nets.is_empty() {
        return Err(invalid("nets", "the patterns select no net of this board"));
    }
    let layers = match &request.layers {
        Some(layers) => {
            let mut chosen = Vec::new();
            for layer in layers {
                if !facts.copper_layers.contains(layer) {
                    return Err(invalid(
                        "layers",
                        format!(
                            "'{layer}' is not a copper layer of this board ({})",
                            facts.copper_layers.join(", ")
                        ),
                    ));
                }
                if !chosen.contains(layer) {
                    chosen.push(layer.clone());
                }
            }
            // Top to bottom, as KRT expects.
            chosen.sort_by_key(|layer| stack_position(layer));
            chosen
        }
        None => facts
            .copper_layers
            .iter()
            .filter(|layer| !facts.plane_layers.contains(*layer))
            .cloned()
            .collect(),
    };
    if layers.is_empty() {
        return Err(invalid("layers", "no copper layer is left to route on"));
    }
    let escape = match &request.escape_parts {
        Some(parts) => {
            if let Some(unknown) = parts.iter().find(|part| !facts.references.contains(*part)) {
                return Err(invalid(
                    "escape_parts",
                    format!("the board has no part '{unknown}'"),
                ));
            }
            parts.clone()
        }
        None => facts
            .fine_pitch_parts
            .iter()
            .map(|part| part.reference.clone())
            .collect(),
    };
    Ok(RoutingScope {
        net_patterns,
        routed_nets,
        layers,
        escape_parts: escape,
    })
}

// ─── The handler ────────────────────────────────────────────────────────────

/// Where the board text came from.
enum BoardOrigin {
    /// KiCad holds the board; changes go in as one commit.
    Live,
    /// The saved file, with why it is authoritative (a warning for writes).
    File(Option<String>),
}

pub(crate) async fn handle_autoroute_board(
    args: &Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let started = Instant::now();
    let request = match parse_request(args) {
        Ok(request) => request,
        Err(refusal) => return Ok(refusal),
    };
    let board = request.board.clone();
    if !board.is_file() {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::FileNotFound {
                path: board.display().to_string(),
            },
            format!("No board file at {}", board.display()),
        ));
    }
    let install = match locate_router(
        request.router_dir.as_deref(),
        request.python.as_deref(),
        |name| std::env::var(name).ok(),
    ) {
        Ok(install) => install,
        Err(reason) => return Ok(invalid("router_dir", reason)),
    };
    if let Err(reason) = probe_router(&install).await {
        return Ok(invalid("python", reason));
    }
    let cli = crate::tools::cli::resolve_cli_executable(&ctx.config.kicad_cli);
    if cli.as_os_str().is_empty() || (cli.components().count() > 1 && !cli.is_file()) {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::HandlerError {
                reason: "kicad-cli not found".to_string(),
            },
            format!(
                "kicad-cli is needed to score the routing with KiCad's DRC and was not found \
                 ('{}'). Set kicad_cli in the Konnect settings",
                cli.display()
            ),
        ));
    }
    let project = std::fs::read_to_string(board.with_extension("kicad_pro")).ok();
    let rules_text = std::fs::read_to_string(board.with_extension("kicad_dru")).ok();

    // The live board's own serialization carries edits not yet saved. A real
    // run goes through the write gate now, so a board that may not be edited
    // is refused before minutes of routing.
    let live_text =
        |client: &konnect_ipc::client::KiCadIpcClient,
         document: konnect_ipc::gen::kiapi::common::types::DocumentSpecifier| {
            client.save_document_to_string_in(document)
        };
    let (board_text, origin) = if request.dry_run {
        match read_board(ctx, &board, BoardSource::Auto, "board read", live_text).await? {
            BoardRead::Live(text) => (text, BoardOrigin::Live),
            BoardRead::Saved(why) => match std::fs::read_to_string(&board) {
                Ok(text) => (text, BoardOrigin::File(Some(why.detail().to_string()))),
                Err(error) => return Ok(unreadable(&board, error)),
            },
            BoardRead::Refused(refusal) => return Ok(refusal),
        }
    } else {
        match attempt_ipc_write_in(ctx, &board, "board read", live_text).await? {
            BoardWrite::Ipc(text) => (text, BoardOrigin::Live),
            BoardWrite::File(why) => match std::fs::read_to_string(&board) {
                Ok(text) => (text, BoardOrigin::File(Some(why.warning()))),
                Err(error) => return Ok(unreadable(&board, error)),
            },
            BoardWrite::Refused(refusal) => return Ok(refusal),
        }
    };
    let tree = match parse_sexp(&board_text) {
        Ok(tree) => tree,
        Err(error) => {
            return Ok(invalid(
                "board",
                format!("the board does not parse: {error}"),
            ))
        }
    };
    let facts = board_facts(&tree);
    let rules = board_rules(project.as_deref(), rules_text.as_deref());
    let settings = match resolve_settings(&request, &rules) {
        Ok(settings) => settings,
        Err(refusal) => return Ok(refusal),
    };
    let RoutingScope {
        net_patterns,
        routed_nets,
        layers,
        escape_parts: escape,
    } = match plan_inputs(&request, &facts) {
        Ok(scope) => scope,
        Err(refusal) => return Ok(refusal),
    };

    let work = tempfile::Builder::new()
        .prefix("konnect-autoroute-")
        .tempdir()?;
    let input = PipelineInput {
        board_text: board_text.clone(),
        stem: board
            .file_stem()
            .map(|stem| stem.to_string_lossy().to_string())
            .unwrap_or_else(|| "board".to_string()),
        project,
        rules: rules_text,
        install,
        cli,
        settings,
        fab_overrides: work.path().join("fab_floors.txt"),
        fab_floors: fab_floors(&settings, &rules.minimums),
        net_patterns: net_patterns.clone(),
        routed_nets: routed_nets.clone(),
        layers: layers.clone(),
        escape_parts: escape,
        orderings: request.orderings.clone(),
        time_limit: request.time_limit,
    };
    let outcome = match run_pipeline(input, work.path()).await {
        Ok(outcome) => outcome,
        Err(error) => {
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::HandlerError {
                    reason: format!("{error:#}"),
                },
                format!("Routing failed before any result could be scored: {error:#}"),
            ))
        }
    };
    let routing_seconds = started.elapsed().as_secs_f64();

    let mut body = json!({
        "dry_run": request.dry_run,
        "board_state": match origin { BoardOrigin::Live => "live", BoardOrigin::File(_) => "saved_file" },
        "settings": settings,
        "layers": layers,
        "nets": { "patterns": net_patterns, "routed": routed_nets.len(), "unconnected_before": outcome.unconnected_before },
        "escape": outcome.escapes,
        "orderings": outcome.orderings,
        "routing_seconds": tenths(routing_seconds),
    });
    let Some(chosen) = outcome.chosen else {
        body["next"] = json!(
            "No ordering produced a scored result; see each one's detail. Check the router \
             install, or raise time_limit_seconds"
        );
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::HandlerError {
                reason: "no routing result".to_string(),
            },
            serde_json::to_string_pretty(&body)?,
        ));
    };
    body["chosen"] = json!(outcome.orderings[chosen].ordering);
    body["remaining_unconnected"] = json!({
        "count": outcome.unconnected.len(),
        "nets": outcome.unconnected.iter().map(|u| u.net.clone()).collect::<BTreeSet<_>>(),
        "items": outcome.unconnected.iter().take(LISTED_LIMIT).collect::<Vec<_>>(),
    });
    body["new_drc_errors"] = json!({
        "count": outcome.added_errors.len(),
        "items": outcome.added_errors.iter().take(LISTED_LIMIT).collect::<Vec<_>>(),
    });
    let copper = outcome.copper;
    body["add"] = json!({ "tracks": copper.tracks.len(), "vias": copper.vias.len() });
    let next = vec![
        "Refill zones, then run_drc",
        "For what is left: find_routing_blockers, then edit_routing or route_pad_to_pad",
        "Connect the pour nets with fanout_plane_pads",
    ];

    if request.dry_run || copper.tracks.is_empty() && copper.vias.is_empty() {
        body["applied"] = json!(false);
        body["total_seconds"] = json!(tenths(started.elapsed().as_secs_f64()));
        body["next"] = json!(if request.dry_run {
            vec!["Run again without dry_run to add the chosen routing"]
        } else {
            vec!["The router added nothing; check nets, layers and sizes"]
        });
        return Ok(CallToolResult::json(&body));
    }

    match origin {
        BoardOrigin::Live => {
            let routes = session_routes(&copper);
            let expected_text = board_text;
            let result = with_board_ipc_classified(ctx, &board, move |client, document| {
                // The routing was planned on this exact text; refuse if the
                // board changed while the router ran.
                if client.save_document_to_string_in(document.clone())? != expected_text {
                    anyhow::bail!(
                        "the board changed in KiCad while it was being routed; nothing was \
                         added. Run autoroute_board again"
                    );
                }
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
                let options = ImportOptions {
                    mode: ImportMode::Add,
                    via_drill_mm: None,
                    skip_unknown_nets: false,
                };
                let plan = plan_import(&routes, &snapshot, options)?;
                apply_plan(client, document, &snapshot, plan)
            })
            .await?;
            match result {
                Ok(applied) => {
                    body["applied"] = json!(true);
                    body["source"] = json!("ipc");
                    body["created"] = json!(applied.created);
                    body["undo"] = json!("One step: Ctrl+Z in the PCB editor removes all of it");
                }
                Err(failure) => {
                    let reason = failure.message().to_string();
                    let text = if reason.contains("AS_BUSY") || reason.contains("not running") {
                        crate::tools::live_board_failure_text(&reason)
                    } else {
                        format!("Adding the routing refused: {reason}")
                    };
                    return Ok(CallToolResult::error_kind(
                        ToolErrorKind::HandlerError { reason },
                        text,
                    ));
                }
            }
        }
        BoardOrigin::File(warning) => {
            // KiCad may have opened the board while the router ran.
            match attempt_ipc_write_in(ctx, &board, "board write", |_, _| Ok(())).await? {
                BoardWrite::Ipc(()) => {
                    return Ok(CallToolResult::error_kind(
                        ToolErrorKind::Conflict {
                            paths: vec![board.display().to_string()],
                        },
                        "KiCad opened this board while it was being routed, so the saved file \
                         was not changed. Run autoroute_board again to add the routing live",
                    ))
                }
                BoardWrite::File(_) => {}
                BoardWrite::Refused(refusal) => return Ok(refusal),
            }
            let routed = match splice_new_copper(&board_text, &tree, &copper) {
                Ok(routed) => routed,
                Err(error) => {
                    return Ok(CallToolResult::error_kind(
                        ToolErrorKind::HandlerError {
                            reason: format!("{error:#}"),
                        },
                        format!("Could not build the routed board file: {error:#}"),
                    ))
                }
            };
            if let Err(error) =
                konnect_sexp::writer::write_atomic_if_unchanged(&board, &board_text, &routed)
            {
                return Ok(CallToolResult::error_kind(
                    ToolErrorKind::Conflict {
                        paths: vec![board.display().to_string()],
                    },
                    format!(
                        "The board file changed while it was being routed (or could not be \
                         written), so it was left as it was: {error}. Run autoroute_board again"
                    ),
                ));
            }
            body["applied"] = json!(true);
            body["source"] = json!("file");
            body["created"] = json!(copper.tracks.len() + copper.vias.len());
            if let Some(warning) = warning {
                body["warning"] = json!(warning);
            }
        }
    }
    body["total_seconds"] = json!(tenths(started.elapsed().as_secs_f64()));
    body["next"] = json!(next);
    Ok(CallToolResult::json(&body))
}

fn unreadable(board: &Path, error: std::io::Error) -> CallToolResult {
    CallToolResult::error_kind(
        ToolErrorKind::FileNotFound {
            path: board.display().to_string(),
        },
        format!("Cannot read {}: {error}", board.display()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(args: Value) -> Result<Request, CallToolResult> {
        parse_request(&args)
    }

    #[test]
    fn arguments_default_and_refuse() {
        let req = request(json!({"board": "/b.kicad_pcb"})).unwrap();
        assert_eq!(req.orderings, ["mps", "inside_out", "original"]);
        assert_eq!(req.grid_mm, DEFAULT_GRID_MM);
        assert_eq!(
            req.time_limit,
            Duration::from_secs(DEFAULT_TIME_LIMIT_SECONDS)
        );
        assert!(!req.dry_run && req.nets.is_none() && req.escape_parts.is_none());

        let req = request(json!({"board": "/b", "orderings": ["original", "mps", "original"], "escape_parts": []})).unwrap();
        assert_eq!(req.orderings, ["original", "mps"]);
        assert_eq!(req.escape_parts, Some(vec![]));

        for bad in [
            json!({}),
            json!({"board": "/b", "orderings": ["fastest"]}),
            json!({"board": "/b", "nets": []}),
            json!({"board": "/b", "nets": ["-x"]}),
            json!({"board": "/b", "track_width_mm": 0}),
            json!({"board": "/b", "clearance_mm": -1}),
            json!({"board": "/b", "time_limit_seconds": 5}),
            json!({"board": "/b", "layers": []}),
            json!({"board": "/b", "grid_mm": 2}),
        ] {
            assert!(request(bad.clone()).is_err(), "{bad} should be refused");
        }
    }

    const PRO: &str = r#"{"board":{"design_settings":{"rules":{"min_track_width":0.2,
        "min_clearance":0.0,"min_via_diameter":0.5,"min_through_hole_diameter":0.3,
        "min_via_annular_width":0.1,"min_copper_edge_clearance":0.5}}},
        "net_settings":{"classes":[{"name":"Fast","track_width":0.3},
        {"name":"Default","track_width":0.12,"clearance":0.1,"via_diameter":0.5,"via_drill":0.2}]}}"#;
    const DRU: &str = "(version 1)\n# comment (rule)\n(rule \"jlc\"\n  (constraint clearance (min 0.1mm))\n  \
        (constraint track_width (min 0.1mm))\n  (constraint hole_size (min 0.2mm))\n  \
        (constraint via_diameter (min 0.45mm)))\n(rule \"edge\" (constraint edge_clearance (min 0.3mm)))\n\
        (rule \"hv\" (condition \"A.NetClass == 'HV'\") (constraint clearance (min 2mm)))\n";

    #[test]
    fn rules_read_default_class_and_unconditional_floors() {
        let rules = board_rules(Some(PRO), Some(DRU));
        assert_eq!(rules.default_class.track_width, Some(0.12));
        assert_eq!(rules.default_class.via_drill, Some(0.2));
        // The .kicad_dru overrides Board Setup; a conditional rule does not count.
        assert_eq!(rules.minimums.track_width, Some(0.1));
        assert_eq!(rules.minimums.clearance, Some(0.1));
        assert_eq!(rules.minimums.via_drill, Some(0.2));
        assert_eq!(rules.minimums.via_diameter, Some(0.45));
        assert_eq!(rules.minimums.edge_clearance, Some(0.3));
        assert_eq!(rules.minimums.annular_width, Some(0.1));
        // Without the .kicad_dru, the project's floors stand; zero is no floor.
        let pro_only = board_rules(Some(PRO), None);
        assert_eq!(pro_only.minimums.track_width, Some(0.2));
        assert_eq!(pro_only.minimums.clearance, None);
        assert_eq!(dru_length_mm("4mil"), Some(0.1016));
        assert_eq!(dru_length_mm("100um"), Some(0.1));
    }

    #[test]
    fn settings_default_from_the_class_and_refuse_below_the_floors() {
        let rules = board_rules(Some(PRO), Some(DRU));
        let req = request(json!({"board": "/b"})).unwrap();
        let settings = resolve_settings(&req, &rules).unwrap();
        assert_eq!(
            (
                settings.track_width_mm,
                settings.clearance_mm,
                settings.via_size_mm,
                settings.via_drill_mm
            ),
            (0.12, 0.1, 0.5, 0.2)
        );
        assert_eq!(settings.edge_clearance_mm, 0.3);
        for (field, value) in [
            ("track_width_mm", 0.09),
            ("clearance_mm", 0.05),
            ("via_size_mm", 0.4),
            ("via_drill_mm", 0.15),
            ("edge_clearance_mm", 0.2),
        ] {
            let req = request(json!({"board": "/b", field: value})).unwrap();
            assert!(resolve_settings(&req, &rules).is_err(), "{field} {value}");
        }
        // Annular ring: (0.45 - 0.3) / 2 = 0.075 < 0.1.
        let req =
            request(json!({"board": "/b", "via_size_mm": 0.45, "via_drill_mm": 0.3})).unwrap();
        assert!(resolve_settings(&req, &rules).is_err());
        // No project at all: sizes must be given.
        let req = request(json!({"board": "/b"})).unwrap();
        assert!(resolve_settings(&req, &BoardRules::default()).is_err());
    }

    #[test]
    fn the_fab_floor_is_pinned_to_the_board_minimums() {
        let rules = board_rules(Some(PRO), Some(DRU));
        let settings = resolve_settings(&request(json!({"board": "/b"})).unwrap(), &rules).unwrap();
        let floors = fab_floors(&settings, &rules.minimums);
        assert_eq!(
            fab_overrides_text(&floors),
            "via_diameter = 0.45\nvia_drill = 0.2\ntrack_width = 0.1\nclearance = 0.1\n"
        );
        // No floors at all: the chosen sizes are the floor.
        let floors = fab_floors(&settings, &Minimums::default());
        assert_eq!(floors[0], ("via_diameter", 0.5));
    }

    /// A footprint with `per_side` pads on each listed side, at `pitch`.
    fn package(name: &str, reference: &str, per_side: usize, pitch: f64, sides: &[char]) -> String {
        let mut pads = String::new();
        let mut number = 1;
        let span = (per_side - 1) as f64 * pitch / 2.0;
        for side in sides {
            for i in 0..per_side {
                let along = -span + i as f64 * pitch;
                let (x, y) = match side {
                    'L' => (-3.4, along),
                    'R' => (3.4, along),
                    'T' => (along, -3.4),
                    _ => (along, 3.4),
                };
                pads.push_str(&format!(
                    "(pad \"{number}\" smd roundrect (at {x} {y}) (size 0.2 0.8) (layers \"F.Cu\" \"F.Paste\"))"
                ));
                number += 1;
            }
        }
        // An exposed pad and a paste aperture, which must not count as rows.
        pads.push_str(&format!(
            "(pad \"{number}\" smd rect (at 0 0) (size 4 4) (layers \"F.Cu\"))"
        ));
        pads.push_str("(pad \"\" smd rect (at 1 1) (size 1 1) (layers \"F.Paste\"))");
        format!("(footprint \"{name}\" (layer \"F.Cu\") (at 10 10) (property \"Reference\" \"{reference}\") {pads})")
    }

    fn board_with(footprints: &[String]) -> SexpNode {
        parse_sexp(&format!(
            "(kicad_pcb (version 20260206) (layers (0 \"F.Cu\" signal) (4 \"In1.Cu\" signal) \
             (6 \"In2.Cu\" power) (2 \"B.Cu\" signal) (25 \"Edge.Cuts\" user)) \
             (gr_rect (start 0 0) (end 100 50) (layer \"Edge.Cuts\")) {} \
             (zone (net \"GND\") (layers \"In1.Cu\") (polygon (pts (xy 0 0) (xy 100 0) (xy 100 50) (xy 0 50)))) \
             (zone (net \"VCC\") (layers \"F.Cu\") (polygon (pts (xy 0 0) (xy 10 0) (xy 10 5)))))",
            footprints.join(" ")
        ))
        .unwrap()
    }

    #[test]
    fn fine_pitch_parts_are_detected_from_their_pads() {
        let tree = board_with(&[
            package(
                "Package_DFN_QFN:QFN-48-1EP_7x7mm_P0.5mm",
                "U1",
                12,
                0.5,
                &['L', 'R', 'T', 'B'],
            ),
            package("Lib:QFN-56_P0.4mm", "U2", 14, 0.4, &['L', 'R', 'T', 'B']),
            package(
                "Package_QFP:LQFP-64_P0.65mm",
                "U3",
                16,
                0.65,
                &['L', 'R', 'T', 'B'],
            ),
            package("Connector_USB:USB_C_Receptacle", "J1", 12, 0.5, &['T', 'B']),
            package("Package_SON:WSON-16_P0.4mm", "U4", 8, 0.4, &['L', 'R']),
            package(
                "Package_DFN_QFN:QFN-12_P0.5mm",
                "U5",
                3,
                0.5,
                &['L', 'R', 'T', 'B'],
            ),
        ]);
        let facts = board_facts(&tree);
        let found = facts
            .fine_pitch_parts
            .iter()
            .map(|part| (part.reference.as_str(), part.pitch_mm, part.pads))
            .collect::<Vec<_>>();
        // Too coarse (U3), a connector (J1) and too few pads (U5) are left out.
        assert_eq!(found, [("U1", 0.5, 49), ("U2", 0.4, 57), ("U4", 0.4, 17)]);
        assert!(facts.references.contains("J1"));
    }

    #[test]
    fn layers_and_pour_nets_default_sensibly() {
        let facts = board_facts(&board_with(&[]));
        assert_eq!(facts.copper_layers, ["F.Cu", "In1.Cu", "In2.Cu", "B.Cu"]);
        // In1 is GND's plane; In2 is marked power.
        assert_eq!(
            facts.plane_layers,
            BTreeSet::from(["In1.Cu".into(), "In2.Cu".into()])
        );
        assert_eq!(
            facts.pour_nets,
            BTreeSet::from(["GND".into(), "VCC".into()])
        );
        assert_eq!(default_net_patterns(&facts), ["*", "!GND", "!VCC"]);
    }

    #[test]
    fn net_patterns_expand_like_the_router() {
        let nets = ["GND", "VCC", "/USB/D+", "/USB/D-", "!RESET", "CLK"]
            .map(String::from)
            .into_iter()
            .collect::<BTreeSet<_>>();
        let expand = |patterns: &[&str]| {
            expand_net_patterns(
                &patterns.iter().map(|p| p.to_string()).collect::<Vec<_>>(),
                &nets,
            )
            .into_iter()
            .collect::<Vec<_>>()
        };
        assert_eq!(
            expand(&["*", "!GND", "!VCC"]),
            ["!RESET", "/USB/D+", "/USB/D-", "CLK"]
        );
        assert_eq!(expand(&["/USB/*"]), ["/USB/D+", "/USB/D-"]);
        assert_eq!(expand(&["/USB/D?", "!/USB/D-"]), ["/USB/D+"]);
        // '!RESET' is a net, so it is included, not an exclusion.
        assert_eq!(expand(&["!RESET"]), ["!RESET"]);
        assert!(glob_match("a*b*c", "aXXbYc") && !glob_match("a*b", "ab_c"));
    }

    fn scored(
        ordering: &str,
        unconnected: usize,
        errors: usize,
        vias: usize,
        secs: f64,
    ) -> OrderingResult {
        OrderingResult {
            ordering: ordering.into(),
            status: "ok",
            router_seconds: secs,
            unconnected: Some(unconnected),
            new_errors: Some(errors),
            vias_added: Some(vias),
            tracks_added: Some(0),
            detail: None,
        }
    }

    #[test]
    fn the_best_result_has_fewest_unconnected_then_errors_then_vias() {
        let mut failed = scored("x", 0, 0, 0, 1.0);
        failed.status = "timed_out";
        failed.unconnected = None;
        let results = [
            failed,
            scored("a", 3, 1, 10, 5.0),
            scored("b", 2, 9, 50, 9.0),
            scored("c", 2, 3, 40, 9.0),
            scored("d", 2, 3, 30, 20.0),
            scored("e", 2, 3, 30, 10.0),
        ];
        assert_eq!(best_ordering(&results), Some(5));
        assert_eq!(best_ordering(&results[..1]), None);
    }

    #[test]
    fn drc_scoring_counts_routed_nets_and_new_errors() {
        let report = json!({
            "unconnected_items": [
                {"items": [{"description": "Pad 1 [CLK] of U1 on F.Cu", "pos": {"x": 1.0, "y": 2.0}},
                           {"description": "Pad 3 [CLK] of U2 on F.Cu", "pos": {"x": 5.0, "y": 2.0}}]},
                {"items": [{"description": "Pad 2 [GND] of C1 on F.Cu", "pos": {"x": 1.0, "y": 1.0}}]}
            ],
            "violations": [
                {"type": "clearance", "severity": "error", "description": "Clearance",
                 "items": [{"description": "Track [CLK] on F.Cu", "pos": {"x": 3.0, "y": 3.0}}]},
                {"type": "annular_width", "severity": "error", "description": "Annular",
                 "items": [{"description": "Via [X]", "pos": {"x": 9.0, "y": 9.0}}]},
                {"type": "silk_overlap", "severity": "warning", "description": "Silk", "items": []}
            ]
        });
        let routed = BTreeSet::from(["CLK".to_string()]);
        let summary = summarize_drc(&report, &routed);
        assert_eq!(summary.unconnected.len(), 1);
        assert_eq!(summary.unconnected[0].net, "CLK");
        assert_eq!(summary.errors.len(), 2);
        let baseline = vec![summary.errors[1].clone()];
        let added = new_errors(&baseline, &summary.errors);
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].kind, "clearance");
        assert_eq!(
            net_in_description("Via [/a/b] on F.Cu - B.Cu"),
            Some("/a/b")
        );
    }

    const ROUTED_BEFORE: &str = "(kicad_pcb (version 20260206)\n\
        \t(segment (start 0 0) (end 1 0) (width 0.12) (layer \"F.Cu\") (net \"A\") (uuid \"s1\"))\n\
        \t(via (at 1 0) (size 0.5) (drill 0.2) (layers \"F.Cu\" \"B.Cu\") (net \"A\") (uuid \"v1\"))\n)\n";

    #[test]
    fn new_copper_is_what_the_router_added() {
        let before = parse_sexp(ROUTED_BEFORE).unwrap();
        let after = parse_sexp(
            "(kicad_pcb (version 20260206)\
             (segment (start 1.0000004 0) (end 0 0) (width 0.12) (layer \"F.Cu\") (net \"A\") (uuid \"x\"))\
             (segment (start 1 0) (end 2 0) (width 0.12) (layer \"F.Cu\") (net \"A\") (uuid \"y\"))\
             (segment (start 1 0) (end 1 5) (width 0.12) (layer \"B.Cu\") (net \"A\") (uuid \"z\"))\
             (segment (start 0 0) (end 0 5) (width 0.12) (layer \"B.Cu\") (uuid \"nonet\"))\
             (via (at 1 0) (size 0.5) (drill 0.2) (layers \"F.Cu\" \"B.Cu\") (net \"A\"))\
             (via (at 2 0) (size 0.5) (drill 0.2) (layers \"F.Cu\" \"B.Cu\") (net \"A\")))",
        )
        .unwrap();
        let copper = new_copper(&before, &after);
        // The reversed existing segment and the existing via are not new.
        assert_eq!(copper.tracks.len(), 2);
        assert_eq!(copper.vias.len(), 1);
        assert_eq!((copper.vias[0].x, copper.vias[0].y), (2.0, 0.0));

        let routes = session_routes(&copper);
        assert_eq!(routes.tracks.len(), 2);
        let padstack = &routes.via_padstacks[&routes.vias[0].padstack];
        assert_eq!(padstack.layers, ["F.Cu", "B.Cu"]);
        assert_eq!((padstack.diameter_mm, padstack.drill_mm), (0.5, Some(0.2)));

        let text = splice_new_copper(ROUTED_BEFORE, &before, &copper).unwrap();
        assert!(text.starts_with(&ROUTED_BEFORE[..ROUTED_BEFORE.rfind(')').unwrap()]));
        let reread = parse_sexp(&text).unwrap();
        assert_eq!(konnect_sexp::board::tracks(&reread).items.len(), 3);
        assert_eq!(konnect_sexp::board::vias(&reread).items.len(), 2);
        assert!(new_copper(&reread, &after).tracks.is_empty());
    }

    #[test]
    fn splicing_writes_numbered_nets_for_older_boards() {
        let old = "(kicad_pcb (version 20240108) (net 0 \"\") (net 1 \"A \\\"q\\\"\"))";
        let tree = parse_sexp(old).unwrap();
        let copper = NewCopper {
            tracks: vec![Track {
                x1: 0.0,
                y1: 0.0,
                x2: 1.0,
                y2: 0.0,
                width: 0.2,
                layer: "F.Cu".into(),
                net: Some("A \"q\"".into()),
                uuid: None,
            }],
            vias: vec![],
        };
        let text = splice_new_copper(old, &tree, &copper).unwrap();
        assert!(text.contains("(net 1)"), "{text}");
        let reread = parse_sexp(&text).unwrap();
        assert_eq!(
            konnect_sexp::board::tracks(&reread).items[0].net.as_deref(),
            Some("A \"q\"")
        );
        // A net the table lacks is refused rather than written wrong.
        let mut missing = copper.clone();
        missing.tracks[0].net = Some("B".into());
        assert!(splice_new_copper(old, &tree, &missing).is_err());
    }

    #[test]
    fn the_router_is_found_or_refused_with_instructions() {
        let none = |_: &str| None;
        let missing = locate_router(None, None, none).unwrap_err();
        assert!(missing.contains("git clone"), "{missing}");

        let dir = tempfile::tempdir().unwrap();
        let not_krt = locate_router(Some(dir.path()), None, none).unwrap_err();
        assert!(not_krt.contains("route.py"), "{not_krt}");
        std::fs::write(dir.path().join("route.py"), "").unwrap();
        std::fs::write(dir.path().join("qfn_fanout.py"), "").unwrap();
        let unbuilt = locate_router(Some(dir.path()), None, none).unwrap_err();
        assert!(unbuilt.contains("build_router.py"), "{unbuilt}");
        std::fs::create_dir(dir.path().join("rust_router")).unwrap();
        std::fs::write(
            dir.path()
                .join("rust_router/grid_router.cpython-312-darwin.so"),
            "",
        )
        .unwrap();
        let found = locate_router(None, None, |name| {
            (name == "KONNECT_KRT_DIR").then(|| dir.path().display().to_string())
        })
        .unwrap();
        assert_eq!(found.python, PathBuf::from("python3"));
        std::fs::create_dir_all(dir.path().join("venv/bin")).unwrap();
        std::fs::write(dir.path().join("venv/bin/python"), "").unwrap();
        let found = locate_router(Some(dir.path()), None, none).unwrap();
        assert_eq!(found.python, dir.path().join("venv/bin/python"));
        assert!(locate_router(Some(dir.path()), Some(Path::new("/no/such/python")), none).is_err());
    }

    #[test]
    fn plan_inputs_check_layers_and_parts() {
        let tree = board_with(&[package(
            "Lib:QFN-56_P0.4mm",
            "U2",
            14,
            0.4,
            &['L', 'R', 'T', 'B'],
        )]);
        let facts = BoardFacts {
            nets: BTreeSet::from(["A".into(), "GND".into()]),
            ..board_facts(&tree)
        };
        let req = request(json!({"board": "/b"})).unwrap();
        let scope = plan_inputs(&req, &facts).unwrap();
        assert_eq!(scope.net_patterns, ["*", "!GND", "!VCC"]);
        assert_eq!(scope.routed_nets, BTreeSet::from(["A".to_string()]));
        assert_eq!(scope.layers, ["F.Cu", "B.Cu"]);
        assert_eq!(scope.escape_parts, ["U2"]);
        let req = request(json!({"board": "/b", "layers": ["B.Cu", "In1.Cu"], "escape_parts": []}))
            .unwrap();
        let scope = plan_inputs(&req, &facts).unwrap();
        assert_eq!(scope.layers, ["In1.Cu", "B.Cu"]);
        assert!(scope.escape_parts.is_empty());
        for bad in [
            json!({"board": "/b", "layers": ["In7.Cu"]}),
            json!({"board": "/b", "escape_parts": ["U99"]}),
            json!({"board": "/b", "nets": ["NOPE*"]}),
        ] {
            assert!(plan_inputs(&request(bad).unwrap(), &facts).is_err());
        }
    }

    #[test]
    fn the_first_json_summary_is_read() {
        let log = "noise\nJSON_SUMMARY: {\"escaped\": 34, \"failed\": 0}\nmore\nJSON_SUMMARY: {\"escaped\": 1}\n";
        assert_eq!(json_summary(log).unwrap()["escaped"], 34);
        assert!(json_summary("nothing").is_none());
    }

    /// End to end on a real board copy, with a real KRT install and kicad-cli;
    /// no KiCad editor is involved. Run with:
    /// `KONNECT_KRT_DIR=… KONNECT_KRT_PYTHON=… KONNECT_AUTOROUTE_E2E_BOARD=…/x.kicad_pcb
    ///  cargo test -p konnect-core --lib autoroute_board -- --ignored --nocapture`.
    /// The board (with its .kicad_pro / .kicad_dru) is copied; the copy is
    /// routed and written back the way a closed board is.
    #[tokio::test]
    #[ignore = "needs KiCadRoutingTools, kicad-cli and a board"]
    async fn routes_a_real_board_copy_end_to_end() {
        let source = PathBuf::from(std::env::var("KONNECT_AUTOROUTE_E2E_BOARD").unwrap());
        let out_dir = PathBuf::from(
            std::env::var("KONNECT_AUTOROUTE_E2E_OUT")
                .unwrap_or_else(|_| std::env::temp_dir().display().to_string()),
        );
        std::fs::create_dir_all(&out_dir).unwrap();
        let board = out_dir.join(source.file_name().unwrap());
        for ext in ["kicad_pcb", "kicad_pro", "kicad_dru"] {
            let from = source.with_extension(ext);
            if from.is_file() {
                std::fs::copy(&from, board.with_extension(ext)).unwrap();
            }
        }
        let started = Instant::now();
        let install = locate_router(None, None, |name| std::env::var(name).ok()).unwrap();
        probe_router(&install).await.unwrap();
        let mut args = json!({"board": board.display().to_string()});
        if let Ok(orderings) = std::env::var("KONNECT_AUTOROUTE_E2E_ORDERINGS") {
            args["orderings"] = json!(orderings.split(',').collect::<Vec<_>>());
        }
        if let Ok(layers) = std::env::var("KONNECT_AUTOROUTE_E2E_LAYERS") {
            args["layers"] = json!(layers.split(',').collect::<Vec<_>>());
        }
        let request = parse_request(&args).unwrap();
        let text = std::fs::read_to_string(&board).unwrap();
        let project = std::fs::read_to_string(board.with_extension("kicad_pro")).ok();
        let rules_text = std::fs::read_to_string(board.with_extension("kicad_dru")).ok();
        let tree = parse_sexp(&text).unwrap();
        let facts = board_facts(&tree);
        let rules = board_rules(project.as_deref(), rules_text.as_deref());
        let settings = resolve_settings(&request, &rules).unwrap();
        let RoutingScope {
            net_patterns,
            routed_nets,
            layers,
            escape_parts: escape,
        } = plan_inputs(&request, &facts).unwrap();
        eprintln!("settings {settings:?}\nlayers {layers:?}\nescape {escape:?}\nfine-pitch {:?}\nnets {} via {net_patterns:?}",
            facts.fine_pitch_parts, routed_nets.len());
        let work = tempfile::tempdir().unwrap();
        let outcome = run_pipeline(
            PipelineInput {
                board_text: text.clone(),
                stem: board.file_stem().unwrap().to_string_lossy().to_string(),
                project,
                rules: rules_text,
                install,
                cli: crate::tools::cli::resolve_cli_executable("kicad-cli"),
                settings,
                fab_overrides: work.path().join("fab_floors.txt"),
                fab_floors: fab_floors(&settings, &rules.minimums),
                net_patterns,
                routed_nets,
                layers,
                escape_parts: escape,
                orderings: request.orderings.clone(),
                time_limit: request.time_limit,
            },
            work.path(),
        )
        .await
        .unwrap();
        eprintln!(
            "escape {}",
            serde_json::to_string_pretty(&outcome.escapes).unwrap()
        );
        eprintln!(
            "orderings {}",
            serde_json::to_string_pretty(&outcome.orderings).unwrap()
        );
        let chosen = outcome.chosen.expect("a scored result");
        eprintln!(
            "chosen {} in {:.1} s total; unconnected before {} after {}: {:?}; new errors {}: {:?}",
            outcome.orderings[chosen].ordering,
            started.elapsed().as_secs_f64(),
            outcome.unconnected_before,
            outcome.unconnected.len(),
            outcome
                .unconnected
                .iter()
                .map(|u| &u.net)
                .collect::<Vec<_>>(),
            outcome.added_errors.len(),
            outcome
                .added_errors
                .iter()
                .map(|e| &e.kind)
                .collect::<Vec<_>>(),
        );
        let routed = splice_new_copper(&text, &tree, &outcome.copper).unwrap();
        konnect_sexp::writer::write_atomic_if_unchanged(&board, &text, &routed).unwrap();
        // A second write against the stale text must be refused.
        assert!(konnect_sexp::writer::write_atomic_if_unchanged(&board, &text, &routed).is_err());
        eprintln!(
            "wrote {} tracks and {} vias to {}",
            outcome.copper.tracks.len(),
            outcome.copper.vias.len(),
            board.display()
        );
    }
}
