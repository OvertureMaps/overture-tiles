//! Bit-exact re-implementations of the Java/JDK behaviours that leak into Planetiler's output:
//! `String.hashCode`, `java.util.HashMap` iteration order, `Math.round`, `Double.toString`,
//! FNV-1a hashing and msgpack's ordering of packed longs.

/// `java.lang.String#hashCode` (computed over UTF-16 code units).
pub fn string_hash(s: &str) -> i32 {
    let mut h: i32 = 0;
    for u in s.encode_utf16() {
        h = h.wrapping_mul(31).wrapping_add(u as i32);
    }
    h
}

/// `java.util.HashMap#hash` spreading of a key hash code.
#[inline]
pub fn spread(h: i32) -> u32 {
    let h = h as u32;
    h ^ (h >> 16)
}

/// `HashMap.tableSizeFor`: smallest power of two >= cap (minimum 1).
pub fn table_size_for(cap: usize) -> usize {
    cap.max(1).next_power_of_two().min(1 << 30)
}

/// Initial capacity argument used by `HashMap.newHashMap(numMappings)`.
pub fn new_hashmap_initial_capacity(num_mappings: usize) -> usize {
    (num_mappings as f64 / 0.75).ceil() as usize
}

/// Returns the iteration order (indices into `hashes`) of a `java.util.HashMap` constructed with
/// `new HashMap(initial_capacity)` after inserting distinct keys with the given (spread) hashes in order.
///
/// Simulates resizes, including the resize triggered by `treeifyBin` on small tables. Returns `None` if a
/// bin would be converted into a red-black tree, whose iteration order is not modelled.
pub fn hashmap_order(hashes: &[u32], initial_capacity: usize) -> Option<Vec<usize>> {
    let n = hashes.len();
    if n == 0 {
        return Some(Vec::new());
    }
    // the table is allocated lazily on the first put with capacity = tableSizeFor(initialCapacity)
    let mut cap = table_size_for(initial_capacity);
    let mut thr = threshold_for(cap);
    let mut counts = vec![0u32; cap];
    let mut size = 0usize;
    for (i, &h) in hashes.iter().enumerate() {
        let b = (h as usize) & (cap - 1);
        counts[b] += 1;
        if counts[b] >= 9 {
            // binCount >= TREEIFY_THRESHOLD - 1 -> treeifyBin
            if cap < 64 {
                resize(&mut cap, &mut thr, &mut counts, &hashes[..=i]);
            } else {
                return None;
            }
        }
        size += 1;
        if size > thr {
            resize(&mut cap, &mut thr, &mut counts, &hashes[..=i]);
        }
    }
    let mask = cap - 1;
    let mut idx: Vec<usize> = (0..n).collect();
    idx.sort_by_key(|&i| ((hashes[i] as usize) & mask, i));
    Some(idx)
}

fn threshold_for(cap: usize) -> usize {
    ((cap as f32) * 0.75f32) as usize
}

fn resize(cap: &mut usize, thr: &mut usize, counts: &mut Vec<u32>, inserted: &[u32]) {
    let old_cap = *cap;
    let new_cap = old_cap << 1;
    *thr = if old_cap >= 16 { *thr << 1 } else { threshold_for(new_cap) };
    *cap = new_cap;
    counts.clear();
    counts.resize(new_cap, 0);
    for &h in inserted {
        counts[(h as usize) & (new_cap - 1)] += 1;
    }
}

/// Iteration order of a `HashMap.newHashMap(num_mappings)` with `keys` inserted in order.
pub fn hashmap_order_for_keys<S: AsRef<str>>(keys: &[S], initial_capacity: usize) -> Option<Vec<usize>> {
    let hashes: Vec<u32> = keys.iter().map(|k| spread(string_hash(k.as_ref()))).collect();
    hashmap_order(&hashes, initial_capacity)
}

