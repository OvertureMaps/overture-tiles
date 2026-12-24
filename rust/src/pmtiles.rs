//! PMTiles v3 reading and writing (writer layout follows Planetiler's `WriteablePmtiles`).

use crate::gzip;
use crate::javautil::put_varint;
use anyhow::{Context, Result, bail};
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

pub const HEADER_LEN: usize = 127;
const INIT_SECTION: u64 = 16384;

fn rotate(n: u64, x: &mut u64, y: &mut u64, rx: u64, ry: u64) {
    if ry == 0 {
        if rx == 1 {
            *x = n - 1 - *x;
            *y = n - 1 - *y;
        }
        std::mem::swap(x, y);
    }
}

/// Steps of the Hilbert curve for 4 zoom levels at once: for an orientation (bit 0: x and y swapped, bit 1: both
/// mirrored) and the next 4 bits of x and y, the 8 bits of the index and the orientation after them. Entry
/// `orientation << 8 | x bits << 4 | y bits` holds `index bits << 2 | next orientation`.
static HILBERT_STEPS: [u16; 1024] = hilbert_steps();

const fn hilbert_steps() -> [u16; 1024] {
    let mut table = [0u16; 1024];
    let mut i = 0;
    while i < 1024 {
        let (mut swap, mut mirror) = (i >> 8 & 1, i >> 9 & 1);
        let (x, y) = (i >> 4 & 15, i & 15);
        let mut d = 0;
        let mut bit = 4;
        while bit > 0 {
            bit -= 1;
            let (mut rx, mut ry) = ((x >> bit & 1) ^ mirror, (y >> bit & 1) ^ mirror);
            if swap == 1 {
                (rx, ry) = (ry, rx);
            }
            d = d << 2 | ((3 * rx) ^ ry);
            // the quadrant's rotation, as `rotate` applies it to the remaining bits
            if ry == 0 {
                swap ^= 1;
                mirror ^= rx;
            }
        }
        table[i] = (d << 2 | mirror << 1 | swap) as u16;
        i += 1;
    }
    table
}

/// PMTiles tile id for (z, x, y): Hilbert curve index within the zoom plus the count of lower-zoom tiles.
pub fn zxy_to_tile_id(z: u8, x: u32, y: u32) -> u64 {
    let acc: u64 = ((1u64 << (2 * z as u64)) - 1) / 3;
    // 4 levels at a time from the top; leading zero levels only swap x and y, so an odd number of them starts
    // the curve swapped
    let steps = (z as u32).div_ceil(4);
    let mut state = (steps * 4 - z as u32) & 1;
    let mut d = 0u64;
    let mut shift = steps * 4;
    while shift > 0 {
        shift -= 4;
        let e = HILBERT_STEPS[(state << 8 | (x >> shift & 15) << 4 | (y >> shift & 15)) as usize];
        d = d << 8 | (e >> 2) as u64;
        state = (e & 3) as u32;
    }
    acc + d
}

/// [`zxy_to_tile_id`] one level at a time, as the PMTiles specification writes it.
#[cfg(test)]
fn zxy_to_tile_id_reference(z: u8, x: u32, y: u32) -> u64 {
    let acc: u64 = ((1u64 << (2 * z as u64)) - 1) / 3;
    let n = 1u64 << z;
    let (mut x, mut y) = (x as u64, y as u64);
    let mut d = 0u64;
    let mut s = n / 2;
    while s > 0 {
        let rx = ((x & s) > 0) as u64;
        let ry = ((y & s) > 0) as u64;
        d += s * s * ((3 * rx) ^ ry);
        rotate(n, &mut x, &mut y, rx, ry);
        s /= 2;
    }
    acc + d
}

pub fn tile_id_to_zxy(id: u64) -> (u8, u32, u32) {
    let mut acc = 0u64;
    for z in 0..32u8 {
        let num = 1u64 << (2 * z as u64);
        if acc + num > id {
            let n = 1u64 << z;
            let mut t = id - acc;
            let (mut x, mut y) = (0u64, 0u64);
            let mut s = 1u64;
            while s < n {
                let rx = 1 & (t / 2);
                let ry = 1 & (t ^ rx);
                rotate(s, &mut x, &mut y, rx, ry);
                x += s * rx;
                y += s * ry;
                t /= 4;
                s *= 2;
            }
            return (z, x as u32, y as u32);
        }
        acc += num;
    }
    panic!("tile id out of range")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub tile_id: u64,
    pub offset: u64,
    pub length: u32,
    pub run_length: u32,
}

