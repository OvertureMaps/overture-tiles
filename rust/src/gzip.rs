//! Tile compression.
//!
//! `compat` reproduces Java's `GZIPOutputStream` byte for byte (zlib level 6, OS=255 header);
//! `fast`/`max` use libdeflate, whose output decompresses to the same bytes.

use anyhow::Result;
use libdeflate_sys::{
    libdeflate_alloc_compressor, libdeflate_compressor, libdeflate_free_compressor, libdeflate_gzip_compress,
    libdeflate_gzip_compress_bound,
};
use std::io::{Read, Write};
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Compression {
    /// libdeflate's level 6 parser with limits that suit these tiles: fast, slightly smaller than Planetiler
    Fast,
    /// zlib level 6 with Java's gzip header: byte-identical to Planetiler's gzipped tiles
    Compat,
    /// libdeflate level 12: smallest standard gzip, slower
    Max,
    /// store tiles uncompressed
    None,
}

const JAVA_GZIP_HEADER: [u8; 10] = [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];

/// Java `GZIPOutputStream` equivalent (Planetiler's `Gzip.gzip`).
pub fn gzip_compat(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() / 4 + 32);
    out.extend_from_slice(&JAVA_GZIP_HEADER);
    let mut enc = flate2::write::DeflateEncoder::new(out, flate2::Compression::new(6));
    enc.write_all(data).unwrap();
    let mut out = enc.finish().unwrap();
    let mut crc = flate2::Crc::new();
    crc.update(data);
    out.extend_from_slice(&crc.sum().to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

/// The limits `fast` gives libdeflate's lazy parser (its levels 5 to 7): how many earlier matches it tries at a
/// position, and the match length at which it stops looking. Level 6 uses 35 and 65. On samples of every theme's
/// production tiles, 12 and 258 (never stop early) compress 7 to 17% faster on a Graviton3 core, and to 0.1% fewer
/// bytes over the six themes: their long, repetitive attribute strings give a long match within a few tries.
const FAST_SEARCH_DEPTH: u32 = 12;
const FAST_NICE_LENGTH: u32 = 258;

/// Where libdeflate 1.26 keeps a compressor's level, search depth and nice match length, in bytes from the start
/// of its `struct libdeflate_compressor` on 64-bit targets. It has no API to set the last two.
const LEVEL_AT: usize = 16;
const SEARCH_DEPTH_AT: usize = 32;
const NICE_LENGTH_AT: usize = 36;

/// # Safety
/// `c` is a compressor from `libdeflate_alloc_compressor`, whose struct is far larger than these offsets.
unsafe fn limit(c: *mut libdeflate_compressor, at: usize) -> *mut u32 {
    unsafe { (c as *mut u8).add(at) as *mut u32 }
}

/// Whether the linked libdeflate keeps its limits where [`FAST_SEARCH_DEPTH`] can be set: its levels 5 to 7 must
/// show the level, depth and nice length that libdeflate's source gives them at the known offsets.
fn limits_are_where_expected() -> bool {
    static KNOWN: OnceLock<bool> = OnceLock::new();
    *KNOWN.get_or_init(|| {
        cfg!(target_pointer_width = "64")
            && [(5u32, 16u32, 30u32), (6, 35, 65), (7, 100, 130)].iter().all(|&(level, depth, nice)| unsafe {
                let c = libdeflate_alloc_compressor(level as i32);
                if c.is_null() {
                    return false;
                }
                let found =
                    (limit(c, LEVEL_AT).read(), limit(c, SEARCH_DEPTH_AT).read(), limit(c, NICE_LENGTH_AT).read());
                libdeflate_free_compressor(c);
                found == (level, depth, nice)
            })
    })
}

/// A libdeflate compressor and the buffer it compresses into, kept by each thread.
struct Gzip {
    compressor: *mut libdeflate_compressor,
    buffer: Vec<u8>,
}

impl Gzip {
    fn new(mode: Compression) -> Gzip {
        let level = if mode == Compression::Max { 12 } else { 6 };
        let compressor = unsafe { libdeflate_alloc_compressor(level) };
        assert!(!compressor.is_null(), "out of memory");
        if mode == Compression::Fast && limits_are_where_expected() {
            // SAFETY: the offsets hold these two fields, as just checked on three levels
            unsafe {
                limit(compressor, SEARCH_DEPTH_AT).write(FAST_SEARCH_DEPTH);
                limit(compressor, NICE_LENGTH_AT).write(FAST_NICE_LENGTH);
            }
        }
        Gzip { compressor, buffer: Vec::new() }
    }

    /// Compresses into the reused buffer and returns a copy of the right size: tiles wait in a queue for the
    /// writer, so they shouldn't hold a buffer sized for the worst case.
    fn compress(&mut self, data: &[u8]) -> Vec<u8> {
        unsafe {
            let bound = libdeflate_gzip_compress_bound(self.compressor, data.len());
            if self.buffer.len() < bound {
                self.buffer.resize(bound, 0);
            }
            let n = libdeflate_gzip_compress(
                self.compressor,
                data.as_ptr().cast(),
                data.len(),
                self.buffer.as_mut_ptr().cast(),
                self.buffer.len(),
            );
            assert!(n > 0, "libdeflate needs more than its own bound");
            self.buffer[..n].to_vec()
        }
    }
}

impl Drop for Gzip {
    fn drop(&mut self) {
        unsafe { libdeflate_free_compressor(self.compressor) }
    }
}

thread_local! {
    static COMPRESSORS: std::cell::RefCell<Vec<(Compression, Gzip)>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn libdeflate_gzip(data: &[u8], mode: Compression) -> Vec<u8> {
    COMPRESSORS.with(|c| {
        let mut c = c.borrow_mut();
        let idx = match c.iter().position(|(m, _)| *m == mode) {
            Some(i) => i,
            None => {
                c.push((mode, Gzip::new(mode)));
                c.len() - 1
            }
        };
        c[idx].1.compress(data)
    })
}

pub fn compress(data: &[u8], mode: Compression) -> Vec<u8> {
    match mode {
        Compression::Compat => gzip_compat(data),
        Compression::Fast | Compression::Max => libdeflate_gzip(data, mode),
        Compression::None => data.to_vec(),
    }
}

pub fn gunzip(data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len() * 4);
    flate2::read::GzDecoder::new(data).read_to_end(&mut out)?;
    Ok(out)
}

/// Decompresses a tile that may or may not be gzipped.
pub fn maybe_gunzip(data: &[u8]) -> Result<Vec<u8>> {
    if data.len() >= 2 && data[0] == 0x1f && data[1] == 0x8b { gunzip(data) } else { Ok(data.to_vec()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_sets_its_limits_and_tiles_round_trip() {
        // if a libdeflate upgrade moves the limits, `fast` would quietly be level 6 again: update the offsets
        assert!(limits_are_where_expected());
        // records that repeat with small changes, like a tile's attribute values
        let mut data = Vec::new();
        for i in 0..20_000u64 {
            let id = i.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            data.extend_from_slice(
                format!(
                    "{{\"id\":\"{id:016x}\",\"dataset\":\"OpenStreetMap\",\"record_id\":\"w{}@{}\"}}",
                    i * 31,
                    i % 7
                )
                .as_bytes(),
            );
        }
        for mode in [Compression::Fast, Compression::Max, Compression::Compat, Compression::None] {
            assert_eq!(maybe_gunzip(&compress(&data, mode)).unwrap(), data, "{mode:?}");
        }
        // level 6 itself gives other bytes
        let level6 = unsafe {
            let c = libdeflate_alloc_compressor(6);
            let mut out = vec![0u8; libdeflate_gzip_compress_bound(c, data.len())];
            let n = libdeflate_gzip_compress(c, data.as_ptr().cast(), data.len(), out.as_mut_ptr().cast(), out.len());
            libdeflate_free_compressor(c);
            out.truncate(n);
            out
        };
        assert_ne!(compress(&data, Compression::Fast), level6);
    }
}
