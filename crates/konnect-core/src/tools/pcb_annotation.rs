//! Board annotations on the live board: dimensions, barcodes and groups.
//!
//! All five tools act through KiCad's IPC API on the board KiCad holds open:
//! each change is one undo step and every result is KiCad's own readback, so
//! a dimension reports the measurement KiCad computed, not one Konnect worked
//! out.

use crate::mcp::{error::ToolErrorKind, protocol::CallToolResult};
use crate::tool;
use crate::tools::{
    get_path, invalid_arg, live_board_failure_text, with_board_ipc_classified, BoardAccess,
    ToolContext, ToolDef,
};
use kiapi::board::types as bt;
use kiapi::common::types::KiCadObjectType as Kot;
use konnect_ipc::builders::{distance, nm_to_mm, pack_any, try_layer_from_name, vec2};
use konnect_ipc::gen::kiapi;
use prost::Message;
use serde_json::{json, Value};

const DIMENSION: &str = "kiapi.board.types.Dimension";
const BARCODE: &str = "kiapi.board.types.Barcode";
const GROUP: &str = "kiapi.board.types.Group";

fn point_schema(what: &str) -> Value {
    json!({
        "type": "object",
        "description": what,
        "properties": { "x": { "type": "number" }, "y": { "type": "number" } },
        "required": ["x", "y"]
    })
}