fn directory_to_bytes(entries: &[Entry]) -> Vec<u8> {
    let mut out = Vec::with_capacity(entries.len() * 6);
    put_varint(&mut out, entries.len() as u64);
    let mut last = 0u64;
    for e in entries {
        put_varint(&mut out, e.tile_id - last);
        last = e.tile_id;
    }
    for e in entries {
        put_varint(&mut out, e.run_length as u64);
    }
    for e in entries {
        put_varint(&mut out, e.length as u64);
    }
    let mut prev: Option<&Entry> = None;
    for e in entries {
        match prev {
            Some(p) if e.offset == p.offset + p.length as u64 => put_varint(&mut out, 0),
            _ => put_varint(&mut out, e.offset + 1),
        }
        prev = Some(e);
    }
    out
}

/// `WriteablePmtiles.makeDirectories`: returns (root, leaves)
fn make_directories(entries: &[Entry]) -> (Vec<u8>, Vec<u8>) {
    use rayon::prelude::*;
    if entries.len() < 16384 {
        let root = gzip::gzip_compat(&directory_to_bytes(entries));
        if root.len() < INIT_SECTION as usize - HEADER_LEN {
            return (root, Vec::new());
        }
    }
    let mut leaf_size = ((entries.len() as f64 / 3500.0) as usize).max(4096);
    loop {
        // tens of millions of entries take seconds to compress on one thread
        let compressed: Vec<Vec<u8>> =
            entries.par_chunks(leaf_size).map(|chunk| gzip::gzip_compat(&directory_to_bytes(chunk))).collect();
        let mut root_entries = Vec::new();
        let mut leaves = Vec::new();
        for (chunk, leaf) in entries.chunks(leaf_size).zip(compressed) {
            root_entries.push(Entry {
                tile_id: chunk[0].tile_id,
                offset: leaves.len() as u64,
                length: leaf.len() as u32,
                run_length: 0,
            });
            leaves.extend_from_slice(&leaf);
        }
        let root = gzip::gzip_compat(&directory_to_bytes(&root_entries));
        if root.len() < INIT_SECTION as usize - HEADER_LEN {
            return (root, leaves);
        }
        leaf_size = (leaf_size as f64 * 1.2) as usize;
    }
}

pub struct HeaderInfo {
    /// 1 for MVT, 6 for MLT
    pub tile_type: u8,
    /// 1 for none, 2 for gzip
    pub tile_compression: u8,
    pub min_zoom: u8,
    pub max_zoom: u8,
    pub bounds: [f64; 4],
    pub center: [f64; 2],
    pub center_zoom: u8,
}

pub struct Writer {
    out: BufWriter<File>,
    current_offset: u64,
    entries: Vec<Entry>,
    num_addressed: u64,
    num_contents: u64,
}

impl Writer {
    pub fn create(path: &Path) -> Result<Writer> {
        let f = File::create(path).with_context(|| format!("creating {}", path.display()))?;
        let mut out = BufWriter::with_capacity(8 << 20, f);
        out.write_all(&vec![0u8; INIT_SECTION as usize])?;
        Ok(Writer { out, current_offset: 0, entries: Vec::new(), num_addressed: 0, num_contents: 0 })
    }

    /// Writes new tile content, returns its offset.
    pub fn write_new(&mut self, tile_id: u64, data: &[u8]) -> Result<u64> {
        self.check_order(tile_id)?;
        self.num_addressed += 1;
        self.num_contents += 1;
        let offset = self.current_offset;
        self.entries.push(Entry { tile_id, offset, length: data.len() as u32, run_length: 1 });
        self.out.write_all(data)?;
        self.current_offset += data.len() as u64;
        Ok(offset)
    }

