//! Port of Planetiler's `TiledGeometry` (stripe clipping adapted from geojson-vt) and `IntRangeSet`.

use super::{Coord, Seq};
use rustc_hash::FxHashMap;
use std::collections::BTreeSet;

const NEIGHBOR_BUFFER_EPS: f64 = 0.1 / 4096.0;

#[derive(Clone, Copy, Debug)]
pub struct Extents {
    pub min_x: i32,
    pub min_y: i32,
    pub max_x: i32,
    pub max_y: i32,
}

impl Extents {
    /// `TileExtents.computeFromWorldBounds` for the whole world.
    pub fn world(z: u8) -> Extents {
        let n = 1i32 << z;
        Extents { min_x: 0, min_y: 0, max_x: n, max_y: n }
    }
    #[inline]
    pub fn test_x(&self, x: i32) -> bool {
        x >= self.min_x && x < self.max_x
    }
    #[inline]
    pub fn test(&self, x: i32, y: i32) -> bool {
        self.test_x(x) && y >= self.min_y && y < self.max_y
    }
}

/// Set of integers stored as sorted, disjoint, non-adjacent half-open intervals.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RangeSet {
    iv: Vec<(i64, i64)>,
}

impl RangeSet {
    pub fn is_empty(&self) -> bool {
        self.iv.is_empty()
    }
    pub fn contains(&self, v: i32) -> bool {
        let v = v as i64;
        match self.iv.binary_search_by(|&(s, _)| s.cmp(&v)) {
            Ok(_) => true,
            Err(0) => false,
            Err(i) => v < self.iv[i - 1].1,
        }
    }
    fn combine(a: &[(i64, i64)], b: &[(i64, i64)], f: impl Fn(bool, bool) -> bool) -> Vec<(i64, i64)> {
        let mut pts: Vec<i64> = Vec::with_capacity((a.len() + b.len()) * 2);
        for &(s, e) in a.iter().chain(b.iter()) {
            pts.push(s);
            pts.push(e);
        }
        pts.sort_unstable();
        pts.dedup();
        let inside = |iv: &[(i64, i64)], v: i64| -> bool {
            match iv.binary_search_by(|&(s, _)| s.cmp(&v)) {
                Ok(_) => true,
                Err(0) => false,
                Err(i) => v < iv[i - 1].1,
            }
        };
        let mut out: Vec<(i64, i64)> = Vec::new();
        for w in pts.windows(2) {
            let (s, e) = (w[0], w[1]);
            if f(inside(a, s), inside(b, s)) {
                if let Some(last) = out.last_mut() {
                    if last.1 == s {
                        last.1 = e;
                        continue;
                    }
                }
                out.push((s, e));
            }
        }
        out
    }
    /// toggles membership of `[start, end]` (inclusive)
    pub fn xor(&mut self, start: i32, end: i32) {
        let other = [(start as i64, end as i64 + 1)];
        self.iv = Self::combine(&self.iv, &other, |a, b| a ^ b);
    }
    pub fn intersect(&mut self, other: &RangeSet) {
        self.iv = Self::combine(&self.iv, &other.iv, |a, b| a && b);
    }
    pub fn add_all(&mut self, other: &RangeSet) {
        self.iv = Self::combine(&self.iv, &other.iv, |a, b| a || b);
    }
    pub fn remove_all(&mut self, other: &RangeSet) {
        self.iv = Self::combine(&self.iv, &other.iv, |a, b| a && !b);
    }
    pub fn iter(&self) -> impl Iterator<Item = i32> + '_ {
        self.iv.iter().flat_map(|&(s, e)| (s..e).map(|v| v as i32))
    }
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Direction {
    Left,
    Right,
}

/// Contents of every tile a geometry touches at one zoom level.
pub struct TiledGeometry {
    /// tile (x, y) -> list of groups (each group: outer ring then holes, or a list of line pieces)
    pub tile_contents: FxHashMap<(i32, i32), Vec<Vec<Seq>>>,
    extents: Extents,
    buffer: f64,
    neighbor_buffer: f64,
    area: bool,
    max_tiles: i32,
    filled_ranges: Option<FxHashMap<i32, RangeSet>>,
}

