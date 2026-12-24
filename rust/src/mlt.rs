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
