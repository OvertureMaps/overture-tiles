//! `--bbox`, which behaves like Planetiler's `--bounds`: only features whose bbox touches the box are read (the
//! GeoParquet covering bbox filter) and only tiles that touch the box are written (`TileExtents`).

use crate::geom::Projection;
use crate::geom::tiled::Extents;
use anyhow::{Context, Result, bail};
use arrow_array::cast::AsArray;
use arrow_array::types::{Float32Type, Float64Type};
use arrow_array::{Array, PrimitiveArray, StructArray};
use arrow_schema::DataType;
use parquet::file::metadata::ParquetMetaData;
use std::cmp::Ordering;

/// `GeoUtils.WORLD_LAT_LON_BOUNDS`: min lon, min lat, max lon, max lat.
pub const WORLD: [f64; 4] = [-180.0, -85.0511287798066, 180.0, 85.0511287798066];
/// `PlanetilerConfig.MAX_MAXZOOM`
const MAX_ZOOM: u8 = 15;

#[derive(Clone, Debug)]
pub struct Bounds {
    /// min lon, min lat, max lon, max lat; `None` for the whole world
    lat_lon: Option<[f64; 4]>,
    /// tiles to write at each zoom
    extents: Vec<Extents>,
}

impl Bounds {
    pub fn world() -> Bounds {
        Bounds { lat_lon: None, extents: (0..=MAX_ZOOM).map(Extents::world).collect() }
    }

