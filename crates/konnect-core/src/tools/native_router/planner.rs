//! What to route and in which order, and the routing passes: a fast
//! sequential pass, negotiated-congestion repair around the failures, a final
//! sequential repair, and several net orderings run side by side.

use super::grid::{normalise, CellIndex, Grid, Occupancy};
use super::model::{BBox, Board, Shape};
use super::search::{CostModel, Search, Window};
use crate::tools::autoroute::Point;
use std::collections::{BTreeSet, HashMap};
use std::time::Instant;

/// The design rules a route must keep, in mm.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Rules {
    pub track: f64,
    pub clearance: f64,
    pub via_size: f64,
    pub via_drill: f64,
    /// Copper to board edge, and (as KiCad does) to non-plated holes.
    pub edge_clearance: f64,
    /// Copper to a hole of another net.
    pub hole_clearance: f64,
    /// Hole edge to hole edge.
    pub hole_to_hole: f64,
}

impl Rules {
    /// Half the track width.
    pub(crate) fn half_track(&self) -> f64 {
        self.track / 2.0
    }

    /// The via radius.
    pub(crate) fn via_radius(&self) -> f64 {
        self.via_size / 2.0
    }
}

/// How to run the router.
#[derive(Debug, Clone)]
pub(crate) struct Settings {
    pub rules: Rules,
    /// Grid pitch in mm.
    pub step: f64,
    /// Routing layer names, a subset of the board's copper layers.
    pub layers: Vec<String>,
    /// Nets to route; the others stay as obstacles.
    pub nets: BTreeSet<String>,
    /// How many net orderings to try, each on its own thread.
    pub orderings: usize,
    /// Negotiated-congestion rounds in the repair phase (0 skips it).
    pub negotiation_rounds: usize,
    /// How pins of fine-pitch parts escape before routing.
    pub escape: EscapeMode,
    /// The most states one connection's search may expand.
    pub expansion_limit: u64,
    /// Differential pairs, routed coupled before the single nets.
    pub pairs: super::pairs::PairSettings,
}

/// How pins of fine-pitch parts escape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EscapeMode {
    /// No escapes: every pin is routed from its pad.
    Off,
    /// A straight stub out of each fine-pitch pad, one at a time, reserved
    /// by the second half of the orderings only (orderings 5 to 8).
    LateStubs,
    /// The same straight stubs, reserved by every ordering.
    Stubs,
    /// Escapes for all pins of a part at once, by min-cost flow
    /// (`super::escape`), reserved by every ordering.
    Flow,
}

/// A straight piece of new track.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NewTrack {
    pub net: String,
    pub layer: String,
    pub start: Point,
    pub end: Point,
    pub width: f64,
}

/// A new through via.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NewVia {
    pub net: String,
    pub at: Point,
    pub size: f64,
    pub drill: f64,
}

/// Figures for one stage of one ordering.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StageStats {
    pub stage: &'static str,
    pub seconds: f64,
    /// Connections still unrouted after the stage.
    pub unrouted: usize,
    pub vias: usize,
    /// A* states expanded during the stage.
    pub expanded: u64,
}

/// What one ordering produced.
#[derive(Debug, Clone)]
pub(crate) struct OrderingResult {
    pub name: String,
    pub stages: Vec<StageStats>,
    pub tracks: Vec<NewTrack>,
    pub vias: Vec<NewVia>,
    /// Unrouted connections per net (nets with none are left out).
    pub unrouted: Vec<(String, usize)>,
}

impl OrderingResult {
    /// Total unrouted connections.
    pub(crate) fn unrouted_total(&self) -> usize {
        self.unrouted.iter().map(|(_, n)| n).sum()
    }

    /// Total length of new track in mm.
    pub(crate) fn length(&self) -> f64 {
        self.tracks
            .iter()
            .map(|t| (t.end.0 - t.start.0).hypot(t.end.1 - t.start.1))
            .sum()
    }
}

/// A short straight track reserved out of a fine-pitch pad, from a cell
/// inside the pad outwards.
#[derive(Debug, Clone)]
struct Stub {
    group: usize,
    cells: Vec<CellIndex>,
    footprint: Vec<CellIndex>,
}

/// One net to route: its pad groups and the order to join them.
#[derive(Debug, Clone)]
struct NetPlan {
    name: String,
    /// Cells this net's own copper covers in the fixed map, lifted while the
    /// net itself is routed (pads on track planes, existing tracks and vias).
    lift: Vec<CellIndex>,
    /// Terminal states of each group of already-connected pads and copper.
    groups: Vec<Vec<CellIndex>>,
    /// The group routing starts from, then the groups in the order they join
    /// the tree (Prim's minimum spanning tree over pad distances).
    root: usize,
    joins: Vec<usize>,
    stubs: Vec<Stub>,
    /// Pad boxes, for finding nets near a failure.
    pad_boxes: Vec<BBox>,
    /// Half perimeter of the box around the pads.
    span: f64,
}

/// Everything shared, read-only, by all orderings.
pub(crate) struct Prepared<'b> {
    board: &'b Board,
    pub grid: Grid,
    /// Copper layer index of each routing layer.
    pub routing: Vec<usize>,
    rules: Rules,
    /// The fixed obstacles every route starts from.
    pub base: Occupancy,
    nets: Vec<NetPlan>,
    pub costs: CostModel,
    pub expansion_limit: u64,
    escape: EscapeMode,
    /// Nets asked for that have fewer than two pads or no reachable pad cell.
    pub skipped: Vec<(String, String)>,
    /// Pads that have no cell inside them on a routing layer.
    pub unreachable_pads: Vec<String>,
    pub stub_count: usize,
}

impl Prepared<'_> {
    /// Connections to route in total.
    pub(crate) fn connection_total(&self) -> usize {
        self.nets.iter().map(|n| n.joins.len()).sum()
    }

    /// Connections to route, per net name.
    pub(crate) fn connections_by_net(&self) -> std::collections::BTreeMap<String, usize> {
        self.nets
            .iter()
            .map(|n| (n.name.clone(), n.joins.len()))
            .collect()
    }

    /// Number of nets planned.
    pub(crate) fn net_count(&self) -> usize {
        self.nets.len()
    }
}

/// Union-find over item indices.
struct Groups(Vec<usize>);

impl Groups {
    fn find(&mut self, i: usize) -> usize {
        let mut root = i;
        while self.0[root] != root {
            root = self.0[root];
        }
        let mut node = i;
        while self.0[node] != root {
            let next = self.0[node];
            self.0[node] = root;
            node = next;
        }
        root
    }

    fn join(&mut self, a: usize, b: usize) {
        let (ra, rb) = (self.find(a), self.find(b));
        if ra != rb {
            self.0[ra] = rb;
        }
    }
}

/// Grow a box by a margin.
fn grow(b: BBox, margin: f64) -> BBox {
    (b.0 - margin, b.1 - margin, b.2 + margin, b.3 + margin)
}

