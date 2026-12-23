//! Ports of the overture-tiles theme profiles (profiles/*.java) and `OvertureProfile.addFullTags`.

use crate::attrs::{AttrValue, KeyTable, push_attr};
use crate::javautil::{hashmap_order_for_keys, new_hashmap_initial_capacity};
use crate::json::Node;
use crate::render::{Kind, MIN_PIXEL_SIZE, MIN_PIXEL_SIZE_AT_MAX};
use anyhow::{Result, bail};

/// An Overture theme overture-tiles can tile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Theme {
    /// profiles/Addresses.java
    Addresses,
    /// profiles/Base.java
    Base,
    /// profiles/Buildings.java
    Buildings,
    /// profiles/Divisions.java
    Divisions,
    /// profiles/Places.java
    Places,
    /// profiles/Transportation.java
    Transportation,
}

impl Theme {
    /// Input directory (`theme=<name>`) and output name.
    pub fn name(self) -> &'static str {
        match self {
            Theme::Addresses => "addresses",
            Theme::Base => "base",
            Theme::Buildings => "buildings",
            Theme::Divisions => "divisions",
            Theme::Places => "places",
            Theme::Transportation => "transportation",
        }
    }

    /// Output layers sorted by name: Planetiler orders layers within a tile with a `TreeMap`.
    pub fn layers(self) -> &'static [&'static str] {
        match self {
            Theme::Addresses => &["address"],
            Theme::Base => &["bathymetry", "infrastructure", "land", "land_cover", "land_use", "water"],
            Theme::Buildings => &["building", "building_part"],
            Theme::Divisions => &["division", "division_area", "division_boundary"],
            Theme::Places => &["place"],
            Theme::Transportation => &["connector", "segment"],
        }
    }

    /// Planetiler's `maxzoom`: Divisions.java passes 12 and Base.java 13; the other profiles keep Planetiler's
    /// default of 14.
    pub fn maxzoom(self) -> u8 {
        match self {
            Theme::Divisions => 12,
            Theme::Base => 13,
            Theme::Addresses | Theme::Buildings | Theme::Places | Theme::Transportation => 14,
        }
    }

    /// The lowest zoom any feature of the theme can appear at.
    pub fn minzoom(self) -> u8 {
        match self {
            Theme::Base | Theme::Buildings | Theme::Divisions => 0,
            Theme::Transportation => 4,
            Theme::Addresses | Theme::Places => 14,
        }
    }

    /// Bytes of attribute blocks per uncompressed byte of the attribute columns: nested values become JSON
    /// strings, and repeated values that parquet stores once are written per feature. Measured on full Places
    /// (3.78), full Buildings (4.71) and full Addresses (4.91).
    pub fn attr_factor(self) -> f64 {
        match self {
            Theme::Addresses => 4.9,
            Theme::Base | Theme::Buildings | Theme::Transportation => 5.0,
            Theme::Divisions | Theme::Places => 3.8,
        }
    }

    /// Where a row group's features hold memory, for planning partitions: `(zoom, share of the attribute estimate,
    /// share of the geometry and record estimate)`. Lower zooms of Divisions are small next to its maxzoom; most
    /// buildings are too small to appear below zoom 14 (93% of tile features are at 14), and only big ones carry
    /// their attributes below it. Most road segments only show at zoom 14, and connectors from 13 without tags.
    /// Base is spread over many zooms: 1.3 times its estimate, split by each zoom's share of the bytes in
    /// production's 2026-10-21.0 archive, so that partitions also split the lower zooms.
    pub fn memory_by_zoom(self) -> &'static [(u8, f64, f64)] {
        match self {
            Theme::Base => &[
                (4, 0.0013, 0.0013),
                (5, 0.0026, 0.0026),
                (6, 0.0052, 0.0052),
                (7, 0.0091, 0.0091),
                (8, 0.0364, 0.0364),
                (9, 0.0741, 0.0741),
                (10, 0.1378, 0.1378),
                (11, 0.1937, 0.1937),
                (12, 0.2678, 0.2678),
                (13, 0.5707, 0.5707),
            ],
            Theme::Buildings => &[(13, 0.0, 0.1), (14, 1.0, 1.0)],
            Theme::Divisions => &[(12, 1.0, 1.0)],
            Theme::Addresses | Theme::Places => &[(14, 1.0, 1.0)],
            Theme::Transportation => &[(13, 0.05, 0.4), (14, 1.0, 1.0)],
        }
    }
}

