//! Port of Planetiler's `FeatureRenderer` for the subset of features the Overture profiles emit:
//! points, lines and polygons with the default buffer (4px), the default simplification tolerance and
//! a minimum feature size.

use crate::geom::encode::{GeomType, encode_fill, encode_geometry, unscale};
use crate::geom::snap::{SnapStats, reverse, snap_and_fix_polygon};
use crate::geom::tiled::{Extents, TiledGeometry};
use crate::geom::{Coord, DpCache, JGeom, Seq, area_of_ring_signed, dp_simplify_geom, geos, length, scale_geom};

pub const BUFFER_PIXELS: f64 = 4.0;
/// Planetiler's defaults, in tile pixels, below and at the maximum rendering zoom: `simplify_tolerance`,
/// `simplify_tolerance_at_max_zoom`, `min_feature_size` and `min_feature_size_at_max_zoom`.
pub const PIXEL_TOLERANCE: f64 = 0.1;
pub const PIXEL_TOLERANCE_AT_MAX: f64 = 256.0 / 4096.0;
pub const MIN_PIXEL_SIZE: f64 = 1.0;
pub const MIN_PIXEL_SIZE_AT_MAX: f64 = 256.0 / 4096.0;
/// `maxzoomForRendering`: Planetiler renders to at least zoom 14, and every Overture profile stops there.
pub const RENDER_MAXZOOM: u8 = 14;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Point,
    Line,
    Polygon,
}

/// Output geometry of a rendered feature in one tile.
pub enum Rendered {
    /// a tile outside the range being built, left unrendered: only its position matters
    Skipped,
    /// a polygon filling the whole tile plus buffer
    Fill,
    /// encoded MVT geometry commands (may be empty; Planetiler still creates the tile)
    Geom(GeomType, Vec<u32>),
}

#[derive(Default, Debug, Clone, Copy)]
pub struct RenderStats {
    pub snap: SnapStats,
    pub slice_retries: u64,
    pub slice_failures: u64,
    pub reassemble_failures: u64,
}

impl RenderStats {
    pub fn add(&mut self, o: &RenderStats) {
        self.snap.add(&o.snap);
        self.slice_retries += o.slice_retries;
        self.slice_failures += o.slice_failures;
        self.reassemble_failures += o.reassemble_failures;
    }
}

pub fn fill_commands() -> Vec<u32> {
    encode_fill(BUFFER_PIXELS)
}

/// `Feature#getPixelToleranceAtZoom` without a profile override.
pub fn pixel_tolerance(z: u8) -> f64 {
    if z == RENDER_MAXZOOM { PIXEL_TOLERANCE_AT_MAX } else { PIXEL_TOLERANCE }
}

/// `FeatureRenderer#accept`'s pre-filter: a single line that is too short to emit at zoom `z`.
pub fn line_too_short(geom: &JGeom, z: u8, min_size: f64) -> bool {
    if min_size <= 0.0 {
        return false;
    }
    let len = match geom {
        JGeom::LineString(s) | JGeom::LinearRing(s) => length(s),
        JGeom::MultiLineString(items) if items.len() == 1 => match &items[0] {
            JGeom::LineString(s) | JGeom::LinearRing(s) => length(s),
            _ => return false,
        },
        _ => return false,
    };
    len * (1u64 << z) as f64 * 256.0 < min_size
}

