//! The pins and body graphics of a symbol that already exists in a
//! `.kicad_sym` library, part of the `library_edit` toolset: add, edit and
//! remove pins; list, add and remove graphics.
//!
//! A symbol keeps its drawing in unit sub-symbols named `NAME_<unit>_<body
//! style>`. Unit 0 holds what every unit shares and body style 0 what both
//! the normal and the De Morgan body share. These tools address a pin or a
//! graphic by that pair, refuse a unit or body style the symbol does not
//! have, and refuse rather than guess when more than one item matches.
//!
//! Edits are text-level and structure-aware like the rest of `library_edit`:
//! only the touched pin, graphic or sub-symbol changes, the result must parse
//! before it is written, the write is atomic and refused if the file changed
//! since it was read, and every answer is read back from the saved file.

use crate::mcp::error::ToolErrorKind;
use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::library_edit::{extends_of, mm, named_children, quote, read_symbol_library};
use crate::tools::{get_path, invalid_arg, require_str, ToolContext, ToolDef};
use konnect_sexp::parse_sexp;
use konnect_sexp::writer::{
    apply_edits, find_direct_child_blocks, read_consistent, write_atomic_if_unchanged, SexpEdit,
};
use konnect_sexp::SexpNode;
use serde_json::{json, Value};
use std::path::Path;

const PIN_TYPES: &[&str] = &[
    "input",
    "output",
    "bidirectional",
    "tri_state",
    "passive",
    "free",
    "unspecified",
    "power_in",
    "power_out",
    "open_collector",
    "open_emitter",
    "no_connect",
];
const PIN_STYLES: &[&str] = &[
    "line",
    "inverted",
    "clock",
    "inverted_clock",
    "input_low",
    "clock_low",
    "output_low",
    "edge_clock_high",
    "non_logic",
];
/// Body graphics KiCad draws in a unit sub-symbol.
const GRAPHIC_HEADS: &[&str] = &[
    "rectangle",
    "circle",
    "arc",
    "polyline",
    "bezier",
    "text",
    "text_box",
];
/// Graphic types `add_symbol_graphic` writes; `list_symbol_graphics` also
/// reports `bezier` and `text_box`, which can be removed but not added here.
const GRAPHIC_TYPES: &[&str] = &["line", "poly", "rect", "circle", "arc", "text"];
const FILL_TYPES: &[&str] = &["none", "outline", "background", "color"];
/// KiCad's default pin and text height.
const DEFAULT_TEXT_MM: f64 = 1.27;
const EPSILON: f64 = 1e-6;

fn unit_schema(description: &str) -> Value {
    json!({ "type": "integer", "minimum": 0, "description": description })
}

const UNIT_DESCRIPTION: &str = "Unit number, 1 = A; 0 = drawn on every unit. Default 1 on a \
     single-unit symbol; required when the symbol has several units.";
const BODY_STYLE_DESCRIPTION: &str = "Body style: 1 = normal, 2 = De Morgan alternate (only on a \
     symbol that has one); 0 = shared by every body style. Default 1 on a symbol with one body \
     style; required otherwise.";

fn pin_property_schemas() -> serde_json::Map<String, Value> {
    let mut properties = serde_json::Map::new();
    properties.insert(
        "type".into(),
        json!({ "type": "string", "enum": PIN_TYPES, "description": "Electrical type. NC pins are 'no_connect'." }),
    );
    properties.insert(
        "style".into(),
        json!({ "type": "string", "enum": PIN_STYLES, "description": "Graphic style: 'line' (plain), 'inverted' (active-low bubble), 'clock', …" }),
    );
    properties.insert(
        "x".into(),
        json!({ "type": "number", "description": "Connection point X in mm (the end a wire attaches to)" }),
    );
    properties.insert(
        "y".into(),
        json!({ "type": "number", "description": "Connection point Y in mm, symbol coordinates (Y up)" }),
    );
    properties.insert(
        "angle".into(),
        json!({ "type": "number", "enum": [0, 90, 180, 270], "description": "Direction from the connection point toward the body: 0 = the pin extends right (a left-side pin), 180 = left, 90 = up, 270 = down" }),
    );
    properties.insert(
        "length".into(),
        json!({ "type": "number", "minimum": 0, "description": "Pin length in mm" }),
    );
    properties.insert(
        "hidden".into(),
        json!({ "type": "boolean", "description": "Hide the pin (KiCad still connects a hidden power pin by name)" }),
    );
    properties.insert(
        "name_text_size_mm".into(),
        json!({ "type": "number", "exclusiveMinimum": 0, "description": "Pin name text height in mm" }),
    );
    properties.insert(
        "number_text_size_mm".into(),
        json!({ "type": "number", "exclusiveMinimum": 0, "description": "Pin number text height in mm" }),
    );
    properties
}

fn point_schema(description: &str) -> Value {
    json!({
        "type": "object",
        "properties": { "x": { "type": "number" }, "y": { "type": "number" } },
        "required": ["x", "y"],
        "description": description
    })
}

pub fn tools() -> Vec<ToolDef> {
    let mut add_pin = serde_json::Map::new();
    add_pin.insert(
        "library_path".into(),
        json!({ "type": "string", "description": "Path to the .kicad_sym library file" }),
    );
    add_pin.insert("symbol_name".into(), json!({ "type": "string" }));
    add_pin.insert(
        "number".into(),
        json!({ "type": "string", "description": "Pin number, e.g. '1' or 'A3'" }),
    );
    add_pin.insert("name".into(), json!({ "type": "string", "description": "Pin name; empty for an unnamed pin, '~{RESET}' for an overbar" }));
    add_pin.extend(pin_property_schemas());
    add_pin.insert("unit".into(), unit_schema(UNIT_DESCRIPTION));
    add_pin.insert("body_style".into(), unit_schema(BODY_STYLE_DESCRIPTION));
    add_pin.insert(
        "allow_duplicate_number".into(),
        json!({ "type": "boolean", "default": false, "description": "Add the pin although another pin of an overlapping unit/body style has this number (KiCad's symbol checker flags that unless the symbol treats duplicate numbers as jumpers)" }),
    );

    let mut edit_pin = serde_json::Map::new();
    edit_pin.insert(
        "library_path".into(),
        json!({ "type": "string", "description": "Path to the .kicad_sym library file" }),
    );
    edit_pin.insert("symbol_name".into(), json!({ "type": "string" }));
    edit_pin.insert(
        "pin_number".into(),
        json!({ "type": "string", "description": "Number of the pin to edit" }),
    );
    edit_pin.insert("unit".into(), unit_schema("Only the pin in this unit (0 = the shared unit). Needed when the number is in several units."));
    edit_pin.insert("body_style".into(), unit_schema("Only the pin in this body style (0 = shared). Needed when the number is in several body styles."));
    edit_pin.insert("match_all".into(), json!({ "type": "boolean", "default": false, "description": "Apply the edit to every matching pin instead of refusing when several match. Position, number, unit and body-style changes are then refused." }));
    edit_pin.insert(
        "new_number".into(),
        json!({ "type": "string", "description": "New pin number" }),
    );
    edit_pin.insert(
        "name".into(),
        json!({ "type": "string", "description": "New pin name" }),
    );
    edit_pin.extend(pin_property_schemas());
    edit_pin.insert(
        "new_unit".into(),
        unit_schema("Move the pin to this unit (0 = every unit)"),
    );
    edit_pin.insert(
        "new_body_style".into(),
        unit_schema("Move the pin to this body style (0 = every body style)"),
    );
    edit_pin.insert("allow_duplicate_number".into(), json!({ "type": "boolean", "default": false, "description": "Allow a new number, unit or body style that duplicates another pin's number" }));

    let mut add_graphic = serde_json::Map::new();
    add_graphic.insert(
        "library_path".into(),
        json!({ "type": "string", "description": "Path to the .kicad_sym library file" }),
    );
    add_graphic.insert("symbol_name".into(), json!({ "type": "string" }));
    add_graphic.insert("unit".into(), unit_schema(UNIT_DESCRIPTION));
    add_graphic.insert("body_style".into(), unit_schema(BODY_STYLE_DESCRIPTION));
    add_graphic.insert(
        "type".into(),
        json!({ "type": "string", "enum": GRAPHIC_TYPES, "description": "line: start, end. poly: points (3 or more). rect: start, end. circle: center, radius_mm. arc: start, mid, end. text: text, at, optional angle and text_size_mm." }),
    );
    add_graphic.insert(
        "start".into(),
        point_schema("line, rect, arc: start point in mm"),
    );
    add_graphic.insert(
        "end".into(),
        point_schema("line, rect, arc: end point in mm"),
    );
    add_graphic.insert(
        "mid".into(),
        point_schema("arc: a point on the arc between start and end"),
    );
    add_graphic.insert("center".into(), point_schema("circle: centre in mm"));
    add_graphic.insert(
        "radius_mm".into(),
        json!({ "type": "number", "exclusiveMinimum": 0, "description": "circle: radius in mm" }),
    );
    add_graphic.insert(
        "points".into(),
        json!({ "type": "array", "minItems": 3, "items": point_schema("vertex in mm"), "description": "poly: the vertices of an open polyline; repeat the first point last to close it" }),
    );
    add_graphic.insert("stroke_width_mm".into(), json!({ "type": "number", "minimum": 0, "description": "Line width in mm; 0 is KiCad's default width. Required for every type but text." }));
    add_graphic.insert(
        "fill".into(),
        json!({ "type": "string", "enum": FILL_TYPES, "description": "none, outline (the line colour), background (KiCad's pale body fill) or color (fill_color). Required for rect, circle and poly; optional for arc (default none); not for line or text." }),
    );
    add_graphic.insert(
        "fill_color".into(),
        json!({
            "type": "object",
            "description": "With fill 'color' (and only then): the fill colour",
            "properties": {
                "r": { "type": "integer", "minimum": 0, "maximum": 255 },
                "g": { "type": "integer", "minimum": 0, "maximum": 255 },
                "b": { "type": "integer", "minimum": 0, "maximum": 255 },
                "a": { "type": "number", "minimum": 0, "maximum": 1, "description": "Opacity (default 1)" }
            },
            "required": ["r", "g", "b"]
        }),
    );
    add_graphic.insert(
        "text".into(),
        json!({ "type": "string", "description": "text: the string to draw" }),
    );
    add_graphic.insert("at".into(), point_schema("text: anchor (centre) in mm"));
    add_graphic.insert("angle".into(), json!({ "type": "number", "enum": [0, 90], "description": "text: 0 = horizontal, 90 = vertical (the two orientations KiCad gives symbol text)" }));
    add_graphic.insert("text_size_mm".into(), json!({ "type": "number", "exclusiveMinimum": 0, "description": "text: height in mm (default 1.27)" }));

    vec![
        tool!(
            "add_symbol_pin",
            "Add one pin to a symbol that already exists in a .kicad_sym library: number, \
             name, electrical type, graphic style, position, direction, length, hidden flag, \
             name and number text sizes, and for a multi-unit or De Morgan symbol the unit \
             and body style it belongs to. Refused: a symbol that `extends` another (it has \
             no pins of its own; edit the parent), a unit or body style the symbol does not \
             have (this tool does not add units), a missing unit/body style where the symbol \
             has several, and a number another pin of an overlapping unit/body style already \
             uses unless `allow_duplicate_number` is set. Answered from the saved file. \
             Placed symbols change on `update_symbols_from_library`.",
            json!({
                "type": "object",
                "properties": add_pin,
                "required": ["library_path", "symbol_name", "number", "name", "type", "x", "y"]
            }),
            |args, ctx| async move { handle_add_symbol_pin(args, ctx).await }
        ),
        tool!(
            "edit_symbol_pin",
            "Edit a pin of a symbol in a .kicad_sym library, found by number and, where the \
             number is in several units or body styles, by `unit`/`body_style`. Changes only \
             what is given: number, name, electrical type, graphic style, position, \
             direction, length, hidden flag, name/number text size, and the unit or body \
             style it belongs to (`new_unit`, `new_body_style`). Refused: a symbol that \
             `extends` another, an unknown unit or body style, no pin or several pins \
             matching (answered with the candidates; `match_all` edits all of them but not \
             their position, number, unit or body style), and a new number, unit or body \
             style that duplicates another pin's number unless `allow_duplicate_number`. \
             Answered from the saved file.",
            json!({
                "type": "object",
                "properties": edit_pin,
                "required": ["library_path", "symbol_name", "pin_number"]
            }),
            |args, ctx| async move { handle_edit_symbol_pin(args, ctx).await }
        ),
        tool!(
            "delete_symbol_pin",
            "Remove a pin from a symbol in a .kicad_sym library, found by number and, where \
             the number is in several units or body styles, by `unit`/`body_style`. Refused: \
             a symbol that `extends` another, an unknown unit or body style, no matching \
             pin, and several matching pins unless `match_all` (answered with the \
             candidates).",
            json!({
                "type": "object",
                "properties": {
                    "library_path": { "type": "string", "description": "Path to the .kicad_sym library file" },
                    "symbol_name": { "type": "string" },
                    "pin_number": { "type": "string" },
                    "unit": unit_schema("Only the pin in this unit (0 = the shared unit)"),
                    "body_style": unit_schema("Only the pin in this body style (0 = shared)"),
                    "match_all": { "type": "boolean", "default": false, "description": "Remove every matching pin" }
                },
                "required": ["library_path", "symbol_name", "pin_number"]
            }),
            |args, ctx| async move { handle_delete_symbol_pin(args, ctx).await }
        ),
        tool!(
            "list_symbol_graphics",
            "List the body graphics and pins of a symbol in a .kicad_sym library, grouped by \
             unit and body style, with each graphic's `graphic_index` within its group, type \
             (line, poly, rect, circle, arc, text; also bezier and text_box), geometry, \
             stroke width and fill. The `unit`, `body_style` and `graphic_index` it reports \
             are what `delete_symbol_graphic` takes. A symbol that `extends` another is \
             answered with its parent's name and no drawing of its own.",
            json!({
                "type": "object",
                "properties": {
                    "library_path": { "type": "string", "description": "Path to the .kicad_sym library file" },
                    "symbol_name": { "type": "string" },
                    "unit": unit_schema("Only this unit (0 = the shared unit)"),
                    "body_style": unit_schema("Only this body style (0 = shared)")
                },
                "required": ["library_path", "symbol_name"]
            }),
            |args, ctx| async move { handle_list_symbol_graphics(args, ctx).await }
        ),
        tool!(
            "add_symbol_graphic",
            "Add one body graphic to a symbol in a .kicad_sym library: a line, polyline, \
             rectangle, circle, arc or text, with stroke width and fill (none, outline, \
             background or a colour), in the unit and body style given. The answer gives the \
             new graphic's `graphic_index` as read back from the saved file. Refused: a \
             symbol that `extends` another, an unknown unit or body style, a missing \
             unit/body style where the symbol has several, a field the type does not take \
             (e.g. fill on a line, radius on a rect), a missing one, degenerate geometry \
             (zero-size rect, coincident arc points, collinear arc) and `fill_color` without \
             fill 'color'.",
            json!({
                "type": "object",
                "properties": add_graphic,
                "required": ["library_path", "symbol_name", "type"]
            }),
            |args, ctx| async move { handle_add_symbol_graphic(args, ctx).await }
        ),
        tool!(
            "delete_symbol_graphic",
            "Remove one body graphic from a symbol in a .kicad_sym library, addressed by unit, \
             body style and `graphic_index` as `list_symbol_graphics` reports them. `type` must \
             name the graphic's type, so an index that went stale after another edit is \
             refused instead of removing a different graphic. Refused also: a symbol that \
             `extends` another, an unknown unit, body style or index.",
            json!({
                "type": "object",
                "properties": {
                    "library_path": { "type": "string", "description": "Path to the .kicad_sym library file" },
                    "symbol_name": { "type": "string" },
                    "unit": unit_schema("Unit as list_symbol_graphics reports it"),
                    "body_style": unit_schema("Body style as list_symbol_graphics reports it"),
                    "graphic_index": { "type": "integer", "minimum": 0, "description": "Index within the unit/body style, from list_symbol_graphics" },
                    "type": { "type": "string", "enum": ["line", "poly", "rect", "circle", "arc", "text", "bezier", "text_box"], "description": "The graphic's type, as list_symbol_graphics reports it" }
                },
                "required": ["library_path", "symbol_name", "unit", "body_style", "graphic_index", "type"]
            }),
            |args, ctx| async move { handle_delete_symbol_graphic(args, ctx).await }
        ),
    ]
}

