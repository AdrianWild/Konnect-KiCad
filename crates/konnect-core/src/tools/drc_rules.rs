//! Custom DRC rules (`.kicad_dru`) and rule severities (`.kicad_pro`).
//!
//! Both are plain project files that KiCad reads when it runs a check, so
//! these tools edit files: the `.kicad_dru` beside the board for custom rules,
//! and the `.kicad_pro` for severities. Severities are refused while KiCad
//! holds the board, because its next save rewrites the project file from its
//! own copy; the custom-rules file is KiCad's to read, not to rewrite.
//!
//! The tools are registered in the `verification` toolset.

use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::{get_path, invalid_arg, require_str, ToolContext, ToolDef};
use konnect_sexp::writer::write_atomic;
use serde_json::{json, Value};

/// Constraint types whose `min`/`opt`/`max` are lengths in mm.
const LENGTH_CONSTRAINTS: &[&str] = &[
    "annular_width",
    "clearance",
    "connection_width",
    "courtyard_clearance",
    "creepage",
    "diff_pair_gap",
    "diff_pair_uncoupled",
    "edge_clearance",
    "hole_clearance",
    "hole_size",
    "hole_to_hole",
    "length",
    "physical_clearance",
    "physical_hole_clearance",
    "silk_clearance",
    "skew",
    "text_height",
    "text_thickness",
    "thermal_relief_gap",
    "thermal_spoke_width",
    "track_width",
    "track_segment_length",
    "via_diameter",
];
/// Constraint types whose values are plain counts.
const COUNT_CONSTRAINTS: &[&str] = &["via_count", "min_resolved_spokes"];
/// Constraint types whose values are angles in degrees.
const ANGLE_CONSTRAINTS: &[&str] = &["track_angle"];
/// Item types a `disallow` constraint can name.
const DISALLOW_ITEMS: &[&str] = &[
    "track",
    "via",
    "micro_via",
    "buried_via",
    "pad",
    "zone",
    "text",
    "graphic",
    "hole",
    "footprint",
];

/// KiCad 10's DRC checks, as a project file it saves lists them.
const DRC_CHECKS: &[&str] = &[
    "annular_width",
    "clearance",
    "connection_width",
    "copper_edge_clearance",
    "copper_sliver",
    "courtyards_overlap",
    "creepage",
    "diff_pair_gap_out_of_range",
    "diff_pair_uncoupled_length_too_long",
    "drill_out_of_range",
    "duplicate_footprints",
    "extra_footprint",
    "footprint",
    "footprint_filters_mismatch",
    "footprint_symbol_field_mismatch",
    "footprint_symbol_mismatch",
    "footprint_type_mismatch",
    "hole_clearance",
    "hole_to_hole",
    "holes_co_located",
    "invalid_outline",
    "isolated_copper",
    "item_on_disabled_layer",
    "items_not_allowed",
    "length_out_of_range",
    "lib_footprint_issues",
    "lib_footprint_mismatch",
    "malformed_courtyard",
    "microvia_drill_out_of_range",
    "mirrored_text_on_front_layer",
    "missing_courtyard",
    "missing_footprint",
    "missing_tuning_profile",
    "net_conflict",
    "nonmirrored_text_on_back_layer",
    "npth_inside_courtyard",
    "padstack",
    "pth_inside_courtyard",
    "shorting_items",
    "silk_edge_clearance",
    "silk_over_copper",
    "silk_overlap",
    "skew_out_of_range",
    "solder_mask_bridge",
    "starved_thermal",
    "text_height",
    "text_on_edge_cuts",
    "text_thickness",
    "through_hole_pad_without_hole",
    "too_many_vias",
    "track_angle",
    "track_dangling",
    "track_not_centered_on_via",
    "track_on_post_machined_layer",
    "track_segment_length",
    "track_width",
    "tracks_crossing",
    "tuning_profile_track_geometries",
    "unconnected_items",
    "unresolved_variable",
    "via_dangling",
    "zones_intersect",
];

