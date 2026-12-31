//! Tile-by-tile comparison of two PMTiles archives on their *uncompressed* tile bytes.

use crate::gzip::maybe_gunzip;
use crate::mvt::{self, Value};
use crate::pmtiles::{Entry, Reader, tile_id_to_zxy};
use anyhow::Result;
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use std::path::Path;

fn expand(r: &Reader) -> Vec<(u64, u32)> {
    let mut out = Vec::with_capacity(r.num_addressed as usize);
    for (i, e) in r.entries.iter().enumerate() {
        for t in 0..e.run_length as u64 {
            out.push((e.tile_id + t, i as u32));
        }
    }
    out
}

#[allow(dead_code)]
pub struct Summary {
    pub only_a: u64,
    pub only_b: u64,
    pub common: u64,
    pub identical: u64,
    pub different: u64,
}

/// Entry in A, entry in B and zoom of a group of common tiles.
type PairKey = (u32, u32, u8);

pub fn compare(a: &Path, b: &Path, max_report: usize) -> Result<Summary> {
    let ra = Reader::open(a)?;
    let rb = Reader::open(b)?;
    let ta = expand(&ra);
    let tb = expand(&rb);
    let (mut i, mut j) = (0, 0);
    let mut only_a = Vec::new();
    let mut only_b = Vec::new();
    // unique (entryA, entryB, zoom) -> first tile id and count; a run can span zooms
    let mut pairs: FxHashMap<PairKey, (u64, u64)> = FxHashMap::default();
    let mut common = 0u64;
    // ids are sorted, so the zoom only grows: zoom z + 1 starts at id (4^(z+1) - 1) / 3
    let (mut zoom, mut next_zoom_start) = (0u8, 1u64);
    while i < ta.len() || j < tb.len() {
        if j >= tb.len() || (i < ta.len() && ta[i].0 < tb[j].0) {
            only_a.push(ta[i].0);
            i += 1;
        } else if i >= ta.len() || tb[j].0 < ta[i].0 {
            only_b.push(tb[j].0);
            j += 1;
        } else {
            common += 1;
            while ta[i].0 >= next_zoom_start {
                zoom += 1;
                next_zoom_start = next_zoom_start * 4 + 1;
            }
            pairs.entry((ta[i].1, tb[j].1, zoom)).and_modify(|v| v.1 += 1).or_insert((ta[i].0, 1));
            i += 1;
            j += 1;
        }
    }
    let pair_list: Vec<(PairKey, (u64, u64))> = pairs.into_iter().collect();
    // collapse pairs pointing at identical blob offsets to avoid decompressing the same data repeatedly
    let results: Vec<(u64, u64, bool)> = pair_list
        .par_iter()
        .map(|&((ea, eb, _), (tile, count))| {
            let da = ra.tile_bytes(&ra.entries[ea as usize]);
            let db = rb.tile_bytes(&rb.entries[eb as usize]);
            let same = da == db || matches!((maybe_gunzip(da), maybe_gunzip(db)), (Ok(a), Ok(b)) if a == b);
            (tile, count, same)
        })
        .collect();
    let mut identical = 0u64;
    let mut different = 0u64;
    let mut diffs: Vec<(u64, u64)> = Vec::new();
    let mut diff_by_zoom = [0u64; 32];
    for (tile, count, same) in results {
        if same {
            identical += count;
        } else {
            different += count;
            diffs.push((tile, count));
            diff_by_zoom[tile_id_to_zxy(tile).0 as usize] += count;
        }
    }
    // classify differences: same shapes with different ring order/start vs real differences
    let shape_only: u64 = diffs
        .par_iter()
        .filter(|(t, _)| {
            let ea = ra.find(*t).unwrap();
            let eb = rb.find(*t).unwrap();
            same_shapes(&ra, ea, &rb, eb)
        })
        .map(|(_, c)| *c)
        .sum();
    let mut diffs: Vec<u64> = diffs.into_iter().map(|d| d.0).collect();
    diffs.sort();
    println!("A: {} ({} addressed, {} unique)", a.display(), ra.num_addressed, ra.num_contents);
    println!("B: {} ({} addressed, {} unique)", b.display(), rb.num_addressed, rb.num_contents);
    println!("tiles only in A: {}", only_a.len());
    for t in only_a.iter().take(max_report) {
        println!("  only A: {:?}", tile_id_to_zxy(*t));
    }
    println!("tiles only in B: {}", only_b.len());
    for t in only_b.iter().take(max_report) {
        println!("  only B: {:?}", tile_id_to_zxy(*t));
    }
    println!("common tiles: {common}, identical (uncompressed): {identical}, different: {different}");
    if different > 0 {
        let by_zoom: Vec<String> =
            diff_by_zoom.iter().enumerate().filter(|(_, c)| **c > 0).map(|(z, c)| format!("z{z}:{c}")).collect();
        println!("different tiles by zoom: {}", by_zoom.join(" "));
        println!(
            "  of which same shapes (only ring order/start differs): {shape_only}, real geometry/attribute differences: {}",
            different - shape_only
        );
        let real_only = std::env::var_os("REAL_ONLY").is_some();
        let mut shown = 0;
        for t in diffs.iter() {
            if shown >= max_report {
                break;
            }
            let ea = ra.find(*t).unwrap();
            let eb = rb.find(*t).unwrap();
            let shape = same_shapes(&ra, ea, &rb, eb);
            if real_only && shape {
                continue;
            }
            shown += 1;
            let tag = if shape { "same shape" } else { "REAL" };
            println!("  {:?} [{tag}]: {}", tile_id_to_zxy(*t), describe_difference(&ra, ea, &rb, eb));
        }
    }
    Ok(Summary { only_a: only_a.len() as u64, only_b: only_b.len() as u64, common, identical, different })
}

