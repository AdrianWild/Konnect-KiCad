# Changelog

Releases are versioned by date, `YYYY.M.D`
(see [Versioning](docs/TESTING_AND_RELEASE.md#versioning)). Argument-level
compatibility notes are in [docs/API_MIGRATIONS.md](docs/API_MIGRATIONS.md).

## 2026.12.7

Better differential pairs in `route_board_native`. No tools added or removed.

### Changed

- `route_board_native` couples more of each differential pair: via-pair
  sites shaped by the direction of travel, short legs routed as coupled
  doglegs instead of two separate tracks, and, after the rest of the board
  is routed, pairs and channels that include a leg routed as single nets are
  re-measured and length-matched again. Each leg's `twisted` now follows
  `audit_diff_pair_order`; the launch directions used are in `launch`.

| snowCrash, 25 pair legs | Time | Left open | Legs coupled / direct / single nets | Worst pair skew | Worst channel skew |
|---|---|---|---|---|---|
| 2026.12.6 | 7.7 s | 0 | 11 / 6 / 8 | 3.03 mm | 3.05 mm |
| 2026.12.7 | 8.2 s | 0 | 15 / 2 / 8 | 1.01 mm | 0.51 mm |

Rip-up and retry between pair legs, and a second leg ordering, were tried
and gave no gain on this board; they are not used.

## 2026.12.6

Fixes and new tools for gaps met while designing a 4-board project, and
faster, cleaner autorouting. The tool count grows from 291 to 301, and the
toolsets from 25 to 26.

### Added

- New toolset `pcb_routing_edit`:
  - `edit_routing`: a batch of routing edits (delete by UUID or area, add
    tracks and through or blind/buried vias, move vias) checked against the
    board as it will be (other nets' copper, board edge, rule areas) and
    applied as one undo step; refuses with coordinates unless `force`.
  - `find_via_sites`: legal via spots near a point, optionally on a net's main
    pour.
  - `tune_pair_length`: 45-degree length bumps on one track to reach a target
    length or match a pair partner, clear of other copper, one undo step.
- `audit_return_paths` (`verification`): fast nets over plane gaps, splits and
  fill edges, reference changes at vias, and tracks through another net's
  plane on an inner layer.
- `check_board_link` (`design_review`): two connectors on two boards compared
  pin by pin, direct, through a flat cable, by a pin map, or stacked (pins
  paired by position); power-to-ground and wrong-voltage pairs are errors.
- `audit_diff_pair_order` measures routed P and N lengths pad to pad through
  the routing and reports skew per leg and pair, with `max_skew_mm`.
- `update_pcb_from_schematic`: footprints with custom-shape pads now place;
  `replace_changed_footprints` swaps a changed footprint in place, keeping its
  position, rotation, side and lock; `allow_routed_pad_net_change` applies a
  routed pad's new net and lists the old-net copper still touching it.
- `export_board_dsn`: `planes` and `keepouts` (drop them so Freerouting can
  place vias there), `protect_nets`, `free_existing` and `layer_rules`.
- `import_specctra_session`: wires may end on existing same-net tracks and
  vias in add mode; `nets` and `exclude_nets` import part of a session.
- `autoroute_board` (`integration`): one-call autorouting with
  KiCadRoutingTools: escape fan-out of fine-pitch parts, several net orderings
  in parallel scored by KiCad's DRC, the best result added as one undo step.
- `route_board_native` (`integration`, experimental): Konnect's own grid
  router with negotiated-congestion repair, writing to a separate file.
  Differential pairs are routed coupled first (side-by-side via pairs,
  crossovers for twisted legs) and length-matched per pair and per channel
  (`pairs`, `pair_gap_mm`, `max_skew_mm`); `escape: "flow"` assigns the
  escapes of all pins of a fine-pitch part at once by min-cost flow.
- `audit_diff_pair_order` adds `channels`: pairs joined through series parts
  (AC-coupling capacitors) are judged by end-to-end skew, polarity followed.
- `route_specctra_dsn`: `stop_after_stale_passes` (default 7) and
  `min_improvement` stop Freerouting once it stops improving.

### Fixed (routing)

- `route_specctra_dsn` sent `max_passes` and the job timeout under setting
  names Freerouting 2.5 ignores, so its own config applied (often 2 passes).

### Measured (routing, snowCrash main board, 218 signal connections)

| Approach | Time | Left open | New DRC errors |
|---|---|---|---|
| Freerouting 2.5 | 82 s | 6 | 187 (tracks necked to 0.09 mm) |
| KiCadRoutingTools | 30 s | 10 | 5 |
| KiCadRoutingTools, escape-first | 28 s | 3 | 3 |
| `autoroute_board` (3 orderings) | 43 s | 2 | 0 |
| `route_board_native` (4 orderings) | 7 s | 0 | 0 |

Differential pairs in `route_board_native` (same board, 25 pair legs):

| Run | Time | Left open | Vias | Pair length run coupled | Worst skew, pairs routed coupled |
|---|---|---|---|---|---|
| Single nets | 7.5 s | 0 | 156 | 13 % | 7.9 mm (any pair) |
| Pairs (default) | 7.7 s | 0 | 147 | 54 % | 0.51 mm |
| Pairs, `max_skew_mm` 0.1 | 9.2 s | 0 | 147 | 50 % | 0.03 mm (7 of 8), 0.51 mm (no room) |
| Single nets, `escape: "flow"` | 4.9 s | 1 | 151 | 17 % | 6.9 mm (any pair) |

17 of 25 legs are routed by the pair stage (11 coupled, 6 short legs as two
direct tracks); 8 around the hub, USB-C and SATA bridge fall back to single
nets, and the worst channel skew (3 mm) comes from those. Flow escape gives
the best first pass and the fastest run, but not a better final result on
this board, so it is not the default.

- `list_schematic_texts`, `edit_schematic_text` and `delete_schematic_text`
  (`sch_drawing`): free text and text boxes on a sheet, by UUID. No tool could
  remove or correct a schematic note before.

### Changed

- `add_board_text` mirrors text on back layers, as KiCad does; `mirror`
  overrides. Bottom-side labels no longer have to be drawn as line art.
- `get_board_2d_view` renders the board KiCad holds open, unsaved edits
  included (`board_source: saved` for the file), so there is no need to save
  first.
- The KiCad plugin's settings dialog saves to Konnect's user folder
  (`~/Library/Application Support/konnect/settings.json` on macOS), which the
  server reads first. Reinstalling the plugin through KiCad's Plugin and
  Content Manager wiped the old plugin-folder file; an existing one is still
  read until the dialog saves.

### Fixed

- `import_svg_logo` on a live board kept only the first polygon: each filled
  shape is now its own graphic. Holes (the counter of an O, the middle of an
  A) were filled solid on both paths; outlines inside other outlines are now
  holes, with a zero-width cut in a board file.

### Verified

- On a scratch board in a separate KiCad 10.0.7: a logo with a holed square
  and a solid one came through as two graphics with the hole kept (also after
  KiCad saved it); back-side text saved with `(justify mirror)` and read
  correctly in a bottom render; a render taken before saving showed the
  unsaved logo and text, and left no files behind.
- Several KiCads: with the setting pinned to `api.sock` and eight stale
  sockets in `/tmp/kicad`, a board open in a second KiCad was found on the
  first call (0.02 s). No change was needed.

## 2026.12.3

Three analysis tools from routing a dense 4-layer board. The tool count grows
from 288 to 291.

### Added

- `find_pour_fragments` (`pcb_zones`): pieces of a copper pour cut off from
  the rest of their net, which KiCad's DRC reports only as an unconnected
  zone at the zone's origin. Lists each group with its layer, position,
  bounding box, area and pads; `add_vias` joins each group to the net's main
  pour on another layer with one through via, in one undo step.
- `audit_diff_pair_order` (`design_review`): differential pairs whose P and N
  lines swap sides between two parts, so the routed pair has to cross itself.
  Follows pairs through AC-coupling capacitors, and says when swapping two
  series parts untwists both legs next to them.
- `find_routing_blockers` (`verification`): why a pad cannot be routed. A grid
  search from the pad on every copper layer, with vias, at the net's netclass
  sizes. With room, it returns the path and the pours it would cut through;
  without, it tries moving each nearby route (a via with its tracks counts as
  one) and then pairs, and names what opens a way. When the other end of the
  net is the one boxed in, it names that end's pads.

### Verified

- `find_pour_fragments` on a scratch board in a separate KiCad 10.0.7: the
  piece KiCad's DRC reported only as "Zone [GND] on B.Cu / Zone [GND] on
  F.Cu" was found with its pad, joined with one via, and KiCad's DRC then
  reported no unconnected items and no new violations. On a routed 4-layer
  board (103 pour pieces) it found nothing cut off, matching KiCad's DRC.
- `audit_diff_pair_order` on the same 4-layer board: 22 pairs and 25 legs,
  3 twisted. Each was checked by hand against the pad positions, as were
  three legs whose routed tracks cross but whose placement is not twisted.
- `find_routing_blockers` on the same board's unconnected pads, 0.4 to 0.9 s
  each: on the dense back-side QFN it named the routing in each pin's way (for
  U3.5 the HUB_DN1_TXN via and its tracks; for USB2_DM its own partner's
  via), each confirmed against the board's copper; with finer rules it found
  U3.5 a 1.7 mm path with one via onto its pour.

## 2026.11.30

Autorouting for any board, the features 2026.11.26 listed as not implemented,
and fixes for running more than one KiCad or AI session. The tool count grows
from 271 to 288, and the toolset count from 24 to 25.

### Added: autorouting for any board

- `export_board_dsn` (`integration`): a Specctra DSN of any board: any layer
  count, parts on both sides, curved outlines and cutouts, zones as planes,
  existing routing (locked routing marked fixed). Two writers:
  - `kicad`: KiCad's own exporter, run through KiCad's Python on a private copy
    of the live board (unsaved edits included) or the saved file, with the
    `.kicad_pro` so net-class widths come through;
  - `konnect`: written by Konnect from KiCad's live data, with every pad's
    copper exactly as KiCad computes it (round pads as true circles). It works
    on KiCad 11, which removes KiCad's Python module.

  `auto` (default) uses KiCad's writer when its Python is there.
  `unrouted_nets` leaves plane nets out of the routing job.
- `import_specctra_session` (`integration`): any Specctra session onto the
  board open in KiCad, as one undo step, with no manifest. Footprints never
  move. Routing already on the board, including the fixed wiring Freerouting
  writes back, is not created twice. Refuses before changing anything when a
  net or layer is missing or the routing does not land on the board's pads
  (`skip_unknown_nets` imports the rest). `mode: "replace"` removes unlocked
  routing the session no longer has, on the nets it routes. Blind and buried
  vias keep their span; drills come from KiCad's via names. Warns when tracks
  are narrower than the project's minimum track width.
- `fanout_plane_pads` (`pcb_zones`): a short track and through via from each
  unconnected surface-mount pad of the named plane nets to the plane. The via
  goes on the plane's main filled copper as KiCad last filled it (islands cut
  off from the plane do not count; refill zones first if the fill is stale), inside the outline, clear of every other
  net. A smaller fallback via and via-in-pad can be allowed for crowded pads.
  Pads with no room are reported, not guessed.

### Added: features listed as not implemented in 2026.11.26

- `set_teardrops` (`pcb_zones`): teardrops built by KiCad's own generator.
  KiCad's API cannot switch teardrops on for pads and vias, so this works on a
  closed board: KiCad's Python sets them on a copy, kicad-cli refills it
  (which builds the teardrops and runs DRC), and the result is written back
  only if the board did not change meanwhile. KiCad keeps them current on
  every later refill. A board open in KiCad is refused with the reason.
- New toolset `pcb_annotation`: `add_dimension` (aligned, orthogonal, leader,
  centre mark, radial; KiCad measures it), `add_barcode` (QR, Micro QR, Data
  Matrix, Code 39, Code 128), `group_board_items`, `query_board_annotations`
  and `delete_board_annotation` (dissolving a group keeps its members). All on
  the live board, each one undo step, each read back.
- `add_symbol_pin`, `edit_symbol_pin`, `delete_symbol_pin`,
  `list_symbol_graphics`, `add_symbol_graphic`, `delete_symbol_graphic`
  (`library_edit`): edit a library symbol's pins (number, name, type, style,
  position, direction, length, hidden, text sizes, unit and body style) and its
  body graphics (line, polyline, rectangle, circle, arc, text; stroke and
  fill). Ambiguous pins, duplicate numbers, derived symbols, unknown units and
  stale graphic indices are refused.