/// KiCad 10's ERC checks, as a project file it saves lists them.
const ERC_CHECKS: &[&str] = &[
    "bus_definition_conflict",
    "bus_entry_needed",
    "bus_to_bus_conflict",
    "bus_to_net_conflict",
    "different_unit_footprint",
    "different_unit_net",
    "duplicate_reference",
    "duplicate_sheet_names",
    "endpoint_off_grid",
    "extra_units",
    "field_name_whitespace",
    "footprint_filter",
    "footprint_link_issues",
    "four_way_junction",
    "ground_pin_not_ground",
    "hier_label_mismatch",
    "isolated_pin_label",
    "label_dangling",
    "label_multiple_wires",
    "lib_symbol_issues",
    "lib_symbol_mismatch",
    "missing_bidi_pin",
    "missing_input_pin",
    "missing_power_pin",
    "missing_unit",
    "multiple_net_names",
    "net_not_bus_member",
    "no_connect_connected",
    "no_connect_dangling",
    "pin_not_connected",
    "pin_not_driven",
    "pin_to_pin",
    "power_pin_not_driven",
    "same_local_global_label",
    "same_local_global_power",
    "similar_label_and_power",
    "similar_labels",
    "similar_power",
    "simulation_model_issue",
    "single_global_label",
    "stacked_pin_name",
    "unannotated",
    "unconnected_wire_endpoint",
    "undefined_netclass",
    "unit_value_mismatch",
    "unresolved_variable",
    "wire_dangling",
];

pub(crate) fn tools() -> Vec<ToolDef> {
    vec![
        tool!(
            "list_custom_drc_rules",
            "List the custom DRC rules in the .kicad_dru beside the board: each rule's name \
             and its text. KiCad applies these on top of the board's design rules whenever \
             it runs DRC — unless one of them does not parse, in which case KiCad silently \
             ignores them all. With `verify` (the default) the file is checked with KiCad \
             itself: `kicad_accepts_file` says whether the rules are in force, and \
             `rejected_rules` names the ones that are not valid.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to the .kicad_pcb file" },
                    "verify": { "type": "boolean", "default": true, "description": "Ask KiCad whether it accepts the file. One unparseable rule makes KiCad ignore every custom rule without saying so; this reports it and names the rule." }
                },
                "required": ["board"]
            }),
            |args, ctx| async move { handle_list_custom_drc_rules(args, ctx).await }
        ),
        tool!(
            "set_custom_drc_rule",
            "Add or replace one named custom DRC rule in the .kicad_dru beside the board. A \
             rule is one or more constraints, optionally limited by a `condition` expression \
             (KiCad's rule language, e.g. \"A.NetClass == 'HV'\", \"A.hasNetclass('USB') && \
             A.inDiffPair('*')\", \"A.Type == 'via'\") and a `layer`. Constraints cover what \
             the board-level rules cannot: matched length and skew, differential-pair gap, \
             via count, creepage, per-netclass clearance, hole and silk clearances, and \
             `disallow` to forbid tracks, vias or zones where a condition holds. A rule of \
             the same name is replaced; every other rule is left untouched. The rule is \
             checked with KiCad itself before it is written: KiCad ignores the whole rules \
             file, silently, if any rule in it does not parse, so a rule KiCad rejects is \
             refused and nothing is written. `kicad_accepts_file` then reports whether the \
             file as a whole is in force.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to the .kicad_pcb file; the sibling .kicad_dru is edited" },
                    "name": { "type": "string", "minLength": 1, "description": "Rule name, shown in DRC results" },
                    "condition": { "type": "string", "description": "KiCad rule-language expression. Omit to apply the rule everywhere." },
                    "layer": { "type": "string", "description": "Limit the rule to one layer, e.g. 'F.Cu', or 'outer' / 'inner'" },
                    "severity": { "type": "string", "enum": ["error", "warning", "ignore", "exclusion"], "description": "Override the severity of this rule's violations" },
                    "constraints": {
                        "type": "array", "minItems": 1,
                        "items": {
                            "type": "object",
                            "properties": {
                                "type": { "type": "string", "description": "Constraint type: clearance, track_width, length, skew, diff_pair_gap, diff_pair_uncoupled, via_count, via_diameter, hole_size, hole_clearance, hole_to_hole, edge_clearance, silk_clearance, courtyard_clearance, creepage, annular_width, physical_clearance, connection_width, track_angle, disallow, …" },
                                "min": { "type": "number", "description": "Minimum (mm; degrees for track_angle; a count for via_count)" },
                                "opt": { "type": "number", "description": "Preferred value" },
                                "max": { "type": "number", "description": "Maximum" },
                                "disallow": { "type": "array", "items": { "type": "string" }, "description": "For type 'disallow': item types to forbid — track, via, micro_via, buried_via, pad, zone, text, graphic, hole, footprint" }
                            },
                            "required": ["type"]
                        }
                    }
                },
                "required": ["board", "name", "constraints"]
            }),
            |args, ctx| async move { handle_set_custom_drc_rule(args, ctx).await }
        ),
        tool!(
            "delete_custom_drc_rule",
            "Remove one named custom DRC rule from the .kicad_dru beside the board, leaving \
             every other rule untouched. A name that is not there is an error, not a silent \
             success.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to the .kicad_pcb file" },
                    "name": { "type": "string", "minLength": 1 }
                },
                "required": ["board", "name"]
            }),
            |args, ctx| async move { handle_delete_custom_drc_rule(args, ctx).await }
        ),
        tool!(
            "set_rule_severity",
            "Set how KiCad reports one built-in DRC or ERC check — error, warning or ignore — \
             in the project file, the same setting as Board Setup > Violation Severity and \
             Schematic Setup > Violation Severity. `rule` is KiCad's own key for the check, \
             as it appears in DRC/ERC results (e.g. 'silk_overlap', 'lib_footprint_mismatch', \
             'pin_not_connected', 'power_pin_not_driven'). Refuses while KiCad holds the \
             board open, because its next save rewrites the project file. Returns the \
             severity read back from the file, and the one it replaced.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to the .kicad_pcb file; the sibling .kicad_pro is edited" },
                    "check": { "type": "string", "enum": ["drc", "erc"], "description": "Which checker the rule belongs to" },
                    "rule": { "type": "string", "minLength": 1, "description": "KiCad's key for the check" },
                    "severity": { "type": "string", "enum": ["error", "warning", "ignore"] }
                },
                "required": ["board", "check", "rule", "severity"]
            }),
            |args, ctx| async move { handle_set_rule_severity(args, ctx).await }
        ),
    ]
}

