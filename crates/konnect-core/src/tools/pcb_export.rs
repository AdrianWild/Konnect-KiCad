//! `pcb_export` toolset — Gerber, PDF, SVG, 3D, BOM, netlist, position file, DRC,
//! zone refill, and DXF/GenCAD/IPC-2581/ODB++ interchange formats.
//!
//! Most operations delegate to `kicad-cli` via the `cli` module. `refill_zones`
//! and revision-bound Specctra export use the KiCad IPC API.

use crate::mcp::error::ToolErrorKind;
use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::{get_path, require_array, with_ipc, ToolContext, ToolDef};
use anyhow::Context;
use serde_json::json;
use std::path::{Path, PathBuf};
use tokio::task;

use super::cli;
use super::cli_ext;

// ─── Severity filter helpers ──────────────────────────────────────────────────

fn severity_rank(s: &str) -> u8 {
    match s {
        "error" => 2,
        "warning" => 1,
        _ => 0,
    }
}

fn invalid_export_argument(field: &str, reason: impl Into<String>) -> CallToolResult {
    let reason = reason.into();
    CallToolResult::error_kind(
        crate::mcp::error::ToolErrorKind::InvalidArgument {
            field: field.to_string(),
            reason: reason.clone(),
        },
        format!("Argument '{field}' is invalid: {reason}"),
    )
}

pub(crate) fn optional_string_array(
    args: &serde_json::Value,
    field: &str,
) -> Result<Vec<String>, CallToolResult> {
    let Some(value) = args.get(field) else {
        return Ok(Vec::new());
    };
    let Some(values) = value.as_array() else {
        return Err(invalid_export_argument(field, "must be an array"));
    };
    values
        .iter()
        .enumerate()
        .map(|(index, value)| {
            value.as_str().map(String::from).ok_or_else(|| {
                invalid_export_argument(&format!("{field}[{index}]"), "must be a layer name string")
            })
        })
        .collect()
}

/// Default Gerber selection for a fabrication package: every enabled copper
/// layer plus solder mask, silkscreen, and the board outline. It deliberately
/// excludes drawings, comments, adhesive, courtyard, fab, and margin layers.
pub(crate) fn standard_gerber_layers(board_source: &str) -> anyhow::Result<Vec<String>> {
    let board = konnect_sexp::parser::parse_sexp(board_source)?;
    let layers = konnect_sexp::layers::layers(&board)
        .into_iter()
        .filter(|layer| {
            layer.is_copper()
                || matches!(
                    layer.name.as_str(),
                    "F.Mask" | "B.Mask" | "F.SilkS" | "B.SilkS" | "Edge.Cuts"
                )
        })
        .map(|layer| layer.name)
        .collect::<Vec<_>>();
    if layers.is_empty() {
        anyhow::bail!("board declares no standard fabrication layers");
    }
    Ok(layers)
}

pub(crate) fn validate_position_values(
    format: &str,
    side: &str,
    units: &str,
) -> Result<(), (&'static str, String)> {
    if !matches!(format, "csv" | "gerber") {
        return Err((
            "format",
            format!("must be 'csv' or 'gerber', got '{format}'"),
        ));
    }
    if !matches!(side, "front" | "back" | "both") {
        return Err((
            "side",
            format!("must be 'front', 'back', or 'both', got '{side}'"),
        ));
    }
    if !matches!(units, "mm" | "in") {
        return Err(("units", format!("must be 'mm' or 'in', got '{units}'")));
    }
    if format == "gerber" && side == "both" {
        return Err((
            "side",
            "Gerber position output supports only 'front' or 'back'".to_string(),
        ));
    }
    Ok(())
}

// ─── Tool definitions ─────────────────────────────────────────────────────────

