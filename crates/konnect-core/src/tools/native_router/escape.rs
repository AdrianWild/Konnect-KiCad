//! Escape planning for fine-pitch parts (QFN/DFN, pitch 0.5 mm or less) as an
//! assignment problem solved by min-cost flow.
//!
//! Escaping pins one at a time (a straight stub out of each pad) lets an
//! early escape block a later one. Here all pins of one side of a part are
//! escaped at once. Each pin may take one *escape slot*:
//!
//! * a point on a ring line parallel to the pad row, a little outside it, at
//!   one of several lateral positions spaced one track pitch apart: the pin
//!   leaves its pad straight out and turns 45 degrees towards the slot (or
//!   runs straight to the slot in line with it);
//! * or a via just outside the pad row (two staggered rings), dropping to
//!   another routing layer.
//!
//! Every slot holds one pin (capacity 1). The cost of a pin taking a slot is
//! the sideways shift and a via's price, less a bonus for shifting towards
//! the pin's net targets. A min-cost flow (source -> pin -> slot -> sink, unit
//! capacities, successive shortest paths) picks the cheapest set of escapes.
//! The chosen escapes are then turned into grid paths and checked with exact
//! geometry against the board and each other; any that breaks a rule is
//! dropped, so a pin without an escape is simply routed from its pad.

use super::check;
use super::grid::{CellIndex, Grid, Occupancy};
use super::model::Board;
use super::planner::{NewTrack, NewVia, Rules};
use crate::tools::autoroute::Point;
use std::collections::BTreeMap;

/// Largest centre-to-centre pitch of a part treated as fine pitch, mm.
const FINE_PITCH_MM: f64 = 0.55;
/// Fewest pads a part needs to be escaped this way.
const MIN_PADS: usize = 6;
/// Sideways slots each pin may reach, each way, in track pitches.
const MAX_SHIFT_PITCHES: i64 = 2;

/// Costs of the assignment, in arbitrary units.
const SHIFT_COST: i64 = 10;
const TOWARDS_TARGET_BONUS: i64 = 6;
const VIA_COST: i64 = 40;

/// Minimum-cost assignment of rows to columns: `costs[row][column]` is the
/// cost of that pairing, `None` when not allowed. Every column takes at most
/// one row; a row may stay unassigned (at no cost) when it has no column
/// left, but the flow assigns as many rows as it can, cheapest first.
/// Returns each row's column.
///
/// Successive shortest paths on the network source -> row -> column -> sink
/// with unit capacities: each round finds the cheapest augmenting path by
/// Bellman-Ford (costs on reverse edges are negative) and pushes one unit.
pub(crate) fn min_cost_assignment(costs: &[Vec<Option<i64>>]) -> Vec<Option<usize>> {
    let rows = costs.len();
    let columns = costs.iter().map(Vec::len).max().unwrap_or(0);
    // Nodes: 0 source, 1..=rows rows, then columns, then the sink.
    let sink = 1 + rows + columns;
    let nodes = sink + 1;
    // Edges as (to, capacity, cost); edge i's reverse is i ^ 1.
    let mut to = Vec::new();
    let mut capacity = Vec::new();
    let mut cost = Vec::new();
    let mut adjacent: Vec<Vec<usize>> = vec![Vec::new(); nodes];
    let mut add = |a: usize, b: usize, c: i64, adjacent: &mut Vec<Vec<usize>>| {
        adjacent[a].push(to.len());
        to.push(b);
        capacity.push(1i32);
        cost.push(c);
        adjacent[b].push(to.len());
        to.push(a);
        capacity.push(0);
        cost.push(-c);
    };
    for (row, line) in costs.iter().enumerate() {
        add(0, 1 + row, 0, &mut adjacent);
        for (column, c) in line.iter().enumerate() {
            if let Some(c) = c {
                add(1 + row, 1 + rows + column, *c, &mut adjacent);
            }
        }
    }
    for column in 0..columns {
        add(1 + rows + column, sink, 0, &mut adjacent);
    }
    loop {
        // Bellman-Ford from the source over edges with capacity left.
        let mut distance = vec![i64::MAX; nodes];
        let mut via_edge = vec![usize::MAX; nodes];
        distance[0] = 0;
        let mut changed = true;
        while changed {
            changed = false;
            for node in 0..nodes {
                if distance[node] == i64::MAX {
                    continue;
                }
                for &edge in &adjacent[node] {
                    if capacity[edge] > 0 && distance[node] + cost[edge] < distance[to[edge]] {
                        distance[to[edge]] = distance[node] + cost[edge];
                        via_edge[to[edge]] = edge;
                        changed = true;
                    }
                }
            }
        }
        if distance[sink] == i64::MAX {
            break;
        }
        // Push one unit along the path.
        let mut node = sink;
        while node != 0 {
            let edge = via_edge[node];
            capacity[edge] -= 1;
            capacity[edge ^ 1] += 1;
            node = to[edge ^ 1];
        }
    }
    (0..rows)
        .map(|row| {
            adjacent[1 + row].iter().find_map(|&edge| {
                let target = to[edge];
                (edge % 2 == 0 && target > rows && target < sink && capacity[edge] == 0)
                    .then(|| target - 1 - rows)
            })
        })
        .collect()
}

