//! The tile generation pipeline.
//!
//! The output is split into tile id ranges (partitions) sized to fit in memory, built one after another.
//! For each partition:
//!
//! 1. Read the GeoParquet row groups whose bbox statistics reach the partition in parallel, run the profile
//!    and render every feature into compact `(tile << 32 | feature, geometry ref)` records. Features with
//!    tiles in the partition keep their attributes as one encoded block.
//! 2. Sort all records by tile with a single 64-bit key.
//! 3. Encode tiles in parallel, each with its features in Planetiler's in-tile order (layer, sort key,
//!    msgpack-ordered id), skipping tiles whose content signature was already written; compress and
//!    append them to the PMTiles archive in tile id order.

use crate::attrs::{AttrIter, KeyTable};
use crate::bounds::{BboxColumn, Bounds};
use crate::geom::encode::{EXTENT, GeomType};
use crate::geom::{
    Coord, JGeom, Projection, Seq, SniffType, area_of_ring_signed, length, parse_wkb, sniff_wkb,
    sort_polygons_by_area_descending, wkb_summary,
};
use crate::gzip::{Compression, compress};
use crate::javautil::{fnv1a64, msgpack_long_order, put_varint};
use crate::json::Node;
use crate::mlt::TileFormat;
use crate::mvt::LayerBuilder;
use crate::pmtiles::{HeaderInfo, Writer, tile_id_to_zxy, zxy_to_tile_id};
use crate::profile::{self, AttrScratch, Columns, Theme};
use crate::progress::{Progress, Unit};
use crate::render::{self, Kind, RENDER_MAXZOOM, RenderStats, Rendered, fill_commands};
use anyhow::{Context, Result, bail};
use arrow_array::Array;
use arrow_array::cast::AsArray;
use arrow_schema::DataType;
use dashmap::DashMap;
use parquet::arrow::ProjectionMask;
use parquet::arrow::arrow_reader::{ArrowReaderMetadata, ArrowReaderOptions, ParquetRecordBatchReaderBuilder};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHasher};
use std::hash::BuildHasherDefault;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use xxhash_rust::xxh3::Xxh3;

const FILL_REF: u64 = u64::MAX;
/// `Sink::stray` marker for a feature outside its row group's bbox statistics
const OUTSIDE_BBOX: u64 = u64::MAX;
const EMPTY_REF: u64 = u64::MAX - 1;
/// features with more vertices than this are rendered with one task per zoom level
const HEAVY_VERTICES: usize = 20_000;
/// Share of the memory limit at which rendering a partition stops, so it can be split or read with less
/// parallelism.
const RENDER_LIMIT: f64 = 0.9;
/// Share of the memory limit the process may reach while merging and sorting a rendered partition.
const MERGE_LIMIT: f64 = 0.9;
/// Bytes per feature that merging a partition adds, its copy in the merged list, and per record: merging and then
/// sorting the records each hold a second copy of them.
const MERGE_BYTES: u64 = 32;
const RECORD_BYTES: u64 = 16;
/// Share of the memory limit that rendering threads may use for reading row groups, and the memory a thread
/// takes per uncompressed byte of the row group it reads (decoded columns, parsed geometries, rendering buffers).
const READ_SHARE: f64 = 0.25;
const READ_FACTOR: u64 = 4;

/// A partition stopped rendering because memory ran short.
#[derive(Debug)]
struct Aborted;

impl std::fmt::Display for Aborted {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("stopped to stay within the memory limit")
    }
}

impl std::error::Error for Aborted {}

/// Returns memory freed on every thread to the system and gives the process's memory once that is done. mimalloc
/// lets one thread at a time purge freed memory, and a forced purge returns at once while another thread purges,
/// as threads do by themselves a second after memory is freed and when they exit. So this goes by the process's
/// memory: it is done when that has stopped falling and, if a `target` is given, has reached it, or after 30
/// seconds.
fn release_free_memory(target: Option<u64>) -> u64 {
    rayon::broadcast(|_| unsafe { libmimalloc_sys::mi_collect(true) });
    let start = Instant::now();
    let (mut low, mut steady) = (u64::MAX, 0);
    loop {
        unsafe { libmimalloc_sys::mi_collect(true) };
        let now = memory_footprint().0;
        steady = if now + (16 << 20) < low { 0 } else { steady + 1 };
        low = low.min(now);
        if (steady >= 3 && target.is_none_or(|t| now <= t)) || start.elapsed() > Duration::from_secs(30) {
            return now;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Sets `abort` once the process uses more than `limit` bytes, until `watching` is cleared.
fn watch_memory(watching: &AtomicBool, abort: &AtomicBool, limit: u64) {
    while watching.load(Ordering::Relaxed) {
        if memory_footprint().0 > limit {
            abort.store(true, Ordering::Relaxed);
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub enum Input {
    /// a directory holding `theme=<theme>/type=*/*.parquet`
    Local(PathBuf),
    /// an Overture release read over HTTPS, with the data a build reads kept in `cache`
    Release { id: String, cache: PathBuf },
}

pub struct BuildOptions {
    pub theme: Theme,
    pub input: Input,
    pub output: PathBuf,
    pub format: TileFormat,
    pub compression: Compression,
    pub tiles_version: String,
    /// number of tile id ranges built one after another (default: from the memory limit)
    pub partitions: Option<usize>,
    /// memory limit in bytes (default: the container limit or physical memory)
    pub memory: Option<u64>,
    /// only read features and write tiles that touch these bounds
    pub bounds: Bounds,
    /// log each step's time and memory, and rendering statistics
    pub verbose: bool,
}

pub struct InputFile {
    pub path: PathBuf,
    pub layer: String,
    pub meta: ArrowReaderMetadata,
    /// row groups to read
    pub row_groups: Vec<usize>,
}

/// `Glob.of(base).resolve("theme=divisions", "*", "*.parquet")` with the layer taken from `type=...`.
fn discover(base: &Path, theme: &str) -> Result<Vec<InputFile>> {
    let theme_dir = base.join(format!("theme={theme}"));
    let mut files = Vec::new();
    let mut dirs: Vec<_> = std::fs::read_dir(&theme_dir)
        .with_context(|| format!("reading {}", theme_dir.display()))?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    for dir in dirs {
        let layer = dir
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.split_once('='))
            .map(|(_, v)| v.to_string())
            .unwrap_or_else(|| "features".to_string());
        let mut paths: Vec<_> = std::fs::read_dir(&dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "parquet"))
            .collect();
        paths.sort();
        // a theme's hundreds of footers take seconds to read and parse one after another
        let metas: Vec<Result<ArrowReaderMetadata>> = paths
            .par_iter()
            .map(|path| {
                let f = std::fs::File::open(path)?;
                Ok(ArrowReaderMetadata::load(&f, ArrowReaderOptions::new())?)
            })
            .collect();
        for (path, meta) in paths.into_iter().zip(metas) {
            files.push(InputFile { path, layer: layer.clone(), meta: meta?, row_groups: Vec::new() });
        }
    }
    if files.is_empty() {
        bail!("no parquet files found under {}", theme_dir.display());
    }
    Ok(files)
}

#[derive(Clone, Copy)]
struct FeatureMeta {
    id: u64,
    /// row within its row group; with the task's first global row it identifies the feature in tile content
    /// signatures across partitions
    row: u32,
    sort_key: i32,
    /// task (within the partition) whose arena holds the feature's attribute blocks: `low_len` bytes for zooms
    /// below `attr_minzoom`, then the rest for zooms from it
    task: u32,
    attrs_off: u32,
    attrs_len: u32,
    low_len: u16,
    attr_minzoom: u8,
    layer: u8,
}

const _: () = assert!(std::mem::size_of::<FeatureMeta>() as u64 == MERGE_BYTES);

/// The tile id range of the partition being built and the partitions the current task may touch.
#[derive(Clone, Copy)]
struct Range<'p> {
    lo: u64,
    hi: u64,
    bounds: &'p [u64],
    /// partitions the plan expects the task to have tiles in, sorted
    reach: &'p [u32],
}

/// What the tiles that a row group's features can reach at one zoom are to the range being built.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Reach {
    /// none of them is in the range
    None,
    /// some may be: each feature's own tiles decide
    Some,
    /// all of them are
    All,
}

/// How far a feature may lie outside its row group's bbox statistics, in world units.
const BBOX_EPS: f64 = 1e-9;

impl Range<'_> {
    fn has_zoom(&self, z: u8) -> bool {
        zoom_base(z) < self.hi && zoom_base(z + 1) > self.lo
    }

    /// [`Reach`] at every zoom for the features of a row group whose bbox statistics are `bbox` (world
    /// coordinates). Without statistics, a zoom the range holds a part of is `Some`.
    fn zoom_reach(&self, bbox: Option<&[f64; 4]>) -> [Reach; 16] {
        let mut out = [Reach::None; 16];
        for z in 0..=RENDER_MAXZOOM {
            out[z as usize] = if !self.has_zoom(z) {
                Reach::None
            } else if zoom_base(z) >= self.lo && zoom_base(z + 1) <= self.hi {
                Reach::All
            } else if let Some(b) = bbox {
                let (rects, n) =
                    world_tile_rects(b[0] - BBOX_EPS, b[1] - BBOX_EPS, b[2] + BBOX_EPS, b[3] + BBOX_EPS, z);
                let rects = &rects[..n];
                if !rects.iter().any(|r| rect_touches(0, 0, 0, z, r, self.lo, self.hi)) {
                    Reach::None
                } else if rects.iter().all(|r| rect_within(0, 0, 0, z, r, self.lo, self.hi)) {
                    Reach::All
                } else {
                    Reach::Some
                }
            } else {
                Reach::Some
            };
        }
        out
    }

    /// Whether a feature with world bounds `bb` can have tiles in this range at zoom `z`. Its tiles lie within a
    /// tile of its bounds: simplification keeps a subset of the vertices, and the render buffer is a fraction of a
    /// tile.
    fn reaches(&self, bb: &[f64; 4], z: u8) -> bool {
        if !self.has_zoom(z) {
            return false;
        }
        if (zoom_base(z) >= self.lo && zoom_base(z + 1) <= self.hi) || !bb.iter().all(|v| v.is_finite()) {
            return true;
        }
        let (rects, n) = world_tile_rects(bb[0], bb[1], bb[2], bb[3], z);
        rects[..n].iter().any(|r| rect_touches(0, 0, 0, z, r, self.lo, self.hi))
    }
}

/// Tile features (records) and geometry produced while rendering, restricted to the partition's range.
struct Sink<'p> {
    recs: Vec<(u64, u64)>,
    arena: Vec<u8>,
    task: u64,
    scratch: Vec<u8>,
    range: Range<'p>,
    /// a tile outside every partition the plan expected this task to touch
    stray: Option<u64>,
    /// zooms of the records kept for the current feature
    zooms: u32,
}

