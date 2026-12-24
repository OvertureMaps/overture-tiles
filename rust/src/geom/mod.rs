//! Geometry primitives ported from Planetiler/JTS with identical floating point operation order.

pub mod encode;
pub mod geos;
pub mod snap;
pub mod tiled;
pub mod valid;

use anyhow::{Result, bail};

pub type Coord = [f64; 2];
pub type Seq = Vec<Coord>;

/// A JTS-like geometry model that keeps the distinctions Planetiler's pipeline depends on
/// (for example `LinearRing` vs `LineString`, or polygons with an empty shell).
#[derive(Clone, Debug, PartialEq)]
pub enum JGeom {
    Point(Coord),
    MultiPoint(Vec<Coord>),
    LineString(Seq),
    LinearRing(Seq),
    MultiLineString(Vec<JGeom>),
    /// shell followed by holes, every ring is a closed `LinearRing` (the shell may be empty)
    Polygon(Vec<Seq>),
    MultiPolygon(Vec<Vec<Seq>>),
    Collection(Vec<JGeom>),
}

impl JGeom {
    pub fn is_empty(&self) -> bool {
        match self {
            JGeom::Point(_) => false,
            JGeom::MultiPoint(p) => p.is_empty(),
            JGeom::LineString(s) | JGeom::LinearRing(s) => s.is_empty(),
            JGeom::Polygon(r) => r.is_empty() || r[0].is_empty(),
            JGeom::MultiPolygon(p) => p.iter().all(|r| r.is_empty() || r[0].is_empty()),
            JGeom::MultiLineString(g) | JGeom::Collection(g) => g.iter().all(|g| g.is_empty()),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// WKB
// ---------------------------------------------------------------------------------------------

/// Planetiler's `GeometryType.fromWKB` sniffing (no masking of the type word).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SniffType {
    Point,
    Line,
    Polygon,
    Unknown,
}

pub fn sniff_wkb(wkb: &[u8]) -> SniffType {
    if wkb.len() < 5 {
        return SniffType::Unknown;
    }
    let t = if wkb[0] == 1 {
        u32::from_le_bytes(wkb[1..5].try_into().unwrap())
    } else {
        u32::from_be_bytes(wkb[1..5].try_into().unwrap())
    };
    match t {
        1 | 4 => SniffType::Point,
        2 | 5 => SniffType::Line,
        3 | 6 => SniffType::Polygon,
        _ => SniffType::Unknown,
    }
}

struct WkbReader<'a> {
    buf: &'a [u8],
    pos: usize,
    le: bool,
    dims: usize,
}

impl WkbReader<'_> {
    fn u8(&mut self) -> Result<u8> {
        let v = *self.buf.get(self.pos).ok_or_else(|| anyhow::anyhow!("wkb eof"))?;
        self.pos += 1;
        Ok(v)
    }
    fn u32(&mut self) -> Result<u32> {
        let b: [u8; 4] = self.buf.get(self.pos..self.pos + 4).ok_or_else(|| anyhow::anyhow!("wkb eof"))?.try_into()?;
        self.pos += 4;
        Ok(if self.le { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) })
    }
    fn f64(&mut self) -> Result<f64> {
        let b: [u8; 8] = self.buf.get(self.pos..self.pos + 8).ok_or_else(|| anyhow::anyhow!("wkb eof"))?.try_into()?;
        self.pos += 8;
        Ok(if self.le { f64::from_le_bytes(b) } else { f64::from_be_bytes(b) })
    }
    fn coord(&mut self) -> Result<Coord> {
        let x = self.f64()?;
        let y = self.f64()?;
        for _ in 2..self.dims {
            self.f64()?;
        }
        Ok([x, y])
    }
    fn seq(&mut self) -> Result<Seq> {
        let n = self.u32()? as usize;
        if n > (self.buf.len().saturating_sub(self.pos)) / 16 + 1 {
            bail!("wkb: bad sequence length");
        }
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push(self.coord()?);
        }
        Ok(out)
    }
    /// JTS `readCoordinateSequenceRing` in non-strict mode (`CoordinateSequences.ensureValidRing`).
    fn ring(&mut self) -> Result<Seq> {
        let mut seq = self.seq()?;
        let n = seq.len();
        if n == 0 {
            return Ok(seq);
        }
        let closed = seq[0][0] == seq[n - 1][0] && seq[0][1] == seq[n - 1][1];
        if n > 3 && closed {
            return Ok(seq);
        }
        let target = if n <= 3 { 4 } else { n + 1 };
        let first = seq[0];
        while seq.len() < target {
            seq.push(first);
        }
        Ok(seq)
    }

    fn geometry(&mut self) -> Result<JGeom> {
        let order = self.u8()?;
        if order == 1 {
            self.le = true;
        } else if order == 0 {
            self.le = false;
        }
        let type_int = self.u32()?;
        let geometry_type = (type_int & 0xffff) % 1000;
        let has_z = (type_int & 0x8000_0000) != 0 || (type_int & 0xffff) / 1000 == 1 || (type_int & 0xffff) / 1000 == 3;
        let has_m = (type_int & 0x4000_0000) != 0 || (type_int & 0xffff) / 1000 == 2 || (type_int & 0xffff) / 1000 == 3;
        self.dims = 2 + has_z as usize + has_m as usize;
        if (type_int & 0x2000_0000) != 0 {
            self.u32()?; // srid
        }
        Ok(match geometry_type {
            1 => {
                let c = self.coord()?;
                if c[0].is_nan() && c[1].is_nan() { JGeom::MultiPoint(vec![]) } else { JGeom::Point(c) }
            }
            2 => JGeom::LineString(self.seq()?),
            3 => {
                let n = self.u32()? as usize;
                let mut rings = Vec::with_capacity(n.min(1 << 16));
                for _ in 0..n {
                    rings.push(self.ring()?);
                }
                JGeom::Polygon(rings)
            }
            4..=7 => {
                let n = self.u32()? as usize;
                let mut parts = Vec::with_capacity(n.min(1 << 16));
                for _ in 0..n {
                    parts.push(self.geometry()?);
                }
                match geometry_type {
                    4 => JGeom::MultiPoint(
                        parts
                            .into_iter()
                            .filter_map(|g| if let JGeom::Point(c) = g { Some(c) } else { None })
                            .collect(),
                    ),
                    5 => JGeom::MultiLineString(parts),
                    6 => JGeom::MultiPolygon(
                        parts.into_iter().map(|g| if let JGeom::Polygon(r) = g { r } else { vec![] }).collect(),
                    ),
                    _ => JGeom::Collection(parts),
                }
            }
            other => bail!("unsupported WKB geometry type {other}"),
        })
    }
}