/// A pin asking for an escape.
#[derive(Debug, Clone)]
pub(crate) struct EscapeRequest {
    /// Index into the board's pads.
    pub pad: usize,
    /// Cells of the pin's own net's copper in the fixed map (free to it).
    pub lift: Vec<CellIndex>,
}

/// One way out for a pin: the polyline in mm, and the routing plane it
/// changes to through a via at its end, if any.
#[derive(Debug, Clone)]
struct Slot {
    points: Vec<Point>,
    via_to: Option<usize>,
}

/// Cells from one cell to another by octilinear steps: diagonal while both
/// coordinates differ, then straight.
fn cells_between(
    grid: &Grid,
    plane: usize,
    a: (usize, usize),
    b: (usize, usize),
) -> Vec<CellIndex> {
    let (mut x, mut y) = (a.0 as i64, a.1 as i64);
    let mut cells = Vec::new();
    while (x, y) != (b.0 as i64, b.1 as i64) {
        x += (b.0 as i64 - x).signum();
        y += (b.1 as i64 - y).signum();
        cells.push(grid.index(plane, x as usize, y as usize));
    }
    cells
}

/// The grid path of a slot from its pad's cell, or `None` when a point is
/// off the grid.
fn slot_cells(grid: &Grid, plane: usize, slot: &Slot) -> Option<Vec<CellIndex>> {
    let first = grid.nearest(slot.points[0])?;
    let mut cells = vec![grid.index(plane, first.0, first.1)];
    let mut at = first;
    for &p in &slot.points[1..] {
        let next = grid.nearest(p)?;
        cells.extend(cells_between(grid, plane, at, next));
        at = next;
    }
    if let Some(other) = slot.via_to {
        cells.push(grid.index(other, at.0, at.1));
    }
    Some(cells)
}

