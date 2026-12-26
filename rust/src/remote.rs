//! `--release`: builds from an Overture release in its public bucket, over HTTPS and without credentials.
//!
//! The release's STAC index lists every file with its bbox, so only the files that touch `--bbox` are opened.
//! Their footers, then the row groups the build reads, are fetched with range requests into sparse local copies
//! (holes where nothing was fetched) that the build reads like any local file. Next to each copy, a `.fetched`
//! file lists the row groups it holds, and the release's index is kept too, so a cache directory serves later
//! builds of a release without any requests for what it already holds.

use crate::bounds::{Bounds, select_row_groups};
use crate::build::InputFile;
use crate::json::Node;
use crate::profile::Theme;
use crate::progress::{Progress, Unit};
use anyhow::{Context, Result, bail};
use arrow_array::cast::AsArray;
use arrow_array::types::Float64Type;
use arrow_array::{Array, RecordBatch, StructArray};
use parquet::arrow::ProjectionMask;
use parquet::arrow::arrow_reader::{ArrowReaderMetadata, ArrowReaderOptions, ParquetRecordBatchReaderBuilder};
use rayon::prelude::*;
use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

pub const STAC: &str = "https://stac.overturemaps.org";
/// Files whose STAC bbox comes within this many degrees of `--bbox` are opened, in case the index rounds.
const STAC_MARGIN: f64 = 1e-3;
/// Bytes fetched from the end of a file to read its footer in one request when it fits.
const FOOTER_PROBE: u64 = 512 << 10;
/// Row groups are fetched in ranges of at most this many bytes.
const CHUNK: u64 = 4 << 20;
/// Concurrent requests.
const CONNECTIONS: usize = 32;
const ATTEMPTS: u32 = 5;

pub fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        .timeout_per_read(Some(Duration::from_secs(60)))
        .user_agent(concat!("overture-tiles/", env!("CARGO_PKG_VERSION")))
        .max_idle_connections_per_host(CONNECTIONS)
        .build()
        .into()
}

/// Runs `f`, retrying network errors and server errors with backoff.
fn retry<T>(what: &str, mut f: impl FnMut() -> Result<T>) -> Result<T> {
    let mut attempt = 0;
    loop {
        match f() {
            Ok(v) => return Ok(v),
            Err(e) => {
                let permanent = matches!(
                    e.downcast_ref::<ureq::Error>(),
                    Some(ureq::Error::StatusCode(code)) if *code < 500 && *code != 429
                );
                attempt += 1;
                if permanent || attempt >= ATTEMPTS {
                    return Err(e.context(what.to_string()));
                }
                // 2, 4, 8 and 16 seconds, which also rides out the STAC server's rate limit (HTTP 429)
                std::thread::sleep(Duration::from_millis(1000 << attempt));
            }
        }
    }
}

/// GETs `url` (optionally a byte range) into memory.
fn get_bytes(agent: &ureq::Agent, url: &str, range: Option<&str>) -> Result<(Vec<u8>, Option<u64>)> {
    retry(&format!("fetching {url}"), || {
        let mut req = agent.get(url);
        if let Some(r) = range {
            req = req.header("Range", r);
        }
        let mut resp = req.call()?;
        // `bytes start-end/total`
        let total = resp
            .headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit('/').next())
            .and_then(|v| v.parse::<u64>().ok());
        let body = resp.body_mut().with_config().limit(256 << 20).read_to_vec()?;
        Ok((body, total))
    })
}

/// Lists the releases in the STAC catalog, oldest first, and the latest one.
pub fn releases() -> Result<(Vec<String>, String)> {
    let (body, _) = get_bytes(&agent(), &format!("{STAC}/catalog.json"), None)?;
    let catalog: serde_json::Value = serde_json::from_slice(&body).context("parsing the STAC catalog")?;
    let mut ids: Vec<String> = catalog["links"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|l| l["rel"] == "child")
        .filter_map(|l| l["href"].as_str())
        .filter_map(|h| h.trim_end_matches("/catalog.json").rsplit('/').next().map(str::to_string))
        .collect();
    ids.sort();
    let latest = match catalog["latest"].as_str() {
        Some(l) => l.to_string(),
        None => ids.last().cloned().context("the STAC catalog lists no releases")?,
    };
    Ok((ids, latest))
}

