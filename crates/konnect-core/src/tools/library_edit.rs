//! `library_edit` toolset — changing library parts that already exist:
//! delete a footprint, add or remove a pad, edit a symbol's properties, copy
//! a symbol to another library.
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
const PAD_SHAPES: &[&str] = &["rect", "oval", "circle", "roundrect"];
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
             own solder-mask and paste margins. A pad number that already exists is refused \
             unless `allow_duplicate_number` is set (several pads sharing a number are one \
             electrical pin, e.g. a thermal pad split in two).",
            json!({
                "type": "object",
                "properties": {
                    "footprint_path": { "type": "string", "description": "Path to the .kicad_mod file" },
                    "number": { "type": "string", "description": "Pad number/name; empty for an unnumbered mechanical pad" },
                    "type": { "type": "string", "enum": ["smd", "thru_hole", "np_thru_hole", "connect"] },
                    "shape": { "type": "string", "enum": ["rect", "oval", "circle", "roundrect"] },
                    "x": { "type": "number" }, "y": { "type": "number" },
                    "width": { "type": "number", "exclusiveMinimum": 0 },
                    "height": { "type": "number", "exclusiveMinimum": 0 },
                    "rotation": { "type": "number", "default": 0 },
                    "drill": { "type": "number", "exclusiveMinimum": 0, "description": "Drill diameter in mm; required for thru_hole and np_thru_hole" },
                    "roundrect_rratio": { "type": "number", "minimum": 0, "maximum": 0.5, "description": "Corner radius ratio for shape 'roundrect' (default 0.25)" },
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

fn quote(value: &str) -> String {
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

fn mm(value: f64) -> String {
    let rounded = (value * 1e6).round() / 1e6;
    let text = format!("{rounded}");
    text.strip_suffix(".0").unwrap_or(&text).to_string()
}

fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(extension))
}

/// The byte range of the first quoted string in `block`, quotes included.
fn first_string_range(block: &str) -> Option<(usize, usize)> {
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
fn named_children(content: &str, root_tag: &str, tag: &str) -> Vec<(String, usize, usize)> {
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
    let (rotation, drill, ratio, mask, paste) = match (
        optional("rotation"),
        optional("drill"),
        optional("roundrect_rratio"),
        optional("solder_mask_margin"),
        optional("solder_paste_margin"),
    ) {
        (Ok(a), Ok(b), Ok(c), Ok(d), Ok(e)) => (a.unwrap_or(0.0), b, c, d, e),
        (Err(e), ..)
        | (_, Err(e), ..)
        | (_, _, Err(e), ..)
        | (_, _, _, Err(e), _)
        | (.., Err(e)) => return Ok(e),
    };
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
    if ratio.is_some() && shape != "roundrect" {
        return Ok(invalid_arg(
            "roundrect_rratio",
            "applies only to shape 'roundrect'",
        ));
    }
    if ratio.is_some_and(|r| !(0.0..=0.5).contains(&r)) {
        return Ok(invalid_arg("roundrect_rratio", "must be between 0 and 0.5"));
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

    let mut lines = vec![format!("\t(pad {} {pad_type} {shape}", quote(&number))];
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
    if let Some(mask) = mask {
        lines.push(format!("\t\t(solder_mask_margin {})", mm(mask)));
    }
    if let Some(paste) = paste {
        lines.push(format!("\t\t(solder_paste_margin {})", mm(paste)));
    }
    let uuid = new_uuid();
    lines.push(format!("\t\t(uuid \"{uuid}\")"));
    lines.push("\t)".to_string());
    let pad = lines.join("\n");

    // After the last pad when there is one, so pads stay together; otherwise
    // before the footprint's closing parenthesis.
    let insert_at = pads
        .iter()
        .map(|(_, _, end)| *end)
        .max()
        .unwrap_or_else(|| content.trim_end().len().saturating_sub(1));
    let (head, tail) = content.split_at(insert_at);
    let after = if pads.is_empty() {
        format!("{}\n{pad}\n{tail}", head.trim_end())
    } else {
        format!("{head}\n{pad}{tail}")
    };
    parse_sexp(&after).map_err(|error| {
        anyhow::anyhow!("refusing to write: footprint would not parse ({error})")
    })?;
    write_atomic(&path, &after)?;
    let saved = std::fs::read_to_string(&path)?;
    let now = named_children(&saved, "footprint", "pad");
    anyhow::ensure!(
        now.len() == pads.len() + 1 && saved.contains(&uuid),
        "pad is missing from {} after the write",
        path.display()
    );
    Ok(CallToolResult::json(&json!({
        "footprint_path": path.display().to_string(),
        "added_pad": number,
        "uuid": uuid,
        "pad_count": now.len(),
        "layers": layers,
        "property": property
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
fn read_symbol_library(path: &Path, field: &str) -> Result<String, CallToolResult> {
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
fn extends_of(block: &str) -> Option<String> {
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
}
