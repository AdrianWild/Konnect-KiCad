//! `sch_drawing` toolset — what a schematic carries besides symbols and
//! wires: graphic shapes, text boxes, directive labels (net-class flags), bus
//! aliases, and renaming a net's labels.
//!
//! File-editing, like every schematic toolset. The item syntax here is what
//! KiCad 10.0.7 itself writes back for these items (`kicad-cli sch upgrade
//! --force` keeps each one unchanged apart from layout).

use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::{get_path, invalid_arg, require_f64, require_str, ToolContext, ToolDef};
use konnect_sexp::writer::{
    find_direct_child_blocks, new_uuid, write_atomic, write_atomic_if_unchanged,
};
use konnect_sexp::{parse_sexp, read_consistent};
use serde_json::{json, Value};

const STROKE_STYLES: &[&str] = &[
    "default",
    "solid",
    "dash",
    "dot",
    "dash_dot",
    "dash_dot_dot",
];
const FILL_TYPES: &[&str] = &["none", "outline", "background"];
const FLAG_SHAPES: &[&str] = &["round", "dot", "diamond", "rectangle"];
const LABEL_KINDS: &[&str] = &["label", "global_label", "hierarchical_label"];

pub fn tools() -> Vec<ToolDef> {
    vec![
        tool!(
            "add_schematic_graphic",
            "Draw graphic shapes on a schematic sheet in one write: rectangles, circles, arcs \
             and polylines. Purely visual — they carry no connectivity. Use them to box a \
             functional block, mark an isolation barrier or draw a note's leader line. Every \
             shape is validated before anything is written. Returns each shape's UUID; \
             `batch_delete` removes them.",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string", "description": "Path to the .kicad_sch file" },
                    "stroke_width": { "type": "number", "minimum": 0, "default": 0, "description": "Line width in mm; 0 uses the schematic's default line width" },
                    "stroke_style": { "type": "string", "enum": ["default", "solid", "dash", "dot", "dash_dot", "dash_dot_dot"], "default": "default" },
                    "fill": { "type": "string", "enum": ["none", "outline", "background"], "default": "none", "description": "'outline' fills with the line colour, 'background' with the sheet's body-fill colour" },
                    "shapes": {
                        "type": "array", "minItems": 1,
                        "description": "rectangle: x1,y1,x2,y2. circle: cx,cy,radius. arc: x1,y1 (start), mid_x,mid_y, x2,y2 (end). polyline: points [{x,y}…]. All in mm.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "type": { "type": "string", "enum": ["rectangle", "circle", "arc", "polyline"] },
                                "x1": { "type": "number" }, "y1": { "type": "number" },
                                "x2": { "type": "number" }, "y2": { "type": "number" },
                                "mid_x": { "type": "number" }, "mid_y": { "type": "number" },
                                "cx": { "type": "number" }, "cy": { "type": "number" },
                                "radius": { "type": "number", "exclusiveMinimum": 0 },
                                "points": { "type": "array", "items": { "type": "object", "properties": { "x": { "type": "number" }, "y": { "type": "number" } }, "required": ["x", "y"] } }
                            },
                            "required": ["type"]
                        }
                    }
                },
                "required": ["schematic", "shapes"]
            }),
            |args, ctx| async move { handle_add_schematic_graphic(args, ctx).await }
        ),
        tool!(
            "add_schematic_text_box",
            "Add a text box to a schematic sheet: text wrapped inside a rectangle, with an \
             optional border and fill. Better than free text for a paragraph of design notes, \
             because KiCad wraps it to the box. Returns the box's UUID.",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string", "description": "Path to the .kicad_sch file" },
                    "text": { "type": "string", "minLength": 1 },
                    "x": { "type": "number", "description": "Top-left X in mm" },
                    "y": { "type": "number", "description": "Top-left Y in mm" },
                    "width": { "type": "number", "exclusiveMinimum": 0, "description": "Box width in mm" },
                    "height": { "type": "number", "exclusiveMinimum": 0, "description": "Box height in mm" },
                    "font_size": { "type": "number", "exclusiveMinimum": 0, "default": 1.27 },
                    "justify": { "type": "string", "enum": ["left", "center", "right"], "default": "left" },
                    "border": { "type": "boolean", "default": true, "description": "Draw the box outline" },
                    "fill": { "type": "string", "enum": ["none", "outline", "background"], "default": "none" }
                },
                "required": ["schematic", "text", "x", "y", "width", "height"]
            }),
            |args, ctx| async move { handle_add_schematic_text_box(args, ctx).await }
        ),
        tool!(
            "add_directive_label",
            "Attach a net-class directive (KiCad's 'directive label', a net-class flag) to a \
             wire: the net that wire belongs to is put in the named net class, so the class's \
             track width, clearance and differential-pair rules apply to it on the board. \
             `x`,`y` must lie on a wire of the net. The class itself is defined with \
             `create_netclass`; a directive naming a class that does not exist assigns \
             nothing. Returns the directive's UUID.",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string", "description": "Path to the .kicad_sch file" },
                    "netclass": { "type": "string", "minLength": 1, "description": "Net class name, e.g. 'HV' or 'USB'" },
                    "x": { "type": "number", "description": "X on a wire of the net, in mm" },
                    "y": { "type": "number", "description": "Y on that wire" },
                    "rotation": { "type": "number", "enum": [0, 90, 180, 270], "default": 0, "description": "Which way the flag's stem points away from the wire" },
                    "shape": { "type": "string", "enum": ["round", "dot", "diamond", "rectangle"], "default": "round" }
                },
                "required": ["schematic", "netclass", "x", "y"]
            }),
            |args, ctx| async move { handle_add_directive_label(args, ctx).await }
        ),
        tool!(
            "set_bus_alias",
            "Define, replace or remove a bus alias in the project file — a name for a group of \
             signals, so a bus labelled '{USB}' carries D+, D- and VBUS without spelling them \
             out on every sheet. KiCad 10 keeps bus aliases in the .kicad_pro, not in the \
             schematic. An empty `members` list removes the alias. Returns the alias read \
             back from the file.",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string", "description": "Path to the root .kicad_sch file; the sibling .kicad_pro is edited" },
                    "name": { "type": "string", "minLength": 1, "description": "Alias name, used on a bus label as {NAME}" },
                    "members": { "type": "array", "items": { "type": "string", "minLength": 1 }, "description": "Signal names, or vector ranges like 'D[0..7]'. Empty removes the alias." }
                },
                "required": ["schematic", "name", "members"]
            }),
            |args, ctx| async move { handle_set_bus_alias(args, ctx).await }
        ),
        tool!(
            "rename_schematic_net",
            "Rename a net on one schematic sheet by renaming every label that names it: local \
             labels, global labels and hierarchical labels whose text is exactly `net`. \
             Positions and everything else are untouched. Reports how many of each kind were \
             renamed, and refuses when none match. Per sheet file: a global or hierarchical \
             net must be renamed on every sheet that names it (and a hierarchical label's \
             sheet pin in the parent — see `validate_sheet_pins`); a net named by a power \
             symbol is not renamed, because the symbol itself carries the name.",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string", "description": "Path to the .kicad_sch file" },
                    "net": { "type": "string", "minLength": 1, "description": "Current net name, exactly as the labels spell it" },
                    "new_name": { "type": "string", "minLength": 1 },
                    "label_types": { "type": "array", "items": { "type": "string", "enum": ["net_label", "global_label", "hierarchical_label"] }, "description": "Limit the rename to these label kinds. Default: all three." }
                },
                "required": ["schematic", "net", "new_name"]
            }),
            |args, ctx| async move { handle_rename_schematic_net(args, ctx).await }
        ),
    ]
}

