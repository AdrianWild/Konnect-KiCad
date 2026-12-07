//! Multi-layer octilinear A* over the routing grid.
//!
//! A state is a cell of one routing layer's plane. From a state the search
//! may step to any of the 8 neighbours on the same layer, or drop a through
//! via and continue on another routing layer at the same cell. A neighbour is
//! open when no fixed item covers it; routes still under negotiation and the
//! history of past conflicts only add cost. The search runs from many source
//! states at once (the copper already connected) to any of many target states
//! (the next pad group), so it also finds T-junctions onto existing route.

use super::grid::{direction_plane, CellIndex, Grid, Occupancy, DIRECTION_CLASS};
use std::cmp::Reverse;
use std::collections::BinaryHeap;

/// The 8 planar moves; the first four are orthogonal.
pub(crate) const DIRECTIONS: [(i32, i32); 8] = [
    (1, 0),
    (-1, 0),
    (0, 1),
    (0, -1),
    (1, 1),
    (1, -1),
    (-1, 1),
    (-1, -1),
];

/// Parent code of a source state.
const SOURCE: u8 = 62;
/// Bit set in the parent code once a state is closed.
const CLOSED: u8 = 0x80;

/// Integer costs of moves, in tenths of a grid step on the cheapest layer.
#[derive(Debug, Clone)]
pub(crate) struct CostModel {
    /// Cost of an orthogonal step on each routing layer.
    pub ortho: Vec<u32>,
    /// Cost of a diagonal step on each routing layer.
    pub diagonal: Vec<u32>,
    /// Cost of a via.
    pub via: u32,
    /// Extra cost of a 45 degree change of direction (twice that for 90).
    pub turn: u32,
    /// Cost per other route covering a cell; 0 makes such cells walls.
    pub present: u32,
    /// Cost per unit of conflict history on a cell.
    pub history: u32,
    /// Heuristic weight in percent (100 = admissible A*, more is greedier).
    pub heuristic_percent: u32,
    /// Only allow turns of 45 degrees (no 90 or 135 degree corners), as a
    /// coupled pair's centre line needs so that its offset lines stay
    /// parallel.
    pub max_turn_45: bool,
    /// A via must be entered and left in the same direction, and never be
    /// the first move: a via pair sits on a straight piece of the pair.
    pub straight_vias: bool,
    /// The direction (index into [`DIRECTIONS`]) the route is already
    /// travelling in at its sources; turns out of them are costed and
    /// limited as if the route had arrived that way.
    pub source_direction: Option<u8>,
    /// A target is only reached when arriving within 45 degrees of this
    /// direction (and not by a via).
    pub target_direction: Option<u8>,
    /// With `straight_vias`: moves that must run straight on into a via and
    /// on out of it, so that a via pair's jogs (or a crossover's swing) fit
    /// on a straight piece.
    pub via_straight_moves: u32,
    /// Straight moves needed between two turns (0: any). A coupled pair
    /// turning too tightly would bring its lines back against each other.
    pub turn_straight_moves: u32,
    /// Check a via against the occupancy's directional via-site planes of
    /// this kind (for the direction travelled into it) instead of the via
    /// plane.
    pub via_sites: Option<usize>,
}

impl CostModel {
    /// Plain costs with every shape constraint off.
    pub(crate) fn unconstrained(ortho: Vec<u32>, diagonal: Vec<u32>, via: u32, turn: u32) -> Self {
        Self {
            ortho,
            diagonal,
            via,
            turn,
            present: 0,
            history: 0,
            heuristic_percent: 100,
            max_turn_45: false,
            straight_vias: false,
            source_direction: None,
            target_direction: None,
            via_straight_moves: 0,
            turn_straight_moves: 0,
            via_sites: None,
        }
    }
}

/// What lies behind a state along its parent chain, as far as a limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Behind {
    /// A via this many moves back.
    Via(u32),
    /// The source this many moves back.
    Source(u32),
    /// At least the limit of moves with neither.
    Far,
}

/// Whether two of the 8 directions are at most 45 degrees apart.
pub(crate) fn within_45(a: u8, b: u8) -> bool {
    let (ax, ay) = DIRECTIONS[a as usize];
    let (bx, by) = DIRECTIONS[b as usize];
    ax * bx + ay * by > 0
}