/// The release id for `latest` (from the catalog), or the given id, which [`fetch`] checks.
pub fn resolve_release(release: &str) -> Result<String> {
    if release != "latest" {
        return Ok(release.to_string());
    }
    let (_, latest) = releases().context(
        "can't read the release catalog to find the latest release; to build from data already in --cache, pass \
         its release id with --release",
    )?;
    Ok(latest)
}

/// A data file in the STAC index.
struct IndexedFile {
    url: String,
    theme: String,
    layer: String,
    name: String,
    bbox: Option<[f64; 4]>,
}

/// Reads the release's STAC index (stac-geoparquet with one row per data file), from `dir` when it was fetched
/// into it before.
fn stac_index(agent: &ureq::Agent, release: &str, dir: &Path) -> Result<Vec<IndexedFile>> {
    let url = format!("{STAC}/{release}/collections.parquet");
    let path = dir.join("collections.parquet");
    let body = match std::fs::read(&path) {
        Ok(body) => body,
        Err(_) => {
            let body = match get_bytes(agent, &url, None) {
                // 410 for releases that were removed, 404 for ids that never existed
                Err(e) if matches!(e.downcast_ref::<ureq::Error>(), Some(ureq::Error::StatusCode(404 | 410))) => {
                    let (ids, _) = releases()?;
                    bail!(
                        "release {release} is not available (Overture keeps the latest few); available releases: {}",
                        ids.join(", ")
                    );
                }
                r => r?.0,
            };
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
            let part = dir.join("collections.parquet.part");
            std::fs::write(&part, &body)?;
            std::fs::rename(&part, &path)?;
            body
        }
    };
    let builder =
        ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(body)).with_context(|| format!("reading {url}"))?;
    let schema = builder.parquet_schema();
    let wanted = ["assets.aws.href", "bbox.xmin", "bbox.ymin", "bbox.xmax", "bbox.ymax"];
    let mask = ProjectionMask::columns(schema, wanted);
    let mut out = Vec::new();
    for batch in builder.with_projection(mask).build()? {
        let batch = batch?;
        let child = |s: &StructArray, name: &str| s.column_by_name(name).cloned();
        let assets = batch.column_by_name("assets").context("STAC index without assets")?;
        let aws = child(assets.as_struct(), "aws").context("STAC index without aws assets")?;
        let href = child(aws.as_struct(), "href").context("STAC index without hrefs")?;
        let href = Node::build(href.as_ref())?;
        let bbox = bbox_columns(&batch);
        for row in 0..batch.num_rows() {
            let Some(url) = href.str_value(row) else { continue };
            let segment =
                |key: &str| url.split('/').find_map(|s| s.strip_prefix(key)).map(str::to_string).unwrap_or_default();
            out.push(IndexedFile {
                url: url.to_string(),
                theme: segment("theme="),
                layer: segment("type="),
                name: url.rsplit('/').next().unwrap_or_default().to_string(),
                bbox: bbox.as_ref().and_then(|b| b(row)),
            });
        }
    }
    Ok(out)
}

type BboxAt = Box<dyn Fn(usize) -> Option<[f64; 4]>>;

fn bbox_columns(batch: &RecordBatch) -> Option<BboxAt> {
    let s = batch.column_by_name("bbox")?.as_struct().clone();
    let col = |n: &str| s.column_by_name(n).and_then(|c| c.as_primitive_opt::<Float64Type>().cloned());
    let cols = [col("xmin")?, col("ymin")?, col("xmax")?, col("ymax")?];
    Some(Box::new(move |row| {
        if s.is_null(row) || cols.iter().any(|c| c.is_null(row)) {
            return None;
        }
        Some(cols.each_ref().map(|c| c.value(row)))
    }))
}

/// A local sparse copy of a remote file.
struct Copy {
    url: String,
    path: PathBuf,
    layer: String,
    meta: ArrowReaderMetadata,
    /// row groups already in the copy
    fetched: BTreeSet<usize>,
}

fn sidecar(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".fetched");
    PathBuf::from(s)
}