fn fmt_value(v: &Value) -> String {
    let s = format!("{v:?}");
    let n = s.chars().count();
    if n > 80 { format!("{}…({n} chars)", s.chars().take(80).collect::<String>()) } else { s }
}

pub fn describe_difference(ra: &Reader, ea: &Entry, rb: &Reader, eb: &Entry) -> String {
    let a = match maybe_gunzip(ra.tile_bytes(ea)).and_then(|b| mvt::decode(&b)) {
        Ok(l) => l,
        Err(e) => return format!("A undecodable: {e}"),
    };
    let b = match maybe_gunzip(rb.tile_bytes(eb)).and_then(|b| mvt::decode(&b)) {
        Ok(l) => l,
        Err(e) => return format!("B undecodable: {e}"),
    };
    let names_a: Vec<&str> = a.iter().map(|l| l.name.as_str()).collect();
    let names_b: Vec<&str> = b.iter().map(|l| l.name.as_str()).collect();
    if names_a != names_b {
        return format!("layers differ: {names_a:?} vs {names_b:?}");
    }
    for (la, lb) in a.iter().zip(b.iter()) {
        if (la.extent, la.version) != (lb.extent, lb.version) {
            return format!(
                "layer {}: extent {} version {} vs extent {} version {}",
                la.name, la.extent, la.version, lb.extent, lb.version
            );
        }
        if la.features.len() != lb.features.len() {
            let ids_a: std::collections::BTreeSet<_> = la.features.iter().map(|f| f.id).collect();
            let ids_b: std::collections::BTreeSet<_> = lb.features.iter().map(|f| f.id).collect();
            let missing: Vec<_> = ids_b.difference(&ids_a).take(3).collect();
            let extra: Vec<_> = ids_a.difference(&ids_b).take(3).collect();
            return format!(
                "layer {}: {} vs {} features (ids only in B: {:?}, only in A: {:?})",
                la.name,
                la.features.len(),
                lb.features.len(),
                missing,
                extra
            );
        }
        for (k, (fa, fb)) in la.features.iter().zip(lb.features.iter()).enumerate() {
            if fa == fb {
                continue;
            }
            if fa.id != fb.id {
                return format!("layer {} feature #{k}: id {:?} vs {:?} (order differs)", la.name, fa.id, fb.id);
            }
            if fa.geom_type != fb.geom_type {
                return format!("layer {} feature id {:?}: type {} vs {}", la.name, fa.id, fa.geom_type, fb.geom_type);
            }
            if fa.tags != fb.tags {
                if fa.tags.len() != fb.tags.len() {
                    let ka: Vec<&str> = fa.tags.iter().map(|t| t.0.as_str()).collect();
                    let kb: Vec<&str> = fb.tags.iter().map(|t| t.0.as_str()).collect();
                    return format!("layer {} feature id {:?}: tag keys {ka:?} vs {kb:?}", la.name, fa.id);
                }
                for (ta, tb) in fa.tags.iter().zip(fb.tags.iter()) {
                    if ta != tb {
                        return format!(
                            "layer {} feature id {:?}: tag {} = {} vs {} = {}",
                            la.name,
                            fa.id,
                            ta.0,
                            fmt_value(&ta.1),
                            tb.0,
                            fmt_value(&tb.1)
                        );
                    }
                }
            }
            if fa.geometry != fb.geometry {
                let first = fa.geometry.iter().zip(fb.geometry.iter()).position(|(x, y)| x != y);
                return format!(
                    "layer {} feature id {:?}: geometry differs ({} vs {} commands, first diff at {:?})",
                    la.name,
                    fa.id,
                    fa.geometry.len(),
                    fb.geometry.len(),
                    first
                );
            }
        }
        if la.extent != lb.extent || la.version != lb.version {
            return format!("layer {} extent/version differ", la.name);
        }
    }
    "decoded tiles are equal but bytes differ (key/value table order)".to_string()
}