- `add_footprint_pad` and `edit_footprint_pad` take chamfered rectangles
  (`chamfer_ratio`, `chamfer_corners`) and custom pads (anchor shape plus
  polygon primitives), written the way KiCad writes them.
- `export_schematic_plot` (`sch_export`): schematic DXF and PostScript, one
  file per sheet, each checked complete before any is published. KiCad 10 no
  longer plots HPGL (`kicad-cli` exits with "no longer supported"), so it is
  not offered.
- `add_schematic_image` (`sch_drawing`): embed a PNG or JPEG in a sheet, sized
  as KiCad sizes it (measured on 10.0.7); `batch_delete` removes it.
- `add_layer` adds copper layers to a board open in KiCad, live, and takes
  `copper_layer_count`.

### Changed

- Konnect finds the KiCad that holds a board. When the configured KiCad does
  not have it, the other KiCad instances of this user are asked (a second
  KiCad opens its own `api-<pid>.sock`), and the one with that exact file open
  is used and remembered. A board open in two KiCads is refused with both
  named, since a change could reach either.
- Live calls to one KiCad take turns, across every Konnect process on the
  machine (a lock file per KiCad endpoint, waited for up to 5 minutes). Two
  AI sessions, or parallel calls from one, no longer collide in KiCad.
- `save_project` takes `board` and saves that exact board in whichever KiCad
  holds it; without it, the reply names the board that was saved.
