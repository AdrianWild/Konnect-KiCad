//! Extended kicad-cli surface: the options and commands KiCad 10's CLI offers
//! beyond the fixed argument sets in [`super::cli`].
//!
//! Two kinds of thing live here:
//!
//! - **Option parsers** (`*_options_from`) that read a tool call's JSON
//!   arguments, refuse malformed values, and produce the exact kicad-cli flags.
//!   The flags are handed to the `*_with_extra` entry points in `cli.rs`, which
//!   keep owning staging, verification and publication.
//! - **Whole commands** `cli.rs` did not wrap: 3-D export with its geometry
//!   options, the 3-D renderer's camera, drill files with maps and reports,
//!   board statistics, foreign-board import, jobsets, and library SVG plots.
//!
//! VERIFIED against kicad-cli 10.0.7 (`--help` of every subcommand used here).
//! A value that would be read by kicad-cli as another flag is refused before
//! the process is spawned.

use super::cli::{
    export_staging_dir, publish_verified_file, publish_verified_files, run_cli, run_cli_captured,
    run_cli_captured_in, verify_nonempty_file, LONG_TIMEOUT,
};
use crate::mcp::error::ToolErrorKind;
use crate::mcp::protocol::CallToolResult;
use anyhow::{Context, Result};
use serde_json::Value;
use std::path::{Path, PathBuf};

// ─── Argument reading ────────────────────────────────────────────────────────

fn invalid(field: &str, reason: impl Into<String>) -> CallToolResult {
    let reason = reason.into();
    CallToolResult::error_kind(
        ToolErrorKind::InvalidArgument {
            field: field.to_string(),
            reason: reason.clone(),
        },
        format!("Argument '{field}' is invalid: {reason}"),
    )
}

/// A present-but-malformed boolean is an error, never a silent default.
fn flag(args: &Value, field: &str) -> Result<bool, CallToolResult> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(invalid(field, "must be a boolean")),
    }
}

/// An optional string that will become one kicad-cli argument value.
fn text(args: &Value, field: &str) -> Result<Option<String>, CallToolResult> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            if value.is_empty() {
                return Err(invalid(field, "must not be empty"));
            }
            if value.starts_with('-') {
                return Err(invalid(
                    field,
                    "must not start with '-' (kicad-cli would read it as an option)",
                ));
            }
            Ok(Some(value.clone()))
        }
        Some(_) => Err(invalid(field, "must be a string")),
    }
}

/// An optional delimiter, emitted as `--flag=value`. Measured on kicad-cli
/// 10.0.7: that form is accepted, an empty string delimiter means "no
/// quoting", and `-` is a legitimate reference delimiter — so the value is
/// bound to its flag rather than refused for looking like an option.
fn delimiter(
    args: &Value,
    field: &str,
    cli_flag: &str,
    allow_empty: bool,
) -> Result<Option<String>, CallToolResult> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            if value.is_empty() && !allow_empty {
                return Err(invalid(field, "must not be empty"));
            }
            if value.contains(['\n', '\r', '\0']) {
                return Err(invalid(field, "must not contain a line break or NUL"));
            }
            Ok(Some(format!("{cli_flag}={value}")))
        }
        Some(_) => Err(invalid(field, "must be a string")),
    }
}

/// An optional path to a file that must exist, made absolute so it means the
/// same thing to kicad-cli whatever directory that runs in.
fn existing_file(args: &Value, field: &str) -> Result<Option<String>, CallToolResult> {
    let Some(raw) = text(args, field)? else {
        return Ok(None);
    };
    match std::path::Path::new(&raw).canonicalize() {
        Ok(path) if path.is_file() => match path.to_str() {
            Some(path) => Ok(Some(path.to_string())),
            None => Err(invalid(field, "path is not UTF-8")),
        },
        _ => Err(invalid(field, format!("'{raw}' is not an existing file"))),
    }
}

/// An optional string restricted to a fixed vocabulary.
fn choice(args: &Value, field: &str, allowed: &[&str]) -> Result<Option<String>, CallToolResult> {
    let Some(value) = text(args, field)? else {
        return Ok(None);
    };
    if allowed.contains(&value.as_str()) {
        Ok(Some(value))
    } else {
        Err(invalid(
            field,
            format!("must be one of {}, got '{value}'", allowed.join(", ")),
        ))
    }
}

fn number(args: &Value, field: &str) -> Result<Option<f64>, CallToolResult> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => match value.as_f64() {
            Some(number) if number.is_finite() => Ok(Some(number)),
            _ => Err(invalid(field, "must be a finite number")),
        },
    }
}

/// An `[x, y, z]` triple, rendered the way kicad-cli parses it: `X,Y,Z`.
fn triple(args: &Value, field: &str) -> Result<Option<String>, CallToolResult> {
    let Some(value) = args.get(field).filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let numbers = value
        .as_array()
        .filter(|items| items.len() == 3)
        .and_then(|items| {
            items
                .iter()
                .map(|item| item.as_f64().filter(|number| number.is_finite()))
                .collect::<Option<Vec<_>>>()
        })
        .ok_or_else(|| invalid(field, "must be an array of three finite numbers [x, y, z]"))?;
    Ok(Some(format!(
        "{},{},{}",
        numbers[0], numbers[1], numbers[2]
    )))
}

fn string_list(args: &Value, field: &str) -> Result<Vec<String>, CallToolResult> {
    let Some(value) = args.get(field).filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let items = match value {
        Value::String(single) => vec![single.clone()],
        Value::Array(items) => items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                item.as_str()
                    .map(String::from)
                    .ok_or_else(|| invalid(&format!("{field}[{index}]"), "must be a string"))
            })
            .collect::<Result<Vec<_>, _>>()?,
        _ => return Err(invalid(field, "must be a string or an array of strings")),
    };
    for item in &items {
        if item.is_empty() || item.starts_with('-') {
            return Err(invalid(
                field,
                "entries must be non-empty and must not start with '-'",
            ));
        }
    }
    Ok(items)
}

fn push_flag(out: &mut Vec<String>, enabled: bool, name: &str) {
    if enabled {
        out.push(name.to_string());
    }
}

fn push_value(out: &mut Vec<String>, name: &str, value: Option<String>) {
    if let Some(value) = value {
        out.push(name.to_string());
        out.push(value);
    }
}

// ─── Variants and text variables ─────────────────────────────────────────────

/// `--variant` (KiCad 10 design variants) and `-D KEY=VALUE` (project text
/// variable overrides). Not every kicad-cli command accepts both, so each
/// caller asks for exactly the half its command declares.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct CommonOptions {
    pub variants: Vec<String>,
    pub define_vars: Vec<(String, String)>,
}

impl CommonOptions {
    pub fn variant_flags(&self) -> Vec<String> {
        self.variants
            .iter()
            .flat_map(|variant| ["--variant".to_string(), variant.clone()])
            .collect()
    }

    pub fn define_var_flags(&self) -> Vec<String> {
        self.define_vars
            .iter()
            .flat_map(|(key, value)| ["--define-var".to_string(), format!("{key}={value}")])
            .collect()
    }
}

/// Read `variant` (one name or an array of names).
pub(crate) fn variants_from(args: &Value) -> Result<Vec<String>, CallToolResult> {
    string_list(args, "variant")
}

/// Read `variables` (a list of `{name, value}` text-variable overrides).
pub(crate) fn define_vars_from(args: &Value) -> Result<Vec<(String, String)>, CallToolResult> {
    let Some(value) = args.get("variables").filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err(invalid(
            "variables",
            "must be an array of {name, value} objects",
        ));
    };
    let mut vars: Vec<(String, String)> = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let field = format!("variables[{index}]");
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            return Err(invalid(&field, "needs a string 'name'"));
        };
        let Some(value) = item.get("value").and_then(Value::as_str) else {
            return Err(invalid(&field, "needs a string 'value'"));
        };
        if name.is_empty() || name.contains('=') || name.starts_with('-') {
            return Err(invalid(
                &field,
                format!("'{name}' is not a usable variable name (empty, contains '=', or starts with '-')"),
            ));
        }
        if vars.iter().any(|(existing, _)| existing == name) {
            return Err(invalid(&field, format!("'{name}' is given more than once")));
        }
        vars.push((name.to_string(), value.to_string()));
    }
    Ok(vars)
}

