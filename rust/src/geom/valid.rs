//! Fast exact integer-grid validity test for polygon pieces snapped to the 1/16 pixel tile grid.
//!
//! Checks OGC Simple Features polygon validity on the 1/16 pixel integer grid:
//! - Single-ring polygons are decided completely (exact match with JTS `IsValidOp`).
//! - Multi-ring polygons and multipolygons whose rings are pairwise disjoint are also decided in pure
//!   integer arithmetic (ring simplicity, no fold-backs, holes strictly inside their shell, no nested
//!   holes, and multipolygon shells outside one another's filled interiors).
//! - If two distinct rings touch at a vertex or edge (rare), returns `None` so the caller runs the
//!   `i_overlay` OGC topology builder to split any pinch or disconnected interior.

use super::{Coord, JGeom, Seq};

/// Exact grid validity check for a snapped geometry produced by `pointwise_round`.
///
/// Returns `Some(true)` if the geometry is provably OGC-valid on the 1/16 pixel grid, `Some(false)` if
/// provably invalid, or `None` if coordinates are off-grid or distinct rings touch and require the
/// full overlay topology check.
pub fn snapped_geometry_is_valid(g: &JGeom) -> Option<bool> {
    if g.is_empty() {
        return Some(true);
    }
    match g {
        JGeom::Polygon(rings) => {
            if rings.len() == 1 {
                single_ring_polygon_is_valid(&rings[0])
            } else {
                disjoint_rings_valid(std::slice::from_ref(rings))
            }
        }
        JGeom::MultiPolygon(polys) => {
            let non_empty: Vec<&Vec<Seq>> = polys.iter().filter(|p| !p.is_empty() && !p[0].is_empty()).collect();
            if non_empty.is_empty() {
                Some(true)
            } else if non_empty.len() == 1 && non_empty[0].len() == 1 {
                single_ring_polygon_is_valid(&non_empty[0][0])
            } else {
                disjoint_rings_valid_refs(&non_empty)
            }
        }
        // Any non-polygonal remnant (for example when a shell collapsed while a hole survived) needs repair.
        _ => Some(false),
    }
}

/// Returns `Some(valid)` if the ring could be checked exactly, `None` if coordinates are not on the
/// 1/16 pixel integer grid.
pub fn single_ring_polygon_is_valid(ring: &[Coord]) -> Option<bool> {
    let pts = match parse_grid_ring(ring)? {
        Ok(pts) => pts,
        Err(()) => return Some(false),
    };
    let n = pts.len();
    let nseg = n - 1;
    if nseg <= 3 {
        // triangle without fold-back: all segment pairs are adjacent
        return Some(true);
    }
    // sweep over segments sorted by min x to find any contact between non-adjacent segments
    let mut order: Vec<u32> = (0..nseg as u32).collect();
    let minx = |i: u32| pts[i as usize][0].min(pts[i as usize + 1][0]);
    order.sort_unstable_by_key(|&i| minx(i));
    let adjacent = |i: usize, j: usize| -> bool {
        let d = i.abs_diff(j);
        d <= 1 || d >= n - 2
    };
    for (k, &si) in order.iter().enumerate() {
        let i = si as usize;
        let (a, b) = (pts[i], pts[i + 1]);
        let max_x = a[0].max(b[0]);
        let (min_y, max_y) = (a[1].min(b[1]), a[1].max(b[1]));
        for &sj in &order[k + 1..] {
            let j = sj as usize;
            let (c, d) = (pts[j], pts[j + 1]);
            if c[0].min(d[0]) > max_x {
                break;
            }
            if c[1].max(d[1]) < min_y || c[1].min(d[1]) > max_y {
                continue;
            }
            if adjacent(i, j) {
                continue;
            }
            if segments_touch(a, b, c, d) {
                return Some(false);
            }
        }
    }
    Some(true)
}

struct GridRing {
    pts: Vec<[i64; 2]>,
    bbox: [i64; 4],
}

fn parse_grid_ring(ring: &[Coord]) -> Option<Result<Vec<[i64; 2]>, ()>> {
    let mut pts: Vec<[i64; 2]> = Vec::with_capacity(ring.len());
    for c in ring {
        let x = c[0] * 16.0;
        let y = c[1] * 16.0;
        if !x.is_finite() || !y.is_finite() || x != x.trunc() || y != y.trunc() || x.abs() > 1e12 || y.abs() > 1e12 {
            return None;
        }
        let p = [x as i64, y as i64];
        if pts.last() != Some(&p) {
            pts.push(p);
        }
    }
    let n = pts.len();
    if n < 4 || pts[0] != pts[n - 1] {
        return Some(Err(()));
    }
    let nseg = n - 1;
    // fold-back (collinear overlap) between consecutive segments, including the closing pair
    for i in 0..nseg {
        let a = pts[i];
        let b = pts[i + 1];
        let c = if i + 2 < n { pts[i + 2] } else { pts[1] };
        if cross(a, b, c) == 0 && dot(a, b, c) > 0 {
            return Some(Err(()));
        }
    }
    Some(Ok(pts))
}