impl<'p> Sink<'p> {
    fn new(task: u64, range: Range<'p>) -> Sink<'p> {
        Sink { recs: Vec::new(), arena: Vec::new(), task, scratch: Vec::new(), range, stray: None, zooms: 0 }
    }

    fn emit(&mut self, feature: u32, z: u8, x: i32, y: i32, r: Rendered) {
        let tile = zxy_to_tile_id(z, x as u32, y as u32);
        if tile < self.range.lo || tile >= self.range.hi {
            let p = self.range.bounds.partition_point(|&b| b <= tile) - 1;
            if self.range.reach.binary_search(&(p as u32)).is_err() {
                self.stray = Some(tile);
            }
            return;
        }
        let key = (tile << 32) | feature as u64;
        self.zooms |= 1 << z;
        let geom_ref = match r {
            Rendered::Skipped => unreachable!("skipped tile {tile} is in the range being built"),
            Rendered::Fill => FILL_REF,
            Rendered::Geom(_, cmds) if cmds.is_empty() => EMPTY_REF,
            Rendered::Geom(t, cmds) => {
                let off = self.arena.len() as u64;
                self.scratch.clear();
                for c in &cmds {
                    put_varint(&mut self.scratch, *c as u64);
                }
                self.arena.push(t as u8);
                put_varint(&mut self.arena, self.scratch.len() as u64);
                self.arena.extend_from_slice(&self.scratch);
                (self.task << 40) | off
            }
        };
        self.recs.push((key, geom_ref));
    }

    fn append(&mut self, other: Sink) {
        let base = self.arena.len() as u64;
        self.arena.extend_from_slice(&other.arena);
        self.recs.extend(other.recs.into_iter().map(|(k, g)| {
            if g >= EMPTY_REF { (k, g) } else { (k, (self.task << 40) | ((g & ((1 << 40) - 1)) + base)) }
        }));
        self.stray = self.stray.or(other.stray);
        self.zooms |= other.zooms;
    }
}

struct TaskResult {
    features: Vec<FeatureMeta>,
    /// attribute blocks of `features`
    attrs: Vec<u8>,
    recs: Vec<(u64, u64)>,
    geoms: Vec<u8>,
    /// per layer and key id: bit 0 = string, 1 = number, 2 = boolean
    types: Vec<Vec<u8>>,
    stats: RenderStats,
    stray: Option<u64>,
}

impl TaskResult {
    /// Bytes held until the partition's tiles are written.
    fn bytes(&self) -> u64 {
        (self.features.capacity() * std::mem::size_of::<FeatureMeta>()
            + self.attrs.capacity()
            + self.recs.capacity() * 16
            + self.geoms.capacity()) as u64
    }
}

struct Task {
    file: usize,
    row_group: usize,
    /// global index of the row group's first row
    base: u64,
    /// lon/lat bounds from the row group's `bbox` column statistics
    bbox: Option<[f64; 4]>,
    /// estimated bytes this row group's attributes, and its geometry and records, hold in memory until their tiles
    /// are written
    attr_weight: u64,
    row_weight: u64,
    /// estimated bytes reading the row group takes while it is read
    read_weight: u64,
}

fn vertex_count(g: &JGeom) -> usize {
    match g {
        JGeom::Point(_) => 1,
        JGeom::MultiPoint(p) => p.len(),
        JGeom::LineString(s) | JGeom::LinearRing(s) => s.len(),
        JGeom::Polygon(r) => r.iter().map(|s| s.len()).sum(),
        JGeom::MultiPolygon(p) => p.iter().flatten().map(|s| s.len()).sum(),
        JGeom::MultiLineString(g) | JGeom::Collection(g) => g.iter().map(vertex_count).sum(),
    }
}

/// Bounds (min x, min y, max x, max y) of every coordinate.
fn world_bbox(g: &JGeom) -> [f64; 4] {
    let mut b = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
    let mut add = |c: &Coord| {
        b[0] = b[0].min(c[0]);
        b[1] = b[1].min(c[1]);
        b[2] = b[2].max(c[0]);
        b[3] = b[3].max(c[1]);
    };
    fn walk(g: &JGeom, add: &mut dyn FnMut(&Coord)) {
        match g {
            JGeom::Point(c) => add(c),
            JGeom::MultiPoint(p) | JGeom::LineString(p) | JGeom::LinearRing(p) => p.iter().for_each(add),
            JGeom::Polygon(r) => r.iter().flatten().for_each(add),
            JGeom::MultiPolygon(p) => p.iter().flatten().flatten().for_each(add),
            JGeom::MultiLineString(g) | JGeom::Collection(g) => g.iter().for_each(|g| walk(g, add)),
        }
    }
    walk(g, &mut add);
    b
}

/// An upper bound on the area (in world units) of any ring of `g` after simplification. A simplified ring keeps a
/// subset of a ring's vertices, so it lies in the bounding box `bb`, and a closed ring with m edges winds at most
/// m/2 times around any point, so its area is at most m/2 times the bounding box's.
fn max_ring_area(g: &JGeom, bb: &[f64; 4]) -> f64 {
    (bb[2] - bb[0]) * (bb[3] - bb[1]) * (max_ring_len(g) as f64 / 2.0).max(1.0)
}

/// Whether no ring with at most `max_area` (from [`max_ring_area`]) can reach `min_size` tile pixels squared at
/// zoom `z`, so rendering the zoom can be skipped (with a 2x margin for rounding).
fn ring_too_small(max_area: f64, z: u8, min_size: f64) -> bool {
    let min = min_size / 256.0;
    min > 0.0 && max_area * (1u64 << (2 * z as u64)) as f64 * 2.0 < min * min
}

/// Coordinates in the longest ring of a polygonal geometry.
fn max_ring_len(g: &JGeom) -> usize {
    match g {
        JGeom::Polygon(r) => r.iter().map(Vec::len).max().unwrap_or(0),
        JGeom::MultiPolygon(p) => p.iter().flatten().map(Vec::len).max().unwrap_or(0),
        JGeom::LinearRing(s) => s.len(),
        JGeom::Collection(g) => g.iter().map(max_ring_len).max().unwrap_or(0),
        _ => 0,
    }
}

/// JTS `Geometry#getArea`: shells minus holes, summed over polygons.
fn jts_area(g: &JGeom) -> f64 {
    let polygon = |rings: &[Seq]| match rings.split_first() {
        Some((shell, holes)) if !shell.is_empty() => {
            holes.iter().fold(area_of_ring_signed(shell).abs(), |a, h| a - area_of_ring_signed(h).abs())
        }
        _ => 0.0,
    };
    match g {
        JGeom::Polygon(r) => polygon(r),
        JGeom::MultiPolygon(p) => p.iter().map(|r| polygon(r)).sum(),
        JGeom::Collection(g) => g.iter().map(jts_area).sum(),
        _ => 0.0,
    }
}

/// JTS `Geometry#getLength`.
fn jts_length(g: &JGeom) -> f64 {
    match g {
        JGeom::LineString(s) | JGeom::LinearRing(s) => length(s),
        JGeom::Polygon(r) => r.iter().map(|s| length(s)).sum(),
        JGeom::MultiPolygon(p) => p.iter().flatten().map(|s| length(s)).sum(),
        JGeom::MultiLineString(g) | JGeom::Collection(g) => g.iter().map(jts_length).sum(),
        JGeom::Point(_) | JGeom::MultiPoint(_) => 0.0,
    }
}

/// The kind of geometry a WKB header declares, if it tells.
fn sniffed_kind(wkb: &[u8]) -> Option<Kind> {
    match sniff_wkb(wkb) {
        SniffType::Point => Some(Kind::Point),
        SniffType::Line => Some(Kind::Line),
        SniffType::Polygon => Some(Kind::Polygon),
        SniffType::Unknown => None,
    }
}

/// `ParquetFeature#geometryType`: the WKB type, or the parsed geometry's when the header doesn't tell. A feature
/// only renders when this matches the kind its profile asks for (`point`, `line` or `polygon`).
fn geometry_kind(wkb: &[u8], parsed: &JGeom) -> Option<Kind> {
    sniffed_kind(wkb).or(match parsed {
        JGeom::Point(_) | JGeom::MultiPoint(_) => Some(Kind::Point),
        JGeom::LineString(_) | JGeom::LinearRing(_) | JGeom::MultiLineString(_) => Some(Kind::Line),
        JGeom::Polygon(_) | JGeom::MultiPolygon(_) => Some(Kind::Polygon),
        JGeom::Collection(_) => None,
    })
}

/// Reads one row group, runs the profile and renders the features that have tiles in `range`. With
/// `bounds_check` (the row group's bbox statistics in world coordinates), a feature outside it stops the build,
/// since the plan may have missed partitions it reaches.
#[allow(clippy::too_many_arguments)]
fn process_task(
    theme: Theme,
    t: &Task,
    task_idx: usize,
    files: &[InputFile],
    keys: &KeyTable,
    proj: &Projection,
    bounds: &Bounds,
    range: Range,
    bounds_check: Option<[f64; 4]>,
    abort: &AtomicBool,
) -> Result<TaskResult> {
    let file = &files[t.file];
    let f = std::fs::File::open(&file.path)?;
    let rows = file.meta.metadata().row_group(t.row_group).num_rows() as usize;
    let mut reader = ParquetRecordBatchReaderBuilder::new_with_metadata(f, file.meta.clone())
        .with_row_groups(vec![t.row_group])
        .with_batch_size(rows.max(1));
    if bounds.is_world() {
        // the bbox columns only serve --bbox: up to a sixth of a file's bytes that a world build leaves unread
        let schema = file.meta.metadata().file_metadata().schema_descr();
        let wanted = (0..schema.num_columns()).filter(|&c| schema.get_column_root(c).name() != "bbox");
        reader = reader.with_projection(ProjectionMask::leaves(schema, wanted));
    }
    let reader = reader.build()?;
    let mut features = Vec::new();
    let mut attrs = Vec::new();
    let mut stats = RenderStats::default();
    let mut sink = Sink::new(task_idx as u64, range);
    let mut types: Vec<Vec<u8>> = vec![Vec::new(); theme.layers().len()];
    let maxzoom = theme.maxzoom();
    let reach = range.zoom_reach(bounds_check.as_ref());
    // when the range doesn't hold all of a zoom, a feature's bounds can rule out every zoom before it is parsed
    let prefilter = bounds_check.filter(|_| reach[..=maxzoom as usize].iter().any(|r| *r != Reach::All));
    let mut rows_done = 0usize;
    for batch in reader {
        let batch = batch?;
        let schema = batch.schema();
        let names: Vec<String> = schema.fields().iter().map(|f| f.name().clone()).collect();
        // Planetiler's bounds filter: on the bbox columns, else on each geometry's envelope
        let bbox_col = if bounds.is_world() { None } else { BboxColumn::find(&names, batch.columns()) };
        let envelope_filter = !bounds.is_world() && bbox_col.is_none();
        let mut nodes = Vec::with_capacity(names.len());
        let mut geometry_col = None;
        let mut id_col = None;
        for (i, col) in batch.columns().iter().enumerate() {
            if names[i] == "geometry" {
                geometry_col = Some(col.clone());
                nodes.push(Node::Null);
                continue;
            }
            if names[i] == "id" {
                id_col = Some(i);
            }
            nodes.push(Node::build(col.as_ref()).with_context(|| format!("column {}", names[i]))?);
        }
        let cols = Columns::new(names, nodes, keys);
        let mut scratch = AttrScratch::default();
        let geometry_col = geometry_col.context("missing geometry column")?;
        let wkb_at = |row: usize| -> Option<&[u8]> {
            if geometry_col.is_null(row) {
                return None;
            }
            match geometry_col.data_type() {
                DataType::Binary => Some(geometry_col.as_binary::<i32>().value(row)),
                DataType::LargeBinary => Some(geometry_col.as_binary::<i64>().value(row)),
                DataType::BinaryView => Some(geometry_col.as_binary_view().value(row)),
                _ => None,
            }
        };
        for row in 0..batch.num_rows() {
            if row % 64 == 0 && abort.load(Ordering::Relaxed) {
                return Err(Aborted.into());
            }
            let row_in_group = (rows_done + row) as u32;
            if bbox_col.as_ref().is_some_and(|b| !b.passes(bounds, row)) {
                continue;
            }
            let Some(wkb) = wkb_at(row) else { continue };
            // Where the range holds only part of a zoom, the feature's bounds, read from the WKB, can show that it
            // has no tile to render here, before it is parsed and projected.
            let mut placed = None;
            if let (Some(tb), Some(s)) = (prefilter, prefilter.and_then(|_| wkb_summary(wkb))) {
                // wider than the bounds of the exactly projected geometry, by more than `world_y_near` is off
                const MARGIN: f64 = 1e-11;
                let wb = [
                    proj.world_x(s.bbox[0]) - MARGIN,
                    proj.world_y_near(s.bbox[3]) - MARGIN,
                    proj.world_x(s.bbox[2]) + MARGIN,
                    proj.world_y_near(s.bbox[1]) + MARGIN,
                ];
                // a feature that may lie outside the row group's statistics is left to the checks below
                if wb[0] >= tb[0] - BBOX_EPS
                    && wb[1] >= tb[1] - BBOX_EPS
                    && wb[2] <= tb[2] + BBOX_EPS
                    && wb[3] <= tb[3] + BBOX_EPS
                {
                    let reaches = |z: u8| match reach[z as usize] {
                        Reach::None => false,
                        Reach::All => true,
                        Reach::Some => range.reaches(&wb, z),
                    };
                    if !(0..=maxzoom).any(reaches) {
                        continue;
                    }
                    if let Some(kind) = sniffed_kind(wkb) {
                        let Some(p) = profile::place(theme, &file.layer, &cols, row, Some(kind))? else { continue };
                        if p.kind != kind {
                            continue;
                        }
                        // at least the area `max_ring_area` finds for the parsed geometry
                        let area = (wb[2] - wb[0]) * (wb[3] - wb[1]) * (s.max_points as f64 / 2.0).max(1.0);
                        let too_small = |z: u8| {
                            let min_size = if z == RENDER_MAXZOOM { p.min_size_at_max } else { p.min_size };
                            p.kind == Kind::Polygon && ring_too_small(area, z, min_size)
                        };
                        if !(p.minzoom..=p.maxzoom.min(maxzoom)).any(|z| reaches(z) && !too_small(z)) {
                            continue;
                        }
                        placed = Some(p);
                    }
                }
            }
            let Ok(mut geom) = parse_wkb(wkb) else { continue };
            if envelope_filter && !bounds.envelope_passes(&world_bbox(&geom)) {
                continue;
            }
            let kind = geometry_kind(wkb, &geom);
            let placement = match placed {
                Some(p) => p,
                None => {
                    let Some(p) = profile::place(theme, &file.layer, &cols, row, kind)? else { continue };
                    p
                }
            };
            if kind != Some(placement.kind) {
                continue;
            }
            proj.project(&mut geom);
            if let JGeom::MultiPolygon(p) = &mut geom {
                sort_polygons_by_area_descending(p);
            }
            let bb = world_bbox(&geom);
            if let Some(tb) = bounds_check {
                if bb[0] < tb[0] - BBOX_EPS
                    || bb[1] < tb[1] - BBOX_EPS
                    || bb[2] > tb[2] + BBOX_EPS
                    || bb[3] > tb[3] + BBOX_EPS
                {
                    sink.stray = Some(OUTSIDE_BBOX);
                }
            }
            let feature = features.len() as u32;
            let before = sink.recs.len();
            sink.zooms = 0;
            let minzoom = placement.minzoom;
            let maxzoom = placement.maxzoom.min(maxzoom);
            let min_size = |z: u8| if z == RENDER_MAXZOOM { placement.min_size_at_max } else { placement.min_size };
            let max_area = max_ring_area(&geom, &bb);
            let too_small = |z: u8| match placement.kind {
                Kind::Point => false,
                Kind::Line => render::line_too_short(&geom, z, min_size(z)),
                Kind::Polygon => ring_too_small(max_area, z, min_size(z)),
            };
            // the row group's reach answers for the feature, whose tiles lie within the row group's
            let finite = bb.iter().all(|v| v.is_finite());
            let in_range = |z: u8| match reach[z as usize] {
                Reach::All => true,
                Reach::None if finite => false,
                _ => range.reaches(&bb, z),
            };
            let zooms: u32 =
                (minzoom..=maxzoom).filter(|&z| in_range(z) && !too_small(z)).fold(0, |mask, z| mask | 1 << z);
            let rendered = (0..32u8).filter(move |&z| zooms >> z & 1 == 1);
            // pieces in other partitions' tiles are only needed to check the plan, not repaired or encoded
            let keep = |z: u8, x: i32, y: i32| {
                (finite && reach[z as usize] == Reach::All) || {
                    let tile = zxy_to_tile_id(z, x as u32, y as u32);
                    tile >= range.lo && tile < range.hi
                }
            };
            if vertex_count(&geom) > HEAVY_VERTICES && placement.kind != Kind::Point {
                // each zoom simplifies on its own, so that zooms run in parallel from the start
                let zooms: Vec<u8> = rendered.collect();
                let parts: Vec<(Sink, RenderStats)> = zooms
                    .into_par_iter()
                    .map(|z| {
                        let mut s = Sink::new(task_idx as u64, range);
                        let mut st = RenderStats::default();
                        render::render_zoom(
                            placement.kind,
                            &geom,
                            None,
                            z,
                            bounds.extents(z),
                            min_size(z),
                            &keep,
                            &mut st,
                            &mut |z, x, y, r| s.emit(feature, z, x, y, r),
                        );
                        (s, st)
                    })
                    .collect();
                for (s, st) in parts {
                    sink.append(s);
                    stats.add(&st);
                }
            } else if !geom.is_empty() {
                // shown at several zooms, the feature is simplified once, at the finest of them
                let dp = if zooms.count_ones() > 1 {
                    render::dp_cache(&geom, (31 - zooms.leading_zeros()) as u8)
                } else {
                    None
                };
                for z in rendered.rev() {
                    render::render_zoom(
                        placement.kind,
                        &geom,
                        dp.as_ref(),
                        z,
                        bounds.extents(z),
                        min_size(z),
                        &keep,
                        &mut stats,
                        &mut |z, x, y, r| sink.emit(feature, z, x, y, r),
                    );
                }
            }
            if sink.recs.len() == before {
                continue;
            }
            // full tags show from the zoom where the feature is 16 pixels large, or from `full_tags_from`
            let attr_minzoom = if placement.full_tags_from <= minzoom {
                0
            } else {
                let size = match placement.kind {
                    Kind::Polygon => jts_area(&geom).abs().sqrt(),
                    Kind::Line => jts_length(&geom),
                    Kind::Point => 0.0,
                };
                profile::min_zoom_for_size(size, 16.0, placement.full_tags_from)
            };
            let below = (1u32 << attr_minzoom) - 1;
            let attrs_off = attrs.len();
            let layer_types = &mut types[placement.layer as usize];
            if sink.zooms & below != 0 {
                profile::write_attributes(&placement, &cols, row, false, keys, &mut scratch, &mut attrs, layer_types)?;
            }
            let low_len = attrs.len() - attrs_off;
            if low_len > u16::MAX as usize {
                bail!("low-zoom attributes of a feature in {} exceed 64 KB", file.path.display());
            }
            if sink.zooms & !below != 0 {
                profile::write_attributes(&placement, &cols, row, true, keys, &mut scratch, &mut attrs, layer_types)?;
            }
            if attrs.len() > u32::MAX as usize {
                bail!("attributes of row group {} in {} exceed 4 GB", t.row_group, file.path.display());
            }
            let id_hash = match id_col.and_then(|c| cols.nodes[c].str_value(row)) {
                Some(s) => fnv1a64(s.as_bytes()),
                None => 0,
            };
            features.push(FeatureMeta {
                id: (id_hash as i64).wrapping_mul(10) as u64,
                row: row_in_group,
                sort_key: placement.sort_key,
                task: task_idx as u32,
                attrs_off: attrs_off as u32,
                attrs_len: (attrs.len() - attrs_off) as u32,
                low_len: low_len as u16,
                attr_minzoom,
                layer: placement.layer,
            });
        }
        rows_done += batch.num_rows();
    }
    attrs.shrink_to_fit();
    features.shrink_to_fit();
    sink.recs.shrink_to_fit();
    sink.arena.shrink_to_fit();
    Ok(TaskResult { features, attrs, recs: sink.recs, geoms: sink.arena, types, stats, stray: sink.stray })
}

// ---- partition planning ----

/// Estimated bytes a row group's features hold in memory, per uncompressed byte of its geometry column (see
/// `Theme::attr_factor` for attributes), plus per row for feature metadata, records and ranking.
const GEOM_FACTOR: f64 = 1.0;
const ROW_BYTES: f64 = 100.0;
/// Share of the memory limit the features of one partition may use; the rest covers decoding and encoding.
const MEMORY_SHARE: f64 = 0.5;
const MAX_PARTITIONS: usize = 4096;

/// Number of tiles in all zooms below `z`, i.e. the first tile id of zoom `z`.
fn zoom_base(z: u8) -> u64 {
    ((1u64 << (2 * z as u64)) - 1) / 3
}

fn lon_to_x(lon: f64) -> f64 {
    (lon + 180.0) / 360.0
}

fn lat_to_y(lat: f64) -> f64 {
    let s = lat.clamp(-85.0511287798066, 85.0511287798066).to_radians().sin();
    0.5 - ((1.0 + s) / (1.0 - s)).ln() / (4.0 * std::f64::consts::PI)
}

/// Lon/lat bounds (min x, min y, max x, max y) from a row group's `bbox` column statistics.
pub(crate) fn row_group_bbox(rg: &parquet::file::metadata::RowGroupMetaData) -> Option<[f64; 4]> {
    use parquet::file::statistics::Statistics;
    let mut v = [None; 4];
    for c in rg.columns() {
        let parts = c.column_path().parts();
        if parts.len() != 2 || parts[0] != "bbox" {
            continue;
        }
        let i = match parts[1].as_str() {
            "xmin" => 0,
            "ymin" => 1,
            "xmax" => 2,
            "ymax" => 3,
            _ => continue,
        };
        let (min, max) = match c.statistics()? {
            Statistics::Float(s) => (s.min_opt().map(|&v| v as f64), s.max_opt().map(|&v| v as f64)),
            Statistics::Double(s) => (s.min_opt().copied(), s.max_opt().copied()),
            _ => return None,
        };
        v[i] = if i < 2 { min } else { max };
    }
    let b = [v[0]?, v[1]?, v[2]?, v[3]?];
    (b.iter().all(|x| x.is_finite()) && b[0] <= b[2] && b[1] <= b[3]).then_some(b)
}

/// Whether any tile in `r` (x0, y0, x1, y1 at zoom `z`) has a tile id in `lo..hi`. Walks the quadtree from tile
/// (`l`, `x`, `y`): the zoom `z` descendants of a tile have consecutive Hilbert tile ids.
fn rect_touches(l: u8, x: u64, y: u64, z: u8, r: &[u64; 4], lo: u64, hi: u64) -> bool {
    let sh = z - l;
    let (x0, y0) = (x << sh, y << sh);
    let (x1, y1) = (x0 + (1 << sh) - 1, y0 + (1 << sh) - 1);
    if x1 < r[0] || x0 > r[2] || y1 < r[1] || y0 > r[3] {
        return false;
    }
    let first = zoom_base(z) + ((zxy_to_tile_id(l, x as u32, y as u32) - zoom_base(l)) << (2 * sh));
    let end = first + (1u64 << (2 * sh));
    if end <= lo || first >= hi {
        return false;
    }
    if (first >= lo && end <= hi) || sh == 0 {
        return true;
    }
    (0..4).any(|c| rect_touches(l + 1, 2 * x + (c & 1), 2 * y + (c >> 1), z, r, lo, hi))
}

/// Whether every tile in `r` (x0, y0, x1, y1 at zoom `z`) has a tile id in `lo..hi`, walking the quadtree like
/// [`rect_touches`].
fn rect_within(l: u8, x: u64, y: u64, z: u8, r: &[u64; 4], lo: u64, hi: u64) -> bool {
    let sh = z - l;
    let (x0, y0) = (x << sh, y << sh);
    let (x1, y1) = (x0 + (1 << sh) - 1, y0 + (1 << sh) - 1);
    if x1 < r[0] || x0 > r[2] || y1 < r[1] || y0 > r[3] {
        return true;
    }
    let first = zoom_base(z) + ((zxy_to_tile_id(l, x as u32, y as u32) - zoom_base(l)) << (2 * sh));
    let end = first + (1u64 << (2 * sh));
    if first >= lo && end <= hi {
        return true;
    }
    if end <= lo || first >= hi || sh == 0 {
        return false;
    }
    (0..4).all(|c| rect_within(l + 1, 2 * x + (c & 1), 2 * y + (c >> 1), z, r, lo, hi))
}

/// Tile rectangles (x0, y0, x1, y1) at zoom `z` that features inside `bbox` (lon/lat) can reach. One tile of
/// margin covers the render buffer and rounding; like Planetiler's rendering, it wraps around the antimeridian.
fn bbox_tile_rects(bbox: &[f64; 4], z: u8) -> Vec<[u64; 4]> {
    let (rects, n) = world_tile_rects(lon_to_x(bbox[0]), lat_to_y(bbox[3]), lon_to_x(bbox[2]), lat_to_y(bbox[1]), z);
    rects[..n].to_vec()
}

/// [`bbox_tile_rects`] for world coordinates (x0, y0 the top left corner): up to three rectangles.
fn world_tile_rects(x0: f64, y0: f64, x1: f64, y1: f64, z: u8) -> ([[u64; 4]; 3], usize) {
    let n = 1i64 << z;
    let tile = |v: f64| ((v * n as f64).floor() as i64).clamp(0, n - 1);
    let (tx0, tx1) = (tile(x0) - 1, tile(x1) + 1);
    let ty0 = (tile(y0) - 1).max(0) as u64;
    let ty1 = (tile(y1) + 1).min(n - 1) as u64;
    let mut rects = [[tx0.max(0) as u64, ty0, tx1.min(n - 1) as u64, ty1]; 3];
    let mut count = 1;
    if tx0 < 0 {
        rects[count] = [(n - 1) as u64, ty0, (n - 1) as u64, ty1];
        count += 1;
    }
    if tx1 > n - 1 {
        rects[count] = [0, ty0, 0, ty1];
        count += 1;
    }
    (rects, count)
}

/// Whether features inside `bbox` (lon/lat) can have tiles with ids in `lo..hi` at zooms `zmin..=zmax`.
fn bbox_touches(bbox: &[f64; 4], zmin: u8, zmax: u8, lo: u64, hi: u64) -> bool {
    (zmin..=zmax).any(|z| bbox_tile_rects(bbox, z).iter().any(|r| rect_touches(0, 0, 0, z, r, lo, hi)))
}

/// Splits the output into tile id ranges that are built one after another, so only one range's features are in
/// memory. Row groups are spatially compact, so most are read for one range only.
struct Plan {
    /// partition `p` builds the tiles with ids in `bounds[p]..bounds[p + 1]`
    bounds: Vec<u64>,
    /// per task: the partitions it may have tiles in, sorted
    reach: Vec<Vec<u32>>,
}

/// Where each task's memory lands: (tile id, weight) at the zooms where the theme's features take memory, at the
/// center of the task's bbox.
fn weight_positions(theme: Theme, tasks: &[Task], which: impl Fn(usize) -> bool) -> Vec<(u64, u64)> {
    tasks
        .iter()
        .enumerate()
        .filter(|&(i, _)| which(i))
        .flat_map(|(_, t)| {
            theme.memory_by_zoom().iter().map(move |&(z, attr_share, row_share)| {
                let n = (1u64 << z) as f64;
                let id = t.bbox.map_or(zoom_base(z), |b| {
                    let x = ((lon_to_x((b[0] + b[2]) / 2.0) * n) as u64).min((1 << z) - 1);
                    let y = ((lat_to_y((b[1] + b[3]) / 2.0) * n) as u64).min((1 << z) - 1);
                    zxy_to_tile_id(z, x as u32, y as u32)
                });
                (id, (t.attr_weight as f64 * attr_share + t.row_weight as f64 * row_share) as u64)
            })
        })
        .collect()
}

/// Up to `k - 1` tile ids above `lo` that cut the weight at `pos` into `k` equal parts.
fn weighted_cuts(mut pos: Vec<(u64, u64)>, lo: u64, k: usize) -> Vec<u64> {
    pos.sort_unstable();
    let total: u128 = pos.iter().map(|p| p.1 as u128).sum();
    let mut cuts: Vec<u64> = Vec::new();
    let mut acc = 0u128;
    for &(id, w) in &pos {
        let target = total * (cuts.len() + 1) as u128 / k as u128;
        if cuts.len() + 1 < k && acc >= target && id > *cuts.last().unwrap_or(&lo) {
            cuts.push(id);
        }
        acc += w as u128;
    }
    cuts
}

impl Plan {
    fn new(theme: Theme, tasks: &[Task], partitions: usize) -> Plan {
        let k = partitions.clamp(1, MAX_PARTITIONS);
        let mut bounds = vec![0u64];
        if k > 1 {
            // place each row group's memory along the Hilbert curve of each zoom and cut where the running weight
            // passes p/k
            bounds.extend(weighted_cuts(weight_positions(theme, tasks, |_| true), 0, k));
        }
        bounds.push(u64::MAX);
        let parts = bounds.len() - 1;
        let reach = tasks
            .par_iter()
            .map(|t| match t.bbox {
                Some(b) if parts > 1 => (0..parts)
                    .filter(|&p| bbox_touches(&b, theme.minzoom(), theme.maxzoom(), bounds[p], bounds[p + 1]))
                    .map(|p| p as u32)
                    .collect(),
                _ => (0..parts as u32).collect(),
            })
            .collect();
        Plan { bounds, reach }
    }