/// A two-resistor board KiCad wrote, used only to ask KiCad a question.
const CANARY_BOARD: &str = include_str!("../../tests/fixtures/specctra_two_resistors.kicad_pcb");
const CANARY_NAME: &str = "konnect-canary";
/// No rule file is checked one rule at a time beyond this many rules; each
/// check is a kicad-cli run of about a second.
const MAX_RULES_CHECKED_SINGLY: usize = 15;

/// Whether KiCad accepts a rules file.
///
/// Measured on kicad-cli 10.0.7: when *any* rule in a `.kicad_dru` fails to
/// parse — a misspelt property, an unknown function, an unbalanced bracket —
/// KiCad drops *every* custom rule, runs DRC without them, prints nothing and
/// exits 0. A board then passes checks its author believes are being made.
///
/// So KiCad is asked directly. The candidate rules are run, together with a
/// canary rule that must fire, against a tiny board: canary violations mean
/// KiCad loaded the file; none mean it rejected it. `None` means the question
/// could not be put (no usable kicad-cli), which is not an answer either way.
async fn kicad_accepts(cli: &str, rules: &str) -> Option<bool> {
    // KiCad's verdict depends only on the rules text and the kicad-cli asked,
    // so it is remembered: listing rules used to run kicad-cli (about 1.2 s)
    // on every call even when nothing had changed. A run that could not happen
    // (`None`) is not remembered.
    use sha2::{Digest, Sha256};
    static VERDICTS: std::sync::Mutex<Option<std::collections::HashMap<(String, String), bool>>> =
        std::sync::Mutex::new(None);
    let key = (
        cli.to_string(),
        format!("{:x}", Sha256::digest(rules.as_bytes())),
    );
    if let Some(known) = VERDICTS
        .lock()
        .ok()
        .and_then(|cache| cache.as_ref().and_then(|cache| cache.get(&key).copied()))
    {
        return Some(known);
    }
    let verdict = kicad_accepts_uncached(cli, rules).await;
    if let (Some(verdict), Ok(mut cache)) = (verdict, VERDICTS.lock()) {
        cache
            .get_or_insert_with(Default::default)
            .insert(key, verdict);
    }
    verdict
}