// ─── Reading the symbol ───────────────────────────────────────────────────────

/// One `NAME_<unit>_<body style>` sub-symbol, with its range in the symbol
/// block.
#[derive(Debug, Clone)]
struct SubSymbol {
    unit: u32,
    body_style: u32,
    start: usize,
    end: usize,
}

/// The symbol a request names: its block, where it sits in the file, and the
/// units and body styles it has.
struct Symbol {
    content: String,
    start: usize,
    end: usize,
    name: String,
    subs: Vec<SubSymbol>,
    unit_count: u32,
    body_style_count: u32,
}

impl Symbol {
    fn block(&self) -> &str {
        &self.content[self.start..self.end]
    }

    fn sub(&self, unit: u32, body_style: u32) -> Option<&SubSymbol> {
        self.subs
            .iter()
            .find(|sub| sub.unit == unit && sub.body_style == body_style)
    }
}

/// `(unit, body style)` from a sub-symbol name `NAME_<unit>_<style>`.
fn unit_suffix(symbol: &str, sub: &str) -> Option<(u32, u32)> {
    let rest = sub.strip_prefix(symbol)?.strip_prefix('_')?;
    let (unit, style) = rest.split_once('_')?;
    Some((unit.parse().ok()?, style.parse().ok()?))
}

/// How many body styles a symbol declares: `(body_styles demorgan)` is two,
/// a list of names is one per name, none is one.
fn declared_body_styles(node: &SexpNode) -> u32 {
    let Some(styles) = node.find("body_styles") else {
        return 1;
    };
    let values: Vec<&SexpNode> = styles
        .children()
        .unwrap_or_default()
        .iter()
        .skip(1)
        .collect();
    if values.iter().any(|v| v.as_str() == Some("demorgan")) {
        2
    } else {
        (values.len() as u32).max(1)
    }
}

/// Load the library and find exactly one top-level symbol named `name` that
/// draws itself (does not `extends` another).
fn load_symbol(path: &Path, name: &str, allow_derived: bool) -> Result<Symbol, CallToolResult> {
    read_symbol_library(path, "library_path")?;
    let content = read_consistent(path)
        .map_err(|error| invalid_arg("library_path", &format!("cannot read file: {error}")))?;
    let symbols: Vec<_> = named_children(&content, "kicad_symbol_lib", "symbol")
        .into_iter()
        .filter(|(n, _, _)| n == name)
        .collect();
    let [(_, start, end)] = symbols.as_slice() else {
        return Err(invalid_arg(
            "symbol_name",
            &format!(
                "the library defines {} symbols named '{name}' (expected one); nothing was written",
                symbols.len()
            ),
        ));
    };
    let (start, end) = (*start, *end);
    let block = &content[start..end];
    if let Some(parent) = extends_of(block) {
        if !allow_derived {
            return Err(invalid_arg(
                "symbol_name",
                &format!(
                    "'{name}' extends '{parent}': a derived symbol has no pins or graphics of its own. \
                     Edit '{parent}' instead (every symbol derived from it changes with it); nothing was written"
                ),
            ));
        }
    }
    let node = parse_sexp(block)
        .map_err(|error| invalid_arg("library_path", &format!("symbol does not parse: {error}")))?;
    let mut subs = Vec::new();
    for (sub_name, s_start, s_end) in named_children(block, "symbol", "symbol") {
        let Some((unit, body_style)) = unit_suffix(name, &sub_name) else {
            return Err(invalid_arg(
                "symbol_name",
                &format!(
                    "unit sub-symbol '{sub_name}' of '{name}' is not named {name}_<unit>_<body style>; nothing was written"
                ),
            ));
        };
        subs.push(SubSymbol {
            unit,
            body_style,
            start: s_start,
            end: s_end,
        });
    }
    let unit_count = subs.iter().map(|s| s.unit).max().unwrap_or(0).max(1);
    let body_style_count = subs
        .iter()
        .map(|s| s.body_style)
        .max()
        .unwrap_or(0)
        .max(declared_body_styles(&node));
    Ok(Symbol {
        content,
        start,
        end,
        name: name.to_string(),
        subs,
        unit_count,
        body_style_count,
    })
}

/// An optional non-negative integer argument.
fn opt_index(args: &Value, field: &str) -> Result<Option<u32>, CallToolResult> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .map(Some)
            .ok_or_else(|| invalid_arg(field, "must be a non-negative integer")),
    }
}

fn opt_bool(args: &Value, field: &str) -> Result<Option<bool>, CallToolResult> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(invalid_arg(field, "expected true or false")),
    }
}

fn opt_number(args: &Value, field: &str) -> Result<Option<f64>, CallToolResult> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_f64()
            .filter(|v| v.is_finite())
            .map(Some)
            .ok_or_else(|| invalid_arg(field, "expected a finite number")),
    }
}

fn opt_text(args: &Value, field: &str) -> Result<Option<String>, CallToolResult> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if !value.contains(['\n', '\r']) => Ok(Some(value.clone())),
        Some(_) => Err(invalid_arg(field, "expected a one-line string")),
    }
}

fn opt_choice(
    args: &Value,
    field: &str,
    choices: &[&str],
) -> Result<Option<String>, CallToolResult> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if choices.contains(&value.as_str()) => Ok(Some(value.clone())),
        Some(_) => Err(invalid_arg(
            field,
            &format!("expected one of {}", choices.join(", ")),
        )),
    }
}

/// A unit or body-style argument checked against what the symbol has.
/// `None` when absent.
fn checked_unit(
    args: &Value,
    field: &str,
    symbol: &Symbol,
    body_style: bool,
) -> Result<Option<u32>, CallToolResult> {
    let Some(value) = opt_index(args, field)? else {
        return Ok(None);
    };
    let (count, what) = if body_style {
        (symbol.body_style_count, "body style")
    } else {
        (symbol.unit_count, "unit")
    };
    if value > count {
        let have = if body_style {
            if count == 1 {
                "only body style 1 (no De Morgan alternate)".to_string()
            } else {
                format!("body styles 1 to {count}")
            }
        } else if count == 1 {
            "a single unit (1)".to_string()
        } else {
            format!("units 1 to {count}")
        };
        return Err(invalid_arg(
            field,
            &format!(
                "'{}' has no {what} {value}: it has {have}, and 0 for what they share. This tool does not add {what}s; nothing was written",
                symbol.name
            ),
        ));
    }
    Ok(Some(value))
}

/// A unit or body style to write into: the argument, or 1 when the symbol
/// has only one, refused when it has several and none was named.
fn target_unit(
    args: &Value,
    field: &str,
    symbol: &Symbol,
    body_style: bool,
) -> Result<u32, CallToolResult> {
    if let Some(value) = checked_unit(args, field, symbol, body_style)? {
        return Ok(value);
    }
    let count = if body_style {
        symbol.body_style_count
    } else {
        symbol.unit_count
    };
    if count == 1 {
        return Ok(1);
    }
    let what = if body_style { "body styles" } else { "units" };
    Err(invalid_arg(
        field,
        &format!(
            "'{}' has {count} {what}; say which (0 = shared by all); nothing was written",
            symbol.name
        ),
    ))
}

/// Direct children of a block, as (head, start, end).
fn children(block: &str) -> Vec<(String, usize, usize)> {
    let head: String = block
        .trim_start_matches('(')
        .chars()
        .take_while(|c| !c.is_whitespace() && *c != '(' && *c != ')')
        .collect();
    find_direct_child_blocks(block, &head)
        .into_iter()
        .map(|(start, end)| {
            let child: String = block[start + 1..]
                .chars()
                .take_while(|c| !c.is_whitespace() && *c != '(' && *c != ')')
                .collect();
            (child, start, end)
        })
        .collect()
}