    fn parts(&self) -> usize {
        self.bounds.len() - 1
    }

    fn reads(&self, p: usize) -> impl Iterator<Item = usize> + '_ {
        (0..self.reach.len()).filter(move |&i| self.reach[i].binary_search(&(p as u32)).is_ok())
    }

    /// Splits partition `p` into up to `k` partitions of about equal estimated weight. False when it is a single
    /// tile.
    fn split(&mut self, theme: Theme, tasks: &[Task], p: usize, k: usize) -> bool {
        let (lo, hi) = (self.bounds[p], self.bounds[p + 1]);
        let reads: Vec<usize> = self.reads(p).collect();
        let pos = weight_positions(theme, tasks, |i| reads.binary_search(&i).is_ok());
        let mut cuts = weighted_cuts(pos.into_iter().filter(|&(id, _)| id >= lo && id < hi).collect(), lo, k);
        if cuts.is_empty() {
            // no estimate inside the range: cut it evenly by tile id
            let span = hi.min(zoom_base(RENDER_MAXZOOM + 1)).saturating_sub(lo) as u128;
            cuts = (1..k as u128).map(|i| lo + (span * i / k as u128) as u64).collect();
            cuts.dedup();
            cuts.retain(|&c| c > lo && c < hi);
        }
        if cuts.is_empty() {
            return false;
        }
        let added = cuts.len() as u32;
        self.bounds.splice(p + 1..p + 1, cuts);
        let bounds = &self.bounds;
        let p32 = p as u32;
        self.reach.par_iter_mut().enumerate().for_each(|(i, r)| {
            let had = r.binary_search(&p32).is_ok();
            let mut out: Vec<u32> = r.iter().filter(|&&q| q < p32).copied().collect();
            if had {
                out.extend((p32..=p32 + added).filter(|&q| {
                    tasks[i].bbox.is_none_or(|b| {
                        let q = q as usize;
                        bbox_touches(&b, theme.minzoom(), theme.maxzoom(), bounds[q], bounds[q + 1])
                    })
                }));
            }
            out.extend(r.iter().filter(|&&q| q > p32).map(|q| q + added));
            *r = out;
        });
        true
    }
}