/// Cells of every plane (routing layers and via plane) outside the board or
/// too close to its edge.
fn cover_outline(board: &Board, grid: &Grid, rules: &Rules, out: &mut Vec<CellIndex>) {
    if board.edges.is_empty() {
        return;
    }
    let track_reach = rules.edge_clearance + rules.half_track();
    let via_reach = rules.edge_clearance + rules.via_radius();
    for &(a, b) in &board.edges {
        for plane in 0..grid.layers {
            grid.cover_segment(plane, a, b, track_reach, out);
        }
        grid.cover_segment(grid.via_plane(), a, b, via_reach, out);
    }
    // Outside: even-odd scanline across each row of cell centres.
    let mut crossings = Vec::new();
    for y in 0..grid.ny {
        let row_y = grid.centre(0, y).1;
        crossings.clear();
        for &(a, b) in &board.edges {
            if (a.1 > row_y) != (b.1 > row_y) {
                crossings.push(a.0 + (row_y - a.1) * (b.0 - a.0) / (b.1 - a.1));
            }
        }
        crossings.sort_by(|p, q| p.total_cmp(q));
        let mut next = 0;
        let mut inside = false;
        for x in 0..grid.nx {
            let cx = grid.centre(x, y).0;
            while next < crossings.len() && crossings[next] < cx {
                inside = !inside;
                next += 1;
            }
            if !inside {
                for plane in 0..=grid.layers {
                    out.push(grid.index(plane, x, y));
                }
            }
        }
    }
}

