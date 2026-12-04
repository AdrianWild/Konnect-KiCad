//! `pcb_zones` toolset — zones on the live board beyond a plain copper pour:
//! list and delete zones, add a rule area (keepout), and edit a zone in place.
//!
//! Everything here talks to the board KiCad holds open. There is no file
//! fallback: a rule area or an edited pour is only correct once KiCad has
//! accepted it and, for copper, refilled it.
//!
//! `add_zone` (a copper pour) stays in `pcb_board`, where it has always been.

use crate::mcp::error::ToolErrorKind;
use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::{
    get_path, invalid_arg, require_str, with_bound_board_ipc_classified, BoardAccess, BoardBinding,
    ToolContext, ToolDef,
};
use serde_json::{json, Value};

/// Run `f` against the board KiCad holds open, or produce the refusal.
///
/// Each way the call can fail keeps its own answer: only an unreachable
/// transport says "KiCad must be running"; a request KiCad or the client
/// refused on its merits is reported with that reason alone.
pub(crate) async fn on_live_board<T, F>(
    ctx: &ToolContext,
    board: &std::path::Path,
    f: F,
) -> anyhow::Result<Result<T, CallToolResult>>
where
    T: Send + 'static,
    F: FnOnce(
            &konnect_ipc::client::KiCadIpcClient,
            konnect_ipc::gen::kiapi::common::types::DocumentSpecifier,
        ) -> anyhow::Result<T>
        + Send
        + 'static,
{
    Ok(
        match with_bound_board_ipc_classified(ctx, board, f).await? {
            Ok(BoardBinding::Bound(value)) => Ok(value),
            Ok(BoardBinding::Unserved { message, .. })
            | Err(konnect_ipc::IpcFailure::Unreachable(message)) => Err(CallToolResult::error(
                format!("KiCAD must be running with the board loaded (IPC error: {message})"),
            )),
            Err(konnect_ipc::IpcFailure::Target { error, .. }) => {
                Err(crate::tools::ipc_target_error_result(&error))
            }
            Err(konnect_ipc::IpcFailure::Rejected(message)) => {
                Err(CallToolResult::error(if message.contains("AS_BUSY") {
                    crate::tools::live_board_failure_text(&message)
                } else {
                    message
                }))
            }
            Err(konnect_ipc::IpcFailure::Recovered(message)) => {
                Err(crate::tools::ipc_recovered_result(&message))
            }
            Err(konnect_ipc::IpcFailure::Uncertain(message)) => {
                Err(crate::tools::ipc_uncertain_result(&message))
            }
        },
    )
}

macro_rules! live {
    ($ctx:expr, $board:expr, |$c:ident, $doc:pat_param| $body:expr) => {{
        match on_live_board($ctx, $board, move |$c, $doc| $body).await? {
            Ok(value) => value,
            Err(refusal) => return Ok(refusal),
        }
    }};
}