/// Memory available to the build: physical memory, the container's cgroup limit when there is one, and what the
/// system reports as available, so other programs keep their memory.
pub fn memory_limit() -> u64 {
    let physical = physical_memory();
    let cgroup = ["/sys/fs/cgroup/memory.max", "/sys/fs/cgroup/memory/memory.limit_in_bytes"]
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .filter_map(|s| s.trim().parse::<u64>().ok())
        .min();
    let limit = cgroup.map_or(physical, |c| c.min(physical));
    available_memory().map_or(limit, |a| limit.min(a + memory_footprint().0))
}

/// Free memory plus memory the system can reclaim without swapping (macOS: free, inactive, purgeable and
/// speculative pages).
#[cfg(target_os = "macos")]
fn available_memory() -> Option<u64> {
    unsafe {
        let mut stats: libc::vm_statistics64 = std::mem::zeroed();
        let mut count = (std::mem::size_of::<libc::vm_statistics64>() / std::mem::size_of::<libc::integer_t>())
            as libc::mach_msg_type_number_t;
        #[allow(deprecated)]
        let host = libc::mach_host_self();
        let r = libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            &mut stats as *mut libc::vm_statistics64 as libc::host_info64_t,
            &mut count,
        );
        if r != 0 {
            return None;
        }
        let pages = stats.free_count as u64
            + stats.inactive_count as u64
            + stats.purgeable_count as u64
            + stats.speculative_count as u64;
        Some(pages * libc::sysconf(libc::_SC_PAGESIZE) as u64)
    }
}

/// `MemAvailable` from /proc/meminfo.
#[cfg(not(target_os = "macos"))]
fn available_memory() -> Option<u64> {
    let info = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = info.lines().find(|l| l.starts_with("MemAvailable:"))?;
    Some(line.split_whitespace().nth(1)?.parse::<u64>().ok()? * 1024)
}

#[cfg(target_os = "macos")]
fn physical_memory() -> u64 {
    let mut v: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    let r = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            &mut v as *mut u64 as *mut libc::c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if r == 0 { v } else { 16 << 30 }
}

#[cfg(not(target_os = "macos"))]
fn physical_memory() -> u64 {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| s.lines().find(|l| l.starts_with("MemTotal:")).map(|l| l.to_string()))
        .and_then(|l| l.split_whitespace().nth(1).and_then(|v| v.parse::<u64>().ok()))
        .map_or(16 << 30, |kb| kb * 1024)
}

/// Concatenates the tasks' features and records, renumbering each record's feature to its index in the result. Each
/// task's vectors are freed as soon as they are copied, so the merge doesn't hold two copies of a partition.
fn merge_results(results: &mut [TaskResult]) -> (Vec<FeatureMeta>, Vec<(u64, u64)>) {
    let nf: usize = results.iter().map(|r| r.features.len()).sum();
    let nr: usize = results.iter().map(|r| r.recs.len()).sum();
    let mut features: Vec<FeatureMeta> = Vec::with_capacity(nf);
    let mut recs: Vec<(u64, u64)> = Vec::with_capacity(nr);
    {
        let (mut fs, mut rs) = (&mut features.spare_capacity_mut()[..nf], &mut recs.spare_capacity_mut()[..nr]);
        let mut jobs = Vec::with_capacity(results.len());
        let mut base = 0u64;
        for r in results.iter_mut() {
            let (src_f, src_r) = (std::mem::take(&mut r.features), std::mem::take(&mut r.recs));
            let (f, f_rest) = fs.split_at_mut(src_f.len());
            let (rr, r_rest) = rs.split_at_mut(src_r.len());
            let next = base + src_f.len() as u64;
            jobs.push((src_f, src_r, f, rr, base));
            (fs, rs) = (f_rest, r_rest);
            base = next;
        }
        jobs.into_par_iter().with_max_len(1).for_each(|(src_f, src_r, f, rr, base)| {
            for (d, s) in f.iter_mut().zip(&src_f) {
                d.write(*s);
            }
            drop(src_f);
            for (d, &(k, g)) in rr.iter_mut().zip(&src_r) {
                d.write((k + base, g));
            }
        });
    }
    // SAFETY: the loop above wrote every element up to `nf` and `nr`
    unsafe {
        features.set_len(nf);
        recs.set_len(nr);
    }
    (features, recs)
}

/// A raw pointer that parallel workers write through at disjoint offsets.
struct SharedPtr<T>(*mut T);

// SAFETY: users write disjoint elements only
unsafe impl<T> Send for SharedPtr<T> {}
unsafe impl<T> Sync for SharedPtr<T> {}

/// Sorts like `par_sort_unstable`. Rayon's quicksort partitions the whole slice on one thread before it can fan out,
/// which leaves most cores idle for the first seconds of a sort of hundreds of millions of elements, so big sorts
/// use `sample_sort`. That needs room for a second copy of the elements while it runs.
fn par_sort<T: Copy + Ord + Send + Sync>(v: &mut Vec<T>) {
    if v.len() < 1 << 24 {
        v.par_sort_unstable();
    } else {
        sample_sort(v);
    }
}

/// Splits the elements into ranges by a sample first, scatters them to their ranges with all threads, then sorts the
/// ranges in parallel. Needs at least 4096 * 32 elements.
fn sample_sort<T: Copy + Ord + Send + Sync>(v: &mut Vec<T>) {
    const BUCKETS: usize = 4096;
    const OVERSAMPLE: usize = 32;
    let n = v.len();
    assert!(n >= BUCKETS * OVERSAMPLE);
    let stride = n / (BUCKETS * OVERSAMPLE);
    let mut sample: Vec<T> = (0..BUCKETS * OVERSAMPLE).map(|i| v[i * stride]).collect();
    sample.sort_unstable();
    let splitters: Vec<T> = (1..BUCKETS).map(|i| sample[i * OVERSAMPLE]).collect();
    let bucket = |x: &T| splitters.partition_point(|s| s <= x);
    let chunk_len = n.div_ceil(rayon::current_num_threads() * 4);
    let counts: Vec<Vec<usize>> = v
        .par_chunks(chunk_len)
        .map(|c| {
            let mut h = vec![0usize; BUCKETS];
            for x in c {
                h[bucket(x)] += 1;
            }
            h
        })
        .collect();
    // where each chunk's elements of each bucket start in the output, and where each bucket starts
    let mut offsets = vec![vec![0usize; BUCKETS]; counts.len()];
    let mut starts = vec![0usize; BUCKETS + 1];
    let mut pos = 0;
    for b in 0..BUCKETS {
        starts[b] = pos;
        for (c, h) in counts.iter().enumerate() {
            offsets[c][b] = pos;
            pos += h[b];
        }
    }
    starts[BUCKETS] = pos;
    let mut out: Vec<T> = Vec::with_capacity(n);
    let dst = SharedPtr(out.as_mut_ptr());
    v.par_chunks(chunk_len).zip(offsets.into_par_iter()).for_each(|(c, mut off)| {
        let dst = &dst;
        for x in c {
            let b = bucket(x);
            // SAFETY: every (chunk, bucket) pair owns its own range of the `n` reserved elements
            unsafe { dst.0.add(off[b]).write(*x) };
            off[b] += 1;
        }
    });
    // SAFETY: the ranges above cover all `n` elements
    unsafe { out.set_len(n) };
    let mut ranges: Vec<&mut [T]> = Vec::with_capacity(BUCKETS);
    let mut rest = out.as_mut_slice();
    for b in 0..BUCKETS {
        let (head, tail) = rest.split_at_mut(starts[b + 1] - starts[b]);
        ranges.push(head);
        rest = tail;
    }
    ranges.into_par_iter().for_each(|r| {
        if r.len() > 1 << 20 {
            r.par_sort_unstable();
        } else {
            r.sort_unstable();
        }
    });
    *v = out;
}

/// A feature's place in Planetiler's order within a tile (layer, sort key, then id in msgpack byte order), with its
/// index in the partition's features as the last 32 bits: layer 8 bits, sort key 22 bits, msgpack order 64 bits.
#[inline]
fn tile_order(f: &FeatureMeta, index: u32) -> u128 {
    let sort_bits = ((f.sort_key as i64 + (1 << 21)) & ((1 << 22) - 1)) as u128;
    ((f.layer as u128) << 118) | (sort_bits << 96) | ((msgpack_long_order(f.id as i64) as u128) << 32) | index as u128
}

/// Orders one tile's records (sorted by feature index) like Planetiler orders features in a tile, as
/// `(tile_order, geometry ref)`. A tile holds few features next to a partition, and those of a row group lie
/// together in `features`, so ordering each tile while encoding it is cheaper than ranking every feature first.
fn order_tile(features: &[FeatureMeta], recs: &[(u64, u64)], out: &mut Vec<(u128, u64)>) {
    out.clear();
    out.extend(recs.iter().map(|&(key, geom_ref)| {
        let index = key as u32;
        (tile_order(&features[index as usize], index), geom_ref)
    }));
    if out.len() > 1 {
        out.sort_unstable();
    }
}

enum TileOut {
    New(u64, u128, Vec<u8>),
    Dup(u64, u128),
}

struct EncodeCtx<'a> {
    layers: &'a [&'a str],
    /// the partition's features, which the records and `tile_order` refer to by index
    features: &'a [FeatureMeta],
    /// first global row of each task's row group
    task_bases: &'a [u64],
    key_names: &'a [String],
    attr_arenas: &'a [Vec<u8>],
    geom_arenas: &'a [Vec<u8>],
    fill: &'a [u8],
    format: TileFormat,
    mlt: mlt_core::encoder::EncoderConfig,
    compression: Compression,
}

impl<'a> EncodeCtx<'a> {
    #[inline]
    fn geometry(&self, geom_ref: u64) -> (u8, &'a [u8]) {
        let arena = &self.geom_arenas[(geom_ref >> 40) as usize];
        let off = (geom_ref & ((1 << 40) - 1)) as usize;
        let t = arena[off];
        let mut p = off + 1;
        let mut len = 0usize;
        let mut s = 0;
        loop {
            let b = arena[p];
            p += 1;
            len |= ((b & 0x7f) as usize) << s;
            if b < 0x80 {
                break;
            }
            s += 7;
        }
        (t, &arena[p..p + len])
    }