/// Quote a string the way KiCad's schematic writer does.
fn quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// A coordinate as KiCad writes one: no exponent, no trailing zeros.
fn mm(value: f64) -> String {
    let rounded = (value * 1e6).round() / 1e6;
    let text = format!("{rounded}");
    text.strip_suffix(".0").unwrap_or(&text).to_string()
}

fn finite(value: &Value, key: &str, at: &str) -> Result<f64, CallToolResult> {
    value
        .get(key)
        .and_then(Value::as_f64)
        .filter(|number| number.is_finite())
        .ok_or_else(|| invalid_arg(&format!("{at}{key}"), "expected a finite number"))
}

fn choice<'a>(
    args: &'a Value,
    field: &str,
    allowed: &[&str],
    default: &'a str,
) -> Result<&'a str, CallToolResult> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::String(value)) if allowed.contains(&value.as_str()) => Ok(value),
        Some(_) => Err(invalid_arg(
            field,
            &format!("expected one of {}", allowed.join(", ")),
        )),
    }
}

fn stroke_and_fill(width: f64, style: &str, fill: &str) -> String {
    format!(
        "\n\t\t(stroke\n\t\t\t(width {})\n\t\t\t(type {style})\n\t\t)\n\t\t(fill\n\t\t\t(type {fill})\n\t\t)",
        mm(width)
    )
}