/// Both halves, for commands that accept `--variant` and `--define-var`.
pub(crate) fn common_options_from(args: &Value) -> Result<CommonOptions, CallToolResult> {
    Ok(CommonOptions {
        variants: variants_from(args)?,
        define_vars: define_vars_from(args)?,
    })
}

/// Schema fragment for the `variant` argument.
pub(crate) fn variant_schema() -> Value {
    serde_json::json!({
        "description": "KiCad 10 design variant to output: one name, or an array of names. Omit for the base design.",
        "oneOf": [
            { "type": "string", "minLength": 1 },
            { "type": "array", "items": { "type": "string", "minLength": 1 } }
        ]
    })
}

/// Schema fragment for the `variables` argument: a list of closed
/// `{name, value}` records rather than a free-form map, so the input schema
/// stays fully closed.
pub(crate) fn variables_schema() -> Value {
    serde_json::json!({
        "type": "array",
        "description": "Project text variables to override or add for this export only, e.g. [{\"name\": \"REV\", \"value\": \"B\"}]. The project file is not changed.",
        "items": {
            "type": "object",
            "properties": {
                "name": { "type": "string", "minLength": 1, "description": "Text variable name, without ${}" },
                "value": { "type": "string", "description": "Value to substitute" }
            },
            "required": ["name", "value"]
        }
    })
}

// ─── Option parsers for the exporters in cli.rs ──────────────────────────────

/// Extra `pcb export gerbers` flags.
pub(crate) fn gerber_flags_from(args: &Value) -> Result<Vec<String>, CallToolResult> {
    let mut out = Vec::new();
    push_flag(
        &mut out,
        flag(args, "use_board_plot_settings")?,
        "--board-plot-params",
    );
    push_flag(
        &mut out,
        flag(args, "subtract_soldermask")?,
        "--subtract-soldermask",
    );
    push_flag(
        &mut out,
        flag(args, "use_drill_file_origin")?,
        "--use-drill-file-origin",
    );
    push_flag(&mut out, flag(args, "check_zones")?, "--check-zones");
    push_flag(&mut out, flag(args, "disable_x2")?, "--no-x2");
    push_flag(&mut out, flag(args, "exclude_refdes")?, "--exclude-refdes");
    push_flag(&mut out, flag(args, "exclude_value")?, "--exclude-value");
    match args.get("precision").filter(|value| !value.is_null()) {
        None => {}
        Some(value) => match value
            .as_f64()
            .filter(|number| *number == 5.0 || *number == 6.0)
            .map(|number| number as u8)
        {
            Some(precision) => {
                out.push("--precision".to_string());
                out.push(precision.to_string());
            }
            _ => return Err(invalid("precision", "must be 5 or 6")),
        },
    }
    let common = common_options_from(args)?;
    out.extend(common.define_var_flags());
    out.extend(common.variant_flags());
    Ok(out)
}

/// Extra `pcb export pos` flags. `format` decides which are legal: the Gerber
/// placement format accepts none of the ASCII/CSV filters.
pub(crate) fn position_flags_from(
    args: &Value,
    format: &str,
) -> Result<Vec<String>, CallToolResult> {
    let mut out = Vec::new();
    let table_only = [
        ("smd_only", "--smd-only"),
        ("exclude_through_hole", "--exclude-fp-th"),
        ("bottom_negate_x", "--bottom-negate-x"),
        ("use_drill_file_origin", "--use-drill-file-origin"),
    ];
    for (field, cli_flag) in table_only {
        if flag(args, field)? {
            if format == "gerber" {
                return Err(invalid(
                    field,
                    "is not available for the Gerber position format",
                ));
            }
            out.push(cli_flag.to_string());
        }
    }
    out.extend(
        CommonOptions {
            variants: variants_from(args)?,
            define_vars: Vec::new(),
        }
        .variant_flags(),
    );
    Ok(out)
}

/// Extra `sch export bom` flags.
pub(crate) fn bom_flags_from(args: &Value) -> Result<Vec<String>, CallToolResult> {
    let mut out = Vec::new();
    push_value(&mut out, "--preset", text(args, "preset")?);
    push_value(&mut out, "--format-preset", text(args, "format_preset")?);
    // `--sort-asc` is deliberately not offered: measured on kicad-cli 10.0.7,
    // every spelling of it (`true`, `false`, `=false`) aborts the export with
    // "bad any cast", so descending order cannot be requested from the CLI.
    push_value(&mut out, "--sort-field", text(args, "sort_field")?);
    push_value(&mut out, "--filter", text(args, "filter")?);
    out.extend(delimiter(
        args,
        "field_delimiter",
        "--field-delimiter",
        false,
    )?);
    out.extend(delimiter(
        args,
        "string_delimiter",
        "--string-delimiter",
        true,
    )?);
    out.extend(delimiter(args, "ref_delimiter", "--ref-delimiter", false)?);
    out.extend(
        CommonOptions {
            variants: variants_from(args)?,
            define_vars: Vec::new(),
        }
        .variant_flags(),
    );
    Ok(out)
}

/// Which 2-D PCB plot a set of extra flags is for; the two commands share most
/// flags but not all of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PcbPlot {
    Pdf,
    Svg,
}

/// Extra `pcb export pdf` / `pcb export svg` flags.
pub(crate) fn pcb_plot_flags_from(
    args: &Value,
    plot: PcbPlot,
) -> Result<Vec<String>, CallToolResult> {
    let mut out = Vec::new();
    push_flag(&mut out, flag(args, "mirror")?, "--mirror");
    push_flag(&mut out, flag(args, "negative")?, "--negative");
    push_flag(&mut out, flag(args, "check_zones")?, "--check-zones");
    push_flag(
        &mut out,
        flag(args, "subtract_soldermask")?,
        "--subtract-soldermask",
    );
    push_value(&mut out, "--theme", text(args, "theme")?);
    if let Some(sheet) = existing_file(args, "drawing_sheet")? {
        out.push("--drawing-sheet".to_string());
        out.push(sheet);
    }
    match plot {
        PcbPlot::Pdf => {
            push_flag(
                &mut out,
                flag(args, "include_border_title")?,
                "--include-border-title",
            );
        }
        PcbPlot::Svg => {
            push_flag(
                &mut out,
                flag(args, "fit_page_to_board")?,
                "--fit-page-to-board",
            );
            push_flag(
                &mut out,
                flag(args, "exclude_drawing_sheet")?,
                "--exclude-drawing-sheet",
            );
        }
    }
    let common = common_options_from(args)?;
    out.extend(common.define_var_flags());
    out.extend(common.variant_flags());
    Ok(out)
}

/// Extra `sch export pdf` / `sch export svg` flags.
pub(crate) fn schematic_plot_flags_from(args: &Value) -> Result<Vec<String>, CallToolResult> {
    let mut out = Vec::new();
    push_flag(
        &mut out,
        flag(args, "exclude_drawing_sheet")?,
        "--exclude-drawing-sheet",
    );
    push_flag(
        &mut out,
        flag(args, "no_background_color")?,
        "--no-background-color",
    );
    push_flag(&mut out, flag(args, "draw_hop_over")?, "--draw-hop-over");
    if let Some(sheet) = existing_file(args, "drawing_sheet")? {
        out.push("--drawing-sheet".to_string());
        out.push(sheet);
    }
    let common = common_options_from(args)?;
    out.extend(common.define_var_flags());
    out.extend(common.variant_flags());
    Ok(out)
}

/// Extra `sch export netlist` flags.
pub(crate) fn netlist_flags_from(args: &Value) -> Result<Vec<String>, CallToolResult> {
    Ok(CommonOptions {
        variants: variants_from(args)?,
        define_vars: Vec::new(),
    }
    .variant_flags())
}

// ─── Schematic DXF / PostScript plots ────────────────────────────────────────

