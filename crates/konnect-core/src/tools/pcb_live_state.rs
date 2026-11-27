//! Board-level state held by a running KiCad that has no item to edit: the
//! PCB title block, the project's text variables, the grid and drill/place
//! origins, and markers in the DRC panel.
//!
//! Live only. Each setter sends one command and answers with what KiCad
//! reports afterwards, never with the request. The tools are registered in
//! the `pcb_board` and `verification` toolsets.

use crate::mcp::error::ToolErrorKind;
use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::pcb_zones::on_live_board;
use crate::tools::{
    get_path, invalid_arg, require_f64, require_str, BoardAccess, ToolContext, ToolDef,
};
use konnect_ipc::gen::kiapi::common::types::TitleBlockInfo;
use serde_json::{json, Value};
use std::collections::BTreeMap;

macro_rules! live {
    ($ctx:expr, $board:expr, |$c:ident, $doc:pat_param| $body:expr) => {{
        match on_live_board($ctx, $board, move |$c, $doc| $body).await? {
            Ok(value) => value,
            Err(refusal) => return Ok(refusal),
        }
    }};
}

const BOARD: &str = "Path to the .kicad_pcb file open in KiCad";

/// Tools that join the `pcb_board` toolset.
pub(crate) fn board_tools() -> Vec<ToolDef> {
    vec![
        tool!(
            "get_board_title_block",
            "Read the PCB's title block from the live board: title, date, revision, company \
             and comment lines 1-9. (The schematic's title block is separate: see \
             `get_schematic_title_block`.)",
            json!({
                "type": "object",
                "properties": { "board": { "type": "string", "description": BOARD } },
                "required": ["board"]
            }),
            |args, ctx| async move { handle_get_board_title_block(args, ctx).await }
        )
        .with_board_access(BoardAccess::LiveOnly),
        tool!(
            "set_board_title_block",
            "Set entries of the PCB's title block on the live board. An omitted entry is left \
             as it is; an empty string clears it. Returns the title block as KiCad reports it \
             afterwards. The board is not saved.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": BOARD },
                    "title": { "type": "string" },
                    "date": { "type": "string", "description": "Free text; KiCad's own picker writes YYYY-MM-DD" },
                    "revision": { "type": "string" },
                    "company": { "type": "string" },
                    "comments": {
                        "type": "object",
                        "description": "Comment lines keyed '1'-'9'. Lines not named are left as they are.",
                        "properties": {
                            "1": { "type": "string" }, "2": { "type": "string" }, "3": { "type": "string" },
                            "4": { "type": "string" }, "5": { "type": "string" }, "6": { "type": "string" },
                            "7": { "type": "string" }, "8": { "type": "string" }, "9": { "type": "string" }
                        }
                    }
                },
                "required": ["board"]
            }),
            |args, ctx| async move { handle_set_board_title_block(args, ctx).await }
        )
        .with_board_access(BoardAccess::LiveOnly),
        tool!(
            "get_text_variables",
            "Read the project's text variables — the ${NAME} values used in title blocks, \
             board text and schematic text. Answers from the running KiCad when it serves \
             them, otherwise from the saved .kicad_pro beside the board; `source` says which.",
            json!({
                "type": "object",
                "properties": { "board": { "type": "string", "description": BOARD } },
                "required": ["board"]
            }),
            |args, ctx| async move { handle_get_text_variables(args, ctx).await }
        )
        .with_board_access(BoardAccess::LivePreferredWithFallback),
        tool!(
            "set_text_variables",
            "Set project text variables. By default the given variables are merged into the \
             existing ones; `replace_all` makes them the complete set, removing every other \
             variable. When a running KiCad holds the board, they are set there (and reach \
             the project file when KiCad saves); when the board is closed, they are written \
             to the .kicad_pro beside it. A KiCad that holds the board but does not serve \
             text variables — the standalone PCB editor — is refused rather than written \
             underneath. Returns the variables read back, with `source`. To override a \
             variable for one export only, use that exporter's `variables` option instead.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to the .kicad_pcb file (open in KiCad or closed); its sibling .kicad_pro holds the variables" },
                    "variables": {
                        "type": "array",
                        "description": "Variables to set, e.g. [{\"name\": \"REV\", \"value\": \"B\"}]",
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": { "type": "string", "minLength": 1, "description": "Variable name, without ${}" },
                                "value": { "type": "string" }
                            },
                            "required": ["name", "value"]
                        }
                    },
                    "replace_all": { "type": "boolean", "default": false, "description": "Make `variables` the complete set, deleting all others. An empty list with replace_all removes every variable." }
                },
                "required": ["board", "variables"]
            }),
            |args, ctx| async move { handle_set_text_variables(args, ctx).await }
        )
        .with_board_access(BoardAccess::LivePreferredWithFallback),
        tool!(
            "get_board_origins",
            "Read the board's two auxiliary origins from the live board, in mm: the grid \
             origin and the drill/place-file origin (the reference point for drill, \
             pick-and-place and 3D exports that ask for it).",
            json!({
                "type": "object",
                "properties": { "board": { "type": "string", "description": BOARD } },
                "required": ["board"]
            }),
            |args, ctx| async move { handle_get_board_origins(args, ctx).await }
        )
        .with_board_access(BoardAccess::LiveOnly),
        tool!(
            "set_board_origin",
            "Move the board's grid origin or its drill/place-file origin on the live board. \
             Set the drill/place origin at a board corner or fiducial before exporting drill \
             and pick-and-place files with their origin options. Returns the origin as KiCad \
             reports it afterwards.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": BOARD },
                    "origin": { "type": "string", "enum": ["grid", "drill"], "description": "'grid' = grid origin; 'drill' = drill/place-file origin" },
                    "x": { "type": "number", "description": "X in mm" },
                    "y": { "type": "number", "description": "Y in mm" }
                },
                "required": ["board", "origin", "x", "y"]
            }),
            |args, ctx| async move { handle_set_board_origin(args, ctx).await }
        )
        .with_board_access(BoardAccess::LiveOnly),
    ]
}