/// One shape as a root item of the schematic, and its UUID.
fn shape_sexp(
    shape: &Value,
    index: usize,
    width: f64,
    style: &str,
    fill: &str,
) -> Result<(String, String, &'static str), CallToolResult> {
    let at = format!("shapes[{index}].");
    let kind = shape
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_arg(&format!("{at}type"), "expected a shape type"))?;
    let uuid = new_uuid();
    let tail = format!(
        "{}\n\t\t(uuid \"{uuid}\")\n\t)",
        stroke_and_fill(width, style, fill)
    );
    let (body, name) = match kind {
        "rectangle" => {
            let (x1, y1) = (finite(shape, "x1", &at)?, finite(shape, "y1", &at)?);
            let (x2, y2) = (finite(shape, "x2", &at)?, finite(shape, "y2", &at)?);
            if (x1 - x2).abs() < 1e-9 || (y1 - y2).abs() < 1e-9 {
                return Err(invalid_arg(
                    &format!("{at}x2"),
                    "a rectangle needs two opposite corners",
                ));
            }
            (
                format!(
                    "\n\t(rectangle\n\t\t(start {} {})\n\t\t(end {} {})",
                    mm(x1),
                    mm(y1),
                    mm(x2),
                    mm(y2)
                ),
                "rectangle",
            )
        }
        "circle" => {
            let radius = finite(shape, "radius", &at)?;
            if radius <= 0.0 {
                return Err(invalid_arg(
                    &format!("{at}radius"),
                    "expected a positive radius",
                ));
            }
            (
                format!(
                    "\n\t(circle\n\t\t(center {} {})\n\t\t(radius {})",
                    mm(finite(shape, "cx", &at)?),
                    mm(finite(shape, "cy", &at)?),
                    mm(radius)
                ),
                "circle",
            )
        }
        "arc" => {
            let (x1, y1) = (finite(shape, "x1", &at)?, finite(shape, "y1", &at)?);
            let (mx, my) = (finite(shape, "mid_x", &at)?, finite(shape, "mid_y", &at)?);
            let (x2, y2) = (finite(shape, "x2", &at)?, finite(shape, "y2", &at)?);
            if ((mx - x1) * (y2 - y1) - (my - y1) * (x2 - x1)).abs() < 1e-9 {
                return Err(invalid_arg(
                    &format!("{at}mid_x"),
                    "start, mid and end lie on one line, which is not an arc",
                ));
            }
            (
                format!(
                    "\n\t(arc\n\t\t(start {} {})\n\t\t(mid {} {})\n\t\t(end {} {})",
                    mm(x1),
                    mm(y1),
                    mm(mx),
                    mm(my),
                    mm(x2),
                    mm(y2)
                ),
                "arc",
            )
        }
        "polyline" => {
            let points = super::pcb_zones::points_arg(shape, "points").map_err(|_| {
                invalid_arg(&format!("{at}points"), "expected an array of {x, y} points")
            })?;
            if points.len() < 2 {
                return Err(invalid_arg(
                    &format!("{at}points"),
                    "a polyline needs at least 2 points",
                ));
            }
            let pts = points
                .iter()
                .map(|(x, y)| format!("(xy {} {})", mm(*x), mm(*y)))
                .collect::<Vec<_>>()
                .join(" ");
            (
                format!("\n\t(polyline\n\t\t(pts\n\t\t\t{pts}\n\t\t)"),
                "polyline",
            )
        }
        other => {
            return Err(invalid_arg(
                &format!("{at}type"),
                &format!("'{other}' is not one of rectangle, circle, arc, polyline"),
            ))
        }
    };
    Ok((format!("{body}{tail}"), uuid, name))
}

