# Changelog

Releases are versioned by date, `YYYY.M.D`
(see [Versioning](docs/TESTING_AND_RELEASE.md#versioning)). Argument-level
compatibility notes are in [docs/API_MIGRATIONS.md](docs/API_MIGRATIONS.md).

## 2026.11.26

First release of the community fork, continuing from upstream Konnect v0.13.0.
228 → 271 tools.

### Added — kicad-cli

- `export_drill`: Excellon or Gerber X2 drill files with units, zero format,
  origin, drill map (PDF/SVG/DXF/Gerber/PS), drill report and tenting file.
- `get_board_statistics`: KiCad's board statistics report as JSON.
- `import_pcb`: convert PADS, Altium, Eagle, CADSTAR, Fabmaster, P-CAD and
  SolidWorks boards to `.kicad_pcb`; never replaces an existing file.
- `run_jobset`: run a `.kicad_jobset` against a project and report per-job
  results.
- `upgrade_file_format`: re-save a schematic, board, symbol library or
  footprint library in the current file format.
- `export_symbol_svg`, `export_footprint_svg`: plot library parts.
- `export_3d`: all ten formats (STEP, STEPZ, VRML, GLB, BREP, STL, PLY, U3D,
  XAO, 3D PDF); tracks, pads, zones, inner copper, silkscreen and solder mask
  as geometry; component and net filters; origin selection.
- `get_board_2d_view`: camera side, rotation, zoom, pan, perspective, quality
  and background.
- Design variants (`variant`) and text-variable overrides (`variables`) on the
  exporters whose kicad-cli command accepts them.
- More options on `export_gerber`, `export_position_file`, `export_bom`,
  `export_pdf`, `export_svg`, `export_schematic_pdf` and
  `export_schematic_svg`; `generate_netlist` offers all eight formats.
- `all_track_errors` on `run_drc` and `get_drc_violations`.

### Added — schematic

- `get_schematic_title_block`, `set_schematic_title_block`.
- `set_schematic_component_attributes`: Do-Not-Populate, exclude from BOM,
  exclude from board, exclude from simulation, for one or many components.
- `mirror_schematic_component`: mirror a symbol that is already placed.
- New `sch_drawing` toolset: `add_schematic_graphic` (rectangles, circles,
  arcs, polylines), `add_schematic_text_box`, `add_directive_label` (net-class
  flags), `set_bus_alias`, `rename_schematic_net`.
- `run_spice_simulation`: KiCad exports the SPICE netlist, ngspice runs one
  analysis, and the result vectors are returned.
- Component queries and mutation read-backs report `dnp`, `in_bom`,
  `on_board` and `exclude_from_sim`.

### Added — PCB editing on the live board

- `add_via`: blind, buried and micro vias (`via_type`, `start_layer`,
  `end_layer`), checked against the board's enabled copper layers.
- `route_arc` and `route_path`: arc tracks, and a multi-segment run as one
  undo step.
- New `pcb_zones` toolset: `query_zones`, `add_rule_area` (keepouts),
  `edit_zone` (name, priority, outline, clearance, minimum width), `delete_zone`.
- `add_zone`: several layers in one zone, thermal gap and spoke width, island
  removal, hatched fill.
- `add_board_graphic`: lines, rectangles, circles, arcs and polygons on any
  layer, including non-rectangular outlines and cutouts on Edge.Cuts.
- `edit_component`: Do-Not-Populate, exclude from BOM, exclude from position
  files, and lock.
- `query_vias`, `delete_via`, `get_net_lengths`.
- `get_board_title_block`, `set_board_title_block`, `get_board_origins`,
  `set_board_origin`, `get_text_variables`, `set_text_variables`.
- `add_drc_marker`: put a design-review finding in KiCad's own DRC panel.

### Added — rules

- `list_custom_drc_rules`, `set_custom_drc_rule`, `delete_custom_drc_rule`:
  custom rules in the `.kicad_dru` — length, skew, differential-pair gap, via
  count, creepage, clearances, `disallow`. Each rule is checked with KiCad
  itself before it is written.
- `set_rule_severity`: error / warning / ignore for a built-in DRC or ERC check.
- `create_netclass`: differential-pair width, gap and via gap; micro-via size.

### Added — libraries

- New `library_edit` toolset: `delete_footprint`, `add_footprint_pad` (with
  fabrication property and mask/paste margins), `delete_footprint_pad`,
  `edit_symbol_properties`, `copy_symbol`.

### Changed

- Licensing: this fork is AGPL-3.0 only. Upstream's commercial-licensing offer
  (`COMMERCIAL.md`) and the contributor license agreement that supported it
  are removed; contributions are accepted under the AGPL-3.0. The README's
  Support section, which pointed at upstream's channels, is removed.
- `route_trace` and `add_via` answer with the item as the board holds it after
  the commit. KiCad gives new copper the net of copper it touches; when that
  differs from the net asked for, the response says so with `requested_net`
  and a `warning` instead of echoing the request.
- `export_3d` and `generate_netlist` are staged and verified: only a non-empty
  file written by the call is reported, and a stale file at the output path
  can no longer stand in for it. `export_3d` therefore replaces an existing
  output.
- `get_board_2d_view` no longer writes `<board>.render.png` beside the board.
- `query_zones` and `delete_zone` moved from `pcb_routing` to `pcb_zones`.
- Versioning is by date instead of `0.x`.

### Fixed

- A listener that accepts a connection and closes it was reported as a generic
  transport error about one time in ten on macOS, instead of a failed
  handshake: the dialer can see `ENOTCONN` there, which was not classified.

### Performance

- Rotating, moving or mirroring a schematic symbol is about a third faster
  (62 ms → 40 ms on a 380 kB sheet): the sheet is parsed once per distinct
  text instead of once per step, and the component resolver no longer parses
  it a second time block by block.
- Setting flags on many components parses the sheet once instead of once per
  reference (68 components: 494 ms → 32 ms).
- `get_net_lengths` reads tracks, arcs and vias in one KiCad round trip.

### Found while testing against KiCad 10.0.7

- One custom DRC rule KiCad cannot parse makes it ignore **every** custom
  rule, silently, with exit status 0. `set_custom_drc_rule` refuses such a
  rule and `list_custom_drc_rules` reports a file KiCad rejects.
- `--sort-asc` aborts `sch export bom`, so descending BOM sort is not offered.
- A negative `user_origin` for 3D export is read by kicad-cli as an option.
- `jobset run` exits 0 without running anything when the jobset has no output.
- KiCad's API accepts a zone's lock state and does not apply it, so
  `edit_zone` does not offer it.
- The standalone PCB editor does not serve text variables over the API;
  `set_text_variables` then edits the project file, or refuses if that editor
  holds the board.
- KiCad's API reports no drill diameter for some vias; `query_vias` returns
  `drill: null` for those.

### Verified

- 2,469 unit and integration tests.
- 19 end-to-end tests against kicad-cli 10.0.7 (and ngspice 47 for the
  simulation test): every file-based feature is checked by KiCad's own
  re-save, render, netlist, DRC or ERC.
- Live-board tools exercised against KiCad 10.0.7 on scratch boards: via
  types, arc and path routing, rule areas, zone settings and edits, board
  graphics, footprint flags, title block, origins, DRC markers and verified
  deletion. The saved board was then reloaded by kicad-cli.

### Not verified, or not done

- `set_text_variables` and `get_text_variables` through a KiCad that serves
  them over its API (only the project-file path was exercised).
- `set_bus_alias` writes the project-file format KiCad 10 uses; no KiCad
  behaviour test distinguishes a defined alias from an undefined one.
- The net-reassignment warning is unit-tested but was not provoked live.
- Not implemented: teardrops, dimensions, groups, barcodes, schematic images,
  editing a symbol's pins or graphics, custom and chamfered pad shapes,
  PostScript and schematic DXF/HPGL plots.
