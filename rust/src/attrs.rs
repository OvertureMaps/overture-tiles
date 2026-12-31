//! Attribute values, their MVT `Tile.Value` encoding and per-feature attribute blocks.

use crate::javautil::{put_varint, zigzag64};
use std::collections::HashMap;
use std::sync::Mutex;

/// Attribute value after Planetiler's msgpack round trip (`FeatureGroup.encodeValue/decodeVectorTileFeature`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AttrValue<'a> {
    Str(&'a str),
    Long(i64),
    Double(f64),
    Bool(bool),
}

impl AttrValue<'_> {
    /// `VectorTileProto.Tile.Value` bytes as written by `VectorTile#toProto`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        match self {
            AttrValue::Str(s) => {
                out.push(0x0a);
                put_varint(out, s.len() as u64);
                out.extend_from_slice(s.as_bytes());
            }
            AttrValue::Long(v) => {
                out.push(0x30);
                put_varint(out, zigzag64(*v));
            }
            AttrValue::Double(v) => {
                out.push(0x19);
                out.extend_from_slice(&v.to_bits().to_le_bytes());
            }
            AttrValue::Bool(b) => {
                out.push(0x38);
                out.push(*b as u8);
            }
        }
    }
}

/// Appends one attribute to a feature's attribute block: the key id as a varint, then the `Tile.Value` bytes.
pub fn push_attr(block: &mut Vec<u8>, key: u16, value: &AttrValue) {
    put_varint(block, key as u64);
    value.encode(block);
}

/// Iterates the `(key id, Tile.Value bytes)` pairs of an attribute block written by [`push_attr`].
pub struct AttrIter<'a> {
    block: &'a [u8],
    pos: usize,
}

impl<'a> AttrIter<'a> {
    pub fn new(block: &'a [u8]) -> Self {
        AttrIter { block, pos: 0 }
    }

    #[inline]
    fn varint(&mut self) -> u64 {
        let mut v = 0u64;
        let mut shift = 0;
        loop {
            let b = self.block[self.pos];
            self.pos += 1;
            v |= ((b & 0x7f) as u64) << shift;
            if b < 0x80 {
                return v;
            }
            shift += 7;
        }
    }
}

impl<'a> Iterator for AttrIter<'a> {
    type Item = (u16, &'a [u8]);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.block.len() {
            return None;
        }
        let key = self.varint() as u16;
        let start = self.pos;
        let tag = self.block[self.pos];
        self.pos += 1;
        match tag {
            0x0a => {
                let len = self.varint() as usize;
                self.pos += len;
            }
            0x30 => {
                self.varint();
            }
            0x19 => self.pos += 8,
            0x38 => self.pos += 1,
            _ => unreachable!("unknown value tag {tag:#x}"),
        }
        Some((key, &self.block[start..self.pos]))
    }
}

/// Global table of attribute keys.
#[derive(Default)]
pub struct KeyTable {
    inner: Mutex<(HashMap<String, u16>, Vec<String>)>,
}

impl KeyTable {
    pub fn intern(&self, k: &str) -> u16 {
        let mut g = self.inner.lock().unwrap();
        if let Some(&id) = g.0.get(k) {
            return id;
        }
        let id = g.1.len() as u16;
        g.1.push(k.to_string());
        g.0.insert(k.to_string(), id);
        id
    }
    /// Key names by id, as interned so far.
    pub fn names(&self) -> Vec<String> {
        self.inner.lock().unwrap().1.clone()
    }
    /// The name of an interned key.
    pub fn name(&self, id: u16) -> String {
        self.inner.lock().unwrap().1[id as usize].clone()
    }
    pub fn into_vec(self) -> Vec<String> {
        self.inner.into_inner().unwrap().1
    }
}