/// Prints a decoded tile.
pub fn dump(path: &Path, z: u8, x: u32, y: u32, full: bool) -> Result<()> {
    let r = Reader::open(path)?;
    let id = crate::pmtiles::zxy_to_tile_id(z, x, y);
    let e = match r.find(id) {
        Some(e) => e,
        None => {
            println!("tile not found");
            return Ok(());
        }
    };
    let raw = maybe_gunzip(r.tile_bytes(e))?;
    println!("{} bytes compressed, {} bytes raw", e.length, raw.len());
    for l in mvt::decode(&raw)? {
        println!("layer {} ({} features)", l.name, l.features.len());
        for f in &l.features {
            let keys: Vec<&str> = f.tags.iter().map(|t| t.0.as_str()).collect();
            println!("  id={:?} type={} ncmd={} keys={:?}", f.id, f.geom_type, f.geometry.len(), keys);
            if full {
                println!("    geometry={:?}", f.geometry);
            }
        }
    }
    Ok(())
}

/// The parts of an MVT geometry, sorted, with polygon rings rotated to start at their smallest vertex so a ring
/// that only starts elsewhere compares equal. Line parts keep their vertex order.
fn decode_parts(cmds: &[u32], polygon: bool) -> Vec<Vec<(i32, i32)>> {
    let mut parts = Vec::new();
    let mut cur: Vec<(i32, i32)> = Vec::new();
    let (mut x, mut y) = (0i32, 0i32);
    let mut i = 0;
    while i < cmds.len() {
        let c = cmds[i] & 7;
        let n = (cmds[i] >> 3) as usize;
        i += 1;
        match c {
            1 | 2 => {
                for _ in 0..n {
                    if i + 1 > cmds.len() {
                        break;
                    }
                    let dx = ((cmds[i] >> 1) as i32) ^ -((cmds[i] & 1) as i32);
                    let dy = ((cmds[i + 1] >> 1) as i32) ^ -((cmds[i + 1] & 1) as i32);
                    i += 2;
                    x += dx;
                    y += dy;
                    if c == 1 && !cur.is_empty() {
                        parts.push(std::mem::take(&mut cur));
                    }
                    cur.push((x, y));
                }
            }
            7 => {}
            _ => break,
        }
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    for p in parts.iter_mut().filter(|_| polygon) {
        if let Some(min) = p.iter().enumerate().min_by_key(|(_, v)| **v).map(|(k, _)| k) {
            p.rotate_left(min);
        }
    }
    parts.sort();
    parts
}

fn same_shapes(ra: &Reader, ea: &Entry, rb: &Reader, eb: &Entry) -> bool {
    let (Ok(a), Ok(b)) = (
        maybe_gunzip(ra.tile_bytes(ea)).and_then(|b| mvt::decode(&b)),
        maybe_gunzip(rb.tile_bytes(eb)).and_then(|b| mvt::decode(&b)),
    ) else {
        return false;
    };
    if a.len() != b.len() {
        return false;
    }
    for (la, lb) in a.iter().zip(b.iter()) {
        if la.name != lb.name
            || la.extent != lb.extent
            || la.version != lb.version
            || la.features.len() != lb.features.len()
        {
            return false;
        }
        for (fa, fb) in la.features.iter().zip(lb.features.iter()) {
            if fa.id != fb.id || fa.tags != fb.tags || fa.geom_type != fb.geom_type {
                return false;
            }
            if fa.geometry != fb.geometry
                && decode_parts(&fa.geometry, fa.geom_type == 3) != decode_parts(&fb.geometry, fb.geom_type == 3)
            {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_values_are_cut_on_a_char_boundary() {
        let s = fmt_value(&Value::Str("é".repeat(100)));
        assert_eq!(s, format!("Str(\"{}…(107 chars)", "é".repeat(75)));
    }

    #[test]
    fn only_polygon_rings_are_rotated() {
        // MoveTo(0,0) LineTo(1,0) LineTo(1,1) against the same vertices starting at (1,0)
        let a = [9, 0, 0, 18, 2, 0, 0, 2];
        let b = [9, 2, 0, 18, 0, 2, 1, 1];
        assert_eq!(decode_parts(&a, true), decode_parts(&b, true));
        assert_ne!(decode_parts(&a, false), decode_parts(&b, false));
    }
}
