//! GEOS (C++ port of JTS) bridge for the rare repair paths of Planetiler's `GeoUtils.snapAndFixPolygon`:
//! `isValid`, `buffer(0)`, `GeometryPrecisionReducer.reduce`, `GeometryFixer.fix` and `buffer(d)`.

#![allow(non_upper_case_globals)]

use super::{Coord, JGeom, Seq};
use geos_sys::*;
use std::cell::RefCell;
use std::ffi::{CStr, c_char, c_void};
use std::ptr;

struct Ctx(GEOSContextHandle_t);

impl Drop for Ctx {
    fn drop(&mut self) {
        unsafe { GEOS_finish_r(self.0) }
    }
}

unsafe extern "C" fn error_handler(_msg: *const c_char, _userdata: *mut c_void) {
    if std::env::var_os("TILEGEN_GEOS_DEBUG").is_some() {
        let s = unsafe { CStr::from_ptr(_msg) };
        eprintln!("GEOS: {}", s.to_string_lossy());
    }
}

thread_local! {
    static CTX: RefCell<Option<Ctx>> = const { RefCell::new(None) };
}

fn with_ctx<R>(f: impl FnOnce(GEOSContextHandle_t) -> R) -> R {
    CTX.with(|c| {
        let mut c = c.borrow_mut();
        if c.is_none() {
            unsafe {
                let h = GEOS_init_r();
                GEOSContext_setErrorMessageHandler_r(h, Some(error_handler), ptr::null_mut());
                GEOSContext_setNoticeMessageHandler_r(h, Some(error_handler), ptr::null_mut());
                *c = Some(Ctx(h));
            }
        }
        f(c.as_ref().unwrap().0)
    })
}

/// Owned GEOS geometry.
struct G(GEOSContextHandle_t, *mut GEOSGeometry);

impl Drop for G {
    fn drop(&mut self) {
        if !self.1.is_null() {
            unsafe { GEOSGeom_destroy_r(self.0, self.1) }
        }
    }
}

unsafe fn seq(h: GEOSContextHandle_t, s: &[Coord]) -> *mut GEOSCoordSequence {
    unsafe { GEOSCoordSeq_copyFromBuffer_r(h, s.as_ptr() as *const f64, s.len() as u32, 0, 0) }
}

unsafe fn to_geos(h: GEOSContextHandle_t, g: &JGeom) -> *mut GEOSGeometry {
    unsafe {
        match g {
            JGeom::Point(c) => GEOSGeom_createPoint_r(h, seq(h, &[*c])),
            JGeom::MultiPoint(p) => {
                let mut parts: Vec<*mut GEOSGeometry> =
                    p.iter().map(|c| GEOSGeom_createPoint_r(h, seq(h, &[*c]))).collect();
                GEOSGeom_createCollection_r(
                    h,
                    GEOSGeomTypes_GEOS_MULTIPOINT as i32,
                    parts.as_mut_ptr(),
                    parts.len() as u32,
                )
            }
            JGeom::LineString(s) => {
                if s.is_empty() {
                    GEOSGeom_createEmptyLineString_r(h)
                } else {
                    GEOSGeom_createLineString_r(h, seq(h, s))
                }
            }
            JGeom::LinearRing(s) => GEOSGeom_createLinearRing_r(h, seq(h, s)),
            JGeom::Polygon(rings) => polygon(h, rings),
            JGeom::MultiPolygon(polys) => {
                let mut parts: Vec<*mut GEOSGeometry> = polys.iter().map(|p| polygon(h, p)).collect();
                GEOSGeom_createCollection_r(
                    h,
                    GEOSGeomTypes_GEOS_MULTIPOLYGON as i32,
                    parts.as_mut_ptr(),
                    parts.len() as u32,
                )
            }
            JGeom::MultiLineString(lines) => {
                let mut parts: Vec<*mut GEOSGeometry> = lines.iter().map(|l| to_geos(h, l)).collect();
                GEOSGeom_createCollection_r(
                    h,
                    GEOSGeomTypes_GEOS_MULTILINESTRING as i32,
                    parts.as_mut_ptr(),
                    parts.len() as u32,
                )
            }
            JGeom::Collection(items) => {
                let mut parts: Vec<*mut GEOSGeometry> = items.iter().map(|l| to_geos(h, l)).collect();
                GEOSGeom_createCollection_r(
                    h,
                    GEOSGeomTypes_GEOS_GEOMETRYCOLLECTION as i32,
                    parts.as_mut_ptr(),
                    parts.len() as u32,
                )
            }
        }
    }
}

unsafe fn polygon(h: GEOSContextHandle_t, rings: &[Seq]) -> *mut GEOSGeometry {
    unsafe {
        if rings.is_empty() || rings[0].is_empty() {
            return GEOSGeom_createEmptyPolygon_r(h);
        }
        let shell = GEOSGeom_createLinearRing_r(h, seq(h, &rings[0]));
        let mut holes: Vec<*mut GEOSGeometry> =
            rings[1..].iter().map(|r| GEOSGeom_createLinearRing_r(h, seq(h, r))).collect();
        GEOSGeom_createPolygon_r(h, shell, holes.as_mut_ptr(), holes.len() as u32)
    }
}

