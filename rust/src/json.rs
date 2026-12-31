//! Serializes Arrow values exactly like Planetiler's `Struct#asJson()`: parquet groups become
//! `java.util.HashMap`s (`HashMap.newHashMap(2 * fieldCount)`, null fields omitted), parquet maps become
//! `new MapGroup()` hash maps (`HashMap.newHashMap(20)`, entries with null key/value omitted) and the
//! result is written by Jackson (`Double.toString` for doubles, standard escaping, no ASCII escaping).

use crate::javautil::{
    double_to_string, hashmap_order, new_hashmap_initial_capacity, spread, string_hash, table_size_for,
};
use anyhow::{Result, bail};
use arrow_array::cast::AsArray;
use arrow_array::types::*;
use arrow_array::{Array, BooleanArray, PrimitiveArray, StructArray};
use arrow_schema::DataType;

pub enum Node<'a> {
    Utf8(&'a arrow_array::StringArray),
    LargeUtf8(&'a arrow_array::LargeStringArray),
    Utf8View(&'a arrow_array::StringViewArray),
    I8(&'a PrimitiveArray<Int8Type>),
    I16(&'a PrimitiveArray<Int16Type>),
    I32(&'a PrimitiveArray<Int32Type>),
    I64(&'a PrimitiveArray<Int64Type>),
    U8(&'a PrimitiveArray<UInt8Type>),
    U16(&'a PrimitiveArray<UInt16Type>),
    U32(&'a PrimitiveArray<UInt32Type>),
    F32(&'a PrimitiveArray<Float32Type>),
    F64(&'a PrimitiveArray<Float64Type>),
    Bool(&'a BooleanArray),
    Struct(Box<StructNode<'a>>),
    List { arr: &'a dyn Array, offsets: &'a [i32], child: Box<Node<'a>> },
    LargeList { arr: &'a dyn Array, offsets: &'a [i64], child: Box<Node<'a>> },
    Map { arr: &'a dyn Array, offsets: &'a [i32], keys: Box<Node<'a>>, values: Box<Node<'a>> },
    Null,
}

pub struct StructNode<'a> {
    arr: &'a StructArray,
    names: Vec<String>,
    /// each name as written in JSON: quoted, escaped and followed by the colon
    quoted: Vec<String>,
    children: Vec<Node<'a>>,
    hashes: Vec<u32>,
    /// iteration order over all fields when no resize can happen
    static_order: Option<Vec<usize>>,
    initial_capacity: usize,
}

impl<'a> Node<'a> {
    pub fn build(arr: &'a dyn Array) -> Result<Node<'a>> {
        Ok(match arr.data_type() {
            DataType::Utf8 => Node::Utf8(arr.as_string::<i32>()),
            DataType::LargeUtf8 => Node::LargeUtf8(arr.as_string::<i64>()),
            DataType::Utf8View => Node::Utf8View(arr.as_string_view()),
            DataType::Int8 => Node::I8(arr.as_primitive()),
            DataType::Int16 => Node::I16(arr.as_primitive()),
            DataType::Int32 => Node::I32(arr.as_primitive()),
            DataType::Int64 => Node::I64(arr.as_primitive()),
            DataType::UInt8 => Node::U8(arr.as_primitive()),
            DataType::UInt16 => Node::U16(arr.as_primitive()),
            DataType::UInt32 => Node::U32(arr.as_primitive()),
            DataType::Float32 => Node::F32(arr.as_primitive()),
            DataType::Float64 => Node::F64(arr.as_primitive()),
            DataType::Boolean => Node::Bool(arr.as_boolean()),
            DataType::Null => Node::Null,
            DataType::Struct(fields) => {
                let s = arr.as_struct();
                let names: Vec<String> = fields.iter().map(|f| f.name().clone()).collect();
                let children = s.columns().iter().map(|c| Node::build(c.as_ref())).collect::<Result<Vec<_>>>()?;
                let hashes: Vec<u32> = names.iter().map(|n| spread(string_hash(n))).collect();
                let initial_capacity = new_hashmap_initial_capacity(2 * names.len());
                // with at most 8 entries per bucket no treeify/resize can occur, so the order of any
                // subset of fields equals the full order restricted to that subset
                let cap = table_size_for(initial_capacity);
                let mut counts = vec![0u32; cap];
                for h in &hashes {
                    counts[(*h as usize) & (cap - 1)] += 1;
                }
                let static_order =
                    if counts.iter().all(|&c| c <= 8) { hashmap_order(&hashes, initial_capacity) } else { None };
                let quoted = names
                    .iter()
                    .map(|n| {
                        let mut q = String::with_capacity(n.len() + 3);
                        write_json_string(n, &mut q);
                        q.push(':');
                        q
                    })
                    .collect();
                Node::Struct(Box::new(StructNode {
                    arr: s,
                    names,
                    quoted,
                    children,
                    hashes,
                    static_order,
                    initial_capacity,
                }))
            }
            DataType::List(_) => {
                let l = arr.as_list::<i32>();
                Node::List { arr, offsets: l.value_offsets(), child: Box::new(Node::build(l.values().as_ref())?) }
            }
            DataType::LargeList(_) => {
                let l = arr.as_list::<i64>();
                Node::LargeList { arr, offsets: l.value_offsets(), child: Box::new(Node::build(l.values().as_ref())?) }
            }
            DataType::Map(_, _) => {
                let m = arr.as_map();
                Node::Map {
                    arr,
                    offsets: m.value_offsets(),
                    keys: Box::new(Node::build(m.keys().as_ref())?),
                    values: Box::new(Node::build(m.values().as_ref())?),
                }
            }
            other => bail!("unsupported parquet column type {other}"),
        })
    }

    pub fn is_primitive(&self) -> bool {
        !matches!(self, Node::Struct(_) | Node::List { .. } | Node::LargeList { .. } | Node::Map { .. })
    }

    pub fn is_null(&self, i: usize) -> bool {
        match self {
            Node::Utf8(a) => a.is_null(i),
            Node::LargeUtf8(a) => a.is_null(i),
            Node::Utf8View(a) => a.is_null(i),
            Node::I8(a) => a.is_null(i),
            Node::I16(a) => a.is_null(i),
            Node::I32(a) => a.is_null(i),
            Node::I64(a) => a.is_null(i),
            Node::U8(a) => a.is_null(i),
            Node::U16(a) => a.is_null(i),
            Node::U32(a) => a.is_null(i),
            Node::F32(a) => a.is_null(i),
            Node::F64(a) => a.is_null(i),
            Node::Bool(a) => a.is_null(i),
            Node::Struct(s) => s.arr.is_null(i),
            Node::List { arr, .. } | Node::LargeList { arr, .. } | Node::Map { arr, .. } => arr.is_null(i),
            Node::Null => true,
        }
    }

    pub fn str_value(&self, i: usize) -> Option<&'a str> {
        if self.is_null(i) {
            return None;
        }
        match self {
            Node::Utf8(a) => Some(a.value(i)),
            Node::LargeUtf8(a) => Some(a.value(i)),
            Node::Utf8View(a) => Some(a.value(i)),
            _ => None,
        }
    }

    /// Integer value of a primitive integer column (Java Integer/Long).
    pub fn int_value(&self, i: usize) -> Option<i64> {
        if self.is_null(i) {
            return None;
        }
        match self {
            Node::I8(a) => Some(a.value(i) as i64),
            Node::I16(a) => Some(a.value(i) as i64),
            Node::I32(a) => Some(a.value(i) as i64),
            Node::I64(a) => Some(a.value(i)),
            Node::U8(a) => Some(a.value(i) as i64),
            Node::U16(a) => Some(a.value(i) as i64),
            Node::U32(a) => Some(a.value(i) as i64),
            _ => None,
        }
    }

    pub fn as_struct(&self) -> Option<&StructNode<'a>> {
        match self {
            Node::Struct(s) => Some(s),
            _ => None,
        }
    }

    /// child list element range for list nodes
    /// The element values of a list column.
    pub fn list_child(&self) -> Option<&Node<'a>> {
        match self {
            Node::List { child, .. } | Node::LargeList { child, .. } => Some(child),
            _ => None,
        }
    }

    pub fn list_range(&self, i: usize) -> Option<(std::ops::Range<usize>, &Node<'a>)> {
        match self {
            Node::List { offsets, child, .. } => Some((offsets[i] as usize..offsets[i + 1] as usize, child)),
            Node::LargeList { offsets, child, .. } => Some((offsets[i] as usize..offsets[i + 1] as usize, child)),
            _ => None,
        }
    }

    /// Writes the Jackson JSON representation of the value at `i` (which must not be null).
    pub fn write_json(&self, i: usize, out: &mut String) -> Result<()> {
        match self {
            Node::Utf8(a) => write_json_string(a.value(i), out),
            Node::LargeUtf8(a) => write_json_string(a.value(i), out),
            Node::Utf8View(a) => write_json_string(a.value(i), out),
            Node::I8(a) => write_int(a.value(i) as i64, out),
            Node::I16(a) => write_int(a.value(i) as i64, out),
            Node::I32(a) => write_int(a.value(i) as i64, out),
            Node::I64(a) => write_int(a.value(i), out),
            Node::U8(a) => write_int(a.value(i) as i64, out),
            Node::U16(a) => write_int(a.value(i) as i64, out),
            Node::U32(a) => write_int(a.value(i) as i64, out),
            Node::F32(a) => write_double(a.value(i) as f64, out),
            Node::F64(a) => write_double(a.value(i), out),
            Node::Bool(a) => out.push_str(if a.value(i) { "true" } else { "false" }),
            Node::Null => out.push_str("null"),
            Node::Struct(s) => s.write_json(i, out)?,
            Node::List { offsets, child, .. } => write_list(child, offsets[i] as usize, offsets[i + 1] as usize, out)?,
            Node::LargeList { offsets, child, .. } => {
                write_list(child, offsets[i] as usize, offsets[i + 1] as usize, out)?
            }
            Node::Map { offsets, keys, values, .. } => {
                let (start, end) = (offsets[i] as usize, offsets[i + 1] as usize);
                let mut entries: Vec<(&str, usize)> = Vec::with_capacity(end - start);
                for j in start..end {
                    if values.is_null(j) || keys.is_null(j) {
                        continue;
                    }
                    let k = match keys.str_value(j) {
                        Some(k) => k,
                        None => bail!("unsupported non-string map key"),
                    };
                    entries.push((k, j));
                }
                let hashes: Vec<u32> = entries.iter().map(|(k, _)| spread(string_hash(k))).collect();
                {
                    let mut seen: Vec<&str> = entries.iter().map(|e| e.0).collect();
                    seen.sort_unstable();
                    if seen.windows(2).any(|w| w[0] == w[1]) {
                        bail!("duplicate map key (Planetiler fails on this input)");
                    }
                }
                let order = match hashmap_order(&hashes, new_hashmap_initial_capacity(20)) {
                    Some(o) => o,
                    None => bail!("map would be treeified by java.util.HashMap; ordering not modelled"),
                };
                out.push('{');
                for (n, &idx) in order.iter().enumerate() {
                    if n > 0 {
                        out.push(',');
                    }
                    write_json_string(entries[idx].0, out);
                    out.push(':');
                    values.write_json(entries[idx].1, out)?;
                }
                out.push('}');
            }
        }
        Ok(())
    }
}

impl<'a> StructNode<'a> {
    pub fn field(&self, name: &str) -> Option<&Node<'a>> {
        self.names.iter().position(|n| n == name).map(|p| &self.children[p])
    }

    fn write_json(&self, i: usize, out: &mut String) -> Result<()> {
        out.push('{');
        let mut first = true;
        let mut emit = |fi: usize, out: &mut String| -> Result<()> {
            if !first {
                out.push(',');
            }
            first = false;
            out.push_str(&self.quoted[fi]);
            self.children[fi].write_json(i, out)
        };
        match &self.static_order {
            Some(order) => {
                for &fi in order {
                    if !self.children[fi].is_null(i) {
                        emit(fi, out)?;
                    }
                }
            }
            None => {
                let present: Vec<usize> = (0..self.children.len()).filter(|&f| !self.children[f].is_null(i)).collect();
                let hashes: Vec<u32> = present.iter().map(|&f| self.hashes[f]).collect();
                let order = match hashmap_order(&hashes, self.initial_capacity) {
                    Some(o) => o,
                    None => bail!("struct would be treeified by java.util.HashMap; ordering not modelled"),
                };
                for o in order {
                    emit(present[o], out)?;
                }
            }
        }
        out.push('}');
        Ok(())
    }
}

fn write_list(child: &Node, start: usize, end: usize, out: &mut String) -> Result<()> {
    out.push('[');
    for j in start..end {
        if j > start {
            out.push(',');
        }
        if child.is_null(j) {
            out.push_str("null");
        } else {
            child.write_json(j, out)?;
        }
    }
    out.push(']');
    Ok(())
}

/// Writes an integer like `Long.toString`.
fn write_int(v: i64, out: &mut String) {
    let mut buf = [0u8; 20];
    let mut pos = buf.len();
    let mut n = v.unsigned_abs();
    loop {
        pos -= 1;
        buf[pos] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    if v < 0 {
        pos -= 1;
        buf[pos] = b'-';
    }
    out.push_str(std::str::from_utf8(&buf[pos..]).expect("ASCII digits"));
}

/// Writes a double like Jackson: numbers as `Double.toString`, NaN and infinities as strings.
fn write_double(v: f64, out: &mut String) {
    if v.is_finite() {
        double_to_string(v, out);
    } else {
        out.push('"');
        double_to_string(v, out);
        out.push('"');
    }
}

/// Whether one of the 8 bytes of `w` is a double quote, a backslash or a control character, using the bit tricks of
/// "determine if a word has a byte less than n" and "has a zero byte".
#[inline(always)]
fn has_escape(w: u64) -> bool {
    const ONES: u64 = 0x0101_0101_0101_0101;
    const HIGH: u64 = 0x8080_8080_8080_8080;
    let control = w.wrapping_sub(ONES * 0x20) & !w;
    let quote = w ^ (ONES * b'"' as u64);
    let backslash = w ^ (ONES * b'\\' as u64);
    let zero = |x: u64| x.wrapping_sub(ONES) & !x;
    (control | zero(quote) | zero(backslash)) & HIGH != 0
}

/// Jackson's string escaping (`CharTypes.sOutputEscapes128`)
pub fn write_json_string(s: &str, out: &mut String) {
    let bytes = s.as_bytes();
    out.reserve(bytes.len() + 2);
    out.push('"');
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        // most strings need no escaping: skip them 8 bytes at a time
        while let Some(word) = bytes.get(i..i + 8) {
            if has_escape(u64::from_le_bytes(word.try_into().expect("8 bytes"))) {
                break;
            }
            i += 8;
        }
        let end = (i + 8).min(bytes.len());
        while i < end {
            let b = bytes[i];
            if b < 0x20 || b == b'"' || b == b'\\' {
                // an ASCII byte is always a character boundary
                out.push_str(&s[start..i]);
                push_escape(b, out);
                start = i + 1;
            }
            i += 1;
        }
    }
    out.push_str(&s[start..]);
    out.push('"');
}

fn push_escape(b: u8, out: &mut String) {
    match b {
        b'"' => out.push_str("\\\""),
        b'\\' => out.push_str("\\\\"),
        0x08 => out.push_str("\\b"),
        0x09 => out.push_str("\\t"),
        0x0c => out.push_str("\\f"),
        0x0a => out.push_str("\\n"),
        0x0d => out.push_str("\\r"),
        _ => {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push_str("\\u00");
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0xf) as usize] as char);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaping_like_jackson() {
        let mut s = String::new();
        write_json_string("a\"b\\c\nd\u{1}é/", &mut s);
        assert_eq!(s, "\"a\\\"b\\\\c\\nd\\u0001é/\"");
    }

    /// The byte-by-byte escaping the word-at-a-time scan replaces.
    fn reference_json_string(s: &str, out: &mut String) {
        out.push('"');
        for c in s.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\u{8}' => out.push_str("\\b"),
                '\t' => out.push_str("\\t"),
                '\u{c}' => out.push_str("\\f"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04X}", c as u32)),
                c => out.push(c),
            }
        }
        out.push('"');
    }

    #[test]
    fn word_scan_matches_reference() {
        // characters around every boundary of the escaped set, plus multi-byte ones that share bytes with them
        let alphabet: Vec<char> =
            "ab \"\\\u{0}\u{1}\u{8}\t\n\u{b}\u{c}\r\u{1f}\u{20}\u{21}\u{23}\u{5b}\u{5d}\u{7f}é€😀\u{80}"
                .chars()
                .collect();
        let mut seed = 12345u64;
        let mut next = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize
        };
        for _ in 0..200_000 {
            let len = next() % 40;
            let s: String = (0..len).map(|_| alphabet[next() % alphabet.len()]).collect();
            let (mut got, mut want) = (String::from("prefix"), String::from("prefix"));
            write_json_string(&s, &mut got);
            reference_json_string(&s, &mut want);
            assert_eq!(got, want, "input {s:?}");
        }
    }

    #[test]
    fn integers_like_java() {
        for v in [0, 1, -1, 9, 10, -10, 99, 100, 12345, -98765, i32::MAX as i64, i32::MIN as i64, i64::MAX, i64::MIN] {
            let mut s = String::new();
            write_int(v, &mut s);
            assert_eq!(s, v.to_string());
        }
    }
}