pub fn tools() -> Vec<ToolDef> {
    vec![
        tool!(
            "export_gerber",
            "Export Gerber production files using kicad-cli. By default Konnect selects all \
             enabled copper layers, masks, silkscreens, and Edge.Cuts while excluding \
             documentation-only layers.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                    "output_dir": { "type": "string", "description": "Directory to write Gerber files into" },
                    "layers": {
                        "type": "array",
                        "description": "Exact layer names to export. Omit or pass an empty array to auto-select enabled copper, F/B.Mask, F/B.SilkS, and Edge.Cuts.",
                        "items": { "type": "string" }
                    },
                    "drill_file": { "type": "boolean", "description": "Also generate Excellon drill files (separate PTH/NPTH). Use `export_drill` for drill maps, reports, Gerber-format drill or other drill options.", "default": true },
                    "use_board_plot_settings": { "type": "boolean", "default": false, "description": "Use the Gerber plot settings stored in the board file (File → Plot) instead of kicad-cli defaults." },
                    "subtract_soldermask": { "type": "boolean", "default": false, "description": "Subtract solder-mask openings from the silkscreen layers." },
                    "use_drill_file_origin": { "type": "boolean", "default": false, "description": "Use the drill/place file origin as the coordinate origin." },
                    "check_zones": { "type": "boolean", "default": false, "description": "Check zone fills and refill them if out of date before plotting (in the export only; the board file is not saved)." },
                    "disable_x2": { "type": "boolean", "default": false, "description": "Write plain RS-274X without Gerber X2 attributes." },
                    "exclude_refdes": { "type": "boolean", "default": false, "description": "Leave reference designator text out of the plots." },
                    "exclude_value": { "type": "boolean", "default": false, "description": "Leave footprint value text out of the plots." },
                    "precision": { "type": "integer", "enum": [5, 6], "description": "Gerber coordinate precision (decimal digits). KiCad default: 6." },
                    "variant": cli_ext::variant_schema(),
                    "variables": cli_ext::variables_schema()
                },
                "required": ["board", "output_dir"]
            }),
            |args, ctx| async move { handle_export_gerber(args, ctx).await }
        ),
        tool!(
            "export_pdf",
            "Export the PCB layout to a PDF file using kicad-cli.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                    "output": { "type": "string", "description": "Output PDF file path" },
                    "layers": {
                        "type": "array",
                        "description": "Layer names to include (empty = all visible layers)",
                        "items": { "type": "string" }
                    },
                    "black_and_white": { "type": "boolean", "description": "Render in black and white", "default": false },
                    "mirror": { "type": "boolean", "default": false, "description": "Mirror the plot (useful for viewing bottom layers)." },
                    "negative": { "type": "boolean", "default": false, "description": "Plot as a negative." },
                    "theme": { "type": "string", "description": "Colour theme name. Default: the PCB editor's theme." },
                    "check_zones": { "type": "boolean", "default": false, "description": "Check zone fills and refill them if out of date before plotting." },
                    "subtract_soldermask": { "type": "boolean", "default": false, "description": "Subtract solder-mask openings from silkscreen." },
                    "drawing_sheet": { "type": "string", "description": "Path to a .kicad_wks drawing sheet that overrides the project's." },
                    "include_border_title": { "type": "boolean", "default": false, "description": "Include the page border and title block." },
                    "variant": cli_ext::variant_schema(),
                    "variables": cli_ext::variables_schema()
                },
                "required": ["board", "output"]
            }),
            |args, ctx| async move { handle_export_pdf(args, ctx).await }
        ),
        tool!(
            "export_svg",
            "Export the PCB layout to an SVG file using kicad-cli.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                    "output": { "type": "string", "description": "Output SVG file path" },
                    "layers": {
                        "type": "array",
                        "description": "Layer names to include (empty = all visible layers)",
                        "items": { "type": "string" }
                    },
                    "black_and_white": { "type": "boolean", "description": "Render in black and white", "default": false },
                    "mirror": { "type": "boolean", "default": false, "description": "Mirror the plot (useful for viewing bottom layers)." },
                    "negative": { "type": "boolean", "default": false, "description": "Plot as a negative." },
                    "theme": { "type": "string", "description": "Colour theme name. Default: the PCB editor's theme." },
                    "check_zones": { "type": "boolean", "default": false, "description": "Check zone fills and refill them if out of date before plotting." },
                    "subtract_soldermask": { "type": "boolean", "default": false, "description": "Subtract solder-mask openings from silkscreen." },
                    "drawing_sheet": { "type": "string", "description": "Path to a .kicad_wks drawing sheet that overrides the project's." },
                    "fit_page_to_board": { "type": "boolean", "default": false, "description": "Shrink the page to the board's bounding box." },
                    "exclude_drawing_sheet": { "type": "boolean", "default": false, "description": "Leave out the drawing sheet (border and title block)." },
                    "variant": cli_ext::variant_schema(),
                    "variables": cli_ext::variables_schema()
                },
                "required": ["board", "output"]
            }),
            |args, ctx| async move { handle_export_svg(args, ctx).await }
        ),
        tool!(
            "export_3d",
            "Export the PCB as a 3D model using kicad-cli: STEP, STEPZ, VRML, GLB (binary glTF), \
             BREP, STL, PLY, U3D, XAO or 3D PDF. Every format except VRML can also export copper, \
             silkscreen and solder mask, filter components or nets, and omit the board body. The \
             model is reported only after kicad-cli wrote a non-empty file in this call; an \
             existing file at `output` is replaced.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                    "output": { "type": "string", "description": "Output file path, e.g. board.step, board.glb, board.stl, board.wrl, board.pdf" },
                    "format": {
                        "type": "string",
                        "enum": ["step", "stpz", "vrml", "glb", "brep", "stl", "ply", "u3d", "xao", "3dpdf", "stp", "wrl", "gltf", "pdf3d"],
                        "description": "Export format: step, stpz, vrml, glb (binary glTF), brep, stl, ply, u3d, xao or 3dpdf. 'stp', 'wrl', 'gltf' and 'pdf3d' remain accepted as aliases of step, vrml, glb and 3dpdf.",
                        "default": "step"
                    },
                    "include_unspecified": {
                        "type": "boolean",
                        "description": "Include footprints with unspecified 3D models",
                        "default": false
                    },
                    "exclude_dnp": { "type": "boolean", "default": false, "description": "Leave out models of Do-Not-Populate footprints." },
                    "board_only": { "type": "boolean", "default": false, "description": "Export the bare board with no components. Not VRML." },
                    "no_board_body": { "type": "boolean", "default": false, "description": "Leave out the board body (e.g. copper-only export). Not VRML." },
                    "component_filter": { "type": "string", "description": "Only include component models whose reference matches this comma-separated list; wildcards allowed, e.g. 'U*,J1'. Not VRML." },
                    "net_filter": { "type": "string", "description": "Only include copper belonging to nets matching this wildcard, e.g. 'GND'. Not VRML." },
                    "include_tracks": { "type": "boolean", "default": false, "description": "Export tracks and vias as geometry. Not VRML." },
                    "include_pads": { "type": "boolean", "default": false, "description": "Export pads as geometry. Not VRML." },
                    "include_zones": { "type": "boolean", "default": false, "description": "Export filled zones as geometry. Not VRML." },
                    "include_inner_copper": { "type": "boolean", "default": false, "description": "Also export copper on inner layers. Not VRML." },
                    "include_silkscreen": { "type": "boolean", "default": false, "description": "Export silkscreen graphics as flat faces. Not VRML." },
                    "include_soldermask": { "type": "boolean", "default": false, "description": "Export solder-mask layers as flat faces. Not VRML." },
                    "fuse_shapes": { "type": "boolean", "default": false, "description": "Fuse overlapping copper geometry together (slow on dense boards). Not VRML." },
                    "fill_all_vias": { "type": "boolean", "default": false, "description": "Do not cut via holes in copper layers. Not VRML." },
                    "cut_vias_in_body": { "type": "boolean", "default": false, "description": "Cut via holes in the board body even when copper is not exported. Not VRML." },
                    "substitute_models": { "type": "boolean", "default": false, "description": "Use a STEP/IGS model of the same name in place of a VRML footprint model. Not VRML." },
                    "origin": { "type": "string", "enum": ["default", "grid", "drill", "user"], "default": "default", "description": "Model origin: KiCad's default, the board's grid origin, its drill/place origin, or `user_origin`. VRML supports only 'default' and 'user'." },
                    "user_origin": { "type": "string", "description": "Origin for origin: 'user', e.g. '25.4x25.4mm' or '1x1in'." },
                    "vrml_units": { "type": "string", "enum": ["mm", "m", "in", "tenths"], "description": "VRML only: output units. KiCad default: in." },
                    "variant": cli_ext::variant_schema(),
                    "variables": cli_ext::variables_schema()
                },
                "required": ["board", "output"]
            }),
            |args, ctx| async move { handle_export_3d(args, ctx).await }
        ),
        tool!(
            "export_bom",
            "Generate a Bill of Materials (BOM) CSV from the schematic's component data.",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string", "description": "Path to .kicad_sch file (BOM uses schematic data)" },
                    "output": { "type": "string", "description": "Output CSV file path" },
                    "format": {
                        "type": "string",
                        "enum": ["csv"],
                        "description": "BOM format. KiCad 10's schematic BOM export is CSV.",
                        "default": "csv"
                    },
                    "fields": {
                        "type": "string",
                        "description": "Ordered, comma-separated columns to export, e.g. 'Reference,Value,Footprint,MPN,${QUANTITY}'. Any schematic field name works — this is how MPN/LCSC columns reach the fab. Omit for KiCAD's default Reference,Value,Footprint,QUANTITY,DNP."
                    },
                    "labels": {
                        "type": "string",
                        "description": "Ordered, comma-separated column headings matching 'fields'. Omit to label each column with its field name."
                    },
                    "group_by": {
                        "type": "string",
                        "description": "Comma-separated fields whose matching references collapse into one row, e.g. 'Value,Footprint'. Omit for one row per symbol."
                    },
                    "exclude_dnp": {
                        "type": "boolean",
                        "description": "Exclude 'Do Not Place' components",
                        "default": true
                    },
                    "preset": { "type": "string", "description": "Named BOM preset stored in the schematic, e.g. 'Grouped By Value'." },
                    "format_preset": { "type": "string", "description": "Named BOM format preset stored in the schematic, e.g. 'CSV'." },
                    "sort_field": { "type": "string", "description": "Field to sort rows by, ascending. KiCad default: Reference. (Descending order is not offered: kicad-cli 10.0.7 aborts on its --sort-asc option.)" },
                    "filter": { "type": "string", "description": "Filter string that removes matching output lines." },
                    "field_delimiter": { "type": "string", "description": "Separator between columns. KiCad default: ','." },
                    "string_delimiter": { "type": "string", "description": "Character that surrounds each field. KiCad default: '\"'." },
                    "ref_delimiter": { "type": "string", "description": "Separator between individual references in a grouped row. KiCad default: ','." },
                    "variant": cli_ext::variant_schema()
                },
                "required": ["schematic", "output"]
            }),
            |args, ctx| async move { handle_export_bom(args, ctx).await }
        ),
        tool!(
            "export_netlist",
            "Export the PCB netlist to a file in KiCAD or IPC-D-356 format.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file (or .kicad_sch for schematic netlist)" },
                    "output": { "type": "string", "description": "Output netlist file path" },
                    "format": {
                        "type": "string",
                        "description": "Netlist format: 'kicad' or 'ipc' (IPC-D-356)",
                        "default": "kicad"
                    }
                },
                "required": ["board", "output"]
            }),
            |args, ctx| async move { handle_export_netlist(args, ctx).await }
        ),
        tool!(
            "export_specctra_dsn",
            "Export a deterministic Specctra DSN routing job from the exact live KiCad PCB \
             editor revision. Requires the named board to be open with IPC enabled. On KiCad 10, \
             an enabled authenticated ActionPlugin bridge supplies KiCad's native DSN while the \
             IPC snapshot and reverse manifest remain authoritative; otherwise the Rust exporter \
             is used. The first \
             supported profile is deliberately narrow: two copper layers, front-side SMD or \
             through-hole footprints, circle/rectangle pads, one straight-line closed outline, \
             and no existing tracks, vias, or zones. Konnect refuses unsupported geometry or \
             custom DRC rules, or incomplete effective routing rules instead of approximating \
             them, and writes a \
             revision-bound reverse manifest beside the DSN for later SES import.",
            json!({
                "type": "object",
                "properties": {
                    "board": {
                        "type": "string",
                        "description": "Path to the .kicad_pcb file currently open in KiCad PCB Editor"
                    },
                    "output": {
                        "type": "string",
                        "description": "New .dsn file path. Existing files are never replaced."
                    },
                    "manifest_output_path": {
                        "type": "string",
                        "description": "Optional new reverse-manifest JSON path. Defaults to <output>.konnect.json. Existing files are never replaced."
                    },
                    "native_bridge_mode": {
                        "type": "string",
                        "enum": ["prefer", "require", "disable"],
                        "default": "disable",
                        "description": "KiCad 10 native-export policy. Rust-only 'disable' is the default; 'prefer' explicitly opts into the enabled authenticated ActionPlugin bridge with the Rust exporter as fallback; 'require' refuses fallback."
                    }
                },
                "required": ["board", "output"]
            }),
            |args, ctx| async move { handle_export_specctra_dsn(args, ctx).await }
        ),
        tool!(
            "export_position_file",
            "Generate a component placement (pick-and-place) position file for SMT assembly. \
             KiCad automatically omits footprints marked exclude_from_pos_files.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                    "output": { "type": "string", "description": "Output position file path" },
                    "format": {
                        "type": "string",
                        "description": "File format: 'csv' (default) or 'gerber'",
                        "enum": ["csv", "gerber"],
                        "default": "csv"
                    },
                    "side": {
                        "type": "string",
                        "description": "Board side: 'front', 'back', or 'both'",
                        "enum": ["front", "back", "both"],
                        "default": "both"
                    },
                    "units": {
                        "type": "string",
                        "description": "Coordinate units for CSV: 'mm' (default) or 'in'. Gerber position output has format-defined units.",
                        "enum": ["mm", "in"],
                        "default": "mm"
                    },
                    "exclude_dnp": { "type": "boolean", "default": false, "description": "Leave out footprints flagged Do-Not-Populate." },
                    "smd_only": { "type": "boolean", "default": false, "description": "CSV only: include only SMD footprints." },
                    "exclude_through_hole": { "type": "boolean", "default": false, "description": "CSV only: leave out every footprint that has a through-hole pad." },
                    "bottom_negate_x": { "type": "boolean", "default": false, "description": "CSV only: write negative X coordinates for bottom-side footprints." },
                    "use_drill_file_origin": { "type": "boolean", "default": false, "description": "CSV only: measure from the drill/place file origin instead of the page origin." },
                    "variant": cli_ext::variant_schema()
                },
                "required": ["board", "output"]
            }),
            |args, ctx| async move { handle_export_position_file(args, ctx).await }
        ),
        tool!(
            "export_dxf",
            "Export the PCB to DXF using kicad-cli, one file per requested layer. \
             Useful for mechanical CAD interchange (enclosures, panelization, laser cutting).",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                    "output_dir": { "type": "string", "description": "Directory to write DXF files into (one per layer)" },
                    "layers": {
                        "type": "array",
                        "description": "Layer names to export, e.g. ['Edge.Cuts', 'F.Cu']",
                        "items": { "type": "string" }
                    }
                },
                "required": ["board", "output_dir", "layers"]
            }),
            |args, ctx| async move { handle_export_dxf(args, ctx).await }
        ),
        tool!(
            "export_gencad",
            "Export the PCB in GenCAD format using kicad-cli. GenCAD is accepted by some \
             CAM and test-fixture tooling as an alternative to a raw Gerber bundle.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                    "output": { "type": "string", "description": "Output .cad file path" }
                },
                "required": ["board", "output"]
            }),
            |args, ctx| async move { handle_export_gencad(args, ctx).await }
        ),
        tool!(
            "export_ipc2581",
            "Export the PCB in IPC-2581 format using kicad-cli. IPC-2581 is a unified \
             fabrication/assembly/test data format accepted by many contract manufacturers \
             as an alternative to a Gerber + drill + BOM + pick-and-place bundle.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                    "output": { "type": "string", "description": "Output file path (.xml)" },
                    "units": { "type": "string", "description": "Output units: 'mm' (default) or 'in'", "default": "mm" },
                    "compress": { "type": "boolean", "description": "Compress the output into a zip archive", "default": false }
                },
                "required": ["board", "output"]
            }),
            |args, ctx| async move { handle_export_ipc2581(args, ctx).await }
        ),
        tool!(
            "export_odb",
            "Export the PCB in ODB++ format using kicad-cli. ODB++ is a unified fabrication \
             data format accepted by many fab houses as an alternative to a Gerber + drill bundle.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                    "output": { "type": "string", "description": "Output file path" },
                    "units": { "type": "string", "description": "Output units: 'mm' (default) or 'in'", "default": "mm" },
                    "compression": { "type": "string", "description": "Compression mode: 'zip' (default), 'none', or 'tgz'", "default": "zip" }
                },
                "required": ["board", "output"]
            }),
            |args, ctx| async move { handle_export_odb(args, ctx).await }
        ),
        tool!(
            "refill_zones",
            "Refill all copper pour zones on the board. KiCad IPC refills the complete board; per-zone selection is not available. Requires a running KiCad instance with IPC enabled.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" }
                },
                "required": ["board"]
            }),
            |args, ctx| async move { handle_refill_zones(args, ctx).await }
        ),
        tool!(
            "get_drc_violations",
            "Run the Design Rule Check (DRC) on the PCB and return a list of violations. \
             Provided in `pcb_export` because the output is handy to bundle alongside \
             Gerbers when preparing a build package. For interactive / iterative DRC \
             work, prefer `run_drc` (verification toolset) — same kicad-cli check, \
             cleaner summary with error/warning counts.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                    "output": { "type": "string", "description": "Optional path to write DRC report JSON" },
                    "sync_live_board": { "type": "boolean", "default": false, "description": "Bind the requested open board, optionally refill, save and verify its persisted snapshot before CLI DRC. Finish other mutations first." },
                    "refill_zones": { "type": "boolean", "default": false, "description": "Refill before checking: persisted IPC fill with sync_live_board, analysis-only CLI fill otherwise." },
                    "all_track_errors": { "type": "boolean", "default": false, "description": "Report every violation on each track instead of only the first one KiCad finds per track. Slower; use when clearing a routed board." },
                    "severity": {
                        "type": "string",
                        "description": "Minimum severity to include: 'error', 'warning' (default), 'info'",
                        "default": "warning"
                    }
                },
                "required": ["board"]
            }),
            |args, ctx| async move { handle_get_drc_violations(args, ctx).await }
        ),
        tool!(
            "export_drill",
            "Generate drill files with kicad-cli, with the options `export_gerber`'s bundled \
             drill step does not offer: Excellon or Gerber X2 drill format, units, zero format, \
             plot or absolute origin, a drill map (PDF/SVG/DXF/Gerber/PS), a drill report and a \
             tenting file. Plated and non-plated holes go to separate files by default. Returns \
             only files written by this call.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                    "output_dir": { "type": "string", "description": "Directory to write the drill files into" },
                    "format": { "type": "string", "enum": ["excellon", "gerber"], "default": "excellon", "description": "Drill file format." },
                    "origin": { "type": "string", "enum": ["absolute", "plot"], "description": "Coordinate origin: 'absolute' (KiCad default) or 'plot' (the drill/place file origin)." },
                    "separate_plated": { "type": "boolean", "default": true, "description": "Excellon: write PTH and NPTH holes to separate files. A single mixed file marks NPTH tools only in a comment many readers drop." },
                    "units": { "type": "string", "enum": ["mm", "in"], "description": "Excellon only: output units. KiCad default: mm." },
                    "zeros_format": { "type": "string", "enum": ["decimal", "suppressleading", "suppresstrailing", "keep"], "description": "Excellon only: zero format. KiCad default: decimal." },
                    "oval_format": { "type": "string", "enum": ["route", "alternate"], "description": "Excellon only: how oval holes are written. KiCad default: alternate." },
                    "mirror_y": { "type": "boolean", "default": false, "description": "Excellon only: mirror the Y axis." },
                    "minimal_header": { "type": "boolean", "default": false, "description": "Excellon only: write a minimal header." },
                    "generate_map": { "type": "boolean", "default": false, "description": "Also write a drill map." },
                    "map_format": { "type": "string", "enum": ["pdf", "gerberx2", "ps", "dxf", "svg"], "description": "Drill map format; requires generate_map. KiCad default: pdf." },
                    "generate_report": { "type": "boolean", "default": false, "description": "Also write a drill report (<board>-drill-report.rpt) listing tools and hole counts." },
                    "generate_tenting": { "type": "boolean", "default": false, "description": "Also write a file for via tenting." }
                },
                "required": ["board", "output_dir"]
            }),
            |args, ctx| async move { handle_export_drill(args, ctx).await }
        ),
        tool!(
            "get_board_statistics",
            "Return KiCad's own board statistics report for a saved .kicad_pcb, as JSON: board \
             size and area, component and pad counts by type and side, via and drill-hole \
             tables. Runs kicad-cli on the file on disk, so save a live board first.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                    "units": { "type": "string", "enum": ["mm", "in"], "description": "Report units. KiCad default: mm." },
                    "exclude_footprints_without_pads": { "type": "boolean", "default": false, "description": "Leave footprints that have no pads out of the component counts." },
                    "subtract_holes_from_board": { "type": "boolean", "default": false, "description": "Subtract holes from the reported board area." },
                    "subtract_holes_from_copper": { "type": "boolean", "default": false, "description": "Subtract holes from the reported copper areas." }
                },
                "required": ["board"]
            }),
            |args, ctx| async move { handle_get_board_statistics(args, ctx).await }
        ),
        tool!(
            "import_pcb",
            "Convert a board from another EDA tool into a new .kicad_pcb using kicad-cli: PADS, \
             Altium, Eagle, CADSTAR, Fabmaster, P-CAD or SolidWorks PCB. Non-destructive: an \
             existing `output` is refused, never replaced. Returns kicad-cli's import report \
             (layer mapping, warnings) when it wrote one. Only the board is converted; there is \
             no schematic import in kicad-cli.",
            json!({
                "type": "object",
                "properties": {
                    "input": { "type": "string", "description": "Path to the foreign board file (e.g. .brd, .PcbDoc, .asc, .cpa)" },
                    "output": { "type": "string", "description": "New .kicad_pcb path to create. Must not exist." },
                    "format": { "type": "string", "enum": ["auto", "pads", "altium", "eagle", "cadstar", "fabmaster", "pcad", "solidworks"], "default": "auto", "description": "Input format hint. 'auto' lets KiCad detect it." }
                },
                "required": ["input", "output"]
            }),
            |args, ctx| async move { handle_import_pcb(args, ctx).await }
        ),
        tool!(
            "upgrade_file_format",
            "Re-save a KiCad file in the current file format with kicad-cli, the way KiCad \
             does when it saves a file from an older version: a schematic (.kicad_sch), a \
             board (.kicad_pcb), a symbol library (.kicad_sym) or a footprint library \
             (.pretty directory). The file is rewritten in place, so a board that KiCad \
             holds open is refused. Reports the format version before and after. With \
             `force`, the file is re-saved even when it is already current — which also \
             normalises a hand- or tool-edited file to KiCad's own layout.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to a .kicad_sch, .kicad_pcb or .kicad_sym file, or a .pretty directory" },
                    "force": { "type": "boolean", "default": false, "description": "Re-save even if the file is already in the current format" }
                },
                "required": ["path"]
            }),
            |args, ctx| async move { handle_upgrade_file_format(args, ctx).await }
        ),
        tool!(
            "run_jobset",
            "Run a KiCad jobset (.kicad_jobset) against a project with kicad-cli: the saved, \
             repeatable batch of plots, exports and checks defined in KiCad's Jobsets editor. \
             Outputs are written where the jobset says; a relative output path is resolved against \
             the project directory. Returns kicad-cli's per-job log; a failed \
             job is an error carrying that log. Konnect does not author jobsets.",
            json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Path to the .kicad_pro project the jobset runs against" },
                    "jobset": { "type": "string", "description": "Path to the .kicad_jobset file" },
                    "output_id": { "type": "string", "description": "Run only this jobset output (destination) id. Omit to run every output the jobset defines." },
                    "stop_on_error": { "type": "boolean", "default": false, "description": "Stop at the first failed job instead of running the rest." }
                },
                "required": ["project", "jobset"]
            }),
            |args, ctx| async move { handle_run_jobset(args, ctx).await }
        ),
    ]
}