    /// Adds a tile that references previously written content.
    pub fn write_dup(&mut self, tile_id: u64, offset: u64, length: u32) -> Result<()> {
        self.check_order(tile_id)?;
        self.num_addressed += 1;
        if let Some(last) = self.entries.last_mut() {
            if last.tile_id + last.run_length as u64 == tile_id && last.offset == offset {
                last.run_length += 1;
                return Ok(());
            }
        }
        self.entries.push(Entry { tile_id, offset, length, run_length: 1 });
        Ok(())
    }

    fn check_order(&self, tile_id: u64) -> Result<()> {
        if let Some(last) = self.entries.last() {
            if tile_id < last.tile_id + last.run_length as u64 {
                bail!("tiles written out of order: {tile_id} after {}", last.tile_id);
            }
        }
        Ok(())
    }

    pub fn finish(mut self, metadata_json: &[u8], h: &HeaderInfo) -> Result<(u64, u64, u64)> {
        let (root, leaves) = make_directories(&self.entries);
        let json = gzip::gzip_compat(metadata_json);
        self.out.write_all(&json)?;
        self.out.write_all(&leaves)?;
        let e7 = |v: f64| (v * 10_000_000.0) as i32;
        let mut hdr = Vec::with_capacity(HEADER_LEN);
        hdr.extend_from_slice(b"PMTiles");
        hdr.push(3);
        for v in [
            HEADER_LEN as u64,
            root.len() as u64,
            INIT_SECTION + self.current_offset,
            json.len() as u64,
            INIT_SECTION + self.current_offset + json.len() as u64,
            leaves.len() as u64,
            INIT_SECTION,
            self.current_offset,
            self.num_addressed,
            self.entries.len() as u64,
            self.num_contents,
        ] {
            hdr.extend_from_slice(&v.to_le_bytes());
        }
        hdr.push(1); // clustered
        hdr.push(2); // internal compression gzip
        hdr.push(h.tile_compression);
        hdr.push(h.tile_type);
        hdr.push(h.min_zoom);
        hdr.push(h.max_zoom);
        for v in [e7(h.bounds[0]), e7(h.bounds[1]), e7(h.bounds[2]), e7(h.bounds[3])] {
            hdr.extend_from_slice(&v.to_le_bytes());
        }
        hdr.push(h.center_zoom);
        hdr.extend_from_slice(&e7(h.center[0]).to_le_bytes());
        hdr.extend_from_slice(&e7(h.center[1]).to_le_bytes());
        debug_assert_eq!(hdr.len(), HEADER_LEN);
        self.out.flush()?;
        let mut f = self.out.into_inner().map_err(|e| e.into_error())?;
        f.seek(SeekFrom::Start(0))?;
        f.write_all(&hdr)?;
        f.write_all(&root)?;
        Ok((self.num_addressed, self.entries.len() as u64, self.num_contents))
    }
}

#[allow(dead_code)]
pub struct Reader {
    pub data: memmap2::Mmap,
    pub entries: Vec<Entry>,
    pub tile_data_offset: u64,
    pub metadata: Vec<u8>,
    pub num_addressed: u64,
    pub num_contents: u64,
}

fn read_varint(b: &[u8], pos: &mut usize) -> Result<u64> {
    let mut r = 0u64;
    let mut s = 0;
    loop {
        let x = *b.get(*pos).context("truncated varint")?;
        *pos += 1;
        r |= ((x & 0x7f) as u64) << s;
        if x < 0x80 {
            return Ok(r);
        }
        s += 7;
    }
}

fn parse_directory(b: &[u8]) -> Result<Vec<Entry>> {
    let mut p = 0;
    let n = read_varint(b, &mut p)? as usize;
    let mut entries = vec![Entry { tile_id: 0, offset: 0, length: 0, run_length: 0 }; n];
    let mut last = 0u64;
    for e in entries.iter_mut() {
        last += read_varint(b, &mut p)?;
        e.tile_id = last;
    }
    for e in entries.iter_mut() {
        e.run_length = read_varint(b, &mut p)? as u32;
    }
    for e in entries.iter_mut() {
        e.length = read_varint(b, &mut p)? as u32;
    }
    for i in 0..n {
        let v = read_varint(b, &mut p)?;
        entries[i].offset = if v == 0 && i > 0 { entries[i - 1].offset + entries[i - 1].length as u64 } else { v - 1 };
    }
    Ok(entries)
}

