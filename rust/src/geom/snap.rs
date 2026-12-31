//! Pure-Rust polygon snapping and repair on the 1/16 pixel tile grid, plus world-space polygon repair.
//!
//! Fast path: rounds vertices pointwise to the 1/16 pixel grid (matching Planetiler's `PointwiseRounder`),
//! validates in pure integer arithmetic (`valid::snapped_geometry_is_valid`), and applies `OrientationFixer`
//! when already valid.
//!
//! Slow path: repairs self-intersections, pinches, degenerate spikes, collapsed rings, and invalid hole or
//! multipolygon containment directly on the 1/16 pixel integer grid via `i_overlay`'s iterative snap-rounding
//! engine with OGC Simple Features extraction (`ogc: true`).

use super::{Coord, JGeom, Seq, build_geometry, is_ccw, valid};
use crate::javautil::java_round;
use i_overlay::core::fill_rule::FillRule;
use i_overlay::core::integer::OverlayInt;
use i_overlay::core::overlay::{ContourDirection, IntOverlayOptions, Overlay, ShapeType};
use i_overlay::core::overlay_rule::OverlayRule;
use i_overlay::float::overlay::{FloatOverlay, OverlayOptions};
use i_overlay::i_float::int::point::IntPoint;
use i_overlay::i_shape::int::shape::{IntContour, IntShapes};
use std::cell::RefCell;

const SCALE: f64 = 4096.0 / 256.0;
/// Conservative `i32` coordinate bound (`2^29`, inside `i_overlay`'s `±2^30` engine limit).
const I32_GRID_LIMIT: i64 = 1 << 29;
/// Conservative `i64` coordinate bound (`2^61`, inside `i_overlay`'s `±2^62` engine limit).
const I64_GRID_LIMIT: f64 = (1u64 << 61) as f64;
/// Conservative `FloatOverlay` coordinate bound (`2^500` limit in `i_overlay`, capped to finite world range).
const WORLD_COORD_LIMIT: f64 = (1u64 << 60) as f64;

thread_local! {
    static OVERLAY_I32: RefCell<Overlay<i32>> = RefCell::new(Overlay::new(64));
}

#[derive(Default, Debug, Clone, Copy)]
pub struct SnapStats {
    pub pieces: u64,
    pub fast_valid: u64,
    pub repaired: u64,
    pub failed: u64,
    pub repair_ns: u64,
}

impl SnapStats {
    pub fn add(&mut self, o: &SnapStats) {
        self.pieces += o.pieces;
        self.fast_valid += o.fast_valid;
        self.repaired += o.repaired;
        self.failed += o.failed;
        self.repair_ns += o.repair_ns;
    }
}

/// The polygon piece could not be snapped (non-finite or out-of-range coordinates) and is dropped.
#[derive(Debug)]
pub struct SnapFailed;

/// IllegalArgumentException thrown while building the naive snap (e.g. a ring collapsing to one point).
struct IllegalArgument;

#[inline]
fn make_precise(v: f64) -> f64 {
    java_round(v * SCALE) as f64 / SCALE
}

/// `PointwiseRounder#transformCoordinates`
fn round_seq(s: &Seq) -> Result<Option<Seq>, IllegalArgument> {
    for c in s {
        if !c[0].is_finite() || !c[1].is_finite() {
            return Err(IllegalArgument);
        }
    }
    if s.len() < 4 {
        return Ok(None);
    }
    let mut out: Seq = Vec::with_capacity(s.len());
    let mut last_x = f64::from_bits(1); // Double.MIN_VALUE
    let mut last_y = f64::from_bits(1);
    for c in s {
        let x = make_precise(c[0]);
        let y = make_precise(c[1]);
        if x != last_x || y != last_y {
            out.push([x, y]);
        }
        last_x = x;
        last_y = y;
    }
    Ok(if out.len() < 4 { None } else { Some(out) })
}

/// `GeometryTransformer#transformLinearRing` with the rounder's coordinates
fn round_ring(ring: &Seq) -> Result<JGeom, IllegalArgument> {
    match round_seq(ring)? {
        None => Ok(JGeom::LinearRing(vec![])),
        Some(s) => Ok(JGeom::LinearRing(s)),
    }
}

