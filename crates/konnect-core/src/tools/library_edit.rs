//! `library_edit` toolset — changing library parts that already exist:
//! delete a footprint, add or remove a pad (including chamfered and custom
//! shapes), edit a symbol's properties, copy a symbol to another library. The
//! symbol pin and graphic tools of the same toolset are in
//! `library_symbol_edit.rs`.
//!
//! Text-level, structure-aware edits: a block is located as a direct child of
//! its root, never by a pattern that could match inside a string or a nested
//! node, and nothing else in the file is re-serialized. Every edit is parsed
//! before it is written and answered from the saved file.

use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::{get_path, invalid_arg, require_f64, require_str, ToolContext, ToolDef};
use konnect_sexp::parse_sexp;
use konnect_sexp::writer::{find_direct_child_blocks, new_uuid, write_atomic};
use serde_json::{json, Value};
use std::path::Path;

const PAD_TYPES: &[&str] = &["smd", "thru_hole", "np_thru_hole", "connect"];
const PAD_SHAPES: &[&str] = &[
    "rect",
    "oval",
    "circle",
    "roundrect",
    "chamfered_rect",
    "custom",
];
/// Fabrication properties a pad can carry, as (argument value, file token).
const PAD_PROPERTIES: &[(&str, &str)] = &[
    ("bga", "pad_prop_bga"),
    ("fiducial_global", "pad_prop_fiducial_glob"),
    ("fiducial_local", "pad_prop_fiducial_loc"),
    ("testpoint", "pad_prop_testpoint"),
    ("heatsink", "pad_prop_heatsink"),
    ("castellated", "pad_prop_castellated"),
    ("mechanical", "pad_prop_mechanical"),
];
/// Symbol properties this tool edits, as (argument, property name in file).
const SYMBOL_PROPERTIES: &[(&str, &str)] = &[
    ("reference", "Reference"),
    ("value", "Value"),
    ("footprint", "Footprint"),
    ("datasheet", "Datasheet"),
    ("description", "Description"),
    ("keywords", "ki_keywords"),
    ("footprint_filters", "ki_fp_filters"),
];

/// Schema of the corners a chamfered pad cuts, shared with `edit_footprint_pad`.
pub(super) fn chamfer_corners_schema(description: &str) -> Value {
    json!({
        "type": "array", "minItems": 1, "uniqueItems": true,
        "items": { "type": "string", "enum": CHAMFER_CORNERS },
        "description": description
    })
}

/// Schema of a custom pad's polygons, shared with `edit_footprint_pad`.
pub(super) fn primitives_schema(description: &str) -> Value {
    json!({
        "type": "array", "minItems": 1,
        "description": description,
        "items": {
            "type": "object",
            "properties": {
                "points": {
                    "type": "array", "minItems": 3,
                    "items": {
                        "type": "object",
                        "properties": { "x": { "type": "number" }, "y": { "type": "number" } },
                        "required": ["x", "y"]
                    }
                },
                "stroke_width_mm": { "type": "number", "minimum": 0, "description": "Outline width added around the polygon (default 0)" }
            },
            "required": ["points"]
        }
    })
}

pub fn tools() -> Vec<ToolDef> {
    vec![
        tool!(
            "delete_footprint",
            "Delete one footprint (.kicad_mod file) from a footprint library. The file must \
             parse as a footprint, so a mistyped path cannot delete something else. Boards \
             that already placed the footprint keep their own copy.",
            json!({
                "type": "object",
                "properties": {
                    "footprint_path": { "type": "string", "description": "Path to the .kicad_mod file" }
                },
                "required": ["footprint_path"]
            }),
            |args, ctx| async move { handle_delete_footprint(args, ctx).await }
        ),
        tool!(
            "add_footprint_pad",
            "Add one pad to an existing footprint (.kicad_mod), leaving everything else in the \
             file untouched. Besides the geometry `create_footprint` takes, a pad can carry a \
             fabrication property (test point, fiducial, heatsink, castellated, BGA) and its \
             own solder-mask and paste margins. Shapes include KiCad's chamfered rectangle \
             (`chamfer_ratio` and `chamfer_corners`, optionally with the other corners \
             rounded) and the custom pad: an anchor (`anchor_shape`, sized by width/height) \
             merged with the filled polygons in `primitives`, in pad-local millimetres. \
             Refused: a pad number that already exists unless `allow_duplicate_number` is \
             set (several pads sharing a number are one electrical pin, e.g. a thermal pad \
             split in two); chamfer arguments on another shape; custom arguments on another \
             shape; a chamfered rectangle without corners; a custom pad without polygons, or \
             with a polygon of fewer than 3 points or no area; a round anchor that is not \
             square. The shape is answered as read back from the saved file.",
            json!({
                "type": "object",
                "properties": {
                    "footprint_path": { "type": "string", "description": "Path to the .kicad_mod file" },
                    "number": { "type": "string", "description": "Pad number/name; empty for an unnumbered mechanical pad" },
                    "type": { "type": "string", "enum": ["smd", "thru_hole", "np_thru_hole", "connect"] },
                    "shape": { "type": "string", "enum": ["rect", "oval", "circle", "roundrect", "chamfered_rect", "custom"] },
                    "x": { "type": "number" }, "y": { "type": "number" },
                    "width": { "type": "number", "exclusiveMinimum": 0, "description": "Pad width in mm; for a custom pad, the anchor's width" },
                    "height": { "type": "number", "exclusiveMinimum": 0, "description": "Pad height in mm; for a custom pad, the anchor's height" },
                    "rotation": { "type": "number", "default": 0 },
                    "drill": { "type": "number", "exclusiveMinimum": 0, "description": "Drill diameter in mm; required for thru_hole and np_thru_hole" },
                    "roundrect_rratio": { "type": "number", "minimum": 0, "maximum": 0.5, "description": "Corner radius ratio for shape 'roundrect' (default 0.25), or of the corners a 'chamfered_rect' leaves uncut (default 0, square)" },
                    "chamfer_ratio": { "type": "number", "minimum": 0, "maximum": 0.5, "description": "Shape 'chamfered_rect' only: chamfer size as a fraction of the shorter side (default 0.2)" },
                    "chamfer_corners": chamfer_corners_schema("Shape 'chamfered_rect' only (required there): the corners to cut"),
                    "anchor_shape": { "type": "string", "enum": ["rect", "circle"], "description": "Shape 'custom' only: the anchor pad the polygons are merged with (default rect); a circle needs equal width and height" },
                    "custom_clearance": { "type": "string", "enum": ["outline", "convexhull"], "description": "Shape 'custom' only: clearance follows the pad outline (default) or its convex hull" },
                    "primitives": primitives_schema("Shape 'custom' only (required there): filled polygons merged with the anchor, in mm relative to the pad position and unrotated"),
                    "layers": { "type": "array", "items": { "type": "string" }, "description": "Pad layers. Default: F.Cu/F.Paste/F.Mask for smd, *.Cu/*.Mask for through-hole, F.Cu/F.Mask for connect." },
                    "property": { "type": "string", "enum": ["bga", "fiducial_global", "fiducial_local", "testpoint", "heatsink", "castellated", "mechanical"], "description": "Fabrication property" },
                    "solder_mask_margin": { "type": "number", "description": "Per-pad solder-mask expansion in mm (negative shrinks the opening)" },
                    "solder_paste_margin": { "type": "number", "description": "Per-pad paste margin in mm (negative shrinks the aperture)" },
                    "allow_duplicate_number": { "type": "boolean", "default": false }
                },
                "required": ["footprint_path", "number", "type", "shape", "x", "y", "width", "height"]
            }),
            |args, ctx| async move { handle_add_footprint_pad(args, ctx).await }
        ),
        tool!(
            "delete_footprint_pad",
            "Remove a pad from an existing footprint (.kicad_mod) by pad number, leaving \
             everything else untouched. When several pads share the number the call is \
             refused unless `match_all` is set.",
            json!({
                "type": "object",
                "properties": {
                    "footprint_path": { "type": "string", "description": "Path to the .kicad_mod file" },
                    "pad_number": { "type": "string" },
                    "match_all": { "type": "boolean", "default": false, "description": "Remove every pad with this number" }
                },
                "required": ["footprint_path", "pad_number"]
            }),
            |args, ctx| async move { handle_delete_footprint_pad(args, ctx).await }
        ),
        tool!(
            "edit_symbol_properties",
            "Edit the properties of a symbol that already exists in a .kicad_sym library, \
             without touching its pins or graphics: reference prefix, default value, default \
             footprint, datasheet, description, search keywords and footprint filters. An \
             omitted property is left as it is. Placed copies in schematics are not changed \
             until `update_symbols_from_library`.",
            json!({
                "type": "object",
                "properties": {
                    "library_path": { "type": "string", "description": "Path to the .kicad_sym library file" },
                    "symbol_name": { "type": "string" },
                    "reference": { "type": "string", "description": "Reference prefix, e.g. 'U'" },
                    "value": { "type": "string" },
                    "footprint": { "type": "string", "description": "Default footprint as Library:Name" },
                    "datasheet": { "type": "string" },
                    "description": { "type": "string" },
                    "keywords": { "type": "string", "description": "Space-separated search keywords" },
                    "footprint_filters": { "type": "string", "description": "Space-separated footprint name patterns, e.g. 'SOIC*3.9x4.9mm*P1.27mm*'" }
                },
                "required": ["library_path", "symbol_name"]
            }),
            |args, ctx| async move { handle_edit_symbol_properties(args, ctx).await }
        ),
        tool!(
            "copy_symbol",
            "Copy a symbol from one .kicad_sym library into another, optionally under a new \
             name — for example to start a project library from a stock part and then edit \
             it. A symbol derived from another (`extends`) brings its parent along when the \
             target does not have it. A name the target already defines is refused. The \
             target library must exist (see `create_symbol` to start one).",
            json!({
                "type": "object",
                "properties": {
                    "source_library": { "type": "string", "description": "Path to the .kicad_sym to copy from" },
                    "symbol_name": { "type": "string" },
                    "target_library": { "type": "string", "description": "Path to the .kicad_sym to copy into" },
                    "new_name": { "type": "string", "description": "Name in the target library. Default: the same name." }
                },
                "required": ["source_library", "symbol_name", "target_library"]
            }),
            |args, ctx| async move { handle_copy_symbol(args, ctx).await }
        ),
    ]
}