const SORT_KEY_MIN: i32 = -(1 << 21);
const SORT_KEY_MAX: i32 = (1 << 21) - 1;

/// Key of a column that is never an attribute.
const NO_KEY: u16 = u16::MAX;

pub struct Columns<'a> {
    pub names: Vec<String>,
    pub nodes: Vec<Node<'a>>,
    /// each column's attribute key in the build's key table, `NO_KEY` for `bbox` and `geometry`
    keys: Vec<u16>,
    /// the keys of `@name`, `@prominence`, `@height_source` and `@geometry_source`
    name_key: u16,
    prominence_key: u16,
    height_source_key: u16,
    geometry_source_key: u16,
    subtype: Option<usize>,
    class: Option<usize>,
    cartography: Option<usize>,
    names_col: Option<usize>,
    sources: Option<usize>,
    height: Option<usize>,
}

impl<'a> Columns<'a> {
    pub fn new(names: Vec<String>, nodes: Vec<Node<'a>>, keys: &KeyTable) -> Self {
        let find = |n: &str| names.iter().position(|x| x == n);
        Columns {
            subtype: find("subtype"),
            class: find("class"),
            cartography: find("cartography"),
            names_col: find("names"),
            sources: find("sources"),
            height: find("height"),
            keys: names.iter().map(|n| if n == "bbox" || n == "geometry" { NO_KEY } else { keys.intern(n) }).collect(),
            name_key: keys.intern("@name"),
            prominence_key: keys.intern("@prominence"),
            height_source_key: keys.intern("@height_source"),
            geometry_source_key: keys.intern("@geometry_source"),
            names,
            nodes,
        }
    }
}

/// How and where a feature is rendered. The profile decides this before building attributes, so features
/// outside the tiles being built never pay for them.
pub struct Placement {
    pub kind: Kind,
    pub layer: u8,
    /// `setMinZoom`/`setMaxZoom`: zooms the feature renders at, within the theme's; none if `minzoom > maxzoom`
    pub minzoom: u8,
    pub maxzoom: u8,
    pub sort_key: i32,
    /// `setMinPixelSize`: lines shorter and rings smaller than this many tile pixels are dropped below the
    /// maximum rendering zoom, and below `min_size_at_max` pixels at it
    pub min_size: f64,
    pub min_size_at_max: f64,
    /// `addFullTags(..., minZoomToShowAlways)`: the full tags appear from the zoom where the feature is 16 pixels
    /// large, and from this zoom whatever its size
    pub full_tags_from: u8,
    /// Divisions `@prominence`
    prominence: Option<i64>,
    /// Buildings: the `sources` elements whose `dataset` becomes `@height_source` and `@geometry_source`
    height_source: Option<usize>,
    geometry_source: Option<usize>,
}

impl Placement {
    /// Planetiler's defaults: points have no minimum size, lines and polygons 1 pixel (1/16 at the maximum zoom),
    /// and the full tags are always shown.
    fn new(kind: Kind, layer: u8, minzoom: u8, sort_key: i32) -> Placement {
        let (min_size, min_size_at_max) =
            if kind == Kind::Point { (0.0, 0.0) } else { (MIN_PIXEL_SIZE, MIN_PIXEL_SIZE_AT_MAX) };
        Placement {
            kind,
            layer,
            minzoom,
            maxzoom: u8::MAX,
            sort_key,
            min_size,
            min_size_at_max,
            full_tags_from: minzoom,
            prominence: None,
            height_source: None,
            geometry_source: None,
        }
    }
}