/// `GeometryTransformer#transformPolygon`
fn round_polygon(rings: &[Seq]) -> Result<JGeom, IllegalArgument> {
    let shell = round_ring(&rings[0])?;
    let shell_empty = shell.is_empty();
    let mut all_valid_rings = !(shell_empty || !matches!(shell, JGeom::LinearRing(_)));
    let mut holes = Vec::new();
    for h in &rings[1..] {
        let h = round_ring(h)?;
        if h.is_empty() {
            continue;
        }
        if !matches!(h, JGeom::LinearRing(_)) {
            all_valid_rings = false;
        }
        holes.push(h);
    }
    if all_valid_rings {
        let mut out: Vec<Seq> = Vec::with_capacity(1 + holes.len());
        if let JGeom::LinearRing(s) = shell {
            out.push(s);
        }
        for h in holes {
            if let JGeom::LinearRing(s) = h {
                out.push(s);
            }
        }
        Ok(JGeom::Polygon(out))
    } else {
        let mut comps = vec![shell];
        comps.extend(holes);
        Ok(build_geometry(comps))
    }
}

fn pointwise_round(g: &JGeom) -> Result<JGeom, IllegalArgument> {
    match g {
        JGeom::Polygon(rings) => {
            if rings.is_empty() || rings[0].is_empty() {
                return Ok(JGeom::Polygon(vec![]));
            }
            round_polygon(rings)
        }
        JGeom::MultiPolygon(polys) => {
            let mut out = Vec::new();
            for p in polys {
                if p.is_empty() || p[0].is_empty() {
                    continue;
                }
                let r = round_polygon(p)?;
                if !r.is_empty() {
                    out.push(r);
                }
            }
            if out.is_empty() {
                return Ok(JGeom::MultiPolygon(vec![]));
            }
            Ok(build_geometry(out))
        }
        other => Ok(other.clone()),
    }
}

/// Planetiler's `OrientationFixer` (shells clockwise, holes counter-clockwise in JTS orientation),
/// applied through `GeometryTransformer` semantics.
struct OrientationFixer {
    last_parent: Option<u64>,
    next_id: u64,
}

impl OrientationFixer {
    fn ring(&mut self, ring: Seq, parent: Option<u64>) -> Seq {
        let is_outer = self.last_parent != parent;
        self.last_parent = parent;
        if is_ccw(&ring) == is_outer { reverse_seq(ring) } else { ring }
    }
    fn polygon(&mut self, rings: Vec<Seq>, parent: Option<u64>) -> Vec<Seq> {
        let _ = parent;
        self.next_id += 1;
        let id = Some(self.next_id);
        rings.into_iter().map(|r| self.ring(r, id)).collect()
    }
    fn transform(&mut self, g: JGeom) -> JGeom {
        match g {
            JGeom::Polygon(rings) => {
                if rings.is_empty() {
                    return JGeom::Polygon(rings);
                }
                JGeom::Polygon(self.polygon(rings, None))
            }
            JGeom::MultiPolygon(polys) => {
                let out: Vec<JGeom> = polys
                    .into_iter()
                    .filter(|p| !p.is_empty() && !p[0].is_empty())
                    .map(|p| JGeom::Polygon(self.polygon(p, None)))
                    .collect();
                if out.is_empty() {
                    return JGeom::MultiPolygon(vec![]);
                }
                build_geometry(out)
            }
            JGeom::LinearRing(s) => JGeom::LinearRing(self.ring(s, None)),
            JGeom::LineString(s) => JGeom::LineString(s),
            JGeom::MultiLineString(parts) => {
                let out: Vec<JGeom> = parts
                    .into_iter()
                    .map(|p| match p {
                        JGeom::LineString(s) | JGeom::LinearRing(s) => JGeom::LineString(s),
                        other => other,
                    })
                    .filter(|p| !p.is_empty())
                    .collect();
                build_geometry(out)
            }
            JGeom::Collection(items) => {
                let out: Vec<JGeom> = items.into_iter().map(|i| self.transform(i)).filter(|i| !i.is_empty()).collect();
                JGeom::Collection(out)
            }
            other => other,
        }
    }
}

fn reverse_seq(mut s: Seq) -> Seq {
    s.reverse();
    s
}