/// A rectangle of cells, inclusive, that the search may not leave.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Window {
    pub x0: usize,
    pub y0: usize,
    pub x1: usize,
    pub y1: usize,
}

/// Reusable search buffers sized for one grid. States are reset lazily with
/// a generation stamp, so a search costs only what it touches.
pub(crate) struct Search {
    g: Vec<u32>,
    seen: Vec<u32>,
    parent: Vec<u8>,
    targets: Vec<u64>,
    generation: u32,
    heap: BinaryHeap<Reverse<(u32, u32, CellIndex)>>,
    /// States expanded over the life of the buffers.
    pub expanded: u64,
}

impl Search {
    /// Buffers for every track state of a grid.
    pub(crate) fn new(grid: &Grid) -> Self {
        let states = grid.cells() * grid.layers;
        Self {
            g: vec![0; states],
            seen: vec![0; states],
            parent: vec![0; states],
            targets: vec![0; states.div_ceil(64)],
            generation: 0,
            heap: BinaryHeap::new(),
            expanded: 0,
        }
    }

    fn is_target(&self, state: CellIndex) -> bool {
        self.targets[state as usize / 64] & (1 << (state % 64)) != 0
    }

    fn set_targets(&mut self, targets: &[CellIndex], on: bool) {
        for &state in targets {
            let word = &mut self.targets[state as usize / 64];
            if on {
                *word |= 1 << (state % 64);
            } else {
                *word &= !(1 << (state % 64));
            }
        }
    }

