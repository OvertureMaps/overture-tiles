//! Port of Planetiler's `GeoUtils.snapAndFixPolygon` including the JTS `GeometryTransformer` quirks of
//! its `PointwiseRounder` and `OrientationFixer`, plus `Geometry#reverse`.

use super::{JGeom, Seq, build_geometry, geos, is_ccw, valid};
use crate::javautil::java_round;

const SCALE: f64 = 4096.0 / 256.0;
const GRID_SIZE: f64 = 1.0 / SCALE;

#[derive(Default, Debug, Clone, Copy)]
pub struct SnapStats {
    pub pieces: u64,
    pub fast_valid: u64,
    pub geos_valid: u64,
    /// pieces whose naive snap was invalid, so they went through GEOS's validity check and precision reduction
    pub slow: u64,
    pub fix_input: u64,
    pub fix_input2: u64,
    pub fix_input3: u64,
    pub fix_input3_failed: u64,
    /// time spent in GEOS (validity checks and repairs)
    pub geos_ns: u64,
    /// of which: checking naive snaps the fast test can't, checking slow pieces, `buffer(0)` and precision reduction
    pub naive_check_ns: u64,
    pub input_check_ns: u64,
    pub buffer_ns: u64,
    pub reduce_ns: u64,
}

impl SnapStats {
    pub fn add(&mut self, o: &SnapStats) {
        self.pieces += o.pieces;
        self.fast_valid += o.fast_valid;
        self.geos_valid += o.geos_valid;
        self.slow += o.slow;
        self.fix_input += o.fix_input;
        self.fix_input2 += o.fix_input2;
        self.fix_input3 += o.fix_input3;
        self.fix_input3_failed += o.fix_input3_failed;
        self.geos_ns += o.geos_ns;
        self.naive_check_ns += o.naive_check_ns;
        self.input_check_ns += o.input_check_ns;
        self.buffer_ns += o.buffer_ns;
        self.reduce_ns += o.reduce_ns;
    }
}

/// `GeometryException`: the polygon piece is dropped from this tile.
#[derive(Debug)]
pub struct SnapFailed;

/// IllegalArgumentException thrown while building the naive snap (e.g. a ring collapsing to one point).
struct IllegalArgument;

#[inline]
fn make_precise(v: f64) -> f64 {
    java_round(v * SCALE) as f64 / SCALE
}

/// `PointwiseRounder#transformCoordinates`
fn round_seq(s: &Seq) -> Option<Seq> {
    if s.len() < 4 {
        return None;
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
    if out.len() < 4 { None } else { Some(out) }
}

/// `GeometryTransformer#transformLinearRing` with the rounder's coordinates
fn round_ring(ring: &Seq) -> Result<JGeom, IllegalArgument> {
    match round_seq(ring) {
        None => Ok(JGeom::LinearRing(vec![])),
        Some(s) => {
            let n = s.len();
            if n > 0 && n < 4 {
                if n == 1 {
                    // LineString with a single point is rejected by JTS
                    return Err(IllegalArgument);
                }
                Ok(JGeom::LineString(s))
            } else {
                Ok(JGeom::LinearRing(s))
            }
        }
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

/// JTS `isValid` with a fast exact path for single-ring polygons.
fn is_valid_jts(g: &JGeom, stats: &mut SnapStats) -> bool {
    if g.is_empty() {
        return true;
    }
    if let JGeom::Polygon(rings) = g {
        if rings.len() == 1 {
            if let Some(v) = valid::single_ring_polygon_is_valid(&rings[0]) {
                stats.fast_valid += 1;
                return v;
            }
        }
    }
    if let JGeom::LineString(s) = g {
        // isValid(LineString): finite coordinates and at least two distinct points
        let mut distinct = 0;
        let mut prev: Option<[f64; 2]> = None;
        for c in s {
            if !c[0].is_finite() || !c[1].is_finite() {
                return false;
            }
            if prev != Some(*c) {
                distinct += 1;
            }
            prev = Some(*c);
        }
        return distinct >= 2;
    }
    stats.geos_valid += 1;
    let t = std::time::Instant::now();
    let v = geos::is_valid(g);
    let ns = t.elapsed().as_nanos() as u64;
    stats.geos_ns += ns;
    stats.naive_check_ns += ns;
    v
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
                // transformLineString on every element: rings become plain line strings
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

enum Caught {
    /// TopologyException / IllegalArgumentException, handled by the catch block in Planetiler
    Recoverable,
    /// GeometryException, propagates to the caller (tile piece dropped)
    Fatal,
}

/// `GeoUtils.snapAndFixPolygon(geom, TILE_PRECISION, stats, "render")`
pub fn snap_and_fix_polygon(geom: JGeom, stats: &mut SnapStats) -> Result<JGeom, SnapFailed> {
    stats.pieces += 1;
    let mut current = geom;
    let first: Result<JGeom, Caught> = match pointwise_round(&current) {
        Err(_) => Err(Caught::Recoverable),
        Ok(naive) if is_valid_jts(&naive, stats) => {
            let mut fixer = OrientationFixer { last_parent: None, next_id: 0 };
            return Ok(fixer.transform(naive));
        }
        Ok(_) => {
            stats.slow += 1;
            let mut ns = [0u64; 3];
            let r = geos::fix_and_reduce(&current, GRID_SIZE, &mut ns);
            stats.input_check_ns += ns[0];
            stats.buffer_ns += ns[1];
            stats.reduce_ns += ns[2];
            stats.geos_ns += ns.iter().sum::<u64>();
            match r {
                Err(_) => Err(Caught::Fatal),
                Ok(r) => {
                    if r.fixed_input {
                        stats.fix_input += 1;
                    }
                    r.result.map_err(|failed| {
                        current = failed;
                        Caught::Recoverable
                    })
                }
            }
        }
    };
    match first {
        Ok(g) => Ok(g),
        Err(Caught::Fatal) => Err(SnapFailed),
        Err(Caught::Recoverable) => {
            current = geos::fix(&current).map_err(|_| SnapFailed)?;
            stats.fix_input2 += 1;
            match geos::reduce_precision(&current, GRID_SIZE) {
                Ok(g) => Ok(g),
                Err(_) => {
                    let half = GRID_SIZE / 2.0;
                    current =
                        geos::buffer(&current, half).and_then(|g| geos::buffer(&g, -half)).map_err(|_| SnapFailed)?;
                    stats.fix_input3 += 1;
                    match geos::reduce_precision(&current, GRID_SIZE) {
                        Ok(g) => Ok(g),
                        Err(_) => {
                            stats.fix_input3_failed += 1;
                            Err(SnapFailed)
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_square_gets_cw_shell() {
        // counter-clockwise (in y-up orientation) square becomes clockwise
        let sq = JGeom::Polygon(vec![vec![[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0], [0.0, 0.0]]]);
        let mut st = SnapStats::default();
        let out = snap_and_fix_polygon(sq, &mut st).unwrap();
        if let JGeom::Polygon(r) = out {
            assert!(!is_ccw(&r[0]));
        } else {
            panic!("expected polygon");
        }
    }

    #[test]
    fn collapsed_shell_disappears() {
        let thin = JGeom::Polygon(vec![vec![[0.0, 0.0], [10.0, 0.01], [10.0, 0.0], [0.0, 0.01], [0.0, 0.0]]]);
        let mut st = SnapStats::default();
        let out = snap_and_fix_polygon(thin, &mut st).unwrap();
        assert!(reverse(out).is_empty());
    }
}