/// Where whitespace before `index` begins, so a removed child takes its own
/// line with it.
fn line_start(text: &str, index: usize) -> usize {
    text[..index]
        .trim_end_matches(|c: char| c.is_ascii_whitespace())
        .len()
}

/// The indentation of a block's children: what follows the last newline
/// before its first child, or one tab deeper than the block itself.
fn child_indent(text: &str, block_start: usize, block_end: usize) -> String {
    let block = &text[block_start..block_end];
    if let Some((_, start, _)) = children(block).first() {
        let before = &block[..*start];
        if let Some(newline) = before.rfind('\n') {
            return before[newline + 1..].to_string();
        }
    }
    let own = text[..block_start]
        .rfind('\n')
        .map(|newline| &text[newline + 1..block_start])
        .unwrap_or("");
    format!("{own}\t")
}

// ─── Pins ─────────────────────────────────────────────────────────────────────

/// Everything about a pin these tools write.
#[derive(Debug, Clone, PartialEq)]
struct PinSpec {
    electrical_type: String,
    style: String,
    x: f64,
    y: f64,
    angle: f64,
    length: f64,
    hidden: bool,
    name: String,
    number: String,
    name_size: f64,
    number_size: f64,
}

impl PinSpec {
    fn same_as(&self, other: &PinSpec) -> bool {
        let close = |a: f64, b: f64| (a - b).abs() < EPSILON;
        self.electrical_type == other.electrical_type
            && self.style == other.style
            && close(self.x, other.x)
            && close(self.y, other.y)
            && close(self.angle, other.angle)
            && close(self.length, other.length)
            && self.hidden == other.hidden
            && self.name == other.name
            && self.number == other.number
            && close(self.name_size, other.name_size)
            && close(self.number_size, other.number_size)
    }
}

/// A pin as found in a symbol block: what it is, where it is drawn, and its
/// byte range in the block.
#[derive(Debug, Clone)]
struct PinRecord {
    spec: PinSpec,
    unit: u32,
    body_style: u32,
    start: usize,
    end: usize,
    legacy_hide: bool,
}

fn font_size(node: Option<&SexpNode>) -> f64 {
    node.and_then(|n| n.find("effects"))
        .and_then(|e| e.find("font"))
        .and_then(|f| f.find("size"))
        .and_then(|s| s.get_f64(1))
        .unwrap_or(DEFAULT_TEXT_MM)
}

fn read_pin(node: &SexpNode) -> Option<(PinSpec, bool)> {
    let at = node.find("at")?;
    let hide_child = node
        .find("hide")
        .map(|h| h.get(1).and_then(SexpNode::as_str) != Some("no"));
    let legacy_hide = node
        .children()
        .unwrap_or_default()
        .iter()
        .any(|c| c.as_str() == Some("hide"));
    let name = node.find("name");
    let number = node.find("number");
    Some((
        PinSpec {
            electrical_type: node.get(1)?.as_str()?.to_string(),
            style: node
                .get(2)
                .and_then(SexpNode::as_str)
                .unwrap_or("line")
                .to_string(),
            x: at.get_f64(1)?,
            y: at.get_f64(2)?,
            angle: at.get_f64(3).unwrap_or(0.0),
            length: node.find_f64("length").unwrap_or(0.0),
            hidden: hide_child.unwrap_or(false) || legacy_hide,
            name: name
                .and_then(|n| n.get(1))
                .and_then(SexpNode::as_str)
                .unwrap_or("")
                .to_string(),
            number: number
                .and_then(|n| n.get(1))
                .and_then(SexpNode::as_str)
                .unwrap_or("")
                .to_string(),
            name_size: font_size(name),
            number_size: font_size(number),
        },
        legacy_hide,
    ))
}

/// Every pin of every sub-symbol, in file order.
fn symbol_pins(symbol: &Symbol) -> Vec<PinRecord> {
    let block = symbol.block();
    let mut pins = Vec::new();
    for sub in &symbol.subs {
        let sub_block = &block[sub.start..sub.end];
        for (head, start, end) in children(sub_block) {
            if head != "pin" {
                continue;
            }
            let Ok(node) = parse_sexp(&sub_block[start..end]) else {
                continue;
            };
            if let Some((spec, legacy_hide)) = read_pin(&node) {
                pins.push(PinRecord {
                    spec,
                    unit: sub.unit,
                    body_style: sub.body_style,
                    start: sub.start + start,
                    end: sub.start + end,
                    legacy_hide,
                });
            }
        }
    }
    pins
}

fn pin_json(pin: &PinRecord) -> Value {
    json!({
        "number": pin.spec.number,
        "name": pin.spec.name,
        "type": pin.spec.electrical_type,
        "style": pin.spec.style,
        "x": pin.spec.x,
        "y": pin.spec.y,
        "angle": pin.spec.angle,
        "length": pin.spec.length,
        "hidden": pin.spec.hidden,
        "name_text_size_mm": pin.spec.name_size,
        "number_text_size_mm": pin.spec.number_size,
        "unit": pin.unit,
        "body_style": pin.body_style
    })
}

fn pin_label(pin: &PinRecord) -> String {
    format!(
        "pin '{}' ('{}') in unit {} body style {} at ({}, {})",
        pin.spec.number,
        pin.spec.name,
        pin.unit,
        pin.body_style,
        mm(pin.spec.x),
        mm(pin.spec.y)
    )
}

/// Whether two (unit, body style) placements draw on a common body: KiCad's
/// symbol checker treats a number reused on any unit as a duplicate, unless
/// the two pins are on different body styles that are not shared ones.
fn body_styles_overlap(a: u32, b: u32) -> bool {
    a == b || a == 0 || b == 0
}

fn conflicting<'a>(
    pins: &'a [PinRecord],
    number: &str,
    body_style: u32,
    except: &[usize],
) -> Vec<&'a PinRecord> {
    pins.iter()
        .filter(|pin| {
            pin.spec.number == number
                && body_styles_overlap(pin.body_style, body_style)
                && !except.contains(&pin.start)
        })
        .collect()
}

fn effects_text(size: f64, indent: &str) -> String {
    format!(
        "(effects\n{indent}\t(font\n{indent}\t\t(size {s} {s})\n{indent}\t)\n{indent})",
        s = mm(size)
    )
}

/// A pin in KiCad 10's own layout, its children indented by `indent` + tab.
fn pin_text(pin: &PinSpec, indent: &str) -> String {
    let i = format!("{indent}\t");
    let mut out = format!(
        "(pin {} {}\n{i}(at {} {} {})\n{i}(length {})",
        pin.electrical_type,
        pin.style,
        mm(pin.x),
        mm(pin.y),
        mm(pin.angle),
        mm(pin.length)
    );
    if pin.hidden {
        out.push_str(&format!("\n{i}(hide yes)"));
    }
    out.push_str(&format!(
        "\n{i}(name {}\n{i}\t{}\n{i})",
        quote(&pin.name),
        effects_text(pin.name_size, &format!("{i}\t"))
    ));
    out.push_str(&format!(
        "\n{i}(number {}\n{i}\t{}\n{i})",
        quote(&pin.number),
        effects_text(pin.number_size, &format!("{i}\t"))
    ));
    out.push_str(&format!("\n{indent})"));
    out
}

/// A new, empty sub-symbol for `unit`/`body_style`, inserted after the last
/// one (or before the symbol's `embedded_fonts`, or its closing parenthesis),
/// carrying `items` already indented for it. Returns the edit.
fn new_sub_symbol(symbol: &Symbol, unit: u32, body_style: u32, items: &[String]) -> SexpEdit {
    let block = symbol.block();
    let top = children(block);
    let indent = child_indent(&symbol.content, symbol.start, symbol.end);
    let inner = format!("{indent}\t");
    let mut text = format!(
        "\n{indent}(symbol {}",
        quote(&format!("{}_{unit}_{body_style}", symbol.name))
    );
    for item in items {
        text.push_str(&format!("\n{inner}{item}"));
    }
    text.push_str(&format!("\n{indent})"));
    let at = top
        .iter()
        .filter(|(head, _, _)| head == "symbol" || head == "property")
        .map(|(_, _, end)| *end)
        .max()
        .unwrap_or_else(|| block.trim_end().len().saturating_sub(1));
    SexpEdit::insert(at, text)
}

/// Insert `item` (written for the sub-symbol's child indentation) into the
/// sub-symbol after the last child for which `after` holds, or after its name
/// when none does.
fn insert_into_sub(
    symbol: &Symbol,
    sub: &SubSymbol,
    item: &str,
    after: impl Fn(&str) -> bool,
) -> SexpEdit {
    let block = symbol.block();
    let sub_block = &block[sub.start..sub.end];
    let indent = child_indent(block, sub.start, sub.end);
    let kids = children(sub_block);
    let at = kids
        .iter()
        .filter(|(head, _, _)| after(head))
        .map(|(_, _, end)| *end)
        .max()
        .or_else(|| {
            // After the name and any `(unit_name …)`.
            kids.iter()
                .filter(|(head, _, _)| head == "unit_name")
                .map(|(_, _, end)| *end)
                .max()
        })
        .unwrap_or_else(|| {
            super::library_edit::first_string_range(sub_block)
                .map_or(sub_block.len() - 1, |(_, e)| e)
        });
    SexpEdit::insert(sub.start + at, format!("\n{indent}{item}"))
}

/// The symbol block with `edits` applied, written into the file atomically
/// (refused if the file changed since it was read).
fn write_symbol(path: &Path, symbol: &Symbol, edits: Vec<SexpEdit>) -> anyhow::Result<String> {
    let mut block = apply_edits(symbol.block().to_string(), edits);
    if symbol.block().contains("\r\n") {
        // Keep a CRLF library CRLF: new items are built with `\n`.
        block = block.replace("\r\n", "\n").replace('\n', "\r\n");
    }
    let after = format!(
        "{}{}{}",
        &symbol.content[..symbol.start],
        block,
        &symbol.content[symbol.end..]
    );
    parse_sexp(&after)
        .map_err(|error| anyhow::anyhow!("refusing to write: library would not parse ({error})"))?;
    write_atomic_if_unchanged(path, &symbol.content, &after)?;
    Ok(std::fs::read_to_string(path)?)
}

/// The symbol as saved, re-read for the answer.
fn reload(path: &Path, name: &str) -> anyhow::Result<Symbol> {
    load_symbol(path, name, false).map_err(|refusal| {
        anyhow::anyhow!(
            "symbol {name} cannot be read back from {}: {:?}",
            path.display(),
            refusal.content
        )
    })
}

fn require_symbol_args(args: &Value) -> Result<(std::path::PathBuf, String), CallToolResult> {
    let path = get_path(args, "library_path")
        .map_err(|_| invalid_arg("library_path", "missing or not a string"))?;
    let name = require_str(args, "symbol_name")?.to_string();
    Ok((path, name))
}

/// Pin values from arguments, over `base` (a pin being edited) or defaults.
fn pin_changes(args: &Value, base: &PinSpec) -> Result<PinSpec, CallToolResult> {
    let mut pin = base.clone();
    if let Some(value) = opt_choice(args, "type", PIN_TYPES)? {
        pin.electrical_type = value;
    }
    if let Some(value) = opt_choice(args, "style", PIN_STYLES)? {
        pin.style = value;
    }
    if let Some(value) = opt_number(args, "x")? {
        pin.x = value;
    }
    if let Some(value) = opt_number(args, "y")? {
        pin.y = value;
    }
    if let Some(value) = opt_number(args, "angle")? {
        if ![0.0, 90.0, 180.0, 270.0].contains(&value) {
            return Err(invalid_arg("angle", "must be 0, 90, 180 or 270"));
        }
        pin.angle = value;
    }
    if let Some(value) = opt_number(args, "length")? {
        if value < 0.0 {
            return Err(invalid_arg("length", "must not be negative"));
        }
        pin.length = value;
    }
    if let Some(value) = opt_bool(args, "hidden")? {
        pin.hidden = value;
    }
    for (field, slot) in [
        ("name_text_size_mm", &mut pin.name_size),
        ("number_text_size_mm", &mut pin.number_size),
    ] {
        if let Some(value) = opt_number(args, field)? {
            if value <= 0.0 {
                return Err(invalid_arg(field, "must be greater than 0"));
            }
            *slot = value;
        }
    }
    Ok(pin)
}