/// The `sch export` plot formats [`export_schematic_plot`] offers. HPGL is
/// absent on purpose: kicad-cli 10.0.7 still lists `sch export hpgl`, but
/// running it prints "Plotting to HPGL is no longer supported as of KiCad
/// 10.0." and exits 1, whatever the options.
pub(crate) const SCHEMATIC_PLOT_FORMATS: &[&str] = &["dxf", "ps"];

/// Extra `sch export dxf` / `sch export ps` flags. `--no-background-color`
/// exists only for PostScript, so asking for it with DXF is refused rather
/// than dropped.
pub(crate) fn schematic_plot_export_flags_from(
    args: &Value,
    format: &str,
) -> Result<Vec<String>, CallToolResult> {
    let mut out = Vec::new();
    push_flag(
        &mut out,
        flag(args, "black_and_white")?,
        "--black-and-white",
    );
    push_value(&mut out, "--theme", text(args, "theme")?);
    push_value(&mut out, "--default-font", text(args, "default_font")?);
    push_flag(
        &mut out,
        flag(args, "exclude_drawing_sheet")?,
        "--exclude-drawing-sheet",
    );
    push_flag(&mut out, flag(args, "draw_hop_over")?, "--draw-hop-over");
    if flag(args, "no_background_color")? {
        if format != "ps" {
            return Err(invalid(
                "no_background_color",
                "is only available for the PostScript format (kicad-cli's DXF export has no background)",
            ));
        }
        out.push("--no-background-color".to_string());
    }
    if let Some(sheet) = existing_file(args, "drawing_sheet")? {
        out.push("--drawing-sheet".to_string());
        out.push(sheet);
    }
    // Only "every sheet" or "the root sheet" is offered. Measured on kicad-cli
    // 10.0.7: for DXF and PostScript (as for SVG) any `--pages` list — "2",
    // "2,4", "9" — plots the root sheet alone, so a page list would silently
    // plot something other than what was asked for.
    match args.get("all_sheets") {
        None | Some(Value::Null) | Some(Value::Bool(true)) => {}
        // "1" names the root sheet only by KiCad's numbering convention, and
        // kicad-cli 10.0.7 plots the root whatever the list says. If a later
        // KiCad honours `--pages`, the root may not be page 1; the plot is
        // then checked for exactly one, root-named file (see the caller).
        Some(Value::Bool(false)) => out.extend(["--pages".to_string(), "1".to_string()]),
        Some(_) => return Err(invalid("all_sheets", "must be a boolean")),
    }
    let common = common_options_from(args)?;
    out.extend(common.define_var_flags());
    out.extend(common.variant_flags());
    Ok(out)
}

/// Whether `bytes` have the structure of a complete file of `format`, as
/// kicad-cli 10 writes it: a DXF opens a `SECTION` group and ends with the
/// `EOF` group; a PostScript file starts with the `%!PS-Adobe` magic and ends
/// with `%%EOF`.
pub(crate) fn schematic_plot_is_complete(format: &str, bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    let mut groups = text.lines().map(str::trim);
    match format {
        "dxf" => {
            groups.next() == Some("0")
                && groups.next() == Some("SECTION")
                && text
                    .lines()
                    .map(str::trim)
                    .rev()
                    .find(|line| !line.is_empty())
                    == Some("EOF")
        }
        "ps" => {
            text.starts_with("%!PS-Adobe")
                && text
                    .lines()
                    .map(str::trim)
                    .rev()
                    .find(|line| !line.is_empty())
                    == Some("%%EOF")
        }
        _ => false,
    }
}

fn schematic_plot_args(
    format: &str,
    output_dir: &str,
    flags: &[String],
    schematic: &str,
) -> Vec<String> {
    let mut args = vec![
        "sch".to_string(),
        "export".to_string(),
        format.to_string(),
        "--output".to_string(),
        output_dir.to_string(),
    ];
    args.extend(flags.iter().cloned());
    args.push(schematic.to_string());
    args
}

/// KiCad 10: `sch export dxf|ps --output <dir> [flags] <input>`. kicad-cli
/// writes one file per plotted sheet (`<stem>.<ext>` for the root,
/// `<stem>-<sheet>.<ext>` for the others). Every file must be complete for its
/// format before any is published; the call fails if kicad-cli wrote none.
pub async fn export_schematic_plot(
    cli: &str,
    format: &str,
    schematic: &Path,
    output_dir: &Path,
    flags: &[String],
) -> Result<Vec<PathBuf>> {
    let created = CreatedDir::ensure(output_dir).await?;
    let result = export_schematic_plot_into(cli, format, schematic, output_dir, flags).await;
    if result.is_err() {
        created.remove_if_empty().await;
    }
    result
}

async fn export_schematic_plot_into(
    cli: &str,
    format: &str,
    schematic: &Path,
    output_dir: &Path,
    flags: &[String],
) -> Result<Vec<PathBuf>> {
    let staging = export_staging_dir(&output_dir.join(format))?;
    let args = schematic_plot_args(
        format,
        staging
            .path()
            .to_str()
            .context("plot output path is not UTF-8")?,
        flags,
        schematic.to_str().context("schematic path is not UTF-8")?,
    );
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    run_cli(cli, &args, LONG_TIMEOUT).await?;

    let mut files = Vec::new();
    let mut entries = tokio::fs::read_dir(staging.path()).await?;
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) == Some(format) {
            files.push(path);
        }
    }
    files.sort();
    if files.is_empty() {
        anyhow::bail!(
            "schematic {format} export reported success but kicad-cli wrote no file (do the requested pages exist?)"
        );
    }
    // Root sheet only: exactly the root's file, `<stem>.<ext>`, must result.
    if flags
        .windows(2)
        .any(|pair| pair[0] == "--pages" && pair[1] == "1")
    {
        let root = format!(
            "{}.{format}",
            schematic
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or_default()
        );
        let names = files
            .iter()
            .filter_map(|file| file.file_name()?.to_str().map(str::to_string))
            .collect::<Vec<_>>();
        if names != [root.clone()] {
            anyhow::bail!(
                "asked for the root sheet only ({root}) but kicad-cli wrote {}; nothing was \
                 published",
                names.join(", ")
            );
        }
    }
    for file in &files {
        let bytes = tokio::fs::read(file).await?;
        if !schematic_plot_is_complete(format, &bytes) {
            anyhow::bail!(
                "kicad-cli wrote {} but it is not a complete {format} file; nothing was published",
                file.file_name().unwrap_or_default().to_string_lossy()
            );
        }
    }
    publish_verified_files(&files, output_dir, &format!("schematic {format}")).await
}

// ─── 3-D model export ────────────────────────────────────────────────────────

/// kicad-cli subcommand for a 3-D format name, or `None` when unsupported.
pub(crate) fn model_subcommand(format: &str) -> Option<&'static str> {
    Some(match format.to_lowercase().as_str() {
        "step" | "stp" => "step",
        "stpz" => "stpz",
        "vrml" | "wrl" => "vrml",
        "glb" | "gltf" => "glb",
        "brep" => "brep",
        "stl" => "stl",
        "ply" => "ply",
        "u3d" => "u3d",
        "xao" => "xao",
        "3dpdf" | "pdf3d" => "3dpdf",
        _ => return None,
    })
}

pub(crate) const MODEL_FORMATS: &[&str] = &[
    "step", "stpz", "vrml", "glb", "brep", "stl", "ply", "u3d", "xao", "3dpdf",
];

