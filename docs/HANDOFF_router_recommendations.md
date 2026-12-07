# Handoff: tools worth adding to Konnect (from the snowCrash routing session, 2026-12-02)

This note comes from a Claude Code session that used Konnect to route a dense 4-layer KiCad 10 board (snowCrash). During that work a prototype rip-up router was written in C++. The router itself is not ready for Konnect, but three analysis ideas from it are.

**Status (2026.12.3):** all three recommended tools are implemented: `find_pour_fragments` (1), `audit_diff_pair_order` (2) and `find_routing_blockers` (3). The router core below is still not adopted.

## Reference material (read these first)
- Prototype source: `/Users/user/Documents/KiCad/snowCrash/tools/rt_router/`
  - `rt.cpp`: the router. The useful parts are `prep()` (clearance grid), the reachability flood at the top of `astar()`, `components()` (per-net connectivity), and the `DROP` handling in `main()`.
  - `ext.py`: board extraction, including the `DROPPOUR` block that finds pour fragments without a via.
  - `NOTES.md`: the flow that worked and the environment switches.
- Example board: `/Users/user/Documents/KiCad/snowCrash/snowCrash.kicad_pcb` (4 layers, In1 = GND plane, F/B GND pour).

## Recommended tools, in build order

### 1. Ground-pour fragment repair (smallest, most useful)
- **Problem:** after routing, new tracks cut a top/bottom pour into fragments. A fragment that touches a pad but has no via or through-hole pad is reported by KiCad DRC only as a zone-to-zone "missing connection" at the zone origin, which does not say where it is.
- **Tool:** list each filled-pour polygon of a net that contains no via and no through-hole pad of that net, with its bounding box and the pads inside it. Optionally add one via per fragment.
- **How the prototype did it:** point-in-polygon over the zone's `filled_polygon` outlines against via and pad centres (`ext.py`, `DROPPOUR`), then a short stub from a pad in the fragment to the nearest legal via site.
- **Fit:** `konnect-sexp/src/board.rs` already reads filled polygons and pad sites; `konnect-core/src/tools/pcb_zones.rs` is the natural home. The read-only listing needs no IPC. Adding the via should go through the live board like the other routing tools.

### 2. Differential-pair polarity-order check (read-only)
- **Problem:** two AC-coupling capacitors of a pair were placed with P and N in the opposite order to the IC pins on both sides. Every such pair then has to cross itself through vias. This was the root cause of a congested area and no existing check flags it.
- **Tool:** for each differential pair that passes through a pair of series parts, compare the side-by-side order of P and N at each end of each leg. Report legs where the order flips.
- **Inputs needed:** a way to identify pairs (net-name suffixes `_P/_N`, `+/-`, `DP/DM`, or the netclass) and the series parts that join two pair nets.
- **Fit:** alongside the design-review audits (`design_review.rs`).

### 3. Blocker diagnosis for an unrouted pad (read-only, largest)
- **Problem:** "why can't this pin be routed?" The answer is usually two or three specific objects, such as a via at a neighbouring pad tip or a track crossing the pad's exit.
- **Tool:** given a pad or an unconnected item, flood outward on a clearance grid treating every other-net object as an obstacle, and when the reachable area is small, list the objects that bound it.
- **How the prototype did it:** `prep()` builds per-layer blocked maps at 0.05 mm; the flood in `astar()` reports the reached bounding box and the hard items within 0.75 mm of it.
- **Work needed:** port the grid and distance code to Rust, read clearance, track and via sizes from the board's rules instead of constants, and handle rounded-rectangle, oval and custom pads properly (the prototype treats everything as rectangles or circles).

## Not recommended yet: the router core
- It is hard-coded to one board: size and origin, layer roles, power islands, clearance and via sizes are constants.
- Coupled-pair routing only succeeded on some legs and relies on a self-check to reject bad geometry.
- It has no tests.
- One idea is worth keeping for later: **transactional rip-up**. Route a net, re-route whatever it displaced, and keep the change only if the count of open connections dropped; otherwise roll back. It was the only mode that improved reliably.

## Practical notes
- `cargo` was not on PATH in the session that wrote this note, so nothing was built or tested here.
- Suggested first step: implement tool 1 as a read-only listing with a fixture board and tests, then add the via-drop action.