/// Append `items` to the sheet and commit, refusing if the result would not
/// parse or the file changed underneath.
fn commit_items(path: &std::path::Path, items: &str) -> anyhow::Result<()> {
    let before = read_consistent(path)?;
    let after = crate::tools::sch_wiring::insert_before_close(&before, items);
    parse_sexp(&after).map_err(|error| {
        anyhow::anyhow!("refusing to write: edited schematic would not parse ({error})")
    })?;
    write_atomic_if_unchanged(path, &before, &after)?;
    Ok(())
}

fn is_schematic(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("kicad_sch"))
}

async fn handle_add_schematic_graphic(
    args: &Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let path = get_path(args, "schematic")?;
    if !is_schematic(&path) {
        return Ok(invalid_arg("schematic", "must be a .kicad_sch file"));
    }
    let width = match args.get("stroke_width") {
        None | Some(Value::Null) => 0.0,
        Some(value) => match value.as_f64().filter(|w| w.is_finite() && *w >= 0.0) {
            Some(width) => width,
            None => {
                return Ok(invalid_arg(
                    "stroke_width",
                    "expected a non-negative number",
                ))
            }
        },
    };
    let style = match choice(args, "stroke_style", STROKE_STYLES, "default") {
        Ok(style) => style,
        Err(error) => return Ok(error),
    };
    let fill = match choice(args, "fill", FILL_TYPES, "none") {
        Ok(fill) => fill,
        Err(error) => return Ok(error),
    };
    let Some(shapes) = args.get("shapes").and_then(Value::as_array) else {
        return Ok(invalid_arg("shapes", "expected an array of shapes"));
    };
    if shapes.is_empty() {
        return Ok(invalid_arg("shapes", "give at least one shape"));
    }
    let mut text = String::new();
    let mut added = Vec::new();
    for (index, shape) in shapes.iter().enumerate() {
        match shape_sexp(shape, index, width, style, fill) {
            Ok((sexp, uuid, kind)) => {
                text.push_str(&sexp);
                added.push(json!({ "uuid": uuid, "shape": kind }));
            }
            Err(error) => return Ok(error),
        }
    }
    commit_items(&path, &text)?;
    // Each shape must be in the saved file under the id it was given.
    let saved = read_consistent(&path)?;
    for item in &added {
        let uuid = item["uuid"].as_str().unwrap_or("");
        anyhow::ensure!(
            saved.contains(&format!("(uuid \"{uuid}\")")),
            "shape {uuid} is missing from {} after the write",
            path.display()
        );
    }
    Ok(CallToolResult::json(&json!({
        "schematic": path.display().to_string(),
        "count": added.len(),
        "graphics": added
    })))
}