pub fn tools() -> Vec<ToolDef> {
    vec![
        tool!(
            "add_dimension",
            "Add a dimension to the board open in KiCad: 'aligned' (measured along the line \
             from start to end), 'orthogonal' (along the X or Y axis), 'leader' (an arrow from \
             start to a text at end), 'center' (a centre mark) or 'radial' (radius of a circle \
             at center through radius_point). KiCad measures it; the reply gives the text KiCad \
             drew. Coordinates in mm. One undo step.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "The .kicad_pcb open in KiCad" },
                    "kind": { "type": "string", "enum": ["aligned", "orthogonal", "leader", "center", "radial"], "default": "aligned" },
                    "start": point_schema("aligned/orthogonal/leader: first point"),
                    "end": point_schema("aligned/orthogonal: second point; leader: where the text goes; center: end of one spoke"),
                    "center": point_schema("center/radial: the centre"),
                    "radius_point": point_schema("radial: a point on the circle"),
                    "height": { "type": "number", "default": 5.0, "description": "aligned/orthogonal: offset of the measurement line from the points, mm (negative for the other side)" },
                    "axis": { "type": "string", "enum": ["x", "y"], "default": "x", "description": "orthogonal: the axis measured along" },
                    "leader_length": { "type": "number", "default": 3.0, "description": "radial: first leader segment, mm" },
                    "layer": { "type": "string", "default": "Cmts.User" },
                    "units": { "type": "string", "enum": ["mm", "in", "mils", "auto"], "default": "mm" },
                    "precision": { "type": "integer", "minimum": 0, "maximum": 5, "default": 2, "description": "Digits after the decimal point" },
                    "prefix": { "type": "string" },
                    "suffix": { "type": "string" },
                    "text": { "type": "string", "description": "Text to show instead of the measurement (required for 'leader')" },
                    "text_size": { "type": "number", "default": 1.0, "description": "Text height, mm" },
                    "line_thickness": { "type": "number", "default": 0.15, "description": "mm" }
                },
                "required": ["board"]
            }),
            |args, ctx| async move { handle_add_dimension(args, ctx).await }
        )
        .with_board_access(BoardAccess::LiveOnly),
        tool!(
            "add_barcode",
            "Add a QR, Micro QR, Data Matrix, Code 39 or Code 128 barcode to the board open in \
             KiCad (a serial number or URL on the silkscreen, for instance). KiCad draws it and \
             keeps 1 mm of clearance around it in DRC, so place it clear of pads and other \
             silkscreen. One undo step.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "The .kicad_pcb open in KiCad" },
                    "text": { "type": "string", "description": "What the barcode encodes" },
                    "kind": { "type": "string", "enum": ["qr", "micro_qr", "datamatrix", "code39", "code128"], "default": "qr" },
                    "x": { "type": "number", "description": "Centre, mm" },
                    "y": { "type": "number", "description": "Centre, mm" },
                    "width": { "type": "number", "default": 8.0, "description": "mm" },
                    "height": { "type": "number", "description": "mm; defaults to width for 2-D codes and 5 mm for 1-D ones" },
                    "layer": { "type": "string", "default": "F.SilkS" },
                    "rotation": { "type": "number", "default": 0, "description": "Degrees" },
                    "error_correction": { "type": "string", "enum": ["L", "M", "Q", "H"], "default": "M", "description": "QR codes only" },
                    "show_text": { "type": "boolean", "default": false, "description": "Print the text under the code" },
                    "text_height": { "type": "number", "default": 1.0, "description": "mm, with show_text" },
                    "knockout": { "type": "boolean", "default": false, "description": "Draw the code as a cut-out of a filled box" }
                },
                "required": ["board", "text", "x", "y"]
            }),
            |args, ctx| async move { handle_add_barcode(args, ctx).await }
        )
        .with_board_access(BoardAccess::LiveOnly),
        tool!(
            "group_board_items",
            "Group board items (footprints, tracks, vias, zones, graphics, text, dimensions, \
             barcodes) by UUID on the board open in KiCad, so they select and move together. \
             Refuses UUIDs that are not on the board and items already in a group, before \
             anything changes. One undo step.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "The .kicad_pcb open in KiCad" },
                    "uuids": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                    "name": { "type": "string", "description": "Group name shown in KiCad" }
                },
                "required": ["board", "uuids"]
            }),
            |args, ctx| async move { handle_group_board_items(args, ctx).await }
        )
        .with_board_access(BoardAccess::LiveOnly),
        tool!(
            "query_board_annotations",
            "List the dimensions, barcodes and groups on the board open in KiCad, with UUIDs: \
             each dimension's kind, layer and text, each barcode's kind, text, layer and \
             position, and each group's name and member UUIDs. Read-only.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "The .kicad_pcb open in KiCad" }
                },
                "required": ["board"]
            }),
            |args, ctx| async move { handle_query_board_annotations(args, ctx).await }
        )
        .with_board_access(BoardAccess::LiveOnly),
        tool!(
            "delete_board_annotation",
            "Delete dimensions and barcodes, or dissolve groups, by UUID on the board open in \
             KiCad. Dissolving a group keeps its members. Refuses a UUID that is not a \
             dimension, barcode or group of this board, before anything changes. One undo step.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "The .kicad_pcb open in KiCad" },
                    "uuids": { "type": "array", "items": { "type": "string" }, "minItems": 1 }
                },
                "required": ["board", "uuids"]
            }),
            |args, ctx| async move { handle_delete_board_annotation(args, ctx).await }
        )
        .with_board_access(BoardAccess::LiveOnly),
    ]
}

// ─── Arguments ──────────────────────────────────────────────────────────────

fn point(args: &Value, field: &str) -> Result<(f64, f64), CallToolResult> {
    let value = &args[field];
    match (value["x"].as_f64(), value["y"].as_f64()) {
        (Some(x), Some(y)) if x.is_finite() && y.is_finite() => Ok((x, y)),
        _ => Err(invalid_arg(field, "needs {\"x\": mm, \"y\": mm}")),
    }
}

fn number(args: &Value, field: &str, default: f64) -> Result<f64, CallToolResult> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value
            .as_f64()
            .filter(|v| v.is_finite())
            .ok_or_else(|| invalid_arg(field, "must be a number")),
    }
}