pub fn parse_wkb(wkb: &[u8]) -> Result<JGeom> {
    let mut r = WkbReader { buf: wkb, pos: 0, le: true, dims: 2 };
    r.geometry()
}

/// What [`wkb_summary`] finds in a WKB geometry without building it.
pub struct WkbSummary {
    /// min x, min y, max x, max y of every coordinate
    pub bbox: [f64; 4],
    /// points in the longest ring or line, as [`parse_wkb`] would read it (a ring gains up to 3 points when closed)
    pub max_points: usize,
}

/// The bounds of a WKB geometry and the size of its longest ring, read straight from the bytes. `None` when it
/// can't tell: the geometry is malformed or empty, or a coordinate isn't finite.
pub fn wkb_summary(wkb: &[u8]) -> Option<WkbSummary> {
    /// Adds `n` coordinates at the reader's position to the bounds.
    fn scan(r: &mut WkbReader, s: &mut WkbSummary, n: usize) -> Option<()> {
        let stride = 8 * r.dims;
        let bytes = r.buf.get(r.pos..r.pos.checked_add(n.checked_mul(stride)?)?)?;
        for c in bytes.chunks_exact(stride) {
            let (xb, yb): ([u8; 8], [u8; 8]) = (c[..8].try_into().ok()?, c[8..16].try_into().ok()?);
            let (x, y) = if r.le {
                (f64::from_le_bytes(xb), f64::from_le_bytes(yb))
            } else {
                (f64::from_be_bytes(xb), f64::from_be_bytes(yb))
            };
            if !x.is_finite() || !y.is_finite() {
                return None;
            }
            s.bbox = [s.bbox[0].min(x), s.bbox[1].min(y), s.bbox[2].max(x), s.bbox[3].max(y)];
        }
        r.pos += n * stride;
        Some(())
    }
    fn walk(r: &mut WkbReader, s: &mut WkbSummary, depth: u32) -> Option<()> {
        let order = r.u8().ok()?;
        if order == 1 {
            r.le = true;
        } else if order == 0 {
            r.le = false;
        }
        let type_int = r.u32().ok()?;
        let geometry_type = (type_int & 0xffff) % 1000;
        let has_z = (type_int & 0x8000_0000) != 0 || (type_int & 0xffff) / 1000 == 1 || (type_int & 0xffff) / 1000 == 3;
        let has_m = (type_int & 0x4000_0000) != 0 || (type_int & 0xffff) / 1000 == 2 || (type_int & 0xffff) / 1000 == 3;
        r.dims = 2 + has_z as usize + has_m as usize;
        if (type_int & 0x2000_0000) != 0 {
            r.u32().ok()?;
        }
        match geometry_type {
            1 => {
                scan(r, s, 1)?;
                s.max_points = s.max_points.max(1);
            }
            2 => {
                let n = r.u32().ok()? as usize;
                scan(r, s, n)?;
                s.max_points = s.max_points.max(n);
            }
            3 => {
                for _ in 0..r.u32().ok()? {
                    let n = r.u32().ok()? as usize;
                    scan(r, s, n)?;
                    s.max_points = s.max_points.max(n + 3);
                }
            }
            4..=7 if depth < 8 => {
                for _ in 0..r.u32().ok()? {
                    walk(r, s, depth + 1)?;
                }
            }
            _ => return None,
        }
        Some(())
    }
    let mut r = WkbReader { buf: wkb, pos: 0, le: true, dims: 2 };
    let mut s =
        WkbSummary { bbox: [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY], max_points: 0 };
    walk(&mut r, &mut s, 0)?;
    (s.max_points > 0).then_some(s)
}