    /// The feature's attribute block at zoom `z`.
    #[inline]
    fn attrs(&self, f: &FeatureMeta, z: u8) -> &'a [u8] {
        let (start, end) = (f.attrs_off as usize, (f.attrs_off + f.attrs_len) as usize);
        let split = start + f.low_len as usize;
        let block = if z >= f.attr_minzoom { split..end } else { start..split };
        &self.attr_arenas[f.task as usize][block]
    }

    /// Identifies a tile's content: the same features with the same geometry and attribute block encode to the same
    /// bytes. `recs` is the tile's records at zoom `z` from [`order_tile`].
    fn signature(&self, recs: &[(u128, u64)], z: u8) -> u128 {
        let mut h = Xxh3::new();
        for &(order, geom_ref) in recs {
            let f = &self.features[order as u32 as usize];
            h.update(&(self.task_bases[f.task as usize] + f.row as u64).to_le_bytes());
            h.update(&[(z >= f.attr_minzoom) as u8]);
            match geom_ref {
                FILL_REF => h.update(&[0xff]),
                EMPTY_REF => h.update(&[0xfe]),
                g => {
                    let (t, b) = self.geometry(g);
                    h.update(&[t]);
                    h.update(&(b.len() as u32).to_le_bytes());
                    h.update(b);
                }
            }
        }
        h.digest128()
    }

    /// Encodes one tile at zoom `z` from its records in [`order_tile`]'s order: layers in name order, features in
    /// Planetiler's order.
    fn encode_tile(&self, recs: &[(u128, u64)], z: u8, layer: &mut LayerBuilder<'a>, out: &mut Vec<u8>) {
        out.clear();
        let mut current: Option<u8> = None;
        for &(order, geom_ref) in recs {
            let f = &self.features[order as u32 as usize];
            if current != Some(f.layer) {
                if let Some(l) = current {
                    if layer.num_features > 0 {
                        layer.finish(self.layers[l as usize], self.key_names, out);
                    }
                }
                layer.clear();
                current = Some(f.layer);
            }
            let (t, geom) = match geom_ref {
                FILL_REF => (GeomType::Polygon as u8, self.fill),
                EMPTY_REF => continue,
                g => self.geometry(g),
            };
            layer.add_feature(f.id, AttrIter::new(self.attrs(f, z)), t, geom);
        }
        if let Some(l) = current {
            if layer.num_features > 0 {
                layer.finish(self.layers[l as usize], self.key_names, out);
            }
        }
    }
}

/// Encodes, compresses and appends the tiles of one partition (records sorted by tile) in parallel.
/// Workers claim chunks in order from a counter; a writer thread appends results in chunk order. Workers may run
/// at most WINDOW chunks ahead of the writer to bound buffered output.
fn encode_partition<'a>(
    ctx: &EncodeCtx<'a>,
    recs: &[(u64, u64)],
    writer: &mut Writer,
    written: &DashMap<u128, (u64, u32), BuildHasherDefault<FxHasher>>,
    layer_zooms: &Mutex<Vec<(u8, u8)>>,
) -> Result<u64> {
    const WINDOW: usize = 256;
    let nlayers = ctx.layers.len();
    // chunk boundaries aligned to tiles
    let mut bounds = vec![0usize];
    let target = 1 << 13;
    let mut i = target;
    while i < recs.len() {
        let tile = recs[i].0 >> 32;
        while i < recs.len() && recs[i].0 >> 32 == tile {
            i += 1;
        }
        if i < recs.len() {
            bounds.push(i);
        }
        i += target;
    }
    bounds.push(recs.len());
    let chunks: Vec<(usize, usize)> = bounds.windows(2).map(|w| (w[0], w[1])).collect();
    let next_chunk = std::sync::atomic::AtomicUsize::new(0);
    let progress = (Mutex::new(0usize), std::sync::Condvar::new());
    let (tx, rx) = std::sync::mpsc::channel::<(usize, Vec<TileOut>, u64)>();
    type Scratch<'a> = (LayerBuilder<'a>, Vec<u8>, Vec<(u128, u64)>);
    let encode_chunk = |scratch: &mut Scratch<'a>, s: usize, e: usize| -> (Vec<TileOut>, u64) {
        let (layer, buf, ordered) = scratch;
        let mut out = Vec::new();
        let mut local: FxHashMap<u128, ()> = FxHashMap::default();
        let mut lz = vec![(u8::MAX, 0u8); nlayers];
        let mut raw = 0u64;
        let mut j = s;
        while j < e {
            let tile = recs[j].0 >> 32;
            let mut k = j;
            while k < e && recs[k].0 >> 32 == tile {
                k += 1;
            }
            order_tile(ctx.features, &recs[j..k], ordered);
            let tile_recs = ordered.as_slice();
            let (z, _, _) = tile_id_to_zxy(tile);
            for &(order, geom_ref) in tile_recs {
                if geom_ref != EMPTY_REF {
                    // the layer is the order's first 8 bits
                    let l = (order >> 118) as usize;
                    lz[l].0 = lz[l].0.min(z);
                    lz[l].1 = lz[l].1.max(z);
                }
            }
            let sig = ctx.signature(tile_recs, z);
            if local.contains_key(&sig) || written.contains_key(&sig) {
                out.push(TileOut::Dup(tile, sig));
            } else {
                ctx.encode_tile(tile_recs, z, layer, buf);
                if ctx.format == TileFormat::Mlt {
                    *buf = crate::mlt::from_mvt(buf, ctx.mlt)
                        .unwrap_or_else(|e| panic!("converting tile {:?} to MLT: {e}", tile_id_to_zxy(tile)));
                }
                raw += buf.len() as u64;
                out.push(TileOut::New(tile, sig, compress(buf, ctx.compression)));
                local.insert(sig, ());
            }
            j = k;
        }
        let mut g = layer_zooms.lock().unwrap();
        for l in 0..nlayers {
            g[l].0 = g[l].0.min(lz[l].0);
            g[l].1 = g[l].1.max(lz[l].1);
        }
        (out, raw)
    };
    std::thread::scope(|scope| -> Result<u64> {
        let progress = &progress;
        let handle = scope.spawn(move || -> Result<u64> {
            let result = (|| -> Result<u64> {
                let mut raw_bytes = 0u64;
                let mut pending: std::collections::BTreeMap<usize, (Vec<TileOut>, u64)> = Default::default();
                let mut want = 0usize;
                for (i, out, raw) in rx {
                    pending.insert(i, (out, raw));
                    while let Some((out, raw)) = pending.remove(&want) {
                        raw_bytes += raw;
                        for t in out {
                            match t {
                                TileOut::New(tile, sig, bytes) => {
                                    let existing = written.get(&sig).map(|e| *e);
                                    if let Some((off, len)) = existing {
                                        writer.write_dup(tile, off, len)?;
                                    } else {
                                        let off = writer.write_new(tile, &bytes)?;
                                        written.insert(sig, (off, bytes.len() as u32));
                                    }
                                }
                                TileOut::Dup(tile, sig) => {
                                    let (off, len) = *written.get(&sig).context("missing deduplicated tile")?;
                                    writer.write_dup(tile, off, len)?;
                                }
                            }
                        }
                        want += 1;
                        *progress.0.lock().unwrap() = want;
                        progress.1.notify_all();
                    }
                }
                Ok(raw_bytes)
            })();
            // release encoders waiting on the window, so a write error ends the build instead of hanging it
            *progress.0.lock().unwrap() = usize::MAX;
            progress.1.notify_all();
            result
        });
        rayon::scope(|rs| {
            for _ in 0..rayon::current_num_threads() {
                let tx = tx.clone();
                let next_chunk = &next_chunk;
                let encode_chunk = &encode_chunk;
                let chunks = &chunks;
                rs.spawn(move |_| {
                    let mut scratch: Scratch<'a> = (LayerBuilder::default(), Vec::with_capacity(1 << 20), Vec::new());
                    loop {
                        let i = next_chunk.fetch_add(1, Ordering::Relaxed);
                        if i >= chunks.len() {
                            break;
                        }
                        {
                            let mut done = progress.0.lock().unwrap();
                            while i >= done.saturating_add(WINDOW) {
                                done = progress.1.wait(done).unwrap();
                            }
                        }
                        let (s, e) = chunks[i];
                        let (out, raw) = encode_chunk(&mut scratch, s, e);
                        if tx.send((i, out, raw)).is_err() {
                            break;
                        }
                    }
                });
            }
        });
        drop(tx);
        handle.join().map_err(|_| anyhow::anyhow!("writer thread panicked"))?
    })
}

