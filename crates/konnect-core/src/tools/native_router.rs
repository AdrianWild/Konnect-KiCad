//! `route_board_native` (experimental): a native grid router for a saved
//! `.kicad_pcb`, written to a separate output file.
//!
//! The board is read from its file (`model`), rasterised onto a fine grid
//! whose cells already carry each obstacle grown by the clearance (`grid`),
//! and routed connection by connection with a multi-layer octilinear A*
//! (`search`). A fast sequential pass is followed by negotiated-congestion
//! repair around the failures and a last sequential repair, for several net
//! orderings on their own threads (`planner`). The best result is checked
//! with exact geometry (`check`), any net that breaks a rule is dropped, and
//! the rest is written to a copy of the board (`output`).
//!
//! Differential pairs go first (`pairs`): each leg is routed as one fat
//! centre line and split into its P and N lines (`coupled`), with via pairs,
//! crossovers where P and N must swap sides, and length matching
//! (`pair_tuning`). The pair copper then stands on the board as existing
//! copper for the single-net router, which also routes any leg that could not
//! be routed coupled. Pairs that router finished are length-matched on the
//! final copper (`retune`). `measure` audits the result's pairs.

mod check;
mod coupled;
mod escape;
mod grid;
mod measure;
mod model;
mod output;
mod pair_tuning;
mod pairs;
mod planner;
mod retune;
mod search;

use crate::mcp::protocol::CallToolResult;
use crate::tools::{get_path, invalid_arg, ToolContext, ToolDef};
use planner::{OrderingResult, Rules, Settings};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Default grid pitch in mm.
const DEFAULT_GRID_MM: f64 = 0.05;
/// Default number of net orderings tried side by side.
const DEFAULT_ORDERINGS: usize = 4;
/// Negotiated-congestion rounds in the repair phase.
const NEGOTIATION_ROUNDS: usize = 10;
/// The most A* states one connection may expand.
const EXPANSION_LIMIT: u64 = 1_500_000;
/// Default skew (per pair and per channel) above which the shorter line of
/// a pair is lengthened, in mm.
const DEFAULT_MAX_SKEW_MM: f64 = 0.5;
/// Most passes of length matching on the final copper.
const RETUNE_PASSES: usize = 3;