/// Plan the escapes of every fine-pitch part among the requests. Returns,
/// per request that got one, its grid path from inside the pad outwards.
pub(crate) fn flow_escapes(
    board: &Board,
    grid: &Grid,
    rules: &Rules,
    routing: &[usize],
    base: &Occupancy,
    requests: &[EscapeRequest],
) -> Vec<(usize, Vec<CellIndex>)> {
    let pitch = rules.track + rules.clearance;
    // Requests by part, for parts that are fine pitch.
    let mut by_part: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (i, request) in requests.iter().enumerate() {
        by_part
            .entry(board.pads[request.pad].footprint)
            .or_default()
            .push(i);
    }
    let mut chosen: Vec<(usize, Slot, usize)> = Vec::new();
    for (&footprint, members) in &by_part {
        let part_pads: Vec<usize> = (0..board.pads.len())
            .filter(|&p| board.pads[p].footprint == footprint && board.pads[p].smd)
            .collect();
        if part_pads.len() < MIN_PADS {
            continue;
        }
        let closest = part_pads
            .iter()
            .flat_map(|&a| {
                part_pads
                    .iter()
                    .filter(move |&&b| b != a)
                    .map(move |&b| (a, b))
            })
            .map(|(a, b)| {
                let (p, q) = (board.pads[a].shape.centre, board.pads[b].shape.centre);
                (p.0 - q.0).hypot(p.1 - q.1)
            })
            .fold(f64::INFINITY, f64::min);
        if closest > FINE_PITCH_MM {
            continue;
        }
        // Sides of the part: pins grouped by the way out of their pad.
        let mut sides: BTreeMap<(i32, i32), Vec<usize>> = BTreeMap::new();
        for &i in members {
            let pad = &board.pads[requests[i].pad];
            if !pad.shape.axis_aligned() {
                continue;
            }
            let (hx, hy) = pad.shape.board_half();
            let axis = if hx >= 1.2 * hy {
                (1, 0)
            } else if hy >= 1.2 * hx {
                (0, 1)
            } else {
                continue;
            };
            let outward = (pad.shape.centre.0 - pad.footprint_centre.0) * axis.0 as f64
                + (pad.shape.centre.1 - pad.footprint_centre.1) * axis.1 as f64;
            if outward.abs() < 1e-6 {
                continue;
            }
            let sign = outward.signum() as i32;
            sides
                .entry((axis.0 * sign, axis.1 * sign))
                .or_default()
                .push(i);
        }
        for (&(ox, oy), pins) in &sides {
            let out = (ox as f64, oy as f64);
            let across = (-out.1, out.0);
            let centre = board.pads[requests[pins[0]].pad].footprint_centre;
            let along = |p: Point| (p.0 - centre.0) * out.0 + (p.1 - centre.1) * out.1;
            let lateral = |p: Point| (p.0 - centre.0) * across.0 + (p.1 - centre.1) * across.1;
            let at = |a: f64, l: f64| {
                (
                    centre.0 + out.0 * a + across.0 * l,
                    centre.1 + out.1 * a + across.1 * l,
                )
            };
            // Just outside the row: past the farthest pad edge by a clearance
            // and half a track.
            let row_edge = pins
                .iter()
                .map(|&i| {
                    let pad = &board.pads[requests[i].pad];
                    let (hx, hy) = pad.shape.board_half();
                    along(pad.shape.centre) + out.0.abs() * hx + out.1.abs() * hy
                })
                .fold(f64::NEG_INFINITY, f64::max);
            let exit = row_edge + rules.clearance + rules.track / 2.0;
            let shift_room = MAX_SHIFT_PITCHES as f64 * pitch;
            let ring = exit + shift_room;
            let via_ring = row_edge + rules.clearance + rules.via_size / 2.0;
            let via_ring_far = via_ring + rules.via_size + rules.clearance;
            // Slot positions on the ring, one track pitch apart.
            let laterals: Vec<f64> = pins
                .iter()
                .map(|&i| lateral(board.pads[requests[i].pad].shape.centre))
                .collect();
            let low = laterals.iter().copied().fold(f64::INFINITY, f64::min) - shift_room;
            let high = laterals.iter().copied().fold(f64::NEG_INFINITY, f64::max) + shift_room;
            let ring_slots = ((high - low) / pitch).floor() as usize + 1;
            let ring_lateral = |k: usize| low + k as f64 * pitch;
            // Columns: ring slots, then two via slots per pin.
            let mut slots: Vec<Slot> = Vec::new();
            let mut costs: Vec<Vec<Option<i64>>> = vec![Vec::new(); pins.len()];
            let mut column_of_ring = vec![usize::MAX; ring_slots];
            for (k, slot_index) in column_of_ring.iter_mut().enumerate() {
                *slot_index = slots.len();
                slots.push(Slot {
                    points: vec![at(ring, ring_lateral(k))],
                    via_to: None,
                });
            }
            for (row, &i) in pins.iter().enumerate() {
                let pad = &board.pads[requests[i].pad];
                let Some(plane) = routing.iter().position(|&l| pad.layers & (1 << l) != 0) else {
                    continue;
                };
                let own = &requests[i].lift;
                let blocked = |cell: CellIndex| {
                    let lo = own.partition_point(|&c| c < cell);
                    let hi = own.partition_point(|&c| c <= cell);
                    base.fixed[cell as usize] as usize > hi - lo
                };
                // The pin's net targets: the nearest pad of its net elsewhere.
                let target = board
                    .pads
                    .iter()
                    .filter(|other| {
                        other.footprint != footprint && other.net.is_some() && other.net == pad.net
                    })
                    .map(|other| other.shape.centre)
                    .min_by(|a, b| {
                        let d =
                            |p: &Point| (p.0 - pad.shape.centre.0).hypot(p.1 - pad.shape.centre.1);
                        d(a).total_cmp(&d(b))
                    });
                let towards = target.map_or(0.0, |t| lateral(t) - laterals[row]);
                let start = pad.shape.centre;
                let mut row_costs = vec![None; slots.len()];
                // Ring slots within reach: straight out, then 45 degrees across.
                for k in 0..ring_slots {
                    let shift = ring_lateral(k) - laterals[row];
                    if shift.abs() > shift_room + 1e-9 {
                        continue;
                    }
                    let path = vec![
                        start,
                        at(ring - shift.abs(), laterals[row]),
                        at(ring, ring_lateral(k)),
                    ];
                    let slot = Slot {
                        points: path,
                        via_to: None,
                    };
                    let Some(cells) = slot_cells(grid, plane, &slot) else {
                        continue;
                    };
                    if cells.iter().skip(1).any(|&c| blocked(c)) {
                        continue;
                    }
                    let pitches = (shift / pitch).round() as i64;
                    let mut cost = SHIFT_COST * pitches.abs();
                    if towards * shift > 0.0 {
                        cost -= TOWARDS_TARGET_BONUS * pitches.abs().min(1);
                    }
                    // The slot is shared; each pin's own polyline to it is
                    // rebuilt once the assignment is made.
                    row_costs[column_of_ring[k]] = Some(cost);
                }
                // Via slots: straight out to one of two staggered rings and
                // down to the nearest other routing layer.
                for ring_at in [via_ring, via_ring_far] {
                    let others: Vec<usize> = (0..routing.len()).filter(|&p| p != plane).collect();
                    let Some(&other) = others.first() else {
                        continue;
                    };
                    let slot = Slot {
                        points: vec![start, at(ring_at, laterals[row])],
                        via_to: Some(other),
                    };
                    let Some(cells) = slot_cells(grid, plane, &slot) else {
                        continue;
                    };
                    let via_cell = grid.via_plane() * grid.cells()
                        + (cells[cells.len() - 2] as usize % grid.cells());
                    if cells.iter().skip(1).any(|&c| blocked(c)) || blocked(via_cell as CellIndex) {
                        continue;
                    }
                    row_costs.push(Some(VIA_COST));
                    slots.push(slot);
                    for other_row in costs.iter_mut() {
                        other_row.push(None);
                    }
                }
                costs[row] = row_costs;
            }
            let width = slots.len();
            for line in costs.iter_mut() {
                line.resize(width, None);
            }
            let assignment = min_cost_assignment(&costs);
            for (row, column) in assignment.iter().enumerate() {
                let Some(column) = *column else { continue };
                let i = pins[row];
                let pad = &board.pads[requests[i].pad];
                let Some(plane) = routing.iter().position(|&l| pad.layers & (1 << l) != 0) else {
                    continue;
                };
                let mut slot = slots[column].clone();
                if slot.via_to.is_none() {
                    // The ring slot's own polyline from this pin.
                    let target_lateral = lateral(slot.points[slot.points.len() - 1]);
                    let shift = target_lateral - laterals[row];
                    slot.points = vec![
                        pad.shape.centre,
                        at(ring - shift.abs(), laterals[row]),
                        at(ring, target_lateral),
                    ];
                }
                chosen.push((i, slot, plane));
            }
        }
    }

    // Exact check of all chosen escapes together; drop every one that
    // breaks a rule, until none does.
    let mut keep: Vec<bool> = vec![true; chosen.len()];
    loop {
        let mut tracks = Vec::new();
        let mut vias = Vec::new();
        let mut paths: Vec<Option<Vec<CellIndex>>> = Vec::with_capacity(chosen.len());
        for (c, (i, slot, plane)) in chosen.iter().enumerate() {
            let cells = keep[c].then(|| slot_cells(grid, *plane, slot)).flatten();
            if let Some(cells) = &cells {
                let net = board.pads[requests[*i].pad].net.clone().unwrap_or_default();
                let layer = board.copper[routing[*plane]].clone();
                let points = path_points(grid, cells);
                for w in points.windows(2) {
                    tracks.push(NewTrack {
                        net: net.clone(),
                        layer: layer.clone(),
                        start: w[0],
                        end: w[1],
                        width: rules.track,
                    });
                }
                if slot.via_to.is_some() {
                    vias.push(NewVia {
                        net,
                        at: *points.last().expect("a path"),
                        size: rules.via_size,
                        drill: rules.via_drill,
                    });
                }
            }
            paths.push(cells);
        }
        let violations = check::check(board, rules, &tracks, &vias);
        if violations.is_empty() {
            return chosen
                .iter()
                .zip(paths)
                .filter_map(|((i, _, _), cells)| Some((*i, cells?)))
                .collect();
        }
        // Drop the escapes of the nets involved.
        let mut dropped = false;
        for v in &violations {
            for (c, (i, _, _)) in chosen.iter().enumerate() {
                let net = board.pads[requests[*i].pad].net.as_deref();
                if keep[c] && (net == Some(v.net.as_str()) || net == v.other_net.as_deref()) {
                    keep[c] = false;
                    dropped = true;
                }
            }
        }
        if !dropped {
            return Vec::new();
        }
    }
}

