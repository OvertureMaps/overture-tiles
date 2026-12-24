//! Fast exact validity test for the common case Planetiler checks after snapping a polygon piece to the
//! tile grid: a polygon with a single ring whose coordinates lie on the 1/16 pixel grid.
//!
//! Matches JTS 1.20 `IsValidOp` (with `isInvertedRingValid = false`) for single-ring polygons: the ring
//! needs at least 4 distinct points, non-adjacent segments must not touch, and adjacent segments must
//! not overlap. Anything more complex is delegated to GEOS by the caller.

use super::Coord;

/// Returns `Some(valid)` if the ring could be checked exactly, `None` if coordinates are not on the
/// integer grid (caller falls back to GEOS).
pub fn single_ring_polygon_is_valid(ring: &[Coord]) -> Option<bool> {
    let mut pts: Vec<[i64; 2]> = Vec::with_capacity(ring.len());
    for c in ring {
        let x = c[0] * 16.0;
        let y = c[1] * 16.0;
        if x != x.trunc() || y != y.trunc() || x.abs() > 1e12 || y.abs() > 1e12 {
            return None;
        }
        let p = [x as i64, y as i64];
        if pts.last() != Some(&p) {
            pts.push(p);
        }
    }
    let n = pts.len();
    if n < 4 {
        return Some(false);
    }
    if pts[0] != pts[n - 1] {
        return Some(false);
    }
    let nseg = n - 1;
    // fold-back (collinear overlap) between consecutive segments, including the closing pair
    for i in 0..nseg {
        let a = pts[i];
        let b = pts[i + 1];
        let c = if i + 2 < n { pts[i + 2] } else { pts[1] };
        if cross(a, b, c) == 0 && dot(a, b, c) > 0 {
            return Some(false);
        }
    }
    if nseg <= 3 {
        // triangle: all segment pairs are adjacent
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
}