/// Renders `geom` (world web mercator coordinates in [0,1]) at zoom `z` (`FeatureRenderer#accept(zoom, ...)`),
/// dropping lines and rings smaller than `min_size` tile pixels, and calls `emit(z, x, y, rendered)` for every tile
/// feature in `extents`. Line and polygon pieces in tiles where `keep(z, x, y)` is false aren't repaired or
/// encoded; they are emitted as [`Rendered::Skipped`]. `dp`, when given, is [`dp_cache`] for `geom` and a zoom of at least `z`.
#[allow(clippy::too_many_arguments)]
pub fn render_zoom(
    kind: Kind,
    geom: &JGeom,
    dp: Option<&DpCache>,
    z: u8,
    extents: Extents,
    min_size: f64,
    keep: &(dyn Fn(u8, i32, i32) -> bool + Sync),
    stats: &mut RenderStats,
    emit: &mut dyn FnMut(u8, i32, i32, Rendered),
) {
    let scale = (1u64 << z) as f64;
    let g = if matches!(geom, JGeom::Point(_) | JGeom::MultiPoint(_)) {
        scale_geom(geom, scale)
    } else if let Some(dp) = dp {
        dp.simplify(geom, pixel_tolerance(z) / 256.0, scale)
    } else {
        dp_simplify_geom(geom, pixel_tolerance(z) / 256.0, scale)
    };
    render_geometry(kind, z, extents, g, min_size, keep, stats, emit);
}

/// Douglas-Peucker splits for rendering `geom` at zooms up to `zmax`, so that each zoom below it skips measuring
/// distances again. `None` for points, which aren't simplified.
pub fn dp_cache(geom: &JGeom, zmax: u8) -> Option<DpCache> {
    if matches!(geom, JGeom::Point(_) | JGeom::MultiPoint(_)) {
        return None;
    }
    Some(DpCache::new(geom, pixel_tolerance(zmax) / 256.0, (1u64 << zmax) as f64))
}

#[allow(clippy::too_many_arguments)]
fn render_geometry(
    kind: Kind,
    z: u8,
    extents: Extents,
    g: JGeom,
    min_size: f64,
    keep: &(dyn Fn(u8, i32, i32) -> bool + Sync),
    stats: &mut RenderStats,
    emit: &mut dyn FnMut(u8, i32, i32, Rendered),
) {
    if g.is_empty() {
        return;
    }
    match g {
        JGeom::Point(c) => render_points(z, extents, &[c], emit),
        JGeom::MultiPoint(p) => render_points(z, extents, &p, emit),
        JGeom::Polygon(_)
        | JGeom::MultiPolygon(_)
        | JGeom::LineString(_)
        | JGeom::LinearRing(_)
        | JGeom::MultiLineString(_) => render_line_or_polygon(kind, z, extents, g, min_size, keep, stats, emit),
        JGeom::Collection(items) => {
            for i in items {
                render_geometry(kind, z, extents, i, min_size, keep, stats, emit);
            }
        }
    }
}

fn render_points(z: u8, extents: Extents, coords: &[Coord], emit: &mut dyn FnMut(u8, i32, i32, Rendered)) {
    let buffer = BUFFER_PIXELS / 256.0;
    let tiled = TiledGeometry::slice_points(extents, buffer, z, coords);
    for ((x, y), groups) in tiled.tile_contents {
        let pts: Vec<Coord> = groups.iter().flatten().filter(|s| s.len() == 1).map(|s| s[0]).collect();
        let geom = if pts.len() == 1 { JGeom::Point(pts[0]) } else { JGeom::MultiPoint(pts) };
        let (t, cmds) = encode_geometry(&geom, 0);
        emit(z, x, y, Rendered::Geom(t, cmds));
    }
}

/// `GeometryCoordinateSequences.extractGroups(geom, minSize)`: keeps lines at least `min_size` long and rings
/// with at least `min_size` area (in scaled tile units). Like Planetiler, ring orientation is normalized in place
/// on `g` (which matters for the `buffer(0)` retry path).
fn extract_groups(g: &mut JGeom, min_size: f64, out: &mut Vec<Vec<Seq>>) {
    if g.is_empty() {
        return;
    }
    match g {
        JGeom::Polygon(rings) => extract_polygon(rings, min_size, out),
        JGeom::MultiPolygon(polys) => {
            for p in polys.iter_mut() {
                if !p.is_empty() && !p[0].is_empty() {
                    extract_polygon(p, min_size, out);
                }
            }
        }
        JGeom::LinearRing(s) => extract_polygon(std::slice::from_mut(s), min_size, out),
        JGeom::LineString(s) => {
            if length(s) >= min_size {
                out.push(vec![s.clone()]);
            }
        }
        JGeom::MultiLineString(items) | JGeom::Collection(items) => {
            for i in items.iter_mut() {
                extract_groups(i, min_size, out);
            }
        }
        JGeom::Point(_) | JGeom::MultiPoint(_) => {}
    }
}