pub(super) fn quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

pub(super) fn mm(value: f64) -> String {
    let rounded = (value * 1e6).round() / 1e6;
    let text = format!("{rounded}");
    text.strip_suffix(".0").unwrap_or(&text).to_string()
}

pub(super) fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(extension))
}

/// The byte range of the first quoted string in `block`, quotes included.
pub(super) fn first_string_range(block: &str) -> Option<(usize, usize)> {
    let open = block.find('"')?;
    let bytes = block.as_bytes();
    let mut close = open + 1;
    while close < bytes.len() && bytes[close] != b'"' {
        close += if bytes[close] == b'\\' { 2 } else { 1 };
    }
    (close < bytes.len()).then_some((open, close + 1))
}

/// The byte range of the `n`-th (0-based) quoted string in `block`.
fn nth_string_range(block: &str, n: usize) -> Option<(usize, usize)> {
    let mut offset = 0;
    for index in 0..=n {
        let (open, close) = first_string_range(&block[offset..])?;
        if index == n {
            return Some((offset + open, offset + close));
        }
        offset += close;
    }
    None
}

/// Direct children of `root_tag` whose head is `tag`, with the value of
/// their first atom (a pad number, a symbol or property name).
pub(super) fn named_children(
    content: &str,
    root_tag: &str,
    tag: &str,
) -> Vec<(String, usize, usize)> {
    let open = format!("({tag}");
    find_direct_child_blocks(content, root_tag)
        .into_iter()
        .filter(|(start, end)| {
            let block = &content[*start..*end];
            block.starts_with(&open)
                && block[open.len()..]
                    .chars()
                    .next()
                    .is_some_and(char::is_whitespace)
        })
        .filter_map(|(start, end)| {
            let node = parse_sexp(&content[start..end]).ok()?;
            let name = node.get(1).and_then(|n| n.as_str())?.to_string();
            Some((name, start, end))
        })
        .collect()
}

/// Corners KiCad can chamfer, in the order it writes them.
pub(super) const CHAMFER_CORNERS: &[&str] =
    &["top_left", "top_right", "bottom_left", "bottom_right"];

/// A refused argument: the field, and why.
pub(super) type ArgRefusal = (&'static str, String);

/// One filled polygon of a custom pad, in pad-local millimetres.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct PadPolygon {
    pub(super) points: Vec<(f64, f64)>,
    pub(super) stroke_width_mm: f64,
}

/// The chamfer and custom-shape arguments `add_footprint_pad` and
/// `edit_footprint_pad` share, each checked on its own; which shape they
/// belong to is decided by the caller.
#[derive(Debug, Default)]
pub(super) struct PadShapeArgs {
    pub(super) roundrect_rratio: Option<f64>,
    pub(super) chamfer_ratio: Option<f64>,
    pub(super) chamfer_corners: Option<Vec<&'static str>>,
    pub(super) anchor_shape: Option<&'static str>,
    pub(super) custom_clearance: Option<&'static str>,
    pub(super) primitives: Option<Vec<PadPolygon>>,
}

impl PadShapeArgs {
    pub(super) fn has_chamfer(&self) -> bool {
        self.chamfer_ratio.is_some() || self.chamfer_corners.is_some()
    }

    pub(super) fn has_custom(&self) -> bool {
        self.anchor_shape.is_some() || self.custom_clearance.is_some() || self.primitives.is_some()
    }

    /// The first custom-pad argument given, to name in a refusal.
    pub(super) fn first_custom_field(&self) -> &'static str {
        if self.primitives.is_some() {
            "primitives"
        } else if self.anchor_shape.is_some() {
            "anchor_shape"
        } else {
            "custom_clearance"
        }
    }

    pub(super) fn first_chamfer_field(&self) -> &'static str {
        if self.chamfer_corners.is_some() {
            "chamfer_corners"
        } else {
            "chamfer_ratio"
        }
    }
}