    /// `Arguments#bounds`: `world`, `planet`, or `minLon,minLat,maxLon,maxLat` separated by commas or spaces.
    pub fn parse(s: &str) -> Result<Bounds> {
        let s = s.trim();
        if s.eq_ignore_ascii_case("world") || s.eq_ignore_ascii_case("planet") {
            return Ok(Bounds::new(WORLD));
        }
        let v: Vec<f64> = s
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|p| !p.is_empty())
            .map(|p| p.parse::<f64>().with_context(|| format!("invalid number {p:?} in --bbox")))
            .collect::<Result<_>>()?;
        if v.len() != 4 {
            bail!("--bbox needs 4 numbers (minLon,minLat,maxLon,maxLat), got {s:?}");
        }
        if v.iter().any(|x| !x.is_finite()) {
            bail!("--bbox coordinates must be finite, got {s:?}");
        }
        if v[0] > v[2] {
            eprintln!(
                "warning: --bbox has its min longitude east of its max, so like Planetiler it covers {} to {}, not \
                 the area across the antimeridian; build each side separately for that",
                v[2], v[0]
            );
        }
        Ok(Bounds::new([v[0], v[1], v[2], v[3]]))
    }

    /// Bounds from two corners, normalized like a JTS `Envelope`.
    pub fn new(b: [f64; 4]) -> Bounds {
        let lat_lon = [b[0].min(b[2]), b[1].min(b[3]), b[0].max(b[2]), b[1].max(b[3])];
        let proj = Projection::default();
        // `GeoUtils.toWorldBounds`; latitude maps to y downwards, so the max latitude gives the min y
        let (x0, x1) = (proj.world_x(lat_lon[0]), proj.world_x(lat_lon[2]));
        let (ya, yb) = (proj.world_y(lat_lon[1]), proj.world_y(lat_lon[3]));
        let world = [x0.min(x1), ya.min(yb), x0.max(x1), ya.max(yb)];
        let extents = (0..=MAX_ZOOM)
            .map(|z| Extents {
                min_x: quantize_down(world[0], z),
                min_y: quantize_down(world[1], z),
                max_x: quantize_up(world[2], z),
                max_y: quantize_up(world[3], z),
            })
            .collect();
        Bounds { lat_lon: Some(lat_lon), extents }
    }

    /// `Bounds#isWorld`
    pub fn is_world(&self) -> bool {
        self.lat_lon.is_none_or(|b| b == WORLD)
    }

    pub fn lat_lon(&self) -> [f64; 4] {
        self.lat_lon.unwrap_or(WORLD)
    }

    pub fn extents(&self, z: u8) -> Extents {
        self.extents[z as usize]
    }

    /// The PMTiles header's bounds, center and center zoom, as `WriteablePmtiles#finish` sets them.
    pub fn header(&self) -> ([f64; 4], [f64; 2], u8) {
        let b = self.lat_lon();
        let center = [(b[0] + b[2]) / 2.0, (b[1] + b[3]) / 2.0];
        let proj = Projection::default();
        let width = (proj.world_x(b[2]) - proj.world_x(b[0])).abs();
        let height = (proj.world_y(b[1]) - proj.world_y(b[3])).abs();
        // `GeoUtils.getZoomFromWorldBounds`, rounded up
        let zoom = (-crate::jmath::log(width.max(height)) / crate::jmath::log(2.0)).max(0.0);
        (b, center, zoom.ceil() as i32 as u8)
    }

    /// Whether a file with this GeoParquet bbox (lon/lat corners) may hold features in the box: Planetiler skips
    /// files whose bbox doesn't intersect it, and treats a missing bbox as the world.
    pub fn file_intersects(&self, file_bbox: Option<[f64; 4]>) -> bool {
        if self.is_world() {
            return true;
        }
        let f = file_bbox.map_or(WORLD, |b| [b[0].min(b[2]), b[1].min(b[3]), b[0].max(b[2]), b[1].max(b[3])]);
        envelopes_intersect(&f, &self.lat_lon())
    }

    /// Whether a row group whose bbox column statistics are `stats` (min xmin, min ymin, max xmax, max ymax) may
    /// hold a feature that passes [`Bounds::record_passes`] or [`Bounds::record_passes_f32`]. Unknown statistics
    /// may.
    pub fn row_group_may_pass(&self, stats: Option<[f64; 4]>) -> bool {
        let (Some(s), false) = (stats, self.is_world()) else { return true };
        // FLOAT columns are compared with the bounds cast to float, which can round outwards
        let b = self.lat_lon().map(|x| (x, x as f32 as f64));
        let (lo, hi) = (|i: usize| b[i].0.min(b[i].1), |i: usize| b[i].0.max(b[i].1));
        !(s[2] < lo(0) || s[0] > hi(2) || s[3] < lo(1) || s[1] > hi(3))
    }

    /// The covering bbox filter on one feature's bbox column values (xmin, ymin, xmax, ymax), compared the way
    /// parquet-mr compares doubles; a null fails.
    pub fn record_passes(&self, v: [Option<f64>; 4]) -> bool {
        let b = self.lat_lon();
        let ge = |v: Option<f64>, t: f64| v.is_some_and(|v| java_compare(v, t) != Ordering::Less);
        let le = |v: Option<f64>, t: f64| v.is_some_and(|v| java_compare(v, t) != Ordering::Greater);
        ge(v[2], b[0]) && le(v[0], b[2]) && ge(v[3], b[1]) && le(v[1], b[3])
    }

    /// [`Bounds::record_passes`] for FLOAT bbox columns, which Planetiler compares with the bounds cast to float.
    pub fn record_passes_f32(&self, v: [Option<f32>; 4]) -> bool {
        let b = self.lat_lon().map(|x| x as f32);
        let ge = |v: Option<f32>, t: f32| v.is_some_and(|v| java_compare_f32(v, t) != Ordering::Less);
        let le = |v: Option<f32>, t: f32| v.is_some_and(|v| java_compare_f32(v, t) != Ordering::Greater);
        ge(v[2], b[0]) && le(v[0], b[2]) && ge(v[3], b[1]) && le(v[1], b[3])
    }

    /// Planetiler's fallback for files without bbox columns: the feature's lon/lat envelope must intersect the box.
    pub fn envelope_passes(&self, env: &[f64; 4]) -> bool {
        envelopes_intersect(env, &self.lat_lon())
    }
}

/// JTS `Envelope#intersects` for (min x, min y, max x, max y) envelopes.
fn envelopes_intersect(a: &[f64; 4], b: &[f64; 4]) -> bool {
    !(b[0] > a[2] || b[2] < a[0] || b[1] > a[3] || b[3] < a[1])
}

/// `TileExtents.quantizeDown`
fn quantize_down(v: f64, z: u8) -> i32 {
    let n = 1i32 << z;
    ((v * n as f64).floor() as i32).clamp(0, n)
}