/// Flags for `pcb export <3d format>`, excluding `--output` and the input.
///
/// VRML is KiCad's older exporter and declares none of the geometry options;
/// asking for one with `format: "vrml"` is refused rather than dropped, since a
/// dropped `board_only` would silently export every component.
pub(crate) fn model_flags_from(
    args: &Value,
    subcommand: &str,
) -> Result<Vec<String>, CallToolResult> {
    let mut out = Vec::new();
    let vrml = subcommand == "vrml";

    // The schema default (false) keeps the long-standing behaviour: footprints
    // whose type is 'Unspecified' are left out.
    if !flag(args, "include_unspecified")? {
        out.push("--no-unspecified".to_string());
    }
    push_flag(&mut out, flag(args, "exclude_dnp")?, "--no-dnp");

    // Geometry options every 3-D exporter except VRML accepts.
    for (field, cli_flag) in [
        ("board_only", "--board-only"),
        ("no_board_body", "--no-board-body"),
        ("include_tracks", "--include-tracks"),
        ("include_pads", "--include-pads"),
        ("include_zones", "--include-zones"),
        ("include_inner_copper", "--include-inner-copper"),
        ("include_silkscreen", "--include-silkscreen"),
        ("include_soldermask", "--include-soldermask"),
        ("fuse_shapes", "--fuse-shapes"),
        ("fill_all_vias", "--fill-all-vias"),
        ("cut_vias_in_body", "--cut-vias-in-body"),
        ("substitute_models", "--subst-models"),
    ] {
        if flag(args, field)? {
            if vrml {
                return Err(invalid(field, "is not available for the VRML exporter"));
            }
            out.push(cli_flag.to_string());
        }
    }
    for (field, cli_flag) in [
        ("component_filter", "--component-filter"),
        ("net_filter", "--net-filter"),
    ] {
        if let Some(value) = text(args, field)? {
            if vrml {
                return Err(invalid(field, "is not available for the VRML exporter"));
            }
            out.push(cli_flag.to_string());
            out.push(value);
        }
    }

    match choice(args, "origin", &["default", "grid", "drill", "user"])?.as_deref() {
        None | Some("default") => {
            if args
                .get("user_origin")
                .is_some_and(|value| !value.is_null())
            {
                return Err(invalid("user_origin", "requires origin: 'user'"));
            }
        }
        Some("grid") if vrml => {
            return Err(invalid(
                "origin",
                "'grid' is not available for the VRML exporter",
            ))
        }
        Some("drill") if vrml => {
            return Err(invalid(
                "origin",
                "'drill' is not available for the VRML exporter",
            ))
        }
        Some(named @ ("grid" | "drill")) => {
            if args
                .get("user_origin")
                .is_some_and(|value| !value.is_null())
            {
                return Err(invalid("user_origin", "requires origin: 'user'"));
            }
            out.push(format!("--{named}-origin"));
        }
        Some(_) => {
            let Some(origin) = text(args, "user_origin")? else {
                return Err(invalid(
                    "user_origin",
                    "is required with origin: 'user' (e.g. '25.4x25.4mm')",
                ));
            };
            out.push("--user-origin".to_string());
            out.push(origin);
        }
    }

    if let Some(units) = choice(args, "vrml_units", &["mm", "m", "in", "tenths"])? {
        if !vrml {
            return Err(invalid("vrml_units", "applies only to format: 'vrml'"));
        }
        out.push("--units".to_string());
        out.push(units);
    }

    let common = common_options_from(args)?;
    out.extend(common.define_var_flags());
    out.extend(common.variant_flags());
    Ok(out)
}

fn model_args(subcommand: &str, output: &str, flags: &[String], pcb: &str) -> Vec<String> {
    let mut args = vec![
        "pcb".to_string(),
        "export".to_string(),
        subcommand.to_string(),
        "--output".to_string(),
        output.to_string(),
        // The export is written into a fresh staging directory; `--force` only
        // keeps kicad-cli from prompting or refusing on its own temp names.
        "--force".to_string(),
    ];
    args.extend(flags.iter().cloned());
    args.push(pcb.to_string());
    args
}

/// KiCad 10: `pcb export <step|stpz|vrml|glb|brep|stl|ply|u3d|xao|3dpdf>`.
///
/// Staged and verified like the other artifacts: a model is reported only when
/// kicad-cli produced a non-empty file in this call, never because an older
/// file already sat at `output`.
pub async fn export_model(
    cli: &str,
    pcb: &Path,
    output: &Path,
    subcommand: &str,
    flags: &[String],
) -> Result<u64> {
    let staging = export_staging_dir(output)?;
    let staged = staging
        .path()
        .join(output.file_name().context("3D output has no file name")?);
    let args = model_args(
        subcommand,
        staged.to_str().context("3D output path is not UTF-8")?,
        flags,
        pcb.to_str().context("board path is not UTF-8")?,
    );
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    run_cli(cli, &args, LONG_TIMEOUT).await?;
    publish_verified_file(&staged, output, "3D model").await
}

// ─── 3-D render ──────────────────────────────────────────────────────────────

/// Flags for `pcb render`, excluding output, size and the input.
///
/// Camera vectors are passed as a separate argument (`--rotate -45,0,45`).
/// Measured on kicad-cli 10.0.7: that form is accepted with a leading minus
/// sign, while `--rotate=-45,0,45` is rejected and prints the usage text.
pub(crate) fn render_flags_from(args: &Value) -> Result<Vec<String>, CallToolResult> {
    let mut out = Vec::new();
    push_value(
        &mut out,
        "--side",
        choice(
            args,
            "side",
            &["top", "bottom", "left", "right", "front", "back"],
        )?,
    );
    push_value(
        &mut out,
        "--quality",
        choice(args, "quality", &["basic", "high", "user"])?,
    );
    push_value(
        &mut out,
        "--background",
        choice(args, "background", &["default", "transparent", "opaque"])?,
    );
    push_value(&mut out, "--preset", text(args, "preset")?);
    push_flag(&mut out, flag(args, "perspective")?, "--perspective");
    push_flag(&mut out, flag(args, "floor")?, "--floor");
    push_flag(
        &mut out,
        flag(args, "use_board_stackup_colors")?,
        "--use-board-stackup-colors",
    );
    if let Some(zoom) = number(args, "zoom")? {
        if zoom <= 0.0 {
            return Err(invalid("zoom", "must be greater than 0"));
        }
        out.push("--zoom".to_string());
        out.push(zoom.to_string());
    }
    for (field, cli_flag) in [
        ("rotate", "--rotate"),
        ("pan", "--pan"),
        ("pivot", "--pivot"),
    ] {
        if let Some(vector) = triple(args, field)? {
            out.push(cli_flag.to_string());
            out.push(vector);
        }
    }
    let common = common_options_from(args)?;
    out.extend(common.define_var_flags());
    out.extend(common.variant_flags());
    Ok(out)
}

fn render_args(output: &str, width: u32, height: u32, flags: &[String], pcb: &str) -> Vec<String> {
    let mut args = vec![
        "pcb".to_string(),
        "render".to_string(),
        "--output".to_string(),
        output.to_string(),
        "--width".to_string(),
        width.to_string(),
        "--height".to_string(),
        height.to_string(),
    ];
    args.extend(flags.iter().cloned());
    args.push(pcb.to_string());
    args
}

/// KiCad 10: `pcb render` with camera, quality and background options.
pub async fn render_pcb(
    cli: &str,
    pcb: &Path,
    output: &Path,
    width: u32,
    height: u32,
    flags: &[String],
) -> Result<u64> {
    let args = render_args(
        output.to_str().context("render output path is not UTF-8")?,
        width,
        height,
        flags,
        pcb.to_str().context("board path is not UTF-8")?,
    );
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    run_cli(cli, &args, LONG_TIMEOUT).await?;
    verify_nonempty_file(output, "PCB render").await
}

// ─── Drill files ─────────────────────────────────────────────────────────────

