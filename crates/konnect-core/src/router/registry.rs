//! Static registry mapping toolset names → ToolDef slices.
//!
//! Each toolset module exposes a `tools()` function returning its Vec<ToolDef>.
//! This registry wires them together by name.

use super::ToolsetMeta;
use crate::tools::ToolDef;
use std::collections::HashMap;
use std::sync::OnceLock;

/// Toolsets auto-loaded when the server starts.
///
/// Kept minimal so that baseline `tools/list` context stays small (20 tools
/// including meta-tools ≈ 2K tokens). The LLM expands its toolbelt on demand
/// via `load_toolset(...)`.
///
/// Starter choices:
/// - `project` — needed to open / create / save any project
/// - `config` — user preferences, design rules; call `load_user_config` at session start
pub static STARTER_KIT: &[&str] = &["project", "config"];

pub static ALL_TOOLSETS: &[ToolsetMeta] = &[
    ToolsetMeta {
        name: "project",
        description: "Create, open, save, rename, snapshot KiCAD projects, and launch the live schematic viewer",
        category: "project",
        tool_count: 7,
    },
    ToolsetMeta {
        name: "editor_navigation",
        description: "Observe and semantically navigate exact KiCad editor, document, sheet, selection, and cross-probe context",
        category: "project",
        tool_count: 5,
    },
    ToolsetMeta {
        name: "sch_components",
        description: "Add, edit, move, rotate, mirror, and delete schematic symbols; set DNP / BOM / board / simulation flags",
        category: "schematic",
        tool_count: 20,
    },
    ToolsetMeta {
        name: "sch_wiring",
        description: "Wires, net labels, power symbols, junctions, no-connects, pin-to-pin connections",
        category: "schematic",
        tool_count: 20,
    },
    ToolsetMeta {
        name: "sch_bus",
        description: "Buses, bus entries, and fanning a group of pins out onto a bus",
        category: "schematic",
        tool_count: 4,
    },
    ToolsetMeta {
        name: "sch_analysis",
        description: "Net connectivity, pin queries, trace paths, overlap/orphan detection",
        category: "schematic",
        tool_count: 15,
    },
    ToolsetMeta {
        name: "sch_batch",
        description: "Bulk add, edit, delete, and move schematic elements in one call",
        category: "schematic",
        tool_count: 12,
    },
    ToolsetMeta {
        name: "sch_drawing",
        description: "Schematic graphics (rectangles, circles, arcs, polylines), text boxes, embedded PNG/JPEG images, net-class directive labels, bus aliases, renaming a net's labels, and listing, editing or deleting free text",
        category: "schematic",
        tool_count: 9,
    },
    ToolsetMeta {
        name: "sch_export",
        description: "Export schematic to SVG/PDF/DXF/PostScript/PNG/netlist, run ERC, run a SPICE simulation with ngspice, and synchronize a live PCB",
        category: "schematic",
        tool_count: 12,
    },
    ToolsetMeta {
        name: "sch_hierarchy",
        description: "Sheet files and hierarchical sheets: create a schematic file and set its page size and title block, add/edit/move/delete/duplicate a sheet, hierarchy and page-numbering queries, import/add/edit/delete sheet pins, pin/label sync validation",
        category: "schematic",
        tool_count: 16,
    },
    ToolsetMeta {
        name: "pcb_board",
        description: "Board outline and graphics on any layer (lines, arcs, circles, polygons), layers, copper pours with fill settings, mounting holes, board text, SVG logo import, PCB title block, text variables, grid and drill origins",
        category: "pcb",
        tool_count: 20,
    },
    ToolsetMeta {
        name: "pcb_components",
        description: "Place, refresh, move, rotate, flip, align, duplicate and repair PCB footprints; inspect pads; inspect and edit a placed footprint's graphics",
        category: "pcb",
        tool_count: 20,
    },
    ToolsetMeta {
        name: "pcb_routing",
        description: "Traces (straight, arc, multi-point path), vias (through, blind, buried, micro), per-net routed length, net classes, differential pairs, and strict Specctra SES import",
        category: "pcb",
        tool_count: 20,
    },
    ToolsetMeta {
        name: "pcb_zones",
        description: "Zones on the live board: list, edit in place and delete copper pours and rule areas; add rule areas (keepouts); fan surface-mount pads out to their plane; find pour pieces cut off from their net; add or remove teardrops",
        category: "pcb",
        tool_count: 7,
    },
    ToolsetMeta {
        name: "pcb_routing_edit",
        description: "Batch routing edits checked for clearance before they apply (delete, add tracks and vias, move vias, one undo step), legal via sites near a point, and length tuning with 45-degree bumps",
        category: "pcb",
        tool_count: 3,
    },
    ToolsetMeta {
        name: "pcb_annotation",
        description: "Dimensions, barcodes (QR, Data Matrix, Code 39/128) and groups on the live board: add, list, delete or dissolve",
        category: "pcb",
        tool_count: 5,
    },
    ToolsetMeta {
        name: "placement",
        description: "Placement quality and automation: score with named deductions, plan decoupling rows and BGA fanouts, first placement, force-directed refinement",
        category: "pcb",
        tool_count: 5,
    },
    ToolsetMeta {
        name: "pcb_export",
        description: "Gerber, drill, PDF, SVG, 3D model, BOM, Specctra DSN, pick-and-place, DRC, DXF/GenCAD/IPC-2581/ODB++, board statistics, foreign-board import, jobsets, file-format upgrade",
        category: "pcb",
        tool_count: 19,
    },
    ToolsetMeta {
        name: "library",
        description: "Search, register, and author symbol and footprint libraries — create symbols and footprints, edit pads, graphics, metadata and 3D models, plot symbols and footprints to SVG",
        category: "library",
        tool_count: 19,
    },
    ToolsetMeta {
        name: "library_edit",
        description: "Edit existing library parts: delete a footprint, add or remove a pad (chamfered and custom shapes, fabrication property, mask/paste margins), edit a symbol's properties, add/edit/remove its pins, list/add/remove its body graphics, copy a symbol between libraries",
        category: "library",
        tool_count: 11,
    },
    ToolsetMeta {
        name: "integration",
        description: "JLCPCB parts database, datasheet URLs, and autorouting for any board: one-call autorouting with escape fan-out and parallel orderings, an experimental native router, DSN export, local Freerouting that stops when it stops improving, session import onto the live board",
        category: "integration",
        tool_count: 13,
    },
    ToolsetMeta {
        name: "verification",
        description: "DRC, markers in KiCad's DRC panel, design rules, custom DRC rules (length, skew, diff-pair, via count, disallow), DRC/ERC severities, layer constraints, clearance checks, why a pad cannot be routed, return paths of fast nets over planes, KiCAD UI control (ERC is in sch_export)",
        category: "verification",
        tool_count: 17,
    },
    ToolsetMeta {
        name: "config",
        description: "User preferences, project rules, design rules, fab constraints — call load_user_config at session start",
        category: "config",
        tool_count: 7,
    },
    ToolsetMeta {
        name: "design_review",
        description: "AI-powered design audits: decoupling, connections, power rails, DFM, BOM health, differential-pair order and skew, connector pin-out between boards",
        category: "review",
        tool_count: 8,
    },
    ToolsetMeta {
        name: "templates",
        description: "Reference circuit library: USB-C, LDO, buck converter, STM32, I2C, LED — verified component values",
        category: "templates",
        tool_count: 4,
    },
    ToolsetMeta {
        name: "manufacturing",
        description: "Design-to-fab pipeline: export Gerber+BOM+positions package, validate for fab house, estimate cost",
        category: "manufacturing",
        tool_count: 3,
    },
];