// ─── Handlers ─────────────────────────────────────────────────────────────────

async fn handle_export_gerber(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let output_dir = get_path(args, "output_dir")?;
    let drill = args["drill_file"].as_bool().unwrap_or(true);

    let requested_layers = match optional_string_array(args, "layers") {
        Ok(layers) => layers,
        Err(error) => return Ok(error),
    };
    let layers = if requested_layers.is_empty() {
        let board_source = tokio::fs::read_to_string(&board).await?;
        standard_gerber_layers(&board_source)?
    } else {
        requested_layers
    };
    let layer_refs = layers.iter().map(String::as_str).collect::<Vec<_>>();
    // Parsed before the output directory is created: a refused option must not
    // leave an empty directory behind.
    let extra = match cli_ext::gerber_flags_from(args) {
        Ok(extra) => extra,
        Err(error) => return Ok(error),
    };

    // Ensure output dir exists
    tokio::fs::create_dir_all(&output_dir).await?;

    let cli = &ctx.config.kicad_cli;
    let mut verified_files =
        cli::export_gerber_with_extra(cli, &board, &output_dir, &layer_refs, &extra).await?;

    if drill {
        // kicad-cli also has a dedicated drill export. Its --output is a
        // directory: the gerber directory itself, so the PTH and NPTH files
        // land beside the gerbers the way a fab expects them. The previous
        // `output_dir.join("drill.drl")` made KiCad create a *directory*
        // called drill.drl and bury the drill files inside it, where the
        // listing below never saw them.
        verified_files.extend(cli::export_drill(cli, &board, &output_dir).await?);
    }

    // Report only files that this export path verified as regular and
    // non-empty; never echo a directory listing containing stale artifacts.
    let mut files = verified_files
        .iter()
        .filter_map(|path| path.file_name())
        .map(|name| name.to_string_lossy().to_string())
        .collect::<Vec<_>>();
    files.sort();

    Ok(CallToolResult::text(
        serde_json::to_string(&json!({
            "success": true,
            "output_dir": output_dir.to_str().unwrap_or(""),
            "layers": layers,
            "files": files
        }))
        .unwrap(),
    ))
}