fn positive(args: &Value, field: &str, default: f64) -> Result<f64, CallToolResult> {
    let value = number(args, field, default)?;
    if value > 0.0 {
        Ok(value)
    } else {
        Err(invalid_arg(field, "must be greater than zero"))
    }
}

fn layer(args: &Value, default: &str) -> Result<bt::BoardLayer, CallToolResult> {
    let name = args["layer"].as_str().unwrap_or(default);
    try_layer_from_name(name).map_err(|_| {
        invalid_arg(
            "layer",
            &format!("'{name}' is not a KiCad layer name (e.g. 'Cmts.User', 'F.Fab', 'F.SilkS')"),
        )
    })
}

fn uuid_list(args: &Value) -> Result<Vec<String>, CallToolResult> {
    let list = args["uuids"]
        .as_array()
        .filter(|list| !list.is_empty())
        .ok_or_else(|| invalid_arg("uuids", "give at least one UUID"))?;
    let mut uuids = Vec::new();
    for value in list {
        let uuid = value
            .as_str()
            .filter(|uuid| !uuid.is_empty())
            .ok_or_else(|| invalid_arg("uuids", "every entry must be a UUID string"))?;
        if !uuids.iter().any(|known| known == uuid) {
            uuids.push(uuid.to_string());
        }
    }
    Ok(uuids)
}

fn failure(failure: konnect_ipc::IpcFailure, what: &str) -> CallToolResult {
    let reason = failure.message().to_string();
    let text = if reason.contains("AS_BUSY") || reason.contains("not running") {
        live_board_failure_text(&reason)
    } else {
        format!("{what} refused: {reason}")
    };
    CallToolResult::error_kind(ToolErrorKind::HandlerError { reason }, text)
}

fn text_attributes(size_mm: f64) -> kiapi::common::types::TextAttributes {
    use kiapi::common::types::{HorizontalAlignment, TextAttributes, VerticalAlignment};
    TextAttributes {
        horizontal_alignment: HorizontalAlignment::HaCenter as i32,
        vertical_alignment: VerticalAlignment::VaCenter as i32,
        line_spacing: 1.0,
        stroke_width: Some(distance((size_mm * 0.15).max(0.05))),
        visible: true,
        keep_upright: true,
        size: Some(vec2(size_mm, size_mm)),
        ..TextAttributes::default()
    }
}

fn kiid(id: &Option<kiapi::common::types::Kiid>) -> String {
    id.as_ref().map(|id| id.value.clone()).unwrap_or_default()
}

fn layer_label(layer: i32) -> String {
    bt::BoardLayer::try_from(layer)
        .ok()
        .and_then(konnect_ipc::builders::layer_name)
        .unwrap_or("unknown")
        .to_string()
}

// ─── add_dimension ──────────────────────────────────────────────────────────