fn duplicate_refusal(field: &str, number: &str, clashes: &[&PinRecord]) -> CallToolResult {
    invalid_arg(
        field,
        &format!(
            "pin number '{number}' is already used by {}; set allow_duplicate_number if the duplicate is intended; nothing was written",
            clashes.iter().map(|p| pin_label(p)).collect::<Vec<_>>().join(", ")
        ),
    )
}

async fn handle_add_symbol_pin(args: &Value, _ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let (path, name) = match require_symbol_args(args) {
        Ok(found) => found,
        Err(refusal) => return Ok(refusal),
    };
    let number = match opt_text(args, "number") {
        Ok(Some(number)) if !number.trim().is_empty() => number,
        Ok(_) => {
            return Ok(invalid_arg(
                "number",
                "expected a non-empty one-line pin number",
            ))
        }
        Err(refusal) => return Ok(refusal),
    };
    let pin_name = match opt_text(args, "name") {
        Ok(Some(pin_name)) => pin_name,
        Ok(None) => {
            return Ok(invalid_arg(
                "name",
                "expected a one-line string (empty for no name)",
            ))
        }
        Err(refusal) => return Ok(refusal),
    };
    for field in ["type", "x", "y"] {
        if args.get(field).is_none_or(Value::is_null) {
            return Ok(invalid_arg(field, "is required"));
        }
    }
    let base = PinSpec {
        electrical_type: String::new(),
        style: "line".into(),
        x: 0.0,
        y: 0.0,
        angle: 0.0,
        length: 2.54,
        hidden: false,
        name: pin_name,
        number: number.clone(),
        name_size: DEFAULT_TEXT_MM,
        number_size: DEFAULT_TEXT_MM,
    };
    let spec = match pin_changes(args, &base) {
        Ok(spec) => spec,
        Err(refusal) => return Ok(refusal),
    };
    let allow_duplicate = match opt_bool(args, "allow_duplicate_number") {
        Ok(value) => value.unwrap_or(false),
        Err(refusal) => return Ok(refusal),
    };
    let symbol = match load_symbol(&path, &name, false) {
        Ok(symbol) => symbol,
        Err(refusal) => return Ok(refusal),
    };
    let (unit, body_style) = match (
        target_unit(args, "unit", &symbol, false),
        target_unit(args, "body_style", &symbol, true),
    ) {
        (Ok(unit), Ok(body_style)) => (unit, body_style),
        (Err(refusal), _) | (_, Err(refusal)) => return Ok(refusal),
    };
    let pins = symbol_pins(&symbol);
    let clashes = conflicting(&pins, &number, body_style, &[]);
    if !clashes.is_empty() && !allow_duplicate {
        return Ok(duplicate_refusal("number", &number, &clashes));
    }

    let edit = match symbol.sub(unit, body_style) {
        Some(sub) => {
            let indent = child_indent(symbol.block(), sub.start, sub.end);
            insert_into_sub(&symbol, sub, &pin_text(&spec, &indent), |head| {
                head != "unit_name"
            })
        }
        None => {
            let indent = format!(
                "{}\t",
                child_indent(&symbol.content, symbol.start, symbol.end)
            );
            new_sub_symbol(&symbol, unit, body_style, &[pin_text(&spec, &indent)])
        }
    };
    write_symbol(&path, &symbol, vec![edit])?;
    let saved = reload(&path, &name)?;
    let now = symbol_pins(&saved);
    let Some(written) = now
        .iter()
        .find(|pin| pin.unit == unit && pin.body_style == body_style && pin.spec.same_as(&spec))
    else {
        anyhow::bail!(
            "pin '{number}' of {name} does not read back as written from {}",
            path.display()
        );
    };
    anyhow::ensure!(
        now.len() == pins.len() + 1,
        "{name} has {} pins after adding one to {}",
        now.len(),
        pins.len()
    );
    Ok(CallToolResult::json(&json!({
        "library_path": path.display().to_string(),
        "symbol": name,
        "added_pin": pin_json(written),
        "pin_count": now.len(),
        "duplicate_of": clashes.iter().map(|p| pin_json(p)).collect::<Vec<_>>()
    })))
}

/// The pins `pin_number` with the optional `unit`/`body_style` filters
/// selects, refusing none, and several unless `match_all`.
fn select_pins(
    args: &Value,
    symbol: &Symbol,
    pins: &[PinRecord],
) -> Result<(Vec<PinRecord>, bool), CallToolResult> {
    let number = require_str(args, "pin_number")?.to_string();
    let unit = checked_unit(args, "unit", symbol, false)?;
    let body_style = checked_unit(args, "body_style", symbol, true)?;
    let match_all = opt_bool(args, "match_all")?.unwrap_or(false);
    let matches: Vec<PinRecord> = pins
        .iter()
        .filter(|pin| {
            pin.spec.number == number
                && unit.is_none_or(|u| pin.unit == u)
                && body_style.is_none_or(|b| pin.body_style == b)
        })
        .cloned()
        .collect();
    if matches.is_empty() {
        let elsewhere: Vec<String> = pins
            .iter()
            .filter(|pin| pin.spec.number == number)
            .map(pin_label)
            .collect();
        let hint = if elsewhere.is_empty() {
            String::new()
        } else {
            format!(" (the number is used by {})", elsewhere.join(", "))
        };
        return Err(invalid_arg(
            "pin_number",
            &format!(
                "'{}' has no pin '{number}' in the unit and body style asked for{hint}; nothing was written",
                symbol.name
            ),
        ));
    }
    if matches.len() > 1 && !match_all {
        let candidates: Vec<String> = matches.iter().map(pin_label).collect();
        return Err(CallToolResult::error_kind(
            ToolErrorKind::AmbiguousTarget {
                target: format!("pin '{number}' of '{}'", symbol.name),
                candidates: candidates.clone(),
            },
            format!(
                "{} pins of '{}' are numbered '{number}': {}. Name the unit and body_style, or set match_all; nothing was written",
                matches.len(),
                symbol.name,
                candidates.join("; ")
            ),
        ));
    }
    Ok((matches, match_all))
}

/// Text edits that turn the pin block `old` into `new`, touching only what
/// differs so anything else the pin carries (alternate functions, font
/// styling) is kept as it is.
fn pin_block_edits(block: &str, old: &PinSpec, new: &PinSpec) -> Result<Vec<SexpEdit>, String> {
    let mut edits = Vec::new();
    // Header: `(pin TYPE STYLE`.
    let tokens: Vec<(usize, usize)> = {
        let mut out = Vec::new();
        let bytes = block.as_bytes();
        let mut i = 1;
        while out.len() < 3 && i < bytes.len() {
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() || bytes[i] == b'(' || bytes[i] == b')' {
                break;
            }
            let start = i;
            while i < bytes.len()
                && !bytes[i].is_ascii_whitespace()
                && bytes[i] != b'('
                && bytes[i] != b')'
            {
                i += 1;
            }
            out.push((start, i));
        }
        out
    };
    let [_, type_range, style_range] = tokens.as_slice() else {
        return Err("the pin's header is not `(pin TYPE STYLE`".into());
    };
    if old.electrical_type != new.electrical_type {
        edits.push(SexpEdit::replace(
            type_range.0,
            type_range.1,
            new.electrical_type.clone(),
        ));
    }
    if old.style != new.style {
        edits.push(SexpEdit::replace(
            style_range.0,
            style_range.1,
            new.style.clone(),
        ));
    }
    let kids = children(block);
    let find = |head: &str| {
        kids.iter()
            .find(|(h, _, _)| h == head)
            .map(|(_, s, e)| (*s, *e))
    };
    if (old.x, old.y, old.angle) != (new.x, new.y, new.angle) {
        let (s, e) = find("at").ok_or("the pin has no (at …)")?;
        edits.push(SexpEdit::replace(
            s,
            e,
            format!("(at {} {} {})", mm(new.x), mm(new.y), mm(new.angle)),
        ));
    }
    if old.length != new.length {
        match find("length") {
            Some((s, e)) => edits.push(SexpEdit::replace(
                s,
                e,
                format!("(length {})", mm(new.length)),
            )),
            None => {
                let (_, e) = find("at").ok_or("the pin has no (at …)")?;
                let sep = &block[line_start(block, kids[0].1)..kids[0].1];
                edits.push(SexpEdit::insert(
                    e,
                    format!("{sep}(length {})", mm(new.length)),
                ));
            }
        }
    }
    if old.hidden != new.hidden {
        match (find("hide"), new.hidden) {
            (Some((s, e)), true) => edits.push(SexpEdit::replace(s, e, "(hide yes)")),
            (Some((s, e)), false) => edits.push(SexpEdit::delete(line_start(block, s), e)),
            (None, true) => {
                let (_, e) = find("length")
                    .or_else(|| find("at"))
                    .ok_or("the pin has no (at …)")?;
                let sep = &block[line_start(block, kids[0].1)..kids[0].1];
                edits.push(SexpEdit::insert(e, format!("{sep}(hide yes)")));
            }
            (None, false) => {}
        }
    }
    for (head, old_text, new_text, old_size, new_size) in [
        ("name", &old.name, &new.name, old.name_size, new.name_size),
        (
            "number",
            &old.number,
            &new.number,
            old.number_size,
            new.number_size,
        ),
    ] {
        if old_text == new_text && (old_size - new_size).abs() < EPSILON {
            continue;
        }
        let (s, e) = find(head).ok_or_else(|| format!("the pin has no ({head} …)"))?;
        let child = &block[s..e];
        let (q_start, q_end) = super::library_edit::first_string_range(child)
            .ok_or_else(|| format!("the pin's ({head} …) has no text"))?;
        if (old_size - new_size).abs() >= EPSILON {
            let after_text = &child[q_end..];
            match after_text.find("(size ") {
                Some(at) => {
                    let size_start = q_end + at;
                    let size_end =
                        size_start + child[size_start..].find(')').ok_or("unclosed (size")? + 1;
                    edits.push(SexpEdit::replace(
                        s + size_start,
                        s + size_end,
                        format!("(size {} {})", mm(new_size), mm(new_size)),
                    ));
                }
                None => {
                    edits.push(SexpEdit::insert(
                        s + q_end,
                        format!(" (effects (font (size {} {})))", mm(new_size), mm(new_size)),
                    ));
                }
            }
        }
        if old_text != new_text {
            edits.push(SexpEdit::replace(s + q_start, s + q_end, quote(new_text)));
        }
    }
    Ok(edits)
}

