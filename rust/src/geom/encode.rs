//! Port of Planetiler's `VectorTile.CommandEncoder`, `VectorTile.unscale` and `VectorTile.encodeFill`.

use super::{Coord, JGeom};
use crate::javautil::{java_round, zigzag32};

pub const EXTENT: i32 = 4096;
const MOVE_TO: u32 = 1;
const LINE_TO: u32 = 2;
const CLOSE_PATH: u32 = 7;

/// MVT geometry type (protobuf enum value) with Planetiler's `minPoints`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum GeomType {
    Unknown = 0,
    Point = 1,
    Line = 2,
    Polygon = 3,
}

impl GeomType {
    pub fn min_points(self) -> i32 {
        match self {
            GeomType::Unknown => 0,
            GeomType::Point => 1,
            GeomType::Line => 2,
            GeomType::Polygon => 4,
        }
    }
}

/// `GeometryType.typeOf`
pub fn geom_type_of(g: &JGeom) -> GeomType {
    match g {
        JGeom::Point(_) | JGeom::MultiPoint(_) => GeomType::Point,
        JGeom::LineString(_) | JGeom::LinearRing(_) | JGeom::MultiLineString(_) => GeomType::Line,
        JGeom::Polygon(_) | JGeom::MultiPolygon(_) => GeomType::Polygon,
        JGeom::Collection(_) => GeomType::Unknown,
    }
}

#[inline]
pub fn command_and_length(cmd: u32, repeat: u32) -> u32 {
    (repeat << 3) | cmd
}

pub struct CommandEncoder {
    pub result: Vec<u32>,
    x: i32,
    y: i32,
    scale: f64,
}

impl CommandEncoder {
    pub fn new(scale: i32) -> Self {
        CommandEncoder { result: Vec::new(), x: 0, y: 0, scale: ((EXTENT << scale) as f64) / 256.0 }
    }

    pub fn accept(&mut self, g: &JGeom) {
        match g {
            JGeom::MultiLineString(parts) => {
                for p in parts {
                    match p {
                        JGeom::LineString(s) | JGeom::LinearRing(s) => self.encode(s, false, false, GeomType::Line),
                        _ => {}
                    }
                }
            }
            JGeom::Polygon(rings) => self.polygon(rings),
            JGeom::MultiPolygon(polys) => {
                for p in polys {
                    self.polygon(p);
                }
            }
            JGeom::LineString(s) => self.encode(s, false, false, GeomType::Line),
            JGeom::LinearRing(s) => self.encode(s, true, false, GeomType::Line),
            JGeom::Point(c) => self.encode(&[*c], false, false, GeomType::Point),
            JGeom::MultiPoint(p) => self.encode(p, false, true, GeomType::Point),
            JGeom::Collection(_) => {}
        }
    }

    fn polygon(&mut self, rings: &[Vec<Coord>]) {
        if rings.is_empty() {
            return;
        }
        self.encode(&rings[0], true, false, GeomType::Polygon);
        for hole in &rings[1..] {
            self.encode(hole, true, false, GeomType::Line);
        }
    }

    fn encode(&mut self, cs: &[Coord], close_path_at_end: bool, multi_point: bool, geom_type: GeomType) {
        if cs.is_empty() {
            // Planetiler throws IllegalArgumentException("empty geometry"); never reached for the
            // geometries produced by the rendering pipeline
            return;
        }
        let start_idx = self.result.len();
        let mut num_points = 0;
        let mut line_to_index = 0usize;
        let mut line_to_length: i32 = 0;
        let start_x = self.x;
        let start_y = self.y;
        let n = cs.len();
        for (i, c) in cs.iter().enumerate() {
            let cx = c[0];
            let cy = c[1];
            if i == 0 {
                self.result.push(command_and_length(MOVE_TO, if multi_point { n as u32 } else { 1 }));
            }
            let x = java_round(cx * self.scale) as i32;
            let y = java_round(cy * self.scale) as i32;
            if i > 0 && x == self.x && y == self.y && !multi_point {
                line_to_length -= 1;
                continue;
            }
            if close_path_at_end && n > 1 && i == n - 1 && cs[0][0] == cx && cs[0][1] == cy {
                line_to_length -= 1;
                continue;
            }
            self.result.push(zigzag32(x.wrapping_sub(self.x)));
            self.result.push(zigzag32(y.wrapping_sub(self.y)));
            num_points += 1;
            self.x = x;
            self.y = y;
            if i == 0 && n > 1 && !multi_point {
                line_to_index = self.result.len();
                line_to_length = n as i32 - 1;
                self.result.push(command_and_length(LINE_TO, line_to_length as u32));
            }
        }
        if line_to_index > 0 {
            if line_to_length == 0 {
                self.result.remove(line_to_index);
            } else {
                self.result[line_to_index] = command_and_length(LINE_TO, line_to_length as u32);
            }
        }
        if close_path_at_end {
            self.result.push(command_and_length(CLOSE_PATH, 1));
            num_points += 1;
        }
        if num_points < geom_type.min_points() {
            self.result.truncate(start_idx);
            self.x = start_x;
            self.y = start_y;
        }
    }
}