pub fn tools() -> Vec<ToolDef> {
    vec![
        tool!(
            "query_zones",
            "List the zones on the live board: copper pours, rule areas (keepouts), teardrops \
             and graphical zones — UUID, type, name, net, layers, priority, fill state, \
             outline vertices and, for a rule area, what it keeps out. The UUID is what \
             `edit_zone` and `delete_zone` take. Read-only.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to the .kicad_pcb file open in KiCad" },
                    "zone_type": { "type": "string", "enum": ["copper", "rule_area", "teardrop", "graphical"], "description": "Only zones of this kind" },
                    "net_name": { "type": "string", "description": "Only copper zones on this net" }
                },
                "required": ["board"]
            }),
            |args, ctx| async move { super::pcb_routing::handle_query_zones(args, ctx).await }
        )
        .with_board_access(BoardAccess::LiveOnly),
        tool!(
            "add_rule_area",
            "Add a rule area (keepout) to the live board: a polygon on one or more layers \
             inside which KiCad's DRC prohibits the kinds of object named — tracks, vias, \
             pads, copper pours, footprints. Use it under an antenna, around a mounting hole \
             or over a high-voltage gap. At least one prohibition must be set. Returns the \
             rule area as KiCad reported it back; pours it overlaps are not refilled until \
             `refill_zones`.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to the .kicad_pcb file open in KiCad" },
                    "layers": { "type": "array", "minItems": 1, "items": { "type": "string" }, "description": "Copper layers the rule area applies to, e.g. ['F.Cu', 'B.Cu']" },
                    "points": {
                        "type": "array", "minItems": 3,
                        "description": "Outline vertices as [{x, y}], in mm. The loop is closed for you.",
                        "items": { "type": "object", "properties": { "x": { "type": "number" }, "y": { "type": "number" } }, "required": ["x", "y"] }
                    },
                    "name": { "type": "string", "description": "Optional rule-area name, usable in custom DRC rules" },
                    "keepout_tracks": { "type": "boolean", "default": false },
                    "keepout_vias": { "type": "boolean", "default": false },
                    "keepout_pads": { "type": "boolean", "default": false },
                    "keepout_copper": { "type": "boolean", "default": false, "description": "Keep copper pours (zone fills) out" },
                    "keepout_footprints": { "type": "boolean", "default": false }
                },
                "required": ["board", "layers", "points"]
            }),
            |args, ctx| async move { handle_add_rule_area(args, ctx).await }
        )
        .with_board_access(BoardAccess::LiveOnly),
        tool!(
            "edit_zone",
            "Change an existing zone on the live board in place, by UUID: its name, priority, \
             outline and — for a copper pour — clearance and minimum width. A \
             setting that is omitted is left as it is. A copper pour is refilled after the \
             edit. Returns the zone read back from the board afterwards. To change a pour's \
             net or layers, delete it and add it again. (Locking is not offered: measured \
             on KiCad 10.0.7, its API accepts a zone's lock state and does not apply it.)",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to the .kicad_pcb file open in KiCad" },
                    "uuid": { "type": "string", "description": "UUID of the zone, from `query_zones`" },
                    "name": { "type": "string" },
                    "priority": { "type": "integer", "minimum": 0, "description": "Higher priority wins where zones overlap" },
                    "clearance": { "type": "number", "exclusiveMinimum": 0, "description": "Copper pours only: clearance in mm" },
                    "min_width": { "type": "number", "exclusiveMinimum": 0, "description": "Copper pours only: minimum fill width in mm" },
                    "points": {
                        "type": "array", "minItems": 3,
                        "description": "New outline vertices as [{x, y}], in mm; replaces the whole outline",
                        "items": { "type": "object", "properties": { "x": { "type": "number" }, "y": { "type": "number" } }, "required": ["x", "y"] }
                    }
                },
                "required": ["board", "uuid"]
            }),
            |args, ctx| async move { handle_edit_zone(args, ctx).await }
        )
        .with_board_access(BoardAccess::LiveOnly),
        tool!(
            "delete_zone",
            "Delete one observed zone — a copper pour or a rule area — by UUID via KiCad IPC. \
             Refuses a UUID that is not a zone on the requested board before anything is \
             deleted, and reports the observed preimage only after read-back proves the zone \
             is gone.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to the .kicad_pcb file open in KiCad" },
                    "uuid": { "type": "string", "description": "UUID of the zone, from `query_zones`" }
                },
                "required": ["board", "uuid"]
            }),
            |args, ctx| async move { super::pcb_routing::handle_delete_zone(args, ctx).await }
        )
        .with_board_access(BoardAccess::LiveOnly),
        tool!(
            "fanout_plane_pads",
            "Join surface-mount pads to their plane: for every SMD pad of the named nets that \
             is not already connected (by a track, a via on the pad, or a zone of its net on its \
             own layer), add a short track and a through via that lands inside a zone of the \
             same net on another copper layer. Each via is placed at the nearest spot, outward \
             from the footprint first, that is inside the board outline and clears every other \
             net's pads, tracks and vias; a smaller fallback via, and a via in the pad, can be \
             allowed for crowded pads. Vias go on the plane's fill as KiCad last computed it, \
             so refill zones first if it may be stale. Use it after autorouting with the plane nets left out \
             (export_board_dsn's unrouted_nets): Freerouting does not connect SMD pads to a \
             plane. One undo step; run with dry_run first, then refill zones and run_drc.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to the .kicad_pcb file open in KiCad" },
                    "nets": { "type": "array", "items": { "type": "string" }, "description": "Plane nets, e.g. ['GND', '+3V3']" },
                    "via_size_mm": { "type": "number", "default": 0.6 },
                    "via_drill_mm": { "type": "number", "default": 0.3 },
                    "track_width_mm": { "type": "number", "default": 0.3 },
                    "clearance_mm": { "type": "number", "default": 0.2, "description": "Copper clearance to other nets" },
                    "edge_clearance_mm": { "type": "number", "default": 0.5, "description": "Copper clearance to the board edge" },
                    "max_distance_mm": { "type": "number", "default": 1.5, "description": "How far beyond the pad edge to look for a via spot" },
                    "fallback_via_size_mm": { "type": "number", "description": "A smaller via tried where the main one does not fit (with fallback_via_drill_mm)" },
                    "fallback_via_drill_mm": { "type": "number", "description": "Drill of the fallback via" },
                    "via_in_pad": { "type": "boolean", "default": false, "description": "Where no via fits beside a pad, place it in the pad, with no track. Needs filled and capped vias (via-in-pad) from the fabricator" },
                    "dry_run": { "type": "boolean", "default": false, "description": "List the vias it would place without changing the board" }
                },
                "required": ["board", "nets"]
            }),
            |args, ctx| async move { super::autoroute::handle_fanout_plane_pads(args, ctx).await }
        )
        .with_board_access(BoardAccess::LiveOnly),
        tool!(
            "find_pour_fragments",
            "Find pieces of a copper pour cut off from the rest of their net, which KiCad's DRC \
             reports only as an unconnected zone at the zone's origin. Reads the fill as KiCad \
             last computed it on the live board, groups every pour piece, via, pad and track of \
             a net by what touches what, and lists each group that is not part of the net's \
             largest body of copper: layer, position, bounding box, area, and the pads it \
             carries. With add_vias, adds one through via per group, inside the piece and on \
             the net's main pour on another layer, clear of other nets, the board edge and via \
             keepouts, in one undo step (dry_run first). Refill zones first if the fill may be \
             stale, and again after adding vias.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to the .kicad_pcb file open in KiCad" },
                    "nets": { "type": "array", "items": { "type": "string" }, "description": "Only these nets (default: every net with a copper pour)" },
                    "add_vias": { "type": "boolean", "default": false, "description": "Join each cut-off group to its net's main pour with one through via" },
                    "dry_run": { "type": "boolean", "default": false, "description": "With add_vias: list the vias it would add without changing the board" },
                    "via_size_mm": { "type": "number", "default": 0.6 },
                    "via_drill_mm": { "type": "number", "default": 0.3 },
                    "clearance_mm": { "type": "number", "default": 0.2, "description": "Copper clearance to other nets" },
                    "edge_clearance_mm": { "type": "number", "default": 0.5, "description": "Copper clearance to the board edge" }
                },
                "required": ["board"]
            }),
            |args, ctx| async move { super::pour_fragments::handle_find_pour_fragments(args, ctx).await }
        )
        .with_board_access(BoardAccess::LiveOnly),
        tool!(
            "set_teardrops",
            "Add or remove teardrops on a closed board, built by KiCad itself: switches KiCad's \
             teardrop settings on (or off) for the chosen pads and vias with KiCad's own Python, \
             then has kicad-cli refill the zones, which runs KiCad's teardrop generator and its \
             DRC, and writes the result back only if the board did not change meanwhile. KiCad \
             keeps them up to date on every later refill. Refuses a board open in KiCad, whose \
             API cannot set this (use Edit > Edit Teardrops there). Defaults are KiCad's: \
             length half the pad size up to 1 mm, width the pad's up to 2 mm. KiCad 10 only.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "The .kicad_pcb, closed in KiCad" },
                    "action": { "type": "string", "enum": ["add", "remove"], "default": "add" },
                    "on": { "type": "string", "enum": ["both", "vias", "pads"], "default": "both" },
                    "nets": { "type": "array", "items": { "type": "string" }, "description": "Only these nets (default: all)" },
                    "length_ratio": { "type": "number", "default": 0.5, "description": "Length as a fraction of the pad size" },
                    "max_length_mm": { "type": "number", "default": 1.0 },
                    "width_ratio": { "type": "number", "default": 1.0, "description": "Width as a fraction of the pad size" },
                    "max_width_mm": { "type": "number", "default": 2.0 },
                    "curved": { "type": "boolean", "default": false, "description": "Curved edges instead of straight" }
                },
                "required": ["board"]
            }),
            |args, ctx| async move { super::teardrops::handle_set_teardrops(args, ctx).await }
        )
        .with_board_access(BoardAccess::ClosedBoardOnly),
    ]
}