fn pad_ratio_arg(args: &Value, field: &'static str) -> Result<Option<f64>, ArgRefusal> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => match value.as_f64() {
            Some(ratio) if ratio.is_finite() && (0.0..=0.5).contains(&ratio) => Ok(Some(ratio)),
            _ => Err((field, "must be a number from 0 to 0.5".to_string())),
        },
    }
}

fn pad_choice_arg(
    args: &Value,
    field: &'static str,
    choices: &[&'static str],
) -> Result<Option<&'static str>, ArgRefusal> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => choices
            .iter()
            .find(|choice| **choice == value.as_str())
            .map(|choice| Some(*choice))
            .ok_or_else(|| (field, format!("expected one of {}", choices.join(", ")))),
        Some(_) => Err((field, "expected a string".to_string())),
    }
}

/// Twice the signed area of a polygon (the shoelace sum).
fn doubled_area(points: &[(f64, f64)]) -> f64 {
    points
        .iter()
        .zip(points.iter().cycle().skip(1))
        .map(|((x1, y1), (x2, y2))| x1 * y2 - x2 * y1)
        .sum()
}

/// Read and check `roundrect_rratio`, `chamfer_ratio`, `chamfer_corners`,
/// `anchor_shape`, `custom_clearance` and `primitives`.
pub(super) fn pad_shape_args(args: &Value) -> Result<PadShapeArgs, ArgRefusal> {
    let mut parsed = PadShapeArgs {
        roundrect_rratio: pad_ratio_arg(args, "roundrect_rratio")?,
        chamfer_ratio: pad_ratio_arg(args, "chamfer_ratio")?,
        anchor_shape: pad_choice_arg(args, "anchor_shape", &["rect", "circle"])?,
        custom_clearance: pad_choice_arg(args, "custom_clearance", &["outline", "convexhull"])?,
        ..PadShapeArgs::default()
    };
    match args.get("chamfer_corners") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            let mut corners = Vec::new();
            for item in items {
                let Some(corner) = item
                    .as_str()
                    .and_then(|name| CHAMFER_CORNERS.iter().find(|c| **c == name))
                else {
                    return Err((
                        "chamfer_corners",
                        format!("every entry must be one of {}", CHAMFER_CORNERS.join(", ")),
                    ));
                };
                if corners.contains(corner) {
                    return Err(("chamfer_corners", format!("'{corner}' is listed twice")));
                }
                corners.push(*corner);
            }
            if corners.is_empty() {
                return Err((
                    "chamfer_corners",
                    "name at least one corner; a chamfered rectangle without one is a plain rectangle"
                        .to_string(),
                ));
            }
            corners.sort_by_key(|corner| CHAMFER_CORNERS.iter().position(|c| c == corner));
            parsed.chamfer_corners = Some(corners);
        }
        Some(_) => {
            return Err((
                "chamfer_corners",
                "expected an array of corner names".to_string(),
            ))
        }
    }
    match args.get("primitives") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            if items.is_empty() {
                return Err((
                    "primitives",
                    "a custom pad needs at least one polygon".to_string(),
                ));
            }
            let mut polygons = Vec::new();
            for (index, item) in items.iter().enumerate() {
                let Some(object) = item.as_object() else {
                    return Err((
                        "primitives",
                        format!("primitives[{index}] must be an object"),
                    ));
                };
                if let Some(key) = object
                    .keys()
                    .find(|key| !matches!(key.as_str(), "points" | "stroke_width_mm"))
                {
                    return Err((
                        "primitives",
                        format!("primitives[{index}].{key} is not a polygon field (points, stroke_width_mm)"),
                    ));
                }
                let mut points = Vec::new();
                for (at, point) in object
                    .get("points")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                    .iter()
                    .enumerate()
                {
                    match (
                        point.get("x").and_then(Value::as_f64),
                        point.get("y").and_then(Value::as_f64),
                    ) {
                        (Some(x), Some(y)) if x.is_finite() && y.is_finite() => points.push((x, y)),
                        _ => {
                            return Err((
                                "primitives",
                                format!(
                                    "primitives[{index}].points[{at}] needs finite numeric x and y"
                                ),
                            ))
                        }
                    }
                }
                if points.len() < 3 {
                    return Err((
                        "primitives",
                        format!("primitives[{index}] needs at least 3 points"),
                    ));
                }
                if doubled_area(&points).abs() < 1e-12 {
                    return Err((
                        "primitives",
                        format!("primitives[{index}] encloses no area (its points are collinear)"),
                    ));
                }
                let stroke_width_mm = match object.get("stroke_width_mm") {
                    None | Some(Value::Null) => 0.0,
                    Some(value) => match value.as_f64() {
                        Some(width) if width.is_finite() && width >= 0.0 => width,
                        _ => {
                            return Err((
                                "primitives",
                                format!("primitives[{index}].stroke_width_mm must be a number of at least 0"),
                            ))
                        }
                    },
                };
                polygons.push(PadPolygon {
                    points,
                    stroke_width_mm,
                });
            }
            parsed.primitives = Some(polygons);
        }
        Some(_) => return Err(("primitives", "expected an array of polygons".to_string())),
    }
    Ok(parsed)
}

/// The children that make a `roundrect` pad a chamfered rectangle, as KiCad
/// writes them: the corner radius ratio of the corners left square (0 for a
/// plain chamfered rectangle), the chamfer ratio and the chamfered corners.
pub(super) fn chamfer_children(rratio: f64, chamfer_ratio: f64, corners: &[&str]) -> Vec<String> {
    vec![
        format!("(roundrect_rratio {})", mm(rratio)),
        format!("(chamfer_ratio {})", mm(chamfer_ratio)),
        format!("(chamfer {})", corners.join(" ")),
    ]
}