fn dimension_from_args(args: &Value) -> Result<bt::Dimension, CallToolResult> {
    use bt::dimension::DimensionStyle;
    let kind = args["kind"].as_str().unwrap_or("aligned");
    let override_text = args["text"].as_str().unwrap_or("").to_string();
    let style = match kind {
        "aligned" => DimensionStyle::Aligned(bt::AlignedDimensionAttributes {
            start: Some(pair(point(args, "start")?)),
            end: Some(pair(point(args, "end")?)),
            height: Some(distance(number(args, "height", 5.0)?)),
            extension_height: Some(distance(0.5)),
        }),
        "orthogonal" => DimensionStyle::Orthogonal(bt::OrthogonalDimensionAttributes {
            start: Some(pair(point(args, "start")?)),
            end: Some(pair(point(args, "end")?)),
            height: Some(distance(number(args, "height", 5.0)?)),
            extension_height: Some(distance(0.5)),
            alignment: match args["axis"].as_str().unwrap_or("x") {
                "x" => kiapi::common::types::AxisAlignment::AaXAxis as i32,
                "y" => kiapi::common::types::AxisAlignment::AaYAxis as i32,
                _ => return Err(invalid_arg("axis", "must be 'x' or 'y'")),
            },
        }),
        "leader" => {
            if override_text.is_empty() {
                return Err(invalid_arg(
                    "text",
                    "a leader needs the text it points with",
                ));
            }
            DimensionStyle::Leader(bt::LeaderDimensionAttributes {
                start: Some(pair(point(args, "start")?)),
                end: Some(pair(point(args, "end")?)),
                border_style: bt::DimensionTextBorderStyle::DtbsNone as i32,
            })
        }
        "center" => DimensionStyle::Center(bt::CenterDimensionAttributes {
            center: Some(pair(point(args, "center")?)),
            end: Some(pair(point(args, "end")?)),
        }),
        "radial" => DimensionStyle::Radial(bt::RadialDimensionAttributes {
            center: Some(pair(point(args, "center")?)),
            radius_point: Some(pair(point(args, "radius_point")?)),
            leader_length: Some(distance(positive(args, "leader_length", 3.0)?)),
        }),
        other => {
            return Err(invalid_arg(
                "kind",
                &format!("'{other}' is not aligned, orthogonal, leader, center or radial"),
            ))
        }
    };
    if let (Ok(a), Ok(b)) = (point(args, "start"), point(args, "end")) {
        if matches!(kind, "aligned" | "orthogonal") && (a.0 - b.0).hypot(a.1 - b.1) < 1e-6 {
            return Err(invalid_arg("end", "must differ from start"));
        }
    }
    let unit = match args["units"].as_str().unwrap_or("mm") {
        "mm" => bt::DimensionUnit::DuMillimeters,
        "in" => bt::DimensionUnit::DuInches,
        "mils" => bt::DimensionUnit::DuMils,
        "auto" => bt::DimensionUnit::DuAutomatic,
        _ => return Err(invalid_arg("units", "must be 'mm', 'in', 'mils' or 'auto'")),
    };
    let precision = match args.get("precision").map(Value::as_u64) {
        None => 2,
        Some(Some(digits)) if digits <= 5 => digits,
        _ => return Err(invalid_arg("precision", "must be 0 to 5 digits")),
    };
    let text_size = positive(args, "text_size", 1.0)?;
    Ok(bt::Dimension {
        layer: layer(args, "Cmts.User")? as i32,
        text: Some(kiapi::common::types::Text {
            attributes: Some(text_attributes(text_size)),
            ..Default::default()
        }),
        dimension_style: Some(style),
        override_text_enabled: !override_text.is_empty(),
        override_text,
        prefix: args["prefix"].as_str().unwrap_or("").to_string(),
        suffix: args["suffix"].as_str().unwrap_or("").to_string(),
        unit: unit as i32,
        unit_format: bt::DimensionUnitFormat::DufBareSuffix as i32,
        arrow_direction: bt::DimensionArrowDirection::DadOutward as i32,
        precision: precision as i32 + bt::DimensionPrecision::DpFixed0 as i32,
        suppress_trailing_zeroes: false,
        line_thickness: Some(distance(positive(args, "line_thickness", 0.15)?)),
        arrow_length: Some(distance(1.27)),
        extension_offset: Some(distance(0.5)),
        text_position: bt::DimensionTextPosition::DtpOutside as i32,
        keep_text_aligned: true,
        ..Default::default()
    })
}

fn pair((x, y): (f64, f64)) -> kiapi::common::types::Vector2 {
    vec2(x, y)
}

/// What KiCad draws: the override text when one is set, else the measurement.
fn shown_text(dimension: &bt::Dimension) -> Option<String> {
    if dimension.override_text_enabled {
        return Some(dimension.override_text.clone());
    }
    dimension.text.as_ref().map(|text| text.text.clone())
}

