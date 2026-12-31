//! Mapbox Vector Tile encoding (byte-identical to Planetiler's `VectorTile#toProto().toByteArray()`)
//! and decoding (for comparison tooling).

use crate::javautil::{put_varint, varint_len};
use anyhow::{Result, bail};
use rustc_hash::FxHashMap;

/// Builds one layer: keys and values get indices in order of first use, like `VectorTile.Layer`.
/// Values are `Tile.Value` bytes, so equal values share an index like equal Java objects do.
pub struct LayerBuilder<'v> {
    key_index: FxHashMap<u16, u32>,
    keys: Vec<u16>,
    value_index: FxHashMap<&'v [u8], u32>,
    values: Vec<&'v [u8]>,
    features: Vec<u8>,
    tags: Vec<u32>,
    msg: Vec<u8>,
    pub num_features: usize,
}

impl Default for LayerBuilder<'_> {
    fn default() -> Self {
        LayerBuilder {
            key_index: FxHashMap::default(),
            keys: Vec::new(),
            value_index: FxHashMap::default(),
            values: Vec::new(),
            features: Vec::with_capacity(4096),
            tags: Vec::with_capacity(64),
            msg: Vec::with_capacity(1024),
            num_features: 0,
        }
    }
}

impl<'v> LayerBuilder<'v> {
    pub fn clear(&mut self) {
        self.key_index.clear();
        self.keys.clear();
        self.value_index.clear();
        self.values.clear();
        self.features.clear();
        self.num_features = 0;
    }

    /// `geometry` holds the packed varint encoded commands.
    pub fn add_feature(
        &mut self,
        id: u64,
        tags: impl Iterator<Item = (u16, &'v [u8])>,
        geom_type: u8,
        geometry: &[u8],
    ) {
        self.tags.clear();
        for (k, v) in tags {
            let ki = match self.key_index.get(&k) {
                Some(&i) => i,
                None => {
                    let i = self.keys.len() as u32;
                    self.keys.push(k);
                    self.key_index.insert(k, i);
                    i
                }
            };
            let vi = match self.value_index.get(&v) {
                Some(&i) => i,
                None => {
                    let i = self.values.len() as u32;
                    self.values.push(v);
                    self.value_index.insert(v, i);
                    i
                }
            };
            self.tags.push(ki);
            self.tags.push(vi);
        }
        let msg = &mut self.msg;
        msg.clear();
        if id != 0 {
            msg.push(0x08);
            put_varint(msg, id);
        }
        if !self.tags.is_empty() {
            msg.push(0x12);
            let len: usize = self.tags.iter().map(|&t| varint_len(t as u64)).sum();
            put_varint(msg, len as u64);
            for &t in &self.tags {
                put_varint(msg, t as u64);
            }
        }
        msg.push(0x18);
        put_varint(msg, geom_type as u64);
        if !geometry.is_empty() {
            msg.push(0x22);
            put_varint(msg, geometry.len() as u64);
            msg.extend_from_slice(geometry);
        }
        self.features.push(0x12);
        put_varint(&mut self.features, msg.len() as u64);
        self.features.extend_from_slice(msg);
        self.num_features += 1;
    }

    /// Appends the encoded layer (as a `Tile.layers` field) to `out`.
    pub fn finish(&self, name: &str, key_names: &[String], out: &mut Vec<u8>) {
        let mut body_len = 1 + varint_len(name.len() as u64) + name.len() + self.features.len();
        for &k in &self.keys {
            let l = key_names[k as usize].len();
            body_len += 1 + varint_len(l as u64) + l;
        }
        for v in &self.values {
            body_len += 1 + varint_len(v.len() as u64) + v.len();
        }
        body_len += 3 + 2; // extent + version
        out.push(0x1a);
        put_varint(out, body_len as u64);
        out.push(0x0a);
        put_varint(out, name.len() as u64);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&self.features);
        for &k in &self.keys {
            let s = key_names[k as usize].as_bytes();
            out.push(0x1a);
            put_varint(out, s.len() as u64);
            out.extend_from_slice(s);
        }
        for v in &self.values {
            out.push(0x22);
            put_varint(out, v.len() as u64);
            out.extend_from_slice(v);
        }
        out.extend_from_slice(&[0x28, 0x80, 0x20]);
        out.extend_from_slice(&[0x78, 0x02]);
    }
}

// ---------------------------------------------------------------------------------------------
// decoding
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Str(String),
    Float(f32),
    Double(f64),
    Int(i64),
    Uint(u64),
    Sint(i64),
    Bool(bool),
    Unknown,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Feature {
    pub id: Option<u64>,
    pub tags: Vec<(String, Value)>,
    pub geom_type: u8,
    pub geometry: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Layer {
    pub name: String,
    pub extent: u32,
    pub version: u32,
    pub features: Vec<Feature>,
}

struct Pb<'a> {
    b: &'a [u8],
    p: usize,
}