/// `TileExtents.quantizeUp`
fn quantize_up(v: f64, z: u8) -> i32 {
    let n = 1i32 << z;
    ((v * n as f64).ceil() as i32).clamp(0, n)
}

/// `Double.compare`: -0.0 sorts before 0.0, and NaN after everything and equal to itself.
fn java_compare(a: f64, b: f64) -> Ordering {
    match (a.is_nan(), b.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => a.total_cmp(&b),
    }
}

/// `Float.compare`
fn java_compare_f32(a: f32, b: f32) -> Ordering {
    match (a.is_nan(), b.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => a.total_cmp(&b),
    }
}

/// The bbox of a GeoParquet file's primary geometry column (`geo` metadata), when it has 4 values.
pub fn geo_bbox(meta: &ParquetMetaData) -> Option<[f64; 4]> {
    let kv = meta.file_metadata().key_value_metadata()?;
    let geo = kv.iter().find(|kv| kv.key == "geo")?.value.as_deref()?;
    let geo: serde_json::Value = serde_json::from_str(geo).ok()?;
    let primary = geo.get("primary_column")?.as_str()?;
    let bbox = geo.get("columns")?.get(primary)?.get("bbox")?.as_array()?;
    if bbox.len() != 4 {
        return None;
    }
    Some([bbox[0].as_f64()?, bbox[1].as_f64()?, bbox[2].as_f64()?, bbox[3].as_f64()?])
}

/// The row groups of a file that a build within `bounds` reads, in order.
pub fn select_row_groups(meta: &ParquetMetaData, bounds: &Bounds) -> Vec<usize> {
    let n = meta.num_row_groups();
    if bounds.is_world() {
        return (0..n).collect();
    }
    if !bounds.file_intersects(geo_bbox(meta)) {
        return Vec::new();
    }
    (0..n).filter(|&i| bounds.row_group_may_pass(crate::build::row_group_bbox(meta.row_group(i)))).collect()
}

/// The `bbox` struct column of a record batch, for [`Bounds::record_passes`].
pub enum BboxColumn<'a> {
    F64(&'a StructArray, [&'a PrimitiveArray<Float64Type>; 4]),
    F32(&'a StructArray, [&'a PrimitiveArray<Float32Type>; 4]),
}