fn dimension_kind(dimension: &bt::Dimension) -> &'static str {
    use bt::dimension::DimensionStyle;
    match dimension.dimension_style {
        Some(DimensionStyle::Aligned(_)) => "aligned",
        Some(DimensionStyle::Orthogonal(_)) => "orthogonal",
        Some(DimensionStyle::Leader(_)) => "leader",
        Some(DimensionStyle::Center(_)) => "center",
        Some(DimensionStyle::Radial(_)) => "radial",
        None => "unknown",
    }
}

async fn handle_add_dimension(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let dimension = match dimension_from_args(args) {
        Ok(dimension) => dimension,
        Err(refusal) => return Ok(refusal),
    };
    let result = with_board_ipc_classified(ctx, &board, move |client, document| {
        let created = client.run_commit("Add dimension", |client| {
            client
                .create_items_in_returning(document.clone(), vec![pack_any(&dimension, DIMENSION)])
        })?;
        let any = created
            .first()
            .ok_or_else(|| anyhow::anyhow!("KiCad created no dimension"))?;
        Ok(bt::Dimension::decode(any.value.as_slice())?)
    })
    .await?;
    Ok(match result {
        Ok(dimension) => CallToolResult::json(&json!({
            "uuid": kiid(&dimension.id),
            "kind": dimension_kind(&dimension),
            "layer": layer_label(dimension.layer),
            "text": shown_text(&dimension),
            "undo": "One step: Ctrl+Z in the PCB editor",
        })),
        Err(error) => failure(error, "Dimension"),
    })
}

// ─── add_barcode ────────────────────────────────────────────────────────────

fn barcode_from_args(args: &Value) -> Result<bt::Barcode, CallToolResult> {
    let text = args["text"]
        .as_str()
        .filter(|text| !text.is_empty())
        .ok_or_else(|| invalid_arg("text", "give the text the barcode encodes"))?;
    let kind = match args["kind"].as_str().unwrap_or("qr") {
        "qr" => bt::BarcodeKind::BkQrCode,
        "micro_qr" => bt::BarcodeKind::BkMicroQrCode,
        "datamatrix" => bt::BarcodeKind::BkDataMatrix,
        "code39" => bt::BarcodeKind::BkCode39,
        "code128" => bt::BarcodeKind::BkCode128,
        _ => {
            return Err(invalid_arg(
                "kind",
                "must be qr, micro_qr, datamatrix, code39 or code128",
            ))
        }
    };
    if kind == bt::BarcodeKind::BkCode39
        && !text
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || " -.$/+%".contains(c))
    {
        return Err(invalid_arg(
            "text",
            "Code 39 carries only A-Z, 0-9, space and - . $ / + %",
        ));
    }
    let one_dimensional = matches!(kind, bt::BarcodeKind::BkCode39 | bt::BarcodeKind::BkCode128);
    let width = positive(args, "width", 8.0)?;
    let height = positive(args, "height", if one_dimensional { 5.0 } else { width })?;
    let error_correction = match args["error_correction"].as_str().unwrap_or("M") {
        "L" => bt::BarcodeErrorCorrection::BecL,
        "M" => bt::BarcodeErrorCorrection::BecM,
        "Q" => bt::BarcodeErrorCorrection::BecQ,
        "H" => bt::BarcodeErrorCorrection::BecH,
        _ => return Err(invalid_arg("error_correction", "must be L, M, Q or H")),
    };
    let (Some(x), Some(y)) = (args["x"].as_f64(), args["y"].as_f64()) else {
        return Err(invalid_arg("x", "give the centre as x and y in mm"));
    };
    Ok(bt::Barcode {
        text: text.to_string(),
        kind: kind as i32,
        error_correction: error_correction as i32,
        position: Some(vec2(x, y)),
        orientation: Some(kiapi::common::types::Angle {
            value_degrees: number(args, "rotation", 0.0)?,
        }),
        layer: layer(args, "F.SilkS")? as i32,
        width: Some(distance(width)),
        height: Some(distance(height)),
        show_text: args["show_text"].as_bool().unwrap_or(false),
        text_height: Some(distance(positive(args, "text_height", 1.0)?)),
        knockout: args["knockout"].as_bool().unwrap_or(false),
        ..Default::default()
    })
}