/// One protobuf field: number, wire type, bytes (length-delimited) and value (varint / fixed).
type PbField<'a> = (u32, u8, &'a [u8], u64);

impl<'a> Pb<'a> {
    fn varint(&mut self) -> Result<u64> {
        let mut r = 0u64;
        let mut s = 0;
        loop {
            if self.p >= self.b.len() {
                bail!("truncated varint");
            }
            let x = self.b[self.p];
            self.p += 1;
            r |= ((x & 0x7f) as u64) << s;
            if x < 0x80 {
                return Ok(r);
            }
            s += 7;
        }
    }
    fn next(&mut self) -> Result<Option<PbField<'a>>> {
        if self.p >= self.b.len() {
            return Ok(None);
        }
        let key = self.varint()?;
        let (field, wt) = ((key >> 3) as u32, (key & 7) as u8);
        Ok(Some(match wt {
            0 => {
                let v = self.varint()?;
                (field, wt, &self.b[0..0], v)
            }
            1 => {
                let s = &self.b[self.p..self.p + 8];
                self.p += 8;
                (field, wt, s, 0)
            }
            2 => {
                let n = self.varint()? as usize;
                if self.p + n > self.b.len() {
                    bail!("truncated message");
                }
                let s = &self.b[self.p..self.p + n];
                self.p += n;
                (field, wt, s, 0)
            }
            5 => {
                let s = &self.b[self.p..self.p + 4];
                self.p += 4;
                (field, wt, s, 0)
            }
            _ => bail!("unsupported wire type {wt}"),
        }))
    }
}

fn packed(b: &[u8]) -> Result<Vec<u32>> {
    let mut pb = Pb { b, p: 0 };
    let mut out = Vec::new();
    while pb.p < b.len() {
        out.push(pb.varint()? as u32);
    }
    Ok(out)
}

fn decode_value(b: &[u8]) -> Result<Value> {
    let mut pb = Pb { b, p: 0 };
    let mut v = Value::Unknown;
    while let Some((f, _, s, n)) = pb.next()? {
        v = match f {
            1 => Value::Str(String::from_utf8_lossy(s).into_owned()),
            2 => Value::Float(f32::from_le_bytes(s.try_into()?)),
            3 => Value::Double(f64::from_le_bytes(s.try_into()?)),
            4 => Value::Int(n as i64),
            5 => Value::Uint(n),
            6 => Value::Sint(((n >> 1) as i64) ^ -((n & 1) as i64)),
            7 => Value::Bool(n != 0),
            _ => Value::Unknown,
        };
    }
    Ok(v)
}

pub fn decode(tile: &[u8]) -> Result<Vec<Layer>> {
    let mut layers = Vec::new();
    let mut pb = Pb { b: tile, p: 0 };
    while let Some((f, _, lb, _)) = pb.next()? {
        if f != 3 {
            continue;
        }
        let mut name = String::new();
        let mut extent = 4096;
        let mut version = 1;
        let mut keys = Vec::new();
        let mut values = Vec::new();
        let mut raw_features = Vec::new();
        let mut lp = Pb { b: lb, p: 0 };
        while let Some((lf, _, s, n)) = lp.next()? {
            match lf {
                1 => name = String::from_utf8_lossy(s).into_owned(),
                2 => raw_features.push(s),
                3 => keys.push(String::from_utf8_lossy(s).into_owned()),
                4 => values.push(decode_value(s)?),
                5 => extent = n as u32,
                15 => version = n as u32,
                _ => {}
            }
        }
        let mut features = Vec::with_capacity(raw_features.len());
        for fb in raw_features {
            let mut fp = Pb { b: fb, p: 0 };
            let mut feat = Feature { id: None, tags: Vec::new(), geom_type: 0, geometry: Vec::new() };
            while let Some((ff, _, s, n)) = fp.next()? {
                match ff {
                    1 => feat.id = Some(n),
                    2 => {
                        let t = packed(s)?;
                        for pair in t.chunks(2) {
                            let k = keys.get(pair[0] as usize).cloned().unwrap_or_default();
                            let v = values
                                .get(*pair.get(1).unwrap_or(&u32::MAX) as usize)
                                .cloned()
                                .unwrap_or(Value::Unknown);
                            feat.tags.push((k, v));
                        }
                    }
                    3 => feat.geom_type = n as u8,
                    4 => feat.geometry = packed(s)?,
                    _ => {}
                }
            }
            features.push(feat);
        }
        layers.push(Layer { name, extent, version, features });
    }
    Ok(layers)
}