async fn handle_add_schematic_text_box(
    args: &Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let path = get_path(args, "schematic")?;
    if !is_schematic(&path) {
        return Ok(invalid_arg("schematic", "must be a .kicad_sch file"));
    }
    let text = match require_str(args, "text") {
        Ok(text) if !text.is_empty() => text.to_string(),
        Ok(_) => return Ok(invalid_arg("text", "must not be empty")),
        Err(error) => return Ok(error),
    };
    let mut numbers = [0.0_f64; 4];
    for (slot, field) in numbers.iter_mut().zip(["x", "y", "width", "height"]) {
        match require_f64(args, field) {
            Ok(value) if value.is_finite() => *slot = value,
            Ok(_) => return Ok(invalid_arg(field, "expected a finite number")),
            Err(error) => return Ok(error),
        }
    }
    let [x, y, width, height] = numbers;
    if width <= 0.0 || height <= 0.0 {
        return Ok(invalid_arg("width", "width and height must be positive"));
    }
    let font = match args.get("font_size") {
        None | Some(Value::Null) => 1.27,
        Some(value) => match value.as_f64().filter(|s| s.is_finite() && *s > 0.0) {
            Some(size) => size,
            None => return Ok(invalid_arg("font_size", "expected a positive number")),
        },
    };
    let justify = match choice(args, "justify", &["left", "center", "right"], "left") {
        Ok(justify) => justify,
        Err(error) => return Ok(error),
    };
    let border = match args.get("border") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(border)) => *border,
        Some(_) => return Ok(invalid_arg("border", "expected true or false")),
    };
    let fill = match choice(args, "fill", FILL_TYPES, "none") {
        Ok(fill) => fill,
        Err(error) => return Ok(error),
    };
    // KiCad writes `(justify … top)`; centred text omits the horizontal word.
    let justify_words = if justify == "center" {
        "top".to_string()
    } else {
        format!("{justify} top")
    };
    // A negative stroke width is how KiCad records "no border".
    let stroke_width = if border { "0" } else { "-0.0001" };
    let uuid = new_uuid();
    let sexp = format!(
        "\n\t(text_box {}\n\t\t(exclude_from_sim no)\n\t\t(at {} {} 0)\n\t\t(size {} {})\n\t\t(margins 0.9525 0.9525 0.9525 0.9525)\n\t\t(stroke\n\t\t\t(width {stroke_width})\n\t\t\t(type solid)\n\t\t)\n\t\t(fill\n\t\t\t(type {fill})\n\t\t)\n\t\t(effects\n\t\t\t(font\n\t\t\t\t(size {} {})\n\t\t\t)\n\t\t\t(justify {justify_words})\n\t\t)\n\t\t(uuid \"{uuid}\")\n\t)",
        quote(&text),
        mm(x),
        mm(y),
        mm(width),
        mm(height),
        mm(font),
        mm(font)
    );
    commit_items(&path, &sexp)?;
    let saved = read_consistent(&path)?;
    anyhow::ensure!(
        saved.contains(&format!("(uuid \"{uuid}\")")),
        "text box is missing from {} after the write",
        path.display()
    );
    Ok(CallToolResult::json(&json!({
        "schematic": path.display().to_string(),
        "uuid": uuid,
        "x": x, "y": y, "width": width, "height": height,
        "border": border,
        "fill": fill
    })))
}

