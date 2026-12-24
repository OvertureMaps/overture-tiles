# overture-tiles (Rust, experimental)

> **Experimental.** Production still builds Overture's tiles with Planetiler and the Java profiles at the root of
> this repository. This Rust port is published alongside it, as `ghcr.io/overturemaps/overture-tiles:latest-rust`,
> while it is checked against Planetiler's output. `latest` stays the Planetiler image.

A fast tile generator for Overture Maps data, written in Rust. It turns one theme of an Overture release into
a PMTiles archive with the same tiles that this repository builds with Planetiler 0.10.2 and its profiles,
4 to 47 times faster. It reads straight from Overture's public bucket, builds any area, and fits the build to
the machine's memory, so a laptop can build a city or a country and a big machine the planet.

It supports all six themes: Addresses, Base, Buildings, Divisions, Places and Transportation.

## Install

Download a binary for Linux (x86_64 or arm64, glibc 2.28 or later) or macOS (11 or later, Apple silicon or
Intel) from the prereleases tagged `rust-v*`, built by `.github/workflows/rust-release.yml`. None is
published yet; until then, [build it from source](#build-from-source).

```sh
version=rust-v0.1.0
target=aarch64-apple-darwin   # or x86_64-apple-darwin, x86_64-unknown-linux-gnu, aarch64-unknown-linux-gnu
curl -fsSL "https://github.com/OvertureMaps/overture-tiles/releases/download/$version/overture-tiles-$target.tar.gz" | tar xz
./overture-tiles --help
```

## Quick start

```sh
# San Francisco's divisions from the latest release, read over HTTPS: writes divisions.pmtiles
overture-tiles build --theme divisions --bbox=-122.52,37.70,-122.35,37.83

# buildings from a given release, as MapLibre Tiles
overture-tiles build --theme buildings --release 2026-10-21.0 --bbox=-122.52,37.70,-122.35,37.83 \
  --format mlt --output sf-buildings.pmtiles

# the whole theme from GeoParquet on disk, laid out like the release: <data>/theme=<theme>/type=*/*.parquet
overture-tiles build --theme places --data /path/to/overture

overture-tiles releases                                    # the releases --release can read
overture-tiles compare a.pmtiles b.pmtiles                 # compare two archives tile by tile
overture-tiles dump divisions.pmtiles 12 2074 1409         # print one MVT tile
```

## Build options

| Option | What it does |
|---|---|
| `--theme` | `addresses`, `base`, `buildings`, `divisions`, `places` or `transportation` |
| `--release` | Release to read from Overture's public bucket: an id from `releases`, or `latest`. The default unless `--data` is given. |
| `--data DIR` | Read local GeoParquet instead. |
| `--bbox minLon,minLat,maxLon,maxLat` | Only build tiles that touch this box. Write it with `=` when it starts with a minus sign. |
| `--output FILE` | The archive to write (default `<theme>.pmtiles`). |
| `--cache DIR` | Keep the data read with `--release` here and reuse it in later builds. By default it goes in a temporary directory next to the output, removed after the build. |
| `--format` | `mvt` (default) or `mlt`, see [MapLibre Tiles](#maplibre-tiles-mlt). |
| `--compression` | `fast` (default): libdeflate's level 6 parser with search limits tuned on these tiles (see the [design notes](#design-notes)); tiles decompress to the same bytes as Planetiler's. `compat`: zlib level 6 with Java's gzip header, so gzipped tiles are byte-identical to Planetiler's. `max`: libdeflate level 12, about 3.7% smaller than `compat` and much slower. `none`: uncompressed. |
| `--memory GB` | Memory to plan for (default: what the system has available, within any container limit). |
| `--threads N` | Worker threads (default: all cores). |
| `--partitions N` | Tile ranges to build one after another (default: from the memory). |
| `--tiles-version` | Written to the metadata description as `tiles.version=...` (default `dev`). |
| `--verbose` | Log each step's time and memory, and rendering statistics. |

`--bbox` works like Planetiler's `--bounds`: it reads the features whose bbox touches the box and writes the
tiles that touch it, cut at the box at every zoom. Over the San Francisco Bay Area (`-122.6,37.2,-121.7,38.0`),
all six themes gave the same tiles as Planetiler with `--bounds` on the same data (213 to 2,303 tiles each),
and so did Divisions and Base around 0,0. Over London, 3 of 132 Divisions tiles differed, tiles that also
differ in full builds (see [below](#how-it-stays-identical-to-planetiler)). The production image's `BBOX` only
filters the input, so its tiles reach far beyond the box. A box can't cross the antimeridian; build each side
separately.

All compression modes deduplicate identical tiles. Planetiler only deduplicates fill-only tiles.

### Reading a release

`--release` needs no account or credentials. Overture's STAC catalog lists every file of a release with its
bbox, so the build only opens the files that touch `--bbox`. It reads their footers, then downloads the row
groups whose `bbox` statistics touch the box, with parallel range requests, into sparse local copies of the
files that the build reads like local data. San Francisco's Divisions take 56 MB and London's 152 MB; a
whole theme downloads as much as the release holds for it. With `--cache`, the row groups and the release's
index are kept, so building a cached area again with a release id (not `latest`) needs no network. The usual
`HTTPS_PROXY` variables apply.

### Memory and disk

The build plans for the memory the system has free, so other programs keep theirs. It splits the archive
into tile ranges that fit, reads with as many threads as the memory allows, and watches its own memory
while it runs: when a range would go over, it drops that range's work (none of it is written yet) and
builds it again as smaller ranges, or with fewer threads. If even one row group on one thread doesn't fit,
it stops with an error instead of swapping. It warns when the archive may not fit on the disk. On 16 cores,
whole-planet Divisions with `--memory 12` peaked at 10.4 GB; forced into one range with `--partitions 1`, it
went from 9 threads to 4 and peaked at 11.3 GB. Both gave the same 12,068,914 tiles as a build with all the
memory.

The archive is written to `<output>.part` and renamed when complete, and a failed or interrupted build
(Ctrl-C) removes its temporary files.

### MapLibre Tiles (MLT)

`--format mlt` writes [MapLibre Tiles](https://github.com/maplibre/maplibre-tile-spec), encoded with
`mlt-core` and gzipped. They hold the same features as the MVT tiles, in the same order. Decoding them with
`@maplibre/mlt` (the decoder MapLibre GL JS uses) gave the same ids, properties and geometry as the MVT
build for every tile of six small test builds, one per theme, and for 254,918 tiles of whole-planet
Divisions (every tile below zoom 8, and 1 in 50 above).

How much smaller they are depends on the theme. The small test archives of Addresses, Base, Buildings,
Places and Transportation were 18 to 31% smaller than with MVT. Divisions, whose bytes are mostly polygons
and long name lists, gains least: the whole theme was 5% smaller (18.9 GB against 19.9 GB). Converting tiles
is slow: whole-planet Divisions took 229 s instead of 88 s on 16 cores.

MapLibre GL JS 5.12 or later reads them, but the source has to say it, as PMTiles doesn't:

```js
map.addSource("overture", { type: "vector", url: "pmtiles://https://example.com/divisions.pmtiles", encoding: "mlt" });
```

## Container

The `Dockerfile` builds the tool with the patched GEOS, plus `s5cmd`, from the repository root so that it shares
`certs/` with the Planetiler image. Its entrypoint,
`tools/container-run.sh`, is a drop-in for the production image's `run.sh`: it takes the same environment
variables, builds `<theme>.pmtiles` and uploads it to `OUTPUT`.

| Variable | What it does |
|---|---|
| `THEME` | Theme to tile (required). |
| `OUTPUT` | S3 prefix to upload `<theme>.pmtiles` to (required). |
| `SOURCE_OVERRIDE` | S3 prefix with the theme's `type=*/*.parquet`, downloaded with `s5cmd` and the task's credentials. |
| `RELEASE` | Overture release to read when there is no `SOURCE_OVERRIDE`. With `BBOX`, only the row groups the box needs are read. |
| `BBOX` | Only build tiles that touch this box, as `--bbox` does. |
| `SKIP_UPLOAD` | `true` keeps the archive in the container. |
| `S3_REGION` | Region of `SOURCE_OVERRIDE` and `OUTPUT` (default `us-west-2`). |
| `TILES_VERSION` | As `--tiles-version`. |
| `EXTRA_ARGS` | More `build` options, such as `--format mlt`. |

`CUSTOM_PROFILE` and `CUSTOM_SCRIPT` stop it with an error, as in `run.sh`. On ECS it plans for the task's
memory, which Fargate doesn't show inside the container. It prints how long the download, the build and the
upload took, and deletes the archive once it is uploaded: left there, Docker writes what the kernel still holds
of it to the disk before the container counts as stopped, 12 to 24 s more for the three smallest themes.

It uploads 64 parts of 64 MB at a time. On a 64-core instance that ran at 2.3 to 2.6 GB/s, against 0.4 GB/s
with `s5cmd`'s defaults (5 parts of 50 MB). On a 16-core instance, `SOURCE_OVERRIDE` with the whole Divisions
theme gave the same tiles as a direct build (download 4 s, tiles 87 s), and `RELEASE` with `BBOX` built and
uploaded San Francisco's Places. All six themes ran this way: see [Results](#results).

```sh
docker build -f rust/Dockerfile -t overture-tiles:rust .   # from the repository root
docker run -e THEME=divisions -e RELEASE=2026-10-21.0 -e OUTPUT=s3://bucket/prefix/ overture-tiles:rust
```

## Build from source

Polygon repair uses GEOS with two small changes that make it behave like the JTS version inside
Planetiler (see `tools/geos-jts-parity.patch`), and a few that make it faster without changing its results
(`tools/geos-speed.patch`). Build that GEOS once, then the tool:

```sh
tools/build-geos.sh   # static GEOS 3.15.0 in target/geos; needs curl, a C++ compiler and cmake
GEOS_LIB_DIR=$PWD/target/geos/lib GEOS_VERSION=3.15.0 cargo build --release
```

A plain `cargo build --release` links the system GEOS (`brew install geos`) instead. That works, but
about 1,500 more tiles differ from Planetiler, mostly in polygon order. Release binaries and the image come from
`.github/workflows/rust-release.yml`: pushing a `rust-v<version>` tag, matching the version in `Cargo.toml`,
publishes the binaries as a prerelease and the image as `latest-rust` and `<version>-rust`. `tools/package.sh`
packs one build.

## Results

Release 2026-10-21.0. Divisions is 5.7 GB of GeoParquet, 5.9M features and 12,068,914 tiles. Places is
12 GB, 88M features and 3,193,087 tiles. Buildings is 278 GB, 2.54 billion features and 16,068,537 tiles.
Transportation is 97 GB, 777M features and 21,354,272 tiles. Base is 201 GB, 483M features and 89,478,485
tiles, every tile from zoom 0 to 13. Addresses is 28 GB, 475M features and 3,170,463 tiles.

overture-tiles ran in its [container](#container) on the same machine type, with the same memory limit and the
same input files as production's Planetiler 0.10.2 builds of this release. Times are the build only, without
the download and the upload. Tiles were compared with production's published archives once decompressed.

| Theme | Planetiler | overture-tiles | Faster | Tiles identical to production |
|---|---|---|---|---|
| Divisions | 18 min 1 s | 23 s | 47× | all but 19 |
| Places | 3 min 26 s | 18 s | 12× | all 3,193,087 |
| Addresses | 7 min 33 s | 35 s | 13× | all 3,170,463 |
| Transportation | 24 min 33 s | 2 min 41 s | 9× | all 21,354,272 |
| Buildings | 49 min 9 s | 5 min 31 s | 9× | all 16,068,537 |
| Base | 50 min 34 s | 13 min 4 s | 3.9× | all but 240 |
| All six | 2 h 33 min | 22 min 33 s | 6.8× | |

The archives are 3.6% smaller together. The 19 Divisions and 240 Base tiles that differ come from a JTS quirk
(see [How it stays identical to Planetiler](#how-it-stays-identical-to-planetiler)).

## How it stays identical to Planetiler

The output path is a port of Planetiler's rendering, operation for operation:

- Attribute JSON reproduces Jackson output, including `java.util.HashMap` key order and `Double.toString`.
- Tag order follows the `HashMap` that Planetiler decodes attributes into.
- Douglas-Peucker simplification, `TiledGeometry` clipping, snapping and `OrientationFixer` follow
  JTS/Planetiler semantics.
- `Math.sin` and `Math.log` match HotSpot on aarch64, which is the production instance architecture.
- Features inside a tile follow Planetiler's sort: layer, sort key, then id in msgpack byte order.
- Planetiler's size rules apply per zoom: lines and rings under the minimum size are dropped (1 pixel, or
  1/16 at zoom 14, unless the profile changes it), and tags added with a minimum size, like the full
  Buildings tags, only appear from the zoom where the feature is 16 pixels wide.

Polygon pieces that become invalid after snapping are repaired with GEOS, the C++ port of JTS. Two
GEOS 3.15 behaviours differ from JTS 1.20, so the build patches them:

- GEOS sorts buffer subgraphs with an unstable sort, where JTS's sort is stable. This changed the
  polygon order in about 1,500 tiles.
- GEOS has a newer depth ordering in `SubgraphDepthLocater`. It picks a different depth for some
  parts, which can add or drop a small polygon.

`tools/geos-speed.patch` doesn't change what GEOS computes, only how fast. `tools/geos_diff.c` checks a
patched GEOS against one with only the parity patch.

The last 19 or 20 Divisions tiles (zooms 0 to 8; the count varies between Planetiler runs) and almost
all of the 240 Base tiles that differ come from a JTS quirk, not from this tool. JTS's overlay keys graph
nodes by coordinate in a Java `HashMap`. Its `buffer(0)` output mixes the `Coordinate` and `CoordinateXY`
classes, and in `HashMap`'s tree bins equal coordinates of different classes can miss each other. The
precision reduction in Planetiler's `snapAndFixPolygon` then fails, or orders its output differently, and
Planetiler falls back to a cruder repair. Most of these failures happen on every run. Some depend on Java
identity hash codes, so Planetiler itself can produce either result: running one Divisions repair 12 times
in a JVM gave both results. JTS's `main` branch still uses the `HashMap`. To check whether a difference comes
from this, compile JTS 1.20's `operation/overlayng/OverlayGraph.java` with its `nodeMap` made a `TreeMap`,
then put the class before `planetiler.jar` on the classpath.

## Design notes

- Each feature's attributes are encoded once, as one block. Tile features reference the feature instead
  of copying the JSON into every tile feature, which is where Planetiler spends most of its temp disk and
  sort time.
- The archive is built in tile id ranges, one after another, so only one range's features are in memory.
  A range reads only the row groups whose `bbox` statistics reach it. Overture's row groups are spatially
  compact, so most are read once. The number of ranges comes from the memory limit and an estimate made
  from the parquet column sizes. If a feature lands outside the ranges its row group was expected to
  reach, the build stops rather than drop it.
- Ranges are cut at equal shares of the estimated memory. Each row group's estimate is placed at the tile
  of its bbox centre in the zooms that hold the theme's bytes: the top one or two zooms for most themes, and
  zooms 4 to 13 for Base, weighted by each zoom's share of production's archive. Tile ids run zoom by zoom,
  so placing Base at its top zoom only put all of its lower zooms in the first range, which ran out of memory.
- While building a range, a feature skips the zooms where its bounds can't reach the range, and the pieces
  it cuts for tiles outside the range aren't repaired or encoded, only checked against the plan. A big polygon
  that spans several ranges is sliced once per range, but each of its pieces is repaired only once.
- Merging a range's results frees each task's buffers as it copies them, so merging doesn't double memory.
- After a range is rendered, the build adds what merging and sorting will take to the memory the process holds,
  and splits the range if that passes 90% of the limit. The sizes of the results alone came out a quarter too low
  for Transportation's first range, which was then killed inside a small container while it merged.
- Memory the build frees stays the process's until mimalloc returns it to the system: a second later, with one
  thread at a time, and a forced purge returns at once while another thread purges. So where the build asks for
  memory back (before each range, and when the limit is close also after rendering and before sorting and
  encoding) it waits until the process's memory has stopped falling.
- Rendered tile features are 16-byte records `(tile << 32 | feature, geometry ref)`, sorted once by tile. Big
  sorts use a parallel sample sort, because Rayon's quicksort partitions the whole slice on one thread first
  and leaves most cores idle. A tile's features are put in Planetiler's order when the tile is encoded: a tile
  holds few features, and those of a row group lie together in memory, so this is cheaper than ranking every
  feature of a range first, which took as long as sorting the records.
- Row groups are rendered one per job. Rayon otherwise hands a thread a run of dozens of them, and when the
  rest of a range was done, one thread worked through such a run alone for up to a minute of a Base build.
- A world build doesn't read the `bbox` columns, which only serve `--bbox`: up to a sixth of a file's bytes.
- On Linux the tool reserves mimalloc's memory at startup in arenas of 15 GiB. Left alone, mimalloc fails to
  reserve a 16 GiB arena, falls back to 128 MiB ones and runs out of its 160 arena slots at about 150 GB. After
  that every large allocation is an `mmap`/`munmap` pair, and threads queue on the kernel's `mmap_lock`.
- Attribute strings borrow from the row group instead of being copied, and the JSON writer precomputes field
  names and skips strings that need no escaping 8 bytes at a time. Each column's key is looked up once per row
  group rather than once per value, and the order Planetiler's `HashMap` gives a feature's tags is worked out
  once for each set of keys.
- `fast` compression is libdeflate's level 6 parser with two limits changed: it tries 12 earlier matches at a
  position instead of 35, and never stops at a "good enough" match length (level 6 stops at 65 bytes). On
  samples of every theme's production tiles that compressed 7 to 17% faster on a Graviton3 core, and to 0.1%
  fewer bytes over the six themes: the long, repetitive attribute strings give a long match within a few
  tries. libdeflate has no API for these limits, so the tool sets them in the compressor it allocates, after
  checking that libdeflate's own levels 5 to 7 show their limits at the same place. If they don't, `fast` is
  plain level 6. Its level 1 is 72 to 117% faster but 4 to 8% bigger, and zlib-ng was slower than libdeflate
  at the same size, at every level.
- On Linux, GEOS and the other C and C++ code allocate with mimalloc too. Polygon repair makes and frees
  many small objects on every thread, and with glibc's allocator the few biggest Divisions polygons held up
  the end of rendering.
- Tiles are deduplicated on a content signature before they are encoded, so repeated fill tiles are
  never encoded or compressed twice.
- Features with more than 20,000 vertices render one zoom per task, and a feature that covers more
  than 512 tiles at a zoom builds those tiles in parallel.
- Zooms where a polygon can't reach the minimum size are skipped without rendering them. The bound is
  exact: a simplified ring keeps a subset of the vertices, so it lies in the feature's bounding box, and
  a ring with m edges winds at most m/2 times, so its area is at most m/2 times the box's. Planetiler
  renders every building at all 15 zooms before dropping it.
- A feature shown at several zooms is simplified once. Douglas-Peucker splits a range at its first point
  farthest from the chord whatever the tolerance, and the tolerance only decides whether to split, so the
  splits made at the finest zoom give every coarser zoom's result without measuring distances again. Divisions
  built 5% faster with 3% less CPU time (31.5 s against 33.2 s, three runs each), and the Divisions and Base
  archives stayed byte-identical. Features with more than 20,000 vertices still simplify each zoom separately,
  in parallel: simplifying them once first held up the end of Base's first range by over a minute.

## Benchmarking

`tools/bench.sh` times overture-tiles and Planetiler on the same Linux machine and data, then compares
their output. It runs Planetiler the way the production Batch jobs do: the production image and its
`run.sh` in Docker, with production's container limits. So run it on a machine like the Batch hosts,
with Docker's data root on a local NVMe SSD as they have it (Planetiler is limited by that disk):

```sh
sudo tools/bench.sh --release 2026-10-21.0 --work /docker/tilegen-work
```

It builds the tool, downloads the theme with `run.sh`'s own command, and writes logs, CPU and disk
activity, a comparison and a summary to `<work>/results/<run id>`. `--bbox` cuts a small area for a
quick test; `--help` lists the other options. The image's `bbox.sh` leaves Base's `land_use` type out, so a
`--bbox` test of Base doesn't cover that layer. Full builds do.

## Debugging parity

`compare` lists differing tiles and whether only polygon order differs. To dig into one polygon:

```sh
# writes the piece Planetiler's snapAndFixPolygon receives, plus our repair, as WKB (--theme defaults to divisions)
./target/release/overture-tiles debug-piece --theme base --data /path/to/overture --id <feature id> <z> <x> <y> --out /tmp/piece

# runs Planetiler's own repair on that piece and compares it, and buffer(0), with ours
java -cp planetiler.jar tools/SnapHarness.java /tmp/piece
```

`tools/JavaMathSamples.java` writes Java reference values for the `jmath` unit tests. A sample of them is checked
in as `src/testdata/java-math-samples.bin`, and the full set is checked too when it is at `/tmp/jm/java.bin`.

## To do

The main points are proven: every theme builds the same tiles as production's Planetiler (apart from the JTS
quirk above), 4 to 47 times faster, from local data or any area of a release.

- **Publish the binaries and the image.** `.github/workflows/rust-release.yml` hasn't run yet, so
  [Install](#install) has nothing to download. Push a `rust-v0.1.0` tag.
- **Check parity on more releases.** Every result here is for 2026-10-21.0. Compare every theme with
  production's archives of each new release, and with the nightly OpenStreetMap-based builds of Base, Buildings
  and Transportation, whose input overture-tiles hasn't read yet.
- **Plan and hold less memory when it is tight.** With a 60 GB memory limit, Transportation's first range was
  rendered six times before it fit. The planner places a row group's memory at the theme's top zooms, so it
  doesn't count that range's tiles below zoom 13, and splitting the range by that estimate hardly shrinks it.
  One of the tries also halved the rendering threads for the rest of the build, which is the right answer to big
  row groups, not to this. And a range's results take about 1.5 times the bytes they hold there (43.9 GB for
  28.7 GB), which the estimates don't know: finding where that goes would let the same memory hold bigger ranges.
- **Take the disk out of the transfers.** Downloads and uploads are almost a third of a container's time, and
  both wait for the disk rather than the network. A build could read its row groups from S3 as it needs them
  instead of storing the input first, and the archive could be uploaded in parts while it is written. Neither is
  tried.
- **Make MLT faster.** Whole-planet Divisions took 229 s instead of 88 s on 16 cores. Each tile is encoded as
  MVT, then decoded and encoded again by mlt-core. Profile it, and try writing MLT straight from the tile
  features.
- **Make many-core machines pay off.** On 192 cores, later ranges spent a quarter to a half of their CPU time
  in the kernel, and the single thread writing the archive held the encode step to about 22 busy cores. The mimalloc arena reservation may remove the kernel time, but hasn't been
  measured there.
- **Faster polygon repair.** Before the hot pixel lookup in `tools/geos-speed.patch`, two thirds of Base's CPU time was GEOS repairing
  the 5% of polygon pieces that become invalid when snapped to the tile grid, 82% of it in the `land_cover`
  layer: precision reduction took 55% of the repair time, `buffer(0)` 23% and validity checks 22%. The time
  grows with a piece's vertex count, so it is in GEOS's noding and snap-rounding rather than in per-piece
  overhead. Noding was 18% of Base's CPU time, and GEOS's validity check of snapped pieces with holes, which a
  check on the integer grid could replace, 8%.
- **More ways to pick the data.** Beyond `--bbox`: choosing types or layers, several themes in one archive, and
  clipping to a polygon like Planetiler's `--polygon`.