/// The corner points of a grid path on one plane (its cell centres where the
/// direction changes), up to any via.
fn path_points(grid: &Grid, cells: &[CellIndex]) -> Vec<Point> {
    let plane = grid.split(cells[0]).0;
    let flat: Vec<Point> = cells
        .iter()
        .take_while(|&&c| grid.split(c).0 == plane)
        .map(|&c| grid.centre_of(c))
        .collect();
    let mut points = vec![flat[0]];
    for k in 1..flat.len() {
        let last = *points.last().expect("one point");
        let next = flat[k];
        if k + 1 < flat.len() {
            let after = flat[k + 1];
            let d1 = (next.0 - last.0, next.1 - last.1);
            let d2 = (after.0 - next.0, after.1 - next.1);
            if (d1.0 * d2.1 - d1.1 * d2.0).abs() < 1e-12 && d1.0 * d2.0 + d1.1 * d2.1 > 0.0 {
                continue;
            }
        }
        points.push(next);
    }
    points
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assignment_takes_the_cheapest_set_and_one_row_per_column() {
        // Two rows both prefer column 0; the cheaper total gives row 0 its
        // second choice.
        let costs = vec![vec![Some(1), Some(2), None], vec![Some(1), Some(10), None]];
        assert_eq!(min_cost_assignment(&costs), vec![Some(1), Some(0)]);
        // A row with no allowed column stays unassigned.
        let costs = vec![vec![Some(3)], vec![None], vec![Some(1)]];
        assert_eq!(min_cost_assignment(&costs), vec![None, None, Some(0)]);
        // A longer augmenting path: row 2 can only take column 0, so row 0
        // moves to column 1 and row 1 to column 2.
        let costs = vec![
            vec![Some(0), Some(5), None],
            vec![None, Some(0), Some(5)],
            vec![Some(0), None, None],
        ];
        assert_eq!(min_cost_assignment(&costs), vec![Some(1), Some(2), Some(0)]);
    }

    #[test]
    fn cells_between_go_diagonally_then_straight() {
        let grid = Grid::covering((0.0, 0.0, 1.0, 1.0), 0.1, 1);
        let cells = cells_between(&grid, 0, (0, 0), (3, 1));
        let xy: Vec<(usize, usize)> = cells
            .iter()
            .map(|&c| (grid.split(c).1, grid.split(c).2))
            .collect();
        assert_eq!(xy, vec![(1, 1), (2, 1), (3, 1)]);
    }

    #[test]
    fn escapes_every_pin_of_a_fine_pitch_row_without_conflicts() {
        use crate::tools::native_router::model::read_board;
        use crate::tools::native_router::planner::tests::{board_text, settings, smd};
        use crate::tools::native_router::planner::{prepare, route_all, EscapeMode};
        // Eight 0.25 x 0.8 mm pads at 0.5 mm pitch, each wired to a pad
        // further out, some to the side.
        let mut items =
            String::from(r#"(footprint "Q" (layer "F.Cu") (at 10 3) (property "Reference" "U1")"#);
        let mut nets = Vec::new();
        for i in 0..8 {
            let x = -1.75 + 0.5 * i as f64;
            items.push_str(&format!(
                r#" (pad "{i}" smd rect (at {x} 1) (size 0.25 0.8) (layers "F.Cu") (net "S{i}"))"#
            ));
            nets.push(format!("S{i}"));
        }
        items.push(')');
        for i in 0..8 {
            items.push_str(&smd(
                &format!("R{i}"),
                (3.0 + 2.0 * i as f64, 8.5),
                &format!("S{i}"),
            ));
        }
        let board = read_board(&board_text(&items)).unwrap();
        let names: Vec<&str> = nets.iter().map(String::as_str).collect();
        let mut settings = settings(&names, &["F.Cu", "B.Cu"]);
        settings.step = 0.05;
        settings.rules = Rules {
            track: 0.12,
            clearance: 0.1,
            via_size: 0.5,
            via_drill: 0.2,
            ..settings.rules
        };
        settings.escape = EscapeMode::Flow;
        let prep = prepare(&board, &settings).unwrap();
        assert_eq!(prep.stub_count, 8);
        let results = route_all(&prep, 1, 4);
        assert!(results[0].name.contains("flow"));
        assert_eq!(results[0].unrouted_total(), 0);
        assert!(check::check(
            &board,
            &settings.rules,
            &results[0].tracks,
            &results[0].vias
        )
        .is_empty());
    }
}