/// Plan a board: build the grid, the fixed obstacles and each net's groups.
pub(crate) fn prepare<'b>(board: &'b Board, settings: &Settings) -> Result<Prepared<'b>, String> {
    let rules = settings.rules;
    let routing: Vec<usize> = settings
        .layers
        .iter()
        .map(|name| {
            board
                .layer_index(name)
                .ok_or_else(|| format!("{name} is not a copper layer of this board"))
        })
        .collect::<Result<_, _>>()?;
    if routing.is_empty() {
        return Err("no routing layers".into());
    }
    let extent = board
        .extent()
        .ok_or("the board has no outline and no pads")?;
    let grid = Grid::covering(extent, settings.step, routing.len());
    if grid.total() > 200_000_000 {
        return Err(format!(
            "a {} mm grid over this board needs {} cells; use a coarser grid",
            settings.step,
            grid.total()
        ));
    }
    let via_plane = grid.via_plane();
    let half = rules.half_track();
    let radius = rules.via_radius();
    let c = rules.clearance;
    let routed: HashMap<&str, usize> = settings
        .nets
        .iter()
        .enumerate()
        .map(|(i, n)| (n.as_str(), i))
        .collect();

    // Fixed cells nobody may use, and each routed net's own lift list.
    let mut fixed = Vec::new();
    let mut lifts: Vec<Vec<CellIndex>> = vec![Vec::new(); settings.nets.len()];
    cover_outline(board, &grid, &rules, &mut fixed);

    let mut pad_cells: Vec<Vec<CellIndex>> = Vec::with_capacity(board.pads.len());
    let mut unreachable_pads = Vec::new();
    for pad in &board.pads {
        let owner = pad.net.as_deref().and_then(|n| routed.get(n)).copied();
        let mut track_part = Vec::new();
        let mut inside = Vec::new();
        for (plane, &layer) in routing.iter().enumerate() {
            if pad.layers & (1 << layer) != 0 {
                grid.cover_shape(plane, &pad.shape, c + half, &mut track_part);
                grid.inside(
                    plane,
                    pad.shape.bbox(),
                    |p| pad.shape.distance(p),
                    &mut inside,
                );
            }
        }
        if pad.layers != 0 {
            // Vias stay clear of every pad, the net's own included: no via
            // in pad.
            grid.cover_shape(via_plane, &pad.shape, c + radius, &mut fixed);
        }
        normalise(&mut track_part);
        match owner {
            Some(net) => {
                if inside.is_empty() {
                    unreachable_pads.push(pad.label.clone());
                }
                fixed.extend_from_slice(&track_part);
                lifts[net].extend_from_slice(&track_part);
            }
            None => fixed.extend_from_slice(&track_part),
        }
        pad_cells.push(inside);
    }
    for hole in &board.holes {
        let drill = rules.via_drill / 2.0;
        if hole.npth {
            for plane in 0..grid.layers {
                grid.cover_shape(plane, &hole.shape, rules.edge_clearance + half, &mut fixed);
            }
            let reach = (rules.edge_clearance + radius).max(rules.hole_to_hole + drill);
            grid.cover_shape(via_plane, &hole.shape, reach, &mut fixed);
        } else {
            let mut track_part = Vec::new();
            for plane in 0..grid.layers {
                grid.cover_shape(
                    plane,
                    &hole.shape,
                    rules.hole_clearance + half,
                    &mut track_part,
                );
            }
            normalise(&mut track_part);
            if let Some(&net) = hole.net.as_deref().and_then(|n| routed.get(n)) {
                lifts[net].extend_from_slice(&track_part);
            }
            fixed.extend_from_slice(&track_part);
            let reach = (rules.hole_clearance + radius).max(rules.hole_to_hole + drill);
            grid.cover_shape(via_plane, &hole.shape, reach, &mut fixed);
        }
    }
    let routing_plane = |layer: usize| routing.iter().position(|&l| l == layer);
    // Existing copper: an obstacle to other nets, part of its own net.
    let mut existing_terminals: Vec<Vec<(Point, Vec<CellIndex>)>> =
        vec![Vec::new(); settings.nets.len()];
    for track in &board.tracks {
        let owner = track.net.as_deref().and_then(|n| routed.get(n)).copied();
        let mut cells = Vec::new();
        let w = track.width / 2.0;
        if let Some(plane) = routing_plane(track.layer) {
            grid.cover_segment(plane, track.start, track.end, c + half + w, &mut cells);
        }
        grid.cover_segment(
            via_plane,
            track.start,
            track.end,
            c + radius + w,
            &mut cells,
        );
        normalise(&mut cells);
        fixed.extend_from_slice(&cells);
        if let Some(net) = owner {
            lifts[net].extend_from_slice(&cells);
            if let Some(plane) = routing_plane(track.layer) {
                let mut on = Vec::new();
                // The box grown by the half width, so that a track off the
                // grid lines still finds the cells inside it.
                grid.inside(
                    plane,
                    (
                        track.start.0.min(track.end.0) - w,
                        track.start.1.min(track.end.1) - w,
                        track.start.0.max(track.end.0) + w,
                        track.start.1.max(track.end.1) + w,
                    ),
                    |p| crate::tools::autoroute::distance_to_segment(p, track.start, track.end) - w,
                    &mut on,
                );
                existing_terminals[net].push((track.start, on));
            }
        }
    }
    for via in &board.vias {
        let owner = via.net.as_deref().and_then(|n| routed.get(n)).copied();
        let r = via.size / 2.0;
        let shape = Shape::circle(via.at, r);
        let mut cells = Vec::new();
        let mut on = Vec::new();
        for (plane, &layer) in routing.iter().enumerate() {
            if via.layers & (1 << layer) != 0 {
                grid.cover_shape(plane, &shape, c + half, &mut cells);
                grid.inside(plane, shape.bbox(), |p| shape.distance(p), &mut on);
            }
        }
        let reach =
            (c + r + radius).max(rules.hole_to_hole + via.drill / 2.0 + rules.via_drill / 2.0);
        grid.cover_shape(via_plane, &Shape::circle(via.at, 0.0), reach, &mut cells);
        normalise(&mut cells);
        fixed.extend_from_slice(&cells);
        if let Some(net) = owner {
            lifts[net].extend_from_slice(&cells);
            existing_terminals[net].push((via.at, on));
        }
    }
    for keepout in &board.keepouts {
        let bbox = keepout.bbox;
        if keepout.no_tracks {
            for (plane, &layer) in routing.iter().enumerate() {
                if keepout.layers & (1 << layer) != 0 {
                    grid.cover(plane, bbox, half, |p| keepout.distance(p), &mut fixed);
                }
            }
        }
        if keepout.no_vias {
            grid.cover(via_plane, bbox, radius, |p| keepout.distance(p), &mut fixed);
        }
    }
    let mut base = Occupancy::new(&grid);
    base.add_fixed(&fixed);
    drop(fixed);

    // Group each net's pads and existing copper by what touches what, then
    // order the groups with Prim's algorithm.
    let mut pads_of: Vec<Vec<usize>> = vec![Vec::new(); settings.nets.len()];
    for (i, pad) in board.pads.iter().enumerate() {
        if let Some(&net) = pad.net.as_deref().and_then(|n| routed.get(n)) {
            pads_of[net].push(i);
        }
    }
    let mut nets = Vec::new();
    let mut skipped = Vec::new();
    for (net, name) in settings.nets.iter().enumerate() {
        let pads = &pads_of[net];
        let existing = &existing_terminals[net];
        // Items: pads first, then existing copper pieces.
        let count = pads.len() + existing.len();
        if pads.len() < 2 && existing.is_empty() {
            skipped.push((name.clone(), "fewer than two pads".to_string()));
            continue;
        }
        let mut groups = Groups((0..count).collect());
        let point_of = |i: usize| -> Point {
            if i < pads.len() {
                board.pads[pads[i]].shape.centre
            } else {
                existing[i - pads.len()].0
            }
        };
        let cells_of = |i: usize| -> &Vec<CellIndex> {
            if i < pads.len() {
                &pad_cells[pads[i]]
            } else {
                &existing[i - pads.len()].1
            }
        };
        for i in 0..pads.len() {
            for j in i + 1..pads.len() {
                let (a, b) = (&board.pads[pads[i]], &board.pads[pads[j]]);
                if a.layers & b.layers != 0
                    && (a.shape.distance(b.shape.centre) <= 0.0
                        || b.shape.distance(a.shape.centre) <= 0.0)
                {
                    groups.join(i, j);
                }
            }
        }
        // Existing copper joins anything whose terminal cells it shares.
        if !existing.is_empty() {
            let mut owner_of: HashMap<CellIndex, usize> = HashMap::new();
            for i in 0..count {
                for &cell in cells_of(i) {
                    if let Some(&other) = owner_of.get(&cell) {
                        groups.join(i, other);
                    } else {
                        owner_of.insert(cell, i);
                    }
                }
            }
        }
        let mut group_of_root: HashMap<usize, usize> = HashMap::new();
        let mut members: Vec<Vec<usize>> = Vec::new();
        for i in 0..count {
            let root = groups.find(i);
            let g = *group_of_root.entry(root).or_insert_with(|| {
                members.push(Vec::new());
                members.len() - 1
            });
            members[g].push(i);
        }
        let mut terminal_groups: Vec<Vec<CellIndex>> = members
            .iter()
            .map(|m| {
                let mut cells: Vec<CellIndex> = m
                    .iter()
                    .flat_map(|&i| cells_of(i).iter().copied())
                    .collect();
                normalise(&mut cells);
                cells
            })
            .collect();
        // Groups that are only existing copper with no pad do not need to be
        // reached on their own if they have no cells; drop empty groups.
        let keep: Vec<usize> = (0..members.len())
            .filter(|&g| !terminal_groups[g].is_empty())
            .collect();
        if keep.len() < members.len() {
            let lost = members.len() - keep.len();
            skipped.push((
                name.clone(),
                format!("{lost} pad group(s) have no grid cell inside them"),
            ));
        }
        let members: Vec<Vec<usize>> = keep.iter().map(|&g| members[g].clone()).collect();
        terminal_groups = keep.iter().map(|&g| terminal_groups[g].clone()).collect();
        if members.len() < 2 {
            // Already connected (or nothing reachable): nothing to route.
            continue;
        }
        // Prim over groups, distance = closest pair of member points.
        let distance = |a: usize, b: usize| -> f64 {
            let mut best = f64::INFINITY;
            for &i in &members[a] {
                for &j in &members[b] {
                    let (p, q) = (point_of(i), point_of(j));
                    best = best.min((p.0 - q.0).hypot(p.1 - q.1));
                }
            }
            best
        };
        let n = members.len();
        let mut in_tree = vec![false; n];
        let mut best = vec![f64::INFINITY; n];
        in_tree[0] = true;
        for (g, slot) in best.iter_mut().enumerate().skip(1) {
            *slot = distance(0, g);
        }
        let mut joins = Vec::new();
        for _ in 1..n {
            let next = (0..n)
                .filter(|&g| !in_tree[g])
                .min_by(|&a, &b| best[a].total_cmp(&best[b]))
                .expect("a group is left");
            in_tree[next] = true;
            joins.push(next);
            for g in 0..n {
                if !in_tree[g] {
                    best[g] = best[g].min(distance(next, g));
                }
            }
        }
        let pad_boxes: Vec<BBox> = pads.iter().map(|&p| board.pads[p].shape.bbox()).collect();
        let all = pad_boxes.iter().fold(
            (
                f64::INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
            ),
            |a, b| (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3)),
        );
        let mut lift = std::mem::take(&mut lifts[net]);
        lift.sort_unstable();
        // Which group each pad landed in, for stubs.
        let group_of_pad: HashMap<usize, usize> = members
            .iter()
            .enumerate()
            .flat_map(|(g, m)| {
                m.iter()
                    .filter(|&&i| i < pads.len())
                    .map(move |&i| (pads[i], g))
                    .collect::<Vec<_>>()
            })
            .collect();
        nets.push((
            NetPlan {
                name: name.clone(),
                lift,
                groups: terminal_groups,
                root: 0,
                joins,
                stubs: Vec::new(),
                pad_boxes,
                span: (all.2 - all.0) + (all.3 - all.1),
            },
            group_of_pad,
        ));
    }

    // Escape stubs out of fine-pitch pads.
    let mut stub_count = 0;
    if settings.escape == EscapeMode::Flow {
        let mut requests = Vec::new();
        let mut owners = Vec::new();
        for (n, (plan, group_of_pad)) in nets.iter().enumerate() {
            for (&pad, &group) in group_of_pad {
                requests.push(super::escape::EscapeRequest {
                    pad,
                    lift: plan.lift.clone(),
                });
                owners.push((n, group));
            }
        }
        for (request, cells) in
            super::escape::flow_escapes(board, &grid, &rules, &routing, &base, &requests)
        {
            let (n, group) = owners[request];
            let footprint = path_footprint(&grid, &rules, std::slice::from_ref(&cells));
            // Counted like the straight stubs below, which are all taken
            // off the base map again once planned.
            base.add_fixed(&footprint);
            nets[n].0.stubs.push(Stub {
                group,
                cells,
                footprint,
            });
            stub_count += 1;
        }
    } else if matches!(settings.escape, EscapeMode::LateStubs | EscapeMode::Stubs) {
        for (plan, group_of_pad) in nets.iter_mut() {
            for (&pad_index, &group) in group_of_pad.iter() {
                if let Some(stub) = escape_stub(
                    board, &grid, &rules, &routing, &base, &plan.lift, pad_index, group,
                ) {
                    base.add_fixed(&stub.footprint);
                    plan.stubs.push(stub);
                    stub_count += 1;
                }
            }
        }
    }
    let nets: Vec<NetPlan> = nets.into_iter().map(|(plan, _)| plan).collect();
    // Stubs were added one by one so that they keep clear of each other;
    // each ordering decides for itself whether to reserve them.
    for stub in nets.iter().flat_map(|n| n.stubs.iter()) {
        base.remove_fixed(&stub.footprint);
    }

    // Costs in tenths of a grid step: outer layers cheapest, inner layers
    // dearer (they carry planes), a via worth about 1.5 mm of track.
    let layer_cost: Vec<u32> = settings
        .layers
        .iter()
        .map(|name| {
            if name == "F.Cu" || name == "B.Cu" {
                10
            } else {
                13
            }
        })
        .collect();
    let diagonal = layer_cost.iter().map(|c| c * 14 / 10).collect();
    let mut costs = CostModel::unconstrained(
        layer_cost,
        diagonal,
        ((1.5 / settings.step) * 10.0) as u32,
        2,
    );
    costs.heuristic_percent = 130;
    Ok(Prepared {
        board,
        grid,
        routing,
        rules,
        base,
        nets,
        costs,
        expansion_limit: settings.expansion_limit,
        escape: settings.escape,
        skipped,
        unreachable_pads,
        stub_count,
    })
}