async fn handle_edit_symbol_pin(
    args: &Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let (path, name) = match require_symbol_args(args) {
        Ok(found) => found,
        Err(refusal) => return Ok(refusal),
    };
    let new_number = match opt_text(args, "new_number") {
        Ok(Some(number)) if number.trim().is_empty() => {
            return Ok(invalid_arg("new_number", "a pin number must not be empty"))
        }
        Ok(number) => number,
        Err(refusal) => return Ok(refusal),
    };
    let new_name = match opt_text(args, "name") {
        Ok(value) => value,
        Err(refusal) => return Ok(refusal),
    };
    let allow_duplicate = match opt_bool(args, "allow_duplicate_number") {
        Ok(value) => value.unwrap_or(false),
        Err(refusal) => return Ok(refusal),
    };
    let symbol = match load_symbol(&path, &name, false) {
        Ok(symbol) => symbol,
        Err(refusal) => return Ok(refusal),
    };
    let (new_unit, new_body_style) = match (
        checked_unit(args, "new_unit", &symbol, false),
        checked_unit(args, "new_body_style", &symbol, true),
    ) {
        (Ok(unit), Ok(body_style)) => (unit, body_style),
        (Err(refusal), _) | (_, Err(refusal)) => return Ok(refusal),
    };
    let pins = symbol_pins(&symbol);
    let (selected, _) = match select_pins(args, &symbol, &pins) {
        Ok(selected) => selected,
        Err(refusal) => return Ok(refusal),
    };
    let changing = [
        "type",
        "style",
        "x",
        "y",
        "angle",
        "length",
        "hidden",
        "name_text_size_mm",
        "number_text_size_mm",
    ]
    .iter()
    .any(|field| args.get(*field).is_some_and(|v| !v.is_null()))
        || new_number.is_some()
        || new_name.is_some()
        || new_unit.is_some()
        || new_body_style.is_some();
    if !changing {
        return Ok(invalid_arg(
            "pin_number",
            "nothing to change: give at least one of new_number, name, type, style, x, y, angle, length, hidden, name_text_size_mm, number_text_size_mm, new_unit, new_body_style",
        ));
    }
    if selected.len() > 1 {
        for field in ["x", "y", "new_number", "new_unit", "new_body_style"] {
            if args.get(field).is_some_and(|v| !v.is_null()) {
                return Ok(invalid_arg(
                    field,
                    &format!(
                        "cannot be applied to the {} pins match_all selected: they would land on one place, number or unit; nothing was written",
                        selected.len()
                    ),
                ));
            }
        }
    }

    let selected_starts: Vec<usize> = selected.iter().map(|p| p.start).collect();
    let mut edits = Vec::new();
    let mut expected = Vec::new();
    let mut moved_into_new: Vec<(u32, u32, String)> = Vec::new();
    for pin in &selected {
        let mut spec = match pin_changes(args, &pin.spec) {
            Ok(spec) => spec,
            Err(refusal) => return Ok(refusal),
        };
        if let Some(number) = &new_number {
            spec.number = number.clone();
        }
        if let Some(pin_name) = &new_name {
            spec.name = pin_name.clone();
        }
        if pin.legacy_hide && spec.hidden != pin.spec.hidden {
            return Ok(invalid_arg(
                "hidden",
                "the pin uses the pre-KiCad-7 bare `hide` flag; re-save the library with KiCad (or upgrade_file_format) first; nothing was written",
            ));
        }
        let unit = new_unit.unwrap_or(pin.unit);
        let body_style = new_body_style.unwrap_or(pin.body_style);
        let renumbered_or_moved =
            spec.number != pin.spec.number || unit != pin.unit || body_style != pin.body_style;
        if renumbered_or_moved && !allow_duplicate {
            let clashes = conflicting(&pins, &spec.number, body_style, &selected_starts);
            if !clashes.is_empty() {
                let field = if spec.number != pin.spec.number {
                    "new_number"
                } else if unit != pin.unit {
                    "new_unit"
                } else {
                    "new_body_style"
                };
                return Ok(duplicate_refusal(field, &spec.number, &clashes));
            }
        }
        let block = symbol.block();
        let pin_block = &block[pin.start..pin.end];
        let local = match pin_block_edits(pin_block, &pin.spec, &spec) {
            Ok(local) => local,
            Err(reason) => anyhow::bail!(
                "pin '{}' of {name} cannot be edited: {reason}",
                pin.spec.number
            ),
        };
        let edited = apply_edits(pin_block.to_string(), local);
        if unit == pin.unit && body_style == pin.body_style {
            edits.push(SexpEdit::replace(pin.start, pin.end, edited));
        } else {
            edits.push(SexpEdit::delete(line_start(block, pin.start), pin.end));
            match symbol.sub(unit, body_style) {
                Some(sub) => edits.push(insert_into_sub(&symbol, sub, &edited, |head| {
                    head != "unit_name"
                })),
                None => moved_into_new.push((unit, body_style, edited)),
            }
        }
        expected.push((unit, body_style, spec));
    }
    for (unit, body_style, edited) in moved_into_new {
        edits.push(new_sub_symbol(&symbol, unit, body_style, &[edited]));
    }
    write_symbol(&path, &symbol, edits)?;

    let saved = reload(&path, &name)?;
    let now = symbol_pins(&saved);
    let mut read_back = Vec::new();
    for (unit, body_style, spec) in &expected {
        let Some(pin) = now
            .iter()
            .find(|p| p.unit == *unit && p.body_style == *body_style && p.spec.same_as(spec))
        else {
            anyhow::bail!(
                "pin '{}' of {name} does not read back as edited from {}",
                spec.number,
                path.display()
            );
        };
        read_back.push(pin_json(pin));
    }
    anyhow::ensure!(
        now.len() == pins.len(),
        "{name} changed pin count during an edit"
    );
    Ok(CallToolResult::json(&json!({
        "library_path": path.display().to_string(),
        "symbol": name,
        "edited_count": read_back.len(),
        "pins": read_back
    })))
}

async fn handle_delete_symbol_pin(
    args: &Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let (path, name) = match require_symbol_args(args) {
        Ok(found) => found,
        Err(refusal) => return Ok(refusal),
    };
    let symbol = match load_symbol(&path, &name, false) {
        Ok(symbol) => symbol,
        Err(refusal) => return Ok(refusal),
    };
    let pins = symbol_pins(&symbol);
    let (selected, _) = match select_pins(args, &symbol, &pins) {
        Ok(selected) => selected,
        Err(refusal) => return Ok(refusal),
    };
    let block = symbol.block();
    let edits = selected
        .iter()
        .map(|pin| SexpEdit::delete(line_start(block, pin.start), pin.end))
        .collect();
    write_symbol(&path, &symbol, edits)?;
    let saved = reload(&path, &name)?;
    let now = symbol_pins(&saved);
    for pin in &selected {
        anyhow::ensure!(
            !now.iter().any(|p| p.unit == pin.unit
                && p.body_style == pin.body_style
                && p.spec.same_as(&pin.spec)),
            "{} is still in {} after the write",
            pin_label(pin),
            path.display()
        );
    }
    anyhow::ensure!(
        now.len() + selected.len() == pins.len(),
        "{name} lost an unexpected number of pins"
    );
    Ok(CallToolResult::json(&json!({
        "library_path": path.display().to_string(),
        "symbol": name,
        "deleted": selected.iter().map(pin_json).collect::<Vec<_>>(),
        "deleted_count": selected.len(),
        "pin_count": now.len()
    })))
}

// ─── Graphics ─────────────────────────────────────────────────────────────────

fn xy(node: Option<&SexpNode>) -> Value {
    match node {
        Some(n) => json!({ "x": n.get_f64(1), "y": n.get_f64(2) }),
        None => Value::Null,
    }
}

fn points(node: &SexpNode) -> Vec<Value> {
    node.find("pts")
        .map(|pts| {
            pts.find_all("xy")
                .into_iter()
                .map(|p| xy(Some(p)))
                .collect()
        })
        .unwrap_or_default()
}

/// One graphic as the vocabulary `add_symbol_graphic` takes, read from the
/// file. `None` for a child that is not a graphic.
fn graphic_json(node: &SexpNode) -> Option<Value> {
    let mut out = match node.head()? {
        "rectangle" => {
            json!({ "type": "rect", "start": xy(node.find("start")), "end": xy(node.find("end")) })
        }
        "circle" => {
            json!({ "type": "circle", "center": xy(node.find("center")), "radius_mm": node.find_f64("radius") })
        }
        "arc" => {
            json!({ "type": "arc", "start": xy(node.find("start")), "mid": xy(node.find("mid")), "end": xy(node.find("end")) })
        }
        "polyline" => {
            let pts = points(node);
            if pts.len() == 2 {
                json!({ "type": "line", "start": pts[0], "end": pts[1] })
            } else {
                json!({ "type": "poly", "points": pts })
            }
        }
        "bezier" => json!({ "type": "bezier", "points": points(node) }),
        kind @ ("text" | "text_box") => {
            let at = node.find("at");
            let mut text = json!({
                "type": kind,
                "text": node.get(1).and_then(SexpNode::as_str),
                "at": xy(at),
                "text_size_mm": font_size(Some(node)),
            });
            if kind == "text" {
                // Symbol text angles are written in tenths of a degree.
                text["angle"] = json!(at.and_then(|a| a.get_f64(3)).unwrap_or(0.0) / 10.0);
            } else {
                text["size"] = xy(node.find("size"));
            }
            text
        }
        _ => return None,
    };
    if let Some(width) = node.find("stroke").and_then(|s| s.find_f64("width")) {
        out["stroke_width_mm"] = json!(width);
    }
    if let Some(fill) = node.find("fill") {
        out["fill"] = json!(fill.find_str("type"));
        if let Some(color) = fill.find("color") {
            out["fill_color"] = json!({
                "r": color.get_f64(1), "g": color.get_f64(2), "b": color.get_f64(3), "a": color.get_f64(4)
            });
        }
    }
    Some(out)
}

/// The graphics of one sub-symbol in file order, as (json, start, end) with
/// ranges in the symbol block.
fn sub_graphics(symbol: &Symbol, sub: &SubSymbol) -> Vec<(Value, usize, usize)> {
    let sub_block = &symbol.block()[sub.start..sub.end];
    children(sub_block)
        .into_iter()
        .filter(|(head, _, _)| GRAPHIC_HEADS.contains(&head.as_str()))
        .filter_map(|(_, start, end)| {
            let node = parse_sexp(&sub_block[start..end]).ok()?;
            Some((graphic_json(&node)?, sub.start + start, sub.start + end))
        })
        .collect()
}

async fn handle_list_symbol_graphics(
    args: &Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let (path, name) = match require_symbol_args(args) {
        Ok(found) => found,
        Err(refusal) => return Ok(refusal),
    };
    let symbol = match load_symbol(&path, &name, true) {
        Ok(symbol) => symbol,
        Err(refusal) => return Ok(refusal),
    };
    if let Some(parent) = extends_of(symbol.block()) {
        return Ok(CallToolResult::json(&json!({
            "library_path": path.display().to_string(),
            "symbol": name,
            "extends": parent,
            "units": [],
            "note": format!("'{name}' is derived from '{parent}' and draws nothing of its own; list '{parent}' for its pins and graphics")
        })));
    }
    let (unit, body_style) = match (
        checked_unit(args, "unit", &symbol, false),
        checked_unit(args, "body_style", &symbol, true),
    ) {
        (Ok(unit), Ok(body_style)) => (unit, body_style),
        (Err(refusal), _) | (_, Err(refusal)) => return Ok(refusal),
    };
    let pins = symbol_pins(&symbol);
    let mut subs = symbol.subs.clone();
    subs.sort_by_key(|sub| (sub.unit, sub.body_style));
    let mut units = Vec::new();
    for sub in subs.iter().filter(|sub| {
        unit.is_none_or(|u| sub.unit == u) && body_style.is_none_or(|b| sub.body_style == b)
    }) {
        let graphics: Vec<Value> = sub_graphics(&symbol, sub)
            .into_iter()
            .enumerate()
            .map(|(index, (mut graphic, _, _))| {
                graphic["graphic_index"] = json!(index);
                graphic
            })
            .collect();
        let sub_pins: Vec<Value> = pins
            .iter()
            .filter(|pin| pin.unit == sub.unit && pin.body_style == sub.body_style)
            .map(pin_json)
            .collect();
        units.push(json!({
            "unit": sub.unit,
            "body_style": sub.body_style,
            "graphic_count": graphics.len(),
            "graphics": graphics,
            "pin_count": sub_pins.len(),
            "pins": sub_pins
        }));
    }
    Ok(CallToolResult::json(&json!({
        "library_path": path.display().to_string(),
        "symbol": name,
        "unit_count": symbol.unit_count,
        "body_style_count": symbol.body_style_count,
        "units": units
    })))
}

fn point_arg(args: &Value, field: &str) -> Result<(f64, f64), CallToolResult> {
    let point = args.get(field);
    match (
        point.and_then(|p| p.get("x")).and_then(Value::as_f64),
        point.and_then(|p| p.get("y")).and_then(Value::as_f64),
    ) {
        (Some(x), Some(y)) if x.is_finite() && y.is_finite() => Ok((x, y)),
        _ => Err(invalid_arg(
            field,
            "is required here: an object with finite numeric x and y",
        )),
    }
}

fn stroke_text(width: f64) -> String {
    format!("(stroke\n\t(width {})\n\t(type default)\n)", mm(width))
}

/// `text` re-indented so each continuation line starts with `indent`.
fn indented(text: &str, indent: &str) -> String {
    text.replace('\n', &format!("\n{indent}"))
}