async fn handle_export_pdf(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let output = get_path(args, "output")?;

    // Collect optional layer list
    let layers: Vec<String> = args["layers"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let layer_refs: Vec<&str> = layers.iter().map(|s| s.as_str()).collect();
    let black_and_white = args["black_and_white"].as_bool().unwrap_or(false);

    let extra = match cli_ext::pcb_plot_flags_from(args, cli_ext::PcbPlot::Pdf) {
        Ok(extra) => extra,
        Err(error) => return Ok(error),
    };

    let cli = &ctx.config.kicad_cli;
    cli::export_pdf_with_extra(cli, &board, &output, &layer_refs, black_and_white, &extra).await?;

    Ok(CallToolResult::text(
        serde_json::to_string(&json!({
            "success": true,
            "output": output.to_str().unwrap_or(""),
            "black_and_white": black_and_white
        }))
        .unwrap(),
    ))
}

async fn handle_export_svg(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let output = get_path(args, "output")?;

    let layers: Vec<String> = args["layers"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let layer_refs: Vec<&str> = layers.iter().map(|s| s.as_str()).collect();
    let black_and_white = args["black_and_white"].as_bool().unwrap_or(false);

    let extra = match cli_ext::pcb_plot_flags_from(args, cli_ext::PcbPlot::Svg) {
        Ok(extra) => extra,
        Err(error) => return Ok(error),
    };

    let cli = &ctx.config.kicad_cli;
    cli::export_svg_pcb_with_extra(cli, &board, &output, &layer_refs, black_and_white, &extra)
        .await?;

    Ok(CallToolResult::text(
        serde_json::to_string(&json!({
            "success": true,
            "output": output.to_str().unwrap_or(""),
            "black_and_white": black_and_white
        }))
        .unwrap(),
    ))
}

async fn handle_export_3d(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let output = get_path(args, "output")?;
    let format = match args.get("format") {
        None | Some(serde_json::Value::Null) => "step",
        Some(serde_json::Value::String(format)) => format.as_str(),
        Some(_) => return Ok(invalid_export_argument("format", "must be a string")),
    };
    let include_unspecified = args["include_unspecified"].as_bool().unwrap_or(false);
    let Some(subcommand) = cli_ext::model_subcommand(format) else {
        return Ok(invalid_export_argument(
            "format",
            format!(
                "unsupported 3D format '{format}'; supported: {}",
                cli_ext::MODEL_FORMATS.join(", ")
            ),
        ));
    };
    let flags = match cli_ext::model_flags_from(args, subcommand) {
        Ok(flags) => flags,
        Err(error) => return Ok(error),
    };

    let cli = &ctx.config.kicad_cli;
    let bytes = cli_ext::export_model(cli, &board, &output, subcommand, &flags).await?;

    Ok(CallToolResult::text(
        serde_json::to_string(&json!({
            "success": true,
            "format": subcommand,
            "include_unspecified": include_unspecified,
            "output": output.to_str().unwrap_or(""),
            "bytes": bytes,
            "kicad_cli_options": flags
        }))
        .unwrap(),
    ))
}

async fn handle_export_bom(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let schematic = get_path(args, "schematic")?;
    let output = get_path(args, "output")?;
    let format = args["format"].as_str().unwrap_or("csv");
    if format != "csv" {
        let reason = format!("only 'csv' is supported, got '{format}'");
        return Ok(CallToolResult::error_kind(
            crate::mcp::error::ToolErrorKind::InvalidArgument {
                field: "format".to_string(),
                reason: reason.clone(),
            },
            format!("Argument 'format' is invalid: {reason}"),
        ));
    }
    let options = cli::BomOptions {
        fields: args["fields"].as_str(),
        labels: args["labels"].as_str(),
        group_by: args["group_by"].as_str(),
        // The schema has advertised this default since the tool shipped; the
        // handler never read it, so DNP parts landed in every BOM.
        exclude_dnp: args["exclude_dnp"].as_bool().unwrap_or(true),
    };

    let extra = match cli_ext::bom_flags_from(args) {
        Ok(extra) => extra,
        Err(error) => return Ok(error),
    };

    let cli = &ctx.config.kicad_cli;
    cli::export_bom_with_extra(cli, &schematic, &output, &options, &extra).await?;

    Ok(CallToolResult::text(
        serde_json::to_string(&json!({
            "success": true,
            "output": output.to_str().unwrap_or(""),
            "format": format,
            "fields": options.fields,
            "exclude_dnp": options.exclude_dnp
        }))
        .unwrap(),
    ))
}

async fn handle_export_netlist(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let output = get_path(args, "output")?;
    let format = args["format"].as_str().unwrap_or("kicad");

    let cli = &ctx.config.kicad_cli;
    // kicad-cli `sch export netlist` works on both .kicad_sch and .kicad_pcb paths.
    // For PCB-specific netlist formats (IPC-D-356), delegate same way.
    cli::export_netlist(cli, &board, &output, format).await?;

    Ok(CallToolResult::text(
        serde_json::to_string(&json!({
            "success": true,
            "format": format,
            "output": output.to_str().unwrap_or("")
        }))
        .unwrap(),
    ))
}

fn extension_is(path: &Path, expected: &str) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case(expected))
}