#[derive(Debug)]
pub struct BadPolygonFill;

#[inline]
fn floor_i(v: f64) -> i32 {
    v.floor() as i32
}

#[inline]
fn wrap_int(value: i32, max: i32) -> i32 {
    let mut v = value % max;
    if v < 0 {
        v += max;
    }
    v
}

/// Arena of sequences referenced while slicing a single group.
struct Arena {
    seqs: Vec<Seq>,
}

impl Arena {
    #[inline]
    fn add_point(&mut self, idx: usize, x: f64, y: f64) {
        let s = &mut self.seqs[idx];
        if let Some(last) = s.last() {
            if last[0] == x && last[1] == y {
                return;
            }
        }
        s.push([x, y]);
    }
    /// `ScalingSequence(scale=256, relX=0, relY)`
    #[inline]
    fn add_scaled(&mut self, idx: usize, rel_y: f64, x: f64, y: f64) {
        self.add_point(idx, 256.0 * (x - 0.0), 256.0 * (y - rel_y));
    }
    fn close_ring(&mut self, idx: usize) {
        let s = &mut self.seqs[idx];
        if !s.is_empty() {
            let first = s[0];
            let last = s[s.len() - 1];
            if first[0] != last[0] || first[1] != last[1] {
                s.push(first);
            }
        }
    }
}

struct SkippedSegment {
    side: Direction,
    lo: i32,
    hi: i32,
    asc: bool,
}

impl TiledGeometry {
    fn new(extents: Extents, buffer: f64, z: u8, area: bool) -> Self {
        TiledGeometry {
            tile_contents: FxHashMap::default(),
            extents,
            buffer,
            neighbor_buffer: buffer + NEIGHBOR_BUFFER_EPS,
            area,
            max_tiles: 1 << z,
            filled_ranges: None,
        }
    }

    /// `slicePointsIntoTiles`
    pub fn slice_points(extents: Extents, buffer: f64, z: u8, coords: &[Coord]) -> TiledGeometry {
        let mut result = TiledGeometry::new(extents, buffer, z, false);
        for c in coords {
            result.slice_point(*c);
        }
        result
    }

    fn slice_point(&mut self, coord: Coord) {
        let world_x = coord[0];
        let world_y = coord[1];
        let min_x = floor_i(world_x - self.neighbor_buffer);
        let max_x = floor_i(world_x + self.neighbor_buffer);
        let min_y = self.extents.min_y.max(floor_i(world_y - self.neighbor_buffer));
        let max_y = (self.extents.max_y - 1).min(floor_i(world_y + self.neighbor_buffer));
        for x in min_x..=max_x {
            let tile_x = world_x - x as f64;
            let wrapped_x = wrap_int(x, self.max_tiles);
            if self.extents.test_x(wrapped_x) {
                for y in min_y..=max_y {
                    if self.extents.test(wrapped_x, y) {
                        let tile_y = world_y - y as f64;
                        let entry = self.tile_contents.entry((wrapped_x, y)).or_insert_with(|| vec![vec![]]);
                        entry[0].push(vec![[tile_x * 256.0, tile_y * 256.0]]);
                    }
                }
            }
        }
    }

    /// `TiledGeometry.sliceIntoTiles(groups, buffer, area, z, extents)`
    pub fn slice_into_tiles(
        groups: &[Vec<Seq>],
        buffer: f64,
        area: bool,
        z: u8,
        extents: Extents,
    ) -> Result<TiledGeometry, BadPolygonFill> {
        let mut result = TiledGeometry::new(extents, buffer, z, area);
        let (left, right) = result.slice_world_copy(groups, 0)?;
        if right {
            result.slice_world_copy(groups, -result.max_tiles)?;
        }
        if left {
            result.slice_world_copy(groups, result.max_tiles)?;
        }
        Ok(result)
    }