/// The `(options …)` and `(primitives …)` children of a custom pad. `indent`
/// is the indentation of the pad's own children on a multi-line pad, `None`
/// for a pad written on one line.
pub(super) fn custom_children(
    anchor: &str,
    clearance: &str,
    polygons: &[PadPolygon],
    indent: Option<&str>,
) -> Vec<String> {
    let polygon_text = |polygon: &PadPolygon, inner: &str, deeper: &str| {
        let points = polygon
            .points
            .iter()
            .map(|(x, y)| format!("(xy {} {})", mm(*x), mm(*y)))
            .collect::<Vec<_>>()
            .join(" ");
        match indent {
            Some(_) => format!(
                "(gr_poly\n{deeper}(pts\n{deeper}\t{points}\n{deeper})\n{deeper}(width {})\n{deeper}(fill yes)\n{inner})",
                mm(polygon.stroke_width_mm)
            ),
            None => format!(
                "(gr_poly (pts {points}) (width {}) (fill yes))",
                mm(polygon.stroke_width_mm)
            ),
        }
    };
    match indent {
        Some(indent) => {
            let inner = format!("{indent}\t");
            let deeper = format!("{inner}\t");
            let polygons = polygons
                .iter()
                .map(|polygon| format!("{inner}{}", polygon_text(polygon, &inner, &deeper)))
                .collect::<Vec<_>>()
                .join("\n");
            vec![
                format!(
                    "(options\n{inner}(clearance {clearance})\n{inner}(anchor {anchor})\n{indent})"
                ),
                format!("(primitives\n{polygons}\n{indent})"),
            ]
        }
        None => vec![
            format!("(options (clearance {clearance}) (anchor {anchor}))"),
            format!(
                "(primitives {})",
                polygons
                    .iter()
                    .map(|polygon| polygon_text(polygon, "", ""))
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
        ],
    }
}

/// What a pad's shape is, read from the pad as written: `chamfered_rect` for
/// a `roundrect` that chamfers a corner, `custom` with its anchor and polygon
/// count, or KiCad's own shape token.
pub(super) fn pad_shape_report(pad: &konnect_sexp::SexpNode) -> Value {
    let token = pad.get(3).and_then(|n| n.as_str()).unwrap_or("");
    let size = pad
        .find("size")
        .map(|size| json!([size.get_f64(1), size.get_f64(2)]));
    let corners: Vec<&str> = pad
        .find("chamfer")
        .and_then(|chamfer| chamfer.children())
        .map(|children| children.iter().skip(1).filter_map(|c| c.as_str()).collect())
        .unwrap_or_default();
    let mut report = json!({
        "number": pad.get(1).and_then(|n| n.as_str()),
        "shape": token,
        "size": size,
    });
    if let Some(ratio) = pad.find_f64("roundrect_rratio") {
        report["roundrect_rratio"] = json!(ratio);
    }
    if token == "roundrect" && !corners.is_empty() {
        report["shape"] = json!("chamfered_rect");
        report["chamfer_ratio"] = json!(pad.find_f64("chamfer_ratio"));
        report["chamfer_corners"] = json!(corners);
    }
    if token == "custom" {
        let options = pad.find("options");
        report["anchor_shape"] = json!(options.and_then(|o| o.find_str("anchor")));
        report["custom_clearance"] = json!(options.and_then(|o| o.find_str("clearance")));
        report["primitive_count"] = json!(pad
            .find("primitives")
            .and_then(|p| p.children())
            .map_or(0, |children| children.len().saturating_sub(1)));
    }
    report
}

/// Read a footprint file, proving its root is a footprint.
fn read_footprint(path: &Path) -> Result<String, CallToolResult> {
    if !has_extension(path, "kicad_mod") {
        return Err(invalid_arg("footprint_path", "must be a .kicad_mod file"));
    }
    let content = std::fs::read_to_string(path)
        .map_err(|error| invalid_arg("footprint_path", &format!("cannot read file: {error}")))?;
    let root = parse_sexp(&content)
        .map_err(|error| invalid_arg("footprint_path", &format!("does not parse: {error}")))?;
    if root.head() != Some("footprint") {
        return Err(invalid_arg(
            "footprint_path",
            &crate::tools::footprint_root_reason(root.head()),
        ));
    }
    Ok(content)
}

async fn handle_delete_footprint(
    args: &Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let path = get_path(args, "footprint_path")?;
    let content = match read_footprint(&path) {
        Ok(content) => content,
        Err(error) => return Ok(error),
    };
    let name = parse_sexp(&content)
        .ok()
        .and_then(|root| root.get(1).and_then(|n| n.as_str()).map(String::from))
        .unwrap_or_default();
    std::fs::remove_file(&path)?;
    anyhow::ensure!(
        !path.exists(),
        "{} still exists after deletion",
        path.display()
    );
    Ok(CallToolResult::json(&json!({
        "deleted": path.display().to_string(),
        "footprint": name
    })))
}

async fn handle_add_footprint_pad(
    args: &Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let path = get_path(args, "footprint_path")?;
    let content = match read_footprint(&path) {
        Ok(content) => content,
        Err(error) => return Ok(error),
    };
    let number = match args.get("number").and_then(Value::as_str) {
        Some(number) if !number.contains(['\n', '\r']) => number.to_string(),
        _ => return Ok(invalid_arg("number", "expected a one-line string")),
    };
    let pad_type = match require_str(args, "type") {
        Ok(kind) if PAD_TYPES.contains(&kind) => kind,
        Ok(_) => {
            return Ok(invalid_arg(
                "type",
                &format!("expected one of {}", PAD_TYPES.join(", ")),
            ))
        }
        Err(error) => return Ok(error),
    };
    let shape = match require_str(args, "shape") {
        Ok(shape) if PAD_SHAPES.contains(&shape) => shape,
        Ok(_) => {
            return Ok(invalid_arg(
                "shape",
                &format!("expected one of {}", PAD_SHAPES.join(", ")),
            ))
        }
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
    if shape == "circle" && (width - height).abs() > 1e-9 {
        return Ok(invalid_arg(
            "height",
            "a circle pad needs equal width and height",
        ));
    }
    let shape_args = match pad_shape_args(args) {
        Ok(parsed) => parsed,
        Err((field, reason)) => return Ok(invalid_arg(field, &reason)),
    };
    if shape_args.has_chamfer() && shape != "chamfered_rect" {
        return Ok(invalid_arg(
            shape_args.first_chamfer_field(),
            "applies only to shape 'chamfered_rect'",
        ));
    }
    if shape_args.has_custom() && shape != "custom" {
        return Ok(invalid_arg(
            shape_args.first_custom_field(),
            "applies only to shape 'custom'",
        ));
    }
    if shape == "chamfered_rect" && shape_args.chamfer_corners.is_none() {
        return Ok(invalid_arg(
            "chamfer_corners",
            "is required for shape 'chamfered_rect': name the corners to cut",
        ));
    }
    if shape == "custom" && shape_args.primitives.is_none() {
        return Ok(invalid_arg(
            "primitives",
            "is required for shape 'custom': give at least one polygon",
        ));
    }
    let anchor = shape_args.anchor_shape.unwrap_or("rect");
    if shape == "custom" && anchor == "circle" && (width - height).abs() > 1e-9 {
        return Ok(invalid_arg(
            "height",
            "a circular anchor needs equal width and height",
        ));
    }
    let optional = |field: &str| -> Result<Option<f64>, CallToolResult> {
        match args.get(field) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => value
                .as_f64()
                .filter(|v| v.is_finite())
                .map(Some)
                .ok_or_else(|| invalid_arg(field, "expected a finite number")),
        }
    };
    let (rotation, drill, mask, paste) = match (
        optional("rotation"),
        optional("drill"),
        optional("solder_mask_margin"),
        optional("solder_paste_margin"),
    ) {
        (Ok(a), Ok(b), Ok(c), Ok(d)) => (a.unwrap_or(0.0), b, c, d),
        (Err(e), ..) | (_, Err(e), ..) | (_, _, Err(e), _) | (.., Err(e)) => return Ok(e),
    };
    let ratio = shape_args.roundrect_rratio;
    let drilled = matches!(pad_type, "thru_hole" | "np_thru_hole");
    match (drilled, drill) {
        (true, None) => return Ok(invalid_arg("drill", "is required for a through-hole pad")),
        (true, Some(d)) if d <= 0.0 || d > width.min(height) + 1e-9 => {
            if d <= 0.0 || pad_type == "thru_hole" {
                return Ok(invalid_arg(
                    "drill",
                    "must be positive and, for a plated pad, no larger than the pad",
                ));
            }
        }
        (false, Some(_)) => return Ok(invalid_arg("drill", "applies only to through-hole pads")),
        _ => {}
    }
    if ratio.is_some() && !matches!(shape, "roundrect" | "chamfered_rect") {
        return Ok(invalid_arg(
            "roundrect_rratio",
            "applies only to shapes 'roundrect' and 'chamfered_rect'",
        ));
    }
    let layers: Vec<String> = match args.get("layers") {
        None | Some(Value::Null) => match pad_type {
            "smd" => vec!["F.Cu", "F.Paste", "F.Mask"],
            "connect" => vec!["F.Cu", "F.Mask"],
            _ => vec!["*.Cu", "*.Mask"],
        }
        .into_iter()
        .map(String::from)
        .collect(),
        Some(Value::Array(items)) => {
            let mut layers = Vec::new();
            for item in items {
                match item.as_str().filter(|l| {
                    !l.is_empty()
                        && l.chars().all(|c| {
                            c.is_ascii_alphanumeric() || matches!(c, '.' | '*' | '&' | '_')
                        })
                }) {
                    Some(layer) => layers.push(layer.to_string()),
                    None => return Ok(invalid_arg("layers", "every entry must be a layer name")),
                }
            }
            if layers.is_empty() {
                return Ok(invalid_arg("layers", "name at least one layer"));
            }
            layers
        }
        Some(_) => return Ok(invalid_arg("layers", "expected an array of layer names")),
    };
    let property = match args.get("property") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) => match PAD_PROPERTIES.iter().find(|(arg, _)| arg == name) {
            Some((_, token)) => Some(*token),
            None => {
                return Ok(invalid_arg(
                    "property",
                    &format!(
                        "expected one of {}",
                        PAD_PROPERTIES
                            .iter()
                            .map(|(a, _)| *a)
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                ))
            }
        },
        Some(_) => return Ok(invalid_arg("property", "expected a string")),
    };
    let allow_duplicate = match args.get("allow_duplicate_number") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(allow)) => *allow,
        Some(_) => {
            return Ok(invalid_arg(
                "allow_duplicate_number",
                "expected true or false",
            ))
        }
    };

    let pads = named_children(&content, "footprint", "pad");
    if !number.is_empty() && !allow_duplicate && pads.iter().any(|(n, _, _)| *n == number) {
        return Ok(invalid_arg(
            "number",
            &format!("pad '{number}' already exists; set allow_duplicate_number to add another pad of the same pin"),
        ));
    }

    // KiCad writes a chamfered rectangle as a `roundrect` that chamfers.
    let shape_token = if shape == "chamfered_rect" {
        "roundrect"
    } else {
        shape
    };
    let mut lines = vec![format!(
        "\t(pad {} {pad_type} {shape_token}",
        quote(&number)
    )];
    lines.push(if rotation == 0.0 {
        format!("\t\t(at {} {})", mm(x), mm(y))
    } else {
        format!("\t\t(at {} {} {})", mm(x), mm(y), mm(rotation))
    });
    lines.push(format!("\t\t(size {} {})", mm(width), mm(height)));
    if let Some(drill) = drill {
        lines.push(format!("\t\t(drill {})", mm(drill)));
    }
    if let Some(token) = property {
        lines.push(format!("\t\t(property {token})"));
    }
    lines.push(format!(
        "\t\t(layers {})",
        layers
            .iter()
            .map(|l| quote(l))
            .collect::<Vec<_>>()
            .join(" ")
    ));
    if shape == "roundrect" {
        lines.push(format!(
            "\t\t(roundrect_rratio {})",
            mm(ratio.unwrap_or(0.25))
        ));
    }
    if shape == "chamfered_rect" {
        let corners = shape_args.chamfer_corners.as_deref().unwrap_or_default();
        for child in chamfer_children(
            ratio.unwrap_or(0.0),
            shape_args.chamfer_ratio.unwrap_or(0.2),
            corners,
        ) {
            lines.push(format!("\t\t{child}"));
        }
    }
    if let Some(mask) = mask {
        lines.push(format!("\t\t(solder_mask_margin {})", mm(mask)));
    }
    if let Some(paste) = paste {
        lines.push(format!("\t\t(solder_paste_margin {})", mm(paste)));
    }
    if shape == "custom" {
        let polygons = shape_args.primitives.as_deref().unwrap_or_default();
        let clearance = shape_args.custom_clearance.unwrap_or("outline");
        for child in custom_children(anchor, clearance, polygons, Some("\t\t")) {
            lines.push(format!("\t\t{child}"));
        }
    }
    let uuid = new_uuid();
    lines.push(format!("\t\t(uuid \"{uuid}\")"));
    lines.push("\t)".to_string());
    let newline = if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let pad = lines.join("\n").replace('\n', newline);

    // After the last pad when there is one, so pads stay together; otherwise
    // before the footprint's closing parenthesis.
    let insert_at = pads
        .iter()
        .map(|(_, _, end)| *end)
        .max()
        .unwrap_or_else(|| content.trim_end().len().saturating_sub(1));
    let (head, tail) = content.split_at(insert_at);
    let after = if pads.is_empty() {
        format!("{}{newline}{pad}{newline}{tail}", head.trim_end())
    } else {
        format!("{head}{newline}{pad}{tail}")
    };
    parse_sexp(&after).map_err(|error| {
        anyhow::anyhow!("refusing to write: footprint would not parse ({error})")
    })?;
    // Refused if the footprint changed since it was read.
    konnect_sexp::write_atomic_if_unchanged(&path, &content, &after)?;
    let saved = std::fs::read_to_string(&path)?;
    let now = named_children(&saved, "footprint", "pad");
    let written = now.iter().find_map(|(_, start, end)| {
        let node = parse_sexp(&saved[*start..*end]).ok()?;
        (node.find_str("uuid") == Some(uuid.as_str())).then_some(node)
    });
    let Some(written) = written.filter(|_| now.len() == pads.len() + 1) else {
        anyhow::bail!("pad is missing from {} after the write", path.display());
    };
    let shape_read_back = pad_shape_report(&written);
    anyhow::ensure!(
        shape_read_back["shape"] == json!(shape),
        "pad '{number}' reads back as shape {} from {}, not {shape}",
        shape_read_back["shape"],
        path.display()
    );
    Ok(CallToolResult::json(&json!({
        "footprint_path": path.display().to_string(),
        "added_pad": number,
        "uuid": uuid,
        "pad_count": now.len(),
        "layers": layers,
        "property": property,
        "shape": shape_read_back
    })))
}