/// The tool that joins the `verification` toolset.
pub(crate) fn verification_tools() -> Vec<ToolDef> {
    vec![tool!(
        "add_drc_marker",
        "Put a marker in KiCad's own DRC panel on the live board, at a position, with a \
         message — so a finding from a design review (a decoupling capacitor too far from \
         its pin, a missing stitching via, a trace over a plane split) shows up where the \
         user looks for rule violations and can be clicked to. Optionally names the board \
         items it concerns by UUID. Markers are cleared the next time KiCad runs its DRC. \
         Needs KiCad 10.",
        json!({
            "type": "object",
            "properties": {
                "board": { "type": "string", "description": BOARD },
                "message": { "type": "string", "minLength": 1, "description": "What is wrong and, ideally, what to do about it" },
                "x": { "type": "number", "description": "Marker X in mm" },
                "y": { "type": "number", "description": "Marker Y in mm" },
                "severity": { "type": "string", "enum": ["error", "warning"], "default": "error" },
                "item_uuids": { "type": "array", "items": { "type": "string" }, "description": "UUIDs of the board items the finding concerns (tracks, vias, footprints, zones)" }
            },
            "required": ["board", "message", "x", "y"]
        }),
        |args, ctx| async move { handle_add_drc_marker(args, ctx).await }
    )
    .with_board_access(BoardAccess::LiveOnly)]
}

fn title_block_json(info: &TitleBlockInfo) -> Value {
    json!({
        "title": info.title,
        "date": info.date,
        "revision": info.revision,
        "company": info.company,
        "comments": {
            "1": info.comment1, "2": info.comment2, "3": info.comment3,
            "4": info.comment4, "5": info.comment5, "6": info.comment6,
            "7": info.comment7, "8": info.comment8, "9": info.comment9
        }
    })
}

fn comment_slot(info: &mut TitleBlockInfo, number: u32) -> Option<&mut String> {
    Some(match number {
        1 => &mut info.comment1,
        2 => &mut info.comment2,
        3 => &mut info.comment3,
        4 => &mut info.comment4,
        5 => &mut info.comment5,
        6 => &mut info.comment6,
        7 => &mut info.comment7,
        8 => &mut info.comment8,
        9 => &mut info.comment9,
        _ => return None,
    })
}

async fn handle_get_board_title_block(
    args: &Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let info = live!(ctx, &board, |c, document| c
        .get_title_block_full_in(document));
    let mut body = title_block_json(&info);
    body["source"] = json!("live_board");
    Ok(CallToolResult::json(&body))
}