/// Outline vertices from `[{x, y}, …]`. Every entry must carry both
/// coordinates: a vertex silently skipped would draw a different polygon.
pub(crate) fn points_arg(args: &Value, field: &str) -> Result<Vec<(f64, f64)>, CallToolResult> {
    let Some(items) = args.get(field).and_then(Value::as_array) else {
        return Err(invalid_arg(field, "expected an array of {x, y} points"));
    };
    let mut points = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let x = item
            .get("x")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite());
        let y = item
            .get("y")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite());
        let (Some(x), Some(y)) = (x, y) else {
            return Err(invalid_arg(
                &format!("{field}[{index}]"),
                "expected finite numbers 'x' and 'y'",
            ));
        };
        points.push((x, y));
    }
    Ok(points)
}

/// A present-but-malformed boolean is an error, never a silent default.
pub(crate) fn flag_arg(args: &Value, field: &str) -> Result<Option<bool>, CallToolResult> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(invalid_arg(field, "expected true or false")),
    }
}

/// Canonical copper layer names from a `layers` array, each one a layer this
/// build can represent; duplicates are refused.
fn copper_layers_arg(args: &Value, field: &str) -> Result<Vec<String>, CallToolResult> {
    let Some(items) = args.get(field).and_then(Value::as_array) else {
        return Err(invalid_arg(
            field,
            "expected an array of copper layer names",
        ));
    };
    let mut layers: Vec<String> = Vec::with_capacity(items.len());
    for item in items {
        let Some(name) = item.as_str() else {
            return Err(invalid_arg(
                field,
                "every entry must be a layer name string",
            ));
        };
        if !name.ends_with(".Cu") || konnect_ipc::builders::try_layer_from_name(name).is_err() {
            return Err(invalid_arg(
                field,
                &format!("'{name}' is not a copper layer (F.Cu, In1.Cu … B.Cu)"),
            ));
        }
        if layers.iter().any(|seen| seen == name) {
            return Err(invalid_arg(field, &format!("'{name}' is listed twice")));
        }
        layers.push(name.to_string());
    }
    if layers.is_empty() {
        return Err(invalid_arg(field, "give at least one copper layer"));
    }
    Ok(layers)
}