fn default_specctra_manifest_path(output_path: &Path) -> PathBuf {
    let mut name = output_path.as_os_str().to_os_string();
    name.push(".konnect.json");
    PathBuf::from(name)
}

fn existing_export_targets(paths: &[&Path]) -> Vec<String> {
    paths
        .iter()
        .filter(|path| path.exists())
        .map(|path| path.display().to_string())
        .collect()
}

fn write_specctra_export_pair(
    output_path: &Path,
    dsn: &str,
    manifest_output_path: &Path,
    manifest: &str,
) -> anyhow::Result<()> {
    if let Some(parent) = output_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create DSN output directory {}", parent.display()))?;
    }
    if let Some(parent) = manifest_output_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create manifest output directory {}", parent.display()))?;
    }

    // Both writes are create-new and individually atomic. If the second write
    // loses a race, remove only the exact DSN this call just created so callers
    // never receive half of a routing job.
    konnect_sexp::write_new_atomic(output_path, dsn)
        .with_context(|| format!("create DSN {}", output_path.display()))?;
    if let Err(error) = konnect_sexp::write_new_atomic(manifest_output_path, manifest) {
        let cleanup = std::fs::remove_file(output_path);
        if let Err(cleanup_error) = cleanup {
            return Err(anyhow::anyhow!(error)).context(format!(
                "create manifest {} failed and cleanup of newly-created DSN {} also failed: {cleanup_error}",
                manifest_output_path.display(),
                output_path.display()
            ));
        }
        return Err(anyhow::anyhow!(error))
            .with_context(|| format!("create manifest {}", manifest_output_path.display()));
    }
    Ok(())
}

fn resolve_native_bridge_mode(args: &serde_json::Value) -> &str {
    args["native_bridge_mode"].as_str().unwrap_or("disable")
}

async fn handle_export_specctra_dsn(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board_path = get_path(args, "board")?;
    let output_path = get_path(args, "output")?;
    let manifest_output_path = args["manifest_output_path"]
        .as_str()
        .map(PathBuf::from)
        .unwrap_or_else(|| default_specctra_manifest_path(&output_path));
    let native_bridge_mode = resolve_native_bridge_mode(args);

    if !extension_is(&board_path, "kicad_pcb") {
        return Ok(invalid_export_argument(
            "board",
            "must have the .kicad_pcb extension",
        ));
    }
    if !extension_is(&output_path, "dsn") {
        return Ok(invalid_export_argument(
            "output",
            "must have the .dsn extension",
        ));
    }
    if output_path == manifest_output_path {
        return Ok(invalid_export_argument(
            "manifest_output_path",
            "must not name the DSN output path",
        ));
    }
    if !matches!(native_bridge_mode, "prefer" | "require" | "disable") {
        return Ok(invalid_export_argument(
            "native_bridge_mode",
            "must be 'prefer', 'require', or 'disable'",
        ));
    }
    let conflicts = existing_export_targets(&[&output_path, &manifest_output_path]);
    if !conflicts.is_empty() {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::Conflict {
                paths: conflicts.clone(),
            },
            format!(
                "Specctra export is non-destructive; remove or choose new output paths: {}",
                conflicts.join(", ")
            ),
        ));
    }
    let board_path = board_path
        .canonicalize()
        .with_context(|| format!("resolve board {}", board_path.display()))?;
    let custom_rules_path = board_path.with_extension("kicad_dru");
    if custom_rules_path.is_file() {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::HandlerError {
                reason: format!(
                    "custom DRC rules are outside the first supported routing profile: {}",
                    custom_rules_path.display()
                ),
            },
            format!(
                "Specctra export refused: custom DRC rules are outside the first supported routing profile ({})",
                custom_rules_path.display()
            ),
        ));
    }
    let board_for_ipc = board_path.clone();
    let addr = ctx.config.ipc_address.clone();
    let export = with_ipc(addr, move |client| {
        let document = client.find_open_board(&board_for_ipc)?;
        let before = client.save_document_to_string_in(document.clone())?;
        let rules = client.get_effective_routing_rules_in(document.clone())?;
        let after = client.save_document_to_string_in(document)?;
        if before != after {
            anyhow::bail!(
                "KiCad board changed while routing rules were captured; retry from a stable editor revision"
            );
        }
        let export = crate::specctra::export_dsn(&board_for_ipc, &before, &rules)?;
        Ok((export, before))
    })
    .await?;
    let (baseline, source_snapshot) = match export {
        Ok(export) => export,
        Err(reason) => {
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::HandlerError {
                    reason: reason.clone(),
                },
                format!("Specctra export refused: {reason}"),
            ));
        }
    };
    // Preserve the method string shipped with the Rust exporter so existing
    // callers do not break when the optional native path is introduced.
    let mut method = "kicad_ipc_snapshot";
    let mut bridge_pid = None;
    let mut bridge_protocol_version = None;
    let mut bridge_diagnostics = Vec::new();
    let export = if native_bridge_mode == "disable" {
        baseline
    } else {
        let attempt = crate::native_specctra_bridge::try_export(&board_path).await;
        bridge_diagnostics = attempt.diagnostics;
        if let Some(native) = attempt.export {
            let board_for_stability = board_path.clone();
            let addr = ctx.config.ipc_address.clone();
            let stable = with_ipc(addr, move |client| {
                let document = client.find_open_board(&board_for_stability)?;
                client.save_document_to_string_in(document)
            })
            .await?;
            let stable = match stable {
                Ok(stable) => stable,
                Err(reason) => {
                    return Ok(CallToolResult::error_kind(
                        ToolErrorKind::HandlerError {
                            reason: reason.clone(),
                        },
                        format!("Specctra export refused after native bridge call: {reason}"),
                    ));
                }
            };
            if stable != source_snapshot {
                return Ok(CallToolResult::error_kind(
                    ToolErrorKind::Conflict {
                        paths: vec![board_path.display().to_string()],
                    },
                    "KiCad board changed during native Specctra export; retry from a stable editor revision",
                ));
            }
            match crate::specctra::adopt_native_dsn(baseline.clone(), native.dsn) {
                Ok(adopted) => {
                    method = "kicad10_native_actionplugin";
                    bridge_pid = Some(native.plugin_pid);
                    bridge_protocol_version = Some(native.protocol_version);
                    adopted
                }
                Err(error) if native_bridge_mode == "prefer" => {
                    bridge_diagnostics.push(format!(
                        "native DSN semantic validation failed; used Rust fallback: {error:#}"
                    ));
                    baseline
                }
                Err(error) => {
                    return Ok(CallToolResult::error(format!(
                        "KiCad native Specctra export was required but its semantic validation failed: {error:#}"
                    )));
                }
            }
        } else if native_bridge_mode == "require" {
            return Ok(CallToolResult::error(format!(
                "KiCad 10 native Specctra bridge was required but unavailable: {}",
                bridge_diagnostics.join("; ")
            )));
        } else {
            baseline
        }
    };

    let output_for_write = output_path.clone();
    let manifest_for_write = manifest_output_path.clone();
    let dsn_for_write = export.dsn.clone();
    let manifest_text_for_write = export.manifest.clone();
    task::spawn_blocking(move || {
        write_specctra_export_pair(
            &output_for_write,
            &dsn_for_write,
            &manifest_for_write,
            &manifest_text_for_write,
        )
    })
    .await
    .map_err(|error| anyhow::anyhow!("Specctra output writer panicked: {error}"))??;

    Ok(CallToolResult::text(
        json!({
            "success": true,
            "method": method,
            "native_bridge_mode": native_bridge_mode,
            "native_bridge_pid": bridge_pid,
            "native_bridge_protocol_version": bridge_protocol_version,
            "native_bridge_diagnostics": bridge_diagnostics,
            "board": board_path,
            "output": output_path,
            "manifest_output_path": manifest_output_path,
            "source_sha256": export.source_sha256,
            "component_count": export.component_count,
            "pad_count": export.pad_count,
            "net_count": export.net_count,
            "routing_class_count": export.class_count,
            "capabilities": {
                "dsn_export_available": true,
                "ses_import_available": false,
                "freerouting_bridge_available": false,
                "source_revision_bound": true,
                "supported_profile": "two_layer_front_side_circle_rect_no_existing_routing_or_zones"
            }
        })
        .to_string(),
    ))
}