/// Where an attribute's value is before it is written.
#[derive(Clone, Copy)]
enum Value<'c> {
    Plain(AttrValue<'c>),
    /// JSON of a nested column: its range in the scratch text
    Json(u32, u32),
}

/// Buffers that [`write_attributes`] reuses from one feature of a row group to the next.
#[derive(Default)]
pub struct AttrScratch<'c> {
    entries: Vec<(u16, Value<'c>)>,
    json: String,
    orders: TagOrders,
}

/// Returns `Ok(None)` when Planetiler would drop the feature (including profile exceptions). `geometry` is the
/// kind Planetiler sees the source geometry as (`isPoint`, `canBePolygon`, `canBeLine`), `None` when unknown.
pub fn place(
    theme: Theme,
    layer_name: &str,
    cols: &Columns,
    row: usize,
    geometry: Option<Kind>,
) -> Result<Option<Placement>> {
    match theme {
        Theme::Addresses => points_at_14(Theme::Addresses, layer_name),
        Theme::Base => base(layer_name, cols, row, geometry),
        Theme::Buildings => buildings(layer_name, cols, row),
        Theme::Divisions => divisions(layer_name, cols, row),
        Theme::Places => points_at_14(Theme::Places, layer_name),
        Theme::Transportation => transportation(layer_name, cols, row),
    }
}

/// Appends the feature's attribute block to `out`, in output tag order: the attributes set with `setAttr`, which
/// show at every zoom, and with `full` the full tags too. Marks each key's value type in `types` (bit 0 for a
/// string, 1 for a number, 2 for a boolean).
#[allow(clippy::too_many_arguments)]
pub fn write_attributes<'c>(
    p: &Placement,
    cols: &'c Columns<'c>,
    row: usize,
    full: bool,
    keys: &KeyTable,
    scratch: &mut AttrScratch<'c>,
    out: &mut Vec<u8>,
    types: &mut Vec<u8>,
) -> Result<()> {
    let AttrScratch { entries, json, orders } = scratch;
    entries.clear();
    json.clear();
    if let Some(prominence) = p.prominence {
        entries.push((cols.prominence_key, Value::Plain(AttrValue::Long(prominence))));
    }
    for (key, element) in [(cols.height_source_key, p.height_source), (cols.geometry_source_key, p.geometry_source)] {
        if let Some(dataset) = element.and_then(|j| source_field(cols, j, "dataset")) {
            entries.push((key, Value::Plain(AttrValue::Str(dataset))));
        }
    }
    if full {
        // the full tags are one per column, plus `@name`
        add_full_tags(cols, row, entries, json)?;
    }
    // `computeAttrsAtZoom` drops null and empty values
    entries.retain(|(_, v)| !matches!(v, Value::Plain(AttrValue::Str(s)) if s.is_empty()));
    for &i in tag_order(entries, keys, orders) {
        let (key, value) = entries[i];
        let value = match value {
            Value::Plain(v) => v,
            Value::Json(start, end) => AttrValue::Str(&json[start as usize..end as usize]),
        };
        push_attr(out, key, &value);
        if types.len() <= key as usize {
            types.resize(key as usize + 1, 0);
        }
        types[key as usize] |= match value {
            AttrValue::Str(_) => 1,
            AttrValue::Long(_) | AttrValue::Double(_) => 2,
            AttrValue::Bool(_) => 4,
        };
    }
    Ok(())
}