impl<'a> BboxColumn<'a> {
    /// The `bbox` column with numeric `xmin`, `ymin`, `xmax` and `ymax` fields, if the batch has one.
    pub fn find(names: &[String], columns: &'a [arrow_array::ArrayRef]) -> Option<BboxColumn<'a>> {
        let i = names.iter().position(|n| n == "bbox")?;
        let DataType::Struct(fields) = columns[i].data_type() else { return None };
        let s = columns[i].as_struct();
        let field = |name: &str| fields.iter().position(|f| f.name() == name).map(|j| s.column(j));
        let cols = [field("xmin")?, field("ymin")?, field("xmax")?, field("ymax")?];
        if cols.iter().all(|c| c.data_type() == &DataType::Float64) {
            Some(BboxColumn::F64(s, cols.map(|c| c.as_primitive::<Float64Type>())))
        } else if cols.iter().all(|c| c.data_type() == &DataType::Float32) {
            Some(BboxColumn::F32(s, cols.map(|c| c.as_primitive::<Float32Type>())))
        } else {
            None
        }
    }

    pub fn passes(&self, bounds: &Bounds, row: usize) -> bool {
        match self {
            BboxColumn::F64(s, c) => {
                !s.is_null(row) && bounds.record_passes(c.map(|a| (!a.is_null(row)).then(|| a.value(row))))
            }
            BboxColumn::F32(s, c) => {
                !s.is_null(row) && bounds.record_passes_f32(c.map(|a| (!a.is_null(row)).then(|| a.value(row))))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_like_planetiler() {
        let b = Bounds::parse(" 1, 2 3,4").unwrap();
        assert_eq!(b.lat_lon(), [1.0, 2.0, 3.0, 4.0]);
        // corners in any order
        assert_eq!(Bounds::parse("3,4,1,2").unwrap().lat_lon(), [1.0, 2.0, 3.0, 4.0]);
        assert!(Bounds::parse("planet").unwrap().is_world());
        assert!(Bounds::parse("-180,-85.0511287798066,180,85.0511287798066").unwrap().is_world());
        assert!(!Bounds::parse("-180,-90,180,90").unwrap().is_world());
        assert!(Bounds::parse("1,2,3").is_err());
        assert!(Bounds::parse("1,2,3,x").is_err());
    }

    #[test]
    fn tile_extents() {
        let b = Bounds::parse("0,0,1,1").unwrap();
        let e = b.extents(0);
        assert_eq!((e.min_x, e.min_y, e.max_x, e.max_y), (0, 0, 1, 1));
        // x: floor(0.5 * 2) = 1, ceil(181 / 360 * 2) = 2; y: floor(y(1°) * 2) = 0, ceil(0.5 * 2) = 1
        let e = b.extents(1);
        assert_eq!((e.min_x, e.min_y, e.max_x, e.max_y), (1, 0, 2, 1));
        let w = Bounds::world();
        let e = w.extents(14);
        assert_eq!((e.min_x, e.min_y, e.max_x, e.max_y), (0, 0, 1 << 14, 1 << 14));
        // beyond the mercator limits the extents clamp to the world
        let e = Bounds::parse("-200,-90,200,90").unwrap().extents(3);
        assert_eq!((e.min_x, e.min_y, e.max_x, e.max_y), (0, 0, 8, 8));
    }

    #[test]
    fn record_filter_compares_like_java() {
        let b = Bounds::parse("0,0,10,10").unwrap();
        assert!(b.record_passes([Some(-5.0), Some(-5.0), Some(0.0), Some(0.0)]));
        // Double.compare(-0.0, 0.0) < 0
        assert!(!b.record_passes([Some(-5.0), Some(-5.0), Some(-0.0), Some(1.0)]));
        // NaN compares greater than everything
        assert!(b.record_passes([Some(1.0), Some(1.0), Some(f64::NAN), Some(1.0)]));
        assert!(!b.record_passes([Some(f64::NAN), Some(1.0), Some(2.0), Some(2.0)]));
        assert!(!b.record_passes([None, Some(1.0), Some(2.0), Some(2.0)]));
        assert!(!b.record_passes([Some(10.5), Some(1.0), Some(12.0), Some(2.0)]));
        // FLOAT columns compare against the bounds rounded to float
        let b = Bounds::parse("0,0,0.1,0.1").unwrap();
        assert!(b.record_passes_f32([Some(0.1f32), Some(0.0), Some(1.0), Some(1.0)]));
        assert!(!b.record_passes([Some(0.1f32 as f64), Some(0.0), Some(1.0), Some(1.0)]));
    }

    #[test]
    fn file_and_row_group_skips() {
        let b = Bounds::parse("0,0,1,1").unwrap();
        assert!(b.file_intersects(Some([1.0, 1.0, 2.0, 2.0])));
        assert!(!b.file_intersects(Some([1.5, 1.0, 2.0, 2.0])));
        // a missing bbox is the world, which ends at the mercator limit
        assert!(b.file_intersects(None));
        assert!(!Bounds::parse("0,86,1,89").unwrap().file_intersects(None));
        assert!(b.row_group_may_pass(None));
        assert!(b.row_group_may_pass(Some([-1.0, -1.0, 0.0, 0.0])));
        assert!(!b.row_group_may_pass(Some([-1.0, -1.0, -0.5, 0.0])));
        // a float xmax equal to the min longitude cast to float passes the record filter, so its row group stays
        let b = Bounds::parse("0.7,0,1,1").unwrap();
        let x = 0.7f32;
        assert!((x as f64) < 0.7 && b.record_passes_f32([Some(-1.0), Some(0.0), Some(x), Some(0.5)]));
        assert!(b.row_group_may_pass(Some([-1.0, 0.0, x as f64, 0.5])));
    }

    #[test]
    fn header_center_and_zoom() {
        let (b, c, z) = Bounds::world().header();
        assert_eq!((b, c, z), (WORLD, [0.0, 0.0], 0));
        // a box 1/16 of the world wide shows at zoom 4
        let (_, c, z) = Bounds::parse("0,0,22.5,10").unwrap().header();
        assert_eq!((c, z), ([11.25, 5.0], 4));
    }
}