fn extract_polygon(rings: &mut [Seq], min_area: f64, out: &mut Vec<Vec<Seq>>) {
    let outer_area = area_of_ring_signed(&rings[0]);
    if outer_area > 0.0 {
        rings[0].reverse();
    }
    if outer_area.abs() >= min_area {
        let mut group = Vec::with_capacity(rings.len());
        group.push(rings[0].clone());
        for r in rings[1..].iter_mut() {
            let inner_area = area_of_ring_signed(r);
            if inner_area > 0.0 {
                r.reverse();
            }
            if inner_area.abs() >= min_area {
                group.push(r.clone());
            }
        }
        out.push(group);
    }
}

#[allow(clippy::too_many_arguments)]
fn render_line_or_polygon(
    kind: Kind,
    z: u8,
    extents: Extents,
    mut g: JGeom,
    min_size: f64,
    keep: &(dyn Fn(u8, i32, i32) -> bool + Sync),
    stats: &mut RenderStats,
    emit: &mut dyn FnMut(u8, i32, i32, Rendered),
) {
    let area = matches!(g, JGeom::Polygon(_) | JGeom::MultiPolygon(_));
    let buffer = BUFFER_PIXELS / 256.0;
    // treat the minimum pixel size as the edge of a square that defines the minimum area
    let min_size = if area { (min_size / 256.0) * (min_size / 256.0) } else { min_size / 256.0 };
    let mut groups = Vec::new();
    extract_groups(&mut g, min_size, &mut groups);
    if groups.is_empty() {
        return;
    }
    let single = if area { TiledGeometry::single_tile(&groups, buffer, z, extents) } else { None };
    let sliced =
        match single.map(Ok).unwrap_or_else(|| TiledGeometry::slice_into_tiles(&groups, buffer, area, z, extents)) {
            Ok(s) => s,
            Err(_) => {
                stats.slice_retries += 1;
                let mut fixed = match geos::buffer(&g, 0.0) {
                    Ok(f) => f,
                    Err(_) => {
                        stats.slice_failures += 1;
                        return;
                    }
                };
                let mut groups = Vec::new();
                extract_groups(&mut fixed, min_size, &mut groups);
                match TiledGeometry::slice_into_tiles(&groups, buffer, area, z, extents) {
                    Ok(s) => s,
                    Err(_) => {
                        stats.slice_failures += 1;
                        return;
                    }
                }
            }
        };
    write_tile_features(kind, z, sliced, keep, stats, emit);
}

/// Above this many tiles, the per-tile work of one feature at one zoom runs in parallel.
const PARALLEL_TILES: usize = 512;

/// Tile pieces rendered by one worker, with its stats.
type WorkerOutput = (Vec<(i32, i32, Rendered)>, RenderStats);