/// The graphic `args` describe, in KiCad 10's layout, indented one level
/// below `indent`. Refuses fields the type does not take and geometry KiCad
/// could not draw.
fn graphic_text(args: &Value) -> Result<String, CallToolResult> {
    let kind = opt_choice(args, "type", GRAPHIC_TYPES)?.ok_or_else(|| {
        invalid_arg(
            "type",
            &format!("expected one of {}", GRAPHIC_TYPES.join(", ")),
        )
    })?;
    let allowed: &[&str] = match kind.as_str() {
        "line" => &["start", "end", "stroke_width_mm"],
        "poly" => &["points", "stroke_width_mm", "fill", "fill_color"],
        "rect" => &["start", "end", "stroke_width_mm", "fill", "fill_color"],
        "circle" => &[
            "center",
            "radius_mm",
            "stroke_width_mm",
            "fill",
            "fill_color",
        ],
        "arc" => &[
            "start",
            "mid",
            "end",
            "stroke_width_mm",
            "fill",
            "fill_color",
        ],
        _ => &["text", "at", "angle", "text_size_mm"],
    };
    for field in [
        "start",
        "end",
        "mid",
        "center",
        "radius_mm",
        "points",
        "stroke_width_mm",
        "fill",
        "fill_color",
        "text",
        "at",
        "angle",
        "text_size_mm",
    ] {
        if args.get(field).is_some_and(|v| !v.is_null()) && !allowed.contains(&field) {
            return Err(invalid_arg(
                field,
                &format!(
                    "a '{kind}' takes {}, not {field}; nothing was written",
                    allowed.join(", ")
                ),
            ));
        }
    }
    if kind == "text" {
        let text = match args.get("text").and_then(Value::as_str) {
            Some(text) if !text.trim().is_empty() => text,
            _ => {
                return Err(invalid_arg(
                    "text",
                    "is required for a text: a non-empty string",
                ))
            }
        };
        let (x, y) = point_arg(args, "at")?;
        let angle = match opt_number(args, "angle")? {
            None => 0.0,
            Some(angle) if angle == 0.0 || angle == 90.0 => angle,
            Some(_) => {
                return Err(invalid_arg(
                    "angle",
                    "symbol text is horizontal (0) or vertical (90)",
                ))
            }
        };
        let size = match opt_number(args, "text_size_mm")? {
            None => DEFAULT_TEXT_MM,
            Some(size) if size > 0.0 => size,
            Some(_) => return Err(invalid_arg("text_size_mm", "must be greater than 0")),
        };
        return Ok(format!(
            "(text {}\n\t(at {} {} {})\n\t{}\n)",
            quote(text),
            mm(x),
            mm(y),
            mm(angle * 10.0),
            indented(&effects_text(size, ""), "\t")
        ));
    }
    let width = match opt_number(args, "stroke_width_mm")? {
        Some(width) if width >= 0.0 => width,
        Some(_) => return Err(invalid_arg("stroke_width_mm", "must not be negative")),
        None => {
            return Err(invalid_arg(
                "stroke_width_mm",
                &format!("is required for a '{kind}' (0 = KiCad's default width)"),
            ))
        }
    };
    let fill = opt_choice(args, "fill", FILL_TYPES)?;
    let fill = match (kind.as_str(), fill) {
        ("rect" | "circle" | "poly", None) => {
            return Err(invalid_arg(
                "fill",
                &format!("is required for a '{kind}': none, outline, background or color"),
            ))
        }
        (_, fill) => fill.unwrap_or_else(|| "none".to_string()),
    };
    let color = match args.get("fill_color") {
        None | Some(Value::Null) => None,
        Some(color) => {
            let channel = |key: &str| {
                color
                    .get(key)
                    .and_then(Value::as_u64)
                    .filter(|v| *v <= 255)
                    .ok_or_else(|| {
                        invalid_arg(
                            "fill_color",
                            &format!("'{key}' must be an integer from 0 to 255"),
                        )
                    })
            };
            let alpha = match color.get("a") {
                None | Some(Value::Null) => 1.0,
                Some(a) => a
                    .as_f64()
                    .filter(|a| (0.0..=1.0).contains(a))
                    .ok_or_else(|| invalid_arg("fill_color", "'a' must be a number from 0 to 1"))?,
            };
            Some((channel("r")?, channel("g")?, channel("b")?, alpha))
        }
    };
    let fill_text = match (fill.as_str(), color) {
        ("color", Some((r, g, b, a))) => {
            format!("(fill\n\t(type color)\n\t(color {r} {g} {b} {})\n)", mm(a))
        }
        ("color", None) => return Err(invalid_arg("fill_color", "is required with fill 'color'")),
        (_, Some(_)) => {
            return Err(invalid_arg(
                "fill_color",
                "applies only with fill 'color'; nothing was written",
            ))
        }
        (fill, None) => format!("(fill\n\t(type {fill})\n)"),
    };
    let tail = format!(
        "\t{}\n\t{}\n)",
        indented(&stroke_text(width), "\t"),
        indented(&fill_text, "\t")
    );
    let pair = |a: (f64, f64)| format!("{} {}", mm(a.0), mm(a.1));
    Ok(match kind.as_str() {
        "line" => {
            let (start, end) = (point_arg(args, "start")?, point_arg(args, "end")?);
            if (start.0 - end.0).abs() < EPSILON && (start.1 - end.1).abs() < EPSILON {
                return Err(invalid_arg("end", "a line needs two different points"));
            }
            format!(
                "(polyline\n\t(pts\n\t\t(xy {}) (xy {})\n\t)\n{tail}",
                pair(start),
                pair(end)
            )
        }
        "poly" => {
            let mut pts = Vec::new();
            for (index, point) in args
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
                    (Some(x), Some(y)) if x.is_finite() && y.is_finite() => pts.push((x, y)),
                    _ => {
                        return Err(invalid_arg(
                            "points",
                            &format!("points[{index}] needs finite numeric x and y"),
                        ))
                    }
                }
            }
            if pts.len() < 3 {
                return Err(invalid_arg(
                    "points",
                    "a poly needs at least 3 points; use 'line' for two",
                ));
            }
            let xys = pts
                .iter()
                .map(|p| format!("(xy {})", pair(*p)))
                .collect::<Vec<_>>()
                .join(" ");
            format!("(polyline\n\t(pts\n\t\t{xys}\n\t)\n{tail}")
        }
        "rect" => {
            let (start, end) = (point_arg(args, "start")?, point_arg(args, "end")?);
            if (start.0 - end.0).abs() < EPSILON || (start.1 - end.1).abs() < EPSILON {
                return Err(invalid_arg(
                    "end",
                    "a rect needs a non-zero width and height",
                ));
            }
            format!(
                "(rectangle\n\t(start {})\n\t(end {})\n{tail}",
                pair(start),
                pair(end)
            )
        }
        "circle" => {
            let center = point_arg(args, "center")?;
            let radius = match opt_number(args, "radius_mm")? {
                Some(radius) if radius > 0.0 => radius,
                _ => {
                    return Err(invalid_arg(
                        "radius_mm",
                        "is required for a circle and must be greater than 0",
                    ))
                }
            };
            format!(
                "(circle\n\t(center {})\n\t(radius {})\n{tail}",
                pair(center),
                mm(radius)
            )
        }
        _ => {
            let (start, mid, end) = (
                point_arg(args, "start")?,
                point_arg(args, "mid")?,
                point_arg(args, "end")?,
            );
            let cross =
                (mid.0 - start.0) * (end.1 - start.1) - (mid.1 - start.1) * (end.0 - start.0);
            if cross.abs() < EPSILON {
                return Err(invalid_arg(
                    "mid",
                    "an arc needs three distinct points that are not on one line",
                ));
            }
            format!(
                "(arc\n\t(start {})\n\t(mid {})\n\t(end {})\n{tail}",
                pair(start),
                pair(mid),
                pair(end)
            )
        }
    })
}

async fn handle_add_symbol_graphic(
    args: &Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let (path, name) = match require_symbol_args(args) {
        Ok(found) => found,
        Err(refusal) => return Ok(refusal),
    };
    let text = match graphic_text(args) {
        Ok(text) => text,
        Err(refusal) => return Ok(refusal),
    };
    let symbol = match load_symbol(&path, &name, false) {
        Ok(symbol) => symbol,
        Err(refusal) => return Ok(refusal),
    };
    let (unit, body_style) = match (
        target_unit(args, "unit", &symbol, false),
        target_unit(args, "body_style", &symbol, true),
    ) {
        (Ok(unit), Ok(body_style)) => (unit, body_style),
        (Err(refusal), _) | (_, Err(refusal)) => return Ok(refusal),
    };
    let expected = graphic_json(&parse_sexp(&text)?)
        .ok_or_else(|| anyhow::anyhow!("built graphic is not a graphic"))?;
    let (edit, index) = match symbol.sub(unit, body_style) {
        Some(sub) => {
            let indent = child_indent(symbol.block(), sub.start, sub.end);
            let index = sub_graphics(&symbol, sub).len();
            // Graphics go after the existing graphics, before the pins, as
            // KiCad orders them.
            (
                insert_into_sub(&symbol, sub, &indented(&text, &indent), |head| {
                    GRAPHIC_HEADS.contains(&head)
                }),
                index,
            )
        }
        None => {
            let indent = format!(
                "{}\t",
                child_indent(&symbol.content, symbol.start, symbol.end)
            );
            (
                new_sub_symbol(&symbol, unit, body_style, &[indented(&text, &indent)]),
                0,
            )
        }
    };
    write_symbol(&path, &symbol, vec![edit])?;
    let saved = reload(&path, &name)?;
    let Some(sub) = saved.sub(unit, body_style) else {
        anyhow::bail!(
            "unit {unit} body style {body_style} of {name} is missing from {} after the write",
            path.display()
        );
    };
    let graphics = sub_graphics(&saved, sub);
    let Some((written, _, _)) = graphics.get(index).filter(|(g, _, _)| *g == expected) else {
        anyhow::bail!(
            "the new graphic of {name} does not read back as written from {}",
            path.display()
        );
    };
    let mut written = written.clone();
    written["graphic_index"] = json!(index);
    Ok(CallToolResult::json(&json!({
        "library_path": path.display().to_string(),
        "symbol": name,
        "unit": unit,
        "body_style": body_style,
        "added": written,
        "graphic_count": graphics.len()
    })))
}