/// JTS `Geometry#reverse`
pub fn reverse(g: JGeom) -> JGeom {
    match g {
        JGeom::LineString(s) => JGeom::LineString(reverse_seq(s)),
        JGeom::LinearRing(s) => JGeom::LinearRing(reverse_seq(s)),
        JGeom::Polygon(rings) => JGeom::Polygon(rings.into_iter().map(reverse_seq).collect()),
        JGeom::MultiPolygon(polys) => {
            JGeom::MultiPolygon(polys.into_iter().map(|p| p.into_iter().map(reverse_seq).collect()).collect())
        }
        JGeom::MultiLineString(parts) => JGeom::MultiLineString(parts.into_iter().map(reverse).collect()),
        JGeom::Collection(items) => JGeom::Collection(items.into_iter().map(reverse).collect()),
        other => other,
    }
}

trait GridInt: OverlayInt {
    fn from_grid(v: i64) -> Self;
    fn to_grid(self) -> i64;
}

impl GridInt for i32 {
    #[inline]
    fn from_grid(v: i64) -> Self {
        v as i32
    }
    #[inline]
    fn to_grid(self) -> i64 {
        self as i64
    }
}

impl GridInt for i64 {
    #[inline]
    fn from_grid(v: i64) -> Self {
        v
    }
    #[inline]
    fn to_grid(self) -> i64 {
        self
    }
}

fn check_grid_bounds(geom: &JGeom) -> Result<bool, SnapFailed> {
    let mut fits_i32 = true;
    let mut check_ring = |ring: &Seq| -> Result<(), SnapFailed> {
        for c in ring {
            let sx = c[0] * SCALE;
            let sy = c[1] * SCALE;
            if !sx.is_finite() || !sy.is_finite() || sx.abs() > I64_GRID_LIMIT || sy.abs() > I64_GRID_LIMIT {
                return Err(SnapFailed);
            }
            let gx = java_round(sx);
            let gy = java_round(sy);
            if gx.abs() > I32_GRID_LIMIT || gy.abs() > I32_GRID_LIMIT {
                fits_i32 = false;
            }
        }
        Ok(())
    };
    match geom {
        JGeom::Polygon(rings) => {
            for r in rings {
                check_ring(r)?;
            }
        }
        JGeom::MultiPolygon(polys) => {
            for p in polys {
                for r in p {
                    check_ring(r)?;
                }
            }
        }
        _ => return Err(SnapFailed),
    }
    Ok(fits_i32)
}

fn twice_signed_area_int<I: GridInt>(pts: &[IntPoint<I>]) -> i128 {
    let n = pts.len();
    if n < 3 {
        return 0;
    }
    let mut sum: i128 = 0;
    let mut prev = pts[n - 1];
    for &cur in pts {
        let (x0, y0) = (prev.x.to_grid() as i128, prev.y.to_grid() as i128);
        let (x1, y1) = (cur.x.to_grid() as i128, cur.y.to_grid() as i128);
        sum += x0 * y1 - y0 * x1;
        prev = cur;
    }
    sum
}

/// Converts a ring into a deduplicated open integer contour oriented CCW (`twice_area > 0`) when non-zero.
fn ring_to_int_contour<I: GridInt>(ring: &Seq) -> Option<(IntContour<I>, i128)> {
    if ring.len() < 3 {
        return None;
    }
    let mut pts: IntContour<I> = Vec::with_capacity(ring.len());
    for c in ring {
        let pt = IntPoint::new(I::from_grid(java_round(c[0] * SCALE)), I::from_grid(java_round(c[1] * SCALE)));
        if pts.last() != Some(&pt) {
            pts.push(pt);
        }
    }
    while pts.len() > 1 && pts.first() == pts.last() {
        pts.pop();
    }
    if pts.len() < 3 {
        return None;
    }
    let area2 = twice_signed_area_int(&pts);
    if area2 < 0 {
        pts.reverse();
    }
    Some((pts, area2))
}

fn run_int_overlay<I: GridInt>(
    ov: &mut Overlay<I>,
    dir: ContourDirection,
    subj: &[IntContour<I>],
    clip: &[IntContour<I>],
    rule: OverlayRule,
    fill: FillRule,
) -> IntShapes<I> {
    ov.clear();
    ov.options = IntOverlayOptions { output_direction: dir, ogc: true, ..Default::default() };
    for c in subj {
        ov.add_contour(c, ShapeType::Subject);
    }
    for c in clip {
        ov.add_contour(c, ShapeType::Clip);
    }
    ov.overlay(rule, fill)
}