static TOOL_CATALOGUE: OnceLock<HashMap<&'static str, Vec<ToolDef>>> = OnceLock::new();

fn tool_catalogue() -> &'static HashMap<&'static str, Vec<ToolDef>> {
    TOOL_CATALOGUE.get_or_init(|| {
        ALL_TOOLSETS
            .iter()
            .map(|toolset| {
                let tools = build_tools_for(toolset.name)
                    .unwrap_or_else(|| panic!("no tool builder for '{}'", toolset.name));
                (toolset.name, tools)
            })
            .collect()
    })
}

/// Return cached ToolDefs for a given toolset name, or None if unknown.
/// Clones share each definition's compiled input validator through `Arc`.
pub fn tools_for(name: &str) -> Option<Vec<ToolDef>> {
    tool_catalogue().get(name).cloned()
}

fn build_tools_for(name: &str) -> Option<Vec<ToolDef>> {
    use crate::tools::*;
    match name {
        "project" => Some(project::tools()),
        "editor_navigation" => Some(editor_navigation::tools()),
        "sch_components" => Some(sch_components::tools()),
        "sch_wiring" => Some(sch_wiring::tools()),
        "sch_bus" => Some(sch_bus::tools()),
        "sch_analysis" => Some(sch_analysis::tools()),
        "sch_batch" => Some(sch_batch::tools()),
        "sch_drawing" => Some(sch_drawing::tools()),
        "sch_export" => {
            let mut tools = sch_export::tools();
            tools.extend(simulation::tools());
            Some(tools)
        }
        "sch_hierarchy" => Some(sch_hierarchy::tools()),
        "pcb_board" => {
            let mut tools = pcb_board::tools();
            tools.extend(pcb_live_state::board_tools());
            Some(tools)
        }
        "pcb_components" => Some(pcb_components::tools()),
        "pcb_routing" => Some(pcb_routing::tools()),
        "pcb_zones" => Some(pcb_zones::tools()),
        "pcb_routing_edit" => {
            let mut tools = edit_routing::tools();
            tools.extend(length_tuning::tools());
            Some(tools)
        }
        "pcb_annotation" => Some(pcb_annotation::tools()),
        "placement" => Some(placement::tools()),
        "pcb_export" => Some(pcb_export::tools()),
        "library" => Some(library::tools()),
        "library_edit" => {
            let mut tools = library_edit::tools();
            tools.extend(library_symbol_edit::tools());
            Some(tools)
        }
        "integration" => {
            let mut tools = integration::tools();
            tools.extend(autoroute_board::tools());
            tools.extend(native_router::tools());
            Some(tools)
        }
        "verification" => {
            let mut tools = verification::tools();
            tools.extend(pcb_live_state::verification_tools());
            tools.extend(drc_rules::tools());
            tools.extend(return_paths::tools());
            Some(tools)
        }
        "config" => Some(config::tools()),
        "design_review" => {
            let mut tools = design_review::tools();
            tools.extend(board_link::tools());
            Some(tools)
        }
        "templates" => Some(templates::tools()),
        "manufacturing" => Some(manufacturing::tools()),
        _ => None,
    }
}