- `batch_delete` and `batch_delete_schematic_components` reply with counts
  and failures; `verbose: true` adds the UUID lists. See
  [docs/API_MIGRATIONS.md](docs/API_MIGRATIONS.md).
- Old unheld lock files are removed at startup (older than 7 days), and every
  lock is re-checked after it is taken so removal is safe. The lock directory
  had grown to tens of thousands of empty files.
- Track and arc readback carries `locked`; zone readback carries KiCad's fill.

### Performance

Measured on this machine against KiCad 10.0.7, release build unless noted.

- `search_symbols`: about 1.8 s per search (3.0 s for a rare part) to 3 to 5 ms
  after the first. Each library's symbol names are indexed once and re-read
  only when the file changes, and KiCad's path settings (`kicad_common.json`)
  are parsed once per change instead of once per library entry, which also
  speeds every tool that resolves a library path.
- `list_custom_drc_rules`: 1.2 s to under 1 ms when the rules have not changed.
  KiCad's verdict on a rules file is remembered by its exact text.
- `fanout_plane_pads`: about ten times faster (4.1 s to 0.4 s, debug build; 0.12
  s release on a 4-layer board). Plane outlines and fills are prepared once,
  and pads too far away to matter are skipped before the exact checks.
- `load_toolset` replies carry tool names, not descriptions (about 7 KB to
  0.5 KB, roughly 2,000 tokens less per load); the descriptions already arrive
  through `tools/list`. `include_descriptions` brings them back.