fn repair_one_int<I: GridInt>(rings: &[Seq], dir: ContourDirection, ov: &mut Overlay<I>) -> IntShapes<I> {
    if rings.is_empty() {
        return Vec::new();
    }
    let Some((shell, shell_area)) = ring_to_int_contour::<I>(&rings[0]) else {
        return Vec::new();
    };
    let mut holes: Vec<IntContour<I>> = Vec::new();
    for h in &rings[1..] {
        if let Some((hc, h_area)) = ring_to_int_contour::<I>(h) {
            if h_area == 0 {
                let resolved = run_int_overlay(
                    ov,
                    ContourDirection::CounterClockwise,
                    std::slice::from_ref(&hc),
                    &[],
                    OverlayRule::Subject,
                    FillRule::NonZero,
                );
                for shape in resolved {
                    holes.extend(shape);
                }
            } else {
                holes.push(hc);
            }
        }
    }
    if holes.is_empty() {
        let fill = if shell_area == 0 { FillRule::NonZero } else { FillRule::Positive };
        return run_int_overlay(ov, dir, std::slice::from_ref(&shell), &[], OverlayRule::Subject, fill);
    }
    let subj_contours: Vec<IntContour<I>> = if shell_area == 0 {
        run_int_overlay(
            ov,
            ContourDirection::CounterClockwise,
            std::slice::from_ref(&shell),
            &[],
            OverlayRule::Subject,
            FillRule::NonZero,
        )
        .into_iter()
        .flatten()
        .collect()
    } else {
        vec![shell]
    };
    if subj_contours.is_empty() {
        return Vec::new();
    }
    run_int_overlay(ov, dir, &subj_contours, &holes, OverlayRule::Difference, FillRule::Positive)
}

fn repair_geom_int<I: GridInt>(geom: &JGeom, ov: &mut Overlay<I>) -> JGeom {
    let shapes = match geom {
        JGeom::Polygon(rings) => repair_one_int(rings, ContourDirection::Clockwise, ov),
        JGeom::MultiPolygon(polys) => {
            let non_empty: Vec<&Vec<Seq>> = polys.iter().filter(|p| !p.is_empty() && !p[0].is_empty()).collect();
            if non_empty.is_empty() {
                Vec::new()
            } else if non_empty.len() == 1 {
                repair_one_int(non_empty[0], ContourDirection::Clockwise, ov)
            } else if non_empty.iter().all(|p| p.len() == 1) {
                // Fast single-pass union when no component has holes, unless a shell has net-zero area.
                let parsed: Vec<(IntContour<I>, i128)> =
                    non_empty.iter().filter_map(|p| ring_to_int_contour::<I>(&p[0])).collect();
                if parsed.iter().all(|(_, a)| *a != 0) {
                    let shells: Vec<IntContour<I>> = parsed.into_iter().map(|(c, _)| c).collect();
                    run_int_overlay(
                        ov,
                        ContourDirection::Clockwise,
                        &shells,
                        &[],
                        OverlayRule::Subject,
                        FillRule::Positive,
                    )
                } else {
                    let mut all_contours = Vec::new();
                    for p in &non_empty {
                        for shape in repair_one_int(p, ContourDirection::CounterClockwise, ov) {
                            all_contours.extend(shape);
                        }
                    }
                    run_int_overlay(
                        ov,
                        ContourDirection::Clockwise,
                        &all_contours,
                        &[],
                        OverlayRule::Subject,
                        FillRule::Positive,
                    )
                }
            } else {
                // Repair each `(shell_i \ holes_i)` into `{0, +1}` contours so holes of `poly_1` never
                // erase an island `poly_2` inside that hole, then union all parts in one pass.
                let mut all_contours = Vec::new();
                for p in &non_empty {
                    for shape in repair_one_int(p, ContourDirection::CounterClockwise, ov) {
                        all_contours.extend(shape);
                    }
                }
                run_int_overlay(
                    ov,
                    ContourDirection::Clockwise,
                    &all_contours,
                    &[],
                    OverlayRule::Subject,
                    FillRule::Positive,
                )
            }
        }
        _ => Vec::new(),
    };
    int_shapes_to_jgeom(shapes)
}