async fn kicad_accepts_uncached(cli: &str, rules: &str) -> Option<bool> {
    let scratch = tempfile::tempdir().ok()?;
    let board = scratch.path().join("canary.kicad_pcb");
    let report = scratch.path().join("canary.json");
    std::fs::write(&board, CANARY_BOARD).ok()?;
    let body = rules.trim_start();
    let body = body.strip_prefix("(version 1)").unwrap_or(body);
    std::fs::write(
        scratch.path().join("canary.kicad_dru"),
        format!(
            "(version 1)\n{body}\n(rule \"{CANARY_NAME}\" (constraint clearance (min 500mm)))\n"
        ),
    )
    .ok()?;
    let args = [
        "pcb",
        "drc",
        "--format",
        "json",
        "--severity-all",
        "--output",
        report.to_str()?,
        board.to_str()?,
    ];
    super::cli::run_cli(cli, &args, std::time::Duration::from_secs(120))
        .await
        .ok()?;
    let report: Value = serde_json::from_str(&std::fs::read_to_string(&report).ok()?).ok()?;
    Some(report["violations"].as_array()?.iter().any(|violation| {
        violation["description"]
            .as_str()
            .is_some_and(|d| d.contains(CANARY_NAME))
    }))
}

/// Names of the rules in `content` that KiCad rejects when each is tried on
/// its own; `None` when there are too many to try or the check cannot run.
async fn rejected_rules(cli: &str, content: &str) -> Option<Vec<String>> {
    let blocks = rule_blocks(content);
    if blocks.len() > MAX_RULES_CHECKED_SINGLY {
        return None;
    }
    let mut rejected = Vec::new();
    for (name, start, end) in blocks {
        if !kicad_accepts(cli, &content[start..end]).await? {
            rejected.push(name);
        }
    }
    Some(rejected)
}

fn rules_path(board: &std::path::Path) -> std::path::PathBuf {
    board.with_extension("kicad_dru")
}

/// A string that can sit inside a double-quoted token of the rules file.
fn quotable(value: &str, field: &str) -> Result<(), CallToolResult> {
    if value.is_empty() || value.contains(['"', '\n', '\r', '\\']) {
        return Err(invalid_arg(
            field,
            "must be non-empty and contain no double quote, backslash or line break (use single quotes inside a condition)",
        ));
    }
    Ok(())
}

/// Top-level `(rule "name" …)` blocks of a rules file: name and byte range.
/// Comments (`#` to end of line) and strings are skipped, so a parenthesis in
/// either never unbalances the scan.
fn rule_blocks(content: &str) -> Vec<(String, usize, usize)> {
    let bytes = content.as_bytes();
    let mut blocks = Vec::new();
    let (mut depth, mut start) = (0usize, 0usize);
    let (mut in_string, mut escaped, mut in_comment) = (false, false, false);
    for (index, &byte) in bytes.iter().enumerate() {
        if in_comment {
            in_comment = byte != b'\n';
            continue;
        }
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'#' => in_comment = true,
            b'"' => in_string = true,
            b'(' => {
                if depth == 0 {
                    start = index;
                }
                depth += 1;
            }
            b')' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    let block = &content[start..=index];
                    if let Some(rest) = block.strip_prefix("(rule") {
                        let name = rest
                            .trim_start()
                            .strip_prefix('"')
                            .and_then(|rest| rest.split_once('"'))
                            .map(|(name, _)| name.to_string())
                            .unwrap_or_else(|| {
                                rest.split_whitespace()
                                    .next()
                                    .unwrap_or("")
                                    .trim_end_matches(')')
                                    .to_string()
                            });
                        blocks.push((name, start, index + 1));
                    }
                }
            }
            _ => {}
        }
    }
    blocks
}

fn number(value: f64) -> String {
    // Shortest exact decimal, without a trailing ".0".
    let text = format!("{value}");
    text.strip_suffix(".0").unwrap_or(&text).to_string()
}