async fn handle_delete_footprint_pad(
    args: &Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let path = get_path(args, "footprint_path")?;
    let content = match read_footprint(&path) {
        Ok(content) => content,
        Err(error) => return Ok(error),
    };
    let number = match args.get("pad_number").and_then(Value::as_str) {
        Some(number) => number.to_string(),
        None => return Ok(invalid_arg("pad_number", "expected a string")),
    };
    let match_all = match args.get("match_all") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(all)) => *all,
        Some(_) => return Ok(invalid_arg("match_all", "expected true or false")),
    };
    let pads = named_children(&content, "footprint", "pad");
    let matches: Vec<_> = pads.iter().filter(|(n, _, _)| *n == number).collect();
    if matches.is_empty() {
        return Ok(invalid_arg(
            "pad_number",
            &format!("the footprint has no pad '{number}'; nothing was written"),
        ));
    }
    if matches.len() > 1 && !match_all {
        return Ok(invalid_arg(
            "pad_number",
            &format!(
                "{} pads are numbered '{number}'; set match_all to remove them all",
                matches.len()
            ),
        ));
    }
    let mut after = content.clone();
    for (_, start, end) in matches.iter().rev() {
        // Take the pad's own line: its indentation and the preceding newline.
        let line_start = content[..*start].rfind('\n').map_or(*start, |at| at);
        let from = if content[line_start..*start].trim().is_empty() {
            line_start
        } else {
            *start
        };
        after.replace_range(from..*end, "");
    }
    parse_sexp(&after).map_err(|error| {
        anyhow::anyhow!("refusing to write: footprint would not parse ({error})")
    })?;
    write_atomic(&path, &after)?;
    let saved = std::fs::read_to_string(&path)?;
    let remaining = named_children(&saved, "footprint", "pad");
    anyhow::ensure!(
        remaining.iter().all(|(n, _, _)| *n != number),
        "pad '{number}' is still in {} after the write",
        path.display()
    );
    Ok(CallToolResult::json(&json!({
        "footprint_path": path.display().to_string(),
        "deleted_pad": number,
        "deleted_count": matches.len(),
        "pad_count": remaining.len()
    })))
}