/// `java.lang.Math#round(double)`.
#[inline]
pub fn java_round(a: f64) -> i64 {
    let long_bits = a.to_bits() as i64;
    let biased_exp = (long_bits & 0x7ff0_0000_0000_0000) >> 52;
    let shift = (53 - 2 + 1023) - biased_exp;
    if (shift & -64) == 0 {
        let mut r = (long_bits & 0x000f_ffff_ffff_ffff) | 0x0010_0000_0000_0000;
        if long_bits < 0 {
            r = -r;
        }
        ((r >> shift) + 1) >> 1
    } else {
        a as i64
    }
}

/// `java.lang.Double#toString(double)` (JDK 19+ shortest-repr algorithm).
pub fn double_to_string(v: f64, out: &mut String) {
    if v.is_nan() {
        out.push_str("NaN");
        return;
    }
    if v.is_infinite() {
        out.push_str(if v > 0.0 { "Infinity" } else { "-Infinity" });
        return;
    }
    if v == 0.0 {
        out.push_str(if v.is_sign_negative() { "-0.0" } else { "0.0" });
        return;
    }
    let mut buf = ryu::Buffer::new();
    let s = buf.format_finite(v);
    let (neg, s) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s),
    };
    // split ryu output into significant digits and decimal exponent k so that v = 0.d1d2...dn * 10^k
    let (mant, exp10): (&str, i32) = match s.find('e') {
        Some(p) => (&s[..p], s[p + 1..].parse().unwrap()),
        None => (s, 0),
    };
    let (int_part, frac_part) = match mant.find('.') {
        Some(p) => (&mant[..p], &mant[p + 1..]),
        None => (mant, ""),
    };
    let mut digits: Vec<u8> = Vec::with_capacity(20);
    digits.extend(int_part.bytes());
    digits.extend(frac_part.bytes());
    let mut k = int_part.len() as i32 + exp10;
    // strip leading zeros
    while digits.len() > 1 && digits[0] == b'0' {
        digits.remove(0);
        k -= 1;
    }
    while digits.len() > 1 && *digits.last().unwrap() == b'0' {
        digits.pop();
    }
    if neg {
        out.push('-');
    }
    let n = digits.len() as i32;
    if 0 < k && k <= 7 {
        // plain notation with the decimal point inside or after the digits
        if n <= k {
            out.push_str(std::str::from_utf8(&digits).unwrap());
            for _ in 0..(k - n) {
                out.push('0');
            }
            out.push_str(".0");
        } else {
            out.push_str(std::str::from_utf8(&digits[..k as usize]).unwrap());
            out.push('.');
            out.push_str(std::str::from_utf8(&digits[k as usize..]).unwrap());
        }
    } else if -3 < k && k <= 0 {
        out.push_str("0.");
        for _ in 0..(-k) {
            out.push('0');
        }
        out.push_str(std::str::from_utf8(&digits).unwrap());
    } else {
        out.push(digits[0] as char);
        out.push('.');
        if n > 1 {
            out.push_str(std::str::from_utf8(&digits[1..]).unwrap());
        } else {
            out.push('0');
        }
        out.push('E');
        out.push_str(&(k - 1).to_string());
    }
}