/// One `(constraint …)` line, or the refusal naming what is wrong with it.
fn constraint_text(constraint: &Value, index: usize) -> Result<String, CallToolResult> {
    let at = |field: &str| format!("constraints[{index}].{field}");
    let Some(kind) = constraint.get("type").and_then(Value::as_str) else {
        return Err(invalid_arg(&at("type"), "expected a constraint type"));
    };
    if kind == "disallow" {
        let Some(items) = constraint.get("disallow").and_then(Value::as_array) else {
            return Err(invalid_arg(
                &at("disallow"),
                "a 'disallow' constraint needs a list of item types",
            ));
        };
        let mut names = Vec::new();
        for item in items {
            match item.as_str().filter(|name| DISALLOW_ITEMS.contains(name)) {
                Some(name) => names.push(name),
                None => {
                    return Err(invalid_arg(
                        &at("disallow"),
                        &format!("each entry must be one of {}", DISALLOW_ITEMS.join(", ")),
                    ))
                }
            }
        }
        if names.is_empty() {
            return Err(invalid_arg(&at("disallow"), "name at least one item type"));
        }
        for field in ["min", "opt", "max"] {
            if constraint.get(field).is_some_and(|value| !value.is_null()) {
                return Err(invalid_arg(&at(field), "does not apply to 'disallow'"));
            }
        }
        return Ok(format!("(constraint disallow {})", names.join(" ")));
    }
    let unit = if LENGTH_CONSTRAINTS.contains(&kind) {
        "mm"
    } else if COUNT_CONSTRAINTS.contains(&kind) {
        ""
    } else if ANGLE_CONSTRAINTS.contains(&kind) {
        "deg"
    } else {
        return Err(invalid_arg(
            &at("type"),
            &format!(
                "'{kind}' is not a supported constraint. Supported: {}, {}, {}, disallow",
                LENGTH_CONSTRAINTS.join(", "),
                COUNT_CONSTRAINTS.join(", "),
                ANGLE_CONSTRAINTS.join(", ")
            ),
        ));
    };
    if constraint
        .get("disallow")
        .is_some_and(|value| !value.is_null())
    {
        return Err(invalid_arg(
            &at("disallow"),
            "applies only to type 'disallow'",
        ));
    }
    let mut parts = Vec::new();
    let mut values = Vec::new();
    for field in ["min", "opt", "max"] {
        match constraint.get(field) {
            None | Some(Value::Null) => {}
            Some(value) => match value.as_f64().filter(|v| v.is_finite() && *v >= 0.0) {
                Some(v) => {
                    if unit.is_empty() && v.fract() != 0.0 {
                        return Err(invalid_arg(&at(field), "expected a whole number"));
                    }
                    values.push(v);
                    parts.push(format!("({field} {}{unit})", number(v)));
                }
                None => return Err(invalid_arg(&at(field), "expected a non-negative number")),
            },
        }
    }
    if parts.is_empty() {
        return Err(invalid_arg(
            &at("min"),
            "a constraint needs at least one of min, opt, max",
        ));
    }
    if values.windows(2).any(|pair| pair[0] > pair[1]) {
        return Err(invalid_arg(
            &at("min"),
            "min, opt and max must not decrease",
        ));
    }
    Ok(format!("(constraint {kind} {})", parts.join(" ")))
}

fn read_rules(path: &std::path::Path) -> anyhow::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

async fn handle_list_custom_drc_rules(
    args: &Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let path = rules_path(&get_path(args, "board")?);
    let verify = match args.get("verify") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(verify)) => *verify,
        Some(_) => return Ok(invalid_arg("verify", "expected true or false")),
    };
    let content = read_rules(&path)?;
    let rules: Vec<Value> = content
        .as_deref()
        .map(rule_blocks)
        .unwrap_or_default()
        .into_iter()
        .map(|(name, start, end)| {
            json!({ "name": name, "text": content.as_deref().map(|c| &c[start..end]) })
        })
        .collect();
    let mut body = json!({
        "rules_file": path.display().to_string(),
        "exists": content.is_some(),
        "count": rules.len(),
        "rules": rules
    });
    if let (true, Some(content)) = (verify && !rules.is_empty(), content.as_deref()) {
        add_file_verdict(&mut body, &ctx.config.kicad_cli, content).await;
    }
    Ok(CallToolResult::json(&body))
}