async fn handle_set_board_title_block(
    args: &Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    // Every requested change is read before KiCad is asked anything.
    let mut named: Vec<(&'static str, String)> = Vec::new();
    for field in ["title", "date", "revision", "company"] {
        match args.get(field) {
            None | Some(Value::Null) => {}
            Some(Value::String(value)) => named.push((field, value.clone())),
            Some(_) => return Ok(invalid_arg(field, "must be a string")),
        }
    }
    let mut comments: Vec<(u32, String)> = Vec::new();
    match args.get("comments") {
        None | Some(Value::Null) => {}
        Some(Value::Object(entries)) => {
            for (key, value) in entries {
                let number = match key.parse::<u32>() {
                    Ok(number) if (1..=9).contains(&number) && *key == number.to_string() => number,
                    _ => {
                        return Ok(invalid_arg(
                            "comments",
                            &format!("'{key}' is not a comment line number 1-9"),
                        ))
                    }
                };
                let Some(value) = value.as_str() else {
                    return Ok(invalid_arg(&format!("comments.{key}"), "must be a string"));
                };
                comments.push((number, value.to_string()));
            }
        }
        Some(_) => {
            return Ok(invalid_arg(
                "comments",
                "must be an object keyed by comment line number '1'-'9'",
            ))
        }
    }
    if named.is_empty() && comments.is_empty() {
        return Ok(invalid_arg(
            "title",
            "nothing to set: give at least one of title, date, revision, company or comments",
        ));
    }

    let (wanted, observed) = live!(ctx, &board, |c, document| {
        // KiCad replaces the whole block, so start from what it holds.
        let mut wanted = c.get_title_block_full_in(document.clone())?;
        for (field, value) in named {
            match field {
                "title" => wanted.title = value,
                "date" => wanted.date = value,
                "revision" => wanted.revision = value,
                _ => wanted.company = value,
            }
        }
        for (number, value) in comments {
            if let Some(slot) = comment_slot(&mut wanted, number) {
                *slot = value;
            }
        }
        let observed = c.set_title_block_in(document, wanted.clone())?;
        Ok((wanted, observed))
    });
    if wanted != observed {
        return Ok(not_applied(
            &board,
            "set_board_title_block",
            "the title block KiCad reports afterwards differs from the requested one",
        ));
    }
    let mut body = title_block_json(&observed);
    body["source"] = json!("live_board");
    Ok(CallToolResult::json(&body))
}

fn variables_json(variables: &BTreeMap<String, String>, source: &str) -> Value {
    json!({
        "source": source,
        "count": variables.len(),
        "variables": variables
    })
}

/// The project file's path, its parsed JSON, and its text variables.
type SavedVariables = (std::path::PathBuf, Value, BTreeMap<String, String>);

/// The `text_variables` object of the board's sibling `.kicad_pro`.
fn saved_text_variables(
    board: &std::path::Path,
) -> anyhow::Result<Result<SavedVariables, CallToolResult>> {
    let project_path = board.with_extension("kicad_pro");
    if !project_path.is_file() {
        return Ok(Err(CallToolResult::error(format!(
            "No project file at {} — text variables live in the .kicad_pro beside the board.",
            project_path.display()
        ))));
    }
    let project: Value = serde_json::from_str(&std::fs::read_to_string(&project_path)?)
        .map_err(|e| anyhow::anyhow!("{} is not valid JSON: {e}", project_path.display()))?;
    let mut variables = BTreeMap::new();
    match project.get("text_variables") {
        None | Some(Value::Null) => {}
        Some(Value::Object(entries)) => {
            for (name, value) in entries {
                let Some(value) = value.as_str() else {
                    return Ok(Err(CallToolResult::error(format!(
                        "{}: text variable '{name}' is not a string; the file was left alone.",
                        project_path.display()
                    ))));
                };
                variables.insert(name.clone(), value.to_string());
            }
        }
        Some(_) => {
            return Ok(Err(CallToolResult::error(format!(
                "{}: 'text_variables' is not an object; the file was left alone.",
                project_path.display()
            ))))
        }
    }
    Ok(Ok((project_path, project, variables)))
}

async fn handle_get_text_variables(
    args: &Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    // A live answer is the current truth; any failure to get one falls back
    // to the saved project file, which is always safe to read.
    if let Ok(variables) =
        on_live_board(ctx, &board, |c, document| c.get_text_variables_in(document)).await?
    {
        return Ok(CallToolResult::json(&variables_json(
            &variables,
            "live_board",
        )));
    }
    let (_, _, variables) = match saved_text_variables(&board)? {
        Ok(saved) => saved,
        Err(refusal) => return Ok(refusal),
    };
    Ok(CallToolResult::json(&variables_json(
        &variables,
        "project_file",
    )))
}

async fn handle_set_text_variables(
    args: &Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let Some(items) = args.get("variables").and_then(Value::as_array) else {
        return Ok(invalid_arg(
            "variables",
            "expected an array of {name, value} objects",
        ));
    };
    let mut wanted: BTreeMap<String, String> = BTreeMap::new();
    for (index, item) in items.iter().enumerate() {
        let field = format!("variables[{index}]");
        let name = item.get("name").and_then(Value::as_str).unwrap_or("");
        let Some(value) = item.get("value").and_then(Value::as_str) else {
            return Ok(invalid_arg(&field, "needs a string 'value'"));
        };
        if name.is_empty()
            || name.contains(['$', '{', '}'])
            || name.chars().any(char::is_whitespace)
        {
            return Ok(invalid_arg(
                &field,
                "needs a 'name' with no spaces, written without ${}",
            ));
        }
        if wanted.insert(name.to_string(), value.to_string()).is_some() {
            return Ok(invalid_arg(
                &field,
                &format!("'{name}' is given more than once"),
            ));
        }
    }
    let replace_all = match args.get("replace_all") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(replace)) => *replace,
        Some(_) => return Ok(invalid_arg("replace_all", "expected true or false")),
    };
    if wanted.is_empty() && !replace_all {
        return Ok(invalid_arg(
            "variables",
            "nothing to set: give at least one variable (an empty list only makes sense with replace_all)",
        ));
    }

    let requested = wanted.clone();
    let applied = |observed: &BTreeMap<String, String>| {
        requested
            .iter()
            .all(|(name, value)| observed.get(name) == Some(value))
            && (!replace_all || observed.len() == requested.len())
    };

    // 1. A KiCad that holds the board and serves text variables.
    let live_variables = wanted.clone();
    if let Ok(observed) = on_live_board(ctx, &board, move |c, document| {
        c.set_text_variables_in(document, live_variables, replace_all)
    })
    .await?
    {
        if !applied(&observed) {
            return Ok(not_applied(
                &board,
                "set_text_variables",
                "the variables KiCad reports afterwards differ from the requested ones",
            ));
        }
        return Ok(CallToolResult::json(&variables_json(
            &observed,
            "live_board",
        )));
    }

    // 2. Otherwise the project file — but never underneath a KiCad that
    //    holds this board: its next save would discard the edit.
    if let Some(refusal) = crate::tools::pcb_board::refuse_if_board_open_in_kicad(
        ctx,
        &board,
        "text variable (this KiCad does not serve text variables over its API — the standalone \
         PCB editor does not; set them in KiCad's Project Setup instead)",
    )
    .await?
    {
        return Ok(refusal);
    }
    let (project_path, mut project, mut variables) = match saved_text_variables(&board)? {
        Ok(saved) => saved,
        Err(refusal) => return Ok(refusal),
    };
    let before = variables.clone();
    if replace_all {
        variables.clear();
    }
    variables.extend(wanted);
    if variables != before {
        let Some(root) = project.as_object_mut() else {
            return Ok(CallToolResult::error(format!(
                "{} is not a JSON object; the file was left alone.",
                project_path.display()
            )));
        };
        root.insert("text_variables".to_string(), json!(variables));
        let mut content = serde_json::to_string_pretty(&project)?;
        content.push('\n');
        konnect_sexp::writer::write_atomic(&project_path, &content)?;
    }
    // Answer from the file as it now stands.
    let (_, _, observed) = match saved_text_variables(&board)? {
        Ok(saved) => saved,
        Err(refusal) => return Ok(refusal),
    };
    if !applied(&observed) {
        return Ok(not_applied(
            &board,
            "set_text_variables",
            "the variables read back from the project file differ from the requested ones",
        ));
    }
    let mut body = variables_json(&observed, "project_file");
    body["project"] = json!(project_path.display().to_string());
    Ok(CallToolResult::json(&body))
}