/// Little-endian 2D WKB (used by debugging tools).
pub fn to_wkb(g: &JGeom, out: &mut Vec<u8>) {
    fn seq(s: &[Coord], out: &mut Vec<u8>) {
        out.extend_from_slice(&(s.len() as u32).to_le_bytes());
        for c in s {
            out.extend_from_slice(&c[0].to_le_bytes());
            out.extend_from_slice(&c[1].to_le_bytes());
        }
    }
    fn header(t: u32, out: &mut Vec<u8>) {
        out.push(1);
        out.extend_from_slice(&t.to_le_bytes());
    }
    fn polygon(rings: &[Seq], out: &mut Vec<u8>) {
        header(3, out);
        let rings: Vec<&Seq> = rings.iter().filter(|r| !r.is_empty()).collect();
        out.extend_from_slice(&(rings.len() as u32).to_le_bytes());
        rings.into_iter().for_each(|r| seq(r, out));
    }
    match g {
        JGeom::Point(c) => {
            header(1, out);
            out.extend_from_slice(&c[0].to_le_bytes());
            out.extend_from_slice(&c[1].to_le_bytes());
        }
        JGeom::MultiPoint(p) => {
            header(4, out);
            out.extend_from_slice(&(p.len() as u32).to_le_bytes());
            p.iter().for_each(|c| to_wkb(&JGeom::Point(*c), out));
        }
        JGeom::LineString(s) | JGeom::LinearRing(s) => {
            header(2, out);
            seq(s, out);
        }
        JGeom::Polygon(r) => polygon(r, out),
        JGeom::MultiPolygon(p) => {
            header(6, out);
            out.extend_from_slice(&(p.len() as u32).to_le_bytes());
            p.iter().for_each(|r| polygon(r, out));
        }
        JGeom::MultiLineString(g) => {
            header(5, out);
            out.extend_from_slice(&(g.len() as u32).to_le_bytes());
            g.iter().for_each(|g| to_wkb(g, out));
        }
        JGeom::Collection(g) => {
            header(7, out);
            out.extend_from_slice(&(g.len() as u32).to_le_bytes());
            g.iter().for_each(|g| to_wkb(g, out));
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Projection (GeoUtils)
// ---------------------------------------------------------------------------------------------

const RADIANS_PER_DEGREE: f64 = std::f64::consts::PI / 180.0;
const DEGREES_PER_RADIAN: f64 = 180.0 / std::f64::consts::PI;

fn world_lat(y: f64) -> f64 {
    let n = std::f64::consts::PI - 2.0 * std::f64::consts::PI * y;
    DEGREES_PER_RADIAN * (0.5 * (n.exp() - (-n).exp())).atan()
}

pub struct Projection {
    max_lat: f64,
    min_lat: f64,
}

impl Default for Projection {
    fn default() -> Self {
        Projection { max_lat: world_lat(-0.1), min_lat: world_lat(1.1) }
    }
}

impl Projection {
    #[inline]
    pub fn world_x(&self, lon: f64) -> f64 {
        (lon + 180.0) / 360.0
    }
    #[inline]
    pub fn world_y(&self, lat: f64) -> f64 {
        if lat <= self.min_lat {
            return 1.1;
        }
        if lat >= self.max_lat {
            return -0.1;
        }
        let sin = crate::jmath::sin(lat * RADIANS_PER_DEGREE);
        0.5 - 0.25 * crate::jmath::log((1.0 + sin) / (1.0 - sin)) / std::f64::consts::PI
    }
    fn project_seq(&self, s: &mut Seq) {
        for c in s.iter_mut() {
            *c = [self.world_x(c[0]), self.world_y(c[1])];
        }
    }
    pub fn project(&self, g: &mut JGeom) {
        match g {
            JGeom::Point(c) => *c = [self.world_x(c[0]), self.world_y(c[1])],
            JGeom::MultiPoint(p) => self.project_seq(p),
            JGeom::LineString(s) | JGeom::LinearRing(s) => self.project_seq(s),
            JGeom::Polygon(r) => r.iter_mut().for_each(|s| self.project_seq(s)),
            JGeom::MultiPolygon(p) => p.iter_mut().flatten().for_each(|s| self.project_seq(s)),
            JGeom::MultiLineString(g) | JGeom::Collection(g) => g.iter_mut().for_each(|g| self.project(g)),
        }
    }

    /// [`Projection::world_y`] with the platform's `sin` and `ln` instead of Java's: within 1e-12 of it, and
    /// cheaper, for bounds that don't need the exact value.
    pub fn world_y_near(&self, lat: f64) -> f64 {
        if lat <= self.min_lat {
            return 1.1;
        }
        if lat >= self.max_lat {
            return -0.1;
        }
        let sin = (lat * RADIANS_PER_DEGREE).sin();
        0.5 - 0.25 * ((1.0 + sin) / (1.0 - sin)).ln() / std::f64::consts::PI
    }
}

/// `GeoUtils.sortPolygonsByAreaDescending` (stable sort on the absolute area of each shell).
pub fn sort_polygons_by_area_descending(polys: &mut Vec<Vec<Seq>>) {
    let mut with_area: Vec<(f64, Vec<Seq>)> =
        polys.drain(..).map(|p| (if p.is_empty() { 0.0 } else { area_of_ring_signed(&p[0]).abs() }, p)).collect();
    with_area.sort_by(|a, b| java_double_compare(b.0, a.0));
    polys.extend(with_area.into_iter().map(|(_, p)| p));
}

/// `Double.compare` semantics.
pub fn java_double_compare(a: f64, b: f64) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    if a < b {
        Less
    } else if a > b {
        Greater
    } else {
        let canon = |v: f64| if v.is_nan() { 0x7ff8_0000_0000_0000u64 as i64 } else { v.to_bits() as i64 };
        canon(a).cmp(&canon(b))
    }
}

// ---------------------------------------------------------------------------------------------
// JTS algorithms
// ---------------------------------------------------------------------------------------------

/// `org.locationtech.jts.algorithm.Area#ofRingSigned`
pub fn area_of_ring_signed(ring: &[Coord]) -> f64 {
    let n = ring.len();
    if n < 3 {
        return 0.0;
    }
    let mut p1 = ring[0];
    let mut p2 = ring[1];
    let x0 = p1[0];
    p2[0] -= x0;
    let mut sum = 0.0;
    for i in 1..n - 1 {
        let p0y = p1[1];
        p1[0] = p2[0];
        p1[1] = p2[1];
        p2 = ring[i + 1];
        p2[0] -= x0;
        sum += p1[0] * (p0y - p2[1]);
    }
    sum / 2.0
}

/// JTS `LineString#getLength`.
pub fn length(seq: &[Coord]) -> f64 {
    let n = seq.len();
    if n <= 1 {
        return 0.0;
    }
    let mut len = 0.0;
    let mut x0 = seq[0][0];
    let mut y0 = seq[0][1];
    for c in &seq[1..] {
        let dx = c[0] - x0;
        let dy = c[1] - y0;
        len += (dx * dx + dy * dy).sqrt();
        x0 = c[0];
        y0 = c[1];
    }
    len
}

/// `org.locationtech.jts.algorithm.Orientation#isCCW(CoordinateSequence)` (JTS 1.20).
pub fn is_ccw(ring: &[Coord]) -> bool {
    let n_pts = ring.len() as isize - 1;
    if n_pts < 3 {
        return false;
    }
    let n = n_pts as usize;
    let mut up_hi_pt = ring[0];
    let mut prev_y = up_hi_pt[1];
    let mut up_low_pt: Option<Coord> = None;
    let mut index_of_up_hi = 0usize;
    for i in 1..=n {
        let py = ring[i][1];
        if py > prev_y && py >= up_hi_pt[1] {
            up_hi_pt = ring[i];
            index_of_up_hi = i;
            up_low_pt = Some(ring[i - 1]);
        }
        prev_y = py;
    }
    let up_low_pt = match up_low_pt {
        None => return false,
        Some(p) => p,
    };
    let mut index_down_low = index_of_up_hi;
    loop {
        index_down_low = (index_down_low + 1) % n;
        if !(index_down_low != index_of_up_hi && ring[index_down_low][1] == up_hi_pt[1]) {
            break;
        }
    }
    let down_low_pt = ring[index_down_low];
    let index_down_hi = if index_down_low > 0 { index_down_low - 1 } else { n - 1 };
    let down_hi_pt = ring[index_down_hi];
    if up_hi_pt == down_hi_pt {
        if up_low_pt == up_hi_pt || down_low_pt == up_hi_pt || up_low_pt == down_low_pt {
            return false;
        }
        orientation_index(up_low_pt, up_hi_pt, down_low_pt) == 1
    } else {
        let del_x = down_hi_pt[0] - up_hi_pt[0];
        del_x < 0.0
    }
}

/// Exact orientation predicate (`Orientation.index`): 1 = counter-clockwise (left), -1 = clockwise, 0 = collinear.
pub fn orientation_index(p1: Coord, p2: Coord, q: Coord) -> i32 {
    let detleft = (p1[0] - q[0]) * (p2[1] - q[1]);
    let detright = (p1[1] - q[1]) * (p2[0] - q[0]);
    let det = detleft - detright;
    let detsum = if detleft > 0.0 {
        if detright <= 0.0 {
            return signum(det);
        }
        detleft + detright
    } else if detleft < 0.0 {
        if detright >= 0.0 {
            return signum(det);
        }
        -detleft - detright
    } else {
        return signum(det);
    };
    let errbound = 1e-15 * detsum;
    if det >= errbound || -det >= errbound {
        return signum(det);
    }
    orientation_exact(p1, p2, q)
}

fn signum(x: f64) -> i32 {
    if x > 0.0 {
        1
    } else if x < 0.0 {
        -1
    } else {
        0
    }
}

fn orientation_exact(p1: Coord, p2: Coord, q: Coord) -> i32 {
    use num_exact::Exact;
    let ax = Exact::from(p2[0]).sub(&Exact::from(p1[0]));
    let ay = Exact::from(p2[1]).sub(&Exact::from(p1[1]));
    let bx = Exact::from(q[0]).sub(&Exact::from(p1[0]));
    let by = Exact::from(q[1]).sub(&Exact::from(p1[1]));
    ax.mul(&by).sub(&ay.mul(&bx)).signum()
}

/// Minimal exact arithmetic on dyadic rationals (finite doubles), used only for near-degenerate predicates.
pub mod num_exact {
    #[derive(Clone, Debug)]
    pub struct Exact {
        neg: bool,
        mag: Vec<u32>,
        exp: i32,
    }

    impl Exact {
        pub fn from(v: f64) -> Exact {
            if v == 0.0 {
                return Exact { neg: false, mag: vec![], exp: 0 };
            }
            let bits = v.to_bits();
            let neg = (bits >> 63) != 0;
            let e = ((bits >> 52) & 0x7ff) as i32;
            let m = bits & 0x000f_ffff_ffff_ffff;
            let (m, e) = if e == 0 { (m, -1074) } else { (m | (1 << 52), e - 1075) };
            let mut x = Exact { neg, mag: vec![m as u32, (m >> 32) as u32], exp: e };
            x.trim();
            x
        }
        fn trim(&mut self) {
            while self.mag.last() == Some(&0) {
                self.mag.pop();
            }
            if self.mag.is_empty() {
                self.neg = false;
                self.exp = 0;
            }
        }
        fn shl(mag: &[u32], bits: u32) -> Vec<u32> {
            let words = (bits / 32) as usize;
            let rem = bits % 32;
            let mut out = vec![0u32; words];
            let mut carry = 0u32;
            for &w in mag {
                if rem == 0 {
                    out.push(w);
                } else {
                    out.push((w << rem) | carry);
                    carry = w >> (32 - rem);
                }
            }
            if carry != 0 {
                out.push(carry);
            }
            out
        }
        fn cmp_mag(a: &[u32], b: &[u32]) -> std::cmp::Ordering {
            let la = a.iter().rposition(|&w| w != 0).map(|p| p + 1).unwrap_or(0);
            let lb = b.iter().rposition(|&w| w != 0).map(|p| p + 1).unwrap_or(0);
            if la != lb {
                return la.cmp(&lb);
            }
            for i in (0..la).rev() {
                if a[i] != b[i] {
                    return a[i].cmp(&b[i]);
                }
            }
            std::cmp::Ordering::Equal
        }
        fn add_mag(a: &[u32], b: &[u32]) -> Vec<u32> {
            let n = a.len().max(b.len());
            let mut out = Vec::with_capacity(n + 1);
            let mut carry = 0u64;
            for i in 0..n {
                let s = *a.get(i).unwrap_or(&0) as u64 + *b.get(i).unwrap_or(&0) as u64 + carry;
                out.push(s as u32);
                carry = s >> 32;
            }
            if carry != 0 {
                out.push(carry as u32);
            }
            out
        }
        fn sub_mag(a: &[u32], b: &[u32]) -> Vec<u32> {
            let mut out = Vec::with_capacity(a.len());
            let mut borrow = 0i64;
            for i in 0..a.len() {
                let mut d = a[i] as i64 - *b.get(i).unwrap_or(&0) as i64 - borrow;
                if d < 0 {
                    d += 1 << 32;
                    borrow = 1;
                } else {
                    borrow = 0;
                }
                out.push(d as u32);
            }
            out
        }
        pub fn add(&self, o: &Exact) -> Exact {
            if self.mag.is_empty() {
                return o.clone();
            }
            if o.mag.is_empty() {
                return self.clone();
            }
            let exp = self.exp.min(o.exp);
            let a = Self::shl(&self.mag, (self.exp - exp) as u32);
            let b = Self::shl(&o.mag, (o.exp - exp) as u32);
            let mut r = if self.neg == o.neg {
                Exact { neg: self.neg, mag: Self::add_mag(&a, &b), exp }
            } else {
                match Self::cmp_mag(&a, &b) {
                    std::cmp::Ordering::Equal => Exact { neg: false, mag: vec![], exp: 0 },
                    std::cmp::Ordering::Greater => Exact { neg: self.neg, mag: Self::sub_mag(&a, &b), exp },
                    std::cmp::Ordering::Less => Exact { neg: o.neg, mag: Self::sub_mag(&b, &a), exp },
                }
            };
            r.trim();
            r
        }
        pub fn sub(&self, o: &Exact) -> Exact {
            let mut neg = o.clone();
            if !neg.mag.is_empty() {
                neg.neg = !neg.neg;
            }
            self.add(&neg)
        }
        pub fn mul(&self, o: &Exact) -> Exact {
            if self.mag.is_empty() || o.mag.is_empty() {
                return Exact { neg: false, mag: vec![], exp: 0 };
            }
            let mut out = vec![0u32; self.mag.len() + o.mag.len() + 1];
            for (i, &a) in self.mag.iter().enumerate() {
                let mut carry = 0u64;
                for (j, &b) in o.mag.iter().enumerate() {
                    let t = out[i + j] as u64 + a as u64 * b as u64 + carry;
                    out[i + j] = t as u32;
                    carry = t >> 32;
                }
                let mut k = i + o.mag.len();
                while carry != 0 {
                    let t = out[k] as u64 + carry;
                    out[k] = t as u32;
                    carry = t >> 32;
                    k += 1;
                }
            }
            let mut r = Exact { neg: self.neg != o.neg, mag: out, exp: self.exp + o.exp };
            r.trim();
            r
        }
        pub fn signum(&self) -> i32 {
            if self.mag.is_empty() {
                0
            } else if self.neg {
                -1
            } else {
                1
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Douglas-Peucker (com.onthegomap.planetiler.geo.DouglasPeuckerSimplifier)
// ---------------------------------------------------------------------------------------------

#[inline]
pub fn sq_seg_dist(px: f64, py: f64, p1x: f64, p1y: f64, p2x: f64, p2y: f64) -> f64 {
    let mut x = p1x;
    let mut y = p1y;
    let mut dx = p2x - x;
    let mut dy = p2y - y;
    if dx != 0.0 || dy != 0.0 {
        let t = ((px - x) * dx + (py - y) * dy) / (dx * dx + dy * dy);
        if t > 1.0 {
            x = p2x;
            y = p2y;
        } else if t > 0.0 {
            x += dx * t;
            y += dy * t;
        }
    }
    dx = px - x;
    dy = py - y;
    dx * dx + dy * dy
}

/// `DouglasPeuckerSimplifier#transformCoordinates` applied to `coords * scale`.
///
/// Planetiler simplifies after scaling world coordinates by `scale = 2^z`. Scaling by a power of two is
/// exact, so running the algorithm on the unscaled coordinates with `sq_tolerance / scale^2` makes the
/// same decisions; only the retained points need to be scaled.
pub fn dp_simplify(coords: &[Coord], sq_tolerance: f64, area: bool, scale: f64) -> Seq {
    let min_points = if area { 4 } else { 2 };
    if coords.len() <= min_points {
        return coords.iter().map(|c| [c[0] * scale, c[1] * scale]).collect();
    }
    let mut out: Seq = Vec::with_capacity(coords.len().min(256));
    let emit = |out: &mut Seq, c: Coord| out.push([c[0] * scale, c[1] * scale]);
    emit(&mut out, coords[0]);
    enum Frame {
        Process(usize, usize, i32),
        Emit(usize),
    }
    let mut stack = vec![Frame::Process(0, coords.len() - 1, min_points as i32 - 2)];
    while let Some(f) = stack.pop() {
        match f {
            Frame::Emit(i) => emit(&mut out, coords[i]),
            Frame::Process(first, last, forced) => {
                let force = forced > 0;
                let mut max_sq = if force { -1.0 } else { sq_tolerance };
                let mut index = usize::MAX;
                let [p1x, p1y] = coords[first];
                let [p2x, p2y] = coords[last];
                for (i, c) in coords[first + 1..last].iter().enumerate() {
                    let d = sq_seg_dist(c[0], c[1], p1x, p1y, p2x, p2y);
                    if d > max_sq {
                        index = i + first + 1;
                        max_sq = d;
                    }
                }
                if force || max_sq > sq_tolerance {
                    if last - index > 1 {
                        stack.push(Frame::Process(index, last, forced - 2));
                    }
                    stack.push(Frame::Emit(index));
                    if index - first > 1 {
                        stack.push(Frame::Process(first, index, forced - 1));
                    }
                }
            }
        }
    }
    emit(&mut out, coords[coords.len() - 1]);
    out
}

const NO_SPLIT: u32 = u32::MAX;

/// The splits `dp_simplify` makes in one ring or line at some tolerance. It splits a range at the first point
/// farthest from the range's chord whatever the tolerance; the tolerance only decides whether to split. So at any
/// larger tolerance it makes a subset of these splits, which can be read off instead of measuring every distance
/// again.
struct DpSplits {
    /// the tolerance the splits were made with
    sq_tolerance: f64,
    /// per split, in the order `dp_simplify` makes them: the point, its squared distance from the chord, and the
    /// splits of the ranges before and after it (`NO_SPLIT` for none)
    nodes: Vec<(u32, f64, u32, u32)>,
}

impl DpSplits {
    fn new(coords: &[Coord], sq_tolerance: f64, area: bool) -> DpSplits {
        let min_points = if area { 4 } else { 2 };
        let mut nodes: Vec<(u32, f64, u32, u32)> = Vec::new();
        if coords.len() > min_points {
            // (first, last, forced, parent split, whether this range is before the parent's point)
            let mut stack = vec![(0usize, coords.len() - 1, min_points as i32 - 2, NO_SPLIT, false)];
            while let Some((first, last, forced, parent, before)) = stack.pop() {
                let force = forced > 0;
                let mut max_sq = if force { -1.0 } else { sq_tolerance };
                let mut index = usize::MAX;
                let [p1x, p1y] = coords[first];
                let [p2x, p2y] = coords[last];
                for (i, c) in coords[first + 1..last].iter().enumerate() {
                    let d = sq_seg_dist(c[0], c[1], p1x, p1y, p2x, p2y);
                    if d > max_sq {
                        index = i + first + 1;
                        max_sq = d;
                    }
                }
                if force || max_sq > sq_tolerance {
                    let id = nodes.len() as u32;
                    nodes.push((index as u32, max_sq, NO_SPLIT, NO_SPLIT));
                    if parent != NO_SPLIT {
                        let p = &mut nodes[parent as usize];
                        if before { p.2 = id } else { p.3 = id }
                    }
                    if last - index > 1 {
                        stack.push((index, last, forced - 2, id, false));
                    }
                    if index - first > 1 {
                        stack.push((first, index, forced - 1, id, true));
                    }
                }
            }
        }
        DpSplits { sq_tolerance, nodes }
    }

    /// `dp_simplify(coords, sq_tolerance, area, scale)`, for the `coords` the splits were made from and a tolerance
    /// at least the one they were made with.
    fn simplify(&self, coords: &[Coord], sq_tolerance: f64, area: bool, scale: f64) -> Seq {
        debug_assert!(sq_tolerance >= self.sq_tolerance);
        let min_points = if area { 4 } else { 2 };
        if coords.len() <= min_points {
            return coords.iter().map(|c| [c[0] * scale, c[1] * scale]).collect();
        }
        let mut out: Seq = Vec::with_capacity(coords.len().min(256));
        let emit = |out: &mut Seq, c: Coord| out.push([c[0] * scale, c[1] * scale]);
        emit(&mut out, coords[0]);
        enum Frame {
            Visit(u32, i32),
            Emit(u32),
        }
        let root = if self.nodes.is_empty() { NO_SPLIT } else { 0 };
        let mut stack = vec![Frame::Visit(root, min_points as i32 - 2)];
        while let Some(f) = stack.pop() {
            match f {
                Frame::Emit(i) => emit(&mut out, coords[i as usize]),
                Frame::Visit(n, forced) => {
                    if n == NO_SPLIT {
                        continue;
                    }
                    let (index, max_sq, before, after) = self.nodes[n as usize];
                    if forced > 0 || max_sq > sq_tolerance {
                        stack.push(Frame::Visit(after, forced - 2));
                        stack.push(Frame::Emit(index));
                        stack.push(Frame::Visit(before, forced - 1));
                    }
                }
            }
        }
        emit(&mut out, coords[coords.len() - 1]);
        out
    }
}

/// Douglas-Peucker splits for every ring and line of a geometry, made at the finest tolerance it gets simplified
/// with, so that coarser tolerances don't measure distances again: a feature shown at many zooms is simplified
/// once.
pub struct DpCache {
    splits: Vec<DpSplits>,
}

impl DpCache {
    pub fn new(g: &JGeom, tolerance: f64, scale: f64) -> DpCache {
        let mut splits = Vec::new();
        dp_simplify_geom_with(g, tolerance, scale, &mut |s, sq, area| {
            let sp = DpSplits::new(s, sq, area);
            let out = sp.simplify(s, sq, area, scale);
            splits.push(sp);
            out
        });
        DpCache { splits }
    }

    /// `dp_simplify_geom(g, tolerance, scale)` for the `g` the cache was made from, with a tolerance in world units
    /// (`tolerance / scale`) at least the one it was made with.
    pub fn simplify(&self, g: &JGeom, tolerance: f64, scale: f64) -> JGeom {
        let mut splits = self.splits.iter();
        dp_simplify_geom_with(g, tolerance, scale, &mut |s, sq, area| {
            splits.next().expect("the geometry the cache was made from").simplify(s, sq, area, scale)
        })
    }
}

/// Planetiler's `DouglasPeuckerSimplifier` (a JTS `GeometryTransformer`) with tolerance `tolerance` in
/// scaled units, applied to world coordinates `g` that get scaled by `scale` (a power of two).
pub fn dp_simplify_geom(g: &JGeom, tolerance: f64, scale: f64) -> JGeom {
    dp_simplify_geom_with(g, tolerance, scale, &mut |s, sq, area| dp_simplify(s, sq, area, scale))
}

/// [`dp_simplify_geom`] with `simplify(coords, sq_tolerance, area)` simplifying each ring and line, in the same
/// order for every tolerance.
fn dp_simplify_geom_with(
    g: &JGeom,
    tolerance: f64,
    scale: f64,
    simplify: &mut dyn FnMut(&[Coord], f64, bool) -> Seq,
) -> JGeom {
    if g.is_empty() || tolerance < 0.0 {
        return scale_geom(g, scale);
    }
    let sq = tolerance * tolerance.abs() / (scale * scale);
    match g {
        JGeom::LineString(s) => JGeom::LineString(simplify(s, sq, false)),
        JGeom::LinearRing(s) => JGeom::LinearRing(simplify(s, sq, true)),
        JGeom::MultiLineString(parts) => {
            let out: Vec<JGeom> = parts
                .iter()
                .map(|p| dp_simplify_geom_with(p, tolerance, scale, simplify))
                .filter(|p| !p.is_empty())
                .collect();
            build_geometry(out)
        }
        JGeom::Polygon(rings) => dp_polygon(rings, sq, simplify).unwrap_or(JGeom::Collection(vec![])),
        JGeom::MultiPolygon(polys) => {
            let mut out = Vec::new();
            for p in polys {
                if let Some(g) = dp_polygon(p, sq, simplify) {
                    if !g.is_empty() {
                        out.push(g);
                    }
                }
            }
            if out.is_empty() {
                return JGeom::MultiPolygon(vec![]);
            }
            build_geometry(out)
        }
        JGeom::Collection(parts) => {
            let out: Vec<JGeom> = parts
                .iter()
                .map(|p| dp_simplify_geom_with(p, tolerance, scale, simplify))
                .filter(|p| !p.is_empty())
                .collect();
            JGeom::Collection(out)
        }
        other => scale_geom(other, scale),
    }
}

fn dp_polygon(rings: &[Seq], sq: f64, simplify: &mut dyn FnMut(&[Coord], f64, bool) -> Seq) -> Option<JGeom> {
    if rings.is_empty() || rings[0].is_empty() {
        return None;
    }
    // transformLinearRing with removeDegenerateRings: a result that is not a LinearRing becomes null
    let mut ring = |r: &Seq| -> Option<Seq> {
        let s = simplify(r, sq, true);
        if !s.is_empty() && s.len() < 4 { None } else { Some(s) }
    };
    let shell = ring(&rings[0]);
    let mut holes = Vec::new();
    for h in &rings[1..] {
        if let Some(h) = ring(h) {
            if !h.is_empty() {
                holes.push(h);
            }
        }
    }
    match shell {
        Some(s) if !s.is_empty() => {
            let mut r = vec![s];
            r.extend(holes);
            Some(JGeom::Polygon(r))
        }
        _ => Some(build_geometry(holes.into_iter().map(JGeom::LinearRing).collect())),
    }
}

/// `GeometryFactory#buildGeometry`
pub fn build_geometry(list: Vec<JGeom>) -> JGeom {
    if list.is_empty() {
        return JGeom::Collection(vec![]);
    }
    let class = |g: &JGeom| -> u8 {
        match g {
            JGeom::Point(_) => 0,
            JGeom::MultiPoint(_) => 1,
            JGeom::LineString(_) => 2,
            JGeom::LinearRing(_) => 3,
            JGeom::MultiLineString(_) => 4,
            JGeom::Polygon(_) => 5,
            JGeom::MultiPolygon(_) => 6,
            JGeom::Collection(_) => 7,
        }
    };
    let c0 = class(&list[0]);
    let heterogeneous = list.iter().any(|g| class(g) != c0);
    let has_collection = list.iter().any(|g| {
        matches!(g, JGeom::MultiPoint(_) | JGeom::MultiLineString(_) | JGeom::MultiPolygon(_) | JGeom::Collection(_))
    });
    if heterogeneous || has_collection {
        return JGeom::Collection(list);
    }
    if list.len() > 1 {
        return match c0 {
            5 => JGeom::MultiPolygon(
                list.into_iter().map(|g| if let JGeom::Polygon(r) = g { r } else { unreachable!() }).collect(),
            ),
            2 | 3 => JGeom::MultiLineString(list),
            0 => JGeom::MultiPoint(
                list.into_iter().map(|g| if let JGeom::Point(c) = g { c } else { unreachable!() }).collect(),
            ),
            _ => JGeom::Collection(list),
        };
    }
    list.into_iter().next().unwrap()
}

/// Scales world coordinates (`AffineTransformation.scaleInstance(scale, scale)`; exact for powers of two).
pub fn scale_geom(g: &JGeom, scale: f64) -> JGeom {
    let s = |seq: &Seq| -> Seq { seq.iter().map(|c| [c[0] * scale, c[1] * scale]).collect() };
    match g {
        JGeom::Point(c) => JGeom::Point([c[0] * scale, c[1] * scale]),
        JGeom::MultiPoint(p) => JGeom::MultiPoint(s(p)),
        JGeom::LineString(q) => JGeom::LineString(s(q)),
        JGeom::LinearRing(q) => JGeom::LinearRing(s(q)),
        JGeom::Polygon(r) => JGeom::Polygon(r.iter().map(s).collect()),
        JGeom::MultiPolygon(p) => JGeom::MultiPolygon(p.iter().map(|r| r.iter().map(s).collect()).collect()),
        JGeom::MultiLineString(g) => JGeom::MultiLineString(g.iter().map(|g| scale_geom(g, scale)).collect()),
        JGeom::Collection(g) => JGeom::Collection(g.iter().map(|g| scale_geom(g, scale)).collect()),
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn cached_simplification_matches_every_zoom() {
        // lines and rings that zigzag at several scales, near-collinear runs, spirals and tiny rings, simplified at
        // every zoom's tolerance: the splits made at the finest zoom give exactly what Douglas-Peucker gives
        let mut s = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = || {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (s >> 11) as f64 / (1u64 << 53) as f64
        };
        let line = |n: usize, closed: bool, rnd: &mut dyn FnMut() -> f64| -> Seq {
            let (cx, cy, r) = (rnd(), rnd(), 1e-6 * 10f64.powf(rnd() * 5.0));
            let kind = (rnd() * 4.0) as u32;
            let mut pts: Seq = (0..n)
                .map(|i| {
                    let t = i as f64 / n as f64;
                    let a = std::f64::consts::TAU * t;
                    match kind {
                        0 => [cx + r * a.cos() * (1.0 + 0.3 * rnd()), cy + r * a.sin() * (1.0 + 0.3 * rnd())],
                        1 => [cx + r * t, cy + r * 1e-4 * (rnd() - 0.5)],
                        2 => [cx + r * t * a.cos() * 3.0, cy + r * t * a.sin() * 3.0],
                        _ => [cx + r * (rnd() - 0.5), cy + r * (rnd() - 0.5)],
                    }
                })
                .collect();
            if closed && !pts.is_empty() {
                pts.push(pts[0]);
            }
            pts
        };
        let mut geoms = Vec::new();
        for i in 0..400 {
            let n = [2, 3, 4, 5, 6, 12, 40, 300, 2000][i % 9];
            geoms.push(JGeom::LineString(line(n, false, &mut rnd)));
            let mut rings = vec![line(n, true, &mut rnd)];
            for _ in 0..(i % 3) {
                rings.push(line(3 + i % 40, true, &mut rnd));
            }
            geoms.push(JGeom::Polygon(rings.clone()));
            geoms.push(JGeom::MultiPolygon(vec![rings, vec![line(5 + i % 7, true, &mut rnd)]]));
            geoms.push(JGeom::MultiLineString(vec![
                JGeom::LineString(line(n, false, &mut rnd)),
                JGeom::LineString(vec![]),
                JGeom::LineString(line(7, false, &mut rnd)),
            ]));
        }
        let tolerance = |z: u8| if z == 14 { 1.0 / 16.0 } else { 0.1 } / 256.0;
        for g in &geoms {
            for zmax in [0u8, 6, 12, 13, 14] {
                let cache = DpCache::new(g, tolerance(zmax), (1u64 << zmax) as f64);
                for z in 0..=zmax {
                    let scale = (1u64 << z) as f64;
                    assert_eq!(cache.simplify(g, tolerance(z), scale), dp_simplify_geom(g, tolerance(z), scale));
                }
            }
        }
    }

    #[test]
    fn exact_orientation() {
        assert_eq!(orientation_index([0.0, 0.0], [1.0, 1.0], [2.0, 2.0]), 0);
        assert_eq!(orientation_index([0.0, 0.0], [1.0, 0.0], [0.0, 1.0]), 1);
        assert_eq!(orientation_index([0.0, 0.0], [1.0, 0.0], [0.0, -1.0]), -1);
        assert_eq!(
            orientation_exact([0.1, 0.1], [0.2, 0.2], [0.3, 0.3]),
            orientation_exact([0.1, 0.1], [0.2, 0.2], [0.3, 0.3])
        );
    }

    #[test]
    fn dp_keeps_endpoints() {
        let line = vec![[0.0, 0.0], [1.0, 0.0001], [2.0, 0.0], [3.0, 5.0]];
        let s = dp_simplify(&line, 0.01, false, 1.0);
        assert_eq!(s, vec![[0.0, 0.0], [2.0, 0.0], [3.0, 5.0]]);
    }
}