/// A straight stub out of a fine-pitch pad along its long axis, away from
/// the footprint's centre, ending a short way past the pad edge. `None` when
/// the pad is not fine pitch, not axis aligned, or the way out is taken.
#[allow(clippy::too_many_arguments)]
fn escape_stub(
    board: &Board,
    grid: &Grid,
    rules: &Rules,
    routing: &[usize],
    base: &Occupancy,
    lift: &[CellIndex],
    pad_index: usize,
    group: usize,
) -> Option<Stub> {
    let pad = &board.pads[pad_index];
    if !pad.smd || !pad.shape.axis_aligned() {
        return None;
    }
    let plane = routing.iter().position(|&l| pad.layers & (1 << l) != 0)?;
    let (hx, hy) = pad.shape.board_half();
    let (long, short, axis) = if hx >= 1.5 * hy {
        (hx, hy, (1.0, 0.0))
    } else if hy >= 1.5 * hx {
        (hy, hx, (0.0, 1.0))
    } else {
        return None;
    };
    if short > 0.2 {
        return None;
    }
    // Fine pitch: another pad of the same part close beside it.
    let crowded = board.pads.iter().enumerate().any(|(i, other)| {
        i != pad_index
            && other.footprint == pad.footprint
            && other.net != pad.net
            && (other.shape.centre.0 - pad.shape.centre.0)
                .hypot(other.shape.centre.1 - pad.shape.centre.1)
                < 0.8
    });
    if !crowded {
        return None;
    }
    let outward = (pad.shape.centre.0 - pad.footprint_centre.0) * axis.0
        + (pad.shape.centre.1 - pad.footprint_centre.1) * axis.1;
    if outward.abs() < 1e-6 {
        return None;
    }
    let sign = outward.signum();
    let (sx, sy) = grid.nearest(pad.shape.centre)?;
    if pad.shape.distance(grid.centre(sx, sy)) >= -0.001 {
        return None;
    }
    let reach = long + rules.clearance + rules.track;
    let own = |cell: CellIndex| -> u16 {
        let lo = lift.partition_point(|&c| c < cell);
        let hi = lift.partition_point(|&c| c <= cell);
        (hi - lo) as u16
    };
    let mut cells = Vec::new();
    for k in 0.. {
        let x = sx as i64 + (sign * axis.0) as i64 * k;
        let y = sy as i64 + (sign * axis.1) as i64 * k;
        if x < 0 || y < 0 || x as usize >= grid.nx || y as usize >= grid.ny {
            return None;
        }
        let cell = grid.index(plane, x as usize, y as usize);
        if base.fixed[cell as usize] > own(cell) {
            return None;
        }
        cells.push(cell);
        let p = grid.centre(x as usize, y as usize);
        let along =
            ((p.0 - pad.shape.centre.0) * axis.0 + (p.1 - pad.shape.centre.1) * axis.1).abs();
        if along >= reach {
            break;
        }
    }
    let footprint = path_footprint(grid, rules, &[cells.clone()]);
    Some(Stub {
        group,
        cells,
        footprint,
    })
}

/// The cells a set of routed paths covers, in every plane: where another
/// net's track or via centre would break clearance to it.
fn path_footprint(grid: &Grid, rules: &Rules, paths: &[Vec<CellIndex>]) -> Vec<CellIndex> {
    let half = rules.half_track();
    let radius = rules.via_radius();
    let c = rules.clearance;
    let via_plane = grid.via_plane();
    let mut out = Vec::new();
    for path in paths {
        for pair in path.windows(2) {
            let (pa, xa, ya) = grid.split(pair[0]);
            let (pb, xb, yb) = grid.split(pair[1]);
            let (a, b) = (grid.centre(xa, ya), grid.centre(xb, yb));
            if pa == pb {
                grid.cover_segment(pa, a, b, c + 2.0 * half, &mut out);
                grid.cover_segment(via_plane, a, b, c + half + radius, &mut out);
            } else {
                let dot = Shape::circle(a, 0.0);
                for plane in 0..grid.layers {
                    grid.cover_shape(plane, &dot, c + half + radius, &mut out);
                }
                let reach = (c + 2.0 * radius).max(rules.hole_to_hole + rules.via_drill);
                grid.cover_shape(via_plane, &dot, reach, &mut out);
            }
        }
    }
    normalise(&mut out);
    out
}