async fn handle_delete_symbol_graphic(
    args: &Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let (path, name) = match require_symbol_args(args) {
        Ok(found) => found,
        Err(refusal) => return Ok(refusal),
    };
    let kind = match require_str(args, "type") {
        Ok(kind) => kind.to_string(),
        Err(refusal) => return Ok(refusal),
    };
    let index = match opt_index(args, "graphic_index") {
        Ok(Some(index)) => index as usize,
        Ok(None) => return Ok(invalid_arg("graphic_index", "is required")),
        Err(refusal) => return Ok(refusal),
    };
    let symbol = match load_symbol(&path, &name, false) {
        Ok(symbol) => symbol,
        Err(refusal) => return Ok(refusal),
    };
    let (unit, body_style) = match (
        checked_unit(args, "unit", &symbol, false),
        checked_unit(args, "body_style", &symbol, true),
    ) {
        (Ok(Some(unit)), Ok(Some(body_style))) => (unit, body_style),
        (Ok(None), _) => return Ok(invalid_arg("unit", "is required")),
        (_, Ok(None)) => return Ok(invalid_arg("body_style", "is required")),
        (Err(refusal), _) | (_, Err(refusal)) => return Ok(refusal),
    };
    let Some(sub) = symbol.sub(unit, body_style) else {
        return Ok(invalid_arg(
            "unit",
            &format!("'{name}' draws nothing in unit {unit} body style {body_style}; list_symbol_graphics shows where its graphics are; nothing was written"),
        ));
    };
    let graphics = sub_graphics(&symbol, sub);
    let Some((graphic, start, end)) = graphics.get(index) else {
        return Ok(invalid_arg(
            "graphic_index",
            &format!(
                "unit {unit} body style {body_style} of '{name}' has {} graphics (indices 0 to {}); nothing was written",
                graphics.len(),
                graphics.len() as i64 - 1
            ),
        ));
    };
    if graphic["type"] != json!(kind) {
        return Ok(invalid_arg(
            "type",
            &format!(
                "graphic {index} of unit {unit} body style {body_style} is a '{}', not a '{kind}'; the index may be stale, list_symbol_graphics again; nothing was written",
                graphic["type"].as_str().unwrap_or("?")
            ),
        ));
    }
    let edit = SexpEdit::delete(line_start(symbol.block(), *start), *end);
    write_symbol(&path, &symbol, vec![edit])?;
    let saved = reload(&path, &name)?;
    let remaining = saved
        .sub(unit, body_style)
        .map(|sub| sub_graphics(&saved, sub))
        .unwrap_or_default();
    anyhow::ensure!(
        remaining.len() + 1 == graphics.len(),
        "unit {unit} body style {body_style} of {name} has {} graphics after removing one of {}",
        remaining.len(),
        graphics.len()
    );
    Ok(CallToolResult::json(&json!({
        "library_path": path.display().to_string(),
        "symbol": name,
        "unit": unit,
        "body_style": body_style,
        "deleted": graphic,
        "graphic_count": remaining.len()
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::ToolRouter;
    use crate::tools::ServerConfig;
    use std::sync::Arc;

    /// Re-saved by KiCad 10.0.7; see `symbol_edit_kicad10.README.md`.
    const LIBRARY: &str = include_str!("../../tests/fixtures/symbol_edit_kicad10.kicad_sym");

    fn ctx() -> ToolContext {
        ToolContext::new(
            ServerConfig {
                kicad_cli: String::new(),
                kicad_binary: String::new(),
                ipc_address: String::new(),
                project_dir: None,
                jlcpcb_db_path: None,
                auto_load_toolsets: false,
                eager_toolsets: false,
            },
            Arc::new(ToolRouter::new()),
        )
    }

    fn library() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("edit.kicad_sym");
        std::fs::write(&path, LIBRARY).unwrap();
        (dir, path)
    }

    fn body(result: &CallToolResult) -> Value {
        let text = match &result.content[0] {
            crate::mcp::protocol::ToolContent::Text { text } => text.clone(),
            other => panic!("unexpected content {other:?}"),
        };
        serde_json::from_str(&text).unwrap()
    }

    fn with(path: &Path, symbol: &str, extra: Value) -> Value {
        let mut args = json!({ "library_path": path, "symbol_name": symbol });
        for (key, value) in extra.as_object().unwrap() {
            args[key] = value.clone();
        }
        args
    }

    /// A refusal: the error's field, and the file left byte for byte.
    async fn refused<F, Fut>(path: &Path, handler: F, args: Value) -> Value
    where
        F: Fn(Value) -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<CallToolResult>>,
    {
        let before = std::fs::read_to_string(path).unwrap();
        let result = handler(args).await.unwrap();
        assert!(
            result.is_error,
            "expected a refusal, got {:?}",
            result.content
        );
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            before,
            "a refusal wrote"
        );
        body(&result)
    }

    async fn add_pin(args: Value) -> anyhow::Result<CallToolResult> {
        handle_add_symbol_pin(&args, &ctx()).await
    }
    async fn edit_pin(args: Value) -> anyhow::Result<CallToolResult> {
        handle_edit_symbol_pin(&args, &ctx()).await
    }
    async fn delete_pin(args: Value) -> anyhow::Result<CallToolResult> {
        handle_delete_symbol_pin(&args, &ctx()).await
    }
    async fn list(args: Value) -> anyhow::Result<CallToolResult> {
        handle_list_symbol_graphics(&args, &ctx()).await
    }
    async fn add_graphic(args: Value) -> anyhow::Result<CallToolResult> {
        handle_add_symbol_graphic(&args, &ctx()).await
    }
    async fn delete_graphic(args: Value) -> anyhow::Result<CallToolResult> {
        handle_delete_symbol_graphic(&args, &ctx()).await
    }

    #[test]
    fn units_and_body_styles_are_read_from_the_sub_symbols() {
        let (_dir, path) = library();
        let gate = load_symbol(&path, "GATE2", false).unwrap();
        assert_eq!((gate.unit_count, gate.body_style_count), (3, 2));
        let single = load_symbol(&path, "SINGLE", false).unwrap();
        assert_eq!((single.unit_count, single.body_style_count), (1, 1));
        assert_eq!(symbol_pins(&gate).len(), 14);
        assert_eq!(unit_suffix("A_B", "A_B_2_1"), Some((2, 1)));
        assert_eq!(unit_suffix("A_B", "A_B_x_1"), None);
    }

    #[tokio::test]
    async fn a_pin_is_added_with_every_attribute_and_read_back() {
        let (_dir, path) = library();
        let result = add_pin(with(
            &path,
            "SINGLE",
            json!({
                "number": "4", "name": "~{EN}", "type": "input", "style": "inverted",
                "x": 0, "y": 7.62, "angle": 270, "length": 3.81, "hidden": false,
                "name_text_size_mm": 1, "number_text_size_mm": 0.8
            }),
        ))
        .await
        .unwrap();
        assert!(!result.is_error, "{:?}", result.content);
        let answer = body(&result);
        assert_eq!(answer["added_pin"]["unit"], 1);
        assert_eq!(answer["added_pin"]["body_style"], 1);
        assert_eq!(answer["added_pin"]["style"], "inverted");
        assert_eq!(answer["added_pin"]["number_text_size_mm"], 0.8);
        assert_eq!(answer["pin_count"], 4);
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(
            saved.contains("(pin input inverted\n\t\t\t\t(at 0 7.62 270)\n\t\t\t\t(length 3.81)"),
            "{saved}"
        );
        assert!(saved.contains("(name \"~{EN}\""));
    }

    #[tokio::test]
    async fn adding_a_pin_refuses_duplicates_unknown_units_and_derived_symbols() {
        let (_dir, path) = library();
        let pin = json!({ "number": "1", "name": "X", "type": "input", "x": 0, "y": 0 });
        let refusal = refused(&path, add_pin, with(&path, "SINGLE", pin.clone())).await;
        assert_eq!(refusal["error"]["field"], "number");
        assert!(
            refusal["message"]
                .as_str()
                .unwrap()
                .contains("already used"),
            "{refusal}"
        );

        // A multi-unit symbol needs the unit and the body style named.
        let mut fresh = pin.clone();
        fresh["number"] = json!("9");
        let refusal = refused(&path, add_pin, with(&path, "GATE2", fresh.clone())).await;
        assert_eq!(refusal["error"]["field"], "unit");
        fresh["unit"] = json!(1);
        let refusal = refused(&path, add_pin, with(&path, "GATE2", fresh.clone())).await;
        assert_eq!(refusal["error"]["field"], "body_style");
        fresh["unit"] = json!(4);
        fresh["body_style"] = json!(1);
        let refusal = refused(&path, add_pin, with(&path, "GATE2", fresh.clone())).await;
        assert_eq!(refusal["error"]["field"], "unit");
        assert!(
            refusal["message"].as_str().unwrap().contains("no unit 4"),
            "{refusal}"
        );
        fresh["unit"] = json!(1);
        fresh["body_style"] = json!(3);
        let refusal = refused(&path, add_pin, with(&path, "GATE2", fresh)).await;
        assert_eq!(refusal["error"]["field"], "body_style");

        // A number in the shared body style clashes with both body styles.
        let shared = json!({ "number": "14", "name": "X", "type": "input", "x": 0, "y": 0, "unit": 1, "body_style": 2 });
        let refusal = refused(&path, add_pin, with(&path, "GATE2", shared)).await;
        assert!(
            refusal["message"]
                .as_str()
                .unwrap()
                .contains("unit 3 body style 0"),
            "{refusal}"
        );

        let refusal = refused(&path, add_pin, with(&path, "DERIVED", pin)).await;
        assert_eq!(refusal["error"]["field"], "symbol_name");
        assert!(
            refusal["message"]
                .as_str()
                .unwrap()
                .contains("extends 'SINGLE'"),
            "{refusal}"
        );
    }

    #[tokio::test]
    async fn the_same_number_on_the_other_body_style_is_not_a_duplicate() {
        let (_dir, path) = library();
        // Pin 9 on body style 1, then on body style 2 of the same unit.
        for style in [1, 2] {
            let result = add_pin(with(
                &path,
                "GATE2",
                json!({ "number": "9", "name": "C", "type": "input", "x": -7.62, "y": 0, "unit": 1, "body_style": style }),
            ))
            .await
            .unwrap();
            assert!(!result.is_error, "{:?}", result.content);
        }
        // A body style that had no sub-symbol yet gets one.
        let result = add_pin(with(
            &path,
            "GATE2",
            json!({ "number": "15", "name": "NC", "type": "no_connect", "x": 0, "y": 0, "unit": 2, "body_style": 0, "hidden": true }),
        ))
        .await
        .unwrap();
        assert!(!result.is_error, "{:?}", result.content);
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("(symbol \"GATE2_2_0\""), "{saved}");
        parse_sexp(&saved).unwrap();
    }

    #[tokio::test]
    async fn an_ambiguous_pin_is_refused_with_its_candidates() {
        let (_dir, path) = library();
        let refusal = refused(
            &path,
            edit_pin,
            with(&path, "GATE2", json!({ "pin_number": "1", "name": "IN" })),
        )
        .await;
        assert_eq!(refusal["error"]["kind"], "ambiguous_target");
        assert_eq!(refusal["error"]["candidates"].as_array().unwrap().len(), 2);
        let refusal = refused(
            &path,
            delete_pin,
            with(&path, "GATE2", json!({ "pin_number": "1" })),
        )
        .await;
        assert_eq!(refusal["error"]["kind"], "ambiguous_target");
        let refusal = refused(
            &path,
            edit_pin,
            with(&path, "GATE2", json!({ "pin_number": "99", "name": "X" })),
        )
        .await;
        assert_eq!(refusal["error"]["field"], "pin_number");
        let refusal = refused(
            &path,
            edit_pin,
            with(
                &path,
                "GATE2",
                json!({ "pin_number": "1", "match_all": true, "x": 1 }),
            ),
        )
        .await;
        assert_eq!(refusal["error"]["field"], "x");
    }

    #[tokio::test]
    async fn a_pin_is_edited_in_place_and_keeps_what_was_not_asked() {
        let (_dir, path) = library();
        let result = edit_pin(with(
            &path,
            "GATE2",
            json!({
                "pin_number": "1", "unit": 1, "body_style": 2,
                "new_number": "1A", "name": "IN_A", "type": "bidirectional", "style": "clock",
                "x": -10.16, "length": 5.08, "hidden": true, "name_text_size_mm": 0.9
            }),
        ))
        .await
        .unwrap();
        assert!(!result.is_error, "{:?}", result.content);
        let pin = &body(&result)["pins"][0];
        assert_eq!(pin["number"], "1A");
        assert_eq!(pin["type"], "bidirectional");
        assert_eq!(pin["style"], "clock");
        assert_eq!(pin["x"], -10.16);
        assert_eq!(pin["y"], 2.54, "y was not asked to change");
        assert_eq!(pin["hidden"], true);
        assert_eq!(pin["name_text_size_mm"], 0.9);
        assert_eq!(pin["number_text_size_mm"], 1.27);
        // The other body style's pin 1 is untouched.
        let (_, path_ref) = (0, &path);
        let gate = load_symbol(path_ref, "GATE2", false).unwrap();
        let ones: Vec<_> = symbol_pins(&gate)
            .into_iter()
            .filter(|p| p.spec.number == "1")
            .collect();
        assert_eq!(ones.len(), 1);
        assert_eq!((ones[0].unit, ones[0].body_style), (1, 1));

        // Unhide again: the (hide yes) line goes.
        let result = edit_pin(with(
            &path,
            "GATE2",
            json!({ "pin_number": "1A", "hidden": false }),
        ))
        .await
        .unwrap();
        assert!(!result.is_error, "{:?}", result.content);
        assert_eq!(body(&result)["pins"][0]["hidden"], false);
    }

    #[tokio::test]
    async fn a_pin_moves_between_units_and_a_clash_is_refused() {
        let (_dir, path) = library();
        let refusal = refused(
            &path,
            edit_pin,
            with(
                &path,
                "GATE2",
                json!({ "pin_number": "3", "unit": 1, "body_style": 1, "new_number": "6" }),
            ),
        )
        .await;
        assert_eq!(refusal["error"]["field"], "new_number");
        let result = edit_pin(with(
            &path,
            "GATE2",
            json!({ "pin_number": "14", "new_unit": 2, "new_body_style": 0 }),
        ))
        .await
        .unwrap();
        assert!(!result.is_error, "{:?}", result.content);
        let pin = &body(&result)["pins"][0];
        assert_eq!(
            (pin["unit"].clone(), pin["body_style"].clone()),
            (json!(2), json!(0))
        );
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("(symbol \"GATE2_2_0\""));
        parse_sexp(&saved).unwrap();
    }

    #[tokio::test]
    async fn match_all_edits_and_deletes_every_matching_pin() {
        let (_dir, path) = library();
        let result = edit_pin(with(
            &path,
            "GATE2",
            json!({ "pin_number": "2", "match_all": true, "type": "passive" }),
        ))
        .await
        .unwrap();
        assert_eq!(body(&result)["edited_count"], 2);
        let result = delete_pin(with(
            &path,
            "GATE2",
            json!({ "pin_number": "2", "match_all": true }),
        ))
        .await
        .unwrap();
        assert!(!result.is_error, "{:?}", result.content);
        assert_eq!(body(&result)["deleted_count"], 2);
        assert_eq!(body(&result)["pin_count"], 12);
        let result = delete_pin(with(&path, "SINGLE", json!({ "pin_number": "3" })))
            .await
            .unwrap();
        assert_eq!(body(&result)["deleted"][0]["hidden"], true);
    }

    #[tokio::test]
    async fn graphics_are_listed_with_an_index_per_unit_and_body_style() {
        let (_dir, path) = library();
        let answer = body(&list(with(&path, "SINGLE", json!({}))).await.unwrap());
        let units = answer["units"].as_array().unwrap();
        assert_eq!(units.len(), 2);
        let shared = &units[0];
        assert_eq!(
            (shared["unit"].clone(), shared["body_style"].clone()),
            (json!(0), json!(1))
        );
        let kinds: Vec<&str> = shared["graphics"]
            .as_array()
            .unwrap()
            .iter()
            .map(|g| g["type"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["rect", "line", "text"]);
        assert_eq!(shared["graphics"][2]["graphic_index"], 2);
        assert_eq!(shared["graphics"][0]["fill"], "background");
        assert_eq!(units[1]["pin_count"], 3);

        let filtered = body(
            &list(with(&path, "GATE2", json!({ "unit": 1, "body_style": 2 })))
                .await
                .unwrap(),
        );
        assert_eq!(filtered["units"].as_array().unwrap().len(), 1);
        assert_eq!(filtered["units"][0]["graphics"][0]["type"], "circle");

        let derived = body(&list(with(&path, "DERIVED", json!({}))).await.unwrap());
        assert_eq!(derived["extends"], "SINGLE");
    }

    #[tokio::test]
    async fn every_graphic_type_is_added_and_reads_back() {
        let (_dir, path) = library();
        let cases = [
            json!({ "type": "rect", "start": { "x": -1, "y": 1 }, "end": { "x": 1, "y": -1 }, "stroke_width_mm": 0.1, "fill": "color", "fill_color": { "r": 255, "g": 0, "b": 0, "a": 0.5 } }),
            json!({ "type": "circle", "center": { "x": 0, "y": 0 }, "radius_mm": 1.5, "stroke_width_mm": 0, "fill": "outline" }),
            json!({ "type": "arc", "start": { "x": -1, "y": 0 }, "mid": { "x": 0, "y": 1 }, "end": { "x": 1, "y": 0 }, "stroke_width_mm": 0.2 }),
            json!({ "type": "poly", "points": [{ "x": 0, "y": 0 }, { "x": 1, "y": 0 }, { "x": 1, "y": 1 }, { "x": 0, "y": 0 }], "stroke_width_mm": 0.15, "fill": "none" }),
            json!({ "type": "line", "start": { "x": 0, "y": 0 }, "end": { "x": 2, "y": 2 }, "stroke_width_mm": 0.3 }),
            json!({ "type": "text", "text": "Hi \"there\"", "at": { "x": 0, "y": -2 }, "angle": 90, "text_size_mm": 1.5 }),
        ];
        for (offset, case) in cases.iter().enumerate() {
            let mut args = with(&path, "SINGLE", case.clone());
            args["unit"] = json!(0);
            let result = add_graphic(args).await.unwrap();
            assert!(!result.is_error, "{case}: {:?}", result.content);
            let answer = body(&result);
            assert_eq!(answer["added"]["graphic_index"], 3 + offset, "{answer}");
            assert_eq!(answer["added"]["type"], case["type"]);
        }
        let listed = body(
            &list(with(&path, "SINGLE", json!({ "unit": 0 })))
                .await
                .unwrap(),
        );
        let graphics = &listed["units"][0]["graphics"];
        assert_eq!(graphics[3]["fill_color"]["r"], 255.0);
        assert_eq!(graphics[8]["angle"], 90.0);
        assert_eq!(graphics[8]["text"], "Hi \"there\"");
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("(color 255 0 0 0.5)"));
        assert!(
            saved.contains("(at 0 -2 900)"),
            "symbol text angles are tenths of a degree"
        );
        // A graphic into a unit with no sub-symbol of its own creates one.
        let result = add_graphic(with(
            &path,
            "GATE2",
            json!({ "unit": 2, "body_style": 0, "type": "line", "start": { "x": 0, "y": 0 }, "end": { "x": 1, "y": 0 }, "stroke_width_mm": 0 }),
        ))
        .await
        .unwrap();
        assert!(!result.is_error, "{:?}", result.content);
        assert_eq!(body(&result)["added"]["graphic_index"], 0);
    }

    #[tokio::test]
    async fn a_graphic_with_a_wrong_or_missing_field_is_refused() {
        let (_dir, path) = library();
        for (case, field) in [
            (
                json!({ "type": "line", "start": { "x": 0, "y": 0 }, "end": { "x": 1, "y": 0 }, "stroke_width_mm": 0, "fill": "none" }),
                "fill",
            ),
            (
                json!({ "type": "rect", "start": { "x": 0, "y": 0 }, "end": { "x": 1, "y": 1 }, "stroke_width_mm": 0 }),
                "fill",
            ),
            (
                json!({ "type": "rect", "start": { "x": 0, "y": 0 }, "end": { "x": 1, "y": 0 }, "stroke_width_mm": 0, "fill": "none" }),
                "end",
            ),
            (
                json!({ "type": "rect", "start": { "x": 0, "y": 0 }, "end": { "x": 1, "y": 1 }, "stroke_width_mm": 0, "fill": "color" }),
                "fill_color",
            ),
            (
                json!({ "type": "rect", "start": { "x": 0, "y": 0 }, "end": { "x": 1, "y": 1 }, "stroke_width_mm": 0, "fill": "none", "fill_color": { "r": 1, "g": 1, "b": 1 } }),
                "fill_color",
            ),
            (
                json!({ "type": "circle", "center": { "x": 0, "y": 0 }, "stroke_width_mm": 0, "fill": "none" }),
                "radius_mm",
            ),
            (
                json!({ "type": "circle", "center": { "x": 0, "y": 0 }, "radius_mm": 1, "fill": "none" }),
                "stroke_width_mm",
            ),
            (
                json!({ "type": "arc", "start": { "x": 0, "y": 0 }, "mid": { "x": 1, "y": 1 }, "end": { "x": 2, "y": 2 }, "stroke_width_mm": 0 }),
                "mid",
            ),
            (
                json!({ "type": "poly", "points": [{ "x": 0, "y": 0 }, { "x": 1, "y": 0 }], "stroke_width_mm": 0, "fill": "none" }),
                "points",
            ),
            (
                json!({ "type": "text", "text": "x", "at": { "x": 0, "y": 0 }, "angle": 45 }),
                "angle",
            ),
            (
                json!({ "type": "text", "text": "x", "at": { "x": 0, "y": 0 }, "stroke_width_mm": 0 }),
                "stroke_width_mm",
            ),
        ] {
            let refusal = refused(&path, add_graphic, with(&path, "SINGLE", case.clone())).await;
            assert_eq!(refusal["error"]["field"], field, "{case}: {refusal}");
        }
        let line = json!({ "type": "line", "start": { "x": 0, "y": 0 }, "end": { "x": 1, "y": 0 }, "stroke_width_mm": 0 });
        let refusal = refused(&path, add_graphic, with(&path, "GATE2", line.clone())).await;
        assert_eq!(refusal["error"]["field"], "unit");
        let refusal = refused(&path, add_graphic, with(&path, "DERIVED", line)).await;
        assert_eq!(refusal["error"]["field"], "symbol_name");
    }

    #[tokio::test]
    async fn a_graphic_is_deleted_by_index_only_when_its_type_agrees() {
        let (_dir, path) = library();
        let address = |index: u64, kind: &str| {
            with(
                &path,
                "SINGLE",
                json!({ "unit": 0, "body_style": 1, "graphic_index": index, "type": kind }),
            )
        };
        let refusal = refused(&path, delete_graphic, address(1, "rect")).await;
        assert_eq!(refusal["error"]["field"], "type");
        let refusal = refused(&path, delete_graphic, address(7, "rect")).await;
        assert_eq!(refusal["error"]["field"], "graphic_index");
        let refusal = refused(
            &path,
            delete_graphic,
            with(
                &path,
                "SINGLE",
                json!({ "unit": 1, "body_style": 2, "graphic_index": 0, "type": "rect" }),
            ),
        )
        .await;
        assert_eq!(refusal["error"]["field"], "body_style");
        let refusal = refused(
            &path,
            delete_graphic,
            with(
                &path,
                "SINGLE",
                json!({ "unit": 1, "body_style": 1, "graphic_index": 0, "type": "rect" }),
            ),
        )
        .await;
        assert_eq!(refusal["error"]["field"], "graphic_index", "{refusal}");

        let result = delete_graphic(address(1, "line")).await.unwrap();
        assert!(!result.is_error, "{:?}", result.content);
        assert_eq!(body(&result)["graphic_count"], 2);
        let listed = body(
            &list(with(&path, "SINGLE", json!({ "unit": 0 })))
                .await
                .unwrap(),
        );
        let kinds: Vec<&str> = listed["units"][0]["graphics"]
            .as_array()
            .unwrap()
            .iter()
            .map(|g| g["type"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["rect", "text"]);
    }

    /// The De Morgan symbols KiCad ships: pin 1 of a 4001 is drawn on both body
    /// styles, so a number alone is ambiguous there. Read from the installed
    /// library rather than committed (CC BY-SA). Skips without KiCad.
    #[tokio::test]
    async fn a_stock_de_morgan_symbol_needs_its_body_style_named() {
        let installed = [
            "/Applications/KiCad/KiCad.app/Contents/SharedSupport/symbols/4xxx.kicad_sym",
            "/usr/share/kicad/symbols/4xxx.kicad_sym",
            r"C:\Program Files\KiCad\10.0\share\kicad\symbols\4xxx.kicad_sym",
        ];
        let Some(source) = installed
            .iter()
            .find_map(|p| std::fs::read_to_string(p).ok())
        else {
            eprintln!("SKIP: no installed KiCad symbol library");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("4xxx.kicad_sym");
        std::fs::write(&path, source).unwrap();
        let symbol = load_symbol(&path, "4001", false).unwrap();
        assert_eq!((symbol.unit_count, symbol.body_style_count), (5, 2));
        let refusal = refused(
            &path,
            edit_pin,
            with(&path, "4001", json!({ "pin_number": "1", "name": "A" })),
        )
        .await;
        assert_eq!(refusal["error"]["kind"], "ambiguous_target");
        let result = edit_pin(with(
            &path,
            "4001",
            json!({ "pin_number": "1", "body_style": 2, "name": "A" }),
        ))
        .await
        .unwrap();
        assert!(!result.is_error, "{:?}", result.content);
    }
}