async fn handle_export_position_file(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let output = get_path(args, "output")?;
    let format = args["format"].as_str().unwrap_or("csv");
    let side = args["side"].as_str().unwrap_or("both");
    let units = args["units"].as_str().unwrap_or("mm");

    if let Err((field, reason)) = validate_position_values(format, side, units) {
        return Ok(invalid_export_argument(field, reason));
    }

    let exclude_dnp = match args.get("exclude_dnp") {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::Bool(value)) => *value,
        Some(_) => return Ok(invalid_export_argument("exclude_dnp", "must be a boolean")),
    };
    let extra = match cli_ext::position_flags_from(args, format) {
        Ok(extra) => extra,
        Err(error) => return Ok(error),
    };

    let cli = &ctx.config.kicad_cli;
    cli::export_position_file_with_extra(
        cli,
        &board,
        &output,
        format,
        units,
        side,
        exclude_dnp,
        &extra,
    )
    .await?;

    let mut result = json!({
        "success": true,
        "format": format,
        "side": side,
        "exclude_dnp": exclude_dnp,
        "output": output.to_str().unwrap_or("")
    });
    if format != "gerber" {
        result["units"] = json!(units);
    }
    Ok(CallToolResult::text(
        serde_json::to_string(&result).unwrap(),
    ))
}

async fn handle_export_dxf(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let output_dir = get_path(args, "output_dir")?;
    // Required here, unlike `export_pdf`/`export_svg` where it is genuinely
    // optional. An omitted `layers` became an empty vec, and `cli.rs` only
    // passes `--layers` when the list is non-empty — so the flag vanished from
    // the kicad-cli command line and kicad-cli applied its own default layer
    // set. Files appeared in `output_dir` and the tool reported success for an
    // export nobody specified (#218).
    let layers: Vec<String> = match require_array(args, "layers") {
        Ok(a) => a
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect(),
        Err(e) => return Ok(e),
    };
    let layer_refs: Vec<&str> = layers.iter().map(|s| s.as_str()).collect();

    tokio::fs::create_dir_all(&output_dir).await?;

    let cli = &ctx.config.kicad_cli;
    cli::export_dxf(cli, &board, &output_dir, &layer_refs).await?;

    let mut files = Vec::new();
    if let Ok(mut rd) = tokio::fs::read_dir(&output_dir).await {
        while let Ok(Some(entry)) = rd.next_entry().await {
            files.push(entry.file_name().to_string_lossy().to_string());
        }
    }
    files.sort();

    Ok(CallToolResult::text(
        serde_json::to_string(&json!({
            "success": true,
            "output_dir": output_dir.to_str().unwrap_or(""),
            "files": files
        }))
        .unwrap(),
    ))
}

async fn handle_export_gencad(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let output = get_path(args, "output")?;

    let cli = &ctx.config.kicad_cli;
    cli::export_gencad(cli, &board, &output).await?;

    Ok(CallToolResult::text(
        serde_json::to_string(&json!({
            "success": true,
            "output": output.to_str().unwrap_or("")
        }))
        .unwrap(),
    ))
}

async fn handle_export_ipc2581(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let output = get_path(args, "output")?;
    let units = args["units"].as_str().unwrap_or("mm");
    let compress = args["compress"].as_bool().unwrap_or(false);

    let cli = &ctx.config.kicad_cli;
    cli::export_ipc2581(cli, &board, &output, units, compress).await?;

    Ok(CallToolResult::text(
        serde_json::to_string(&json!({
            "success": true,
            "units": units,
            "compressed": compress,
            "output": output.to_str().unwrap_or("")
        }))
        .unwrap(),
    ))
}

async fn handle_export_odb(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let output = get_path(args, "output")?;
    let units = args["units"].as_str().unwrap_or("mm");
    let compression = args["compression"].as_str().unwrap_or("zip");

    let cli = &ctx.config.kicad_cli;
    cli::export_odb(cli, &board, &output, units, compression).await?;

    Ok(CallToolResult::text(
        serde_json::to_string(&json!({
            "success": true,
            "units": units,
            "compression": compression,
            "output": output.to_str().unwrap_or("")
        }))
        .unwrap(),
    ))
}

async fn handle_refill_zones(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    match super::drc::refill(ctx, &board).await? {
        Ok(()) => Ok(CallToolResult::text(
            serde_json::to_string(&json!({
                "success": true,
                "method": "ipc",
                "zones_refilled": true,
                "saved": false,
                "board": board.to_str().unwrap_or("")
            }))
            .unwrap(),
        )),
        Err(error) => Ok(error),
    }
}

async fn handle_get_drc_violations(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let severity_filter = args["severity"].as_str().unwrap_or("warning");
    let min_rank = severity_rank(severity_filter);

    let (report, provenance) = match super::drc::run(ctx, &board, args).await? {
        Ok(result) => result,
        Err(error) => return Ok(error),
    };

    // Optionally write report
    if let Some(out_path) = args["output"].as_str() {
        let publication = async {
            let json = serde_json::to_string_pretty(&report)?;
            super::drc::write_report(out_path, &json).await?;
            Ok::<(), anyhow::Error>(())
        }
        .await;
        if let Err(error) = publication {
            return super::drc::report_write_failure(&provenance, &board, out_path, error);
        }
    }

    let filtered: Vec<_> = report
        .all()
        .filter(|v| severity_rank(&v.severity) >= min_rank)
        .collect();

    let summary = json!({
        "total": report.all().count(),
        "source": provenance.source,
        "live_board_synced": provenance.live_board_synced,
        "zones_refilled": provenance.zones_refilled,
        "zone_refill_source": provenance.zone_refill_source,
        "design_rule_violations": report.violations.len(),
        "unconnected_items": report.unconnected_items.as_ref().map(Vec::len),
        "schematic_parity": report.schematic_parity.as_ref().map(Vec::len),
        "categories_not_reported": report.missing_categories(),
        "schematic_parity_diagnostic": report.schematic_parity_diagnostic,
        "filtered_count": filtered.len(),
        "severity_filter": severity_filter,
        "violations": filtered.iter().map(|v| json!({
            "severity": v.severity,
            "rule": v.rule,
            "description": v.description,
            "pos": v.pos.as_ref().map(|p| json!({ "x": p.x, "y": p.y })),
            "items": v.items
        })).collect::<Vec<_>>()
    });

    Ok(CallToolResult::text(
        serde_json::to_string(&summary).unwrap(),
    ))
}

// ─── kicad-cli extensions: drill, statistics, import, jobsets ────────────────

fn optional_bool(args: &serde_json::Value, field: &str) -> Result<bool, CallToolResult> {
    match args.get(field) {
        None | Some(serde_json::Value::Null) => Ok(false),
        Some(serde_json::Value::Bool(value)) => Ok(*value),
        Some(_) => Err(invalid_export_argument(field, "must be a boolean")),
    }
}

fn file_names(paths: &[PathBuf]) -> Vec<String> {
    let mut names = paths
        .iter()
        .filter_map(|path| path.file_name())
        .map(|name| name.to_string_lossy().to_string())
        .collect::<Vec<_>>();
    names.sort();
    names
}

async fn handle_export_drill(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    let output_dir = get_path(args, "output_dir")?;
    if !board.is_file() {
        return Ok(invalid_export_argument("board", "file does not exist"));
    }
    let flags = match cli_ext::drill_flags_from(args) {
        Ok(flags) => flags,
        Err(error) => return Ok(error),
    };
    let generate_report = match optional_bool(args, "generate_report") {
        Ok(value) => value,
        Err(error) => return Ok(error),
    };

    let files = cli_ext::export_drill_files(
        &ctx.config.kicad_cli,
        &board,
        &output_dir,
        &flags,
        generate_report,
    )
    .await?;

    Ok(CallToolResult::json(&json!({
        "success": true,
        "output_dir": output_dir.to_str().unwrap_or(""),
        "files": file_names(&files),
        "kicad_cli_options": flags
    })))
}

async fn handle_get_board_statistics(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    if !board.is_file() {
        return Ok(invalid_export_argument("board", "file does not exist"));
    }
    let flags = match cli_ext::stats_flags_from(args) {
        Ok(flags) => flags,
        Err(error) => return Ok(error),
    };
    let statistics = cli_ext::board_statistics(&ctx.config.kicad_cli, &board, &flags).await?;
    Ok(CallToolResult::json(&json!({
        "board": board.to_str().unwrap_or(""),
        "source": "saved_file",
        "statistics": statistics
    })))
}

async fn handle_import_pcb(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let input = get_path(args, "input")?;
    let output = get_path(args, "output")?;
    let format = match args.get("format") {
        None | Some(serde_json::Value::Null) => "auto",
        Some(serde_json::Value::String(format)) => format.as_str(),
        Some(_) => return Ok(invalid_export_argument("format", "must be a string")),
    };
    if !cli_ext::IMPORT_FORMATS.contains(&format) {
        return Ok(invalid_export_argument(
            "format",
            format!("must be one of {}", cli_ext::IMPORT_FORMATS.join(", ")),
        ));
    }
    if !input.is_file() {
        return Ok(invalid_export_argument("input", "file does not exist"));
    }
    if !extension_is(&output, "kicad_pcb") {
        return Ok(invalid_export_argument(
            "output",
            "must have the .kicad_pcb extension",
        ));
    }
    if output.exists() {
        let paths = vec![output.display().to_string()];
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::Conflict {
                paths: paths.clone(),
            },
            format!(
                "Board import is non-destructive; remove or choose a new output path: {}",
                paths.join(", ")
            ),
        ));
    }

    let outcome = cli_ext::import_board(&ctx.config.kicad_cli, &input, &output, format).await?;
    let mut result = json!({
        "success": true,
        "input": input.to_str().unwrap_or(""),
        "output": output.to_str().unwrap_or(""),
        "format": format,
        "bytes": outcome.bytes,
        "report": outcome.report
    });
    let diagnostics = outcome.stderr.trim();
    if !diagnostics.is_empty() {
        result["kicad_cli_diagnostics"] = json!(diagnostics);
    }
    Ok(CallToolResult::json(&result))
}