/// One net's current route.
#[derive(Debug, Clone)]
struct NetRoute {
    paths: Vec<Vec<CellIndex>>,
    footprint: Vec<CellIndex>,
    /// Connections that could not be routed.
    failed: usize,
    /// Whether the footprint is counted as present (negotiating) or fixed.
    present: bool,
}

/// One ordering's working state.
struct Run<'p, 'b> {
    prep: &'p Prepared<'b>,
    occupancy: Occupancy,
    search: Search,
    routes: Vec<Option<NetRoute>>,
    /// Whether the net's escape stubs are still reserved in the fixed map.
    reserved: Vec<bool>,
    /// Whether this ordering uses escape stubs at all.
    escape: bool,
}

impl<'p, 'b> Run<'p, 'b> {
    fn new(prep: &'p Prepared<'b>, escape: bool) -> Self {
        let mut occupancy = prep.base.clone();
        if escape {
            for stub in prep.nets.iter().flat_map(|n| n.stubs.iter()) {
                occupancy.add_fixed(&stub.footprint);
            }
        }
        Self {
            prep,
            occupancy,
            search: Search::new(&prep.grid),
            routes: vec![None; prep.nets.len()],
            reserved: prep
                .nets
                .iter()
                .map(|n| escape && !n.stubs.is_empty())
                .collect(),
            escape,
        }
    }

    /// Unrouted connections of a net.
    fn unrouted(&self, net: usize) -> usize {
        match &self.routes[net] {
            Some(route) => route.failed,
            None => self.prep.nets[net].joins.len(),
        }
    }

    fn unrouted_total(&self) -> usize {
        (0..self.routes.len()).map(|n| self.unrouted(n)).sum()
    }

    fn via_total(&self) -> usize {
        self.routes
            .iter()
            .flatten()
            .flat_map(|r| r.paths.iter())
            .map(|p| {
                p.windows(2)
                    .filter(|w| self.prep.grid.split(w[0]).0 != self.prep.grid.split(w[1]).0)
                    .count()
            })
            .sum()
    }

    /// Take a net's route off the maps.
    fn rip(&mut self, net: usize) {
        if let Some(route) = self.routes[net].take() {
            if route.present {
                self.occupancy.remove_present(&route.footprint);
            } else {
                self.occupancy.remove_fixed(&route.footprint);
            }
        }
    }

    /// Put a net's route on the maps.
    fn commit(&mut self, net: usize, route: NetRoute) {
        if route.present {
            self.occupancy.add_present(&route.footprint);
        } else {
            self.occupancy.add_fixed(&route.footprint);
        }
        self.routes[net] = Some(route);
    }

    /// Move a negotiated route to the fixed map.
    fn freeze(&mut self, net: usize) {
        if let Some(route) = self.routes[net].as_mut() {
            if route.present {
                self.occupancy.remove_present(&route.footprint);
                self.occupancy.add_fixed(&route.footprint);
                route.present = false;
            }
        }
    }

