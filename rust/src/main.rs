// keeps ports structurally close to the Java code they reproduce
#![allow(clippy::collapsible_if, clippy::collapsible_else_if, clippy::needless_range_loop)]

mod attrs;
mod bounds;
mod build;
mod cleanup;
mod compare;
mod geom;
mod gzip;
mod javautil;
mod jmath;
mod json;
mod mlt;
mod mvt;
mod pmtiles;
mod profile;
mod progress;
mod remote;
mod render;

use clap::{Parser, Subcommand};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;
use std::path::{Path, PathBuf};

#[derive(Parser)]
#[command(name = "overture-tiles", version, about = "Fast Overture-only GeoParquet to PMTiles generator")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
    /// number of worker threads (default: all cores)
    #[arg(long, global = true)]
    threads: Option<usize>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Build a PMTiles archive for one theme
    Build {
        /// theme to tile, as profiles/<Theme>.java does
        #[arg(long, value_enum)]
        theme: profile::Theme,
        /// Overture release to read from its public bucket: a release id (see `releases`) or latest [default:
        /// latest unless --data is given]
        #[arg(long, conflicts_with = "data")]
        release: Option<String>,
        /// read local GeoParquet instead: a directory holding theme=<theme>/type=*/*.parquet
        #[arg(long)]
        data: Option<PathBuf>,
        /// only build tiles that touch this box: minLon,minLat,maxLon,maxLat (like Planetiler's --bounds)
        #[arg(long, allow_hyphen_values = true)]
        bbox: Option<String>,
        /// output .pmtiles file [default: <theme>.pmtiles]
        #[arg(long)]
        output: Option<PathBuf>,
        /// keep data read with --release in this directory and reuse it in later builds [default: a temporary
        /// directory next to the output, removed after the build]
        #[arg(long)]
        cache: Option<PathBuf>,
        /// tile encoding
        #[arg(long, value_enum, default_value = "mvt")]
        format: mlt::TileFormat,
        /// tile compression
        #[arg(long, value_enum, default_value = "fast")]
        compression: gzip::Compression,
        /// value written to the metadata description (tiles.version=...)
        #[arg(long, default_value = "dev")]
        tiles_version: String,
        /// split the output into this many tile ranges, built one after another (default: from --memory)
        #[arg(long)]
        partitions: Option<usize>,
        /// memory to plan for, in GB [default: what the system has available, within any container limit]
        #[arg(long)]
        memory: Option<f64>,
        /// log each step's time and memory use, and rendering statistics
        #[arg(short, long)]
        verbose: bool,
    },
    /// List the Overture releases that --release can read
    Releases,
    /// Compare two PMTiles archives tile by tile on uncompressed bytes
    Compare {
        a: PathBuf,
        b: PathBuf,
        #[arg(long, default_value_t = 20)]
        max_report: usize,
    },
    /// Print the decoded contents of one tile
    Dump {
        file: PathBuf,
        z: u8,
        x: u32,
        y: u32,
        #[arg(long)]
        full: bool,
    },
    /// Write one feature's tile piece before and after polygon repair as WKB (for parity debugging)
    #[command(hide = true)]
    DebugPiece {
        /// theme the feature belongs to
        #[arg(long, value_enum, default_value = "divisions")]
        theme: profile::Theme,
        #[arg(long)]
        data: PathBuf,
        /// vector tile feature id
        #[arg(long)]
        id: u64,
        z: u8,
        x: i32,
        y: i32,
        /// output path prefix
        #[arg(long)]
        out: PathBuf,
    },
}

/// Reserves address space for mimalloc's arenas, up to `bytes` in arenas of 15 GiB. On its own mimalloc grows its
/// 160-slot arena table by doubling the arena size until the next one would be 16 GiB. That arena's bookkeeping does
/// not fit, so from the 33rd arena on it settles for 128 MiB, and the table is full after ~136 GiB. Every page past
/// that is then mapped and unmapped one by one, with all threads queueing on the kernel's mmap lock.
#[cfg(target_os = "linux")]
fn reserve_arenas(bytes: u64) {
    unsafe extern "C" {
        safe fn mi_reserve_os_memory(size: usize, commit: bool, allow_large: bool) -> std::ffi::c_int;
    }
    const ARENA: usize = 15 << 30;
    let overcommit = std::fs::read_to_string("/proc/sys/vm/overcommit_memory").is_ok_and(|s| s.trim() != "2");
    for _ in 0..(bytes as usize).div_ceil(ARENA) {
        if mi_reserve_os_memory(ARENA, overcommit, true) != 0 {
            break;
        }
    }
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    cleanup::install();
    let result = run(cli);
    cleanup::remove_all();
    result
}

fn run(cli: Cli) -> anyhow::Result<()> {
    if let Some(t) = cli.threads {
        rayon::ThreadPoolBuilder::new().num_threads(t).build_global()?;
    }
    match cli.cmd {
        Cmd::Build {
            theme,
            release,
            data,
            bbox,
            output,
            cache,
            format,
            compression,
            tiles_version,
            partitions,
            memory,
            verbose,
        } => {
            let bounds = bbox.as_deref().map_or_else(|| Ok(bounds::Bounds::world()), bounds::Bounds::parse)?;
            let output = output.unwrap_or_else(|| PathBuf::from(format!("{}.pmtiles", theme.name())));
            let memory = memory.map(|gb| (gb * 1e9) as u64);
            let input = match data {
                Some(dir) => build::Input::Local(dir),
                None => {
                    let id = remote::resolve_release(release.as_deref().unwrap_or("latest"))?;
                    let cache = cache.unwrap_or_else(|| {
                        let dir = output.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
                        let temp = dir.join(format!(".overture-tiles-{}", std::process::id()));
                        cleanup::register(&temp);
                        temp
                    });
                    build::Input::Release { id, cache }
                }
            };
            #[cfg(target_os = "linux")]
            reserve_arenas(memory.unwrap_or_else(build::memory_limit));
            build::build(&build::BuildOptions {
                theme,
                input,
                output,
                format,
                compression,
                tiles_version,
                partitions,
                memory,
                bounds,
                verbose,
            })
        }
        Cmd::Releases => {
            let (ids, latest) = remote::releases()?;
            for id in ids {
                println!("{id}{}", if id == latest { " (latest)" } else { "" });
            }
            Ok(())
        }
        Cmd::Compare { a, b, max_report } => {
            let s = compare::compare(&a, &b, max_report)?;
            if s.only_a + s.only_b + s.different > 0 {
                std::process::exit(1);
            }
            Ok(())
        }
        Cmd::Dump { file, z, x, y, full } => compare::dump(&file, z, x, y, full),
        Cmd::DebugPiece { theme, data, id, z, x, y, out } => build::debug_piece(&data, theme, id, z, x, y, &out),
    }
}