    /// `slice_into_tiles` for polygon groups whose every vertex is more than the buffer away from the edges of the
    /// same tile, so all of it lands in that tile unclipped. Mirrors the general path step by step: `slice_x` makes x
    /// relative to the column and drops repeated points, closes the ring; `slice_y` scales by 256 relative to the
    /// row, drops repeated points and closes it; rings under 4 points are dropped, and a group whose outer ring is
    /// dropped. `None` when the polygons don't fit in one tile.
    pub fn single_tile(groups: &[Vec<Seq>], buffer: f64, z: u8, extents: Extents) -> Option<TiledGeometry> {
        let nb = buffer + NEIGHBOR_BUFFER_EPS;
        let mut tile: Option<(i32, i32)> = None;
        for ring in groups.iter().flatten() {
            if ring.len() < 4 {
                return None;
            }
            for c in ring {
                let (tx, ty) = (floor_i(c[0] - nb), floor_i(c[1] - nb));
                if floor_i(c[0] + nb) != tx || floor_i(c[1] + nb) != ty || tile.is_some_and(|t| t != (tx, ty)) {
                    return None;
                }
                tile = Some((tx, ty));
            }
        }
        let (tx, ty) = tile?;
        let mut result = TiledGeometry::new(extents, buffer, z, true);
        if tx < 0 || tx >= result.max_tiles || !extents.test_x(tx) || !extents.test(tx, ty) {
            return None;
        }
        let close = |s: &mut Seq| {
            if let (Some(&first), Some(&last)) = (s.first(), s.last()) {
                if first[0] != last[0] || first[1] != last[1] {
                    s.push(first);
                }
            }
        };
        let push = |s: &mut Seq, p: Coord| {
            if s.last().is_none_or(|l| l[0] != p[0] || l[1] != p[1]) {
                s.push(p);
            }
        };
        let (fx, fy) = (tx as f64, ty as f64);
        let mut out_groups = Vec::with_capacity(groups.len());
        for group in groups {
            let mut out: Vec<Seq> = Vec::with_capacity(group.len());
            for (i, ring) in group.iter().enumerate() {
                let mut column: Seq = Vec::with_capacity(ring.len() + 1);
                for c in ring {
                    push(&mut column, [c[0] - fx, c[1]]);
                }
                close(&mut column);
                let mut tiled: Seq = Vec::with_capacity(column.len() + 1);
                for c in &column {
                    push(&mut tiled, [256.0 * (c[0] - 0.0), 256.0 * (c[1] - fy)]);
                }
                close(&mut tiled);
                if tiled.len() >= 4 {
                    out.push(tiled);
                } else if i == 0 {
                    break;
                }
            }
            if !out.is_empty() {
                out_groups.push(out);
            }
        }
        if !out_groups.is_empty() {
            result.tile_contents.insert((tx, ty), out_groups);
        }
        Some(result)
    }

    /// Returns filled tiles (ordering is irrelevant to the output since features get sorted).
    pub fn filled_tiles(&self) -> Vec<(i32, i32)> {
        let mut out = Vec::new();
        if let Some(fr) = &self.filled_ranges {
            for (&x, set) in fr.iter() {
                for y in set.iter() {
                    if self.extents.test(x, y) && !self.tile_contents.contains_key(&(x, y)) {
                        out.push((x, y));
                    }
                }
            }
        }
        out
    }

