//! MapLibre Tiles (MLT) output: each tile is encoded as MVT, then converted layer by layer with mlt-core.

use anyhow::Result;
use mlt_core::encoder::{EncoderConfig, Network, Profile};

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum TileFormat {
    /// Mapbox Vector Tiles, like Planetiler
    Mvt,
    /// MapLibre Tiles: smaller and faster to decode; needs MapLibre GL JS 5.12 or later
    Mlt,
}

impl TileFormat {
    /// PMTiles tile type
    pub fn tile_type(self) -> u8 {
        match self {
            TileFormat::Mvt => 1,
            TileFormat::Mlt => 6,
        }
    }
}

/// Encoder settings for MapLibre GL JS with compressed tiles: no FSST or FastPFOR, which save little after gzip,
/// and no tessellation. Features keep their order, which sets the drawing order of polygons.
pub fn config() -> EncoderConfig {
    EncoderConfig::from_profile(Profile::Web(Network::Cellular4G))
}

/// Converts an MVT tile to MLT.
pub fn from_mvt(mvt: &[u8], cfg: EncoderConfig) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(mvt.len());
    for layer in mlt_core::mvt::mvt_to_tile_layers(mvt)? {
        out.extend_from_slice(&layer.encode(cfg)?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geom::JGeom;
    use crate::geom::encode::encode_geometry;
    use crate::geom::snap::{SnapStats, reverse, snap_and_fix_polygon};
    use crate::javautil::put_varint;
    use crate::mvt::LayerBuilder;

    #[test]
    fn repaired_polygons_encode_to_mvt_and_mlt() {
        let bowtie = JGeom::Polygon(vec![vec![[0.0, 0.0], [10.0, 10.0], [10.0, 0.0], [0.0, 10.0], [0.0, 0.0]]]);
        let pinched_with_hole = JGeom::Polygon(vec![vec![
            [20.0, 0.0],
            [25.0, 0.0],
            [23.0, 2.0],
            [23.0, 6.0],
            [27.0, 6.0],
            [27.0, 2.0],
            [25.0, 0.0],
            [30.0, 0.0],
            [30.0, 10.0],
            [20.0, 10.0],
            [20.0, 0.0],
        ]]);

        let mut st = SnapStats::default();
        let mut lb = LayerBuilder::default();
        let key_names = vec!["class".to_string()];
        let val_bytes = b"\x0a\x04land";

        for (id, g) in [(10u64, bowtie), (20u64, pinched_with_hole)] {
            let fixed = reverse(snap_and_fix_polygon(g, &mut st).unwrap());
            let (gt, cmds) = encode_geometry(&fixed, 0);
            let mut packed = Vec::new();
            for c in cmds {
                put_varint(&mut packed, c as u64);
            }
            lb.add_feature(id, std::iter::once((0u16, val_bytes.as_slice())), gt as u8, &packed);
        }

        let mut mvt = Vec::new();
        lb.finish("land", &key_names, &mut mvt);
        let layers = mlt_core::mvt::mvt_to_tile_layers(&mvt).unwrap();
        assert_eq!(layers.len(), 1);
        assert_eq!(layers[0].features().len(), 2);

        let mlt = from_mvt(&mvt, config()).unwrap();
        assert!(!mlt.is_empty());
    }
}