impl Reader {
    pub fn open(path: &Path) -> Result<Reader> {
        let f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let data = unsafe { memmap2::Mmap::map(&f)? };
        if data.len() < HEADER_LEN || &data[0..7] != b"PMTiles" {
            bail!("{} is not a PMTiles v3 file", path.display());
        }
        let u64_at = |o: usize| u64::from_le_bytes(data[o..o + 8].try_into().unwrap());
        let (root_off, root_len) = (u64_at(8), u64_at(16));
        let (meta_off, meta_len) = (u64_at(24), u64_at(32));
        let leaf_off = u64_at(40);
        let tile_data_offset = u64_at(56);
        let num_addressed = u64_at(72);
        let num_contents = u64_at(88);
        let root = gzip::gunzip(&data[root_off as usize..(root_off + root_len) as usize])?;
        let mut entries = Vec::new();
        let mut stack = vec![parse_directory(&root)?];
        // depth-first expansion keeps tile id order
        let mut out_stack: Vec<std::vec::IntoIter<Entry>> = vec![stack.pop().unwrap().into_iter()];
        while let Some(it) = out_stack.last_mut() {
            match it.next() {
                None => {
                    out_stack.pop();
                }
                Some(e) if e.run_length == 0 => {
                    let start = (leaf_off + e.offset) as usize;
                    let leaf = gzip::gunzip(&data[start..start + e.length as usize])?;
                    out_stack.push(parse_directory(&leaf)?.into_iter());
                }
                Some(e) => entries.push(e),
            }
        }
        let metadata = gzip::gunzip(&data[meta_off as usize..(meta_off + meta_len) as usize])?;
        Ok(Reader { data, entries, tile_data_offset, metadata, num_addressed, num_contents })
    }

    pub fn tile_bytes(&self, e: &Entry) -> &[u8] {
        let start = (self.tile_data_offset + e.offset) as usize;
        &self.data[start..start + e.length as usize]
    }

    /// Finds the entry covering `tile_id`.
    pub fn find(&self, tile_id: u64) -> Option<&Entry> {
        let i = self.entries.partition_point(|e| e.tile_id <= tile_id);
        if i == 0 {
            return None;
        }
        let e = &self.entries[i - 1];
        if tile_id < e.tile_id + e.run_length as u64 { Some(e) } else { None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tile_ids_match_spec() {
        assert_eq!(zxy_to_tile_id(0, 0, 0), 0);
        assert_eq!(zxy_to_tile_id(1, 0, 0), 1);
        assert_eq!(zxy_to_tile_id(1, 0, 1), 2);
        assert_eq!(zxy_to_tile_id(1, 1, 1), 3);
        assert_eq!(zxy_to_tile_id(1, 1, 0), 4);
        assert_eq!(zxy_to_tile_id(2, 0, 0), 5);
        for z in 0..8u8 {
            for x in 0..(1u32 << z) {
                for y in 0..(1u32 << z) {
                    assert_eq!(tile_id_to_zxy(zxy_to_tile_id(z, x, y)), (z, x, y));
                }
            }
        }
    }

    #[test]
    fn tile_ids_match_the_level_by_level_curve() {
        for z in 0..=9u8 {
            for x in 0..(1u32 << z) {
                for y in 0..(1u32 << z) {
                    assert_eq!(zxy_to_tile_id(z, x, y), zxy_to_tile_id_reference(z, x, y), "{z}/{x}/{y}");
                }
            }
        }
        let mut s = 99u64;
        let mut next = || {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (s >> 33) as u32
        };
        for z in 10..=26u8 {
            for _ in 0..20_000 {
                let (x, y) = (next() % (1 << z), next() % (1 << z));
                assert_eq!(zxy_to_tile_id(z, x, y), zxy_to_tile_id_reference(z, x, y), "{z}/{x}/{y}");
            }
        }
    }
}