/// FNV-1a 64-bit hash, as in Planetiler's `Hashing.fnv1a64`.
pub fn fnv1a64(data: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in data {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Maps a Java `long` to a `u64` whose natural order equals the unsigned-lexicographic order of its
/// msgpack encoding (`MessagePacker.packLong`), which is how Planetiler breaks ties between features
/// with the same sort key.
pub fn msgpack_long_order(v: i64) -> u64 {
    if v >= 0 {
        // positive fixint < uint8 < uint16 < uint32 < uint64: numeric order
        v as u64
    } else {
        // negative classes sort after all non-negatives, ordered by type byte:
        // int8 (0xd0) < int16 (0xd1) < int32 (0xd2) < int64 (0xd3) < negative fixint (0xe0..0xff),
        // ascending numeric order within each class
        const BASE: u64 = 1 << 63;
        let v128 = v as i128;
        let (class_start, class_min): (u64, i128) = if v >= -32 {
            // negative fixint [-32, -1]
            (96 + 32640 + ((1u64 << 31) - 32768) + ((1u64 << 63) - (1u64 << 31)), -32)
        } else if v >= -(1 << 7) {
            // int8 [-128, -33]
            (0, -128)
        } else if v >= -(1 << 15) {
            // int16 [-32768, -129]
            (96, -32768)
        } else if v >= -(1i64 << 31) {
            // int32 [-2^31, -32769]
            (96 + 32640, -(1i128 << 31))
        } else {
            // int64 [-2^63, -2^31 - 1]
            (96 + 32640 + ((1u64 << 31) - 32768), -(1i128 << 63))
        };
        BASE + class_start + (v128 - class_min) as u64
    }
}

/// Appends a protobuf/varint encoding of `v`.
#[inline]
pub fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
pub fn varint_len(mut v: u64) -> usize {
    let mut n = 1;
    while v >= 0x80 {
        v >>= 7;
        n += 1;
    }
    n
}

#[inline]
pub fn zigzag32(n: i32) -> u32 {
    ((n << 1) ^ (n >> 31)) as u32
}

#[inline]
pub fn zigzag64(n: i64) -> u64 {
    ((n << 1) ^ (n >> 63)) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d2s(v: f64) -> String {
        let mut s = String::new();
        double_to_string(v, &mut s);
        s
    }

    #[test]
    fn doubles_like_java() {
        assert_eq!(d2s(1.0), "1.0");
        assert_eq!(d2s(100.0), "100.0");
        assert_eq!(d2s(0.1), "0.1");
        assert_eq!(d2s(0.001), "0.001");
        assert_eq!(d2s(0.0001), "1.0E-4");
        assert_eq!(d2s(1234567.0), "1234567.0");
        assert_eq!(d2s(12345678.0), "1.2345678E7");
        assert_eq!(d2s(1e7), "1.0E7");
        assert_eq!(d2s(-2.5), "-2.5");
        assert_eq!(d2s(0.30000000000000004), "0.30000000000000004");
        assert_eq!(d2s(123.456), "123.456");
        assert_eq!(d2s(1.5e-10), "1.5E-10");
        assert_eq!(d2s(0.85), "0.85");
    }

    #[test]
    fn rounding_like_java() {
        assert_eq!(java_round(2.5), 3);
        assert_eq!(java_round(-2.5), -2);
        assert_eq!(java_round(-0.5), 0);
        assert_eq!(java_round(0.49999999999999994), 0);
        assert_eq!(java_round(-1.5), -1);
        assert_eq!(java_round(1e20), i64::MAX);
        assert_eq!(java_round(f64::NAN), 0);
    }

    #[test]
    fn hashmap_order_matches_observed_planetiler_output() {
        let keys = ["property", "dataset", "license", "record_id", "update_time", "provider", "resource", "version"];
        let order = hashmap_order_for_keys(&keys, new_hashmap_initial_capacity(20)).unwrap();
        let got: Vec<&str> = order.iter().map(|&i| keys[i]).collect();
        assert_eq!(
            got,
            ["resource", "version", "license", "record_id", "update_time", "provider", "property", "dataset"]
        );
    }

    #[test]
    fn msgpack_order_is_monotonic_per_encoding() {
        let mut vals = vec![
            0i64,
            1,
            127,
            128,
            255,
            256,
            65535,
            65536,
            1 << 32,
            i64::MAX,
            -128,
            -33,
            -32768,
            -129,
            -(1 << 31),
            -32769,
            i64::MIN,
            -(1i64 << 31) - 1,
            -32,
            -1,
        ];
        vals.sort_by_key(|&v| msgpack_long_order(v));
        assert_eq!(
            vals,
            vec![
                0,
                1,
                127,
                128,
                255,
                256,
                65535,
                65536,
                1 << 32,
                i64::MAX,
                -128,
                -33,
                -32768,
                -129,
                -(1 << 31),
                -32769,
                i64::MIN,
                -(1i64 << 31) - 1,
                -32,
                -1
            ]
        );
    }
}