- `query_traces` returns 100 tracks by default with the total and a count per
  layer (86 KB to 16 KB on a 535-track board); `limit` and `offset` page.
- Each call reuses its connection to KiCad between requests, saving 0.1 to 0.2
  ms per request.

### Fixed

- `add_layer` gave layers the wrong number for KiCad 10 (In2.Cu could take
  In1.Cu's 4) and wrote copper after the technical layers. It now uses KiCad
  10's numbers, read off KiCad's own layer table, in KiCad's order, keeps CRLF
  files CRLF, and refuses to lower the copper count.

### Verified

- Against KiCad 10.0.7, in separate scratch KiCad instances only:
  - Autorouting round trip on a 4-layer board with a round outline and parts
    on both sides, with each writer: export, Freerouting, import of 438 to 450
    tracks, fan-out, refill. KiCad DRC on the saved result has no clearance,
    short, edge or crossing errors. A second import creates nothing.
  - Konnect found a board in a second KiCad through the default socket and
    edited and saved it there; 50 edits from two Konnect processes at once all
    succeeded.
  - Dimensions of every kind, barcodes, groups (including the refusals) and
    live layer changes, read back from KiCad and from the saved file.
  - Teardrops: 175 built by KiCad on a test board, unchanged on a second run,
    removed by `remove`; DRC identical before and after.
  - Symbol and pad edits survive `kicad-cli sym upgrade` / `fp upgrade` and
    render in KiCad's SVG plots; schematic images survive `sch upgrade` and
    appear in SVG and PDF plots; DXF and PostScript plots are complete.
  - Bus aliases decide KiCad's bus membership in ERC: with no alias, DP and DM
    are flagged as not bus members; with `USB=[DP]`, only DM; with
    `USB=[DP, DM]`, neither.
- Text variables are served by KiCad's project manager, not by a PCB editor
  opened on its own (that answers `AS_UNHANDLED`), so `get_text_variables` and
  `set_text_variables` use the project file there, as designed.
- Not verified: Ctrl+Z after an import, fan-out, annotation or layer change
  (KiCad's API has no undo command, and pressing keys would reach whatever
  window is in front; each is one commit); Konnect on Windows and Linux,
  including finding KiCad's Python there.

## 2026.11.29

Fixes found while using 2026.11.26 on real boards. No tools added or removed.

### Fixed

- A request KiCad refuses as busy is sent again for up to 3 seconds. KiCad is
  briefly busy after each edit (zone refill, 3D model reload), so a quick run
  of edits used to fail at random. Found in use: 49 of 51 busy failures in two
  sessions came from runs of `delete_trace` and `set_placed_footprint_models`.
- When KiCad stays busy, the error says so and says what to do (close the open
  dialog, press Esc), instead of "KiCAD must be running with the board loaded".
- `add_wire` and `batch_add_wire` name their delete counterparts in their
  descriptions.

## 2026.11.26

First release of the community fork, continuing from upstream Konnect v0.13.0.
The registry grew from 228 to 271.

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