fn ring_bbox(pts: &[[i64; 2]]) -> [i64; 4] {
    let (mut min_x, mut min_y) = (i64::MAX, i64::MAX);
    let (mut max_x, mut max_y) = (i64::MIN, i64::MIN);
    for &[x, y] in pts {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    [min_x, min_y, max_x, max_y]
}

fn disjoint_rings_valid(polys: &[Vec<Seq>]) -> Option<bool> {
    let refs: Vec<&Vec<Seq>> = polys.iter().collect();
    disjoint_rings_valid_refs(&refs)
}

fn disjoint_rings_valid_refs(polys: &[&Vec<Seq>]) -> Option<bool> {
    #[derive(Clone, Copy)]
    struct SegRef {
        ring_id: u32,
        seg_idx: u32,
        nseg: u32,
        a: [i64; 2],
        b: [i64; 2],
    }

    let mut grid_polys: Vec<Vec<GridRing>> = Vec::with_capacity(polys.len());
    let mut segs: Vec<SegRef> = Vec::new();
    let mut next_ring_id = 0u32;

    for poly in polys {
        if poly.is_empty() || poly[0].is_empty() {
            return Some(false);
        }
        let mut rings = Vec::with_capacity(poly.len());
        for r in *poly {
            let pts = match parse_grid_ring(r)? {
                Ok(pts) => pts,
                Err(()) => return Some(false),
            };
            let nseg = (pts.len() - 1) as u32;
            let ring_id = next_ring_id;
            next_ring_id += 1;
            for i in 0..nseg as usize {
                segs.push(SegRef { ring_id, seg_idx: i as u32, nseg, a: pts[i], b: pts[i + 1] });
            }
            let bbox = ring_bbox(&pts);
            rings.push(GridRing { pts, bbox });
        }
        grid_polys.push(rings);
    }

    // Global x-sweep across all segments of all rings.
    segs.sort_unstable_by_key(|s| s.a[0].min(s.b[0]));
    let mut cross_ring_touch = false;
    for k in 0..segs.len() {
        let s1 = segs[k];
        let max_x = s1.a[0].max(s1.b[0]);
        let (min_y, max_y) = (s1.a[1].min(s1.b[1]), s1.a[1].max(s1.b[1]));
        for s2 in &segs[k + 1..] {
            if s2.a[0].min(s2.b[0]) > max_x {
                break;
            }
            if s2.a[1].max(s2.b[1]) < min_y || s2.a[1].min(s2.b[1]) > max_y {
                continue;
            }
            if s1.ring_id == s2.ring_id {
                let d = s1.seg_idx.abs_diff(s2.seg_idx);
                if d <= 1 || d >= s1.nseg - 1 {
                    continue;
                }
                if segments_touch(s1.a, s1.b, s2.a, s2.b) {
                    return Some(false);
                }
            } else if !cross_ring_touch && segments_touch(s1.a, s1.b, s2.a, s2.b) {
                // Keep sweeping same-ring segments in case a ring self-intersects, otherwise defer
                // touching rings to the overlay builder so OGC pinches/splits are handled exactly.
                cross_ring_touch = true;
            }
        }
    }
    if cross_ring_touch {
        return None;
    }

    // All rings are pairwise disjoint Jordan curves: verify containment invariants.
    for rings in &grid_polys {
        let shell = &rings[0];
        let holes = &rings[1..];
        for h in holes {
            if !point_strictly_in_ring(h.pts[0], shell) {
                return Some(false);
            }
        }
        for i in 0..holes.len() {
            for j in (i + 1)..holes.len() {
                if point_strictly_in_ring(holes[i].pts[0], &holes[j])
                    || point_strictly_in_ring(holes[j].pts[0], &holes[i])
                {
                    return Some(false);
                }
            }
        }
    }

    for i in 0..grid_polys.len() {
        let pt = grid_polys[i][0].pts[0];
        for (j, other) in grid_polys.iter().enumerate() {
            if i == j {
                continue;
            }
            if point_strictly_in_ring(pt, &other[0]) && !other[1..].iter().any(|h| point_strictly_in_ring(pt, h)) {
                return Some(false);
            }
        }
    }

    Some(true)
}

/// Ray-casting point-in-ring test for a point guaranteed not to lie on `ring`'s boundary.
fn point_strictly_in_ring(pt: [i64; 2], ring: &GridRing) -> bool {
    let [min_x, min_y, max_x, max_y] = ring.bbox;
    if pt[0] <= min_x || pt[0] >= max_x || pt[1] <= min_y || pt[1] >= max_y {
        return false;
    }
    let mut inside = false;
    for seg in ring.pts.windows(2) {
        let (a, b) = (seg[0], seg[1]);
        if (a[1] > pt[1]) != (b[1] > pt[1]) {
            let c = cross(a, b, pt);
            if if b[1] > a[1] { c > 0 } else { c < 0 } {
                inside = !inside;
            }
        }
    }
    inside
}

#[inline]
fn cross(a: [i64; 2], b: [i64; 2], c: [i64; 2]) -> i128 {
    (b[0] - a[0]) as i128 * (c[1] - a[1]) as i128 - (b[1] - a[1]) as i128 * (c[0] - a[0]) as i128
}

/// dot product of (a - b) and (c - b): positive when a and c lie on the same side of b
#[inline]
fn dot(a: [i64; 2], b: [i64; 2], c: [i64; 2]) -> i128 {
    (a[0] - b[0]) as i128 * (c[0] - b[0]) as i128 + (a[1] - b[1]) as i128 * (c[1] - b[1]) as i128
}

#[inline]
fn on_segment(p: [i64; 2], q: [i64; 2], r: [i64; 2]) -> bool {
    // q collinear with p-r: is q within the bounding box of p-r?
    q[0] >= p[0].min(r[0]) && q[0] <= p[0].max(r[0]) && q[1] >= p[1].min(r[1]) && q[1] <= p[1].max(r[1])
}

/// Closed segment intersection test (any shared point).
fn segments_touch(a: [i64; 2], b: [i64; 2], c: [i64; 2], d: [i64; 2]) -> bool {
    let o1 = cross(a, b, c).signum();
    let o2 = cross(a, b, d).signum();
    let o3 = cross(c, d, a).signum();
    let o4 = cross(c, d, b).signum();
    if o1 != o2 && o3 != o4 {
        return true;
    }
    (o1 == 0 && on_segment(a, c, b))
        || (o2 == 0 && on_segment(a, d, b))
        || (o3 == 0 && on_segment(c, a, d))
        || (o4 == 0 && on_segment(c, b, d))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(pts: &[(f64, f64)]) -> Vec<Coord> {
        pts.iter().map(|&(x, y)| [x, y]).collect()
    }

    #[test]
    fn square_is_valid() {
        let ring = r(&[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0), (0.0, 0.0)]);
        assert_eq!(single_ring_polygon_is_valid(&ring), Some(true));
    }

    #[test]
    fn bowtie_is_invalid() {
        let ring = r(&[(0.0, 0.0), (10.0, 10.0), (10.0, 0.0), (0.0, 10.0), (0.0, 0.0)]);
        assert_eq!(single_ring_polygon_is_valid(&ring), Some(false));
    }

    #[test]
    fn self_touch_is_invalid() {
        // ring touching itself at (5,0)
        let ring = r(&[(0.0, 0.0), (5.0, 0.0), (10.0, 0.0), (10.0, 10.0), (5.0, 0.0), (0.0, 10.0), (0.0, 0.0)]);
        assert_eq!(single_ring_polygon_is_valid(&ring), Some(false));
    }

    #[test]
    fn spike_is_invalid() {
        let ring = r(&[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (10.0, 5.0), (0.0, 10.0), (0.0, 0.0)]);
        assert_eq!(single_ring_polygon_is_valid(&ring), Some(false));
    }

    #[test]
    fn too_few_points() {
        let ring = r(&[(0.0, 0.0), (10.0, 0.0), (0.0, 0.0)]);
        assert_eq!(single_ring_polygon_is_valid(&ring), Some(false));
    }

    #[test]
    fn disjoint_polygon_with_hole_and_island_multipolygon() {
        let shell = r(&[(0.0, 0.0), (20.0, 0.0), (20.0, 20.0), (0.0, 20.0), (0.0, 0.0)]);
        let hole = r(&[(4.0, 4.0), (4.0, 16.0), (16.0, 16.0), (16.0, 4.0), (4.0, 4.0)]);
        let island = r(&[(6.0, 6.0), (14.0, 6.0), (14.0, 14.0), (6.0, 14.0), (6.0, 6.0)]);
        assert_eq!(snapped_geometry_is_valid(&JGeom::Polygon(vec![shell.clone(), hole.clone()])), Some(true));
        assert_eq!(
            snapped_geometry_is_valid(&JGeom::MultiPolygon(vec![vec![shell.clone(), hole], vec![island.clone()]])),
            Some(true),
        );
        // Without the hole, the island sits inside the solid shell and is invalid.
        assert_eq!(snapped_geometry_is_valid(&JGeom::MultiPolygon(vec![vec![shell], vec![island]])), Some(false));
    }

    #[test]
    fn hole_outside_shell_is_invalid() {
        let shell = r(&[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0), (0.0, 0.0)]);
        let outside_hole = r(&[(12.0, 2.0), (18.0, 2.0), (18.0, 8.0), (12.0, 8.0), (12.0, 2.0)]);
        assert_eq!(snapped_geometry_is_valid(&JGeom::Polygon(vec![shell, outside_hole])), Some(false));
    }

    #[test]
    fn touching_rings_defer_to_overlay() {
        let shell = r(&[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0), (0.0, 0.0)]);
        let tangent_hole = r(&[(5.0, 0.0), (3.0, 4.0), (7.0, 4.0), (5.0, 0.0)]);
        assert_eq!(snapped_geometry_is_valid(&JGeom::Polygon(vec![shell, tangent_hole])), None);
    }
}
