//! The routing grid and its occupancy maps.
//!
//! Routing happens on track centre lines that run through the centres of a
//! square grid. Every routing layer has a plane of cells, and one more plane
//! (the via plane) answers whether a through via may sit at a cell. A cell of
//! a plane is *covered* by an obstacle when a track (or via) centred there
//! would break clearance to it: obstacles are stored already grown by the
//! clearance plus half the track width (or the via radius), so the search only
//! ever tests single cells.

use super::model::{BBox, Shape};
use crate::tools::autoroute::{distance_to_segment, Point};

/// Cell index into the combined planes: `plane * cells + y * nx + x`.
pub(crate) type CellIndex = u32;

/// Geometry of the grid: where cell (0, 0) sits, the pitch and the size.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Grid {
    /// Board position of the centre of cell (0, 0).
    pub origin: Point,
    pub step: f64,
    pub nx: usize,
    pub ny: usize,
    /// Number of routing layers; the via plane comes after them.
    pub layers: usize,
}

impl Grid {
    /// A grid covering a box with a margin, its origin on a multiple of the
    /// step so that routed coordinates are round numbers.
    pub(crate) fn covering(bbox: BBox, step: f64, layers: usize) -> Self {
        let margin = 2.0 * step;
        let x0 = ((bbox.0 - margin) / step).floor() * step;
        let y0 = ((bbox.1 - margin) / step).floor() * step;
        let nx = (((bbox.2 + margin) - x0) / step).ceil() as usize + 1;
        let ny = (((bbox.3 + margin) - y0) / step).ceil() as usize + 1;
        Self {
            origin: (x0, y0),
            step,
            nx,
            ny,
            layers,
        }
    }

    /// Cells in one plane.
    pub(crate) fn cells(&self) -> usize {
        self.nx * self.ny
    }

    /// Cells in all planes (routing layers plus the via plane).
    pub(crate) fn total(&self) -> usize {
        self.cells() * (self.layers + 1)
    }

    /// The index of the via plane.
    pub(crate) fn via_plane(&self) -> usize {
        self.layers
    }

    /// Index of a cell of a plane.
    pub(crate) fn index(&self, plane: usize, x: usize, y: usize) -> CellIndex {
        (plane * self.cells() + y * self.nx + x) as CellIndex
    }

    /// Split an index into `(plane, x, y)`.
    pub(crate) fn split(&self, index: CellIndex) -> (usize, usize, usize) {
        let index = index as usize;
        let cells = self.cells();
        let (plane, cell) = (index / cells, index % cells);
        (plane, cell % self.nx, cell / self.nx)
    }

    /// Board position of a cell centre.
    pub(crate) fn centre(&self, x: usize, y: usize) -> Point {
        (
            self.origin.0 + x as f64 * self.step,
            self.origin.1 + y as f64 * self.step,
        )
    }

    /// Board position of the centre of an indexed cell.
    pub(crate) fn centre_of(&self, index: CellIndex) -> Point {
        let (_, x, y) = self.split(index);
        self.centre(x, y)
    }

    /// The nearest cell to a board point, if it is on the grid.
    pub(crate) fn nearest(&self, p: Point) -> Option<(usize, usize)> {
        let x = ((p.0 - self.origin.0) / self.step).round();
        let y = ((p.1 - self.origin.1) / self.step).round();
        (x >= 0.0 && y >= 0.0 && (x as usize) < self.nx && (y as usize) < self.ny)
            .then_some((x as usize, y as usize))
    }

    /// The cell ranges whose centres fall in a box grown by `grow`, clipped to
    /// the grid; `None` when it misses the grid.
    fn span(&self, bbox: BBox, grow: f64) -> Option<(usize, usize, usize, usize)> {
        let lo_x = ((bbox.0 - grow - self.origin.0) / self.step)
            .ceil()
            .max(0.0);
        let lo_y = ((bbox.1 - grow - self.origin.1) / self.step)
            .ceil()
            .max(0.0);
        let hi_x = ((bbox.2 + grow - self.origin.0) / self.step)
            .floor()
            .min(self.nx as f64 - 1.0);
        let hi_y = ((bbox.3 + grow - self.origin.1) / self.step)
            .floor()
            .min(self.ny as f64 - 1.0);
        (lo_x <= hi_x && lo_y <= hi_y).then_some((
            lo_x as usize,
            lo_y as usize,
            hi_x as usize,
            hi_y as usize,
        ))
    }