unsafe fn read_seq(h: GEOSContextHandle_t, g: *const GEOSGeometry) -> Seq {
    unsafe {
        let s = GEOSGeom_getCoordSeq_r(h, g);
        if s.is_null() {
            return vec![];
        }
        let mut n: u32 = 0;
        GEOSCoordSeq_getSize_r(h, s, &mut n);
        let mut out: Seq = vec![[0.0, 0.0]; n as usize];
        if n > 0 {
            GEOSCoordSeq_copyToBuffer_r(h, s, out.as_mut_ptr() as *mut f64, 0, 0);
        }
        out
    }
}

unsafe fn read_polygon(h: GEOSContextHandle_t, g: *const GEOSGeometry) -> Vec<Seq> {
    unsafe {
        if GEOSisEmpty_r(h, g) == 1 {
            return vec![];
        }
        let mut rings = vec![read_seq(h, GEOSGetExteriorRing_r(h, g))];
        let nh = GEOSGetNumInteriorRings_r(h, g);
        for i in 0..nh {
            rings.push(read_seq(h, GEOSGetInteriorRingN_r(h, g, i)));
        }
        rings
    }
}

unsafe fn from_geos(h: GEOSContextHandle_t, g: *const GEOSGeometry) -> JGeom {
    unsafe {
        let t = GEOSGeomTypeId_r(h, g) as u32;
        match t {
            GEOSGeomTypes_GEOS_POINT => {
                let s = read_seq(h, g);
                if s.is_empty() { JGeom::MultiPoint(vec![]) } else { JGeom::Point(s[0]) }
            }
            GEOSGeomTypes_GEOS_LINESTRING => JGeom::LineString(read_seq(h, g)),
            GEOSGeomTypes_GEOS_LINEARRING => JGeom::LinearRing(read_seq(h, g)),
            GEOSGeomTypes_GEOS_POLYGON => JGeom::Polygon(read_polygon(h, g)),
            _ => {
                let n = GEOSGetNumGeometries_r(h, g);
                let parts: Vec<*const GEOSGeometry> = (0..n).map(|i| GEOSGetGeometryN_r(h, g, i)).collect();
                match t {
                    GEOSGeomTypes_GEOS_MULTIPOINT => {
                        JGeom::MultiPoint(parts.iter().filter_map(|&p| read_seq(h, p).first().copied()).collect())
                    }
                    GEOSGeomTypes_GEOS_MULTILINESTRING => {
                        JGeom::MultiLineString(parts.iter().map(|&p| from_geos(h, p)).collect())
                    }
                    GEOSGeomTypes_GEOS_MULTIPOLYGON => {
                        JGeom::MultiPolygon(parts.iter().map(|&p| read_polygon(h, p)).collect())
                    }
                    _ => JGeom::Collection(parts.iter().map(|&p| from_geos(h, p)).collect()),
                }
            }
        }
    }
}

/// Error raised when GEOS throws (JTS `TopologyException` / `IllegalArgumentException`).
#[derive(Debug)]
pub struct GeosError;

fn unary(
    g: &JGeom,
    op: impl FnOnce(GEOSContextHandle_t, *mut GEOSGeometry) -> *mut GEOSGeometry,
) -> Result<JGeom, GeosError> {
    with_ctx(|h| unsafe {
        let input = G(h, to_geos(h, g));
        if input.1.is_null() {
            return Err(GeosError);
        }
        let out = G(h, op(h, input.1));
        if out.1.is_null() {
            return Err(GeosError);
        }
        Ok(from_geos(h, out.1))
    })
}

/// JTS `Geometry#isValid`
pub fn is_valid(g: &JGeom) -> bool {
    with_ctx(|h| unsafe {
        let input = G(h, to_geos(h, g));
        if input.1.is_null() {
            return false;
        }
        GEOSisValid_r(h, input.1) == 1
    })
}

/// JTS `Geometry#buffer(distance)` with default parameters (8 quadrant segments)
pub fn buffer(g: &JGeom, distance: f64) -> Result<JGeom, GeosError> {
    unary(g, |h, p| unsafe { GEOSBuffer_r(h, p, distance, 8) })
}

/// JTS `GeometryPrecisionReducer.reduce(geom, new PrecisionModel(1/gridSize))`.
///
/// JTS's `OverlayEdge.addCoordinates` skips the start point of the first edge of each ring (its
/// `isFirstEdge` flag is inverted) and `closeRing()` re-adds the second point, so JTS rings start one
/// vertex later than the equivalent GEOS rings. Rotate to reproduce JTS output exactly.
pub fn reduce_precision(g: &JGeom, grid_size: f64) -> Result<JGeom, GeosError> {
    let out = unary(g, |h, p| unsafe { GEOSGeom_setPrecision_r(h, p, grid_size, 0) })?;
    Ok(rotate_overlay_rings(out))
}

/// Result of [`fix_and_reduce`].
pub struct FixReduce {
    /// whether the input was invalid, so it was repaired with `buffer(0)` first
    pub fixed_input: bool,
    /// the reduced geometry, or, if the reduction failed, the geometry it was given
    pub result: Result<JGeom, JGeom>,
}