    /// Route every connection of a net (whose old route is already ripped)
    /// against the current maps. With `wide_retry`, a connection that fails
    /// inside its search window is tried once more over the whole board.
    fn route_net(
        &mut self,
        net: usize,
        costs: &CostModel,
        negotiating: bool,
        wide_retry: bool,
    ) -> NetRoute {
        let prep = self.prep;
        let plan = &prep.nets[net];
        let grid = &prep.grid;
        self.occupancy.remove_fixed(&plan.lift);
        if self.reserved[net] {
            for stub in &plan.stubs {
                self.occupancy.remove_fixed(&stub.footprint);
            }
        }
        // A stub cell is a usable terminal when it and every cell before it
        // are free now.
        let mut stub_cell: HashMap<CellIndex, (usize, usize)> = HashMap::new();
        let mut stub_terminals: Vec<Vec<CellIndex>> = vec![Vec::new(); plan.groups.len()];
        let stubs = if self.escape {
            plan.stubs.as_slice()
        } else {
            &[]
        };
        for (s, stub) in stubs.iter().enumerate() {
            for (k, &cell) in stub.cells.iter().enumerate() {
                if self.occupancy.fixed[cell as usize] != 0 {
                    break;
                }
                stub_cell.insert(cell, (s, k));
                stub_terminals[stub.group].push(cell);
            }
        }
        let free = |occupancy: &Occupancy, cell: &CellIndex| occupancy.fixed[*cell as usize] == 0;
        let mut tree: Vec<CellIndex> = plan.groups[plan.root]
            .iter()
            .chain(&stub_terminals[plan.root])
            .copied()
            .filter(|c| free(&self.occupancy, c))
            .collect();
        let mut tree_box = cell_box(grid, &tree);
        let mut paths = Vec::new();
        let mut failed = 0;
        for &group in &plan.joins {
            let targets: Vec<CellIndex> = plan.groups[group]
                .iter()
                .chain(&stub_terminals[group])
                .copied()
                .filter(|c| free(&self.occupancy, c))
                .collect();
            let target_box = cell_box(grid, &targets);
            let (Some(tb), Some(gb)) = (tree_box, target_box) else {
                failed += 1;
                continue;
            };
            let window = window_around(grid, tb, gb);
            let mut found = self.search.find_path(
                grid,
                &self.occupancy,
                costs,
                &tree,
                &targets,
                window,
                prep.expansion_limit,
            );
            // A detour may need more room than the window. Only worth it in
            // repair: in the first pass most failures are true blockages and
            // a whole-board search for each would cost far more than it wins.
            let whole = Window {
                x0: 0,
                y0: 0,
                x1: grid.nx - 1,
                y1: grid.ny - 1,
            };
            if found.is_none() && wide_retry && window != whole {
                found = self.search.find_path(
                    grid,
                    &self.occupancy,
                    costs,
                    &tree,
                    &targets,
                    whole,
                    prep.expansion_limit / 3,
                );
            }
            let Some(mut path) = found else {
                failed += 1;
                continue;
            };
            // Run the path out through the stub it starts or ends on.
            if let Some(&(s, k)) = stub_cell.get(&path[0]) {
                let mut prefix: Vec<CellIndex> = plan.stubs[s].cells[..k].to_vec();
                prefix.extend_from_slice(&path);
                path = prefix;
            }
            if let Some(&(s, k)) = stub_cell.get(path.last().expect("non-empty path")) {
                path.extend(plan.stubs[s].cells[..k].iter().rev());
            }
            for pair in path.windows(2) {
                let (pa, x, y) = grid.split(pair[0]);
                let (pb, _, _) = grid.split(pair[1]);
                if pa != pb {
                    for plane in 0..grid.layers {
                        tree.push(grid.index(plane, x, y));
                    }
                }
            }
            tree.extend_from_slice(&path);
            tree.extend_from_slice(&targets);
            let added = cell_box(grid, &path).into_iter().chain([gb]);
            tree_box = Some(added.fold(tb, |a, b| {
                (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3))
            }));
            if path.len() > 1 {
                paths.push(path);
            }
        }
        self.occupancy.add_fixed(&plan.lift);
        if self.reserved[net] {
            if failed == 0 {
                self.reserved[net] = false;
            } else {
                for stub in &plan.stubs {
                    self.occupancy.add_fixed(&stub.footprint);
                }
            }
        }
        let footprint = path_footprint(grid, &prep.rules, &paths);
        NetRoute {
            paths,
            footprint,
            failed,
            present: negotiating,
        }
    }

    /// Route nets one after another, each against everything before it.
    fn sequential(&mut self, order: &[usize], wide_retry: bool) {
        let costs = self.prep.costs.clone();
        for &net in order {
            self.rip(net);
            let route = self.route_net(net, &costs, false, wide_retry);
            self.commit(net, route);
        }
    }

    /// Path states of a net's negotiated route that another net's route
    /// covers.
    fn conflicts(&self, net: usize) -> Vec<CellIndex> {
        let Some(route) = &self.routes[net] else {
            return Vec::new();
        };
        let grid = &self.prep.grid;
        let via_base = grid.via_plane() * grid.cells();
        let mut cells = Vec::new();
        for path in &route.paths {
            for (i, &state) in path.iter().enumerate() {
                let own = route.present as u8;
                if self.occupancy.present[state as usize] > own {
                    cells.push(state);
                }
                if let Some(&next) = path.get(i + 1) {
                    if grid.split(next).0 != grid.split(state).0 {
                        let via = via_base + state as usize % grid.cells();
                        if self.occupancy.present[via] > own {
                            cells.push(via as CellIndex);
                        }
                    }
                }
            }
        }
        normalise(&mut cells);
        cells
    }

    /// Negotiated congestion (PathFinder) over a set of nets: each round
    /// re-routes the nets in conflict with other nets' routes counted as a
    /// growing cost instead of a wall, and cells fought over get dearer for
    /// good (history). Then the worst offenders are dropped until no two
    /// routes conflict, and the rest are fixed.
    fn negotiate(&mut self, nets: &[usize], rounds: usize) {
        for &net in nets {
            self.rip(net);
        }
        let mut costs = self.prep.costs.clone();
        costs.history = 5;
        let mut present_factor = 1.0f64;
        let mut conflicted: Vec<bool> = vec![true; nets.len()];
        for round in 0..rounds {
            costs.present = (10.0 * present_factor).round() as u32;
            for (i, &net) in nets.iter().enumerate() {
                if round > 0 && !conflicted[i] && self.unrouted(net) == 0 {
                    continue;
                }
                self.rip(net);
                let route = self.route_net(net, &costs, true, false);
                self.commit(net, route);
            }
            let mut any = false;
            for (i, &net) in nets.iter().enumerate() {
                let cells = self.conflicts(net);
                conflicted[i] = !cells.is_empty();
                any |= conflicted[i];
                for cell in cells {
                    let h = &mut self.occupancy.history[cell as usize];
                    *h = (*h + 1).min(40);
                }
            }
            if !any {
                break;
            }
            present_factor = (present_factor * 1.8).min(30.0);
        }
        // Legalise: drop the net with the most conflicts until none is left.
        loop {
            let worst = nets
                .iter()
                .map(|&net| (self.conflicts(net).len(), net))
                .max();
            match worst {
                Some((count, net)) if count > 0 => self.rip(net),
                _ => break,
            }
        }
        for &net in nets {
            self.freeze(net);
        }
        self.occupancy.history.iter_mut().for_each(|h| *h = 0);
    }

    /// Nets with copper within `margin` of a failed net's pads, plus the
    /// failed nets themselves.
    fn neighbourhood(&self, failed: &[usize], margin: f64) -> Vec<usize> {
        let grid = &self.prep.grid;
        let regions: Vec<BBox> = failed
            .iter()
            .flat_map(|&net| {
                self.prep.nets[net]
                    .pad_boxes
                    .iter()
                    .map(|&b| grow(b, margin))
            })
            .collect();
        let mut chosen: BTreeSet<usize> = failed.iter().copied().collect();
        for (net, route) in self.routes.iter().enumerate() {
            let Some(route) = route else { continue };
            let hit = route.paths.iter().flatten().any(|&state| {
                let p = grid.centre_of(state);
                regions
                    .iter()
                    .any(|r| p.0 >= r.0 && p.0 <= r.2 && p.1 >= r.1 && p.1 <= r.3)
            });
            if hit {
                chosen.insert(net);
            }
        }
        chosen.into_iter().collect()
    }

    /// Turn the routes into tracks and vias: each straight run of moves in
    /// one direction on one layer becomes one track, each change of layer a
    /// via.
    fn geometry(&self) -> (Vec<NewTrack>, Vec<NewVia>) {
        let prep = self.prep;
        let grid = &prep.grid;
        let step = |a: CellIndex, b: CellIndex| -> Option<(i64, i64)> {
            let (pa, xa, ya) = grid.split(a);
            let (pb, xb, yb) = grid.split(b);
            (pa == pb).then(|| (xb as i64 - xa as i64, yb as i64 - ya as i64))
        };
        let mut tracks = Vec::new();
        let mut vias = Vec::new();
        for (net, route) in self.routes.iter().enumerate() {
            let Some(route) = route else { continue };
            let name = &prep.nets[net].name;
            for path in &route.paths {
                let mut i = 0;
                while i + 1 < path.len() {
                    let Some(direction) = step(path[i], path[i + 1]) else {
                        vias.push(NewVia {
                            net: name.clone(),
                            at: grid.centre_of(path[i]),
                            size: prep.rules.via_size,
                            drill: prep.rules.via_drill,
                        });
                        i += 1;
                        continue;
                    };
                    let mut j = i + 1;
                    while j + 1 < path.len() && step(path[j], path[j + 1]) == Some(direction) {
                        j += 1;
                    }
                    let (plane, _, _) = grid.split(path[i]);
                    tracks.push(NewTrack {
                        net: name.clone(),
                        layer: prep.board.copper[prep.routing[plane]].clone(),
                        start: grid.centre_of(path[i]),
                        end: grid.centre_of(path[j]),
                        width: prep.rules.track,
                    });
                    i = j;
                }
            }
        }
        (tracks, vias)
    }
}