/// Rules from the project: the Default netclass and the board minimums of
/// the `.kicad_pro`, overridden by unconditional rules in the `.kicad_dru`.
fn project_rules(board: &Path) -> Rules {
    let mut rules = Rules {
        track: 0.2,
        clearance: 0.2,
        via_size: 0.6,
        via_drill: 0.3,
        edge_clearance: 0.5,
        hole_clearance: 0.25,
        hole_to_hole: 0.25,
    };
    if let Some(project) = std::fs::read_to_string(board.with_extension("kicad_pro"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    {
        let default_class = project["net_settings"]["classes"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|class| class["name"].as_str() == Some("Default"));
        if let Some(class) = default_class {
            let set = |slot: &mut f64, field: &str| {
                if let Some(v) = class[field].as_f64().filter(|v| *v > 0.0) {
                    *slot = v;
                }
            };
            set(&mut rules.track, "track_width");
            set(&mut rules.clearance, "clearance");
            set(&mut rules.via_size, "via_diameter");
            set(&mut rules.via_drill, "via_drill");
        }
        let minimums = &project["board"]["design_settings"]["rules"];
        let set = |slot: &mut f64, field: &str| {
            if let Some(v) = minimums[field].as_f64().filter(|v| *v > 0.0) {
                *slot = v;
            }
        };
        set(&mut rules.edge_clearance, "min_copper_edge_clearance");
        set(&mut rules.hole_clearance, "min_hole_clearance");
        set(&mut rules.hole_to_hole, "min_hole_to_hole");
    }
    if let Some(tree) = std::fs::read_to_string(board.with_extension("kicad_dru"))
        .ok()
        .and_then(|text| konnect_sexp::parse_sexp(&format!("(rules {text})")).ok())
    {
        for rule in tree.find_all("rule") {
            if rule.find("condition").is_some() || rule.find("layer").is_some() {
                continue;
            }
            for constraint in rule.find_all("constraint") {
                let Some(kind) = constraint.get(1).and_then(|k| k.as_str()) else {
                    continue;
                };
                let Some(min) = constraint
                    .find("min")
                    .and_then(|m| m.get(1)?.as_str())
                    .and_then(|v| v.trim_end_matches("mm").parse::<f64>().ok())
                else {
                    continue;
                };
                match kind {
                    "clearance" => rules.clearance = rules.clearance.max(min),
                    "edge_clearance" => rules.edge_clearance = min,
                    "hole_clearance" => rules.hole_clearance = min,
                    "hole_to_hole" => rules.hole_to_hole = min,
                    _ => {}
                }
            }
        }
    }
    rules
}

/// Differential pair sizes from the project's Default netclass: the gap,
/// the line width and the gap between a via pair's vias, when set.
fn project_pair_sizes(board: &Path) -> (Option<f64>, Option<f64>, Option<f64>) {
    let Some(project) = std::fs::read_to_string(board.with_extension("kicad_pro"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    else {
        return (None, None, None);
    };
    let class = project["net_settings"]["classes"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|class| class["name"].as_str() == Some("Default"));
    let field = |name: &str| class.and_then(|c| c[name].as_f64()).filter(|v| *v > 0.0);
    (
        field("diff_pair_gap"),
        field("diff_pair_width"),
        field("diff_pair_via_gap"),
    )
}

/// Read the `pairs` argument: `"auto"` (default), `"off"`, or a list of
/// `[P, N]` net names.
fn pair_mode(args: &Value) -> Result<pairs::PairMode, CallToolResult> {
    let refusal = || {
        invalid_arg(
            "pairs",
            "must be \"auto\", \"off\" or a list of [P net, N net]",
        )
    };
    match args.get("pairs") {
        None | Some(Value::Null) => Ok(pairs::PairMode::Auto),
        Some(Value::String(word)) => match word.as_str() {
            "auto" => Ok(pairs::PairMode::Auto),
            "off" => Ok(pairs::PairMode::Off),
            _ => Err(refusal()),
        },
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item.as_array().map(Vec::as_slice) {
                Some([Value::String(p), Value::String(n)])
                    if !p.is_empty() && !n.is_empty() && p != n =>
                {
                    Ok((p.clone(), n.clone()))
                }
                _ => Err(refusal()),
            })
            .collect::<Result<Vec<_>, _>>()
            .map(pairs::PairMode::Named),
        Some(_) => Err(refusal()),
    }
}

/// One ordering's result after the exact check, with the nets that broke a
/// rule taken out.
struct Checked {
    result: OrderingResult,
    dropped: Vec<String>,
    violations: Vec<check::Violation>,
    unrouted: usize,
}

/// Check an ordering's copper and drop every net that breaks a rule.
fn checked(
    board: &model::Board,
    rules: &Rules,
    connections: &BTreeMap<String, usize>,
    mut result: OrderingResult,
) -> Checked {
    let violations = check::check(board, rules, &result.tracks, &result.vias);
    let dropped: BTreeSet<String> = violations
        .iter()
        .flat_map(|v| std::iter::once(v.net.clone()).chain(v.other_net.clone()))
        .collect();
    result.tracks.retain(|t| !dropped.contains(&t.net));
    result.vias.retain(|v| !dropped.contains(&v.net));
    let mut unrouted: BTreeMap<String, usize> = result.unrouted.drain(..).collect();
    for net in &dropped {
        unrouted.insert(net.clone(), connections.get(net).copied().unwrap_or(0));
    }
    result.unrouted = unrouted.into_iter().filter(|(_, n)| *n > 0).collect();
    let unrouted = result.unrouted_total();
    Checked {
        result,
        dropped: dropped.into_iter().collect(),
        violations,
        unrouted,
    }
}

/// What a routing run did.
pub(crate) struct NativeRun {
    pub report: Value,
    /// The routed board text, unless nothing was routed.
    pub routed_text: Option<String>,
}

/// Route a board's text with settings; returns the report and routed text.
pub(crate) fn route_text(text: &str, settings: &Settings) -> Result<NativeRun, String> {
    let started = Instant::now();
    // Differential pairs first, coupled; their copper then stands on the
    // board as existing copper for the single nets.
    let original_text = text;
    let original = model::read_board(text)?;
    let pair_plan = pairs::plan_pairs(text, &original, settings)?;
    let pair_outcome = pairs::route_pairs(&original, settings, &pair_plan)?;
    let pair_seconds = started.elapsed().as_secs_f64();
    let staged: String;
    let text: &str = if pair_outcome.tracks.is_empty() && pair_outcome.vias.is_empty() {
        text
    } else {
        let board = model::read_board(text)?;
        let first = board.copper.first().cloned().unwrap_or_default();
        let last = board.copper.last().cloned().unwrap_or_default();
        staged = output::add_copper(
            text,
            &pair_outcome.tracks,
            &pair_outcome.vias,
            &first,
            &last,
        )?;
        &staged
    };

    let single_started = Instant::now();
    let board = model::read_board(text)?;
    let prep = planner::prepare(&board, settings)?;
    let setup = single_started.elapsed().as_secs_f64();
    let connections = prep.connections_by_net();

    let routing_started = Instant::now();
    let results = planner::route_all(&prep, settings.orderings, settings.negotiation_rounds);
    let routing = routing_started.elapsed().as_secs_f64();

    let check_started = Instant::now();
    let mut checked: Vec<Checked> = results
        .into_iter()
        .map(|r| checked(&board, &settings.rules, &connections, r))
        .collect();
    let check_seconds = check_started.elapsed().as_secs_f64();
    let orderings: Vec<Value> = checked
        .iter()
        .map(|c| {
            json!({
                "ordering": c.result.name,
                "stages": c.result.stages.iter().map(|s| json!({
                    "stage": s.stage,
                    "seconds": round3(s.seconds),
                    "unrouted": s.unrouted,
                    "vias": s.vias,
                    "expanded": s.expanded,
                })).collect::<Vec<_>>(),
                "unrouted_after_check": c.unrouted,
                "nets_dropped_by_check": c.dropped,
                "vias": c.result.vias.len(),
                "length_mm": round3(c.result.length()),
            })
        })
        .collect();
    let best = (0..checked.len())
        .min_by(|&a, &b| {
            let (x, y) = (&checked[a], &checked[b]);
            x.unrouted
                .cmp(&y.unrouted)
                .then(x.result.vias.len().cmp(&y.result.vias.len()))
                .then(x.result.length().total_cmp(&y.result.length()))
        })
        .ok_or("no ordering ran")?;
    let chosen = checked.swap_remove(best);

    let write_started = Instant::now();
    let first = board.copper.first().cloned().unwrap_or_default();
    let last = board.copper.last().cloned().unwrap_or_default();
    // All new copper, pairs first, on the original board's text.
    let mut tracks = pair_outcome.tracks.clone();
    tracks.extend(chosen.result.tracks.iter().cloned());
    let mut vias = pair_outcome.vias.clone();
    vias.extend(chosen.result.vias.iter().cloned());
    // Pairs the single-net router finished are length-matched now, on the
    // final copper.
    let retune_started = Instant::now();
    let mut retuned = Vec::new();
    if settings.pairs.retune && !pair_outcome.fallback_pairs.is_empty() {
        // Passes while one still shortens some skew.
        for _ in 0..RETUNE_PASSES {
            let pass = retune::retune(
                original_text,
                &original,
                &settings.rules,
                &mut tracks,
                &vias,
                &pair_plan,
                &pair_outcome.fallback_pairs,
                settings.pairs.max_skew,
            );
            let improved = pass["targets"].as_array().is_some_and(|targets| {
                targets
                    .iter()
                    .any(|t| t["skew_after_mm"].as_f64() < t["skew_before_mm"].as_f64())
            });
            retuned.push(pass);
            if !improved {
                break;
            }
        }
    }
    let retune_seconds = retune_started.elapsed().as_secs_f64();
    let routed_text = if tracks.is_empty() && vias.is_empty() {
        None
    } else {
        Some(output::add_copper(
            original_text,
            &tracks,
            &vias,
            &first,
            &last,
        )?)
    };
    let write_seconds = write_started.elapsed().as_secs_f64() - retune_seconds;
    // The pairs as routed, measured on the result: skew per pair and per
    // channel end to end, and how much of each runs coupled.
    let pair_quality = match (&settings.pairs.mode, &routed_text) {
        (pairs::PairMode::Off, _) | (_, None) => Value::Null,
        (mode, Some(routed)) => {
            let explicit = match mode {
                pairs::PairMode::Named(list) => Some(list.clone()),
                _ => None,
            };
            let shape = pairs::pair_shape(&settings.rules, &settings.pairs);
            measure::audit_pairs(
                routed,
                explicit,
                settings.pairs.max_skew,
                shape.track + shape.gap,
            )
            .unwrap_or_else(|e| json!({ "error": e }))
        }
    };

    let report = json!({
        "experimental": true,
        "grid": {
            "step_mm": prep.grid.step,
            "cells_x": prep.grid.nx,
            "cells_y": prep.grid.ny,
            "routing_layers": settings.layers,
        },
        "rules": {
            "track_mm": settings.rules.track,
            "clearance_mm": settings.rules.clearance,
            "via_size_mm": settings.rules.via_size,
            "via_drill_mm": settings.rules.via_drill,
            "edge_clearance_mm": settings.rules.edge_clearance,
            "hole_clearance_mm": settings.rules.hole_clearance,
            "hole_to_hole_mm": settings.rules.hole_to_hole,
        },
        "nets": prep.net_count(),
        "connections": prep.connection_total(),
        "escape_stubs": prep.stub_count,
        "unrouted_connections": chosen.unrouted,
        "unrouted_nets": chosen.result.unrouted.iter()
            .map(|(net, n)| json!({"net": net, "connections": n})).collect::<Vec<_>>(),
        "tracks": chosen.result.tracks.len(),
        "vias": chosen.result.vias.len(),
        "length_mm": round3(chosen.result.length()),
        "chosen_ordering": chosen.result.name,
        "nets_dropped_by_check": chosen.dropped,
        "violations_found_by_check": chosen.violations.iter().take(20).map(|v| json!({
            "net": v.net, "other_net": v.other_net, "what": v.what,
            "x": round3(v.at.0), "y": round3(v.at.1),
        })).collect::<Vec<_>>(),
        "orderings": orderings,
        "skipped_nets": prep.skipped.iter()
            .map(|(net, why)| json!({"net": net, "reason": why})).collect::<Vec<_>>(),
        "pads_without_grid_cell": prep.unreachable_pads,
        "pairs": pair_outcome.report,
        "pairs_retuned_after_single_nets": retuned,
        "pair_quality": pair_quality,
        "seconds": {
            "pairs": round3(pair_seconds),
            "retune": round3(retune_seconds),
            "setup": round3(setup),
            "routing": round3(routing),
            "check": round3(check_seconds),
            "write": round3(write_seconds),
            "total": round3(started.elapsed().as_secs_f64()),
        },
    });
    Ok(NativeRun {
        report,
        routed_text,
    })
}

/// Round to three decimals for the report.
fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

/// The nets routed by default: every net with two or more pads that does
/// not own a copper pour.
fn default_nets(board: &model::Board) -> BTreeSet<String> {
    let mut count: BTreeMap<&str, usize> = BTreeMap::new();
    for pad in &board.pads {
        if let Some(net) = pad.net.as_deref() {
            *count.entry(net).or_default() += 1;
        }
    }
    count
        .into_iter()
        .filter(|(net, n)| *n >= 2 && !board.pour_nets.contains(*net))
        .map(|(net, _)| net.to_string())
        .collect()
}

/// Read a list of non-empty strings from an argument.
fn string_list(args: &Value, field: &str) -> Result<Option<Vec<String>>, CallToolResult> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item.as_str() {
                Some(s) if !s.is_empty() => Ok(s.to_string()),
                _ => Err(invalid_arg(field, "must be a list of names")),
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(_) => Err(invalid_arg(field, "must be a list of names")),
    }
}

/// The `route_board_native` tool.
async fn handle_route_board_native(
    args: &Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board_path = get_path(args, "board")?;
    let dry_run = args["dry_run"].as_bool().unwrap_or(false);
    let output_path = args["output"].as_str().map(PathBuf::from);
    if !dry_run {
        let Some(out) = &output_path else {
            return Ok(invalid_arg("output", "is required unless dry_run is true"));
        };
        if out.extension().and_then(|e| e.to_str()) != Some("kicad_pcb") {
            return Ok(invalid_arg("output", "must end in .kicad_pcb"));
        }
        let same = match (
            std::fs::canonicalize(&board_path),
            std::fs::canonicalize(out),
        ) {
            (Ok(a), Ok(b)) => a == b,
            _ => board_path == *out,
        };
        if same {
            return Ok(invalid_arg(
                "output",
                "must differ from board: this experimental router never writes over the board",
            ));
        }
    }
    let nets = match string_list(args, "nets") {
        Ok(n) => n,
        Err(refusal) => return Ok(refusal),
    };
    let layers = match string_list(args, "layers") {
        Ok(l) => l,
        Err(refusal) => return Ok(refusal),
    };
    let step = args["grid"].as_f64().unwrap_or(DEFAULT_GRID_MM);
    if !(0.01..=0.5).contains(&step) {
        return Ok(invalid_arg("grid", "must be between 0.01 and 0.5 mm"));
    }
    let orderings = args["orderings"]
        .as_u64()
        .unwrap_or(DEFAULT_ORDERINGS as u64);
    if !(1..=8).contains(&orderings) {
        return Ok(invalid_arg("orderings", "must be from 1 to 8"));
    }
    let mut rules = project_rules(&board_path);
    if let Some(sizes) = args.get("sizes").filter(|s| !s.is_null()) {
        for (field, slot) in [
            ("track", &mut rules.track),
            ("clearance", &mut rules.clearance),
            ("via_size", &mut rules.via_size),
            ("via_drill", &mut rules.via_drill),
            ("edge_clearance", &mut rules.edge_clearance),
            ("hole_clearance", &mut rules.hole_clearance),
            ("hole_to_hole", &mut rules.hole_to_hole),
        ] {
            if let Some(value) = sizes.get(field).and_then(Value::as_f64) {
                if value <= 0.0 && field != "edge_clearance" {
                    return Ok(invalid_arg("sizes", &format!("{field} must be positive")));
                }
                *slot = value;
            }
        }
    }
    let escape_mode = match args.get("escape").and_then(Value::as_str) {
        None | Some("late_stubs") => planner::EscapeMode::LateStubs,
        Some("off") => planner::EscapeMode::Off,
        Some("stubs") => planner::EscapeMode::Stubs,
        Some("flow") => planner::EscapeMode::Flow,
        Some(_) => {
            return Ok(invalid_arg(
                "escape",
                "must be \"late_stubs\", \"stubs\", \"flow\" or \"off\"",
            ))
        }
    };
    let mode = match pair_mode(args) {
        Ok(mode) => mode,
        Err(refusal) => return Ok(refusal),
    };
    let (project_gap, project_width, project_via_gap) = project_pair_sizes(&board_path);
    let positive = |field: &str| -> Result<Option<f64>, CallToolResult> {
        match args.get(field) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => match value.as_f64() {
                Some(v) if v.is_finite() && v > 0.0 => Ok(Some(v)),
                _ => Err(invalid_arg(
                    field,
                    "must be a positive number of millimetres",
                )),
            },
        }
    };
    let (gap, max_skew) = match (positive("pair_gap_mm"), positive("max_skew_mm")) {
        (Ok(gap), Ok(skew)) => (gap, skew),
        (Err(refusal), _) | (_, Err(refusal)) => return Ok(refusal),
    };
    let pair_settings = pairs::PairSettings {
        mode,
        gap: gap.or(project_gap).unwrap_or(rules.clearance.max(0.15)),
        via_gap: project_via_gap.unwrap_or(rules.clearance),
        max_skew: max_skew.unwrap_or(DEFAULT_MAX_SKEW_MM),
        width: project_width,
        ..pairs::PairSettings::off()
    };
    if rules.via_drill >= rules.via_size {
        return Ok(invalid_arg(
            "sizes",
            "via_drill must be smaller than via_size",
        ));
    }

    let outcome = tokio::task::spawn_blocking(move || -> Result<(Value, bool), String> {
        let text = std::fs::read_to_string(&board_path)
            .map_err(|e| format!("cannot read {}: {e}", board_path.display()))?;
        let board = model::read_board(&text)?;
        let layers = layers.unwrap_or_else(|| board.copper.clone());
        let nets: BTreeSet<String> = match nets {
            Some(list) => list.into_iter().collect(),
            None => default_nets(&board),
        };
        drop(board);
        let settings = Settings {
            rules,
            step,
            layers,
            nets,
            orderings: orderings as usize,
            negotiation_rounds: NEGOTIATION_ROUNDS,
            escape: escape_mode,
            expansion_limit: EXPANSION_LIMIT,
            pairs: pair_settings,
        };
        let run = route_text(&text, &settings)?;
        let mut report = run.report;
        let mut written = false;
        if let (false, Some(out), Some(routed)) = (dry_run, &output_path, &run.routed_text) {
            std::fs::write(out, routed)
                .map_err(|e| format!("cannot write {}: {e}", out.display()))?;
            // Rules travel with the copy so DRC there checks the same rules.
            for extension in ["kicad_pro", "kicad_dru"] {
                let from = board_path.with_extension(extension);
                let to = out.with_extension(extension);
                if from.exists() && !to.exists() {
                    let _ = std::fs::copy(&from, &to);
                }
            }
            written = true;
            report["output"] = json!(out.display().to_string());
        }
        report["written"] = json!(written);
        report["dry_run"] = json!(dry_run);
        Ok((report, written))
    })
    .await?;
    match outcome {
        Ok((mut report, written)) => {
            report["next"] = json!(if written {
                "Open the output copy and run DRC on it (zones need a refill); review before \
                 copying anything into the real board"
            } else {
                "Nothing was written; pass output (and dry_run false) to write a routed copy"
            });
            Ok(CallToolResult::json(&report))
        }
        Err(reason) => Ok(CallToolResult::error(format!(
            "route_board_native refused: {reason}"
        ))),
    }
}

/// Tools defined in this module, registered by the toolset that owns them.
pub(crate) fn tools() -> Vec<ToolDef> {
    vec![crate::tool!(
        "route_board_native",
        "EXPERIMENTAL native autorouter. Routes the nets of a saved .kicad_pcb file on a fine \
         grid: multi-layer octilinear A* with through vias, a fast sequential pass, then \
         negotiated-congestion (PathFinder) repair around the failures and a final repair \
         pass. Several net orderings run on threads and the best is kept; orderings 5-8 also \
         reserve straight escape stubs out of fine-pitch pads. Every result is checked with \
         exact geometry against clearance, hole, edge and rule-area rules; nets that break one \
         are left unrouted. Reads the file on disk (save first) and never writes the board \
         itself: the routed copy goes to `output`, with the project's .kicad_pro and \
         .kicad_dru copied beside it. Defaults: nets with two or more pads that own no copper \
         pour; every copper layer (pass `layers` to keep tracks off plane layers); sizes from \
         the Default netclass and the project's rules. Differential pairs (found by name and \
         followed through AC-coupling capacitors, or given in `pairs`) are routed first as \
         coupled pairs: the centre line as one fat track, split into P and N at the \
         netclass's diff_pair_gap with via pairs side by side, P on the side its pads are on \
         (a crossover via pair where the pad order swaps between the ends), then the shorter \
         line of a pair or channel over `max_skew_mm` gets 45-degree bumps where there is \
         room; a leg that cannot be routed coupled is routed as two single nets and \
         reported, and pairs finished by the single-net router are length-matched on the \
         final copper. Only through vias, one width for every single net; no arcs. Run DRC on the \
         copy before using it.",
        json!({
            "type": "object",
            "properties": {
                "board": { "type": "string", "description": "Path to the saved .kicad_pcb file" },
                "output": { "type": "string", "description": "Where to write the routed copy (.kicad_pcb, not the board itself); required unless dry_run" },
                "nets": { "type": "array", "items": { "type": "string" }, "description": "Nets to route (default: nets with 2+ pads that own no copper pour)" },
                "layers": { "type": "array", "items": { "type": "string" }, "description": "Copper layers to route on, e.g. [\"F.Cu\", \"In2.Cu\", \"B.Cu\"] (default: all)" },
                "sizes": {
                    "type": "object",
                    "description": "Rules in mm (default: the project's Default netclass and rules)",
                    "properties": {
                        "track": { "type": "number" },
                        "clearance": { "type": "number" },
                        "via_size": { "type": "number" },
                        "via_drill": { "type": "number" },
                        "edge_clearance": { "type": "number" },
                        "hole_clearance": { "type": "number" },
                        "hole_to_hole": { "type": "number" }
                    }
                },
                "grid": { "type": "number", "default": 0.05, "description": "Grid pitch in mm" },
                "pairs": {
                    "description": "Differential pairs to route coupled: \"auto\" (default: by net name, followed through series capacitors), \"off\", or a list of [P net, N net]",
                    "oneOf": [
                        { "type": "string", "enum": ["auto", "off"] },
                        { "type": "array", "items": { "type": "array", "items": { "type": "string" }, "minItems": 2, "maxItems": 2 } }
                    ]
                },
                "pair_gap_mm": { "type": "number", "description": "Gap between P and N (default: the Default netclass's diff_pair_gap)" },
                "max_skew_mm": { "type": "number", "default": 0.5, "description": "Skew per pair and per channel (end to end through capacitors) above which the shorter line is lengthened with bumps" },
                "escape": { "type": "string", "enum": ["late_stubs", "stubs", "flow", "off"], "default": "late_stubs", "description": "Escapes out of fine-pitch parts: straight stubs on orderings 5-8 (late_stubs), straight stubs on every ordering (stubs), all pins of a part at once by min-cost flow (flow), or none" },
                "orderings": { "type": "integer", "default": 4, "minimum": 1, "maximum": 8, "description": "Net orderings tried in parallel; the best is kept" },
                "dry_run": { "type": "boolean", "default": false, "description": "Route and report without writing anything" }
            },
            "required": ["board"]
        }),
        |args, ctx| async move { handle_route_board_native(args, ctx).await }
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_a_synthetic_board_end_to_end() {
        let text = planner::tests::board_text(
            &(planner::tests::smd("A", (3.0, 5.0), "N")
                + &planner::tests::smd("B", (17.0, 5.0), "N")
                + &planner::tests::smd("C", (10.0, 1.5), "M")
                + &planner::tests::smd("D", (10.0, 8.5), "M")),
        );
        let board = model::read_board(&text).unwrap();
        let mut settings = planner::tests::settings(&[], &["F.Cu", "B.Cu"]);
        settings.nets = default_nets(&board);
        assert_eq!(settings.nets.len(), 2);
        settings.orderings = 2;
        let run = route_text(&text, &settings).unwrap();
        assert_eq!(run.report["unrouted_connections"], 0);
        assert_eq!(run.report["nets_dropped_by_check"], json!([]));
        let routed = run.routed_text.unwrap();
        let again = model::read_board(&routed).unwrap();
        assert!(!again.tracks.is_empty());
        assert!(check::check(&again, &settings.rules, &[], &[]).is_empty());
    }

    #[test]
    fn reads_rules_from_project_files() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("b.kicad_pcb");
        std::fs::write(
            board.with_extension("kicad_pro"),
            r#"{"net_settings":{"classes":[{"name":"Default","track_width":0.12,"clearance":0.1,"via_diameter":0.5,"via_drill":0.2}]},
               "board":{"design_settings":{"rules":{"min_copper_edge_clearance":0.5,"min_hole_clearance":0.25,"min_hole_to_hole":0.25}}}}"#,
        )
        .unwrap();
        std::fs::write(
            board.with_extension("kicad_dru"),
            "(version 1)\n(rule \"e\" (constraint edge_clearance (min 0.3mm)))\n(rule \"c\" (condition \"A.NetName == 'X'\") (constraint clearance (min 1mm)))",
        )
        .unwrap();
        let rules = project_rules(&board);
        assert_eq!(rules.track, 0.12);
        assert_eq!(rules.via_drill, 0.2);
        assert_eq!(rules.edge_clearance, 0.3);
        assert_eq!(rules.clearance, 0.1);
    }

    fn context() -> ToolContext {
        ToolContext::new(
            crate::tools::ServerConfig {
                kicad_cli: String::new(),
                kicad_binary: String::new(),
                ipc_address: String::new(),
                project_dir: None,
                jlcpcb_db_path: None,
                auto_load_toolsets: false,
                eager_toolsets: false,
            },
            std::sync::Arc::new(crate::router::ToolRouter::new()),
        )
    }

    fn text_of(result: &CallToolResult) -> String {
        match result.content.first() {
            Some(crate::mcp::protocol::ToolContent::Text { text }) => text.clone(),
            other => panic!("expected text, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_tool_writes_a_routed_copy_and_never_the_board() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("b.kicad_pcb");
        let text = planner::tests::board_text(
            &(planner::tests::smd("A", (3.0, 5.0), "N")
                + &planner::tests::smd("B", (17.0, 5.0), "N")),
        );
        std::fs::write(&board, &text).unwrap();
        let out = dir.path().join("routed").join("b.kicad_pcb");
        std::fs::create_dir_all(out.parent().unwrap()).unwrap();
        let ctx = context();
        let args = json!({
            "board": board, "output": out, "grid": 0.1, "orderings": 2,
            "sizes": {"track": 0.2, "clearance": 0.2, "edge_clearance": 0.3},
        });
        let result = handle_route_board_native(&args, &ctx).await.unwrap();
        assert!(!result.is_error, "{}", text_of(&result));
        let report: Value = serde_json::from_str(&text_of(&result)).unwrap();
        assert_eq!(report["unrouted_connections"], 0);
        assert_eq!(report["written"], true);
        assert_eq!(std::fs::read_to_string(&board).unwrap(), text);
        assert!(std::fs::read_to_string(&out).unwrap().contains("(segment"));

        let same = json!({"board": board, "output": board});
        assert!(
            handle_route_board_native(&same, &ctx)
                .await
                .unwrap()
                .is_error
        );
        let dry = json!({"board": board, "dry_run": true, "grid": 0.1});
        let result = handle_route_board_native(&dry, &ctx).await.unwrap();
        let report: Value = serde_json::from_str(&text_of(&result)).unwrap();
        assert_eq!(report["written"], false);
        assert_eq!(tools()[0].name, "route_board_native");
    }

    /// Route the benchmark board named by `NATIVE_ROUTER_BENCH` (a
    /// .kicad_pcb) into the folder `NATIVE_ROUTER_OUT`. Run with
    /// `cargo test --release ... native_router::tests::bench -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn bench() {
        let (Ok(input), Ok(out)) = (
            std::env::var("NATIVE_ROUTER_BENCH"),
            std::env::var("NATIVE_ROUTER_OUT"),
        ) else {
            eprintln!("set NATIVE_ROUTER_BENCH and NATIVE_ROUTER_OUT");
            return;
        };
        let env = |name: &str, default: &str| std::env::var(name).unwrap_or(default.into());
        let text = std::fs::read_to_string(&input).unwrap();
        let board = model::read_board(&text).unwrap();
        let excluded: BTreeSet<String> = env(
            "NATIVE_ROUTER_EXCLUDE",
            "GND,VCC_1V2,VCC_3V3,VCC_5V,/SATA_Bridge/JMS_1V2,/SD_Reader/GL_3V3",
        )
        .split(',')
        .map(str::to_string)
        .collect();
        let nets = default_nets(&board)
            .into_iter()
            .filter(|n| !excluded.contains(n))
            .collect();
        let settings = Settings {
            rules: Rules {
                track: 0.12,
                clearance: 0.1,
                via_size: 0.5,
                via_drill: 0.2,
                edge_clearance: 0.3,
                hole_clearance: 0.2,
                hole_to_hole: 0.25,
            },
            step: env("NATIVE_ROUTER_GRID", "0.05").parse().unwrap(),
            layers: env("NATIVE_ROUTER_LAYERS", "F.Cu,In2.Cu,B.Cu")
                .split(',')
                .map(str::to_string)
                .collect(),
            nets,
            orderings: env("NATIVE_ROUTER_ORDERINGS", "4").parse().unwrap(),
            negotiation_rounds: env("NATIVE_ROUTER_ROUNDS", "10").parse().unwrap(),
            escape: match env("NATIVE_ROUTER_ESCAPE", "late").as_str() {
                "off" => planner::EscapeMode::Off,
                "stubs" => planner::EscapeMode::Stubs,
                "flow" => planner::EscapeMode::Flow,
                _ => planner::EscapeMode::LateStubs,
            },
            expansion_limit: EXPANSION_LIMIT,
            pairs: pairs::PairSettings {
                mode: if env("NATIVE_ROUTER_PAIRS", "auto") == "off" {
                    pairs::PairMode::Off
                } else {
                    pairs::PairMode::Auto
                },
                gap: 0.15,
                via_gap: env("NATIVE_ROUTER_VIA_GAP", "0.25").parse().unwrap(),
                max_skew: env("NATIVE_ROUTER_MAX_SKEW", "0.5").parse().unwrap(),
                width: Some(0.12),
                dogleg_short: env("NATIVE_ROUTER_DOGLEG", "1") == "1",
                directional_sites: env("NATIVE_ROUTER_DIRECTIONAL", "1") == "1",
                rip_up: env("NATIVE_ROUTER_RIPUP", "0") == "1",
                orderings: env("NATIVE_ROUTER_PAIR_ORDERINGS", "1").parse().unwrap(),
                open_fan_outs: env("NATIVE_ROUTER_OPEN_FANOUTS", "0") == "1",
                retune: env("NATIVE_ROUTER_RETUNE", "1") == "1",
            },
        };
        let run = route_text(&text, &settings).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        let target = Path::new(&out).join(Path::new(&input).file_name().unwrap());
        std::fs::write(&target, run.routed_text.unwrap_or(text)).unwrap();
        println!("{}", serde_json::to_string_pretty(&run.report).unwrap());
        let routed = std::fs::read_to_string(&target).unwrap();
        let max_skew: f64 = env("NATIVE_ROUTER_MAX_SKEW", "0.5").parse().unwrap();
        let audit = measure::audit_pairs(&routed, None, max_skew, 0.27).unwrap();
        println!(
            "PAIR AUDIT {}",
            serde_json::to_string_pretty(&audit).unwrap()
        );
    }

    /// Print the pairs, legs and twists `diff_pair_order` finds on the
    /// benchmark board.
    #[test]
    #[ignore]
    fn pair_survey() {
        let Ok(input) = std::env::var("NATIVE_ROUTER_BENCH") else {
            return;
        };
        let text = std::fs::read_to_string(&input).unwrap();
        let tree = konnect_sexp::parse_sexp(&text).unwrap();
        let index = konnect_sexp::board::PcbConnectivityIndex::build(&tree);
        let pads = crate::tools::diff_pair_order::net_pads(&index);
        let outlines = konnect_sexp::board::footprint_courtyards(&tree)
            .items
            .into_iter()
            .filter_map(|c| Some((c.reference?, c.bbox)))
            .collect::<crate::tools::diff_pair_order::Outlines>();
        let report = crate::tools::diff_pair_order::check(&pads, &outlines, None);
        for pair in &report.pairs {
            println!("PAIR {pair}");
        }
        for leg in &report.legs {
            println!(
                "LEG {} {}/{} {:?} -> {:?}",
                leg.pair, leg.p_net, leg.n_net, leg.from_pins, leg.to_pins
            );
        }
        for t in &report.twisted {
            println!("TWISTED {t}");
        }
        for t in &report.one_site {
            println!("ONE SITE {t}");
        }
        println!("links {}", report.links.len());
    }
}