fn int_shapes_to_jgeom<I: GridInt>(shapes: IntShapes<I>) -> JGeom {
    let mut polys: Vec<Vec<Seq>> = Vec::with_capacity(shapes.len());
    for shape in shapes {
        if shape.is_empty() || shape[0].len() < 3 {
            continue;
        }
        let mut rings: Vec<Seq> = Vec::with_capacity(shape.len());
        for contour in shape {
            if contour.len() < 3 {
                continue;
            }
            let mut seq: Seq = Vec::with_capacity(contour.len() + 1);
            for pt in contour {
                seq.push([pt.x.to_grid() as f64 / SCALE, pt.y.to_grid() as f64 / SCALE]);
            }
            let first = seq[0];
            seq.push(first);
            rings.push(seq);
        }
        if !rings.is_empty() {
            polys.push(rings);
        }
    }
    match polys.len() {
        0 => JGeom::Polygon(Vec::new()),
        1 => JGeom::Polygon(polys.pop().unwrap()),
        _ => JGeom::MultiPolygon(polys),
    }
}

fn repair_snap_polygon(geom: &JGeom) -> Result<JGeom, SnapFailed> {
    if check_grid_bounds(geom)? {
        Ok(OVERLAY_I32.with(|cell| repair_geom_int(geom, &mut cell.borrow_mut())))
    } else {
        let mut ov = Overlay::<i64>::new(64);
        Ok(repair_geom_int(geom, &mut ov))
    }
}

/// Snaps a polygon or multipolygon piece to the 1/16 pixel tile grid, repairing invalid topology in
/// pure Rust and orienting shells clockwise and holes counter-clockwise (before the caller's final
/// `reverse`, which flips to MVT 2.1 screen winding).
pub fn snap_and_fix_polygon(geom: JGeom, stats: &mut SnapStats) -> Result<JGeom, SnapFailed> {
    stats.pieces += 1;
    if let Ok(naive) = pointwise_round(&geom)
        && valid::snapped_geometry_is_valid(&naive) == Some(true)
    {
        stats.fast_valid += 1;
        let mut fixer = OrientationFixer { last_parent: None, next_id: 0 };
        return Ok(fixer.transform(naive));
    }
    let t = std::time::Instant::now();
    let res = repair_snap_polygon(&geom);
    stats.repair_ns += t.elapsed().as_nanos() as u64;
    match res {
        Ok(g) => {
            stats.repaired += 1;
            Ok(g)
        }
        Err(SnapFailed) => {
            stats.failed += 1;
            Err(SnapFailed)
        }
    }
}

fn twice_signed_area_float(pts: &[Coord]) -> f64 {
    let n = pts.len();
    if n < 3 {
        return 0.0;
    }
    let (x0, y0) = (pts[0][0], pts[0][1]);
    let mut sum = 0.0;
    let mut prev = [pts[n - 1][0] - x0, pts[n - 1][1] - y0];
    for &cur in pts {
        let c = [cur[0] - x0, cur[1] - y0];
        sum += prev[0] * c[1] - prev[1] * c[0];
        prev = c;
    }
    sum
}

fn ring_to_float_contour(ring: &Seq) -> Option<(Vec<Coord>, f64)> {
    if ring.len() < 3 {
        return None;
    }
    let mut pts: Vec<Coord> = Vec::with_capacity(ring.len());
    for &c in ring {
        if !c[0].is_finite() || !c[1].is_finite() || c[0].abs() > WORLD_COORD_LIMIT || c[1].abs() > WORLD_COORD_LIMIT {
            return None;
        }
        if pts.last() != Some(&c) {
            pts.push(c);
        }
    }
    while pts.len() > 1 && pts.first() == pts.last() {
        pts.pop();
    }
    if pts.len() < 3 {
        return None;
    }
    let area2 = twice_signed_area_float(&pts);
    if area2 < 0.0 {
        pts.reverse();
    }
    Some((pts, area2))
}