/// Opens the cached copy of `f`, or creates it with the remote file's footer.
fn open_copy(agent: &ureq::Agent, f: &IndexedFile, dir: &Path) -> Result<Copy> {
    let dir = dir.join(format!("theme={}", f.theme)).join(format!("type={}", f.layer));
    let path = dir.join(&f.name);
    let list = sidecar(&path);
    if let (Ok(file), Ok(fetched)) = (File::open(&path), std::fs::read_to_string(&list)) {
        if let Ok(meta) = ArrowReaderMetadata::load(&file, ArrowReaderOptions::new()) {
            let fetched = fetched.lines().filter_map(|l| l.trim().parse().ok()).collect();
            return Ok(Copy { url: f.url.clone(), path, layer: f.layer.clone(), meta, fetched });
        }
    }
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let _ = std::fs::remove_file(&list);
    let (mut tail, total) = get_bytes(agent, &f.url, Some(&format!("bytes=-{FOOTER_PROBE}")))?;
    let total = total.unwrap_or(tail.len() as u64);
    if tail.len() < 8 || &tail[tail.len() - 4..] != b"PAR1" {
        bail!("{} is not a parquet file", f.url);
    }
    let footer = u32::from_le_bytes(tail[tail.len() - 8..tail.len() - 4].try_into().unwrap()) as u64 + 8;
    if footer > total {
        bail!("{} has a corrupt footer", f.url);
    }
    if footer > tail.len() as u64 {
        let (head, _) =
            get_bytes(agent, &f.url, Some(&format!("bytes={}-{}", total - footer, total - tail.len() as u64 - 1)))?;
        tail.splice(0..0, head);
    }
    let footer_bytes = &tail[tail.len() - footer as usize..];
    let file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(&path)
        .with_context(|| format!("creating {}", path.display()))?;
    file.set_len(total)?;
    file.write_all_at(footer_bytes, total - footer)?;
    let meta = ArrowReaderMetadata::load(&file, ArrowReaderOptions::new())
        .with_context(|| format!("reading the footer of {}", f.url))?;
    File::create(&list)?;
    Ok(Copy { url: f.url.clone(), path, layer: f.layer.clone(), meta, fetched: BTreeSet::new() })
}

/// Byte range (start, end) of a row group's column chunks.
fn row_group_range(meta: &ArrowReaderMetadata, rg: usize) -> (u64, u64) {
    let cols = meta.metadata().row_group(rg).columns();
    let start = cols.iter().map(|c| c.byte_range().0).min().unwrap_or(0);
    let end = cols.iter().map(|c| c.byte_range().0 + c.byte_range().1).max().unwrap_or(0);
    (start, end)
}

/// Downloads `start..end` of `url` into `file` at the same offsets.
fn download(agent: &ureq::Agent, url: &str, start: u64, end: u64, file: &File, progress: &Progress) -> Result<()> {
    let mut pos = start;
    let mut buf = vec![0u8; 1 << 20];
    retry(&format!("downloading {url}"), || {
        let mut resp = agent.get(url).header("Range", format!("bytes={pos}-{}", end - 1)).call()?;
        if resp.status() != 206 {
            bail!("expected a partial response, got status {}", resp.status());
        }
        let mut reader = resp.body_mut().as_reader();
        while pos < end {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                bail!("connection closed {} bytes early", end - pos);
            }
            let n = n.min((end - pos) as usize);
            file.write_all_at(&buf[..n], pos)?;
            pos += n as u64;
            progress.add(n as u64);
        }
        Ok(())
    })
}

/// Free bytes on the file system holding `path` (or its nearest existing ancestor).
pub fn free_space(path: &Path) -> Option<u64> {
    let mut p = path;
    while !p.exists() {
        p = p.parent()?;
    }
    let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statvfs(c.as_ptr(), &mut st) } == 0).then(|| st.f_bavail as u64 * st.f_frsize as u64)
}