    /// The safety margin added to a keep-out radius so that a straight move
    /// between two free neighbouring centres also keeps clear. Along a move of
    /// length `s` a point obstacle can come closer than at either end by up to
    /// `R - sqrt(R^2 - s^2/4)`, which stays below `s^2 / (8R)`; the longest
    /// move is a diagonal, `s^2 = 2 step^2`.
    pub(crate) fn margin(&self, radius: f64) -> f64 {
        self.step * self.step / (4.0 * radius.max(self.step / 2.0)) + 0.001
    }

    /// Append every cell of a plane whose centre is closer than `radius` to
    /// a shape (by its distance function), the margin included.
    pub(crate) fn cover(
        &self,
        plane: usize,
        bbox: BBox,
        radius: f64,
        distance: impl Fn(Point) -> f64,
        out: &mut Vec<CellIndex>,
    ) {
        let limit = radius + self.margin(radius);
        let Some((x0, y0, x1, y1)) = self.span(bbox, limit) else {
            return;
        };
        for y in y0..=y1 {
            for x in x0..=x1 {
                if distance(self.centre(x, y)) < limit {
                    out.push(self.index(plane, x, y));
                }
            }
        }
    }

    /// Append every cell of a plane whose centre lies inside a shape (by its
    /// distance function) by at least a micrometre: where a track may end and
    /// still be connected to it.
    pub(crate) fn inside(
        &self,
        plane: usize,
        bbox: BBox,
        distance: impl Fn(Point) -> f64,
        out: &mut Vec<CellIndex>,
    ) {
        let Some((x0, y0, x1, y1)) = self.span(bbox, 0.0) else {
            return;
        };
        for y in y0..=y1 {
            for x in x0..=x1 {
                if distance(self.centre(x, y)) < -0.001 {
                    out.push(self.index(plane, x, y));
                }
            }
        }
    }

    /// Cover cells near a shape.
    pub(crate) fn cover_shape(
        &self,
        plane: usize,
        shape: &Shape,
        radius: f64,
        out: &mut Vec<CellIndex>,
    ) {
        self.cover(plane, shape.bbox(), radius, |p| shape.distance(p), out);
    }

    /// Cover cells near a straight segment, in pieces of at most 1 mm so a
    /// long diagonal does not scan its whole bounding box.
    pub(crate) fn cover_segment(
        &self,
        plane: usize,
        a: Point,
        b: Point,
        radius: f64,
        out: &mut Vec<CellIndex>,
    ) {
        let length = (b.0 - a.0).hypot(b.1 - a.1);
        let pieces = (length / 1.0).ceil().max(1.0) as usize;
        for piece in 0..pieces {
            let t0 = piece as f64 / pieces as f64;
            let t1 = (piece + 1) as f64 / pieces as f64;
            let p = (a.0 + t0 * (b.0 - a.0), a.1 + t0 * (b.1 - a.1));
            let q = (a.0 + t1 * (b.0 - a.0), a.1 + t1 * (b.1 - a.1));
            let bbox = (p.0.min(q.0), p.1.min(q.1), p.0.max(q.0), p.1.max(q.1));
            self.cover(plane, bbox, radius, |c| distance_to_segment(c, p, q), out);
        }
    }
}

/// Sort and de-duplicate a cell list, so that one item counts once per cell.
pub(crate) fn normalise(cells: &mut Vec<CellIndex>) {
    cells.sort_unstable();
    cells.dedup();
}

/// How many items cover each cell, as separate layers of meaning:
/// `fixed` items always block, `present` holds routes still being negotiated
/// (a cost, not a wall) and `history` remembers where negotiation fought.
#[derive(Debug, Clone)]
pub(crate) struct Occupancy {
    pub fixed: Vec<u16>,
    pub present: Vec<u8>,
    pub history: Vec<u8>,
    /// Optional via-site planes that depend on the direction of travel (a
    /// coupled pair's via pair is oriented by it): `kinds * 4` planes of one
    /// plane's cells each, indexed by [`direction_plane`]. Empty when unused.
    pub directional: Vec<u16>,
}

/// The four direction classes of the 8 grid moves: along x, along y, and
/// the two diagonals. Indexed like `search::DIRECTIONS`.
pub(crate) const DIRECTION_CLASS: [usize; 8] = [0, 0, 1, 1, 2, 3, 3, 2];

/// Index of a directional via-site plane: site `kind` for travel in
/// direction class `class`.
pub(crate) fn direction_plane(kind: usize, class: usize) -> usize {
    kind * 4 + class
}