fn repair_one_world(rings: &[Seq]) -> Vec<Vec<Vec<Coord>>> {
    if rings.is_empty() {
        return Vec::new();
    }
    let Some((shell, shell_area)) = ring_to_float_contour(&rings[0]) else {
        return Vec::new();
    };
    let opts = OverlayOptions::<f64, i64>::ogc();
    let mut holes: Vec<Vec<Coord>> = Vec::new();
    for h in &rings[1..] {
        if let Some((hc, h_area)) = ring_to_float_contour(h) {
            if h_area == 0.0 {
                let mut ov = FloatOverlay::<Coord, i64>::from_subj_custom(&hc, opts, Default::default());
                for shape in ov.overlay(OverlayRule::Subject, FillRule::NonZero) {
                    holes.extend(shape);
                }
            } else {
                holes.push(hc);
            }
        }
    }
    if holes.is_empty() {
        let fill = if shell_area == 0.0 { FillRule::NonZero } else { FillRule::Positive };
        let mut ov = FloatOverlay::<Coord, i64>::from_subj_custom(&shell, opts, Default::default());
        return ov.overlay(OverlayRule::Subject, fill);
    }
    let subj_contours: Vec<Vec<Coord>> = if shell_area == 0.0 {
        let mut ov = FloatOverlay::<Coord, i64>::from_subj_custom(&shell, opts, Default::default());
        ov.overlay(OverlayRule::Subject, FillRule::NonZero).into_iter().flatten().collect()
    } else {
        vec![shell]
    };
    if subj_contours.is_empty() {
        return Vec::new();
    }
    let mut ov =
        FloatOverlay::<Coord, i64>::from_subj_and_clip_custom(&subj_contours, &holes, opts, Default::default());
    ov.overlay(OverlayRule::Difference, FillRule::Positive)
}