/// `VectorTile.encodeGeometry(geometry, scale)`
pub fn encode_geometry(g: &JGeom, scale: i32) -> (GeomType, Vec<u32>) {
    let mut enc = CommandEncoder::new(scale);
    enc.accept(g);
    (geom_type_of(g), enc.result)
}

#[inline]
fn zigzag_decode(n: i32) -> i32 {
    (n >> 1) ^ (-(n & 1))
}

/// `VectorTile.unscale(commands, scale, geomType)`
pub fn unscale(commands: &[u32], scale: i32, geom_type: GeomType) -> Vec<u32> {
    if scale == 0 {
        return commands.to_vec();
    }
    let mut result: Vec<i32> = Vec::with_capacity(commands.len());
    let geometry_count = commands.len();
    let mut length: i32 = 0;
    let mut command: i32 = 0;
    let mut i = 0usize;
    let (mut in_x, mut in_y) = (0i32, 0i32);
    let (mut out_x, mut out_y) = (0i32, 0i32);
    let (mut start_x, mut start_y) = (0i32, 0i32);
    let scale_factor = 2f64.powi(-scale);
    let mut length_idx = 0usize;
    let mut move_to_idx = 0usize;
    let mut points_in_shape = 0;
    let mut first = true;
    let min_points = geom_type.min_points();
    while i < geometry_count {
        if length <= 0 {
            length = commands[i] as i32;
            i += 1;
            length_idx = result.len();
            result.push(length);
            command = length & 7;
            length >>= 3;
        }
        if length > 0 {
            if command == MOVE_TO as i32 {
                if !first && points_in_shape < min_points {
                    let prev_command = result[length_idx];
                    result.truncate(move_to_idx);
                    result.push(prev_command);
                    out_x = start_x;
                    out_y = start_y;
                }
                points_in_shape = 0;
                start_x = out_x;
                start_y = out_y;
                move_to_idx = result.len() - 1;
            }
            first = false;
            if command == CLOSE_PATH as i32 {
                points_in_shape += 1;
                length -= 1;
                continue;
            }
            let dx = commands[i] as i32;
            let dy = commands[i + 1] as i32;
            i += 2;
            length -= 1;
            in_x = in_x.wrapping_add(zigzag_decode(dx));
            in_y = in_y.wrapping_add(zigzag_decode(dy));
            let next_x = java_round(in_x as f64 * scale_factor) as i32;
            let next_y = java_round(in_y as f64 * scale_factor) as i32;
            if next_x == out_x && next_y == out_y && command == LINE_TO as i32 {
                let command_length = result[length_idx] - 8;
                if command_length < 8 {
                    result.truncate(length_idx);
                } else {
                    result[length_idx] = command_length;
                }
            } else {
                points_in_shape += 1;
                result.push(zigzag32(next_x.wrapping_sub(out_x)) as i32);
                result.push(zigzag32(next_y.wrapping_sub(out_y)) as i32);
                out_x = next_x;
                out_y = next_y;
            }
        }
    }
    if points_in_shape < min_points {
        result.truncate(move_to_idx);
    }
    result.into_iter().map(|v| v as u32).collect()
}

/// `VectorTile.encodeFill(buffer)`
pub fn encode_fill(buffer: f64) -> Vec<u32> {
    let min = java_round(EXTENT as f64 * buffer / 256.0) as i32;
    let width = EXTENT + min + min;
    vec![
        command_and_length(MOVE_TO, 1),
        zigzag32(-min),
        zigzag32(-min),
        command_and_length(LINE_TO, 3),
        zigzag32(width),
        0,
        0,
        zigzag32(width),
        zigzag32(-width),
        0,
        command_and_length(CLOSE_PATH, 1),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_matches_planetiler() {
        assert_eq!(encode_fill(4.0), vec![9, 127, 127, 26, 8448, 0, 0, 8448, 8447, 0, 15]);
    }

    #[test]
    fn point_encoding() {
        let (t, c) = encode_geometry(&JGeom::Point([128.0, 64.0]), 0);
        assert_eq!(t, GeomType::Point);
        assert_eq!(c, vec![9, zigzag32(2048), zigzag32(1024)]);
    }

    #[test]
    fn unscale_roundtrip_simple_line() {
        let line = JGeom::LineString(vec![[0.0, 0.0], [10.0, 10.0], [20.0, 0.0]]);
        let (_, scaled) = encode_geometry(&line, 2);
        let (_, direct) = encode_geometry(&line, 0);
        assert_eq!(unscale(&scaled, 2, GeomType::Line), direct);
    }
}