/// The box of cells `(x0, y0, x1, y1)` around a set of states, in board mm.
pub(crate) fn cell_box(grid: &Grid, states: &[CellIndex]) -> Option<BBox> {
    let mut b: Option<BBox> = None;
    for &s in states {
        let p = grid.centre_of(s);
        b = Some(match b {
            None => (p.0, p.1, p.0, p.1),
            Some(b) => (b.0.min(p.0), b.1.min(p.1), b.2.max(p.0), b.3.max(p.1)),
        });
    }
    b
}

/// The search window around the tree and the target: their joint box grown
/// by 3 mm plus a quarter of its size.
pub(crate) fn window_around(grid: &Grid, a: BBox, b: BBox) -> Window {
    let joint = (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3));
    let margin = 3.0 + 0.25 * ((joint.2 - joint.0) + (joint.3 - joint.1)) / 2.0;
    let to_cell = |v: f64, origin: f64, n: usize| -> usize {
        (((v - origin) / grid.step).round().max(0.0) as usize).min(n - 1)
    };
    Window {
        x0: to_cell(joint.0 - margin, grid.origin.0, grid.nx),
        y0: to_cell(joint.1 - margin, grid.origin.1, grid.ny),
        x1: to_cell(joint.2 + margin, grid.origin.0, grid.nx),
        y1: to_cell(joint.3 + margin, grid.origin.1, grid.ny),
    }
}

/// A small deterministic random sequence (xorshift), for shuffled orders.
fn shuffle(items: &mut [usize], seed: u64) {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    for i in (1..items.len()).rev() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        items.swap(i, (state % (i as u64 + 1)) as usize);
    }
}

/// The net order of an ordering kind: 0 short nets first, 1 nets with most
/// connections first, then seeded shuffles of the short-first order.
fn ordering(prep: &Prepared, number: usize) -> (String, Vec<usize>) {
    let mut order: Vec<usize> = (0..prep.nets.len()).collect();
    let span = |n: usize| prep.nets[n].span;
    order.sort_by(|&a, &b| span(a).total_cmp(&span(b)));
    match number {
        0 => ("short nets first".into(), order),
        1 => {
            order.sort_by(|&a, &b| {
                prep.nets[b]
                    .joins
                    .len()
                    .cmp(&prep.nets[a].joins.len())
                    .then(span(a).total_cmp(&span(b)))
            });
            ("most connections first".into(), order)
        }
        n => {
            shuffle(&mut order, n as u64);
            (format!("shuffled (seed {n})"), order)
        }
    }
}

/// Run every stage for one ordering. Orderings 0 to 3 route without escape stubs; with stubs available,
/// orderings 4 to 7 repeat the same four net orders with the stubs reserved
/// (on the benchmark board the stubs helped the first pass but left less
/// room for repair, so they come second).
fn run_ordering(prep: &Prepared, number: usize, rounds: usize) -> OrderingResult {
    let late = prep.escape == EscapeMode::LateStubs;
    let escape = prep.stub_count > 0
        && match prep.escape {
            EscapeMode::Off => false,
            EscapeMode::LateStubs => number >= 4,
            EscapeMode::Stubs | EscapeMode::Flow => true,
        };
    let kind = if escape && late { number - 4 } else { number };
    let (mut name, order) = ordering(prep, kind);
    if escape {
        name.push_str(if prep.escape == EscapeMode::Flow {
            ", flow escapes"
        } else {
            ", escape stubs"
        });
    }
    let mut run = Run::new(prep, escape);
    let mut stages = Vec::new();
    let mut stage = |run: &Run, stage: &'static str, started: Instant, expanded_before: u64| {
        stages.push(StageStats {
            stage,
            seconds: started.elapsed().as_secs_f64(),
            unrouted: run.unrouted_total(),
            vias: run.via_total(),
            expanded: run.search.expanded - expanded_before,
        });
    };

    let started = Instant::now();
    run.sequential(&order, false);
    stage(&run, "sequential", started, 0);

    let failed = |run: &Run| -> Vec<usize> {
        order
            .iter()
            .copied()
            .filter(|&n| run.unrouted(n) > 0)
            .collect()
    };
    // Negotiate around what failed; if some still fails, again over a wider
    // neighbourhood.
    let attempts: [(f64, &'static str); 3] = [
        (2.0, "negotiation + repair (2 mm)"),
        (3.5, "negotiation + repair (3.5 mm)"),
        (5.0, "negotiation + repair (5 mm)"),
    ];
    for (margin, label) in attempts {
        if rounds == 0 || failed(&run).is_empty() {
            break;
        }
        let started = Instant::now();
        let before_expanded = run.search.expanded;
        let before_unrouted = run.unrouted_total();
        let rip = run.neighbourhood(&failed(&run), margin);
        // Keep the routes as they are, to put back if repair makes it worse.
        let saved: Vec<(usize, Option<NetRoute>)> =
            rip.iter().map(|&n| (n, run.routes[n].clone())).collect();
        let saved_reserved = run.reserved.clone();
        // Negotiate in the ordering's own order.
        let rank: HashMap<usize, usize> = order.iter().enumerate().map(|(i, &n)| (n, i)).collect();
        let mut rip_sorted = rip.clone();
        rip_sorted.sort_by_key(|n| rank[n]);
        run.negotiate(&rip_sorted, rounds);
        let still: Vec<usize> = failed(&run);
        run.sequential(&still, true);
        if run.unrouted_total() > before_unrouted {
            for &(net, _) in &saved {
                run.rip(net);
            }
            // Stubs released meanwhile come back as they were.
            for (net, was) in saved_reserved.iter().enumerate() {
                if *was && !run.reserved[net] {
                    for stub in &prep.nets[net].stubs {
                        run.occupancy.add_fixed(&stub.footprint);
                    }
                    run.reserved[net] = true;
                }
            }
            for (net, route) in saved {
                if let Some(route) = route {
                    run.commit(net, route);
                }
            }
        }
        stage(&run, label, started, before_expanded);
    }

    // A last sequential pass over whatever is still open.
    let still = failed(&run);
    if !still.is_empty() {
        let started = Instant::now();
        let before = run.search.expanded;
        let mut reversed = still.clone();
        reversed.reverse();
        run.sequential(&reversed, true);
        stage(&run, "final repair", started, before);
    }

    let (tracks, vias) = run.geometry();
    let unrouted = (0..prep.nets.len())
        .filter(|&n| run.unrouted(n) > 0)
        .map(|n| (prep.nets[n].name.clone(), run.unrouted(n)))
        .collect();
    OrderingResult {
        name,
        stages,
        tracks,
        vias,
        unrouted,
    }
}