/// Downloading keeps two files open for every input file, more than some systems allow by default (256 on macOS).
fn raise_open_file_limit() {
    unsafe {
        let mut limit: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 {
            return;
        }
        // macOS rejects a soft limit above OPEN_MAX (10240), even when the hard limit is higher
        let wanted = limit.rlim_max.min(10240);
        if limit.rlim_cur < wanted {
            limit.rlim_cur = wanted;
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
}

/// Fetches what a build of `theme` within `bounds` reads from `release` into `dir`, and returns the files.
pub fn fetch(theme: Theme, release: &str, bounds: &Bounds, dir: &Path) -> Result<Vec<InputFile>> {
    raise_open_file_limit();
    let agent = agent();
    let pool = rayon::ThreadPoolBuilder::new().num_threads(CONNECTIONS).build()?;
    let dir = dir.join(release);
    let all = stac_index(&agent, release, &dir)?;
    let near = |b: &[f64; 4]| {
        bounds.is_world() || {
            let x = bounds.lat_lon();
            !(b[0] - STAC_MARGIN > x[2]
                || b[2] + STAC_MARGIN < x[0]
                || b[1] - STAC_MARGIN > x[3]
                || b[3] + STAC_MARGIN < x[1])
        }
    };
    let mut files: Vec<IndexedFile> = all.into_iter().filter(|f| f.theme == theme.name()).collect();
    if files.is_empty() {
        bail!("the {release} release has no {} files", theme.name());
    }
    let count = files.len();
    files.retain(|f| f.bbox.as_ref().is_none_or(near));
    files.sort_by(|a, b| (&a.layer, &a.name).cmp(&(&b.layer, &b.name)));

    let progress = Progress::new("reading footers", files.len() as u64, Unit::Count);
    let copies: Vec<Copy> = pool.install(|| {
        files
            .par_iter()
            .map(|f| {
                let c = open_copy(&agent, f, &dir);
                progress.add(1);
                c
            })
            .collect::<Result<_>>()
    })?;
    progress.finish();

    // (copy, row group, start, end) of every range to download
    let mut chunks = Vec::new();
    let mut pending: Vec<Vec<AtomicUsize>> = Vec::new();
    let (mut selected, mut cached, mut bytes) = (0usize, 0usize, 0u64);
    for (ci, c) in copies.iter().enumerate() {
        let groups = select_row_groups(c.meta.metadata(), bounds);
        selected += groups.len();
        let mut counts: Vec<AtomicUsize> =
            (0..c.meta.metadata().num_row_groups()).map(|_| AtomicUsize::new(0)).collect();
        for rg in groups {
            if c.fetched.contains(&rg) {
                cached += 1;
                continue;
            }
            let (start, end) = row_group_range(&c.meta, rg);
            bytes += end - start;
            let mut s = start;
            while s < end {
                let e = (s + CHUNK).min(end);
                chunks.push((ci, rg, s, e));
                *counts[rg].get_mut() += 1;
                s = e;
            }
        }
        pending.push(counts);
    }
    eprintln!(
        "{release} {}: {} of {count} files and {selected} row groups touch the area; {cached} cached, {:.1} MB to download",
        theme.name(),
        copies.len(),
        bytes as f64 / 1e6
    );
    if let Some(free) = free_space(&dir) {
        if bytes > free {
            bail!(
                "{:.1} GB to download but only {:.1} GB free in {}; use --cache to pick another place",
                bytes as f64 / 1e9,
                free as f64 / 1e9,
                dir.display()
            );
        }
    }
    if !chunks.is_empty() {
        let opened: Vec<File> = copies
            .iter()
            .map(|c| {
                OpenOptions::new().write(true).open(&c.path).with_context(|| format!("opening {}", c.path.display()))
            })
            .collect::<Result<_>>()?;
        let lists: Vec<Mutex<File>> = copies
            .iter()
            .map(|c| Ok(Mutex::new(OpenOptions::new().append(true).open(sidecar(&c.path))?)))
            .collect::<Result<_>>()?;
        let progress = Progress::new("downloading", bytes, Unit::Bytes);
        pool.install(|| {
            chunks.par_iter().with_max_len(1).try_for_each(|&(ci, rg, s, e)| -> Result<()> {
                download(&agent, &copies[ci].url, s, e, &opened[ci], &progress)?;
                if pending[ci][rg].fetch_sub(1, Ordering::AcqRel) == 1 {
                    writeln!(lists[ci].lock().unwrap(), "{rg}")?;
                }
                Ok(())
            })
        })?;
        progress.finish();
    }
    Ok(copies
        .into_iter()
        .map(|c| InputFile { path: c.path, layer: c.layer, meta: c.meta, row_groups: Vec::new() })
        .collect())
}