async fn handle_add_barcode(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let barcode = match barcode_from_args(args) {
        Ok(barcode) => barcode,
        Err(refusal) => return Ok(refusal),
    };
    let result = with_board_ipc_classified(ctx, &board, move |client, document| {
        let created = client.run_commit("Add barcode", |client| {
            client.create_items_in_returning(document.clone(), vec![pack_any(&barcode, BARCODE)])
        })?;
        let any = created
            .first()
            .ok_or_else(|| anyhow::anyhow!("KiCad created no barcode"))?;
        Ok(bt::Barcode::decode(any.value.as_slice())?)
    })
    .await?;
    Ok(match result {
        Ok(barcode) => CallToolResult::json(&json!({
            "uuid": kiid(&barcode.id),
            "text": barcode.text,
            "layer": layer_label(barcode.layer),
            "width_mm": barcode.width.map(|d| nm_to_mm(d.value_nm)),
            "height_mm": barcode.height.map(|d| nm_to_mm(d.value_nm)),
            "note": "KiCad keeps 1 mm of clearance around a barcode in DRC",
            "undo": "One step: Ctrl+Z in the PCB editor",
        })),
        Err(error) => failure(error, "Barcode"),
    })
}

// ─── groups ─────────────────────────────────────────────────────────────────

/// Every item KiCad lists on the board, by KIID, with its type.
const GROUPABLE: [Kot; 11] = [
    Kot::KotPcbFootprint,
    Kot::KotPcbTrace,
    Kot::KotPcbArc,
    Kot::KotPcbVia,
    Kot::KotPcbZone,
    Kot::KotPcbShape,
    Kot::KotPcbText,
    Kot::KotPcbTextbox,
    Kot::KotPcbDimension,
    Kot::KotPcbBarcode,
    Kot::KotPcbGroup,
];

/// The KIID inside a board item message. Every item KiCad 10 sends keeps it
/// in field 1, except a graphic shape, which keeps it in field 4.
fn any_kiid(any: &prost_types::Any) -> Option<String> {
    #[derive(Clone, PartialEq, prost::Message)]
    struct IdFirst {
        #[prost(message, optional, tag = "1")]
        id: Option<kiapi::common::types::Kiid>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    struct IdFourth {
        #[prost(message, optional, tag = "4")]
        id: Option<kiapi::common::types::Kiid>,
    }
    let id = if any
        .type_url
        .ends_with("kiapi.board.types.BoardGraphicShape")
    {
        IdFourth::decode(any.value.as_slice()).ok()?.id
    } else {
        IdFirst::decode(any.value.as_slice()).ok()?.id
    };
    id.map(|id| id.value).filter(|id| !id.is_empty())
}

async fn handle_group_board_items(
    args: &Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let uuids = match uuid_list(args) {
        Ok(uuids) => uuids,
        Err(refusal) => return Ok(refusal),
    };
    let name = args["name"].as_str().unwrap_or("").to_string();
    let result = with_board_ipc_classified(ctx, &board, move |client, document| {
        let items = client.get_items_of_types_in(document.clone(), &GROUPABLE)?;
        let present = items.iter().filter_map(any_kiid).collect::<Vec<_>>();
        let missing = uuids
            .iter()
            .filter(|uuid| !present.contains(uuid))
            .cloned()
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            anyhow::bail!("not on this board: {}", missing.join(", "));
        }
        let grouped = items
            .iter()
            .filter(|any| any.type_url.ends_with(GROUP))
            .filter_map(|any| bt::Group::decode(any.value.as_slice()).ok())
            .flat_map(|group| group.items.into_iter().map(|id| id.value))
            .filter(|id| uuids.contains(id))
            .collect::<Vec<_>>();
        if !grouped.is_empty() {
            anyhow::bail!(
                "already in a group (an item can be in one group only): {}",
                grouped.join(", ")
            );
        }
        let group = bt::Group {
            name,
            items: uuids
                .iter()
                .map(|uuid| kiapi::common::types::Kiid {
                    value: uuid.clone(),
                })
                .collect(),
            ..Default::default()
        };
        let created = client.run_commit("Group items", |client| {
            client.create_items_in_returning(document.clone(), vec![pack_any(&group, GROUP)])
        })?;
        let any = created
            .first()
            .ok_or_else(|| anyhow::anyhow!("KiCad created no group"))?;
        let group = bt::Group::decode(any.value.as_slice())?;
        if group.items.len() != uuids.len() {
            anyhow::bail!(
                "KiCad grouped {} of {} items; press Ctrl+Z once to undo it",
                group.items.len(),
                uuids.len()
            );
        }
        Ok(group)
    })
    .await?;
    Ok(match result {
        Ok(group) => CallToolResult::json(&json!({
            "uuid": kiid(&group.id),
            "name": group.name,
            "members": group.items.len(),
            "undo": "One step: Ctrl+Z in the PCB editor",
        })),
        Err(error) => failure(error, "Grouping"),
    })
}