/// Read a symbol library, proving its root is one.
pub(super) fn read_symbol_library(path: &Path, field: &str) -> Result<String, CallToolResult> {
    if !has_extension(path, "kicad_sym") {
        return Err(invalid_arg(field, "must be a .kicad_sym file"));
    }
    let content = std::fs::read_to_string(path)
        .map_err(|error| invalid_arg(field, &format!("cannot read file: {error}")))?;
    let root = parse_sexp(&content)
        .map_err(|error| invalid_arg(field, &format!("does not parse: {error}")))?;
    if root.head() != Some("kicad_symbol_lib") {
        return Err(invalid_arg(field, "is not a KiCad symbol library"));
    }
    Ok(content)
}

async fn handle_edit_symbol_properties(
    args: &Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let path = get_path(args, "library_path")?;
    let symbol_name = match require_str(args, "symbol_name") {
        Ok(name) => name.to_string(),
        Err(error) => return Ok(error),
    };
    let mut changes: Vec<(&'static str, String)> = Vec::new();
    for (argument, property) in [
        ("reference", "Reference"),
        ("value", "Value"),
        ("footprint", "Footprint"),
        ("datasheet", "Datasheet"),
        ("description", "Description"),
        ("keywords", "ki_keywords"),
        ("footprint_filters", "ki_fp_filters"),
    ] {
        match args.get(argument) {
            None | Some(Value::Null) => {}
            Some(Value::String(value)) => changes.push((property, value.clone())),
            Some(_) => return Ok(invalid_arg(argument, "expected a string")),
        }
    }
    debug_assert_eq!(SYMBOL_PROPERTIES.len(), 7);
    if changes.is_empty() {
        return Ok(invalid_arg(
            "value",
            "nothing to change: give at least one of reference, value, footprint, datasheet, description, keywords, footprint_filters",
        ));
    }
    if changes
        .iter()
        .any(|(property, value)| *property == "Reference" && value.trim().is_empty())
    {
        return Ok(invalid_arg(
            "reference",
            "a reference prefix must not be empty",
        ));
    }
    let content = match read_symbol_library(&path, "library_path") {
        Ok(content) => content,
        Err(error) => return Ok(error),
    };
    let symbols = named_children(&content, "kicad_symbol_lib", "symbol");
    let matches: Vec<_> = symbols
        .iter()
        .filter(|(n, _, _)| *n == symbol_name)
        .collect();
    let [(_, start, end)] = matches.as_slice() else {
        return Ok(invalid_arg(
            "symbol_name",
            &format!(
                "the library defines {} symbols named '{symbol_name}' (expected one); nothing was written",
                matches.len()
            ),
        ));
    };
    let mut block = content[*start..*end].to_string();
    let mut changed = Vec::new();
    for (property, value) in &changes {
        let existing = named_children(&block, "symbol", "property")
            .into_iter()
            .find(|(name, _, _)| name == property);
        match existing {
            Some((_, p_start, p_end)) => {
                let property_block = &block[p_start..p_end];
                // (property "Name" "value" …): the value is the second string.
                let Some((v_start, v_end)) = nth_string_range(property_block, 1) else {
                    anyhow::bail!("property {property} of {symbol_name} has no value token");
                };
                let quoted = quote(value);
                if property_block[v_start..v_end] != quoted {
                    block.replace_range(p_start + v_start..p_start + v_end, &quoted);
                    changed.push(*property);
                }
            }
            None => {
                // A property the symbol does not carry yet: add it hidden,
                // after the last existing property.
                let last = named_children(&block, "symbol", "property")
                    .into_iter()
                    .map(|(_, _, p_end)| p_end)
                    .max();
                let Some(at) = last else {
                    anyhow::bail!("symbol {symbol_name} has no properties to add {property} after");
                };
                block.insert_str(
                    at,
                    &format!(
                        "\n\t\t(property {} {}\n\t\t\t(at 0 0 0)\n\t\t\t(effects\n\t\t\t\t(font\n\t\t\t\t\t(size 1.27 1.27)\n\t\t\t\t)\n\t\t\t\t(hide yes)\n\t\t\t)\n\t\t)",
                        quote(property),
                        quote(value)
                    ),
                );
                changed.push(*property);
            }
        }
    }
    if !changed.is_empty() {
        let after = format!("{}{}{}", &content[..*start], block, &content[*end..]);
        parse_sexp(&after).map_err(|error| {
            anyhow::anyhow!("refusing to write: library would not parse ({error})")
        })?;
        write_atomic(&path, &after)?;
    }
    // Answer from the saved file.
    let saved = std::fs::read_to_string(&path)?;
    let Some((_, s_start, s_end)) = named_children(&saved, "kicad_symbol_lib", "symbol")
        .into_iter()
        .find(|(name, _, _)| *name == symbol_name)
    else {
        anyhow::bail!(
            "symbol {symbol_name} is missing from {} after the write",
            path.display()
        );
    };
    let node = parse_sexp(&saved[s_start..s_end])?;
    let mut properties = serde_json::Map::new();
    for property in node.find_all("property") {
        if let (Some(name), Some(value)) = (
            property.get(1).and_then(|n| n.as_str()),
            property.get(2).and_then(|n| n.as_str()),
        ) {
            properties.insert(name.to_string(), json!(value));
        }
    }
    for (property, value) in &changes {
        anyhow::ensure!(
            properties.get(*property).and_then(Value::as_str) == Some(value.as_str()),
            "property {property} of {symbol_name} reads back differently from {}",
            path.display()
        );
    }
    Ok(CallToolResult::json(&json!({
        "library_path": path.display().to_string(),
        "symbol": symbol_name,
        "changed": changed,
        "properties": properties
    })))
}

/// The parent a derived symbol names with `(extends "PARENT")`, if any.
pub(super) fn extends_of(block: &str) -> Option<String> {
    parse_sexp(block)
        .ok()?
        .find("extends")?
        .get(1)?
        .as_str()
        .map(String::from)
}

/// `block` with the symbol renamed: its own name and the `NAME_u_s` names of
/// its unit sub-symbols, which KiCad requires to share the prefix.
fn renamed_symbol(block: &str, old: &str, new: &str) -> anyhow::Result<String> {
    let Some((n_start, n_end)) = first_string_range(block) else {
        anyhow::bail!("symbol block has no name");
    };
    let mut out = format!("{}{}{}", &block[..n_start], quote(new), &block[n_end..]);
    let units = named_children(&out, "symbol", "symbol");
    let prefix = format!("{old}_");
    for (name, start, end) in units.into_iter().rev() {
        let Some(suffix) = name.strip_prefix(&prefix) else {
            continue;
        };
        let unit_block = &out[start..end];
        if let Some((u_start, u_end)) = first_string_range(unit_block) {
            let replacement = quote(&format!("{new}_{suffix}"));
            out.replace_range(start + u_start..start + u_end, &replacement);
        }
    }
    Ok(out)
}

async fn handle_copy_symbol(args: &Value, _ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let source_path = get_path(args, "source_library")?;
    let target_path = get_path(args, "target_library")?;
    let symbol_name = match require_str(args, "symbol_name") {
        Ok(name) => name.to_string(),
        Err(error) => return Ok(error),
    };
    let new_name = match args.get("new_name") {
        None | Some(Value::Null) => symbol_name.clone(),
        Some(Value::String(name))
            if !name.trim().is_empty() && !name.contains(['\n', '"', '/', ':']) =>
        {
            name.clone()
        }
        Some(_) => {
            return Ok(invalid_arg(
                "new_name",
                "expected a one-line name without quotes, '/' or ':'",
            ))
        }
    };
    let source = match read_symbol_library(&source_path, "source_library") {
        Ok(content) => content,
        Err(error) => return Ok(error),
    };
    let target = match read_symbol_library(&target_path, "target_library") {
        Ok(content) => content,
        Err(error) => return Ok(error),
    };
    let source_symbols = named_children(&source, "kicad_symbol_lib", "symbol");
    let Some((_, start, end)) = source_symbols.iter().find(|(n, _, _)| *n == symbol_name) else {
        return Ok(invalid_arg(
            "symbol_name",
            &format!(
                "'{symbol_name}' is not defined in {}",
                source_path.display()
            ),
        ));
    };
    let target_names: Vec<String> = named_children(&target, "kicad_symbol_lib", "symbol")
        .into_iter()
        .map(|(name, _, _)| name)
        .collect();
    if target_names.contains(&new_name) {
        return Ok(invalid_arg(
            "new_name",
            &format!(
                "{} already defines '{new_name}'; nothing was written",
                target_path.display()
            ),
        ));
    }
    let block = &source[*start..*end];
    let mut to_add = Vec::new();
    let mut copied_parent = None;
    if let Some(parent) = extends_of(block) {
        if !target_names.contains(&parent) {
            let Some((_, p_start, p_end)) = source_symbols.iter().find(|(n, _, _)| *n == parent)
            else {
                return Ok(invalid_arg(
                    "symbol_name",
                    &format!("'{symbol_name}' extends '{parent}', which the source library does not define"),
                ));
            };
            let parent_block = &source[*p_start..*p_end];
            if extends_of(parent_block).is_some() {
                return Ok(invalid_arg(
                    "symbol_name",
                    "the symbol's parent is itself derived; copy the base symbol first",
                ));
            }
            to_add.push(parent_block.to_string());
            copied_parent = Some(parent);
        }
    }
    to_add.push(renamed_symbol(block, &symbol_name, &new_name)?);

    // Before the library's closing parenthesis, one tab in like its siblings.
    let close = target.trim_end().len().saturating_sub(1);
    let mut after = target[..close].trim_end().to_string();
    for item in &to_add {
        after.push_str("\n\t");
        after.push_str(item);
    }
    after.push_str("\n)\n");
    parse_sexp(&after)
        .map_err(|error| anyhow::anyhow!("refusing to write: library would not parse ({error})"))?;
    write_atomic(&target_path, &after)?;
    let saved = std::fs::read_to_string(&target_path)?;
    let now: Vec<String> = named_children(&saved, "kicad_symbol_lib", "symbol")
        .into_iter()
        .map(|(name, _, _)| name)
        .collect();
    anyhow::ensure!(
        now.contains(&new_name) && now.len() == target_names.len() + to_add.len(),
        "'{new_name}' is missing from {} after the write",
        target_path.display()
    );
    Ok(CallToolResult::json(&json!({
        "source_library": source_path.display().to_string(),
        "target_library": target_path.display().to_string(),
        "copied": symbol_name,
        "as": new_name,
        "copied_parent": copied_parent,
        "symbol_count": now.len()
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIB: &str = "(kicad_symbol_lib\n\t(version 20251024)\n\t(generator \"kicad_symbol_editor\")\n\t(symbol \"BASE\"\n\t\t(property \"Reference\" \"U\"\n\t\t\t(at 0 0 0)\n\t\t)\n\t\t(property \"Value\" \"BASE\"\n\t\t\t(at 0 0 0)\n\t\t)\n\t\t(symbol \"BASE_0_1\"\n\t\t\t(rectangle (start -1 -1) (end 1 1))\n\t\t)\n\t\t(symbol \"BASE_1_1\"\n\t\t\t(pin input line (at 0 0 0) (length 2.54) (name \"A\") (number \"1\"))\n\t\t)\n\t)\n\t(symbol \"DERIVED\"\n\t\t(extends \"BASE\")\n\t\t(property \"Reference\" \"U\"\n\t\t\t(at 0 0 0)\n\t\t)\n\t\t(property \"Value\" \"DERIVED\"\n\t\t\t(at 0 0 0)\n\t\t)\n\t)\n)\n";

    #[test]
    fn symbols_are_found_as_direct_children_only() {
        let names: Vec<String> = named_children(LIB, "kicad_symbol_lib", "symbol")
            .into_iter()
            .map(|(name, _, _)| name)
            .collect();
        assert_eq!(names, vec!["BASE", "DERIVED"]);
    }

    #[test]
    fn renaming_carries_the_unit_sub_symbols() {
        let (_, start, end) = named_children(LIB, "kicad_symbol_lib", "symbol").remove(0);
        let renamed = renamed_symbol(&LIB[start..end], "BASE", "MY_PART").unwrap();
        assert!(renamed.starts_with("(symbol \"MY_PART\""));
        assert!(
            renamed.contains("(symbol \"MY_PART_0_1\"")
                && renamed.contains("(symbol \"MY_PART_1_1\"")
        );
        assert!(!renamed.contains("\"BASE_"));
        // The Value property still says BASE: a rename is not a re-value.
        assert!(renamed.contains("(property \"Value\" \"BASE\""));
        parse_sexp(&renamed).unwrap();
    }

    #[test]
    fn a_derived_symbol_names_its_parent() {
        let symbols = named_children(LIB, "kicad_symbol_lib", "symbol");
        assert_eq!(
            extends_of(&LIB[symbols[1].1..symbols[1].2]).as_deref(),
            Some("BASE")
        );
        assert_eq!(extends_of(&LIB[symbols[0].1..symbols[0].2]), None);
    }

    #[test]
    fn the_nth_string_skips_escaped_quotes() {
        let block = r#"(property "Na\"me" "va\\lue" (at 0 0 0))"#;
        let (start, end) = nth_string_range(block, 1).unwrap();
        assert_eq!(&block[start..end], r#""va\\lue""#);
    }

    const C_0603: &str = include_str!("../../tests/fixtures/c_0603_1608metric_kicad10.kicad_mod");

    fn ctx() -> ToolContext {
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

    fn answer(result: &CallToolResult) -> Value {
        match &result.content[0] {
            crate::mcp::protocol::ToolContent::Text { text } => serde_json::from_str(text).unwrap(),
            other => panic!("unexpected content {other:?}"),
        }
    }

    fn footprint() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("C.kicad_mod");
        std::fs::write(&path, C_0603).unwrap();
        (dir, path)
    }

    fn pad(path: &Path, extra: Value) -> Value {
        let mut args = json!({
            "footprint_path": path, "number": "5", "type": "smd",
            "x": 0, "y": 2, "width": 1, "height": 0.8
        });
        for (key, value) in extra.as_object().unwrap() {
            args[key] = value.clone();
        }
        args
    }

    #[tokio::test]
    async fn a_chamfered_pad_is_written_the_way_kicad_writes_one() {
        let (_dir, path) = footprint();
        let result = handle_add_footprint_pad(
            &pad(&path, json!({ "shape": "chamfered_rect", "chamfer_ratio": 0.25, "chamfer_corners": ["bottom_right", "top_left"] })),
            &ctx(),
        )
        .await
        .unwrap();
        assert!(!result.is_error, "{:?}", result.content);
        let shape = &answer(&result)["shape"];
        assert_eq!(shape["shape"], "chamfered_rect");
        assert_eq!(
            shape["chamfer_corners"],
            json!(["top_left", "bottom_right"])
        );
        assert_eq!(shape["roundrect_rratio"], 0.0);
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("(pad \"5\" smd roundrect"), "{saved}");
        assert!(saved.contains("\t\t(roundrect_rratio 0)\n\t\t(chamfer_ratio 0.25)\n\t\t(chamfer top_left bottom_right)"), "{saved}");
    }

    #[tokio::test]
    async fn a_custom_pad_carries_its_anchor_and_polygons() {
        let (_dir, path) = footprint();
        let result = handle_add_footprint_pad(
            &pad(&path, json!({
                "shape": "custom", "anchor_shape": "circle", "width": 0.5, "height": 0.5,
                "custom_clearance": "convexhull",
                "primitives": [
                    { "points": [{ "x": 0, "y": 0 }, { "x": 1, "y": 0 }, { "x": 1, "y": 1 }], "stroke_width_mm": 0.05 },
                    { "points": [{ "x": 0, "y": 0 }, { "x": -1, "y": 0 }, { "x": -1, "y": -1 }] }
                ]
            })),
            &ctx(),
        )
        .await
        .unwrap();
        assert!(!result.is_error, "{:?}", result.content);
        let shape = &answer(&result)["shape"];
        assert_eq!(shape["shape"], "custom");
        assert_eq!(shape["anchor_shape"], "circle");
        assert_eq!(shape["custom_clearance"], "convexhull");
        assert_eq!(shape["primitive_count"], 2);
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(
            saved.contains(
                "\t\t(options\n\t\t\t(clearance convexhull)\n\t\t\t(anchor circle)\n\t\t)"
            ),
            "{saved}"
        );
        assert!(saved.contains("\t\t\t(gr_poly\n\t\t\t\t(pts\n\t\t\t\t\t(xy 0 0) (xy 1 0) (xy 1 1)\n\t\t\t\t)\n\t\t\t\t(width 0.05)\n\t\t\t\t(fill yes)\n\t\t\t)"), "{saved}");
    }

    #[tokio::test]
    async fn shape_arguments_on_the_wrong_shape_are_refused_without_writing() {
        let (_dir, path) = footprint();
        let triangle =
            json!([{ "points": [{ "x": 0, "y": 0 }, { "x": 1, "y": 0 }, { "x": 1, "y": 1 }] }]);
        for (extra, field) in [
            (
                json!({ "shape": "rect", "chamfer_corners": ["top_left"] }),
                "chamfer_corners",
            ),
            (
                json!({ "shape": "rect", "chamfer_ratio": 0.2 }),
                "chamfer_ratio",
            ),
            (json!({ "shape": "chamfered_rect" }), "chamfer_corners"),
            (
                json!({ "shape": "chamfered_rect", "chamfer_corners": [] }),
                "chamfer_corners",
            ),
            (
                json!({ "shape": "chamfered_rect", "chamfer_corners": ["top_left", "top_left"] }),
                "chamfer_corners",
            ),
            (
                json!({ "shape": "chamfered_rect", "chamfer_corners": ["middle"] }),
                "chamfer_corners",
            ),
            (
                json!({ "shape": "chamfered_rect", "chamfer_corners": ["top_left"], "chamfer_ratio": 0.6 }),
                "chamfer_ratio",
            ),
            (
                json!({ "shape": "oval", "roundrect_rratio": 0.1 }),
                "roundrect_rratio",
            ),
            (
                json!({ "shape": "rect", "primitives": triangle }),
                "primitives",
            ),
            (
                json!({ "shape": "roundrect", "anchor_shape": "rect" }),
                "anchor_shape",
            ),
            (json!({ "shape": "custom" }), "primitives"),
            (json!({ "shape": "custom", "primitives": [] }), "primitives"),
            (
                json!({ "shape": "custom", "primitives": [{ "points": [{ "x": 0, "y": 0 }, { "x": 1, "y": 0 }] }] }),
                "primitives",
            ),
            (
                json!({ "shape": "custom", "primitives": [{ "points": [{ "x": 0, "y": 0 }, { "x": 1, "y": 0 }, { "x": 2, "y": 0 }] }] }),
                "primitives",
            ),
            (
                json!({ "shape": "custom", "anchor_shape": "circle", "primitives": triangle }),
                "height",
            ),
        ] {
            let result = handle_add_footprint_pad(&pad(&path, extra.clone()), &ctx())
                .await
                .unwrap();
            assert!(result.is_error, "{extra} was accepted");
            assert_eq!(answer(&result)["error"]["field"], field, "{extra}");
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                C_0603,
                "{extra} wrote"
            );
        }
    }
}