/// Repairs a world-space polygon or multipolygon (used when tile slicing hits `BadPolygonFill` after
/// simplification) using `i_overlay`'s 64-bit integer engine (`FloatOverlay<Coord, i64>`).
pub fn repair_world_polygon(geom: &JGeom) -> Option<JGeom> {
    // Reject non-finite or out-of-range coordinates upfront instead of silently dropping bad rings.
    let valid_coords = |rings: &[Seq]| {
        rings.iter().all(|r| {
            r.iter().all(|c| {
                c[0].is_finite()
                    && c[1].is_finite()
                    && c[0].abs() <= WORLD_COORD_LIMIT
                    && c[1].abs() <= WORLD_COORD_LIMIT
            })
        })
    };
    let shapes = match geom {
        JGeom::Polygon(rings) => {
            if !valid_coords(rings) {
                return None;
            }
            repair_one_world(rings)
        }
        JGeom::MultiPolygon(polys) => {
            if !polys.iter().all(|p| valid_coords(p)) {
                return None;
            }
            let non_empty: Vec<&Vec<Seq>> = polys.iter().filter(|p| !p.is_empty() && !p[0].is_empty()).collect();
            if non_empty.is_empty() {
                Vec::new()
            } else if non_empty.len() == 1 {
                repair_one_world(non_empty[0])
            } else {
                let mut all_contours: Vec<Vec<Coord>> = Vec::new();
                for p in non_empty {
                    for shape in repair_one_world(p) {
                        all_contours.extend(shape);
                    }
                }
                if all_contours.is_empty() {
                    Vec::new()
                } else {
                    let opts = OverlayOptions::<f64, i64>::ogc();
                    let mut ov = FloatOverlay::<Coord, i64>::from_subj_custom(&all_contours, opts, Default::default());
                    ov.overlay(OverlayRule::Subject, FillRule::Positive)
                }
            }
        }
        _ => return None,
    };

    let mut polys: Vec<Vec<Seq>> = Vec::with_capacity(shapes.len());
    for shape in shapes {
        if shape.is_empty() || shape[0].len() < 3 {
            continue;
        }
        let mut rings: Vec<Seq> = Vec::with_capacity(shape.len());
        for mut contour in shape {
            if contour.len() < 3 {
                continue;
            }
            let first = contour[0];
            contour.push(first);
            rings.push(contour);
        }
        if !rings.is_empty() {
            polys.push(rings);
        }
    }
    Some(match polys.len() {
        0 => JGeom::Polygon(Vec::new()),
        1 => JGeom::Polygon(polys.pop().unwrap()),
        _ => JGeom::MultiPolygon(polys),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geom::area_of_ring_signed;

    fn total_area(g: &JGeom) -> f64 {
        match g {
            JGeom::Polygon(rings) if !rings.is_empty() => {
                let shell = area_of_ring_signed(&rings[0]).abs();
                let holes: f64 = rings[1..].iter().map(|h| area_of_ring_signed(h).abs()).sum();
                shell - holes
            }
            JGeom::MultiPolygon(polys) => polys
                .iter()
                .filter(|r| !r.is_empty())
                .map(|rings| {
                    let shell = area_of_ring_signed(&rings[0]).abs();
                    let holes: f64 = rings[1..].iter().map(|h| area_of_ring_signed(h).abs()).sum();
                    shell - holes
                })
                .sum(),
            _ => 0.0,
        }
    }

    fn assert_valid_cw_shells_ccw_holes(g: &JGeom) {
        assert_eq!(valid::snapped_geometry_is_valid(g).or(Some(true)), Some(true));
        match g {
            JGeom::Polygon(rings) => {
                if !rings.is_empty() {
                    assert!(!is_ccw(&rings[0]), "shell must be CW before final reverse");
                    for h in &rings[1..] {
                        assert!(is_ccw(h), "hole must be CCW before final reverse");
                    }
                }
            }
            JGeom::MultiPolygon(polys) => {
                for rings in polys {
                    assert!(!rings.is_empty());
                    assert!(!is_ccw(&rings[0]), "shell must be CW before final reverse");
                    for h in &rings[1..] {
                        assert!(is_ccw(h), "hole must be CCW before final reverse");
                    }
                }
            }
            other => panic!("unexpected geometry variant: {other:?}"),
        }
    }

    #[test]
    fn valid_square_gets_cw_shell() {
        let sq = JGeom::Polygon(vec![vec![[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0], [0.0, 0.0]]]);
        let mut st = SnapStats::default();
        let out = snap_and_fix_polygon(sq, &mut st).unwrap();
        assert_eq!(st.fast_valid, 1);
        assert_eq!(st.repaired, 0);
        assert_valid_cw_shells_ccw_holes(&out);
    }

    #[test]
    fn collapsed_shell_disappears() {
        let thin = JGeom::Polygon(vec![vec![[0.0, 0.0], [10.0, 0.01], [10.0, 0.0], [0.0, 0.01], [0.0, 0.0]]]);
        let mut st = SnapStats::default();
        let out = snap_and_fix_polygon(thin, &mut st).unwrap();
        assert!(reverse(out).is_empty());
    }

    #[test]
    fn symmetric_bowtie_splits_into_two_valid_triangles() {
        let bowtie = JGeom::Polygon(vec![vec![[0.0, 0.0], [10.0, 10.0], [10.0, 0.0], [0.0, 10.0], [0.0, 0.0]]]);
        let mut st = SnapStats::default();
        let out = snap_and_fix_polygon(bowtie, &mut st).unwrap();
        assert_eq!(st.repaired, 1);
        assert_valid_cw_shells_ccw_holes(&out);
        let JGeom::MultiPolygon(polys) = &out else {
            panic!("expected MultiPolygon of 2 lobes, got {out:?}");
        };
        assert_eq!(polys.len(), 2);
        assert!((total_area(&out) - 50.0).abs() < 1e-9);
    }

    #[test]
    fn c_shaped_pinch_enclosing_hole_keeps_hole() {
        // Outer shell touches itself at (5, 0), pinching off an interior hole [3..7, 2..6].
        let pinched = JGeom::Polygon(vec![vec![
            [0.0, 0.0],
            [5.0, 0.0],
            [3.0, 2.0],
            [3.0, 6.0],
            [7.0, 6.0],
            [7.0, 2.0],
            [5.0, 0.0],
            [10.0, 0.0],
            [10.0, 10.0],
            [0.0, 10.0],
            [0.0, 0.0],
        ]]);
        let mut st = SnapStats::default();
        let out = snap_and_fix_polygon(pinched, &mut st).unwrap();
        assert_eq!(st.repaired, 1);
        assert_valid_cw_shells_ccw_holes(&out);
        let JGeom::Polygon(rings) = &out else {
            panic!("expected single Polygon with hole, got {out:?}");
        };
        assert_eq!(rings.len(), 2);
    }

    #[test]
    fn hole_extending_outside_shell_is_clipped() {
        let shell = vec![[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0], [0.0, 0.0]];
        let hole = vec![[5.0, 2.0], [15.0, 2.0], [15.0, 8.0], [5.0, 8.0], [5.0, 2.0]];
        let mut st = SnapStats::default();
        let out = snap_and_fix_polygon(JGeom::Polygon(vec![shell, hole]), &mut st).unwrap();
        assert_eq!(st.repaired, 1);
        assert_valid_cw_shells_ccw_holes(&out);
        // 10x10 (100) minus [5..10]x[2..8] (30) = 70, C-shaped single ring
        assert!((total_area(&out) - 70.0).abs() < 1e-9);
    }

    #[test]
    fn hole_splitting_shell_produces_multipolygon() {
        // Hole touches both bottom and top edges of shell, splitting interior into two halves (OGC rule).
        let shell = vec![[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0], [0.0, 0.0]];
        let hole = vec![[4.0, 0.0], [6.0, 0.0], [6.0, 10.0], [4.0, 10.0], [4.0, 0.0]];
        let mut st = SnapStats::default();
        let out = snap_and_fix_polygon(JGeom::Polygon(vec![shell, hole]), &mut st).unwrap();
        assert_valid_cw_shells_ccw_holes(&out);
        let JGeom::MultiPolygon(polys) = &out else {
            panic!("expected MultiPolygon of two halves, got {out:?}");
        };
        assert_eq!(polys.len(), 2);
        assert!((total_area(&out) - 80.0).abs() < 1e-9);
    }

    #[test]
    fn island_inside_hole_of_overlapping_multipolygon_survives() {
        // Poly 1: [0..20] square with hole [4..16]; Poly 2: island [6..14] inside the hole;
        // Poly 3: overlaps Poly 1 at [18..24, 0..20] to force the slow-path repair.
        let p1 = vec![
            vec![[0.0, 0.0], [20.0, 0.0], [20.0, 20.0], [0.0, 20.0], [0.0, 0.0]],
            vec![[4.0, 4.0], [4.0, 16.0], [16.0, 16.0], [16.0, 4.0], [4.0, 4.0]],
        ];
        let p2 = vec![vec![[6.0, 6.0], [14.0, 6.0], [14.0, 14.0], [6.0, 14.0], [6.0, 6.0]]];
        let p3 = vec![vec![[18.0, 0.0], [24.0, 0.0], [24.0, 20.0], [18.0, 20.0], [18.0, 0.0]]];
        let mut st = SnapStats::default();
        let out = snap_and_fix_polygon(JGeom::MultiPolygon(vec![p1, p2, p3]), &mut st).unwrap();
        assert_eq!(st.repaired, 1);
        assert_valid_cw_shells_ccw_holes(&out);
        // Expected area: (24 * 20 - 12 * 12) + 8 * 8 = (480 - 144) + 64 = 400
        assert!((total_area(&out) - 400.0).abs() < 1e-9);
    }

    #[test]
    fn non_finite_coordinates_fail_cleanly() {
        let bad = JGeom::Polygon(vec![vec![[0.0, 0.0], [f64::NAN, 0.0], [10.0, 10.0], [0.0, 10.0], [0.0, 0.0]]]);
        let mut st = SnapStats::default();
        assert!(snap_and_fix_polygon(bad, &mut st).is_err());
        assert_eq!(st.failed, 1);
    }

    #[test]
    fn world_polygon_repair_clips_escaped_hole() {
        let shell = vec![[1.0, 1.0], [3.0, 1.0], [3.0, 3.0], [1.0, 3.0], [1.0, 1.0]];
        // Both rings CCW (as mutated in place by render.rs `extract_polygon` before `BadPolygonFill`).
        let escaped_hole = vec![[2.0, 1.5], [4.0, 1.5], [4.0, 2.5], [2.0, 2.5], [2.0, 1.5]];
        let fixed = repair_world_polygon(&JGeom::Polygon(vec![shell, escaped_hole])).unwrap();
        // 2x2 (4.0) minus [2..3]x[1.5..2.5] (1.0) = 3.0
        assert!((total_area(&fixed) - 3.0).abs() < 1e-9);
    }
}