async fn handle_query_board_annotations(
    args: &Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let result = with_board_ipc_classified(ctx, &board, move |client, document| {
        client.get_items_of_types_in(
            document,
            &[Kot::KotPcbDimension, Kot::KotPcbBarcode, Kot::KotPcbGroup],
        )
    })
    .await?;
    let items = match result {
        Ok(items) => items,
        Err(error) => return Ok(failure(error, "Listing annotations")),
    };
    let mut dimensions = Vec::new();
    let mut barcodes = Vec::new();
    let mut groups = Vec::new();
    for any in &items {
        if any.type_url.ends_with(DIMENSION) {
            if let Ok(d) = bt::Dimension::decode(any.value.as_slice()) {
                dimensions.push(json!({
                    "uuid": kiid(&d.id),
                    "kind": dimension_kind(&d),
                    "layer": layer_label(d.layer),
                    "text": shown_text(&d),
                }));
            }
        } else if any.type_url.ends_with(BARCODE) {
            if let Ok(b) = bt::Barcode::decode(any.value.as_slice()) {
                barcodes.push(json!({
                    "uuid": kiid(&b.id),
                    "text": b.text,
                    "kind": bt::BarcodeKind::try_from(b.kind).map(|k| k.as_str_name()).unwrap_or("unknown"),
                    "layer": layer_label(b.layer),
                    "x": b.position.as_ref().map(|p| nm_to_mm(p.x_nm)),
                    "y": b.position.as_ref().map(|p| nm_to_mm(p.y_nm)),
                }));
            }
        } else if any.type_url.ends_with(GROUP) {
            if let Ok(g) = bt::Group::decode(any.value.as_slice()) {
                groups.push(json!({
                    "uuid": kiid(&g.id),
                    "name": g.name,
                    "members": g.items.iter().map(|id| id.value.clone()).collect::<Vec<_>>(),
                }));
            }
        }
    }
    Ok(CallToolResult::json(&json!({
        "dimensions": dimensions,
        "barcodes": barcodes,
        "groups": groups,
    })))
}