/// `Math.clamp(getMinZoomForPixelSize(minPixelSize), 0, minZoomToShowAlways)`: the zoom from which a feature of
/// `size` (`SourceFeature#size` in world units) shows attributes set with `setAttrWithMinSize`.
pub fn min_zoom_for_size(size: f64, min_pixel_size: f64, show_always_from: u8) -> u8 {
    // GeoUtils.LOG2 = Math.log(2)
    static LOG2: std::sync::LazyLock<f64> = std::sync::LazyLock::new(|| crate::jmath::log(2.0));
    let z = (crate::jmath::log(min_pixel_size / (size * 256.0)) / *LOG2).ceil() as i32;
    z.clamp(0, 16).clamp(0, show_always_from as i32) as u8
}

fn layer_index(theme: Theme, layer_name: &str) -> Option<u8> {
    theme.layers().iter().position(|l| *l == layer_name).map(|l| l as u8)
}

fn string_at<'a>(cols: &Columns<'a>, col: Option<usize>, row: usize) -> Option<&'a str> {
    col.and_then(|c| cols.nodes[c].str_value(row))
}

/// profiles/Transportation.java: connectors are points from zoom 13, segments are lines from a zoom set by their
/// subtype and road class, with no minimum size below zoom 14. Full tags show from zoom 14 or where a segment is
/// 16 pixels long.
fn transportation(layer_name: &str, cols: &Columns, row: usize) -> Result<Option<Placement>> {
    let Some(layer) = layer_index(Theme::Transportation, layer_name) else { return Ok(None) };
    match layer_name {
        "connector" => {
            let mut p = Placement::new(Kind::Point, layer, 13, 0);
            p.full_tags_from = 14;
            Ok(Some(p))
        }
        "segment" => {
            // a switch on a null string throws a NullPointerException
            let Some(subtype) = string_at(cols, cols.subtype, row) else { return Ok(None) };
            let minzoom = match subtype {
                "road" => {
                    let Some(class) = string_at(cols, cols.class, row) else { return Ok(None) };
                    match class {
                        "motorway" => 4,
                        "trunk" => 5,
                        "primary" => 7,
                        "secondary" => 9,
                        "tertiary" => 11,
                        "residential" => 12,
                        "living_street" => 13,
                        _ => 14,
                    }
                }
                "rail" => 8,
                _ => 10,
            };
            let mut p = Placement::new(Kind::Line, layer, minzoom, 0);
            // setMinPixelSize(0) leaves the size limit at the maximum rendering zoom in place
            p.min_size = 0.0;
            p.full_tags_from = 14;
            Ok(Some(p))
        }
        _ => Ok(None),
    }
}

