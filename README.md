# Konnect (community fork)

An MCP server that lets Claude and other AI assistants design schematics and
PCBs in KiCad 10. This repository is an independent fork of
[mixelpixx/Konnect](https://github.com/mixelpixx/Konnect), continued under the
AGPL-3.0 from upstream v0.13.0. It is not affiliated with or endorsed by the
original authors.

**301 tools across 26 on-demand toolsets.** That is 73 tools and five
toolsets more than upstream v0.13.0.

Current release: **2026.12.6** · [Changelog](CHANGELOG.md)

This README covers what the fork changes. For what Konnect is, how it works
and how to set it up with an AI client, see the
[original repository](https://github.com/mixelpixx/Konnect); those instructions
apply to this fork unless a section below says otherwise.

## What this fork adds

Release 2026.11.26 added 43 tools and many options to existing ones; the
rows marked *2026.11.30* add 17 more from that release, and those marked
*2026.12.3* add 3 more from that one, and those marked *2026.12.6* add 10
more from this one. Each file-based
feature is checked by KiCad's own re-save, render, netlist, DRC or ERC; each
live-board feature was exercised against a running KiCad 10.0.7.

| Area | Added |
|---|---|
| kicad-cli exports | `export_drill` (maps, reports, Gerber drill), all ten 3D formats with geometry options, 3D render camera, design variants and text-variable overrides, extra Gerber / position / BOM / plot options, all eight netlist formats |
| kicad-cli commands | `import_pcb`, `get_board_statistics`, `run_jobset`, `upgrade_file_format`, `export_symbol_svg`, `export_footprint_svg` |
| Schematic | title block, DNP / BOM / board / simulation flags, mirroring a placed symbol, graphics and text boxes, net-class directive labels, bus aliases, net rename |
| Simulation | `run_spice_simulation`: KiCad's SPICE netlist run through ngspice |
| PCB routing | blind, buried and micro vias; arc tracks; multi-point paths; per-net routed length; list and delete vias |
| PCB zones | rule areas (keepouts), editing a zone in place, multi-layer and hatched pours, thermal and island settings |
| PCB board | graphics on any layer (non-rectangular outlines, cutouts), footprint DNP / BOM / position / lock flags, PCB title block, grid and drill origins, text variables |
| Rules | custom DRC rules (length, skew, diff-pair, via count, `disallow`, …) verified by KiCad before they are written; DRC/ERC severities; differential-pair net-class settings; markers in KiCad's DRC panel |
| Libraries | add and remove footprint pads, pad fabrication properties, delete a footprint, edit a symbol's properties, copy a symbol between libraries; *2026.11.30:* edit a symbol's pins and body graphics, chamfered and custom pads |
| Autorouting (*2026.11.30*) | `export_board_dsn` for any board (more layers, parts on the back, curved outlines, planes; KiCad's exporter, or Konnect's own for KiCad 11), `import_specctra_session` (any Freerouting session onto the open board in one undo step, footprints never moved), `fanout_plane_pads` (vias from surface-mount pads to their plane, which Freerouting does not do) |
| PCB (*2026.11.30*) | teardrops built by KiCad's own generator; dimensions, barcodes and groups; adding copper layers to an open board |
| Schematic (*2026.11.30*) | DXF and PostScript plots; embedded images |
| Design checks (*2026.12.3*) | `find_pour_fragments` (pour pieces cut off from their net, located, and joined with one via each), `audit_diff_pair_order` (differential pairs that must cross themselves, and the series parts to swap), `find_routing_blockers` (why a pad cannot be routed: the route to move, or a path if there is room) |
| Routing (*2026.12.6*) | `autoroute_board` (one-call autorouting with KiCadRoutingTools: escape fan-out, several net orderings scored by DRC, the best added in one undo step), `route_board_native` (experimental: Konnect's own router, with coupled and length-matched differential pairs, to a separate file), `edit_routing`, `find_via_sites` and `tune_pair_length` (new toolset `pcb_routing_edit`) |
| Checks (*2026.12.6*) | `audit_return_paths` (fast nets over plane gaps and splits), `check_board_link` (two connectors on two boards compared pin by pin) |
| Schematic text (*2026.12.6*) | `list_schematic_texts`, `edit_schematic_text`, `delete_schematic_text` |
| Several KiCads and AI sessions (*2026.11.30*) | Konnect finds the KiCad that has the board open, and live calls to one KiCad take turns across sessions |

Also in this release:

- **Behaviour changes** to a few existing tools, listed in
  [docs/API_MIGRATIONS.md](docs/API_MIGRATIONS.md).
- **Performance:** bulk footprint-flag edits and schematic rotate, move and
  mirror are faster. *2026.11.30:* repeat symbol searches take milliseconds
  instead of seconds, custom DRC rules list instantly when unchanged, plane
  fan-out is about ten times faster, and `load_toolset` and `query_traces`
  send much smaller replies. *2026.12.6:* `route_specctra_dsn` sends
  settings Freerouting 2.5 actually honours and stops once it stops
  improving (`stop_after_stale_passes`, default 7): about 82 s to 65 s on
  the board below, with the same result. Figures are in the
  [changelog](CHANGELOG.md).
- **Limits:** teardrops need the board closed in KiCad (its API cannot set
  them); schematic HPGL plots are gone from KiCad 10. The changelog lists
  everything that was and was not verified.

### Autorouting benchmark

A dense 4-layer board (218 signal connections, 25 differential-pair legs,
signals on F.Cu, In2.Cu and B.Cu), each router started from the same
unrouted board and scored by KiCad's DRC. "New DRC errors" excludes the six
the placed board already has.

| Router | Time | Left open | New DRC errors |
|---|---|---|---|
| Freerouting 2.5, via `route_specctra_dsn` | 65 s | 6 | 187 (tracks necked below the minimum width) |
| KiCadRoutingTools, plain | 30 s | 10 | 5 |
| KiCadRoutingTools, escape fan-out first | 28 s | 3 | 3 |
| `autoroute_board` (3 orderings, best kept) | 40 s | 2 | 0 |
| `route_board_native` (4 orderings) | 8 s | 0 | 0 |

Differential pairs in `route_board_native` on the same board:

| Version | Legs coupled / direct / single nets | Worst pair skew | Worst channel skew |
|---|---|---|---|
| Pairs routed as single nets | 0 / 0 / 25 | 7.9 mm | 8.2 mm |
| 2026.12.6 | 11 / 6 / 8 | 3.0 mm | 3.1 mm |
| Next release (unreleased) | 15 / 2 / 8 | 1.0 mm | 0.5 mm |

Min-cost-flow escape routing (`escape: "flow"`) gave the fastest run
(4.9 s) but left one connection open, so it is not the default.
`route_board_native` is experimental: it writes to a separate file and uses
one track width for all nets other than pairs.

Every tool, by toolset, is in [tool-directory.md](tool-directory.md).

## Install

Requires KiCad 10. The released package is built for macOS on Apple Silicon
only; on other platforms, build from source.

**KiCad plugin (macOS, Apple Silicon)**

1. Download `konnect-pcm-v2026.12.6-macos.zip` from this repository's Releases
   page.
2. In KiCad, open **Plugin and Content Manager → Install from File** and select
   the zip.
3. Restart KiCad.

**Build from source**

```bash
# Needs Rust, protoc and cmake.
# macOS: brew install protobuf cmake
cargo build --release -p konnect
```

The server is `target/release/konnect`. Register it with your AI client as the
original repository describes, then run `konnect init` to install the bundled
skills, agents and hooks. After upgrading the binary, run `konnect init` again:
the guidance files are not updated automatically.

`run_spice_simulation` needs [ngspice](https://ngspice.sourceforge.io) on the
`PATH` (macOS: `brew install ngspice`). Everything else needs only KiCad.

## Versioning

Releases are numbered by date, `YYYY.M.D`, so `2026.11.26` is the release of
26 November 2026. The reasons and rules are in
[docs/TESTING_AND_RELEASE.md](docs/TESTING_AND_RELEASE.md#versioning).

## Documentation

| Document | What it covers |
|---|---|
| [CHANGELOG.md](CHANGELOG.md) | Everything added, changed and fixed in this fork, and what was verified |
| [docs/API_MIGRATIONS.md](docs/API_MIGRATIONS.md) | Argument and behaviour changes to existing tools |
| [tool-directory.md](tool-directory.md) | Every tool, by toolset |
| [docs/KICAD_INTEGRATION.md](docs/KICAD_INTEGRATION.md) | How each tool reaches KiCad, and KiCad 10.0.7 behaviours found in testing |
| [docs/TROUBLESHOOTING.md](docs/TROUBLESHOOTING.md) | Common problems |
| [DEV.md](DEV.md) · [CONTRIBUTING.md](CONTRIBUTING.md) | Code layout, tests and how to contribute |

## Upstream

Konnect was created by its original authors at
[mixelpixx/Konnect](https://github.com/mixelpixx/Konnect), which is archived at
v0.13.0. Links in this repository's documents to upstream issues, pull requests
and releases refer to that archived project and are kept as history.

## License

[GNU AGPL-3.0](LICENSE). You may use Konnect freely, for any purpose, and the
designs you make with it are yours. If you distribute it, modified or not, or
let other people use a modified version over a network, you must make the
matching source available to them under the same license. This fork offers no
commercial license.