/// The `(version N)` a KiCad S-expression file declares near its top.
fn declared_format_version(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let head = &text[..text.len().min(400)];
    let at = head.find("(version ")? + "(version ".len();
    Some(head[at..].split(')').next()?.trim().to_string())
}

async fn handle_upgrade_file_format(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let path = get_path(args, "path")?;
    let force = match optional_bool(args, "force") {
        Ok(force) => force,
        Err(error) => return Ok(error),
    };
    let kind = if path.is_dir() && extension_is(&path, "pretty") {
        "fp"
    } else if path.is_file() && extension_is(&path, "kicad_sch") {
        "sch"
    } else if path.is_file() && extension_is(&path, "kicad_pcb") {
        "pcb"
    } else if path.is_file() && extension_is(&path, "kicad_sym") {
        "sym"
    } else {
        return Ok(invalid_export_argument(
            "path",
            "must be an existing .kicad_sch, .kicad_pcb or .kicad_sym file, or a .pretty directory",
        ));
    };
    // The file is rewritten in place: never underneath a KiCad that holds it.
    if kind == "pcb" {
        if let Some(refusal) =
            crate::tools::pcb_board::refuse_if_board_open_in_kicad(ctx, &path, "format upgrade")
                .await?
        {
            return Ok(refusal);
        }
    }
    // A footprint library is a directory of files; its version is each file's.
    let probe = if kind == "fp" {
        std::fs::read_dir(&path)?
            .flatten()
            .map(|entry| entry.path())
            .find(|file| extension_is(file, "kicad_mod"))
    } else {
        Some(path.clone())
    };
    let before = probe.as_deref().and_then(declared_format_version);
    let diagnostics = cli_ext::upgrade_file(&ctx.config.kicad_cli, kind, &path, force).await?;
    let after = probe.as_deref().and_then(declared_format_version);
    Ok(CallToolResult::json(&json!({
        "path": path.to_str().unwrap_or(""),
        "kind": match kind {
            "sch" => "schematic",
            "pcb" => "board",
            "sym" => "symbol_library",
            _ => "footprint_library",
        },
        "forced": force,
        "format_version_before": before,
        "format_version_after": after,
        "changed": before != after,
        "kicad_cli_output": diagnostics.trim()
    })))
}

async fn handle_run_jobset(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let project = get_path(args, "project")?;
    let jobset = get_path(args, "jobset")?;
    if !extension_is(&project, "kicad_pro") || !project.is_file() {
        return Ok(invalid_export_argument(
            "project",
            "must be an existing .kicad_pro file",
        ));
    }
    if !extension_is(&jobset, "kicad_jobset") || !jobset.is_file() {
        return Ok(invalid_export_argument(
            "jobset",
            "must be an existing .kicad_jobset file",
        ));
    }
    let output_id = match args.get("output_id") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(id)) if !id.is_empty() && !id.starts_with('-') => {
            Some(id.as_str())
        }
        Some(_) => {
            return Ok(invalid_export_argument(
                "output_id",
                "must be a non-empty string that does not start with '-'",
            ))
        }
    };
    let stop_on_error = match optional_bool(args, "stop_on_error") {
        Ok(value) => value,
        Err(error) => return Ok(error),
    };
    // kicad-cli runs in the project directory, so both paths are made
    // absolute first: a relative one would otherwise be resolved twice.
    let project = project
        .canonicalize()
        .with_context(|| format!("resolve project {}", project.display()))?;
    let jobset = jobset
        .canonicalize()
        .with_context(|| format!("resolve jobset {}", jobset.display()))?;

    let run = cli_ext::run_jobset(
        &ctx.config.kicad_cli,
        &project,
        &jobset,
        output_id,
        stop_on_error,
    )
    .await?;
    let log = cli_ext::strip_ansi(&run.stdout);
    let diagnostics = cli_ext::strip_ansi(&run.stderr);
    // kicad-cli exits 0 and prints nothing when the jobset defines no output.
    // Without its summary line there is no evidence that any job ran, so this
    // is not reported as success — and, since the line is English prose that
    // another build could word differently, not as proof that nothing ran.
    let Some((succeeded, failed)) = cli_ext::jobset_summary(&log) else {
        let reason = "kicad-cli printed no job summary, so no job is known to have run: \
                      the jobset may define no output (destination). Check the jobset's \
                      output directory before re-running"
            .to_string();
        let mut message = format!("Jobset run not confirmed: {reason}.");
        if !log.trim().is_empty() {
            message.push_str(&format!(" kicad-cli output: {}", log.trim()));
        }
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::HandlerError { reason },
            message,
        ));
    };
    Ok(CallToolResult::json(&json!({
        "success": failed == 0,
        "project": project.to_str().unwrap_or(""),
        "jobset": jobset.to_str().unwrap_or(""),
        "output_id": output_id,
        "jobs_succeeded": succeeded,
        "jobs_failed": failed,
        "log": log.trim(),
        "diagnostics": diagnostics.trim()
    })))
}

#[cfg(test)]
mod new_export_format_tests {
    //! Tests for `export_dxf`/`export_gencad`/`export_ipc2581`/`export_odb`.
    //!
    //! These handlers shell out to `kicad-cli`, which isn't available in CI
    //! (see ROADMAP.md's "mocked IPC endpoint" item — no kicad-cli mock exists
    //! yet either), so we can only test what's reachable without it:
    //! argument validation (missing required args fail before ever touching
    //! `kicad-cli`) and that a missing/unconfigured `kicad-cli` binary produces
    //! a clean error instead of a panic.

    use super::*;
    use crate::router::ToolRouter;
    use crate::tools::ServerConfig;
    use std::sync::Arc;

    fn test_ctx() -> ToolContext {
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

    #[test]
    fn specctra_manifest_defaults_beside_dsn() {
        assert_eq!(
            default_specctra_manifest_path(Path::new("build/clock.dsn")),
            PathBuf::from("build/clock.dsn.konnect.json")
        );
    }

    #[test]
    fn rust_specctra_export_is_the_default_path() {
        assert_eq!(resolve_native_bridge_mode(&json!({})), "disable");
        assert_eq!(
            resolve_native_bridge_mode(&json!({ "native_bridge_mode": "prefer" })),
            "prefer"
        );
    }

    #[test]
    fn specctra_pair_writer_removes_partial_dsn_if_manifest_creation_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dsn = dir.path().join("board.dsn");
        let manifest = dir.path().join("board.dsn.konnect.json");
        std::fs::write(&manifest, "owned by another process").expect("seed conflict");

        let error = write_specctra_export_pair(&dsn, "(pcb board)", &manifest, "{}")
            .expect_err("existing manifest must be preserved");

        assert!(error.to_string().contains("create manifest"));
        assert!(!dsn.exists(), "a failed pair must not leave a DSN behind");
        assert_eq!(
            std::fs::read_to_string(manifest).unwrap(),
            "owned by another process"
        );
    }

    #[tokio::test]
    async fn specctra_export_reports_existing_output_as_structured_conflict() {
        let dir = tempfile::tempdir().expect("tempdir");
        let board = dir.path().join("board.kicad_pcb");
        let output = dir.path().join("board.dsn");
        std::fs::write(&board, "(kicad_pcb)").expect("board fixture");
        std::fs::write(&output, "do not replace").expect("seed conflict");

        let result =
            handle_export_specctra_dsn(&json!({ "board": board, "output": output }), &test_ctx())
                .await
                .expect("conflict is an MCP result");

        assert!(result.is_error);
        assert_eq!(
            crate::mcp::error::extract_error_kind(&result).as_deref(),
            Some("conflict")
        );
        assert_eq!(std::fs::read_to_string(output).unwrap(), "do not replace");
    }

    #[tokio::test]
    async fn specctra_export_refuses_custom_rule_file_before_ipc() {
        let dir = tempfile::tempdir().expect("tempdir");
        let board = dir.path().join("board.kicad_pcb");
        let rules = dir.path().join("board.kicad_dru");
        let output = dir.path().join("board.dsn");
        std::fs::write(&board, "(kicad_pcb)").expect("board fixture");
        std::fs::write(&rules, "(rule custom)").expect("custom rules fixture");

        let result =
            handle_export_specctra_dsn(&json!({ "board": board, "output": output }), &test_ctx())
                .await
                .expect("unsupported profile is an MCP result");

        assert!(result.is_error);
        assert!(!output.exists());
        let text = match result.content.first().unwrap() {
            crate::mcp::protocol::ToolContent::Text { text } => text,
            _ => panic!("expected text result"),
        };
        assert!(text.contains("custom DRC rules"), "{text}");
    }