/// Record whether KiCad accepts the rules file as a whole and, if it does
/// not, which rules are to blame.
async fn add_file_verdict(body: &mut Value, cli: &str, content: &str) {
    match kicad_accepts(cli, content).await {
        Some(true) => body["kicad_accepts_file"] = json!(true),
        Some(false) => {
            body["kicad_accepts_file"] = json!(false);
            body["rejected_rules"] = json!(rejected_rules(cli, content).await);
            body["warning"] = json!(
                "KiCad rejects this rules file, so NONE of its custom rules are applied when DRC \
                 runs, and KiCad does not say so. Fix or delete the rejected rule(s)."
            );
        }
        None => {
            body["kicad_accepts_file"] = Value::Null;
            body["verification"] = json!(
                "not performed: kicad-cli could not be run, so whether KiCad accepts these rules is unknown"
            );
        }
    }
}

async fn handle_set_custom_drc_rule(
    args: &Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let path = rules_path(&get_path(args, "board")?);
    let name = match require_str(args, "name") {
        Ok(name) => name.to_string(),
        Err(error) => return Ok(error),
    };
    if let Err(error) = quotable(&name, "name") {
        return Ok(error);
    }
    let mut lines = vec![format!("(rule \"{name}\"")];
    match args.get("layer") {
        None | Some(Value::Null) => {}
        Some(Value::String(layer)) => {
            let known = layer == "outer"
                || layer == "inner"
                || konnect_ipc::builders::try_layer_from_name(layer).is_ok();
            if !known {
                return Ok(invalid_arg(
                    "layer",
                    "expected a KiCad layer name, 'outer' or 'inner'",
                ));
            }
            // `outer` / `inner` are keywords; a layer name is a quoted token.
            lines.push(if layer == "outer" || layer == "inner" {
                format!("  (layer {layer})")
            } else {
                format!("  (layer \"{layer}\")")
            });
        }
        Some(_) => return Ok(invalid_arg("layer", "expected a string")),
    }
    match args.get("severity") {
        None | Some(Value::Null) => {}
        Some(Value::String(severity))
            if matches!(
                severity.as_str(),
                "error" | "warning" | "ignore" | "exclusion"
            ) =>
        {
            lines.push(format!("  (severity {severity})"));
        }
        Some(_) => {
            return Ok(invalid_arg(
                "severity",
                "expected 'error', 'warning', 'ignore' or 'exclusion'",
            ))
        }
    }
    match args.get("condition") {
        None | Some(Value::Null) => {}
        Some(Value::String(condition)) => {
            if let Err(error) = quotable(condition, "condition") {
                return Ok(error);
            }
            lines.push(format!("  (condition \"{condition}\")"));
        }
        Some(_) => return Ok(invalid_arg("condition", "expected a string")),
    }
    let Some(constraints) = args.get("constraints").and_then(Value::as_array) else {
        return Ok(invalid_arg(
            "constraints",
            "expected an array of constraints",
        ));
    };
    if constraints.is_empty() {
        return Ok(invalid_arg(
            "constraints",
            "a rule needs at least one constraint",
        ));
    }
    for (index, constraint) in constraints.iter().enumerate() {
        match constraint_text(constraint, index) {
            Ok(text) => lines.push(format!("  {text}")),
            Err(error) => return Ok(error),
        }
    }
    let rule = format!("{})", lines.join("\n"));

    // Ask KiCad about the rule on its own before anything is written: a rule
    // it rejects would silently switch off every custom rule in the file.
    let cli = ctx.config.kicad_cli.clone();
    let accepted = kicad_accepts(&cli, &rule).await;
    if accepted == Some(false) {
        return Ok(CallToolResult::error_kind(
            crate::mcp::error::ToolErrorKind::InvalidArgument {
                field: "condition".to_string(),
                reason: "KiCad rejects this rule".to_string(),
            },
            format!(
                "KiCad does not accept this rule, so it was not written (KiCad ignores the whole \
                 rules file when one rule fails to parse). Check the condition's property and \
                 function names and the constraint for this object type. The rule was:\n{rule}"
            ),
        ));
    }

    let before = read_rules(&path)?;
    let content = before
        .clone()
        .unwrap_or_else(|| "(version 1)\n".to_string());
    let existing = rule_blocks(&content);
    let same_name: Vec<_> = existing.iter().filter(|(n, _, _)| *n == name).collect();
    if same_name.len() > 1 {
        return Ok(CallToolResult::error(format!(
            "{} holds {} rules named '{name}'; resolve the duplicate by hand first. Nothing was written.",
            path.display(),
            same_name.len()
        )));
    }
    let replaced = !same_name.is_empty();
    let after = match same_name.first() {
        Some((_, start, end)) => format!("{}{}{}", &content[..*start], rule, &content[*end..]),
        None => {
            let mut text = content.trim_end().to_string();
            text.push_str("\n\n");
            text.push_str(&rule);
            text.push('\n');
            text
        }
    };
    if before.as_deref() != Some(after.as_str()) {
        write_atomic(&path, &after)?;
    }
    // Answer from the file as it now stands.
    let saved = std::fs::read_to_string(&path)?;
    let Some((_, start, end)) = rule_blocks(&saved).into_iter().find(|(n, _, _)| *n == name) else {
        anyhow::bail!(
            "rule '{name}' is missing from {} after the write",
            path.display()
        );
    };
    let mut body = json!({
        "rules_file": path.display().to_string(),
        "name": name,
        "replaced": replaced,
        "text": &saved[start..end],
        "rule_count": rule_blocks(&saved).len(),
        "kicad_accepts_rule": accepted
    });
    add_file_verdict(&mut body, &cli, &saved).await;
    Ok(CallToolResult::json(&body))
}