async fn handle_add_rule_area(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let layers = match copper_layers_arg(args, "layers") {
        Ok(layers) => layers,
        Err(error) => return Ok(error),
    };
    let points = match points_arg(args, "points") {
        Ok(points) if points.len() >= 3 => points,
        Ok(_) => return Ok(invalid_arg("points", "a rule area needs at least 3 points")),
        Err(error) => return Ok(error),
    };
    let name = match args.get("name") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(name)) => name.clone(),
        Some(_) => return Ok(invalid_arg("name", "expected a string")),
    };
    let mut keepouts = [false; 5];
    for (slot, field) in keepouts.iter_mut().zip([
        "keepout_tracks",
        "keepout_vias",
        "keepout_pads",
        "keepout_copper",
        "keepout_footprints",
    ]) {
        match flag_arg(args, field) {
            Ok(value) => *slot = value.unwrap_or(false),
            Err(error) => return Ok(error),
        }
    }
    if !keepouts.iter().any(|set| *set) {
        return Ok(invalid_arg(
            "keepout_tracks",
            "a rule area that prohibits nothing does nothing: set at least one keepout_* flag",
        ));
    }
    let [tracks, vias, pads, copper, footprints] = keepouts;

    let created = live!(ctx, &board, |c, document| {
        c.add_rule_area_in(
            document,
            &konnect_ipc::builders::RuleAreaSpec {
                layers: &layers,
                points: &points,
                name: &name,
                keepout_tracks: tracks,
                keepout_vias: vias,
                keepout_pads: pads,
                keepout_copper: copper,
                keepout_footprints: footprints,
            },
        )
    });
    let Some(zone) = created else {
        return Ok(not_confirmed(&board, "add_rule_area"));
    };
    Ok(CallToolResult::json(&json!({
        "source": "ipc",
        "rule_area": super::pcb_routing::zone_json(&zone)
    })))
}