    #[tokio::test]
    async fn export_dxf_missing_board_returns_error() {
        let ctx = test_ctx();
        let args = json!({ "output_dir": "out", "layers": ["Edge.Cuts"] });
        assert!(handle_export_dxf(&args, &ctx).await.is_err());
    }

    #[tokio::test]
    async fn export_dxf_fails_gracefully_without_kicad_cli() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = test_ctx();
        let args = json!({
            "board": dir.path().join("board.kicad_pcb").to_str().unwrap(),
            "output_dir": dir.path().join("out").to_str().unwrap(),
            "layers": ["Edge.Cuts", "F.Cu"]
        });
        // kicad_cli is "" in test_ctx, so spawning must fail — but as a
        // returned error, not a panic.
        assert!(handle_export_dxf(&args, &ctx).await.is_err());
    }

    #[tokio::test]
    async fn export_gencad_missing_output_returns_error() {
        let ctx = test_ctx();
        let args = json!({ "board": "board.kicad_pcb" });
        assert!(handle_export_gencad(&args, &ctx).await.is_err());
    }

    #[tokio::test]
    async fn export_gencad_fails_gracefully_without_kicad_cli() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = test_ctx();
        let args = json!({
            "board": dir.path().join("board.kicad_pcb").to_str().unwrap(),
            "output": dir.path().join("board.cad").to_str().unwrap()
        });
        assert!(handle_export_gencad(&args, &ctx).await.is_err());
    }

    #[tokio::test]
    async fn export_ipc2581_missing_board_returns_error() {
        let ctx = test_ctx();
        let args = json!({ "output": "board.xml" });
        assert!(handle_export_ipc2581(&args, &ctx).await.is_err());
    }

    #[tokio::test]
    async fn export_ipc2581_fails_gracefully_without_kicad_cli() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = test_ctx();
        let args = json!({
            "board": dir.path().join("board.kicad_pcb").to_str().unwrap(),
            "output": dir.path().join("board.xml").to_str().unwrap(),
            "units": "mm",
            "compress": true
        });
        assert!(handle_export_ipc2581(&args, &ctx).await.is_err());
    }

    #[tokio::test]
    async fn export_odb_missing_output_returns_error() {
        let ctx = test_ctx();
        let args = json!({ "board": "board.kicad_pcb" });
        assert!(handle_export_odb(&args, &ctx).await.is_err());
    }

    #[tokio::test]
    async fn export_odb_fails_gracefully_without_kicad_cli() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = test_ctx();
        let args = json!({
            "board": dir.path().join("board.kicad_pcb").to_str().unwrap(),
            "output": dir.path().join("board_odb.zip").to_str().unwrap(),
            "units": "mm",
            "compression": "zip"
        });
        assert!(handle_export_odb(&args, &ctx).await.is_err());
    }

    #[tokio::test]
    async fn export_bom_rejects_a_format_kicad_cannot_produce() {
        let ctx = test_ctx();
        let result = handle_export_bom(
            &json!({
                "schematic": "/tmp/design.kicad_sch",
                "output": "/tmp/bom.xlsx",
                "format": "xlsx"
            }),
            &ctx,
        )
        .await
        .expect("validation does not spawn kicad-cli");

        assert!(result.is_error);
        let text = match result.content.first() {
            Some(crate::mcp::protocol::ToolContent::Text { text }) => text,
            other => panic!("expected text error, got {other:?}"),
        };
        let error: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(error["error"]["field"], "format");
    }
}

/// `export_dxf` declares `layers` required and defaulted it to an empty list.
/// `cli.rs` only passes `--layers` when the list is non-empty, so the flag
/// vanished from the kicad-cli command line entirely and kicad-cli applied its
/// own default layer set — a different export than the one asked for, reported
/// as success (#218).
///
/// `export_pdf` and `export_svg` share the same reading code but declare
/// `layers` optional, and must keep accepting its absence.
#[cfg(test)]
mod required_layers_tests {
    use super::*;
    use crate::tools::ServerConfig;
    use serde_json::json;
    use std::sync::Arc;

    fn ctx() -> Arc<ToolContext> {
        Arc::new(ToolContext::new(
            ServerConfig {
                kicad_cli: String::new(),
                kicad_binary: String::new(),
                ipc_address: String::new(),
                project_dir: None,
                jlcpcb_db_path: None,
                auto_load_toolsets: false,
                eager_toolsets: false,
            },
            Arc::new(crate::router::ToolRouter::new()),
        ))
    }

    fn schema_requires(tool_name: &str, key: &str) -> bool {
        tools()
            .into_iter()
            .find(|t| t.name == tool_name)
            .unwrap_or_else(|| panic!("{tool_name} is registered"))
            .input_schema["required"]
            .as_array()
            .map(|r| r.iter().any(|v| v.as_str() == Some(key)))
            .unwrap_or(false)
    }

    #[tokio::test]
    async fn export_dxf_refuses_a_missing_layers_argument() {
        assert!(schema_requires("export_dxf", "layers"));
        let dir = tempfile::tempdir().unwrap();
        let def = tools()
            .into_iter()
            .find(|t| t.name == "export_dxf")
            .expect("registered");
        let result = (def.handler)(
            &json!({
                "board": dir.path().join("b.kicad_pcb").display().to_string(),
                "output_dir": dir.path().join("out").display().to_string(),
            }),
            ctx(),
        )
        .await
        .expect("no anyhow");

        assert!(result.is_error);
        let text = match result.content.first() {
            Some(crate::mcp::protocol::ToolContent::Text { text }) => text.clone(),
            other => panic!("expected text, got {other:?}"),
        };
        let parsed: serde_json::Value = serde_json::from_str(&text).expect("json");
        assert_eq!(parsed["error"]["kind"], "invalid_argument");
        assert_eq!(parsed["error"]["field"], "layers");
        assert!(
            !dir.path().join("out").exists(),
            "a refused export must not create its output directory"
        );
    }

    /// The neighbouring exporters read `layers` the same way but do not require
    /// it. Requiring it there would break every caller that omits it today.
    #[test]
    fn export_pdf_and_svg_keep_layers_optional() {
        for tool_name in ["export_pdf", "export_svg", "export_gerber"] {
            assert!(
                !schema_requires(tool_name, "layers"),
                "{tool_name} must keep `layers` optional"
            );
        }
    }
}

#[cfg(test)]
mod fabrication_option_tests {
    use super::*;
    use crate::router::ToolRouter;
    use crate::tools::ServerConfig;
    use serde_json::json;
    use std::sync::Arc;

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

    #[test]
    fn default_gerbers_include_only_manufacturing_layers() {
        // KiCad 9 output from the IPC test fixture, including the real layer
        // table order and every documentation-only layer this filter excludes.
        let board = include_str!("../../../konnect-ipc/tests/fixtures/live_ipc.kicad_pcb");
        assert_eq!(
            standard_gerber_layers(board).unwrap(),
            [
                "F.Cu",
                "B.Cu",
                "F.SilkS",
                "B.SilkS",
                "F.Mask",
                "B.Mask",
                "Edge.Cuts"
            ]
        );
    }

    #[test]
    fn public_schemas_describe_the_options_that_reach_kicad() {
        let gerber = tools()
            .into_iter()
            .find(|tool| tool.name == "export_gerber")
            .unwrap();
        assert!(gerber.input_schema["properties"]["layers"]["description"]
            .as_str()
            .unwrap()
            .contains("auto-select"));

        let position = tools()
            .into_iter()
            .find(|tool| tool.name == "export_position_file")
            .unwrap();
        assert_eq!(
            position.input_schema["properties"]["units"]["enum"],
            json!(["mm", "in"])
        );
        assert_eq!(
            position.input_schema["properties"]["side"]["enum"],
            json!(["front", "back", "both"])
        );
        assert!(position.description.contains("exclude_from_pos_files"));
    }

    #[tokio::test]
    async fn impossible_gerber_side_is_rejected_before_running_kicad() {
        let result = handle_export_position_file(
            &json!({
                "board": "/tmp/board.kicad_pcb",
                "output": "/tmp/positions.gbr",
                "format": "gerber",
                "side": "both",
                "units": "mm"
            }),
            &ctx(),
        )
        .await
        .unwrap();
        assert!(result.is_error);
        let text = match result.content.first() {
            Some(crate::mcp::protocol::ToolContent::Text { text }) => text,
            other => panic!("expected text error, got {other:?}"),
        };
        let error: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(error["error"]["field"], "side");
    }

    #[test]
    fn malformed_layer_items_name_their_index() {
        let error = optional_string_array(&json!({ "layers": ["F.Cu", 7] }), "layers")
            .expect_err("numeric layer must be rejected");
        let text = match error.content.first() {
            Some(crate::mcp::protocol::ToolContent::Text { text }) => text,
            other => panic!("expected text error, got {other:?}"),
        };
        let error: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(error["error"]["field"], "layers[1]");
    }
}