async fn handle_add_directive_label(
    args: &Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let path = get_path(args, "schematic")?;
    if !is_schematic(&path) {
        return Ok(invalid_arg("schematic", "must be a .kicad_sch file"));
    }
    let netclass = match require_str(args, "netclass") {
        Ok(name) if !name.trim().is_empty() => name.to_string(),
        Ok(_) => return Ok(invalid_arg("netclass", "must not be empty")),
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
    let rotation = match args.get("rotation") {
        None | Some(Value::Null) => 0,
        Some(value) => match value.as_f64() {
            Some(r) if [0.0, 90.0, 180.0, 270.0].contains(&r) => r as i64,
            _ => return Ok(invalid_arg("rotation", "expected 0, 90, 180 or 270")),
        },
    };
    let shape = match choice(args, "shape", FLAG_SHAPES, "round") {
        Ok(shape) => shape,
        Err(error) => return Ok(error),
    };

    // A directive that touches no wire assigns nothing, and nothing in the
    // file says so; check before writing.
    let before = read_consistent(&path)?;
    let tree = parse_sexp(&before)?;
    let on_wire = konnect_sexp::schematic::extract_wires(&tree)
        .iter()
        .any(|wire| {
            let (x1, y1, x2, y2) = (wire.x1, wire.y1, wire.x2, wire.y2);
            let within = |v: f64, a: f64, b: f64| v >= a.min(b) - 1e-6 && v <= a.max(b) + 1e-6;
            let cross = (x - x1) * (y2 - y1) - (y - y1) * (x2 - x1);
            cross.abs() < 1e-6 && within(x, x1, x2) && within(y, y1, y2)
        });
    if !on_wire {
        return Ok(invalid_arg(
            "x",
            &format!(
                "({x}, {y}) is not on a wire of this sheet; a directive label must touch the wire whose net it classifies. Nothing was written."
            ),
        ));
    }

    // The stem points away from the wire; the field sits beyond its end.
    let (dx, dy) = match rotation {
        0 => (0.0, -1.0),
        90 => (-1.0, 0.0),
        180 => (0.0, 1.0),
        _ => (1.0, 0.0),
    };
    let (field_x, field_y) = (x + dx * 3.81 + 0.6985, y + dy * 3.81);
    let uuid = new_uuid();
    let sexp = format!(
        "\n\t(netclass_flag \"\"\n\t\t(length 2.54)\n\t\t(shape {shape})\n\t\t(at {} {} {rotation})\n\t\t(fields_autoplaced yes)\n\t\t(effects\n\t\t\t(font\n\t\t\t\t(size 1.27 1.27)\n\t\t\t)\n\t\t\t(justify left bottom)\n\t\t)\n\t\t(uuid \"{uuid}\")\n\t\t(property \"Netclass\" {}\n\t\t\t(at {} {} 0)\n\t\t\t(show_name no)\n\t\t\t(do_not_autoplace no)\n\t\t\t(effects\n\t\t\t\t(font\n\t\t\t\t\t(size 1.27 1.27)\n\t\t\t\t)\n\t\t\t\t(justify left)\n\t\t\t)\n\t\t)\n\t)",
        mm(x),
        mm(y),
        quote(&netclass),
        mm(field_x),
        mm(field_y)
    );
    let after = crate::tools::sch_wiring::insert_before_close(&before, &sexp);
    parse_sexp(&after).map_err(|error| {
        anyhow::anyhow!("refusing to write: edited schematic would not parse ({error})")
    })?;
    write_atomic_if_unchanged(&path, &before, &after)?;
    Ok(CallToolResult::json(&json!({
        "schematic": path.display().to_string(),
        "uuid": uuid,
        "netclass": netclass,
        "x": x, "y": y,
        "rotation": rotation,
        "shape": shape,
        "note": "Define the class with create_netclass if it does not exist yet."
    })))
}

async fn handle_set_bus_alias(args: &Value, _ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let schematic = get_path(args, "schematic")?;
    if !is_schematic(&schematic) {
        return Ok(invalid_arg("schematic", "must be a .kicad_sch file"));
    }
    let name = match require_str(args, "name") {
        Ok(name)
            if !name.is_empty() && !name.contains(['{', '}', '[', ']', ' ', '\t', '\n', '"']) =>
        {
            name.to_string()
        }
        Ok(_) => {
            return Ok(invalid_arg(
                "name",
                "expected a name without spaces, quotes, braces or brackets",
            ))
        }
        Err(error) => return Ok(error),
    };
    let Some(items) = args.get("members").and_then(Value::as_array) else {
        return Ok(invalid_arg("members", "expected an array of signal names"));
    };
    let mut members: Vec<String> = Vec::with_capacity(items.len());
    for item in items {
        match item
            .as_str()
            .filter(|m| !m.is_empty() && !m.contains([' ', '\t', '\n', '"', '{', '}']))
        {
            Some(member) if !members.iter().any(|seen| seen == member) => {
                members.push(member.to_string())
            }
            Some(member) => {
                return Ok(invalid_arg(
                    "members",
                    &format!("'{member}' is listed twice"),
                ))
            }
            None => {
                return Ok(invalid_arg(
                    "members",
                    "every member must be a signal name without spaces, quotes or braces",
                ))
            }
        }
    }
    let project_path = schematic.with_extension("kicad_pro");
    if !project_path.is_file() {
        return Ok(CallToolResult::error(format!(
            "No project file at {} — KiCad 10 keeps bus aliases in the .kicad_pro beside the root schematic.",
            project_path.display()
        )));
    }
    let mut project: Value = serde_json::from_str(&std::fs::read_to_string(&project_path)?)
        .map_err(|e| anyhow::anyhow!("{} is not valid JSON: {e}", project_path.display()))?;
    let Some(root) = project.as_object_mut() else {
        return Ok(CallToolResult::error(format!(
            "{} is not a JSON object; the file was left alone.",
            project_path.display()
        )));
    };
    let aliases = root
        .entry("schematic")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .and_then(|schematic| {
            schematic
                .entry("bus_aliases")
                .or_insert_with(|| json!({}))
                .as_object_mut()
        });
    let Some(aliases) = aliases else {
        return Ok(CallToolResult::error(format!(
            "{}: 'schematic.bus_aliases' is not an object; the file was left alone.",
            project_path.display()
        )));
    };
    let previous = aliases.get(&name).cloned();
    let wanted = (!members.is_empty()).then(|| json!(members));
    if previous != wanted {
        match &wanted {
            Some(value) => aliases.insert(name.clone(), value.clone()),
            None => aliases.remove(&name),
        };
        let mut content = serde_json::to_string_pretty(&project)?;
        content.push('\n');
        write_atomic(&project_path, &content)?;
    }
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&project_path)?)?;
    let observed = saved["schematic"]["bus_aliases"].get(&name).cloned();
    anyhow::ensure!(
        observed == wanted,
        "bus alias '{name}' reads back differently from {}",
        project_path.display()
    );
    Ok(CallToolResult::json(&json!({
        "project": project_path.display().to_string(),
        "name": name,
        "members": observed,
        "removed": wanted.is_none() && previous.is_some(),
        "previous": previous,
        "use": format!("label a bus '{{{name}}}'")
    })))
}