/// The repair in Planetiler's `snapAndFixPolygon` once the naive snap is invalid: `buffer(0)` if `g` is invalid
/// (an error here is a `GeometryException`), then [`reduce_precision`]. The geometry stays in GEOS between the
/// steps. Adds the nanoseconds spent checking, buffering and reducing to `ns`.
pub fn fix_and_reduce(g: &JGeom, grid_size: f64, ns: &mut [u64; 3]) -> Result<FixReduce, GeosError> {
    with_ctx(|h| unsafe {
        let t = std::time::Instant::now();
        let mut current = G(h, to_geos(h, g));
        if current.1.is_null() {
            return Err(GeosError);
        }
        let fixed_input = GEOSisValid_r(h, current.1) != 1;
        let t1 = std::time::Instant::now();
        ns[0] += (t1 - t).as_nanos() as u64;
        if fixed_input {
            let buffered = G(h, GEOSBuffer_r(h, current.1, 0.0, 8));
            ns[1] += t1.elapsed().as_nanos() as u64;
            if buffered.1.is_null() {
                return Err(GeosError);
            }
            current = buffered;
        }
        let t2 = std::time::Instant::now();
        let reduced = G(h, GEOSGeom_setPrecision_r(h, current.1, grid_size, 0));
        let result = if reduced.1.is_null() {
            Err(from_geos(h, current.1))
        } else {
            Ok(rotate_overlay_rings(from_geos(h, reduced.1)))
        };
        ns[2] += t2.elapsed().as_nanos() as u64;
        Ok(FixReduce { fixed_input, result })
    })
}

fn rotate_ring(mut r: Seq) -> Seq {
    let n = r.len();
    if n >= 4 && r[0] == r[n - 1] {
        r.pop();
        r.rotate_left(1);
        let first = r[0];
        r.push(first);
    }
    r
}

fn rotate_overlay_rings(g: JGeom) -> JGeom {
    match g {
        JGeom::Polygon(rings) => JGeom::Polygon(rings.into_iter().map(rotate_ring).collect()),
        JGeom::MultiPolygon(polys) => {
            JGeom::MultiPolygon(polys.into_iter().map(|p| p.into_iter().map(rotate_ring).collect()).collect())
        }
        JGeom::Collection(items) => JGeom::Collection(items.into_iter().map(rotate_overlay_rings).collect()),
        other => other,
    }
}

/// JTS `GeometryFixer.fix(geom)`
pub fn fix(g: &JGeom) -> Result<JGeom, GeosError> {
    unary(g, |h, p| unsafe {
        let params = GEOSMakeValidParams_create_r(h);
        GEOSMakeValidParams_setMethod_r(h, params, GEOSMakeValidMethods_GEOS_MAKE_VALID_STRUCTURE);
        GEOSMakeValidParams_setKeepCollapsed_r(h, params, 0);
        let r = GEOSMakeValidWithParams_r(h, p, params);
        GEOSMakeValidParams_destroy_r(h, params);
        r
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_validity() {
        let sq = JGeom::Polygon(vec![vec![[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0], [0.0, 0.0]]]);
        assert!(is_valid(&sq));
        let bowtie = JGeom::Polygon(vec![vec![[0.0, 0.0], [10.0, 10.0], [10.0, 0.0], [0.0, 10.0], [0.0, 0.0]]]);
        assert!(!is_valid(&bowtie));
        let fixed = buffer(&bowtie, 0.0).unwrap();
        assert!(matches!(fixed, JGeom::Polygon(_) | JGeom::MultiPolygon(_)));
        let reduced = reduce_precision(&sq, 1.0 / 16.0).unwrap();
        assert!(matches!(reduced, JGeom::Polygon(_)));
    }

    #[test]
    fn fix_and_reduce_matches_separate_steps() {
        let shapes = [
            // valid, off the grid
            JGeom::Polygon(vec![vec![[0.01, 0.02], [10.3, 0.07], [10.21, 9.93], [0.04, 10.11], [0.01, 0.02]]]),
            // bowtie, invalid
            JGeom::Polygon(vec![vec![[0.0, 0.0], [10.0, 10.0], [10.0, 0.0], [0.0, 10.0], [0.0, 0.0]]]),
            // shell with a hole that crosses it, invalid
            JGeom::Polygon(vec![
                vec![[0.0, 0.0], [0.0, 10.0], [10.0, 10.0], [10.0, 0.0], [0.0, 0.0]],
                vec![[5.03, 5.01], [5.02, 12.04], [7.01, 12.02], [7.04, 5.03], [5.03, 5.01]],
            ]),
        ];
        for g in shapes {
            let mut ns = [0u64; 3];
            let r = fix_and_reduce(&g, 1.0 / 16.0, &mut ns).unwrap();
            let fixed = !is_valid(&g);
            let current = if fixed { buffer(&g, 0.0).unwrap() } else { g.clone() };
            assert_eq!(r.fixed_input, fixed);
            assert_eq!(r.result.ok(), reduce_precision(&current, 1.0 / 16.0).ok());
        }
    }
}