async fn handle_delete_custom_drc_rule(
    args: &Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let path = rules_path(&get_path(args, "board")?);
    let name = match require_str(args, "name") {
        Ok(name) => name.to_string(),
        Err(error) => return Ok(error),
    };
    let Some(content) = read_rules(&path)? else {
        return Ok(CallToolResult::error(format!(
            "No custom rules file at {}; nothing to delete.",
            path.display()
        )));
    };
    let blocks = rule_blocks(&content);
    let matches: Vec<_> = blocks.iter().filter(|(n, _, _)| *n == name).collect();
    let [(_, start, end)] = matches.as_slice() else {
        return Ok(CallToolResult::error(format!(
            "{} holds {} rules named '{name}' (expected exactly one). Nothing was written.",
            path.display(),
            matches.len()
        )));
    };
    // Take the rule and the blank line that separated it from its neighbour.
    let mut after = format!("{}{}", content[..*start].trim_end(), &content[*end..]);
    if !after.ends_with('\n') {
        after.push('\n');
    }
    write_atomic(&path, &after)?;
    let saved = std::fs::read_to_string(&path)?;
    let remaining = rule_blocks(&saved);
    anyhow::ensure!(
        remaining.iter().all(|(n, _, _)| *n != name),
        "rule '{name}' is still in {} after the write",
        path.display()
    );
    Ok(CallToolResult::json(&json!({
        "rules_file": path.display().to_string(),
        "deleted": name,
        "rule_count": remaining.len()
    })))
}