async fn handle_rename_schematic_net(
    args: &Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let path = get_path(args, "schematic")?;
    if !is_schematic(&path) {
        return Ok(invalid_arg("schematic", "must be a .kicad_sch file"));
    }
    let old = match require_str(args, "net") {
        Ok(name) if !name.is_empty() => name.to_string(),
        Ok(_) => return Ok(invalid_arg("net", "must not be empty")),
        Err(error) => return Ok(error),
    };
    let new = match require_str(args, "new_name") {
        Ok(name) if !name.trim().is_empty() && !name.contains(['\n', '\r']) => name.to_string(),
        Ok(_) => return Ok(invalid_arg("new_name", "must be non-empty and one line")),
        Err(error) => return Ok(error),
    };
    if old == new {
        return Ok(invalid_arg("new_name", "is the same as the current name"));
    }
    let kinds: Vec<&str> = match args.get("label_types") {
        None | Some(Value::Null) => LABEL_KINDS.to_vec(),
        Some(Value::Array(items)) => {
            let mut kinds = Vec::new();
            for item in items {
                let kind = match item.as_str() {
                    Some("net_label") => "label",
                    Some("global_label") => "global_label",
                    Some("hierarchical_label") => "hierarchical_label",
                    _ => {
                        return Ok(invalid_arg(
                            "label_types",
                            "expected net_label, global_label or hierarchical_label",
                        ))
                    }
                };
                if !kinds.contains(&kind) {
                    kinds.push(kind);
                }
            }
            if kinds.is_empty() {
                return Ok(invalid_arg("label_types", "name at least one label kind"));
            }
            kinds
        }
        Some(_) => return Ok(invalid_arg("label_types", "expected an array")),
    };

    let before = read_consistent(&path)?;
    // Each label is a direct child of the sheet; its name is the first
    // string after the tag. Edits are collected back to front so earlier
    // byte ranges stay valid.
    let mut edits: Vec<(usize, usize)> = Vec::new();
    let mut counts = std::collections::BTreeMap::new();
    let mut already_new = 0usize;
    for (start, end) in find_direct_child_blocks(&before, "kicad_sch") {
        let block = &before[start..end];
        let Some(kind) = kinds.iter().copied().find(|kind| {
            block
                .strip_prefix('(')
                .and_then(|rest| rest.strip_prefix(kind))
                .is_some_and(|rest| rest.starts_with([' ', '\t', '\n']))
        }) else {
            continue;
        };
        let Ok(node) = parse_sexp(block) else {
            continue;
        };
        let name = node.get(1).and_then(|value| value.as_str()).unwrap_or("");
        if name == new {
            already_new += 1;
        }
        if name != old {
            continue;
        }
        // The name token: the first quoted string in the block.
        let Some(open) = block.find('"') else {
            continue;
        };
        let bytes = block.as_bytes();
        let mut close = open + 1;
        while close < bytes.len() && bytes[close] != b'"' {
            close += if bytes[close] == b'\\' { 2 } else { 1 };
        }
        if close >= bytes.len() {
            continue;
        }
        edits.push((start + open, start + close + 1));
        *counts.entry(kind).or_insert(0usize) += 1;
    }
    if edits.is_empty() {
        return Ok(CallToolResult::error(format!(
            "No label on this sheet names the net '{old}'. Nothing was written. (A net named only by a power symbol is renamed by replacing that symbol.)"
        )));
    }
    let mut after = before.clone();
    let quoted = quote(&new);
    for (from, to) in edits.iter().rev() {
        after.replace_range(*from..*to, &quoted);
    }
    parse_sexp(&after).map_err(|error| {
        anyhow::anyhow!("refusing to write: edited schematic would not parse ({error})")
    })?;
    write_atomic_if_unchanged(&path, &before, &after)?;

    let renamed: usize = counts.values().sum();
    let mut body = json!({
        "schematic": path.display().to_string(),
        "from": old,
        "to": new,
        "renamed": renamed,
        "net_labels": counts.get("label").copied().unwrap_or(0),
        "global_labels": counts.get("global_label").copied().unwrap_or(0),
        "hierarchical_labels": counts.get("hierarchical_label").copied().unwrap_or(0)
    });
    if already_new > 0 {
        body["warning"] = json!(format!(
            "{already_new} label(s) on this sheet were already named '{new}': the two nets are now one."
        ));
    }
    if counts.contains_key("hierarchical_label") {
        body["note"] = json!(
            "A hierarchical label was renamed: rename the matching sheet pin in the parent sheet too (validate_sheet_pins finds it)."
        );
    } else if counts.contains_key("global_label") {
        body["note"] = json!(
            "A global label was renamed on this sheet only; rename it on every other sheet that names the net."
        );
    }
    Ok(CallToolResult::json(&body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordinates_are_written_without_noise() {
        assert_eq!(mm(20.0), "20");
        assert_eq!(mm(1.27), "1.27");
        assert_eq!(mm(0.1 + 0.2), "0.3");
        assert_eq!(mm(-2.5400000001), "-2.54");
    }

    #[test]
    fn strings_are_quoted_like_kicad() {
        assert_eq!(quote("a \"b\" \\ c\nd"), r#""a \"b\" \\ c\nd""#);
    }

    #[test]
    fn malformed_shapes_are_refused() {
        for shape in [
            json!({ "type": "rectangle", "x1": 0, "y1": 0, "x2": 0, "y2": 5 }),
            json!({ "type": "circle", "cx": 0, "cy": 0, "radius": 0 }),
            json!({ "type": "circle", "cx": 0, "cy": 0 }),
            json!({ "type": "arc", "x1": 0, "y1": 0, "mid_x": 1, "mid_y": 0, "x2": 2, "y2": 0 }),
            json!({ "type": "polyline", "points": [{ "x": 0, "y": 0 }] }),
            json!({ "type": "hexagon" }),
            json!({}),
        ] {
            assert!(
                shape_sexp(&shape, 0, 0.0, "default", "none").is_err(),
                "accepted {shape}"
            );
        }
        let (sexp, uuid, kind) = shape_sexp(
            &json!({ "type": "rectangle", "x1": 20, "y1": 20, "x2": 60, "y2": 40 }),
            0,
            0.2,
            "dash",
            "background",
        )
        .unwrap();
        assert_eq!(kind, "rectangle");
        assert!(sexp.contains("(start 20 20)") && sexp.contains("(type dash)"));
        assert!(sexp.contains(&uuid));
        parse_sexp(sexp.trim()).unwrap();
    }
}