    fn slice_world_copy(&mut self, groups: &[Vec<Seq>], x_offset: i32) -> Result<(bool, bool), BadPolygonFill> {
        let mut overflow_left = false;
        let mut overflow_right = false;
        for group in groups {
            let mut arena = Arena { seqs: Vec::new() };
            let mut in_progress: FxHashMap<(i32, i32), Vec<usize>> = FxHashMap::default();
            for (i, segment) in group.iter().enumerate() {
                let is_outer = i == 0;
                let x_slices = self.slice_x(segment);
                for (x_key, stripes) in x_slices {
                    let x = x_key + x_offset;
                    if x >= self.max_tiles {
                        overflow_right = true;
                    } else if x < 0 {
                        overflow_left = true;
                    } else {
                        for stripe in &stripes {
                            let filled = self.slice_y(stripe, x, is_outer, &mut in_progress, &mut arena)?;
                            if self.area {
                                if let Some(filled) = filled {
                                    if is_outer {
                                        self.add_filled_range(x, filled);
                                    } else {
                                        self.remove_filled_range(x, &filled);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            self.add_shape_to_results(in_progress, arena);
        }
        Ok((overflow_left, overflow_right))
    }

    fn add_shape_to_results(&mut self, in_progress: FxHashMap<(i32, i32), Vec<usize>>, mut arena: Arena) {
        let min_points = if self.area { 4 } else { 2 };
        for (tile, seqs) in in_progress {
            if self.area && arena.seqs[seqs[0]].len() < 4 {
                continue;
            }
            let mut out: Vec<Seq> = Vec::with_capacity(seqs.len());
            for &s in &seqs {
                if arena.seqs[s].len() >= min_points {
                    out.push(std::mem::take(&mut arena.seqs[s]));
                }
            }
            if !out.is_empty() && self.extents.test(tile.0, tile.1) {
                self.tile_contents.entry(tile).or_default().push(out);
            }
        }
    }

    /// Returns x column -> stripe segments in creation order.
    fn slice_x(&self, segment: &[Coord]) -> Vec<(i32, Vec<Seq>)> {
        let left_limit = -self.buffer;
        let right_limit = 1.0 + self.buffer;
        let mut columns: Vec<(i32, Vec<Seq>)> = Vec::new();
        let mut column_idx: FxHashMap<i32, usize> = FxHashMap::default();
        // active slice for column x: (column index, slice index)
        let mut x_slices: FxHashMap<i32, (usize, usize)> = FxHashMap::default();
        let add = |columns: &mut Vec<(i32, Vec<Seq>)>, at: (usize, usize), x: f64, y: f64| {
            let s = &mut columns[at.0].1[at.1];
            if let Some(last) = s.last() {
                if last[0] == x && last[1] == y {
                    return;
                }
            }
            s.push([x, y]);
        };
        let end = segment.len().saturating_sub(1);
        for i in 0..end {
            let ax = segment[i][0];
            let ay = segment[i][1];
            let bx = segment[i + 1][0];
            let by = segment[i + 1][1];
            let min_x = ax.min(bx);
            let max_x = ax.max(bx);
            let start_x = floor_i(min_x - self.neighbor_buffer);
            let end_x = floor_i(max_x + self.neighbor_buffer);
            for x in start_x..=end_x {
                let ax_tile = ax - x as f64;
                let bx_tile = bx - x as f64;
                let at = match x_slices.get(&x) {
                    Some(&at) => at,
                    None => {
                        let ci = *column_idx.entry(x).or_insert_with(|| {
                            columns.push((x, Vec::new()));
                            columns.len() - 1
                        });
                        columns[ci].1.push(Vec::new());
                        let at = (ci, columns[ci].1.len() - 1);
                        x_slices.insert(x, at);
                        at
                    }
                };
                let mut exited = false;
                if ax_tile < left_limit {
                    if bx_tile > left_limit {
                        let t = (left_limit - ax_tile) / (bx_tile - ax_tile);
                        add(&mut columns, at, left_limit, ay + (by - ay) * t);
                    }
                } else if ax_tile > right_limit {
                    if bx_tile < right_limit {
                        let t = (right_limit - ax_tile) / (bx_tile - ax_tile);
                        add(&mut columns, at, right_limit, ay + (by - ay) * t);
                    }
                } else {
                    add(&mut columns, at, ax_tile, ay);
                }
                if bx_tile < left_limit && ax_tile >= left_limit {
                    let t = (left_limit - ax_tile) / (bx_tile - ax_tile);
                    add(&mut columns, at, left_limit, ay + (by - ay) * t);
                    exited = true;
                }
                if bx_tile > right_limit && ax_tile <= right_limit {
                    let t = (right_limit - ax_tile) / (bx_tile - ax_tile);
                    add(&mut columns, at, right_limit, ay + (by - ay) * t);
                    exited = true;
                }
                if !self.area && exited {
                    x_slices.remove(&x);
                }
            }
        }
        // add the last point
        if !segment.is_empty() {
            let ax = segment[segment.len() - 1][0];
            let ay = segment[segment.len() - 1][1];
            let start_x = floor_i(ax - self.neighbor_buffer);
            let end_x = floor_i(ax + self.neighbor_buffer);
            for x in (start_x - 1)..=(end_x + 1) {
                let ax_tile = ax - x as f64;
                if let Some(&at) = x_slices.get(&x) {
                    if ax_tile >= left_limit && ax_tile <= right_limit {
                        add(&mut columns, at, ax_tile, ay);
                    }
                }
            }
        }
        if self.area {
            for &(ci, si) in x_slices.values() {
                let s = &mut columns[ci].1[si];
                if !s.is_empty() {
                    let first = s[0];
                    let last = s[s.len() - 1];
                    if first[0] != last[0] || first[1] != last[1] {
                        s.push(first);
                    }
                }
            }
        }
        columns.retain(|(x, _)| self.extents.test_x(wrap_int(*x, self.max_tiles)));
        columns
    }

    fn slice_y(
        &self,
        stripe: &[Coord],
        x: i32,
        outer: bool,
        in_progress: &mut FxHashMap<(i32, i32), Vec<usize>>,
        arena: &mut Arena,
    ) -> Result<Option<RangeSet>, BadPolygonFill> {
        if stripe.is_empty() {
            return Ok(None);
        }
        let buffer = self.buffer;
        let left_edge = -buffer;
        let right_edge = 1.0 + buffer;
        let mut tile_ys_with_detail: Option<BTreeSet<i32>> = None;
        let mut right_filled: Option<RangeSet> = None;
        let mut left_filled: Option<RangeSet> = None;
        let mut y_slices: FxHashMap<i32, usize> = FxHashMap::default();
        if x < 0 || x >= self.max_tiles {
            return Ok(None);
        }
        let mut skipped: Vec<SkippedSegment> = Vec::new();
        let area = self.area;
        let nb = self.neighbor_buffer;

        for i in 0..stripe.len() - 1 {
            let ax = stripe[i][0];
            let ay = stripe[i][1];
            let bx = stripe[i + 1][0];
            let by = stripe[i + 1][1];
            let min_y = ay.min(by);
            let max_y = ay.max(by);
            let extent_min_y = self.extents.min_y;
            let extent_max_y = self.extents.max_y;
            let start_y = extent_min_y.max(floor_i(min_y - nb));
            let end_start_y = extent_min_y.max(floor_i(min_y + nb));
            let start_end_y = (extent_max_y - 1).min(floor_i(max_y - nb));
            let end_y = (extent_max_y - 1).min(floor_i(max_y + nb));
            let on_right_edge = area && ax == bx && ax == right_edge;
            let on_left_edge = area && ax == bx && ax == left_edge;

            let mut y = start_y;
            while y <= end_y {
                if area && y > end_start_y && y < start_end_y && (on_right_edge || on_left_edge) {
                    let detail = tile_ys_with_detail.get_or_insert_with(|| y_slices.keys().copied().collect());
                    let next = detail.range(y..).next().copied();
                    let next_non_edge_tile = match next {
                        None => start_end_y,
                        Some(n) => n.min(start_end_y),
                    };
                    let end_skip = next_non_edge_tile - 1;
                    if end_skip >= y {
                        skipped.push(SkippedSegment {
                            side: if on_left_edge { Direction::Left } else { Direction::Right },
                            lo: y,
                            hi: end_skip,
                            asc: by > ay,
                        });
                        if right_filled.is_none() {
                            right_filled = Some(RangeSet::default());
                            left_filled = Some(RangeSet::default());
                        }
                        if on_right_edge {
                            right_filled.as_mut().unwrap().xor(y, end_skip);
                        } else {
                            left_filled.as_mut().unwrap().xor(y, end_skip);
                        }
                        y = next_non_edge_tile;
                    }
                }

                let top_limit = y as f64 - buffer;
                let bottom_limit = y as f64 + 1.0 + buffer;
                let rel_y = y as f64;
                let slice = match y_slices.get(&y) {
                    Some(&s) => s,
                    None => {
                        if let Some(d) = tile_ys_with_detail.as_mut() {
                            d.insert(y);
                        }
                        arena.seqs.push(Vec::new());
                        let s = arena.seqs.len() - 1;
                        y_slices.insert(y, s);
                        let to_add_to = in_progress.entry((x, y)).or_default();
                        if area && !outer && to_add_to.is_empty() {
                            if !self.is_filled(x, y) {
                                return Err(BadPolygonFill);
                            }
                            let min = -256.0 * buffer;
                            let max = 256.0 - min;
                            arena.seqs.push(vec![[min, min], [max, min], [max, max], [min, max], [min, min]]);
                            to_add_to.push(arena.seqs.len() - 1);
                        }
                        to_add_to.push(s);
                        if area {
                            if let (Some(lf), Some(rf)) = (&left_filled, &right_filled) {
                                if !skipped.is_empty() && (lf.contains(y) || rf.contains(y)) {
                                    for seg in &skipped {
                                        if seg.lo <= y && seg.hi >= y {
                                            let top = y as f64 - buffer;
                                            let bottom = y as f64 + 1.0 + buffer;
                                            let start = if seg.asc { top } else { bottom };
                                            let end = if seg.asc { bottom } else { top };
                                            let edge_x =
                                                if seg.side == Direction::Left { -buffer } else { 1.0 + buffer };
                                            arena.add_scaled(s, rel_y, edge_x, start);
                                            arena.add_scaled(s, rel_y, edge_x, end);
                                        }
                                    }
                                }
                            }
                        }
                        s
                    }
                };

                let mut exited = false;
                if ay < top_limit {
                    if by > top_limit {
                        let t = (top_limit - ay) / (by - ay);
                        arena.add_scaled(slice, rel_y, ax + (bx - ax) * t, top_limit);
                    }
                } else if ay > bottom_limit {
                    if by < bottom_limit {
                        let t = (bottom_limit - ay) / (by - ay);
                        arena.add_scaled(slice, rel_y, ax + (bx - ax) * t, bottom_limit);
                    }
                } else {
                    arena.add_scaled(slice, rel_y, ax, ay);
                }
                if by < top_limit && ay >= top_limit {
                    let t = (top_limit - ay) / (by - ay);
                    arena.add_scaled(slice, rel_y, ax + (bx - ax) * t, top_limit);
                    exited = true;
                }
                if by > bottom_limit && ay <= bottom_limit {
                    let t = (bottom_limit - ay) / (by - ay);
                    arena.add_scaled(slice, rel_y, ax + (bx - ax) * t, bottom_limit);
                    exited = true;
                }
                if !area && exited {
                    y_slices.remove(&y);
                }
                y += 1;
            }
        }

        // add the last point
        let last = stripe.len() - 1;
        let ax = stripe[last][0];
        let ay = stripe[last][1];
        let start_y = floor_i(ay - nb);
        let end_y = floor_i(ay + nb);
        for y in (start_y - 1)..=(end_y + 1) {
            if let Some(&slice) = y_slices.get(&y) {
                let k1 = y as f64 - buffer;
                let k2 = y as f64 + 1.0 + buffer;
                if ay >= k1 && ay <= k2 {
                    arena.add_scaled(slice, y as f64, ax, ay);
                }
            }
        }
        if area {
            for &s in y_slices.values() {
                arena.close_ring(s);
            }
        }
        Ok(match (right_filled, left_filled) {
            (Some(mut r), Some(l)) => {
                r.intersect(&l);
                Some(r)
            }
            _ => None,
        })
    }

    fn add_filled_range(&mut self, x: i32, range: RangeSet) {
        if range.is_empty() {
            return;
        }
        let fr = self.filled_ranges.get_or_insert_with(FxHashMap::default);
        match fr.get_mut(&x) {
            None => {
                fr.insert(x, range);
            }
            Some(existing) => existing.add_all(&range),
        }
    }

    fn remove_filled_range(&mut self, x: i32, range: &RangeSet) {
        if range.is_empty() {
            return;
        }
        let fr = self.filled_ranges.get_or_insert_with(FxHashMap::default);
        if let Some(existing) = fr.get_mut(&x) {
            existing.remove_all(range);
        }
    }

    fn is_filled(&self, x: i32, y: i32) -> bool {
        match &self.filled_ranges {
            None => false,
            Some(fr) => fr.get(&x).is_some_and(|s| s.contains(y)),
        }
    }
}

#[cfg(test)]
mod tests {
    fn lcg(s: &mut u64) -> u64 {
        *s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        *s >> 33
    }

    #[test]
    fn single_tile_matches_slicing() {
        let z = 10u8;
        let buffer = 4.0 / 256.0;
        let mut s = 3;
        let (mut fast, mut total) = (0, 0);
        for _ in 0..5000 {
            let (tx, ty) = ((lcg(&mut s) % 1024) as f64, (lcg(&mut s) % 1024) as f64);
            let mut groups = Vec::new();
            for _ in 0..1 + lcg(&mut s) % 3 {
                let (cx, cy) = (tx + (lcg(&mut s) % 1000) as f64 / 1000.0, ty + (lcg(&mut s) % 1000) as f64 / 1000.0);
                let r = (1 + lcg(&mut s) % 300) as f64 / 1000.0;
                let mut group = Vec::new();
                for ring in 0..1 + lcg(&mut s) % 2 {
                    let rr = if ring == 0 { r } else { r / 3.0 };
                    let n = 3 + (lcg(&mut s) % 8) as usize;
                    let mut seq: Seq = (0..n)
                        .map(|k| {
                            let a = k as f64 / n as f64 * std::f64::consts::TAU;
                            let d = rr * (0.5 + (lcg(&mut s) % 50) as f64 / 100.0);
                            // repeated points, like simplified geometry can have
                            let d = if lcg(&mut s).is_multiple_of(9) { rr * 0.5 } else { d };
                            [cx + d * a.cos(), cy + d * a.sin()]
                        })
                        .collect();
                    if lcg(&mut s).is_multiple_of(7) {
                        let p = seq[0];
                        seq.insert(1, p);
                    }
                    seq.push(seq[0]);
                    group.push(seq);
                }
                groups.push(group);
            }
            total += 1;
            if let Some(a) = TiledGeometry::single_tile(&groups, buffer, z, Extents::world(z)) {
                fast += 1;
                let b = TiledGeometry::slice_into_tiles(&groups, buffer, true, z, Extents::world(z)).ok().unwrap();
                assert_eq!(a.tile_contents, b.tile_contents, "{groups:?}");
                assert!(b.filled_tiles().is_empty());
            }
        }
        assert!(fast > 1000 && fast < total, "{fast} of {total}");
    }

    use super::*;

    #[test]
    fn rangeset_ops() {
        let mut a = RangeSet::default();
        a.xor(2, 5);
        assert!(a.contains(2) && a.contains(5) && !a.contains(6) && !a.contains(1));
        a.xor(4, 8);
        assert_eq!(a.iter().collect::<Vec<_>>(), vec![2, 3, 6, 7, 8]);
        let mut b = RangeSet::default();
        b.xor(3, 7);
        a.intersect(&b);
        assert_eq!(a.iter().collect::<Vec<_>>(), vec![3, 6, 7]);
        let mut c = RangeSet::default();
        c.xor(0, 10);
        c.remove_all(&a);
        assert_eq!(c.iter().collect::<Vec<_>>(), vec![0, 1, 2, 4, 5, 8, 9, 10]);
    }

    #[test]
    fn square_polygon_fills_interior_tiles() {
        // a polygon spanning tiles 1..=3 at z3 (8 tiles across) should fill tile (2,2)
        let ring = vec![[1.5, 1.5], [3.5, 1.5], [3.5, 3.5], [1.5, 3.5], [1.5, 1.5]];
        let tiled =
            TiledGeometry::slice_into_tiles(&[vec![ring]], 4.0 / 256.0, true, 3, Extents::world(3)).ok().unwrap();
        assert_eq!(tiled.filled_tiles(), vec![(2, 2)]);
        assert_eq!(tiled.tile_contents.len(), 8);
    }
}