async fn handle_set_rule_severity(
    args: &Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let erc = match require_str(args, "check") {
        Ok("drc") => false,
        Ok("erc") => true,
        Ok(_) => return Ok(invalid_arg("check", "expected 'drc' or 'erc'")),
        Err(error) => return Ok(error),
    };
    let rule = match require_str(args, "rule") {
        Ok(rule) => rule.to_string(),
        Err(error) => return Ok(error),
    };
    if rule.is_empty()
        || !rule
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        return Ok(invalid_arg(
            "rule",
            "expected KiCad's key for the check: lower-case letters, digits and underscores",
        ));
    }
    let severity = match require_str(args, "severity") {
        Ok(severity @ ("error" | "warning" | "ignore")) => severity.to_string(),
        Ok(_) => {
            return Ok(invalid_arg(
                "severity",
                "expected 'error', 'warning' or 'ignore'",
            ))
        }
        Err(error) => return Ok(error),
    };
    if let Some(refusal) =
        crate::tools::pcb_board::refuse_if_board_open_in_kicad(ctx, &board, "rule severity").await?
    {
        return Ok(refusal);
    }
    let project_path = board.with_extension("kicad_pro");
    if !project_path.is_file() {
        return Ok(CallToolResult::error(format!(
            "No project file at {} — rule severities live in the .kicad_pro beside the board.",
            project_path.display()
        )));
    }
    let mut project: Value = serde_json::from_str(&std::fs::read_to_string(&project_path)?)
        .map_err(|e| anyhow::anyhow!("{} is not valid JSON: {e}", project_path.display()))?;
    let path_keys: &[&str] = if erc {
        &["erc", "rule_severities"]
    } else {
        &["board", "design_settings", "rule_severities"]
    };
    let mut node = &mut project;
    for key in path_keys {
        let Some(object) = node.as_object_mut() else {
            return Ok(CallToolResult::error(format!(
                "{}: the path to '{key}' is not a JSON object; the file was left alone.",
                project_path.display()
            )));
        };
        node = object.entry(*key).or_insert_with(|| json!({}));
    }
    let Some(severities) = node.as_object_mut() else {
        return Ok(CallToolResult::error(format!(
            "{}: rule_severities is not a JSON object; the file was left alone.",
            project_path.display()
        )));
    };
    // KiCad's own names for its checks. A project file may list only some
    // of them, so the name is judged against KiCad's list, not the file's.
    let known = if erc { ERC_CHECKS } else { DRC_CHECKS };
    if !known.contains(&rule.as_str()) && !severities.contains_key(&rule) {
        return Ok(invalid_arg(
            "rule",
            &format!(
                "'{rule}' is not a KiCad {} check. Known checks: {}",
                if erc { "ERC" } else { "DRC" },
                known.join(", ")
            ),
        ));
    }
    let previous = severities
        .insert(rule.clone(), json!(severity))
        .and_then(|value| value.as_str().map(String::from));
    if previous.as_deref() != Some(severity.as_str()) {
        let mut content = serde_json::to_string_pretty(&project)?;
        content.push('\n');
        write_atomic(&project_path, &content)?;
    }
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&project_path)?)?;
    let mut observed = &saved;
    for key in path_keys {
        observed = &observed[*key];
    }
    let observed = observed[&rule].as_str().unwrap_or("");
    anyhow::ensure!(
        observed == severity,
        "severity of '{rule}' reads back as '{observed}' from {}",
        project_path.display()
    );
    Ok(CallToolResult::json(&json!({
        "project": project_path.display().to_string(),
        "check": if erc { "erc" } else { "drc" },
        "rule": rule,
        "severity": observed,
        "previous": previous
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rule_blocks_ignore_comments_strings_and_the_version_header() {
        let content = "(version 1)\n# (rule \"commented\" )\n(rule \"a\"\n  (condition \"A.NetClass == 'x)('\")\n  (constraint clearance (min 1mm)))\n\n(rule b (constraint via_count (max 2)))\n";
        let blocks = rule_blocks(content);
        let names: Vec<&str> = blocks.iter().map(|(n, _, _)| n.as_str()).collect();
        assert_eq!(names, vec!["a", "b"]);
        assert!(content[blocks[0].1..blocks[0].2].ends_with("(min 1mm)))"));
    }

    #[test]
    fn constraints_get_the_unit_their_type_takes() {
        let text = |value: Value| constraint_text(&value, 0);
        assert_eq!(
            text(json!({ "type": "clearance", "min": 1.5 })).unwrap(),
            "(constraint clearance (min 1.5mm))"
        );
        assert_eq!(
            text(json!({ "type": "length", "min": 10, "max": 12.25 })).unwrap(),
            "(constraint length (min 10mm) (max 12.25mm))"
        );
        assert_eq!(
            text(json!({ "type": "via_count", "max": 2 })).unwrap(),
            "(constraint via_count (max 2))"
        );
        assert_eq!(
            text(json!({ "type": "track_angle", "min": 90 })).unwrap(),
            "(constraint track_angle (min 90deg))"
        );
        assert_eq!(
            text(json!({ "type": "disallow", "disallow": ["track", "via"] })).unwrap(),
            "(constraint disallow track via)"
        );
    }

    #[test]
    fn malformed_constraints_are_refused() {
        for value in [
            json!({ "type": "clearance" }),
            json!({ "type": "clearance", "min": -1 }),
            json!({ "type": "clearance", "min": 2, "max": 1 }),
            json!({ "type": "via_count", "max": 2.5 }),
            json!({ "type": "nonsense", "min": 1 }),
            json!({ "type": "disallow" }),
            json!({ "type": "disallow", "disallow": ["unicorn"] }),
            json!({ "type": "disallow", "disallow": ["via"], "min": 1 }),
            json!({ "type": "clearance", "min": 1, "disallow": ["via"] }),
            json!({ "min": 1 }),
        ] {
            assert!(constraint_text(&value, 0).is_err(), "accepted {value}");
        }
    }
}