/// profiles/Base.java: `createAnyFeature` picks the kind from the geometry, then each layer sets its zooms. Full
/// tags show from zoom 13 or where the feature is 16 pixels large, except land cover and water, which always
/// show them.
fn base(layer_name: &str, cols: &Columns, row: usize, geometry: Option<Kind>) -> Result<Option<Placement>> {
    const MAXZOOM: u8 = 13;
    let Some(layer) = layer_index(Theme::Base, layer_name) else { return Ok(None) };
    // an unknown geometry type becomes an empty line, which renders nothing
    let Some(kind) = geometry else { return Ok(None) };
    let is_point = kind == Kind::Point;
    let subtype = string_at(cols, cols.subtype, row);
    let mut p = Placement::new(kind, layer, 0, 0);
    p.full_tags_from = MAXZOOM;
    match layer_name {
        "infrastructure" => p.minzoom = 13,
        "land" => {
            let mut minzoom = 7;
            if is_point {
                minzoom = 13;
            } else {
                // subtype.equals(...) on a null subtype throws a NullPointerException
                let Some(subtype) = subtype else { return Ok(None) };
                if subtype == "land" || subtype == "glacier" {
                    minzoom = 0;
                }
            }
            if minzoom == 0 {
                p.min_size = 0.0;
            }
            p.minzoom = minzoom;
        }
        "bathymetry" => {
            p.min_size = 0.0;
            p.minzoom = 0;
        }
        "land_use" => {
            let mut minzoom = 9;
            if is_point {
                minzoom = 13;
            } else {
                let Some(subtype) = subtype else { return Ok(None) };
                if subtype == "residential" {
                    minzoom = 6;
                }
            }
            p.minzoom = minzoom;
        }
        "land_cover" => {
            // cartography.get(...).asInt() is null when missing, and unboxing it throws
            let zoom = |field: &str| {
                let c = cols.cartography.map(|c| &cols.nodes[c]).filter(|c| !c.is_null(row))?;
                c.as_struct()?.field(field)?.int_value(row)
            };
            let (Some(min_zoom), Some(max_zoom)) = (zoom("min_zoom"), zoom("max_zoom")) else { return Ok(None) };
            // Math.clamp(x, 0, minZoomToShowAlways) in addFullTags throws when it is negative, and a negative maxzoom
            // renders nothing
            if min_zoom < 0 || max_zoom < 0 {
                return Ok(None);
            }
            p.minzoom = min_zoom.min(u8::MAX as i64) as u8;
            p.maxzoom = max_zoom.min(u8::MAX as i64) as u8;
            p.full_tags_from = p.minzoom;
        }
        "water" => {
            // every branch calls subtype.equals(...) first
            let Some(subtype) = subtype else { return Ok(None) };
            let mut minzoom = 13;
            if is_point {
                minzoom = if subtype == "ocean" { 0 } else { 8 };
            } else if subtype == "ocean" {
                minzoom = 0;
                p.min_size = 0.0;
            } else if kind == Kind::Polygon {
                minzoom = 4;
                p.min_size = 0.0;
            } else if subtype == "river" {
                minzoom = 9;
            }
            p.minzoom = minzoom;
            p.full_tags_from = minzoom;
        }
        _ => return Ok(None),
    }
    Ok(Some(p))
}

/// profiles/Places.java and profiles/Addresses.java: every feature is a point shown from zoom 14, with all its
/// attributes.
fn points_at_14(theme: Theme, layer_name: &str) -> Result<Option<Placement>> {
    let Some(layer) = layer_index(theme, layer_name) else { return Ok(None) };
    let mut p = Placement::new(Kind::Point, layer, 14, 0);
    p.full_tags_from = 14;
    Ok(Some(p))
}

/// `sources[element].<field>` of a struct list element, if it is a non-null string.
fn source_field<'a>(cols: &Columns<'a>, element: usize, field: &str) -> Option<&'a str> {
    cols.nodes[cols.sources?].list_child()?.as_struct()?.field(field)?.str_value(element)
}

/// The first `sources` element whose `property` matches, like `sources.stream().filter(...).findFirst()`.
/// `Err(())` when Java would throw: an element (or its `property`) before the match is null.
fn find_source(cols: &Columns, row: usize, matches: impl Fn(&str) -> bool) -> std::result::Result<Option<usize>, ()> {
    let Some(c) = cols.sources else { return Ok(None) };
    let list = &cols.nodes[c];
    if list.is_null(row) {
        return Ok(None);
    }
    let Some((range, elems)) = list.list_range(row) else { return Ok(None) };
    let property = elems.as_struct().and_then(|s| s.field("property"));
    for j in range {
        let p = if elems.is_null(j) { None } else { property.and_then(|p| p.str_value(j)) };
        match p {
            None => return Err(()),
            Some(p) if matches(p) => return Ok(Some(j)),
            Some(_) => {}
        }
    }
    Ok(None)
}