async fn handle_get_board_origins(
    args: &Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let (grid, drill) = live!(ctx, &board, |c, document| {
        let grid = c.get_board_origin_in(document.clone(), false)?;
        let drill = c.get_board_origin_in(document, true)?;
        Ok((grid, drill))
    });
    Ok(CallToolResult::json(&json!({
        "source": "live_board",
        "grid_origin": { "x": grid.0, "y": grid.1 },
        "drill_origin": { "x": drill.0, "y": drill.1 }
    })))
}

async fn handle_set_board_origin(
    args: &Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let drill = match require_str(args, "origin") {
        Ok("grid") => false,
        Ok("drill") => true,
        Ok(_) => return Ok(invalid_arg("origin", "expected 'grid' or 'drill'")),
        Err(error) => return Ok(error),
    };
    let mut point = [0.0_f64; 2];
    for (slot, field) in point.iter_mut().zip(["x", "y"]) {
        match require_f64(args, field) {
            Ok(value) if value.is_finite() => *slot = value,
            Ok(_) => return Ok(invalid_arg(field, "expected a finite number")),
            Err(error) => return Ok(error),
        }
    }
    let [x, y] = point;
    let observed = live!(ctx, &board, |c, document| c
        .set_board_origin_in(document, drill, x, y));
    if (observed.0 - x).abs() > 1e-6 || (observed.1 - y).abs() > 1e-6 {
        return Ok(not_applied(
            &board,
            "set_board_origin",
            &format!(
                "KiCad reports the origin at ({}, {}) afterwards",
                observed.0, observed.1
            ),
        ));
    }
    Ok(CallToolResult::json(&json!({
        "source": "live_board",
        "origin": if drill { "drill" } else { "grid" },
        "x": observed.0,
        "y": observed.1
    })))
}