/// Run `orderings` net orderings side by side, one thread each.
pub(crate) fn route_all(prep: &Prepared, orderings: usize, rounds: usize) -> Vec<OrderingResult> {
    let orderings = orderings.max(1);
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..orderings)
            .map(|number| scope.spawn(move || run_ordering(prep, number, rounds)))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("a routing thread panicked"))
            .collect()
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::tools::native_router::model::read_board;

    /// Rules used by the synthetic tests.
    pub(crate) fn rules() -> Rules {
        Rules {
            track: 0.2,
            clearance: 0.2,
            via_size: 0.6,
            via_drill: 0.3,
            edge_clearance: 0.3,
            hole_clearance: 0.2,
            hole_to_hole: 0.25,
        }
    }

    /// Settings for a synthetic board.
    pub(crate) fn settings(nets: &[&str], layers: &[&str]) -> Settings {
        Settings {
            rules: rules(),
            step: 0.1,
            layers: layers.iter().map(|s| s.to_string()).collect(),
            nets: nets.iter().map(|s| s.to_string()).collect(),
            orderings: 1,
            negotiation_rounds: 4,
            escape: EscapeMode::Off,
            expansion_limit: 2_000_000,
            pairs: crate::tools::native_router::pairs::PairSettings::off(),
        }
    }

    /// A 20 x 10 mm two-layer board with the given extra items.
    pub(crate) fn board_text(items: &str) -> String {
        format!(
            r#"(kicad_pcb (version 20260206)
  (layers (0 "F.Cu" signal) (2 "B.Cu" signal) (25 "Edge.Cuts" user))
  (gr_rect (start 0 0) (end 20 10) (layer "Edge.Cuts"))
  {items})"#
        )
    }

    /// An SMD pad footprint.
    pub(crate) fn smd(reference: &str, at: Point, net: &str) -> String {
        format!(
            r#"(footprint "P" (layer "F.Cu") (at {} {})
    (property "Reference" "{reference}")
    (pad "1" smd rect (at 0 0) (size 0.8 0.8) (layers "F.Cu") (net "{net}")))"#,
            at.0, at.1
        )
    }

    #[test]
    fn routes_two_pads_on_one_layer() {
        let text = board_text(&(smd("A", (3.0, 5.0), "N") + &smd("B", (17.0, 5.0), "N")));
        let board = read_board(&text).unwrap();
        let prep = prepare(&board, &settings(&["N"], &["F.Cu"])).unwrap();
        assert_eq!(prep.connection_total(), 1);
        let result = &route_all(&prep, 1, 0)[0];
        assert_eq!(result.unrouted_total(), 0);
        assert!(result.vias.is_empty());
        assert!(!result.tracks.is_empty());
        let length = result.length();
        assert!(length > 13.0 && length < 15.0, "length {length}");
    }

    #[test]
    fn crosses_a_blocking_net_with_vias() {
        // Net W walls off the board on F.Cu from top to bottom with a track,
        // so N must drop to B.Cu to cross it.
        let wall = r#"(segment (start 10 0.5) (end 10 9.5) (width 0.3) (layer "F.Cu") (net "W"))"#;
        let text = board_text(&(smd("A", (3.0, 5.0), "N") + &smd("B", (17.0, 5.0), "N") + wall));
        let board = read_board(&text).unwrap();
        let prep = prepare(&board, &settings(&["N"], &["F.Cu", "B.Cu"])).unwrap();
        let result = &route_all(&prep, 1, 0)[0];
        assert_eq!(result.unrouted_total(), 0);
        assert_eq!(result.vias.len(), 2);
        // On F.Cu alone there is no way.
        let prep = prepare(&board, &settings(&["N"], &["F.Cu"])).unwrap();
        assert_eq!(route_all(&prep, 1, 0)[0].unrouted_total(), 1);
    }

    #[test]
    fn joins_three_pads_into_one_tree() {
        let text = board_text(
            &(smd("A", (3.0, 3.0), "N")
                + &smd("B", (17.0, 3.0), "N")
                + &smd("C", (10.0, 8.0), "N")),
        );
        let board = read_board(&text).unwrap();
        let prep = prepare(&board, &settings(&["N"], &["F.Cu"])).unwrap();
        assert_eq!(prep.connection_total(), 2);
        let result = &route_all(&prep, 1, 0)[0];
        assert_eq!(result.unrouted_total(), 0);
    }

    #[test]
    fn escape_stubs_leave_fine_pitch_pads_along_their_long_axis() {
        // A row of 0.25 x 0.8 mm pads at 0.5 mm pitch, each wired to a pad
        // further out.
        let mut items = String::from(
            r#"(footprint "Q" (layer "F.Cu") (at 10 4)
    (property "Reference" "U1")"#,
        );
        for (i, x) in [-0.5, 0.0, 0.5].iter().enumerate() {
            items.push_str(&format!(
                r#" (pad "{i}" smd rect (at {x} 1) (size 0.25 0.8) (layers "F.Cu") (net "S{i}"))"#
            ));
        }
        items.push(')');
        for (i, x) in [6.0, 10.0, 14.0].iter().enumerate() {
            items.push_str(&smd(&format!("R{i}"), (*x, 8.5), &format!("S{i}")));
        }
        let board = read_board(&board_text(&items)).unwrap();
        let mut settings = settings(&["S0", "S1", "S2"], &["F.Cu", "B.Cu"]);
        settings.escape = EscapeMode::LateStubs;
        settings.rules = Rules {
            track: 0.12,
            clearance: 0.1,
            via_size: 0.5,
            via_drill: 0.2,
            ..rules()
        };
        let prep = prepare(&board, &settings).unwrap();
        assert_eq!(prep.stub_count, 3);
        let stub = &prep.nets[0].stubs[0];
        let (first, last) = (
            prep.grid.centre_of(stub.cells[0]),
            prep.grid.centre_of(*stub.cells.last().unwrap()),
        );
        assert!((first.0 - last.0).abs() < 1e-9, "straight along Y");
        assert!(last.1 > first.1 + 0.4, "outwards, away from the part");
        // Ordering 4 is the first to reserve the stubs.
        let results = route_all(&prep, 5, 4);
        assert!(results[4].name.contains("escape"));
        assert_eq!(results[4].unrouted_total(), 0);
    }

    #[test]
    fn negotiation_untangles_crossing_nets() {
        // Two nets that must cross on a one-layer board cannot both route;
        // with two layers both do, and repair/negotiation keeps them legal.
        let text = board_text(
            &(smd("A", (0.8, 5.0), "N1")
                + &smd("B", (19.2, 5.0), "N1")
                + &smd("C", (10.0, 0.8), "N2")
                + &smd("D", (10.0, 9.2), "N2")),
        );
        let board = read_board(&text).unwrap();
        let prep = prepare(&board, &settings(&["N1", "N2"], &["F.Cu"])).unwrap();
        assert_eq!(route_all(&prep, 2, 4)[0].unrouted_total(), 1);
        let prep = prepare(&board, &settings(&["N1", "N2"], &["F.Cu", "B.Cu"])).unwrap();
        let results = route_all(&prep, 2, 4);
        assert!(results.iter().all(|r| r.unrouted_total() == 0));
    }
}