fn write_tile_features(
    kind: Kind,
    z: u8,
    sliced: TiledGeometry,
    keep: &(dyn Fn(u8, i32, i32) -> bool + Sync),
    stats: &mut RenderStats,
    emit: &mut dyn FnMut(u8, i32, i32, Rendered),
) {
    use rayon::prelude::*;
    let filled = if kind == Kind::Polygon { sliced.filled_tiles() } else { Vec::new() };
    let mut contents = sliced.tile_contents;
    contents.retain(|&(x, y), _| {
        let k = keep(z, x, y);
        if !k {
            emit(z, x, y, Rendered::Skipped);
        }
        k
    });
    if contents.len() > PARALLEL_TILES {
        let tiles: Vec<_> = contents.into_iter().collect();
        let parts: Vec<WorkerOutput> = tiles
            .into_par_iter()
            .fold(
                || (Vec::new(), RenderStats::default()),
                |(mut out, mut st), ((x, y), groups)| {
                    if let Some(r) = render_tile_piece(kind, z, groups, &mut st) {
                        out.push((x, y, r));
                    }
                    (out, st)
                },
            )
            .collect();
        for (out, st) in parts {
            stats.add(&st);
            for (x, y, r) in out {
                emit(z, x, y, r);
            }
        }
    } else {
        for ((x, y), groups) in contents {
            if let Some(r) = render_tile_piece(kind, z, groups, stats) {
                emit(z, x, y, r);
            }
        }
    }
    for (x, y) in filled {
        emit(z, x, y, Rendered::Fill);
    }
}

/// Builds the tile feature for one tile's share of a line or polygon (`FeatureRenderer#writeTileFeatures`).
fn render_tile_piece(kind: Kind, z: u8, groups: Vec<Vec<Seq>>, stats: &mut RenderStats) -> Option<Rendered> {
    if kind == Kind::Polygon {
        let geom = match reassemble_polygons(groups) {
            Some(g) => g,
            None => {
                stats.reassemble_failures += 1;
                return None;
            }
        };
        let geom = match snap_and_fix_polygon(geom, &mut stats.snap) {
            Ok(g) => reverse(g),
            Err(_) => return None,
        };
        if geom.is_empty() {
            return None;
        }
        let (t, cmds) = encode_geometry(&geom, 0);
        Some(Rendered::Geom(t, cmds))
    } else {
        let mut lines: Vec<JGeom> = Vec::new();
        for group in groups {
            for s in group {
                if s.len() > 1 {
                    lines.push(JGeom::LineString(s));
                }
            }
        }
        let geom = if lines.len() == 1 { lines.pop().unwrap() } else { JGeom::MultiLineString(lines) };
        if geom.is_empty() {
            return None;
        }
        let scale = (14 - z as i32).min(31 - 14);
        let (t, cmds) = encode_geometry(&geom, scale);
        Some(Rendered::Geom(t, unscale(&cmds, scale, t)))
    }
}

/// Debugging aid for polygons without a minimum size (Divisions, Base land and water): the reassembled polygon
/// that `snapAndFixPolygon` receives for tile `x, y` at zoom `z`.
pub fn debug_tile_piece(geom: &JGeom, z: u8, x: i32, y: i32) -> Option<JGeom> {
    let mut g = dp_simplify_geom(geom, pixel_tolerance(z) / 256.0, (1u64 << z) as f64);
    let mut groups = Vec::new();
    extract_groups(&mut g, 0.0, &mut groups);
    let mut sliced =
        TiledGeometry::slice_into_tiles(&groups, BUFFER_PIXELS / 256.0, true, z, Extents::world(z)).ok()?;
    reassemble_polygons(sliced.tile_contents.remove(&(x, y))?)
}

/// `GeometryCoordinateSequences.reassemblePolygons`: first ring is the shell, holes get reversed.
fn reassemble_polygons(groups: Vec<Vec<Seq>>) -> Option<JGeom> {
    let mut polys = Vec::with_capacity(groups.len());
    for group in groups {
        let mut rings = Vec::with_capacity(group.len());
        for (i, mut seq) in group.into_iter().enumerate() {
            // LinearRing construction requires a closed ring of 0 or >= 3 points
            if !seq.is_empty() && (seq.len() < 3 || seq[0] != seq[seq.len() - 1]) {
                return None;
            }
            if i > 0 {
                seq.reverse();
            }
            rings.push(seq);
        }
        polys.push(rings);
    }
    if polys.len() == 1 { Some(JGeom::Polygon(polys.pop().unwrap())) } else { Some(JGeom::MultiPolygon(polys)) }
}