async fn handle_edit_zone(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let uuid = match require_str(args, "uuid") {
        Ok(uuid) => uuid.to_string(),
        Err(error) => return Ok(error),
    };
    let mut edit = konnect_ipc::ZoneEdit::default();
    match args.get("name") {
        None | Some(Value::Null) => {}
        Some(Value::String(name)) => edit.name = Some(name.clone()),
        Some(_) => return Ok(invalid_arg("name", "expected a string")),
    }
    match args.get("priority") {
        None | Some(Value::Null) => {}
        Some(value) => match value.as_u64().and_then(|p| u32::try_from(p).ok()) {
            Some(priority) => edit.priority = Some(priority),
            None => return Ok(invalid_arg("priority", "expected a non-negative integer")),
        },
    }
    for (field, slot) in [
        ("clearance", &mut edit.clearance_mm),
        ("min_width", &mut edit.min_thickness_mm),
    ] {
        match args.get(field) {
            None | Some(Value::Null) => {}
            Some(value) => match value.as_f64().filter(|v| v.is_finite() && *v > 0.0) {
                Some(mm) => *slot = Some(mm),
                None => return Ok(invalid_arg(field, "expected a positive number of mm")),
            },
        }
    }
    if args.get("points").is_some_and(|value| !value.is_null()) {
        match points_arg(args, "points") {
            Ok(points) if points.len() >= 3 => edit.points = Some(points),
            Ok(_) => return Ok(invalid_arg("points", "an outline needs at least 3 points")),
            Err(error) => return Ok(error),
        }
    }
    if edit == konnect_ipc::ZoneEdit::default() {
        return Ok(invalid_arg(
            "name",
            "nothing to change: give at least one of name, priority, clearance, min_width, points",
        ));
    }

    let uuid_ipc = uuid.clone();
    let requested = edit.clone();
    let edited = live!(ctx, &board, |c, document| c
        .edit_zone_in(document, &uuid_ipc, &edit));
    let Some(zone) = edited else {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::StaleTarget {
                target: uuid,
                reason: "the UUID is not an observed zone on the requested board".to_string(),
            },
            "The requested UUID is not a zone on the requested board. Nothing was changed.",
        ));
    };

    // Report what the board says now, and check it against what was asked.
    let close = |observed: Option<f64>, wanted: f64| {
        observed.is_some_and(|observed| (observed - wanted).abs() < 1e-6)
    };
    let mut unmet = Vec::new();
    if requested
        .name
        .as_ref()
        .is_some_and(|name| *name != zone.name)
    {
        unmet.push("name");
    }
    if requested
        .priority
        .is_some_and(|priority| priority != zone.priority)
    {
        unmet.push("priority");
    }
    if requested
        .clearance_mm
        .is_some_and(|wanted| !close(zone.clearance, wanted))
    {
        unmet.push("clearance");
    }
    if requested
        .min_thickness_mm
        .is_some_and(|wanted| !close(zone.min_thickness, wanted))
    {
        unmet.push("min_width");
    }
    if requested
        .points
        .as_ref()
        .is_some_and(|points| points.len() != zone.outline.len())
    {
        unmet.push("points");
    }
    if !unmet.is_empty() {
        let reason = format!(
            "KiCad accepted the edit but the zone read back differs in: {}",
            unmet.join(", ")
        );
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::MutationOutcomeUncertain {
                operation: "edit_zone".to_string(),
                path: board.display().to_string(),
                reason: reason.clone(),
            },
            format!("edit_zone: {reason}. Query the zone again before retrying."),
        ));
    }
    Ok(CallToolResult::json(&json!({
        "source": "ipc",
        "zone": super::pcb_routing::zone_json(&zone)
    })))
}

/// KiCad took a create command and returned no item to show for it.
pub(crate) fn not_confirmed(board: &std::path::Path, operation: &str) -> CallToolResult {
    let reason = "KiCad accepted the request but returned no created item".to_string();
    CallToolResult::error_kind(
        ToolErrorKind::MutationOutcomeUncertain {
            operation: operation.to_string(),
            path: board.display().to_string(),
            reason: reason.clone(),
        },
        format!("{operation}: {reason}. Query the board before retrying, so the item is not added twice."),
    )
}