/// Flags for `pcb export drill`, excluding `--output` and the input.
pub(crate) fn drill_flags_from(args: &Value) -> Result<Vec<String>, CallToolResult> {
    let mut out = Vec::new();
    let format =
        choice(args, "format", &["excellon", "gerber"])?.unwrap_or_else(|| "excellon".to_string());
    out.push("--format".to_string());
    out.push(format.clone());
    let excellon = format == "excellon";

    push_value(
        &mut out,
        "--drill-origin",
        choice(args, "origin", &["absolute", "plot"])?,
    );

    // Separate plated / non-plated files by default: a single mixed file marks
    // NPTH tools only in a comment that most Excellon readers drop.
    let separate = match args.get("separate_plated").filter(|value| !value.is_null()) {
        None => true,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err(invalid("separate_plated", "must be a boolean")),
    };
    if excellon && separate {
        out.push("--excellon-separate-th".to_string());
    }

    let excellon_only: [(&str, &str, &[&str]); 3] = [
        ("units", "--excellon-units", &["mm", "in"]),
        (
            "zeros_format",
            "--excellon-zeros-format",
            &["decimal", "suppressleading", "suppresstrailing", "keep"],
        ),
        (
            "oval_format",
            "--excellon-oval-format",
            &["route", "alternate"],
        ),
    ];
    for (field, cli_flag, allowed) in excellon_only {
        if let Some(value) = choice(args, field, allowed)? {
            if !excellon {
                return Err(invalid(field, "applies only to format: 'excellon'"));
            }
            out.push(cli_flag.to_string());
            out.push(value);
        }
    }
    for (field, cli_flag) in [
        ("mirror_y", "--excellon-mirror-y"),
        ("minimal_header", "--excellon-min-header"),
    ] {
        if flag(args, field)? {
            if !excellon {
                return Err(invalid(field, "applies only to format: 'excellon'"));
            }
            out.push(cli_flag.to_string());
        }
    }

    let map_format = choice(args, "map_format", &["pdf", "gerberx2", "ps", "dxf", "svg"])?;
    let generate_map = flag(args, "generate_map")?;
    if map_format.is_some() && !generate_map {
        return Err(invalid("map_format", "requires generate_map: true"));
    }
    if generate_map {
        out.push("--generate-map".to_string());
        push_value(&mut out, "--map-format", map_format);
    }
    push_flag(
        &mut out,
        flag(args, "generate_tenting")?,
        "--generate-tenting",
    );
    Ok(out)
}

fn drill_args(output_dir: &str, flags: &[String], report: Option<&str>, pcb: &str) -> Vec<String> {
    let mut args = vec![
        "pcb".to_string(),
        "export".to_string(),
        "drill".to_string(),
        "--output".to_string(),
        output_dir.to_string(),
    ];
    args.extend(flags.iter().cloned());
    if let Some(report) = report {
        args.push("--generate-report".to_string());
        args.push("--report-path".to_string());
        args.push(report.to_string());
    }
    args.push(pcb.to_string());
    args
}

/// KiCad 10: `pcb export drill` with format, origin, map and report options.
///
/// Every regular non-empty file kicad-cli wrote into the staging directory is
/// published; the call fails if it wrote none. `--output` is a directory and is
/// passed with a trailing separator, which some kicad-cli versions require to
/// tell it from a file name.
pub async fn export_drill_files(
    cli: &str,
    pcb: &Path,
    output_dir: &Path,
    flags: &[String],
    generate_report: bool,
) -> Result<Vec<PathBuf>> {
    let created = CreatedDir::ensure(output_dir).await?;
    let result = export_drill_files_into(cli, pcb, output_dir, flags, generate_report).await;
    if result.is_err() {
        created.remove_if_empty().await;
    }
    result
}

/// A directory this call may have created, so a failed export can take it
/// away again instead of leaving an empty directory as its only trace.
struct CreatedDir {
    path: PathBuf,
    created: bool,
}

impl CreatedDir {
    async fn ensure(path: &Path) -> Result<Self> {
        let created = !path.exists();
        tokio::fs::create_dir_all(path).await?;
        Ok(Self {
            path: path.to_path_buf(),
            created,
        })
    }

    /// Remove the directory only if this call created it and it holds
    /// nothing; `remove_dir` itself refuses a non-empty directory.
    async fn remove_if_empty(&self) {
        if self.created {
            let _ = tokio::fs::remove_dir(&self.path).await;
        }
    }
}

async fn export_drill_files_into(
    cli: &str,
    pcb: &Path,
    output_dir: &Path,
    flags: &[String],
    generate_report: bool,
) -> Result<Vec<PathBuf>> {
    // `export_staging_dir` stages beside its argument, so hand it a path
    // *inside* the destination to stage within the destination directory.
    let staging = export_staging_dir(&output_dir.join("drill"))?;
    let mut dir_arg = staging
        .path()
        .to_str()
        .context("drill output path is not UTF-8")?
        .to_string();
    if !dir_arg.ends_with(['/', '\\']) {
        dir_arg.push(std::path::MAIN_SEPARATOR);
    }
    let stem = pcb.file_stem().unwrap_or_default().to_string_lossy();
    let report_path = staging.path().join(format!("{stem}-drill-report.rpt"));
    let args = drill_args(
        &dir_arg,
        flags,
        generate_report.then(|| report_path.to_str().unwrap_or("")),
        pcb.to_str().context("board path is not UTF-8")?,
    );
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    run_cli(cli, &args, LONG_TIMEOUT).await?;

    let mut files = Vec::new();
    let mut entries = tokio::fs::read_dir(staging.path()).await?;
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if entry.file_type().await?.is_file() {
            files.push(path);
        }
    }
    files.sort();
    if files.is_empty() {
        anyhow::bail!(
            "drill export reported success but kicad-cli wrote no files (a board with no drilled holes produces no Gerber-format drill file)"
        );
    }
    if generate_report && !report_path.is_file() {
        anyhow::bail!("drill export reported success but did not write the requested report");
    }
    publish_verified_files(&files, output_dir, "drill").await
}

// ─── Board statistics ────────────────────────────────────────────────────────

pub(crate) fn stats_flags_from(args: &Value) -> Result<Vec<String>, CallToolResult> {
    let mut out = Vec::new();
    push_value(&mut out, "--units", choice(args, "units", &["mm", "in"])?);
    push_flag(
        &mut out,
        flag(args, "exclude_footprints_without_pads")?,
        "--exclude-footprints-without-pads",
    );
    push_flag(
        &mut out,
        flag(args, "subtract_holes_from_board")?,
        "--subtract-holes-from-board",
    );
    push_flag(
        &mut out,
        flag(args, "subtract_holes_from_copper")?,
        "--subtract-holes-from-copper",
    );
    Ok(out)
}

fn stats_args(output: &str, flags: &[String], pcb: &str) -> Vec<String> {
    let mut args = vec![
        "pcb".to_string(),
        "export".to_string(),
        "stats".to_string(),
        "--format".to_string(),
        "json".to_string(),
        "--output".to_string(),
        output.to_string(),
    ];
    args.extend(flags.iter().cloned());
    args.push(pcb.to_string());
    args
}

/// KiCad 10: `pcb export stats --format json`. Returns KiCad's own report,
/// parsed; a report that is not JSON is an error, never an empty result.
pub async fn board_statistics(cli: &str, pcb: &Path, flags: &[String]) -> Result<Value> {
    let scratch = tempfile::tempdir().context("failed to create a statistics scratch directory")?;
    let report = scratch.path().join("board-stats.json");
    let args = stats_args(
        report.to_str().context("statistics path is not UTF-8")?,
        flags,
        pcb.to_str().context("board path is not UTF-8")?,
    );
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    run_cli(cli, &args, LONG_TIMEOUT).await?;
    verify_nonempty_file(&report, "board statistics").await?;
    let text = tokio::fs::read_to_string(&report).await?;
    serde_json::from_str(&text).context("kicad-cli board statistics report is not JSON")
}

// ─── Foreign board import ────────────────────────────────────────────────────

pub(crate) const IMPORT_FORMATS: &[&str] = &[
    "auto",
    "pads",
    "altium",
    "eagle",
    "cadstar",
    "fabmaster",
    "pcad",
    "solidworks",
];

/// What `pcb import` reported about the conversion.
#[derive(Debug)]
pub struct ImportOutcome {
    pub bytes: u64,
    /// kicad-cli's JSON import report, when it wrote one.
    pub report: Option<Value>,
    pub stderr: String,
}

fn import_args(output: &str, format: &str, report: &str, input: &str) -> Vec<String> {
    vec![
        "pcb".to_string(),
        "import".to_string(),
        "--output".to_string(),
        output.to_string(),
        "--format".to_string(),
        format.to_string(),
        "--report-format".to_string(),
        "json".to_string(),
        "--report-file".to_string(),
        report.to_string(),
        input.to_string(),
    ]
}