pub fn build(opts: &BuildOptions) -> Result<()> {
    let t0 = Instant::now();
    let mut last = Instant::now();
    let mut phase = |name: &str| {
        if !opts.verbose {
            return;
        }
        let (cur, peak) = memory_footprint();
        eprintln!(
            "  [{:>6.1}s] {name} ({:.1}s) mem {:.1} GB, peak {:.1} GB",
            t0.elapsed().as_secs_f64(),
            last.elapsed().as_secs_f64(),
            cur as f64 / 1e9,
            peak as f64 / 1e9
        );
        last = Instant::now();
    };
    let theme = opts.theme;
    let mut files = match &opts.input {
        Input::Local(dir) => discover(dir, theme.name())?,
        Input::Release { id, cache } => crate::remote::fetch(theme, id, &opts.bounds, cache)?,
    };
    phase("input");
    for f in &mut files {
        f.row_groups = crate::bounds::select_row_groups(f.meta.metadata(), &opts.bounds);
    }
    let mut tasks = Vec::new();
    let mut base: u64 = 0;
    let (mut attr_columns, mut geom_columns) = (0u64, 0u64);
    for (fi, f) in files.iter().enumerate() {
        for &rg in &f.row_groups {
            let meta = f.meta.metadata().row_group(rg);
            let (mut a, mut g) = (0u64, 0u64);
            for c in meta.columns() {
                match c.column_path().parts()[0].as_str() {
                    "geometry" => g += c.uncompressed_size().max(0) as u64,
                    "bbox" => {}
                    _ => a += c.uncompressed_size().max(0) as u64,
                }
            }
            attr_columns += a;
            geom_columns += g;
            tasks.push(Task {
                file: fi,
                row_group: rg,
                base,
                bbox: row_group_bbox(meta),
                attr_weight: (a as f64 * theme.attr_factor()) as u64,
                row_weight: (g as f64 * GEOM_FACTOR + meta.num_rows() as f64 * ROW_BYTES) as u64,
                read_weight: meta.total_byte_size().max(0) as u64 * READ_FACTOR,
            });
            base += meta.num_rows() as u64;
        }
    }
    // archive bytes per byte of compressed input in full builds (less when --bbox cuts row groups)
    let ratio = match theme {
        Theme::Addresses => 1.13,
        Theme::Base => 0.94,
        Theme::Buildings => 0.62,
        Theme::Divisions => 3.5,
        Theme::Places => 1.65,
        Theme::Transportation => 1.32,
    };
    let input_bytes: u64 =
        tasks.iter().map(|t| files[t.file].meta.metadata().row_group(t.row_group).compressed_size() as u64).sum();
    if let Some(free) = crate::remote::free_space(&opts.output) {
        let expected = input_bytes as f64 * ratio;
        if expected > free as f64 {
            eprintln!(
                "warning: the archive may need up to {:.1} GB, but only {:.1} GB is free where it is written",
                expected / 1e9,
                free as f64 / 1e9
            );
        }
    }
    let limit = opts.memory.unwrap_or_else(memory_limit);
    let estimate: u64 = tasks
        .iter()
        .map(|t| {
            let (a, r) = (t.attr_weight as f64, t.row_weight as f64);
            theme.memory_by_zoom().iter().map(|&(_, sa, sr)| a * sa + r * sr).sum::<f64>() as u64
        })
        .sum();
    let partitions =
        opts.partitions.unwrap_or_else(|| (estimate as f64 / (limit as f64 * MEMORY_SHARE)).ceil().max(1.0) as usize);
    let mut plan = Plan::new(theme, &tasks, partitions);
    let parts = plan.parts();
    let reads: usize = plan.reach.iter().map(Vec::len).sum();
    eprintln!(
        "input: {} files, {} row groups, {} rows; ~{:.1} GB of features for {:.1} GB of memory: {} partition{}, {:.2} reads per row group",
        files.len(),
        tasks.len(),
        base,
        estimate as f64 / 1e9,
        limit as f64 / 1e9,
        parts,
        if parts == 1 { "" } else { "s" },
        reads as f64 / tasks.len().max(1) as f64
    );

    let keys = KeyTable::default();
    let proj = Projection::default();
    let layers = theme.layers();
    let mut fill = Vec::new();
    for c in fill_commands() {
        put_varint(&mut fill, c as u64);
    }
    // written next to the output and renamed when complete, so a failed build leaves no partial archive
    let mut part = opts.output.clone().into_os_string();
    part.push(".part");
    let part = PathBuf::from(part);
    crate::cleanup::register(&part);
    let mut writer = Writer::create(&part)?;
    // content signature -> (offset, length) of tiles already written; read by encoders to skip duplicates
    let written: DashMap<u128, (u64, u32), BuildHasherDefault<FxHasher>> = DashMap::default();
    let layer_zooms = Mutex::new(vec![(u8::MAX, 0u8); layers.len()]);
    // per layer and key: bit 0 = string, 1 = number, 2 = boolean
    let mut type_bits: Vec<Vec<u8>> = vec![Vec::new(); layers.len()];
    let mut stats = RenderStats::default();
    let (mut num_features, mut num_recs, mut attr_bytes, mut geom_bytes, mut raw_bytes) = (0usize, 0usize, 0, 0, 0);
    let (mut t_render, mut t_sort, mut t_encode) = (0.0, 0.0, 0.0);
    let mut render_threads = rayon::current_num_threads();
    // after a partition is given up: the memory the process should be back at before the next try starts
    let mut settle = None;
    let mut p = 0;
    while p < plan.parts() {
        let parts = plan.parts();
        let ts = Instant::now();
        let range = |ti: usize| Range {
            lo: plan.bounds[p],
            hi: plan.bounds[p + 1],
            bounds: &plan.bounds,
            reach: &plan.reach[ti],
        };
        let ptasks: Vec<usize> = plan.reads(p).collect();
        // ---- read, profile and render, stopping early when memory runs short ----
        let before = release_free_memory(settle.take());
        let abort = AtomicBool::new(false);
        // threads reading row groups at once, as many as the memory for reading allows
        let max_read = ptasks.iter().map(|&ti| tasks[ti].read_weight).max().unwrap_or(0).max(1);
        let threads = render_threads.min(((limit as f64 * READ_SHARE) as u64 / max_read).max(1) as usize);
        let pool = if threads < rayon::current_num_threads() {
            Some(rayon::ThreadPoolBuilder::new().num_threads(threads).build()?)
        } else {
            None
        };
        // bytes and features of the finished row groups' results
        let (held, held_features, held_recs) = (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
        let progress = Progress::new(
            format!("partition {}/{parts}: rendering row groups", p + 1),
            ptasks.len() as u64,
            Unit::Count,
        );
        let render = || {
            // one row group per job: rayon otherwise leaves a thread dozens of them to work through in turn, and
            // those behind a slow one wait for it while other threads have nothing left to do
            ptasks
                .par_iter()
                .with_max_len(1)
                .enumerate()
                .map(|(i, &ti)| {
                    let t = &tasks[ti];
                    if abort.load(Ordering::Relaxed) {
                        return Err(Aborted.into());
                    }
                    let tt = Instant::now();
                    // features outside the row group's bbox statistics could reach partitions the plan missed
                    let bounds_check = t
                        .bbox
                        .filter(|_| parts > 1)
                        .map(|b| [proj.world_x(b[0]), proj.world_y(b[3]), proj.world_x(b[2]), proj.world_y(b[1])]);
                    let r =
                        process_task(theme, t, i, &files, &keys, &proj, &opts.bounds, range(ti), bounds_check, &abort);
                    if std::env::var_os("OVERTURE_TILES_TRACE").is_some() {
                        eprintln!(
                            "TRACE task {ti} {} rg {} start {:.1}s took {:.2}s",
                            files[t.file].layer,
                            t.row_group,
                            (tt - t0).as_secs_f64(),
                            tt.elapsed().as_secs_f64()
                        );
                    }
                    if let Ok(r) = &r {
                        held.fetch_add(r.bytes(), Ordering::Relaxed);
                        held_features.fetch_add(r.features.len() as u64, Ordering::Relaxed);
                        held_recs.fetch_add(r.recs.len() as u64, Ordering::Relaxed);
                        progress.add(1);
                    }
                    r
                })
                .collect::<Result<Vec<TaskResult>>>()
        };
        let watching = AtomicBool::new(true);
        let rendered = std::thread::scope(|scope| {
            scope.spawn(|| watch_memory(&watching, &abort, (limit as f64 * RENDER_LIMIT) as u64));
            let r = match &pool {
                Some(pool) => pool.install(render),
                None => render(),
            };
            watching.store(false, Ordering::Relaxed);
            r
        });
        drop(pool);
        progress.finish();
        let aborted = match &rendered {
            Err(e) if e.is::<Aborted>() => true,
            Err(_) => return rendered.map(|_| ()),
            Ok(_) => false,
        };
        // the memory the whole partition needs once rendered, merged and sorted, against what is left
        let share_done = (progress.done() as f64 / ptasks.len().max(1) as f64).max(0.01);
        let merge = (held_features.into_inner() * MERGE_BYTES + held_recs.into_inner() * RECORD_BYTES) as f64;
        let mut need = (held.into_inner() as f64 + merge) / share_done;
        let room = (limit as f64 * MERGE_LIMIT - before as f64).max(0.0);
        if !aborted && need <= room {
            // the results' sizes leave out what the allocator adds, so go by the process's memory as well: as it
            // is, and if that is too much, once the memory that rendering freed is returned
            let grown = |now: u64| now.saturating_sub(before) as f64 + merge;
            if grown(memory_footprint().0) > room {
                need = need.max(grown(release_free_memory(None)));
            }
        }
        if aborted || need > room {
            drop(rendered);
            settle = Some(before + limit / 20);
            let what = if need > room {
                // too much data: split the partition
                let k = (need / (room * 0.8).max(1.0)).ceil().clamp(2.0, 64.0) as usize;
                if room < limit as f64 * 0.05 || !plan.split(theme, &tasks, p, k) {
                    bail!(
                        "not enough memory: {:.1} GB of the {:.1} GB limit is in use and partition {}/{parts} cannot \
                         be split further; use a machine with more memory or a smaller --bbox, or raise --memory if \
                         more is free",
                        before as f64 / 1e9,
                        limit as f64 / 1e9,
                        p + 1
                    );
                }
                format!("split it into {} ({} partitions now)", plan.parts() + 1 - parts, plan.parts())
            } else {
                // reading many row groups at once took the memory: use fewer threads
                if threads == 1 {
                    bail!(
                        "not enough memory: rendering on one thread still exceeds the {:.1} GB limit; use a machine \
                         with more memory, or raise --memory if more is free",
                        limit as f64 / 1e9
                    );
                }
                render_threads = threads / 2;
                format!("rendering on {render_threads} threads instead of {threads}")
            };
            eprintln!(
                "  partition {}/{parts} would exceed the {:.1} GB memory limit ({:.1} GB in use before it); {what}",
                p + 1,
                limit as f64 / 1e9,
                before as f64 / 1e9,
            );
            continue;
        }
        let mut results = rendered?;
        t_render += ts.elapsed().as_secs_f64();
        phase(&format!("partition {}/{parts}: read + profile + render", p + 1));

        for (i, r) in results.iter().enumerate() {
            if let Some(tile) = r.stray {
                let t = &tasks[ptasks[i]];
                let what = if tile == OUTSIDE_BBOX {
                    "a feature outside its bbox statistics".to_string()
                } else {
                    format!("tile {:?} in a partition the plan missed", tile_id_to_zxy(tile))
                };
                bail!(
                    "row group {} of {} has {what}; rerun with --partitions 1",
                    t.row_group,
                    files[t.file].path.display()
                );
            }
        }
        // ---- merge task results: concatenate features and records in parallel, renumbering features ----
        let ts = Instant::now();
        let (features, mut recs) = merge_results(&mut results);
        let mut attr_arenas: Vec<Vec<u8>> = Vec::with_capacity(results.len());
        let mut geom_arenas: Vec<Vec<u8>> = Vec::with_capacity(results.len());
        for r in results {
            attr_arenas.push(r.attrs);
            geom_arenas.push(r.geoms);
            stats.add(&r.stats);
            for (l, bits) in r.types.into_iter().enumerate() {
                if type_bits[l].len() < bits.len() {
                    type_bits[l].resize(bits.len(), 0);
                }
                for (k, b) in bits.into_iter().enumerate() {
                    type_bits[l][k] |= b;
                }
            }
        }
        let pattr: usize = attr_arenas.iter().map(|a| a.len()).sum();
        let pgeom: usize = geom_arenas.iter().map(|a| a.len()).sum();
        if opts.verbose {
            eprintln!(
                "  {} row groups, {} features ({:.1} MB attributes), {} tile features ({:.1} MB records, {:.1} MB geometry)",
                ptasks.len(),
                features.len(),
                pattr as f64 / 1e6,
                recs.len(),
                recs.len() as f64 * 16.0 / 1e6,
                pgeom as f64 / 1e6
            );
        }
        num_features += features.len();
        num_recs += recs.len();
        attr_bytes += pattr;
        geom_bytes += pgeom;
        phase(&format!("partition {}/{parts}: merge", p + 1));

        // ---- sort records by tile; each tile's features are put in Planetiler's order as it is encoded ----
        // Sorting takes a second copy of the records while the copies that merging freed are still the process's
        // for a moment: when the two don't fit together, wait until the freed ones are returned. Likewise for
        // what the sort frees, before encoding.
        let tight = |more: u64| memory_footprint().0 + more > (limit as f64 * MERGE_LIMIT) as u64;
        if tight(recs.len() as u64 * RECORD_BYTES) {
            release_free_memory(None);
        }
        par_sort(&mut recs);
        if tight(0) {
            release_free_memory(None);
        }
        t_sort += ts.elapsed().as_secs_f64();
        phase(&format!("partition {}/{parts}: sort", p + 1));

        // ---- encode, compress, write ----
        let ts = Instant::now();
        let key_names = keys.names();
        let task_bases: Vec<u64> = ptasks.iter().map(|&ti| tasks[ti].base).collect();
        let ctx = EncodeCtx {
            layers,
            features: &features,
            task_bases: &task_bases,
            key_names: &key_names,
            attr_arenas: &attr_arenas,
            geom_arenas: &geom_arenas,
            fill: &fill,
            format: opts.format,
            mlt: crate::mlt::config(),
            compression: opts.compression,
        };
        raw_bytes += encode_partition(&ctx, &recs, &mut writer, &written, &layer_zooms)?;
        t_encode += ts.elapsed().as_secs_f64();
        phase(&format!("partition {}/{parts}: encode + compress + write", p + 1));
        p += 1;
    }
    if opts.verbose {
        eprintln!(
            "rendered {} features into {} tile features in {:.1}s, sorted in {:.1}s, encoded in {:.1}s; {:.1} GB attributes ({:.2}x the uncompressed columns), {:.1} GB geometry ({:.2}x)",
            num_features,
            num_recs,
            t_render,
            t_sort,
            t_encode,
            attr_bytes as f64 / 1e9,
            attr_bytes as f64 / attr_columns.max(1) as f64,
            geom_bytes as f64 / 1e9,
            geom_bytes as f64 / geom_columns.max(1) as f64
        );
        eprintln!("  {stats:?}");
    }

    // ---- metadata ----
    let key_names = keys.into_vec();
    let layer_zooms = layer_zooms.into_inner().unwrap();
    let fields: Vec<std::collections::BTreeMap<String, &'static str>> = type_bits
        .iter()
        .map(|bits| {
            bits.iter()
                .enumerate()
                .filter(|(_, b)| **b != 0)
                .map(|(k, b)| {
                    let t = match b {
                        2 => "Number",
                        4 => "Boolean",
                        _ => "String",
                    };
                    (key_names[k].clone(), t)
                })
                .collect()
        })
        .collect();
    let metadata = metadata_json(theme, &fields, &layer_zooms, &opts.tiles_version);
    let (bounds, center, center_zoom) = opts.bounds.header();
    let header = HeaderInfo {
        tile_type: opts.format.tile_type(),
        tile_compression: if opts.compression == Compression::None { 1 } else { 2 },
        min_zoom: 0,
        max_zoom: theme.maxzoom(),
        bounds,
        center,
        center_zoom,
    };
    phase("metadata");
    let (addressed, entries, contents) = writer.finish(metadata.as_bytes(), &header)?;
    std::fs::rename(&part, &opts.output).with_context(|| format!("renaming {} to the output", part.display()))?;
    crate::cleanup::release(&part);
    phase("directories + header");
    let size = std::fs::metadata(&opts.output)?.len();
    eprintln!(
        "wrote {} ({:.1} MB): {} addressed tiles, {} entries, {} unique, {:.1} GB uncompressed {}",
        opts.output.display(),
        size as f64 / 1e6,
        addressed,
        entries,
        contents,
        raw_bytes as f64 / 1e9,
        if opts.format == TileFormat::Mlt { "MLT" } else { "MVT" },
    );
    eprintln!("total {:.1}s", t0.elapsed().as_secs_f64());
    let _ = EXTENT;
    Ok(())
}

fn metadata_json(
    theme: Theme,
    fields: &[std::collections::BTreeMap<String, &'static str>],
    zooms: &[(u8, u8)],
    tiles_version: &str,
) -> String {
    use crate::json::write_json_string as js;
    let mut s = String::from("{\"vector_layers\":[");
    let mut first = true;
    for (i, name) in theme.layers().iter().enumerate() {
        if zooms[i].0 == u8::MAX {
            continue;
        }
        if !first {
            s.push(',');
        }
        first = false;
        s.push_str("{\"id\":");
        js(name, &mut s);
        s.push_str(",\"fields\":{");
        for (j, (k, t)) in fields[i].iter().enumerate() {
            if j > 0 {
                s.push(',');
            }
            js(k, &mut s);
            s.push(':');
            js(t, &mut s);
        }
        s.push_str(&format!("}},\"minzoom\":{},\"maxzoom\":{}}}", zooms[i].0, zooms[i].1));
    }
    s.push_str("],");
    let attribution = "<a href=\"https://www.openstreetmap.org/copyright\" target=\"_blank\">&copy; OpenStreetMap</a> <a href=\"https://docs.overturemaps.org/attribution\" target=\"_blank\">&copy; Overture Maps Foundation</a>";
    let pairs = [
        ("attribution", attribution.to_string()),
        ("description", format!("tiles.version={tiles_version}")),
        ("generator", "overture-tiles".to_string()),
        ("generator:version", env!("CARGO_PKG_VERSION").to_string()),
        ("name", format!("Overture {}", theme.name())),
        ("type", "overlay".to_string()),
    ];
    for (i, (k, v)) in pairs.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        js(k, &mut s);
        s.push(':');
        js(v, &mut s);
    }
    s.push('}');
    s
}

/// Debugging aid for Divisions polygons: writes the polygon that `snapAndFixPolygon` receives for one feature
/// (by vector tile id) in tile `z/x/y` to `<out>.wkb`, our repaired result to `<out>.ours.wkb`, plus the input
/// geometry and GEOS's `buffer(0)` of the piece.
pub fn debug_piece(data: &Path, theme: Theme, vt_id: u64, z: u8, x: i32, y: i32, out: &Path) -> Result<()> {
    let proj = Projection::default();
    for file in discover(data, theme.name())? {
        let f = std::fs::File::open(&file.path)?;
        let mask = ProjectionMask::columns(file.meta.metadata().file_metadata().schema_descr(), ["id", "geometry"]);
        let reader =
            ParquetRecordBatchReaderBuilder::new_with_metadata(f, file.meta.clone()).with_projection(mask).build()?;
        for batch in reader {
            let batch = batch?;
            let ids = Node::build(batch.column_by_name("id").context("missing id column")?.as_ref())?;
            let geoms = batch.column_by_name("geometry").context("missing geometry column")?;
            for row in 0..batch.num_rows() {
                let Some(id) = ids.str_value(row) else { continue };
                if (fnv1a64(id.as_bytes()) as i64).wrapping_mul(10) as u64 != vt_id {
                    continue;
                }
                let wkb = match geoms.data_type() {
                    DataType::LargeBinary => geoms.as_binary::<i64>().value(row),
                    DataType::BinaryView => geoms.as_binary_view().value(row),
                    _ => geoms.as_binary::<i32>().value(row),
                };
                let mut geom = parse_wkb(wkb)?;
                std::fs::write(out.with_extension("input.wkb"), wkb)?;
                proj.project(&mut geom);
                if let JGeom::MultiPolygon(p) = &mut geom {
                    sort_polygons_by_area_descending(p);
                }
                let piece = render::debug_tile_piece(&geom, z, x, y).context("feature has no piece in that tile")?;
                let mut buf = Vec::new();
                crate::geom::to_wkb(&piece, &mut buf);
                std::fs::write(out.with_extension("wkb"), &buf)?;
                if let Ok(b) = crate::geom::geos::buffer(&piece, 0.0) {
                    buf.clear();
                    crate::geom::to_wkb(&b, &mut buf);
                    std::fs::write(out.with_extension("geos-buffer0.wkb"), &buf)?;
                }
                let mut stats = crate::geom::snap::SnapStats::default();
                let fixed = crate::geom::snap::snap_and_fix_polygon(piece, &mut stats);
                eprintln!("feature {id} in {}: {stats:?}", file.path.display());
                if let Ok(g) = fixed {
                    buf.clear();
                    crate::geom::to_wkb(&g, &mut buf);
                    std::fs::write(out.with_extension("ours.wkb"), &buf)?;
                }
                return Ok(());
            }
        }
    }
    bail!("feature {vt_id} not found")
}

/// Current and peak physical memory footprint of this process in bytes (macOS); RSS elsewhere.
#[cfg(target_os = "macos")]
pub fn memory_footprint() -> (u64, u64) {
    unsafe {
        let mut info: libc::rusage_info_v4 = std::mem::zeroed();
        let r = libc::proc_pid_rusage(
            std::process::id() as i32,
            libc::RUSAGE_INFO_V4,
            &mut info as *mut _ as *mut libc::rusage_info_t,
        );
        if r == 0 { (info.ri_phys_footprint, info.ri_lifetime_max_phys_footprint) } else { (0, 0) }
    }
}

#[cfg(not(target_os = "macos"))]
pub fn memory_footprint() -> (u64, u64) {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let kb = |key: &str| -> u64 {
        status
            .lines()
            .find(|l| l.starts_with(key))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0)
            * 1024
    };
    (kb("VmRSS:"), kb("VmHWM:"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attrs::{AttrValue, push_attr};
    use crate::geom::tiled::Extents;

    fn lcg(s: &mut u64) -> u64 {
        *s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        *s >> 33
    }

    #[test]
    fn hilbert_children_are_consecutive() {
        let mut s = 7;
        for z in 0..14u8 {
            for _ in 0..200 {
                let n = 1u64 << z;
                let (x, y) = (lcg(&mut s) % n, lcg(&mut s) % n);
                let d = zxy_to_tile_id(z, x as u32, y as u32) - zoom_base(z);
                let mut kids: Vec<u64> = (0..4)
                    .map(|c| {
                        zxy_to_tile_id(z + 1, (2 * x + (c & 1)) as u32, (2 * y + (c >> 1)) as u32) - zoom_base(z + 1)
                    })
                    .collect();
                kids.sort();
                assert_eq!(kids, vec![4 * d, 4 * d + 1, 4 * d + 2, 4 * d + 3], "z{z} {x} {y}");
            }
        }
    }

    #[test]
    fn split_keeps_the_plan_consistent() {
        let theme = Theme::Divisions;
        let mut s = 5;
        let tasks: Vec<Task> = (0..300)
            .map(|i| {
                let lon0 = (lcg(&mut s) % 3500) as f64 / 10.0 - 180.0;
                let lat0 = (lcg(&mut s) % 1600) as f64 / 10.0 - 80.0;
                let w = (lcg(&mut s) % 100) as f64 / 10.0;
                Task {
                    file: 0,
                    row_group: i,
                    base: 0,
                    // a few row groups without statistics, which every partition reads
                    bbox: (i % 50 != 0).then_some([lon0, lat0, lon0 + w, lat0 + w]),
                    attr_weight: 1000 + lcg(&mut s) % 1_000_000,
                    row_weight: 1000 + lcg(&mut s) % 1_000_000,
                    read_weight: 0,
                }
            })
            .collect();
        let mut plan = Plan::new(theme, &tasks, 6);
        for (p, k) in [(0, 3), (2, 4), (5, 2), (0, 64)] {
            let p = p.min(plan.parts() - 1);
            let before = (plan.bounds[p], plan.bounds[p + 1], plan.parts());
            assert!(plan.split(theme, &tasks, p, k));
            // the range is cut in place, into at most k parts
            assert_eq!((plan.bounds[p], plan.bounds[p + plan.parts() - before.2 + 1]), (before.0, before.1));
            assert!(plan.parts() > before.2 && plan.parts() < before.2 + k);
            assert!(plan.bounds.windows(2).all(|w| w[0] < w[1]));
            // every task reads exactly the partitions it can reach
            for (i, t) in tasks.iter().enumerate() {
                let want: Vec<u32> = (0..plan.parts())
                    .filter(|&q| {
                        t.bbox.is_none_or(|b| {
                            bbox_touches(&b, theme.minzoom(), theme.maxzoom(), plan.bounds[q], plan.bounds[q + 1])
                        })
                    })
                    .map(|q| q as u32)
                    .collect();
                assert_eq!(plan.reach[i], want, "task {i} after splitting partition {p}");
            }
        }
        // a range of one tile can't be split
        let mut one = Plan { bounds: vec![0, 1, u64::MAX], reach: vec![vec![0, 1]; tasks.len()] };
        assert!(!one.split(theme, &tasks, 0, 4));
    }

    #[test]
    fn bbox_touches_matches_brute_force() {
        let mut s = 11;
        for _ in 0..3000 {
            let (zmin, zmax) = ((lcg(&mut s) % 6) as u8, 6u8);
            let zmin = zmin.min(zmax);
            let lon0 = (lcg(&mut s) % 3600) as f64 / 10.0 - 180.0;
            let lat0 = (lcg(&mut s) % 1700) as f64 / 10.0 - 85.0;
            let bbox = [
                lon0,
                lat0,
                (lon0 + (lcg(&mut s) % 400) as f64 / 10.0).min(180.0),
                (lat0 + (lcg(&mut s) % 300) as f64 / 10.0).min(85.0),
            ];
            let total = zoom_base(zmax + 1);
            let lo = lcg(&mut s) % total;
            let hi = (lo + 1 + lcg(&mut s) % 800).min(total);
            let mut want = false;
            for z in zmin..=zmax {
                for r in bbox_tile_rects(&bbox, z) {
                    for x in r[0]..=r[2] {
                        for y in r[1]..=r[3] {
                            let id = zxy_to_tile_id(z, x as u32, y as u32);
                            want |= id >= lo && id < hi;
                        }
                    }
                }
            }
            assert_eq!(bbox_touches(&bbox, zmin, zmax, lo, hi), want, "{bbox:?} z{zmin}-{zmax} {lo}..{hi}");
        }
    }

    #[test]
    fn rect_within_matches_brute_force() {
        let mut s = 29;
        for _ in 0..3000 {
            let z = (lcg(&mut s) % 7) as u8;
            let n = 1u64 << z;
            let (x0, y0) = (lcg(&mut s) % n, lcg(&mut s) % n);
            let r = [x0, y0, (x0 + lcg(&mut s) % 5).min(n - 1), (y0 + lcg(&mut s) % 5).min(n - 1)];
            let total = zoom_base(z + 1);
            let lo = lcg(&mut s) % total;
            let hi = (lo + 1 + lcg(&mut s) % 300).min(total);
            let mut want = true;
            for x in r[0]..=r[2] {
                for y in r[1]..=r[3] {
                    let id = zxy_to_tile_id(z, x as u32, y as u32);
                    want &= id >= lo && id < hi;
                }
            }
            assert_eq!(rect_within(0, 0, 0, z, &r, lo, hi), want, "z{z} {r:?} {lo}..{hi}");
        }
    }

    #[test]
    fn zoom_reach_answers_for_the_features_inside() {
        // a row group's reach at a zoom must agree with every feature inside its bounds: none in range, or all
        let mut s = 31;
        let (mut none, mut all, mut some) = (0, 0, 0);
        for _ in 0..4000 {
            let (x0, y0) = ((lcg(&mut s) % 9000) as f64 / 10_000.0, (lcg(&mut s) % 9000) as f64 / 10_000.0);
            let (w, h) = ((lcg(&mut s) % 400) as f64 / 10_000.0, (lcg(&mut s) % 400) as f64 / 10_000.0);
            let group = [x0, y0, x0 + w, y0 + h];
            let z = 2 + (lcg(&mut s) % 10) as u8;
            let (base, count) = (zoom_base(z), 1u64 << (2 * z as u64));
            let lo = base + lcg(&mut s) % count;
            let hi = (lo + 1 + lcg(&mut s) % (count / 2 + 1)).min(base + count);
            let range = Range { lo, hi, bounds: &[0, u64::MAX], reach: &[0] };
            let reach = range.zoom_reach(Some(&group))[z as usize];
            for _ in 0..8 {
                let fx = x0 + w * (lcg(&mut s) % 1000) as f64 / 1000.0;
                let fy = y0 + h * (lcg(&mut s) % 1000) as f64 / 1000.0;
                let bb = [fx, fy, (fx + w / 5.0).min(x0 + w), (fy + h / 5.0).min(y0 + h)];
                let (rects, n) = world_tile_rects(bb[0], bb[1], bb[2], bb[3], z);
                let tiles = rects[..n].iter().flat_map(|r| {
                    (r[0]..=r[2]).flat_map(move |x| (r[1]..=r[3]).map(move |y| zxy_to_tile_id(z, x as u32, y as u32)))
                });
                let in_range = tiles.map(|t| t >= lo && t < hi).collect::<Vec<_>>();
                match reach {
                    Reach::None => {
                        none += 1;
                        assert!(!range.reaches(&bb, z) && !in_range.iter().any(|&t| t), "{group:?} {bb:?} z{z}");
                    }
                    Reach::All => {
                        all += 1;
                        assert!(range.reaches(&bb, z) && in_range.iter().all(|&t| t), "{group:?} {bb:?} z{z}");
                    }
                    Reach::Some => some += 1,
                }
            }
        }
        assert!(none > 1000 && all > 1000 && some > 1000, "{none} none, {all} all, {some} some");
    }

    #[test]
    fn wkb_summary_bounds_what_parsing_gives() {
        let mut s = 37;
        let mut seq = |n: usize, closed: bool| -> Seq {
            let mut v: Seq = (0..n)
                .map(|_| [(lcg(&mut s) % 3600) as f64 / 10.0 - 180.0, (lcg(&mut s) % 1700) as f64 / 10.0 - 85.0])
                .collect();
            if closed && n > 0 {
                v.push(v[0]);
            }
            v
        };
        let mut geoms =
            vec![JGeom::Point([1.5, -2.5]), JGeom::MultiPoint(seq(4, false)), JGeom::LineString(seq(7, false))];
        for i in 0..40 {
            // rings of 1 to 3 points and unclosed rings are closed when parsed, so they come out longer
            let ring = seq(1 + i % 9, i % 3 != 0);
            let hole = seq(3 + i % 4, true);
            geoms.push(JGeom::Polygon(vec![ring.clone(), hole.clone()]));
            geoms.push(JGeom::MultiPolygon(vec![vec![ring], vec![seq(5, true), hole]]));
        }
        geoms.push(JGeom::MultiLineString(vec![JGeom::LineString(seq(3, false)), JGeom::LineString(seq(12, false))]));
        geoms.push(JGeom::Collection(vec![JGeom::Point([3.0, 4.0]), JGeom::Polygon(vec![seq(6, true)])]));
        for g in geoms {
            let mut wkb = Vec::new();
            crate::geom::to_wkb(&g, &mut wkb);
            let parsed = parse_wkb(&wkb).unwrap();
            let summary = wkb_summary(&wkb).unwrap();
            assert_eq!(summary.bbox, world_bbox(&parsed), "{g:?}");
            fn longest(g: &JGeom) -> usize {
                match g {
                    JGeom::Point(_) => 1,
                    JGeom::MultiPoint(p) => p.len().min(1),
                    JGeom::LineString(s) | JGeom::LinearRing(s) => s.len(),
                    JGeom::MultiLineString(g) | JGeom::Collection(g) => g.iter().map(longest).max().unwrap_or(0),
                    other => max_ring_len(other),
                }
            }
            let longest = longest(&parsed);
            assert!(summary.max_points >= longest && summary.max_points <= longest + 3, "{g:?}");
        }
        // nothing to bound: empty, not finite, truncated
        let mut wkb = Vec::new();
        crate::geom::to_wkb(&JGeom::LineString(vec![]), &mut wkb);
        assert!(wkb_summary(&wkb).is_none());
        wkb.clear();
        crate::geom::to_wkb(&JGeom::Point([f64::NAN, 1.0]), &mut wkb);
        assert!(wkb_summary(&wkb).is_none());
        wkb.clear();
        crate::geom::to_wkb(&JGeom::LineString(vec![[0.0, 0.0], [1.0, 1.0]]), &mut wkb);
        assert!(wkb_summary(&wkb[..wkb.len() - 1]).is_none());
    }

    #[test]
    fn bbox_margin_wraps_around_the_antimeridian() {
        // a place in Fiji at the east edge also renders into the westmost tile, within the buffer
        let east = [179.995, -16.8, 179.999, -16.7];
        let west_tile = zxy_to_tile_id(14, 0, (lat_to_y(-16.75) * 16384.0) as u32);
        assert!(bbox_touches(&east, 14, 14, west_tile, west_tile + 1));
        let west = [-180.0, 10.0, -179.99, 10.1];
        assert!(bbox_tile_rects(&west, 3).iter().any(|r| r[0] == 7 && r[2] == 7));
        assert_eq!(bbox_tile_rects(&[10.0, 10.0, 11.0, 11.0], 6).len(), 1);
    }

    #[test]
    fn skipped_zooms_render_nothing() {
        // random small and spiky polygons: whenever a zoom is skipped as too small, rendering it emits nothing
        let mut s = 5;
        let (mut skipped, mut rendered_empty) = (0, 0);
        for _ in 0..4000 {
            let (cx, cy) = (0.2 + (lcg(&mut s) % 1000) as f64 / 2000.0, 0.2 + (lcg(&mut s) % 1000) as f64 / 2000.0);
            let r = 1e-7 * (1 + lcg(&mut s) % 400) as f64;
            let n = 3 + (lcg(&mut s) % 12) as usize;
            let mut ring: Seq = (0..n)
                .map(|i| {
                    let a = i as f64 * 2.0 * std::f64::consts::PI * (1 + lcg(&mut s) % 3) as f64 / n as f64;
                    let d = r * (0.2 + (lcg(&mut s) % 100) as f64 / 100.0);
                    [cx + d * a.cos(), cy + d * a.sin()]
                })
                .collect();
            ring.push(ring[0]);
            let geom = JGeom::Polygon(vec![ring]);
            let max_area = max_ring_area(&geom, &world_bbox(&geom));
            for z in 0..=14u8 {
                let min_size = if z == 14 { render::MIN_PIXEL_SIZE_AT_MAX } else { render::MIN_PIXEL_SIZE };
                if !ring_too_small(max_area, z, min_size) {
                    continue;
                }
                skipped += 1;
                let mut emitted = 0;
                let mut st = RenderStats::default();
                render::render_zoom(
                    Kind::Polygon,
                    &geom,
                    None,
                    z,
                    Extents::world(z),
                    min_size,
                    &|_, _, _| true,
                    &mut st,
                    &mut |_, _, _, _| emitted += 1,
                );
                assert_eq!(emitted, 0, "{geom:?} z{z}");
                rendered_empty += 1;
            }
        }
        assert!(skipped > 1000 && skipped == rendered_empty, "{skipped} {rendered_empty}");
    }

    #[test]
    fn skipped_slices_render_nothing_there() {
        // points, lines and polygons, some across the antimeridian: a zoom the slice check skips must emit no tile
        // in the slice's range
        let mut s = 17;
        let (mut skipped, mut kept) = (0, 0);
        for i in 0..1500 {
            let cx = match i % 5 {
                0 => 0.0005 * (lcg(&mut s) % 100) as f64 / 100.0,
                1 => 1.0 - 0.0005 * (lcg(&mut s) % 100) as f64 / 100.0,
                _ => (lcg(&mut s) % 10_000) as f64 / 10_000.0,
            };
            let cy = 0.05 + (lcg(&mut s) % 9000) as f64 / 10_000.0;
            let r = 1e-6 * (1 + lcg(&mut s) % 2000) as f64;
            let ring: Seq = (0..=8)
                .map(|k| {
                    let a = k as f64 / 8.0 * std::f64::consts::TAU;
                    [(cx + r * a.cos()).clamp(0.0, 1.0), cy + r * a.sin()]
                })
                .collect();
            let (kind, geom) = match i % 3 {
                0 => (Kind::Point, JGeom::Point([cx, cy])),
                1 => (Kind::Line, JGeom::LineString(ring[..5].to_vec())),
                _ => (Kind::Polygon, JGeom::Polygon(vec![ring])),
            };
            let bb = world_bbox(&geom);
            for z in [0u8, 3, 7, 10, 12, 13, 14] {
                let (base, count) = (zoom_base(z), 1u64 << (2 * z as u64));
                let lo = base + lcg(&mut s) % count;
                let hi = (lo + 1 + lcg(&mut s) % (count / 4 + 1)).min(base + count);
                let range = Range { lo, hi, bounds: &[0, u64::MAX], reach: &[0] };
                if range.reaches(&bb, z) {
                    kept += 1;
                    continue;
                }
                skipped += 1;
                let mut st = RenderStats::default();
                render::render_zoom(
                    kind,
                    &geom,
                    None,
                    z,
                    Extents::world(z),
                    0.0,
                    &|_, _, _| true,
                    &mut st,
                    &mut |z, x, y, _| {
                        let tile = zxy_to_tile_id(z, x as u32, y as u32);
                        assert!(tile < lo || tile >= hi, "{kind:?} {geom:?} z{z} tile {x} {y} in {lo}..{hi}");
                    },
                );
            }
        }
        assert!(skipped > 5000 && kept > 500, "{skipped} skipped, {kept} kept");
    }

    #[test]
    fn skipping_out_of_range_pieces_changes_nothing_in_range() {
        // polygons and lines over many tiles, some over 512 so pieces render in parallel: keeping only a range's
        // pieces gives the same output in the range, and skips exactly the pieces outside it
        let encode = |r: &Rendered| match r {
            Rendered::Skipped => vec![0xfe],
            Rendered::Fill => vec![0xff],
            Rendered::Geom(t, cmds) => {
                std::iter::once(*t as u32).chain(cmds.iter().copied()).flat_map(u32::to_le_bytes).collect()
            }
        };
        let mut s = 23;
        for i in 0..60 {
            let (cx, cy) = (0.1 + (lcg(&mut s) % 800) as f64 / 1000.0, 0.1 + (lcg(&mut s) % 800) as f64 / 1000.0);
            let r = if i % 10 == 0 { 0.02 } else { 0.0005 * (1 + lcg(&mut s) % 20) as f64 };
            let n = 30 + (lcg(&mut s) % 40) as usize;
            let ring: Seq = (0..=n)
                .map(|k| {
                    let a = (k % n) as f64 / n as f64 * std::f64::consts::TAU;
                    let d = r * (0.6 + (lcg(&mut s) % 40) as f64 / 100.0);
                    let d = if k == n { r * 0.6 } else { d };
                    [cx + d * a.cos(), cy + d * a.sin()]
                })
                .collect();
            let mut ring = ring;
            let first = ring[0];
            *ring.last_mut().unwrap() = first;
            let (kind, geom) = if i % 2 == 0 {
                (Kind::Polygon, JGeom::Polygon(vec![ring]))
            } else {
                (Kind::Line, JGeom::LineString(ring))
            };
            let z = 9 + (i % 4) as u8;
            let render = |keep: &(dyn Fn(u8, i32, i32) -> bool + Sync)| {
                let mut out = Vec::new();
                let mut st = RenderStats::default();
                render::render_zoom(kind, &geom, None, z, Extents::world(z), 0.0, keep, &mut st, &mut |z, x, y, r| {
                    out.push((zxy_to_tile_id(z, x as u32, y as u32), encode(&r)))
                });
                out.sort();
                out
            };
            let all = render(&|_, _, _| true);
            assert!(!all.is_empty());
            let ids: Vec<u64> = all.iter().map(|t| t.0).collect();
            let (lo, hi) = (ids[ids.len() / 3], ids[2 * ids.len() / 3] + 1);
            let some = render(&|z, x, y| (lo..hi).contains(&zxy_to_tile_id(z, x as u32, y as u32)));
            let in_range =
                |v: &Vec<(u64, Vec<u8>)>| v.iter().filter(|t| (lo..hi).contains(&t.0)).cloned().collect::<Vec<_>>();
            assert_eq!(in_range(&all), in_range(&some));
            for (tile, payload) in &some {
                if !(lo..hi).contains(tile) {
                    assert!(payload == &vec![0xfe] || payload == &vec![0xff], "piece outside the range was rendered");
                }
            }
            assert!(
                some.iter().filter(|t| !(lo..hi).contains(&t.0)).count()
                    >= all.iter().filter(|t| !(lo..hi).contains(&t.0) && t.1 != vec![0xff]).count()
            );
        }
    }

    #[test]
    fn min_zoom_for_size_like_planetiler() {
        // GeoUtils.minZoomForPixelSize then Math.clamp(_, 0, minZoomToShowAlways)
        assert_eq!(profile::min_zoom_for_size(0.0, 16.0, 14), 14);
        assert_eq!(profile::min_zoom_for_size(16.0 / 256.0, 16.0, 14), 0);
        assert_eq!(profile::min_zoom_for_size(1.0 / 256.0, 16.0, 14), 4);
        assert_eq!(profile::min_zoom_for_size(1.0 / 256.0 / 1000.0, 16.0, 14), 14);
        assert_eq!(profile::min_zoom_for_size(1.0 / 256.0 / 1000.0, 16.0, 20), 14);
        assert_eq!(profile::min_zoom_for_size(1.0 / 256.0 / 1e9, 16.0, 20), 16);
        assert_eq!(profile::min_zoom_for_size(f64::NAN, 16.0, 14), 0);
        // a 20 m building near the equator is about 2 pixels wide at zoom 13, so its tags show from zoom 14 on
        let size = 20.0 / 40_075_016.686;
        assert_eq!(profile::min_zoom_for_size(size, 16.0, 14), 14);
        // a 400 m one reaches 16 pixels at zoom 13
        assert_eq!(profile::min_zoom_for_size(20.0 * size, 16.0, 14), 13);
    }

    #[test]
    fn sample_sort_sorts_like_std() {
        fn check<T: Copy + Ord + Send + Sync>(input: Vec<T>) {
            let mut want = input.clone();
            want.sort_unstable();
            let mut got = input;
            sample_sort(&mut got);
            assert!(got == want, "sample_sort differs from sort_unstable");
        }
        let mut s = 3;
        // over 2^20 elements, so a range that holds all of them is sorted in parallel too
        let n = (1 << 20) + 1001;
        check((0..n).map(|_| (lcg(&mut s) as u128) << 64 | lcg(&mut s) as u128).collect::<Vec<_>>());
        check((0..n).map(|_| (lcg(&mut s) % 5000, lcg(&mut s) % 3)).collect::<Vec<_>>());
        check(vec![(7u64, 7u64); n]);
        check((0..n as u128).collect::<Vec<_>>());
        check((0..n as u128).rev().collect::<Vec<_>>());
    }

    #[test]
    fn attribute_blocks_round_trip() {
        let long = "x".repeat(300);
        let values = [
            AttrValue::Str("café"),
            AttrValue::Str(""),
            AttrValue::Str(&long),
            AttrValue::Long(-5),
            AttrValue::Long(1 << 40),
            AttrValue::Double(0.25),
            AttrValue::Bool(true),
        ];
        let mut block = Vec::new();
        for (i, v) in values.iter().enumerate() {
            push_attr(&mut block, (i * 50) as u16, v);
        }
        let got: Vec<(u16, Vec<u8>)> = AttrIter::new(&block).map(|(k, v)| (k, v.to_vec())).collect();
        let want: Vec<(u16, Vec<u8>)> = values
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let mut b = Vec::new();
                v.encode(&mut b);
                ((i * 50) as u16, b)
            })
            .collect();
        assert_eq!(got, want);
    }
}