impl Occupancy {
    /// Empty maps for a grid.
    pub(crate) fn new(grid: &Grid) -> Self {
        Self {
            fixed: vec![0; grid.total()],
            present: vec![0; grid.total()],
            history: vec![0; grid.total()],
            directional: Vec::new(),
        }
    }

    /// Count cells of the directional via-site planes.
    pub(crate) fn add_directional(&mut self, cells: &[CellIndex]) {
        for &cell in cells {
            let slot = &mut self.directional[cell as usize];
            *slot = slot.saturating_add(1);
        }
    }

    /// Stop counting cells of the directional via-site planes.
    pub(crate) fn remove_directional(&mut self, cells: &[CellIndex]) {
        for &cell in cells {
            let slot = &mut self.directional[cell as usize];
            *slot = slot.saturating_sub(1);
        }
    }

    /// Count an item's cells as fixed.
    pub(crate) fn add_fixed(&mut self, cells: &[CellIndex]) {
        for &cell in cells {
            let slot = &mut self.fixed[cell as usize];
            *slot = slot.saturating_add(1);
        }
    }

    /// Stop counting an item's cells as fixed.
    pub(crate) fn remove_fixed(&mut self, cells: &[CellIndex]) {
        for &cell in cells {
            let slot = &mut self.fixed[cell as usize];
            *slot = slot.saturating_sub(1);
        }
    }

    /// Count a negotiating route's cells.
    pub(crate) fn add_present(&mut self, cells: &[CellIndex]) {
        for &cell in cells {
            let slot = &mut self.present[cell as usize];
            *slot = slot.saturating_add(1);
        }
    }

    /// Stop counting a negotiating route's cells.
    pub(crate) fn remove_present(&mut self, cells: &[CellIndex]) {
        for &cell in cells {
            let slot = &mut self.present[cell as usize];
            *slot = slot.saturating_sub(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_indexing_round_trips() {
        let grid = Grid::covering((0.0, 0.0, 1.0, 1.0), 0.05, 2);
        assert!((grid.origin.0 / 0.05 - (grid.origin.0 / 0.05).round()).abs() < 1e-9);
        let index = grid.index(1, 7, 9);
        assert_eq!(grid.split(index), (1, 7, 9));
        let centre = grid.centre(7, 9);
        assert_eq!(grid.nearest(centre), Some((7, 9)));
        assert_eq!(grid.via_plane(), 2);
    }

    #[test]
    fn obstacle_expansion_covers_the_clearance_ring() {
        // A 1 mm pad grown by 0.16 mm: centres within 0.66 mm of its centre
        // along an axis are covered, those beyond are not.
        let grid = Grid::covering((-2.0, -2.0, 2.0, 2.0), 0.05, 1);
        let pad = Shape {
            centre: (0.0, 0.0),
            rotation_deg: 0.0,
            core: (0.5, 0.5),
            round: 0.0,
        };
        let mut cells = Vec::new();
        grid.cover_shape(0, &pad, 0.16, &mut cells);
        let covered = |p: Point| {
            let (x, y) = grid.nearest(p).unwrap();
            cells.contains(&grid.index(0, x, y))
        };
        assert!(covered((0.0, 0.0)));
        assert!(covered((0.65, 0.0)));
        assert!(!covered((0.70, 0.0)));
        // Corners are round: (0.6, 0.6) is 0.141 from the corner, inside.
        assert!(covered((0.6, 0.6)));
        assert!(!covered((0.65, 0.65)));
        let mut seg = Vec::new();
        grid.cover_segment(0, (-1.0, 1.0), (1.0, 1.0), 0.22, &mut seg);
        normalise(&mut seg);
        let (x, y) = grid.nearest((0.0, 1.2)).unwrap();
        assert!(seg.contains(&grid.index(0, x, y)));
        let (x, y) = grid.nearest((0.0, 1.25)).unwrap();
        assert!(!seg.contains(&grid.index(0, x, y)));
    }

    #[test]
    fn occupancy_counts_add_and_remove() {
        let grid = Grid::covering((0.0, 0.0, 1.0, 1.0), 0.1, 1);
        let mut occupancy = Occupancy::new(&grid);
        occupancy.add_fixed(&[3, 4]);
        occupancy.add_fixed(&[4]);
        occupancy.remove_fixed(&[4]);
        assert_eq!(occupancy.fixed[4], 1);
        occupancy.add_present(&[5]);
        occupancy.remove_present(&[5]);
        assert_eq!(occupancy.present[5], 0);
    }
}