/// profiles/Buildings.java: every building is a polygon with Planetiler's default size limits, `@height_source`
/// and `@geometry_source` from its sources, and its full tags once it is 16 pixels large (always at zoom 14).
fn buildings(layer_name: &str, cols: &Columns, row: usize) -> Result<Option<Placement>> {
    let Some(layer) = Theme::Buildings.layers().iter().position(|l| *l == layer_name) else {
        return Ok(None);
    };
    let mut p = Placement::new(Kind::Polygon, layer as u8, 0, 0);
    p.full_tags_from = 14;
    let has_height = cols.height.is_some_and(|c| !cols.nodes[c].is_null(row));
    // a null property throws a NullPointerException in Java, so Planetiler drops the feature
    let Ok(mut height) = find_source(cols, row, |p| p == "properties/height") else { return Ok(None) };
    if height.is_none() && has_height {
        let Ok(h) = find_source(cols, row, str::is_empty) else { return Ok(None) };
        height = h;
    }
    let Ok(mut geometry) = find_source(cols, row, |p| p == "properties/geometry") else { return Ok(None) };
    if geometry.is_none() {
        let Ok(g) = find_source(cols, row, str::is_empty) else { return Ok(None) };
        geometry = g;
    }
    p.height_source = height;
    p.geometry_source = geometry;
    Ok(Some(p))
}

/// profiles/Divisions.java
fn divisions(layer_name: &str, cols: &Columns, row: usize) -> Result<Option<Placement>> {
    let subtype = match cols.subtype.and_then(|c| cols.nodes[c].str_value(row)) {
        Some(s) => s,
        None => return Ok(None), // switch on null -> NullPointerException
    };
    let mut minzoom: i32 = match subtype {
        "country" | "dependency" => 0,
        "region" => 4,
        "county" => 8,
        _ => 10,
    };
    let mut sort_key = 0;
    let mut prominence = None;
    let (kind, layer) = match layer_name {
        "division" => {
            if let Some(c) = cols.cartography {
                let node = &cols.nodes[c];
                if !node.is_null(row) {
                    let value = node.as_struct().and_then(|s| s.field("prominence")).and_then(|p| p.int_value(row));
                    let p = match value {
                        Some(p) => p,
                        None => return Ok(None), // asInt() on NULL -> NullPointerException
                    };
                    let p32 = p as i32;
                    sort_key = SORT_KEY_MAX.wrapping_add(SORT_KEY_MIN).wrapping_sub(p32);
                    minzoom = (((100.0 - p as f64) / 5.0).floor() as i32 + 1).min(10);
                    prominence = Some(p);
                }
            }
            (Kind::Point, 0u8)
        }
        "division_area" => (Kind::Polygon, 1u8),
        "division_boundary" => (Kind::Line, 2u8),
        _ => return Ok(None),
    };
    if minzoom < 0 {
        // Math.clamp(x, 0, negative) throws IllegalArgumentException
        return Ok(None);
    }
    let mut p = Placement::new(kind, layer, minzoom.max(0) as u8, sort_key);
    if kind != Kind::Point {
        // line.setMinPixelSize(0) and polygon.setMinPixelSize(0)
        p.min_size = 0.0;
    }
    p.prominence = prominence;
    Ok(Some(p))
}

/// `OvertureProfile.addFullTags`. JSON of nested columns is written to `json`.
fn add_full_tags<'c>(
    cols: &'c Columns<'c>,
    row: usize,
    entries: &mut Vec<(u16, Value<'c>)>,
    json: &mut String,
) -> Result<()> {
    for (i, node) in cols.nodes.iter().enumerate() {
        let key = cols.keys[i];
        if key == NO_KEY || node.is_null(row) {
            continue;
        }
        if Some(i) == cols.names_col {
            if let Some(n) = name_attr(node, row) {
                entries.push((cols.name_key, Value::Plain(AttrValue::Str(n))));
            }
        }
        if node.is_primitive() {
            match primitive_value(node, row) {
                Some(v) => entries.push((key, Value::Plain(v))),
                None => bail!("unsupported primitive column {}", cols.names[i]),
            }
        } else {
            let start = json.len();
            node.write_json(row, json)?;
            entries.push((key, Value::Json(start as u32, json.len() as u32)));
        }
    }
    Ok(())
}