async fn handle_add_drc_marker(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let message = match require_str(args, "message") {
        Ok(message) if !message.trim().is_empty() => message.to_string(),
        Ok(_) => return Ok(invalid_arg("message", "must not be empty")),
        Err(error) => return Ok(error),
    };
    let mut point = [0.0_f64; 2];
    for (slot, field) in point.iter_mut().zip(["x", "y"]) {
        match require_f64(args, field) {
            Ok(value) if value.is_finite() => *slot = value,
            Ok(_) => return Ok(invalid_arg(field, "expected a finite number")),
            Err(error) => return Ok(error),
        }
    }
    let [x, y] = point;
    let error = match args.get("severity") {
        None | Some(Value::Null) => true,
        Some(Value::String(severity)) if severity == "error" => true,
        Some(Value::String(severity)) if severity == "warning" => false,
        Some(_) => return Ok(invalid_arg("severity", "expected 'error' or 'warning'")),
    };
    let mut item_ids: Vec<String> = Vec::new();
    match args.get("item_uuids") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for item in items {
                match item.as_str().filter(|id| !id.is_empty()) {
                    Some(id) => item_ids.push(id.to_string()),
                    None => {
                        return Ok(invalid_arg(
                            "item_uuids",
                            "every entry must be a non-empty UUID string",
                        ))
                    }
                }
            }
        }
        Some(_) => {
            return Ok(invalid_arg(
                "item_uuids",
                "expected an array of UUID strings",
            ))
        }
    }

    let (message_ipc, items_ipc) = (message.clone(), item_ids.clone());
    let marker = live!(ctx, &board, |c, document| c.inject_drc_marker_in(
        document,
        error,
        &message_ipc,
        x,
        y,
        &items_ipc
    ));
    let Some(marker) = marker else {
        return Ok(not_applied(
            &board,
            "add_drc_marker",
            "KiCad accepted the request but returned no marker id",
        ));
    };
    Ok(CallToolResult::json(&json!({
        "source": "live_board",
        "marker_uuid": marker,
        "severity": if error { "error" } else { "warning" },
        "message": message,
        "x": x,
        "y": y,
        "item_uuids": item_ids
    })))
}

/// KiCad took the command and what it reports afterwards is not what was
/// asked for.
fn not_applied(board: &std::path::Path, operation: &str, reason: &str) -> CallToolResult {
    CallToolResult::error_kind(
        ToolErrorKind::MutationOutcomeUncertain {
            operation: operation.to_string(),
            path: board.display().to_string(),
            reason: reason.to_string(),
        },
        format!("{operation}: {reason}. Read the state back before retrying."),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comment_slots_cover_exactly_one_through_nine() {
        let mut info = TitleBlockInfo::default();
        for number in 1..=9 {
            *comment_slot(&mut info, number).unwrap() = format!("c{number}");
        }
        assert!(comment_slot(&mut info, 0).is_none());
        assert!(comment_slot(&mut info, 10).is_none());
        let body = title_block_json(&info);
        for number in 1..=9 {
            assert_eq!(body["comments"][number.to_string()], format!("c{number}"));
        }
    }
}