    /// Find the cheapest path from any source state to any target state,
    /// staying in the window and expanding at most `limit` states. Returns the
    /// states from source to target.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn find_path(
        &mut self,
        grid: &Grid,
        occupancy: &Occupancy,
        costs: &CostModel,
        sources: &[CellIndex],
        targets: &[CellIndex],
        window: Window,
        limit: u64,
    ) -> Option<Vec<CellIndex>> {
        if sources.is_empty() || targets.is_empty() {
            return None;
        }
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.seen.iter_mut().for_each(|s| *s = 0);
            self.generation = 1;
        }
        let generation = self.generation;
        self.heap.clear();
        self.set_targets(targets, true);
        let result = self.run(
            grid, occupancy, costs, sources, targets, window, limit, generation,
        );
        self.set_targets(targets, false);
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn run(
        &mut self,
        grid: &Grid,
        occupancy: &Occupancy,
        costs: &CostModel,
        sources: &[CellIndex],
        targets: &[CellIndex],
        window: Window,
        limit: u64,
        generation: u32,
    ) -> Option<Vec<CellIndex>> {
        let cells = grid.cells();
        let nx = grid.nx;
        let via_base = grid.via_plane() * cells;

        // Target box for the heuristic: octile distance to the nearest point
        // of the box that holds every target cell.
        let mut tb = (usize::MAX, usize::MAX, 0usize, 0usize);
        for &t in targets {
            let (_, x, y) = grid.split(t);
            tb = (tb.0.min(x), tb.1.min(y), tb.2.max(x), tb.3.max(y));
        }
        let min_ortho = costs.ortho.iter().copied().min().unwrap_or(10);
        let min_diag = costs.diagonal.iter().copied().min().unwrap_or(14);
        let heuristic = |x: usize, y: usize| -> u32 {
            let dx = tb.0.saturating_sub(x).max(x.saturating_sub(tb.2)) as u32;
            let dy = tb.1.saturating_sub(y).max(y.saturating_sub(tb.3)) as u32;
            let (big, small) = (dx.max(dy), dx.min(dy));
            let h = min_ortho * (big - small) + min_diag * small;
            (h as u64 * costs.heuristic_percent as u64 / 100) as u32
        };

        for &s in sources {
            let i = s as usize;
            if self.seen[i] == generation && self.g[i] == 0 {
                continue;
            }
            self.seen[i] = generation;
            self.g[i] = 0;
            self.parent[i] = SOURCE;
            let (_, x, y) = grid.split(s);
            self.heap.push(Reverse((heuristic(x, y), u32::MAX, s)));
        }

        let mut expanded = 0u64;
        while let Some(Reverse((_, inverse_g, state))) = self.heap.pop() {
            let i = state as usize;
            let g = u32::MAX - inverse_g;
            if self.parent[i] & CLOSED != 0 || g > self.g[i] {
                continue;
            }
            let code = self.parent[i] & !CLOSED;
            // The direction travelled into this state: its move, or the
            // given direction at a source.
            let arrived = if code == SOURCE {
                costs.source_direction.unwrap_or(SOURCE)
            } else {
                code
            };
            if self.is_target(state)
                && match costs.target_direction {
                    None => true,
                    Some(wanted) => code == SOURCE || (arrived < 8 && within_45(arrived, wanted)),
                }
                // Not while still running straight out of a via.
                && !(costs.straight_vias
                    && costs.via_straight_moves > 0
                    && matches!(
                        self.behind(grid, state, costs.via_straight_moves).0,
                        Behind::Via(m) if m < costs.via_straight_moves
                    ))
            {
                self.expanded += expanded;
                return Some(self.trace(grid, state));
            }
            self.parent[i] |= CLOSED;
            expanded += 1;
            if expanded > limit {
                break;
            }
            let layer = i / cells;
            let cell = i % cells;
            let (x, y) = (cell % nx, cell / nx);
            // Just through a via: the direction before it, which a straight
            // via must keep.
            let before_via = if costs.straight_vias && (8..SOURCE).contains(&code) {
                let below = (code as usize - 8) * cells + cell;
                Some(self.parent[below] & !CLOSED)
            } else {
                None
            };
            // Within `via_straight_moves` after a via the route runs straight
            // on; a via needs that many straight moves before it.
            let need = costs.via_straight_moves;
            let (keep_straight, straight_before) = if costs.straight_vias && need > 0 {
                let (behind, straight) = self.behind(grid, state, need);
                let keep = match behind {
                    Behind::Via(moves) if moves < need => Some(before_via.unwrap_or(arrived)),
                    _ => None,
                };
                (keep, straight && behind == Behind::Far)
            } else {
                (None, true)
            };

            // May the route turn here: far enough from its last turn.
            let may_turn = costs.turn_straight_moves == 0 || arrived >= 8 || {
                let (behind, straight) = self.behind(grid, state, costs.turn_straight_moves);
                straight
                    && match behind {
                        Behind::Far | Behind::Source(_) => true,
                        Behind::Via(moves) => moves >= costs.turn_straight_moves,
                    }
            };

            // Planar moves.
            for (direction, &(dx, dy)) in DIRECTIONS.iter().enumerate() {
                let nxp = x as i64 + dx as i64;
                let nyp = y as i64 + dy as i64;
                if nxp < window.x0 as i64
                    || nyp < window.y0 as i64
                    || nxp > window.x1 as i64
                    || nyp > window.y1 as i64
                {
                    continue;
                }
                let next = layer * cells + nyp as usize * nx + nxp as usize;
                if occupancy.fixed[next] != 0 {
                    continue;
                }
                if let Some(before) = before_via.or(keep_straight) {
                    if before != direction as u8 {
                        continue;
                    }
                }
                if costs.max_turn_45 && arrived < 8 && !within_45(arrived, direction as u8) {
                    continue;
                }
                if !may_turn && arrived < 8 && arrived != direction as u8 {
                    continue;
                }
                let mut cost = if direction < 4 {
                    costs.ortho[layer]
                } else {
                    costs.diagonal[layer]
                };
                if (arrived as usize) < 8 && arrived as usize != direction {
                    let (px, py) = DIRECTIONS[arrived as usize];
                    let dot = px * dx + py * dy;
                    cost += if dot > 0 { costs.turn } else { 3 * costs.turn };
                }
                let present = occupancy.present[next] as u32;
                if present != 0 {
                    if costs.present == 0 {
                        continue;
                    }
                    cost += present * costs.present;
                }
                cost += occupancy.history[next] as u32 * costs.history;
                self.relax(
                    next,
                    g + cost,
                    direction as u8,
                    generation,
                    &heuristic,
                    nx,
                    cells,
                );
            }

            // A through via to every other routing layer (never two vias in
            // a row at one cell).
            let via_allowed = if costs.straight_vias {
                arrived < 8 && code != SOURCE && keep_straight.is_none() && straight_before
            } else {
                !(8..SOURCE).contains(&arrived)
            };
            if grid.layers > 1 && via_allowed {
                let via = via_base + cell;
                let site_taken = match costs.via_sites {
                    Some(kind) if arrived < 8 => {
                        let plane = direction_plane(kind, DIRECTION_CLASS[arrived as usize]);
                        occupancy.directional[plane * cells + cell] != 0
                    }
                    _ => occupancy.fixed[via] != 0,
                };
                if site_taken {
                    continue;
                }
                let present = occupancy.present[via] as u32;
                if present != 0 && costs.present == 0 {
                    continue;
                }
                let cost = costs.via
                    + present * costs.present
                    + occupancy.history[via] as u32 * costs.history;
                for other in 0..grid.layers {
                    if other == layer {
                        continue;
                    }
                    let next = other * cells + cell;
                    if occupancy.fixed[next] != 0 {
                        continue;
                    }
                    self.relax(
                        next,
                        g + cost,
                        8 + layer as u8,
                        generation,
                        &heuristic,
                        nx,
                        cells,
                    );
                }
            }
        }
        self.expanded += expanded;
        None
    }

    /// Walk back from a state for up to `limit` moves: whether a via or the
    /// source comes first, and whether every move on the way had the same
    /// direction.
    fn behind(&self, grid: &Grid, state: CellIndex, limit: u32) -> (Behind, bool) {
        let cells = grid.cells();
        let mut at = state as usize;
        let mut moves = 0u32;
        let mut direction = None;
        let mut straight = true;
        loop {
            let code = self.parent[at] & !CLOSED;
            if code == SOURCE {
                return (Behind::Source(moves), straight);
            }
            if code >= 8 {
                return (Behind::Via(moves), straight);
            }
            if moves >= limit {
                return (Behind::Far, straight);
            }
            match direction {
                None => direction = Some(code),
                Some(d) if d != code => straight = false,
                _ => {}
            }
            let (dx, dy) = DIRECTIONS[code as usize];
            let cell = at % cells;
            let x = (cell % grid.nx) as i64 - dx as i64;
            let y = (cell / grid.nx) as i64 - dy as i64;
            at = (at / cells) * cells + y as usize * grid.nx + x as usize;
            moves += 1;
        }
    }

    /// Record a cheaper way to reach a state and queue it.
    #[allow(clippy::too_many_arguments)]
    fn relax(
        &mut self,
        next: usize,
        g: u32,
        code: u8,
        generation: u32,
        heuristic: &impl Fn(usize, usize) -> u32,
        nx: usize,
        cells: usize,
    ) {
        if self.seen[next] == generation && (self.parent[next] & CLOSED != 0 || g >= self.g[next]) {
            return;
        }
        self.seen[next] = generation;
        self.g[next] = g;
        self.parent[next] = code;
        let cell = next % cells;
        let f = g.saturating_add(heuristic(cell % nx, cell / nx));
        self.heap
            .push(Reverse((f, u32::MAX - g, next as CellIndex)));
    }

    /// Walk the parent codes back from a reached target to its source.
    fn trace(&self, grid: &Grid, target: CellIndex) -> Vec<CellIndex> {
        let cells = grid.cells();
        let mut path = vec![target];
        let mut state = target as usize;
        loop {
            let code = self.parent[state] & !CLOSED;
            if code == SOURCE {
                break;
            }
            let layer = state / cells;
            let cell = state % cells;
            state = if code < 8 {
                let (dx, dy) = DIRECTIONS[code as usize];
                let x = (cell % grid.nx) as i64 - dx as i64;
                let y = (cell / grid.nx) as i64 - dy as i64;
                layer * cells + y as usize * grid.nx + x as usize
            } else {
                (code as usize - 8) * cells + cell
            };
            debug_assert!(state != layer * cells + cell);
            path.push(state as CellIndex);
        }
        path.reverse();
        path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn costs(layers: usize) -> CostModel {
        CostModel::unconstrained(vec![10; layers], vec![14; layers], 100, 1)
    }

    fn whole(grid: &Grid) -> Window {
        Window {
            x0: 0,
            y0: 0,
            x1: grid.nx - 1,
            y1: grid.ny - 1,
        }
    }

    #[test]
    fn finds_a_straight_and_a_diagonal_path() {
        let grid = Grid::covering((0.0, 0.0, 2.0, 2.0), 0.1, 1);
        let occupancy = Occupancy::new(&grid);
        let mut search = Search::new(&grid);
        let path = search
            .find_path(
                &grid,
                &occupancy,
                &costs(1),
                &[grid.index(0, 2, 2)],
                &[grid.index(0, 12, 2)],
                whole(&grid),
                100_000,
            )
            .unwrap();
        assert_eq!(path.len(), 11);
        let path = search
            .find_path(
                &grid,
                &occupancy,
                &costs(1),
                &[grid.index(0, 2, 2)],
                &[grid.index(0, 8, 8)],
                whole(&grid),
                100_000,
            )
            .unwrap();
        assert_eq!(path.len(), 7, "a pure diagonal");
    }

    #[test]
    fn goes_around_a_wall_and_uses_a_via_when_walled_in() {
        let grid = Grid::covering((0.0, 0.0, 2.0, 2.0), 0.1, 2);
        let mut occupancy = Occupancy::new(&grid);
        // A wall across the whole of layer 0 at x = 10.
        let wall: Vec<CellIndex> = (0..grid.ny).map(|y| grid.index(0, 10, y)).collect();
        occupancy.add_fixed(&wall);
        let mut search = Search::new(&grid);
        let source = [grid.index(0, 4, 10)];
        let target = [grid.index(0, 16, 10)];
        let path = search
            .find_path(
                &grid,
                &occupancy,
                &costs(2),
                &source,
                &target,
                whole(&grid),
                1_000_000,
            )
            .unwrap();
        let layers: Vec<usize> = path.iter().map(|&s| grid.split(s).0).collect();
        assert!(layers.contains(&1), "crossed the wall on layer 1");
        let vias = layers.windows(2).filter(|w| w[0] != w[1]).count();
        assert_eq!(vias, 2);
        // With vias forbidden everywhere there is no way through.
        let vias_blocked: Vec<CellIndex> = (0..grid.cells())
            .map(|c| (grid.via_plane() * grid.cells() + c) as CellIndex)
            .collect();
        occupancy.add_fixed(&vias_blocked);
        assert!(search
            .find_path(
                &grid,
                &occupancy,
                &costs(2),
                &source,
                &target,
                whole(&grid),
                1_000_000
            )
            .is_none());
    }

    #[test]
    fn present_routes_cost_instead_of_block_when_negotiating() {
        let grid = Grid::covering((0.0, 0.0, 2.0, 2.0), 0.1, 1);
        let mut occupancy = Occupancy::new(&grid);
        let wall: Vec<CellIndex> = (0..grid.ny).map(|y| grid.index(0, 10, y)).collect();
        occupancy.add_present(&wall);
        let mut search = Search::new(&grid);
        let source = [grid.index(0, 4, 10)];
        let target = [grid.index(0, 16, 10)];
        assert!(search
            .find_path(
                &grid,
                &occupancy,
                &costs(1),
                &source,
                &target,
                whole(&grid),
                1_000_000
            )
            .is_none());
        let mut negotiating = costs(1);
        negotiating.present = 50;
        assert!(search
            .find_path(
                &grid,
                &occupancy,
                &negotiating,
                &source,
                &target,
                whole(&grid),
                1_000_000
            )
            .is_some());
    }

    #[test]
    fn respects_the_window() {
        let grid = Grid::covering((0.0, 0.0, 2.0, 2.0), 0.1, 1);
        let mut occupancy = Occupancy::new(&grid);
        // Wall with a gap at y = 18, outside a window that stops at y = 15.
        let wall: Vec<CellIndex> = (0..grid.ny)
            .filter(|&y| y != 18)
            .map(|y| grid.index(0, 10, y))
            .collect();
        occupancy.add_fixed(&wall);
        let mut search = Search::new(&grid);
        let source = [grid.index(0, 4, 10)];
        let target = [grid.index(0, 16, 10)];
        let window = Window {
            x0: 0,
            y0: 0,
            x1: grid.nx - 1,
            y1: 15,
        };
        assert!(search
            .find_path(
                &grid,
                &occupancy,
                &costs(1),
                &source,
                &target,
                window,
                1_000_000
            )
            .is_none());
        assert!(search
            .find_path(
                &grid,
                &occupancy,
                &costs(1),
                &source,
                &target,
                whole(&grid),
                1_000_000
            )
            .is_some());
    }
}