/// The value of a primitive column at `row`, which must not be null.
fn primitive_value<'a>(node: &Node<'a>, row: usize) -> Option<AttrValue<'a>> {
    Some(match node {
        Node::Utf8(a) => AttrValue::Str(a.value(row)),
        Node::LargeUtf8(a) => AttrValue::Str(a.value(row)),
        Node::Utf8View(a) => AttrValue::Str(a.value(row)),
        Node::I8(a) => AttrValue::Long(a.value(row) as i64),
        Node::I16(a) => AttrValue::Long(a.value(row) as i64),
        Node::I32(a) => AttrValue::Long(a.value(row) as i64),
        Node::I64(a) => AttrValue::Long(a.value(row)),
        Node::U8(a) => AttrValue::Long(a.value(row) as i64),
        Node::U16(a) => AttrValue::Long(a.value(row) as i64),
        Node::U32(a) => AttrValue::Long(a.value(row) as i64),
        Node::F32(a) => AttrValue::Double(a.value(row) as f64),
        Node::F64(a) => AttrValue::Double(a.value(row)),
        Node::Bool(a) => AttrValue::Bool(a.value(row)),
        _ => return None,
    })
}

/// `names.primary` unless a naming rule has a `between` range.
fn name_attr<'a>(names: &Node<'a>, row: usize) -> Option<&'a str> {
    let s = names.as_struct()?;
    if let Some(rules) = s.field("rules") {
        if !rules.is_null(row) {
            if let Some((range, elem)) = rules.list_range(row) {
                if let Some(es) = elem.as_struct() {
                    if let Some(between) = es.field("between") {
                        for j in range {
                            if !elem.is_null(j) && !between.is_null(j) {
                                return None;
                            }
                        }
                    }
                }
            }
        }
    }
    s.field("primary")?.str_value(row)
}

/// Tag orders by key set: the keys, and for each output position the input position, by a fingerprint of the keys.
/// A profile produces keys in a fixed order, so the set fixes the output order.
type TagOrders = rustc_hash::FxHashMap<u64, (Vec<u16>, Vec<usize>)>;

/// For each output position, the position in `entries`: the iteration order of the `HashMap.newHashMap(n)` that
/// Planetiler decodes a feature's attributes into before encoding the tile. `orders` keeps it for each set of keys.
fn tag_order<'o>(entries: &[(u16, Value)], keys: &KeyTable, orders: &'o mut TagOrders) -> &'o [usize] {
    use std::hash::Hasher;
    let mut h = rustc_hash::FxHasher::default();
    for (k, _) in entries {
        h.write_u16(*k);
    }
    let fingerprint = h.finish();
    let cached = orders.get(&fingerprint).is_some_and(|(ids, _)| ids.iter().copied().eq(entries.iter().map(|e| e.0)));
    if !cached {
        let names: Vec<String> = entries.iter().map(|e| keys.name(e.0)).collect();
        orders.insert(fingerprint, (entries.iter().map(|e| e.0).collect(), output_order(&names)));
    }
    &orders[&fingerprint].1
}

/// For each output position, the input position: TreeMap order (String#compareTo on UTF-16 code units; keys are
/// unique column names), then the iteration order of `HashMap.newHashMap(n)`.
fn output_order(names: &[String]) -> Vec<usize> {
    let mut sorted: Vec<usize> = (0..names.len()).collect();
    sorted.sort_by(|&a, &b| names[a].encode_utf16().cmp(names[b].encode_utf16()));
    debug_assert!(sorted.windows(2).all(|w| names[w[0]] != names[w[1]]));
    let keys: Vec<&str> = sorted.iter().map(|&i| names[i].as_str()).collect();
    let order =
        hashmap_order_for_keys(&keys, new_hashmap_initial_capacity(keys.len())).expect("tag map cannot be treeified");
    order.into_iter().map(|i| sorted[i]).collect()
}