/// KiCad 10: `pcb import` — convert a PADS, Altium, Eagle, CADSTAR, Fabmaster,
/// P-CAD or SolidWorks board into a `.kicad_pcb`.
///
/// The caller has already refused an existing `output`; the converted board is
/// staged and published only when kicad-cli wrote a non-empty file.
pub async fn import_board(
    cli: &str,
    input: &Path,
    output: &Path,
    format: &str,
) -> Result<ImportOutcome> {
    let staging = export_staging_dir(output)?;
    let staged = staging.path().join(
        output
            .file_name()
            .context("import output has no file name")?,
    );
    let report_path = staging.path().join("import-report.json");
    let args = import_args(
        staged.to_str().context("import output path is not UTF-8")?,
        format,
        report_path.to_str().unwrap_or(""),
        input.to_str().context("import input path is not UTF-8")?,
    );
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let run = run_cli_captured(cli, &args, LONG_TIMEOUT).await?;
    let report = match tokio::fs::read_to_string(&report_path).await {
        Ok(text) => serde_json::from_str(&text).ok(),
        Err(_) => None,
    };
    // Create-new, not replace: a hard link fails if `output` appeared since
    // the caller checked, so a board written by someone else in that window
    // is never overwritten. Staging is a sibling directory, hence one
    // filesystem.
    let bytes = verify_nonempty_file(&staged, "imported board").await?;
    tokio::fs::hard_link(&staged, output)
        .await
        .with_context(|| {
            format!(
                "refusing to replace {}: it exists (created after the import began?)",
                output.display()
            )
        })?;
    Ok(ImportOutcome {
        bytes,
        report,
        stderr: run.stderr,
    })
}

// ─── Jobsets ─────────────────────────────────────────────────────────────────

fn jobset_args(
    jobset: &str,
    output_id: Option<&str>,
    stop_on_error: bool,
    project: &str,
) -> Vec<String> {
    let mut args = vec![
        "jobset".to_string(),
        "run".to_string(),
        "--file".to_string(),
        jobset.to_string(),
    ];
    if stop_on_error {
        args.push("--stop-on-error".to_string());
    }
    if let Some(output_id) = output_id {
        args.push("--output".to_string());
        args.push(output_id.to_string());
    }
    args.push(project.to_string());
    args
}