async fn handle_delete_board_annotation(
    args: &Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let uuids = match uuid_list(args) {
        Ok(uuids) => uuids,
        Err(refusal) => return Ok(refusal),
    };
    let result = with_board_ipc_classified(ctx, &board, move |client, document| {
        let kinds = [Kot::KotPcbDimension, Kot::KotPcbBarcode, Kot::KotPcbGroup];
        let items = client.get_items_of_types_in(document.clone(), &kinds)?;
        let present = items.iter().filter_map(any_kiid).collect::<Vec<_>>();
        let wrong = uuids
            .iter()
            .filter(|uuid| !present.contains(uuid))
            .cloned()
            .collect::<Vec<_>>();
        if !wrong.is_empty() {
            anyhow::bail!(
                "not a dimension, barcode or group of this board: {}",
                wrong.join(", ")
            );
        }
        let before = client
            .get_items_of_types_in(document.clone(), &GROUPABLE)?
            .len();
        client.run_commit("Delete annotations", |client| {
            client.delete_items_in(document.clone(), uuids.clone())
        })?;
        let after = client.get_items_of_types_in(document, &GROUPABLE)?;
        let lingering = after
            .iter()
            .filter_map(any_kiid)
            .filter(|id| uuids.contains(id))
            .count();
        if lingering > 0 {
            anyhow::bail!(
                "KiCad accepted the delete but {lingering} item(s) remain; press Ctrl+Z once to \
                 undo it"
            );
        }
        // A group removed takes only itself; anything more is a surprise.
        if after.len() + uuids.len() != before {
            anyhow::bail!(
                "KiCad removed {} item(s) for {} requested; press Ctrl+Z once to undo it",
                before.abs_diff(after.len()),
                uuids.len()
            );
        }
        Ok(uuids.len())
    })
    .await?;
    Ok(match result {
        Ok(count) => CallToolResult::json(&json!({
            "deleted": count,
            "undo": "One step: Ctrl+Z in the PCB editor",
        })),
        Err(error) => failure(error, "Delete"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dimension_needs_its_points_and_a_leader_its_text() {
        assert!(dimension_from_args(&json!({"start": {"x": 0, "y": 0}})).is_err());
        assert!(dimension_from_args(&json!({
            "kind": "leader", "start": {"x": 0, "y": 0}, "end": {"x": 5, "y": 5}
        }))
        .is_err());
        assert!(dimension_from_args(&json!({
            "start": {"x": 1, "y": 1}, "end": {"x": 1, "y": 1}
        }))
        .is_err());
        let d = dimension_from_args(&json!({
            "kind": "orthogonal", "start": {"x": 0, "y": 0}, "end": {"x": 30, "y": 4},
            "axis": "y", "precision": 1, "units": "mils"
        }))
        .unwrap();
        assert_eq!(dimension_kind(&d), "orthogonal");
        assert_eq!(d.precision, bt::DimensionPrecision::DpFixed1 as i32);
        assert_eq!(d.unit, bt::DimensionUnit::DuMils as i32);
        assert_eq!(d.layer, bt::BoardLayer::BlCmtsUser as i32);
    }

    #[test]
    fn a_barcode_checks_what_its_kind_can_carry() {
        assert!(
            barcode_from_args(&json!({"text": "abc", "kind": "code39", "x": 0, "y": 0})).is_err()
        );
        let b = barcode_from_args(&json!({"text": "SN-0042", "kind": "code39", "x": 1, "y": 2}))
            .unwrap();
        assert_eq!(
            b.height.unwrap().value_nm,
            5_000_000,
            "1-D codes default to 5 mm tall"
        );
        let q =
            barcode_from_args(&json!({"text": "https://example.com", "x": 1, "y": 2, "width": 6}))
                .unwrap();
        assert_eq!(
            q.height.unwrap().value_nm,
            6_000_000,
            "2-D codes are square by default"
        );
        assert!(barcode_from_args(&json!({"text": "x", "x": 0, "y": 0, "layer": "Top"})).is_err());
    }

    #[test]
    fn any_item_kiid_is_read_from_field_one() {
        let via = konnect_ipc::builders::build_via("GND", 1, 0.0, 0.0, 0.3, 0.6);
        let mut via = via;
        via.id = Some(kiapi::common::types::Kiid {
            value: "abc".into(),
        });
        assert_eq!(
            any_kiid(&pack_any(&via, "kiapi.board.types.Via")).as_deref(),
            Some("abc")
        );
    }
}