/// Remove ANSI colour sequences; kicad-cli colours its job verdict lines even
/// when stdout is a pipe.
pub(crate) fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            // CSI: ESC [ parameters... final byte in @..~
            if chars.next() == Some('[') {
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// `(succeeded, failed)` from kicad-cli's closing line,
/// `"1 jobs succeeded, 0 job failed"`. `None` means no such line was printed.
/// Measured on 10.0.7, a jobset with no output prints nothing and still exits
/// 0 — but the line is English prose, so its absence is "no evidence a job
/// ran", not proof that none did.
pub(crate) fn jobset_summary(log: &str) -> Option<(u64, u64)> {
    log.lines().rev().find_map(|line| {
        let (succeeded, rest) = line.trim().split_once(" jobs succeeded, ")?;
        let failed = rest.split_whitespace().next()?;
        Some((succeeded.trim().parse().ok()?, failed.parse().ok()?))
    })
}

/// What `jobset run` printed. kicad-cli names each job and its result on
/// stdout; a failed job makes the process exit non-zero, which surfaces as an
/// error carrying the same text.
#[derive(Debug)]
pub struct JobsetRun {
    pub stdout: String,
    pub stderr: String,
}

/// KiCad 10: `jobset run --file <jobset> [--stop-on-error] [--output <id>]
/// <project.kicad_pro>`.
///
/// Runs with the project directory as the working directory. Measured on
/// 10.0.7: a jobset output's relative `output_path` is resolved against the
/// process's current directory, not the project, so without this the outputs
/// would land wherever the MCP server happened to be started.
pub async fn run_jobset(
    cli: &str,
    project: &Path,
    jobset: &Path,
    output_id: Option<&str>,
    stop_on_error: bool,
) -> Result<JobsetRun> {
    let args = jobset_args(
        jobset.to_str().context("jobset path is not UTF-8")?,
        output_id,
        stop_on_error,
        project.to_str().context("project path is not UTF-8")?,
    );
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let working_dir = project
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    let run = run_cli_captured_in(cli, &args, LONG_TIMEOUT, working_dir).await?;
    Ok(JobsetRun {
        stdout: run.stdout,
        stderr: run.stderr,
    })
}

// ─── Format upgrade ──────────────────────────────────────────────────────────

/// KiCad 10: `<sch|pcb|sym|fp> upgrade [--force] <path>` — re-save in the
/// current file format, in place. Returns what kicad-cli printed.
pub async fn upgrade_file(cli: &str, kind: &str, path: &Path, force: bool) -> Result<String> {
    let mut args = vec![kind, "upgrade"];
    if force {
        args.push("--force");
    }
    args.push(path.to_str().context("path is not UTF-8")?);
    let run = run_cli_captured(cli, &args, LONG_TIMEOUT).await?;
    Ok(format!("{}{}", run.stdout, run.stderr))
}

// ─── Library SVG plots ───────────────────────────────────────────────────────

pub(crate) fn symbol_svg_flags_from(args: &Value) -> Result<Vec<String>, CallToolResult> {
    let mut out = Vec::new();
    push_value(&mut out, "--symbol", text(args, "symbol")?);
    push_value(&mut out, "--theme", text(args, "theme")?);
    push_flag(
        &mut out,
        flag(args, "black_and_white")?,
        "--black-and-white",
    );
    push_flag(
        &mut out,
        flag(args, "include_hidden_pins")?,
        "--include-hidden-pins",
    );
    push_flag(
        &mut out,
        flag(args, "include_hidden_fields")?,
        "--include-hidden-fields",
    );
    Ok(out)
}

pub(crate) fn footprint_svg_flags_from(args: &Value) -> Result<Vec<String>, CallToolResult> {
    let mut out = Vec::new();
    push_value(&mut out, "--footprint", text(args, "footprint")?);
    let layers = string_list(args, "layers")?;
    if !layers.is_empty() {
        out.push("--layers".to_string());
        out.push(layers.join(","));
    }
    push_value(&mut out, "--theme", text(args, "theme")?);
    push_flag(
        &mut out,
        flag(args, "black_and_white")?,
        "--black-and-white",
    );
    Ok(out)
}

fn library_svg_args(kind: &str, output_dir: &str, flags: &[String], library: &str) -> Vec<String> {
    let mut args = vec![
        kind.to_string(),
        "export".to_string(),
        "svg".to_string(),
        "--output".to_string(),
        output_dir.to_string(),
    ];
    args.extend(flags.iter().cloned());
    args.push(library.to_string());
    args
}

/// KiCad 10: `sym export svg` (`kind` = `"sym"`, a `.kicad_sym` file) or
/// `fp export svg` (`kind` = `"fp"`, a `.pretty` directory). Returns the SVG
/// files written; the call fails if there are none.
pub async fn export_library_svg(
    cli: &str,
    kind: &str,
    library: &Path,
    output_dir: &Path,
    flags: &[String],
) -> Result<Vec<PathBuf>> {
    let created = CreatedDir::ensure(output_dir).await?;
    let result = export_library_svg_into(cli, kind, library, output_dir, flags).await;
    if result.is_err() {
        created.remove_if_empty().await;
    }
    result
}

async fn export_library_svg_into(
    cli: &str,
    kind: &str,
    library: &Path,
    output_dir: &Path,
    flags: &[String],
) -> Result<Vec<PathBuf>> {
    let staging = export_staging_dir(&output_dir.join("svg"))?;
    let args = library_svg_args(
        kind,
        staging
            .path()
            .to_str()
            .context("SVG output path is not UTF-8")?,
        flags,
        library.to_str().context("library path is not UTF-8")?,
    );
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    run_cli(cli, &args, LONG_TIMEOUT).await?;

    let mut files = Vec::new();
    let mut entries = tokio::fs::read_dir(staging.path()).await?;
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) == Some("svg") {
            files.push(path);
        }
    }
    files.sort();
    if files.is_empty() {
        anyhow::bail!(
            "library SVG export reported success but wrote no SVG (is the symbol or footprint name correct?)"
        );
    }
    publish_verified_files(&files, output_dir, "library SVG").await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn err_field(result: Result<Vec<String>, CallToolResult>) -> String {
        let error = result.expect_err("expected a refusal");
        serde_json::to_string(&error).unwrap()
    }

    #[test]
    fn variants_accept_one_name_or_many_and_repeat_the_flag() {
        assert_eq!(
            variants_from(&json!({ "variant": "Lite" })).unwrap(),
            vec!["Lite"]
        );
        let options = common_options_from(&json!({
            "variant": ["Lite", "Pro"],
            "variables": [{ "name": "REV", "value": "B" }]
        }))
        .unwrap();
        assert_eq!(
            options.variant_flags(),
            vec!["--variant", "Lite", "--variant", "Pro"]
        );
        assert_eq!(options.define_var_flags(), vec!["--define-var", "REV=B"]);
    }

    #[test]
    fn a_value_that_would_parse_as_an_option_is_refused() {
        assert!(variants_from(&json!({ "variant": "--output" })).is_err());
        assert!(variants_from(&json!({ "variant": [3] })).is_err());
        let vars = |value: Value| define_vars_from(&json!({ "variables": value }));
        assert!(vars(json!([{ "name": "A=B", "value": "x" }])).is_err());
        assert!(vars(json!([{ "name": "A", "value": 3 }])).is_err());
        assert!(vars(json!([{ "name": "A" }])).is_err());
        assert!(vars(json!("A=B")).is_err());
        assert!(vars(json!({ "A": "B" })).is_err());
        assert!(vars(json!([
            { "name": "A", "value": "1" },
            { "name": "A", "value": "2" }
        ]))
        .is_err());
        assert!(text(&json!({ "theme": "-x" }), "theme").is_err());
    }

    #[test]
    fn malformed_booleans_are_errors_not_defaults() {
        let refusal = err_field(gerber_flags_from(&json!({ "check_zones": "yes" })));
        assert!(refusal.contains("check_zones"), "{refusal}");
    }

    #[test]
    fn gerber_flags_map_one_to_one() {
        let flags = gerber_flags_from(&json!({
            "use_board_plot_settings": true,
            "subtract_soldermask": true,
            "use_drill_file_origin": true,
            "check_zones": true,
            "disable_x2": true,
            "precision": 5,
            "variant": "Lite"
        }))
        .unwrap();
        assert_eq!(
            flags,
            vec![
                "--board-plot-params",
                "--subtract-soldermask",
                "--use-drill-file-origin",
                "--check-zones",
                "--no-x2",
                "--precision",
                "5",
                "--variant",
                "Lite"
            ]
        );
        assert!(gerber_flags_from(&json!({})).unwrap().is_empty());
        assert!(gerber_flags_from(&json!({ "precision": 4 })).is_err());
        assert!(gerber_flags_from(&json!({ "precision": 5.5 })).is_err());
        assert_eq!(
            gerber_flags_from(&json!({ "precision": 6.0 })).unwrap(),
            vec!["--precision", "6"]
        );
    }

    #[test]
    fn position_filters_are_refused_for_the_gerber_format() {
        let csv = position_flags_from(
            &json!({ "smd_only": true, "exclude_through_hole": true, "bottom_negate_x": true }),
            "csv",
        )
        .unwrap();
        assert_eq!(
            csv,
            vec!["--smd-only", "--exclude-fp-th", "--bottom-negate-x"]
        );
        assert!(position_flags_from(&json!({ "smd_only": true }), "gerber").is_err());
        assert!(position_flags_from(&json!({ "smd_only": false }), "gerber")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn bom_flags_carry_presets_sorting_and_delimiters() {
        let flags = bom_flags_from(&json!({
            "preset": "Grouped By Value",
            "sort_field": "Value",
            "filter": "TP*",
            "field_delimiter": ";",
            "variant": ["Lite"]
        }))
        .unwrap();
        assert_eq!(
            flags,
            vec![
                "--preset",
                "Grouped By Value",
                "--sort-field",
                "Value",
                "--filter",
                "TP*",
                "--field-delimiter=;",
                "--variant",
                "Lite"
            ]
        );
    }

    #[test]
    fn vrml_refuses_the_solid_model_options_instead_of_dropping_them() {
        let step = model_flags_from(
            &json!({
                "board_only": true,
                "include_tracks": true,
                "include_zones": true,
                "component_filter": "U*,J1",
                "origin": "drill",
                "exclude_dnp": true
            }),
            "step",
        )
        .unwrap();
        assert_eq!(
            step,
            vec![
                "--no-unspecified",
                "--no-dnp",
                "--board-only",
                "--include-tracks",
                "--include-zones",
                "--component-filter",
                "U*,J1",
                "--drill-origin"
            ]
        );
        assert!(model_flags_from(&json!({ "board_only": true }), "vrml").is_err());
        assert!(model_flags_from(&json!({ "origin": "grid" }), "vrml").is_err());
        assert!(model_flags_from(&json!({ "vrml_units": "mm" }), "step").is_err());
        assert_eq!(
            model_flags_from(
                &json!({ "vrml_units": "mm", "include_unspecified": true }),
                "vrml"
            )
            .unwrap(),
            vec!["--units", "mm"]
        );
    }

    #[test]
    fn delimiters_are_bound_to_their_flag_and_may_be_a_dash_or_empty() {
        assert_eq!(
            bom_flags_from(&json!({ "ref_delimiter": "-", "string_delimiter": "" })).unwrap(),
            vec!["--string-delimiter=", "--ref-delimiter=-"]
        );
        assert!(bom_flags_from(&json!({ "field_delimiter": "" })).is_err());
        assert!(bom_flags_from(&json!({ "field_delimiter": "a\nb" })).is_err());
        assert!(bom_flags_from(&json!({ "field_delimiter": 3 })).is_err());
    }

    #[test]
    fn a_drawing_sheet_must_exist_and_is_made_absolute() {
        let missing = schematic_plot_flags_from(&json!({ "drawing_sheet": "no/such.kicad_wks" }));
        assert!(missing.is_err());
        let dir = tempfile::tempdir().unwrap();
        let sheet = dir.path().join("sheet.kicad_wks");
        std::fs::write(&sheet, "(kicad_wks)").unwrap();
        let flags = pcb_plot_flags_from(
            &json!({ "drawing_sheet": sheet.to_string_lossy() }),
            PcbPlot::Pdf,
        )
        .unwrap();
        assert_eq!(flags[0], "--drawing-sheet");
        assert!(std::path::Path::new(&flags[1]).is_absolute());
    }

    #[test]
    fn user_origin_and_origin_must_agree() {
        for origin in ["grid", "drill"] {
            assert!(
                model_flags_from(&json!({ "origin": origin, "user_origin": "1x1mm" }), "step")
                    .is_err(),
                "{origin} silently dropped user_origin"
            );
        }
        assert!(model_flags_from(&json!({ "origin": "user" }), "step").is_err());
        assert!(model_flags_from(&json!({ "user_origin": "1x1mm" }), "step").is_err());
        let flags = model_flags_from(
            &json!({ "origin": "user", "user_origin": "25.4x25.4mm" }),
            "step",
        )
        .unwrap();
        assert!(flags.ends_with(&["--user-origin".to_string(), "25.4x25.4mm".to_string()]));
    }

    #[test]
    fn every_advertised_3d_format_has_a_subcommand() {
        for format in MODEL_FORMATS {
            assert!(model_subcommand(format).is_some(), "{format}");
        }
        assert_eq!(model_subcommand("WRL"), Some("vrml"));
        assert_eq!(model_subcommand("gltf"), Some("glb"));
        assert_eq!(model_subcommand("obj"), None);
    }

    #[test]
    fn model_args_place_flags_before_the_board() {
        let args = model_args(
            "step",
            "/out/b.step",
            &["--board-only".to_string()],
            "/tmp/b.kicad_pcb",
        );
        assert_eq!(
            args,
            vec![
                "pcb",
                "export",
                "step",
                "--output",
                "/out/b.step",
                "--force",
                "--board-only",
                "/tmp/b.kicad_pcb"
            ]
        );
    }

    #[test]
    fn render_camera_vectors_are_separate_arguments() {
        let flags = render_flags_from(&json!({
            "side": "bottom",
            "rotate": [-45, 0, 45],
            "zoom": 1.5,
            "perspective": true,
            "quality": "high",
            "background": "opaque"
        }))
        .unwrap();
        assert_eq!(
            flags,
            vec![
                "--side",
                "bottom",
                "--quality",
                "high",
                "--background",
                "opaque",
                "--perspective",
                "--zoom",
                "1.5",
                "--rotate",
                "-45,0,45"
            ]
        );
        assert!(render_flags_from(&json!({ "side": "under" })).is_err());
        assert!(render_flags_from(&json!({ "rotate": [1, 2] })).is_err());
        assert!(render_flags_from(&json!({ "zoom": 0 })).is_err());
    }

    #[test]
    fn drill_defaults_keep_plated_and_non_plated_holes_apart() {
        assert_eq!(
            drill_flags_from(&json!({})).unwrap(),
            vec!["--format", "excellon", "--excellon-separate-th"]
        );
        assert_eq!(
            drill_flags_from(&json!({ "separate_plated": false })).unwrap(),
            vec!["--format", "excellon"]
        );
    }

    #[test]
    fn drill_excellon_only_options_are_refused_for_gerber_drill() {
        assert_eq!(
            drill_flags_from(&json!({
                "format": "gerber",
                "origin": "plot",
                "generate_map": true,
                "map_format": "svg"
            }))
            .unwrap(),
            vec![
                "--format",
                "gerber",
                "--drill-origin",
                "plot",
                "--generate-map",
                "--map-format",
                "svg"
            ]
        );
        assert!(drill_flags_from(&json!({ "format": "gerber", "units": "in" })).is_err());
        assert!(drill_flags_from(&json!({ "format": "gerber", "mirror_y": true })).is_err());
        assert!(drill_flags_from(&json!({ "map_format": "svg" })).is_err());
    }

    #[test]
    fn drill_report_path_is_requested_only_when_asked() {
        let with = drill_args("/out/", &[], Some("/out/r.rpt"), "/b.kicad_pcb");
        assert!(with.contains(&"--generate-report".to_string()));
        assert_eq!(with.last().unwrap(), "/b.kicad_pcb");
        let without = drill_args("/out/", &[], None, "/b.kicad_pcb");
        assert!(!without.contains(&"--generate-report".to_string()));
    }

    #[test]
    fn stats_always_ask_for_json() {
        let args = stats_args(
            "/tmp/s.json",
            &stats_flags_from(&json!({ "subtract_holes_from_board": true })).unwrap(),
            "/b.kicad_pcb",
        );
        assert_eq!(
            args,
            vec![
                "pcb",
                "export",
                "stats",
                "--format",
                "json",
                "--output",
                "/tmp/s.json",
                "--subtract-holes-from-board",
                "/b.kicad_pcb"
            ]
        );
    }

    #[test]
    fn import_and_jobset_argument_order() {
        assert_eq!(
            import_args("/o.kicad_pcb", "eagle", "/r.json", "/in.brd"),
            vec![
                "pcb",
                "import",
                "--output",
                "/o.kicad_pcb",
                "--format",
                "eagle",
                "--report-format",
                "json",
                "--report-file",
                "/r.json",
                "/in.brd"
            ]
        );
        assert_eq!(
            jobset_args("/j.kicad_jobset", Some("abc"), true, "/p.kicad_pro"),
            vec![
                "jobset",
                "run",
                "--file",
                "/j.kicad_jobset",
                "--stop-on-error",
                "--output",
                "abc",
                "/p.kicad_pro"
            ]
        );
    }

    #[test]
    fn jobset_log_is_decoloured_and_summarised() {
        let raw = "| Running job 1: stats\n\u{1b}[32;1mJob successful\u{1b}[0m\n\n\u{1b}[33;1m1 jobs succeeded, 0 job failed\u{1b}[0m\n";
        let log = strip_ansi(raw);
        assert!(!log.contains('\u{1b}'));
        assert!(log.contains("Job successful"));
        assert_eq!(jobset_summary(&log), Some((1, 0)));
        assert_eq!(
            jobset_summary("0 jobs succeeded, 1 job failed"),
            Some((0, 1))
        );
        // No closing line: kicad-cli ran nothing, which is not a success.
        assert_eq!(jobset_summary(""), None);
        assert_eq!(jobset_summary("| Running jobs for destination x"), None);
    }

    #[test]
    fn library_svg_flags() {
        assert_eq!(
            symbol_svg_flags_from(&json!({ "symbol": "LM358", "include_hidden_pins": true }))
                .unwrap(),
            vec!["--symbol", "LM358", "--include-hidden-pins"]
        );
        assert_eq!(
            footprint_svg_flags_from(&json!({
                "footprint": "R_0603_1608Metric",
                "layers": ["F.Cu", "F.SilkS"]
            }))
            .unwrap(),
            vec![
                "--footprint",
                "R_0603_1608Metric",
                "--layers",
                "F.Cu,F.SilkS"
            ]
        );
    }

    #[test]
    fn plot_flags_differ_between_pdf_and_svg() {
        let pdf = pcb_plot_flags_from(
            &json!({ "mirror": true, "include_border_title": true }),
            PcbPlot::Pdf,
        )
        .unwrap();
        assert_eq!(pdf, vec!["--mirror", "--include-border-title"]);
        let svg = pcb_plot_flags_from(
            &json!({ "negative": true, "fit_page_to_board": true, "exclude_drawing_sheet": true }),
            PcbPlot::Svg,
        )
        .unwrap();
        assert_eq!(
            svg,
            vec![
                "--negative",
                "--fit-page-to-board",
                "--exclude-drawing-sheet"
            ]
        );
    }

    #[test]
    fn schematic_plot_flags_map_one_to_one() {
        let flags = schematic_plot_export_flags_from(
            &json!({
                "black_and_white": true, "theme": "classic", "default_font": "KiCad Font",
                "exclude_drawing_sheet": true, "draw_hop_over": true,
                "no_background_color": true, "all_sheets": false,
                "variables": [{ "name": "REV", "value": "B" }], "variant": "Lite"
            }),
            "ps",
        )
        .unwrap();
        assert_eq!(
            flags,
            vec![
                "--black-and-white",
                "--theme",
                "classic",
                "--default-font",
                "KiCad Font",
                "--exclude-drawing-sheet",
                "--draw-hop-over",
                "--no-background-color",
                "--pages",
                "1",
                "--define-var",
                "REV=B",
                "--variant",
                "Lite"
            ]
        );
        assert!(schematic_plot_export_flags_from(&json!({}), "dxf")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn schematic_plot_refuses_what_its_format_cannot_do() {
        let refusal = err_field(schematic_plot_export_flags_from(
            &json!({ "no_background_color": true }),
            "dxf",
        ));
        assert!(refusal.contains("no_background_color"), "{refusal}");
        let refusal = err_field(schematic_plot_export_flags_from(
            &json!({ "all_sheets": "no" }),
            "ps",
        ));
        assert!(refusal.contains("all_sheets"), "{refusal}");
        assert!(
            schematic_plot_export_flags_from(&json!({ "all_sheets": true }), "ps")
                .unwrap()
                .is_empty()
        );
        assert!(!SCHEMATIC_PLOT_FORMATS.contains(&"hpgl"));
    }

    #[test]
    fn schematic_plot_completeness_follows_each_format() {
        let dxf = b"  0\nSECTION\n  2\nHEADER\n  0\nENDSEC\n  0\nEOF\n";
        assert!(schematic_plot_is_complete("dxf", dxf));
        assert!(!schematic_plot_is_complete(
            "dxf",
            b"  0\nSECTION\n  2\nHEADER\n"
        ));
        assert!(!schematic_plot_is_complete("ps", dxf));
        let ps = b"%!PS-Adobe-3.0\n%%Pages: 1\nshowpage\n%%EOF\n";
        assert!(schematic_plot_is_complete("ps", ps));
        assert!(!schematic_plot_is_complete(
            "ps",
            b"%!PS-Adobe-3.0\nshowpage\n"
        ));
        assert!(!schematic_plot_is_complete("dxf", ps));
    }
}
