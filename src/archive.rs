//! Pack and unpack.
//!
//! Pass 1 walks, chunks (content-defined) and hashes — no file data is kept.
//! Pass 2 groups runs of new chunks into segments, reads them back, compresses
//! each segment with the measured winner, and assembles the archive.
//!
//! Two sizes, two jobs: the chunk is the dedupe unit (~1 MiB), the segment is
//! the compression unit (up to 256 MiB, so long-range matches survive).
//!
//! Differential mode adds a second source of chunks: a reference tree. A chunk
//! that exists in the reference is stored as (file, offset, len) instead of
//! bytes — identical content costs a pointer, similar content costs only the
//! chunks that actually changed.

use crate::chunk;
use crate::container::{
    self, CHUNK_IN_BASE, CHUNK_IN_SEGMENT, Chunk, Entry, KIND_DIR, KIND_FILE, KIND_SYMLINK,
    Manifest, Segment,
};
use crate::engines::Engine;
use crate::fields;
use crate::policy::{Chooser, Mode, SAMPLE_BYTES};
use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const READ_BLOCK: usize = 8 << 20;
const MAX_SEGMENT: u32 = 256 << 20;
const CALIBRATION_SAMPLES: usize = 6;
/// At or below this size the zstd-19 baseline is measured on the whole
/// segment; above it, it is estimated from the probe. Measuring a whole
/// 256 MiB segment with zstd would slow every large run down for a report.
const BASELINE_EXACT: usize = 16 << 20;
/// Rough peak memory one compressing worker needs at xz-9, the heaviest
/// candidate: a 64 MiB dictionary plus the match finder. Workers are capped
/// by RAM so that a 32-core machine with 8 GiB does not swap.
const ENGINE_MEM: u64 = 700 << 20;
/// Decoded bytes small enough to hold whole: unpack then decodes every segment
/// in parallel up front. Above it, segments are decoded per batch on demand,
/// so memory stays bounded on archives larger than RAM.
const PRELOAD_CAP: u64 = 1 << 30;
/// Chunks are decoded in runs of at most this many bytes, so one huge file is
/// still decoded in parallel without being held in memory all at once.
const PREPARE_BATCH: usize = 512 << 20;
/// Decoded segments kept across files: reuse (dedupe) is common, but the
/// cache must not become a second copy of the output.
const CHUNK_CACHE_CAP: usize = 512 << 20;

/// Grow a probe's size to the whole segment.
fn scale(probe_len: usize, probe_bytes: usize, total: usize) -> u64 {
    if probe_bytes == 0 {
        return 0;
    }
    (probe_len as f64 * total as f64 / probe_bytes as f64).round() as u64
}

#[derive(Debug, Default)]
pub struct PackInfo {
    /// Bytes the input holds, duplicates included.
    pub raw: u64,
    /// Bytes that survived dedupe (the new run plus anything from the base).
    pub unique_bytes: u64,
    /// Bytes that had to be compressed, i.e. the unique run without the base.
    pub new_bytes: u64,
    pub from_base_bytes: u64,
    pub transposed_segments: usize,
    pub transposed_bytes: u64,
    /// Compressed segment bytes, before the manifest.
    pub payload: u64,
    /// What zstd-19 alone would have cost for the same bytes, and whether it
    /// was measured (`true`) or estimated from a probe (`false`). `None` in
    /// `--time`, where zstd is the engine and the comparison is trivial.
    pub baseline: Option<(u64, bool)>,
    pub engines: Vec<(String, usize)>,
    pub dict: usize,
}

#[derive(Debug, Default)]
pub struct UnpackInfo {
    pub raw: u64,
    pub elapsed: Duration,
}

#[derive(Clone, Debug)]
pub struct Options {
    pub mode: Mode,
    pub base: Option<PathBuf>,
    /// Try the field transpose on line-oriented segments.
    pub transform: bool,
    /// Print files and segments as they are processed (to stderr).
    pub verbose: bool,
    /// Worker threads; `None` means one per core, subject to a memory guard.
    pub jobs: Option<usize>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            mode: Mode::Balanced,
            base: None,
            transform: true,
            verbose: false,
            jobs: None,
        }
    }
}

enum ChunkRec {
    Base { file: u32, off: u64, len: u32 },
    Seg { src: u32, len: u32 },
}

impl ChunkRec {
    fn len(&self) -> u32 {
        match self {
            ChunkRec::Base { len, .. } | ChunkRec::Seg { len, .. } => *len,
        }
    }
}

struct Source {
    path: Option<PathBuf>,
    off: u64,
    len: u32,
    inline: Option<Vec<u8>>,
}

impl Source {
    fn bytes(&self) -> Result<Vec<u8>> {
        match &self.inline {
            Some(v) => Ok(v.clone()),
            None => read_range(
                self.path.as_deref().expect("source path"),
                self.off,
                self.len as usize,
            ),
        }
    }
}

struct BaseIndex {
    map: HashMap<[u8; 32], (u32, u64, u32)>,
    name: String,
    hash: [u8; 32],
}

#[derive(Default)]
struct Builder {
    chunks: Vec<ChunkRec>,
    sources: Vec<Source>,
    seen: HashMap<[u8; 32], u32>,
    base: Option<BaseIndex>,
    verbose: bool,
}

impl Builder {
    fn add(&mut self, path: &Path, off: u64, bytes: &[u8]) -> u32 {
        self.insert(Some(path.to_path_buf()), off, None, bytes)
    }

    fn add_inline(&mut self, bytes: &[u8]) -> u32 {
        self.insert(None, 0, Some(bytes.to_vec()), bytes)
    }

    fn insert(
        &mut self,
        path: Option<PathBuf>,
        off: u64,
        inline: Option<Vec<u8>>,
        bytes: &[u8],
    ) -> u32 {
        let hash = *blake3::hash(bytes).as_bytes();
        if let Some(&id) = self.seen.get(&hash) {
            return id;
        }
        let id = self.chunks.len() as u32;

        if let Some(b) = &self.base {
            if let Some(&(file, boff, blen)) = b.map.get(&hash) {
                self.chunks.push(ChunkRec::Base {
                    file,
                    off: boff,
                    len: blen,
                });
                self.seen.insert(hash, id);
                return id;
            }
        }

        let src = self.sources.len() as u32;
        self.sources.push(Source {
            path,
            off,
            len: bytes.len() as u32,
            inline,
        });
        self.chunks.push(ChunkRec::Seg {
            src,
            len: bytes.len() as u32,
        });
        self.seen.insert(hash, id);
        id
    }
}

fn hash8(bytes: &[u8]) -> [u8; 8] {
    let h = blake3::hash(bytes);
    let mut out = [0u8; 8];
    out.copy_from_slice(&h.as_bytes()[..8]);
    out
}

fn hash8_of(h: blake3::Hasher) -> [u8; 8] {
    let f = h.finalize();
    let mut out = [0u8; 8];
    out.copy_from_slice(&f.as_bytes()[..8]);
    out
}

fn read_range(path: &Path, off: u64, len: usize) -> Result<Vec<u8>> {
    let mut f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    f.seek(SeekFrom::Start(off))?;
    let mut v = vec![0u8; len];
    f.read_exact(&mut v)?;
    Ok(v)
}

/// Feed every content-defined chunk of a file to `f`, in order.
fn stream_chunks<F>(path: &Path, hasher: &mut blake3::Hasher, mut f: F) -> Result<u64>
where
    F: FnMut(u64, &[u8]) -> Result<()>,
{
    let mut reader = BufReader::with_capacity(READ_BLOCK, File::open(path)?);
    let mut buf: Vec<u8> = Vec::with_capacity(READ_BLOCK + chunk::MAX);
    let mut block = vec![0u8; READ_BLOCK];
    let mut base: u64 = 0;
    let mut total: u64 = 0;

    loop {
        let n = reader.read(&mut block)?;
        let eof = n == 0;
        if n > 0 {
            hasher.update(&block[..n]);
            buf.extend_from_slice(&block[..n]);
            total += n as u64;
        }
        if eof || buf.len() >= chunk::MAX {
            let mut ends = chunk::split(&buf);
            if !eof {
                ends.pop(); // keep the tail: it may continue in the next block
            }
            let mut start = 0usize;
            for end in ends {
                f(base + start as u64, &buf[start..end])?;
                start = end;
            }
            buf.drain(..start);
            base += start as u64;
        }
        if eof {
            break;
        }
    }
    Ok(total)
}

/// Would the transpose actually pay for itself? Measure with a fast codec.
fn worth_transposing(raw: &[u8], transposed: &[u8]) -> bool {
    let a = zstd::bulk::compress(raw, 1)
        .map(|v| v.len())
        .unwrap_or(raw.len());
    let b = zstd::bulk::compress(transposed, 1)
        .map(|v| v.len())
        .unwrap_or(transposed.len());
    b + 64 < a - a / 100
}

fn chunk_file(path: &Path, b: &mut Builder) -> Result<(Vec<u32>, [u8; 8], u64)> {
    let mut hasher = blake3::Hasher::new();
    let mut ids = Vec::new();
    let total = stream_chunks(path, &mut hasher, |off, bytes| {
        ids.push(b.add(path, off, bytes));
        Ok(())
    })?;
    Ok((ids, hash8_of(hasher), total))
}

fn walk(dir: &Path, prefix: &str, b: &mut Builder, entries: &mut Vec<Entry>) -> Result<u64> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .with_context(|| format!("read dir {}", dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()?;
    names.sort_by(|a, b| a.file_name().cmp(&b.file_name()));

    let mut raw = 0u64;
    for de in names {
        let name = de.file_name();
        let name = name.to_string_lossy();
        let rel = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}/{name}")
        };
        let path = de.path();
        let md = fs::symlink_metadata(&path)?;
        let file_type = md.file_type();
        let perm = perm_of(&md);
        let mtime = mtime_of(&md);

        if file_type.is_symlink() {
            let target = fs::read_link(&path)?;
            let bytes = target.as_os_str().as_encoded_bytes();
            let id = b.add_inline(bytes);
            entries.push(Entry {
                name: rel,
                kind: KIND_SYMLINK,
                perm,
                mtime,
                size: bytes.len() as u64,
                hash: hash8(bytes),
                chunks: vec![id],
            });
            raw += bytes.len() as u64;
        } else if file_type.is_dir() {
            entries.push(Entry {
                name: rel.clone(),
                kind: KIND_DIR,
                perm,
                mtime,
                size: 0,
                hash: [0u8; 8],
                chunks: Vec::new(),
            });
            raw += walk(&path, &rel, b, entries)?;
        } else {
            let (ids, hash, size) = chunk_file(&path, b)?;
            if b.verbose {
                eprintln!(
                    "  + {rel}  {}  ({} chunk{})",
                    crate::human(size),
                    ids.len(),
                    if ids.len() == 1 { "" } else { "s" }
                );
            }
            entries.push(Entry {
                name: rel,
                kind: KIND_FILE,
                perm,
                mtime,
                size,
                hash,
                chunks: ids,
            });
            raw += size;
        }
    }
    Ok(raw)
}

#[cfg(unix)]
fn perm_of(md: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    md.permissions().mode()
}

#[cfg(not(unix))]
fn perm_of(_md: &fs::Metadata) -> u32 {
    0
}

fn mtime_of(md: &fs::Metadata) -> i64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn spread(n: usize, k: usize) -> Vec<usize> {
    if n == 0 {
        return Vec::new();
    }
    let k = k.min(n);
    (0..k).map(|i| i * (n - 1) / k.max(1)).collect()
}

/// Collect the regular files of a tree in a deterministic order.
fn base_files(root: &Path) -> Result<Vec<(String, PathBuf)>> {
    fn go(dir: &Path, prefix: &str, out: &mut Vec<(String, PathBuf)>) -> Result<()> {
        let mut names: Vec<_> = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
        names.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
        for de in names {
            let name = de.file_name();
            let name = name.to_string_lossy();
            let rel = if prefix.is_empty() {
                name.to_string()
            } else {
                format!("{prefix}/{name}")
            };
            let p = de.path();
            let md = fs::symlink_metadata(&p)?;
            if md.file_type().is_dir() {
                go(&p, &rel, out)?;
            } else if md.file_type().is_file() {
                out.push((rel, p));
            }
        }
        Ok(())
    }

    let md = fs::symlink_metadata(root)
        .with_context(|| format!("cannot read reference {}", root.display()))?;
    if md.is_file() {
        let name = root
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "ref".into());
        Ok(vec![(name, root.to_path_buf())])
    } else if md.is_dir() {
        let mut out = Vec::new();
        go(root, "", &mut out)?;
        Ok(out)
    } else {
        bail!("reference must be a file or a directory")
    }
}

fn build_base(root: &Path) -> Result<BaseIndex> {
    let files = base_files(root)?;
    let mut hasher = blake3::Hasher::new();
    let mut map = HashMap::new();
    for (i, (rel, path)) in files.iter().enumerate() {
        hasher.update(rel.as_bytes());
        hasher.update(&[0u8]);
        let mut content = blake3::Hasher::new();
        stream_chunks(path, &mut content, |off, bytes| {
            hasher.update(&(bytes.len() as u64).to_le_bytes());
            hasher.update(bytes);
            map.insert(
                *blake3::hash(bytes).as_bytes(),
                (i as u32, off, bytes.len() as u32),
            );
            Ok(())
        })?;
    }
    let name = root
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "ref".into());
    Ok(BaseIndex {
        map,
        name,
        hash: *hasher.finalize().as_bytes(),
    })
}

fn base_reader(root: &Path) -> Result<Vec<PathBuf>> {
    let files = base_files(root)?;
    let mut hasher = blake3::Hasher::new();
    for (rel, path) in &files {
        hasher.update(rel.as_bytes());
        hasher.update(&[0u8]);
        let mut content = blake3::Hasher::new();
        stream_chunks(path, &mut content, |_, bytes| {
            hasher.update(&(bytes.len() as u64).to_le_bytes());
            hasher.update(bytes);
            Ok(())
        })?;
    }
    Ok(files.into_iter().map(|(_, p)| p).collect::<Vec<_>>())
}

fn base_identity(root: &Path) -> Result<[u8; 32]> {
    let files = base_files(root)?;
    let mut hasher = blake3::Hasher::new();
    for (rel, path) in &files {
        hasher.update(rel.as_bytes());
        hasher.update(&[0u8]);
        let mut content = blake3::Hasher::new();
        stream_chunks(path, &mut content, |_, bytes| {
            hasher.update(&(bytes.len() as u64).to_le_bytes());
            hasher.update(bytes);
            Ok(())
        })?;
    }
    Ok(*hasher.finalize().as_bytes())
}

/// Bytes the OS says are available without swapping. Used only to size the
/// worker pool; `None` on platforms without `/proc`.
fn available_memory() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let text = fs::read_to_string("/proc/meminfo").ok()?;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("MemAvailable:") {
                let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
                return Some(kb.saturating_mul(1024));
            }
        }
    }
    None
}

/// Build a complete `.sca` image in memory.
pub fn pack(input: &Path, o: &Options) -> Result<(Vec<u8>, PackInfo)> {
    let md =
        fs::symlink_metadata(input).with_context(|| format!("cannot read {}", input.display()))?;
    let root_is_dir = md.is_dir();

    let mut b = Builder {
        base: match &o.base {
            Some(p) => Some(build_base(p)?),
            None => None,
        },
        verbose: o.verbose,
        ..Default::default()
    };
    let mut entries = Vec::new();
    let raw;

    if root_is_dir {
        raw = walk(input, "", &mut b, &mut entries)?;
    } else if md.file_type().is_symlink() {
        let target = fs::read_link(input)?;
        let bytes = target.as_os_str().as_encoded_bytes();
        let id = b.add_inline(bytes);
        let name = input
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "link".into());
        entries.push(Entry {
            name,
            kind: KIND_SYMLINK,
            perm: perm_of(&md),
            mtime: mtime_of(&md),
            size: bytes.len() as u64,
            hash: hash8(bytes),
            chunks: vec![id],
        });
        raw = bytes.len() as u64;
    } else {
        let (ids, hash, size) = chunk_file(input, &mut b)?;
        if o.verbose {
            eprintln!(
                "  + {}  {}  ({} chunk{})",
                input.display(),
                crate::human(size),
                ids.len(),
                if ids.len() == 1 { "" } else { "s" }
            );
        }
        let name = input
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "data".into());
        entries.push(Entry {
            name,
            kind: KIND_FILE,
            perm: perm_of(&md),
            mtime: mtime_of(&md),
            size,
            hash,
            chunks: ids,
        });
        raw = size;
    }

    entries.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));

    // The container can carry a shared dictionary (and future engines use it);
    // nothing writes one today: measured against real archives, a trained
    // dictionary cost more than it saved.
    let dict: Option<Vec<u8>> = None;

    // Group runs of new chunks into segments (the compression unit). Runs may
    // cross file boundaries: a segment is just a blob, each chunk knows its
    // offset inside it.
    let n = b.chunks.len();
    let mut seg_of = vec![u32::MAX; n];
    let mut in_seg = vec![0u32; n];
    let mut tasks: Vec<Vec<u32>> = Vec::new();
    let plan: Vec<u32> = entries
        .iter()
        .flat_map(|e| e.chunks.iter().copied())
        .collect();
    let mut i = 0;
    while i < plan.len() {
        let mut ids = Vec::new();
        let mut total = 0u32;
        let seg_id = tasks.len() as u32;
        while i < plan.len() {
            let id = plan[i];
            if !matches!(b.chunks[id as usize], ChunkRec::Seg { .. })
                || seg_of[id as usize] != u32::MAX
            {
                // Taken from the reference, or already placed: skip and keep
                // the run going, so one repeat does not fragment a segment.
                i += 1;
                continue;
            }
            let len = b.chunks[id as usize].len();
            if !ids.is_empty() && total + len > MAX_SEGMENT {
                break;
            }
            seg_of[id as usize] = seg_id;
            in_seg[id as usize] = total;
            ids.push(id);
            total += len;
            i += 1;
        }
        if ids.is_empty() {
            continue;
        }
        tasks.push(ids);
    }

    // Calibrate on real segments, spread across the archive.
    let mut chooser = Chooser::new(o.mode, dict.clone());
    let mut cal = Vec::new();
    for i in spread(tasks.len(), CALIBRATION_SAMPLES) {
        let mut all = Vec::new();
        for &id in &tasks[i] {
            if let ChunkRec::Seg { src, .. } = b.chunks[id as usize] {
                if let Ok(v) = b.sources[src as usize].bytes() {
                    all.extend_from_slice(&v);
                }
            }
        }
        cal.push(crate::policy::sample(&all));
    }
    chooser.calibrate(&cal);

    // Compress segments on every core by default. Two limits keep that safe:
    // a worker may need ENGINE_MEM, and each task holds its segment plus a raw
    // copy for the baseline. `--jobs` overrides the count, capped at the core
    // count; the default also respects memory.
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let seg_bytes: u64 = tasks
        .iter()
        .flat_map(|ids| ids.iter())
        .map(|&id| b.chunks[id as usize].len() as u64)
        .sum();
    let max_seg = tasks
        .iter()
        .map(|ids| {
            ids.iter()
                .map(|&id| b.chunks[id as usize].len() as u64)
                .sum::<u64>()
        })
        .max()
        .unwrap_or(0);
    let budget = available_memory().map(|m| m / 2).unwrap_or(4 << 30);
    let per_task = max_seg.saturating_mul(4).max(ENGINE_MEM);
    let by_mem = (budget / per_task).max(1) as usize;
    let threads = o.jobs.unwrap_or(cores.min(by_mem)).clamp(1, cores);
    if o.verbose {
        eprintln!(
            "sca: {} segments, {} to compress, {} threads ({} cores, {} free)",
            tasks.len(),
            crate::human(seg_bytes),
            threads,
            cores,
            crate::human(budget.saturating_mul(2))
        );
    }
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()
        .context("cannot start worker pool")?;
    let results: Vec<Result<(u8, u8, Option<(u64, bool)>, u32, Vec<u8>)>> = pool.install(|| {
        tasks
            .par_iter()
            .enumerate()
            .map(|(i, ids)| {
                let mut data = Vec::new();
                for &id in ids {
                    if let ChunkRec::Seg { src, .. } = b.chunks[id as usize] {
                        data.extend_from_slice(&b.sources[src as usize].bytes()?);
                    }
                }
                // What `tar | zstd -19` would see: the bytes as they arrived,
                // before any transform. On a small segment the baseline is
                // measured whole (in parallel, so it costs no wall time); on a
                // large one it is estimated from a probe.
                let raw_len = data.len();
                let exact = raw_len <= BASELINE_EXACT;
                let raw_probe = if o.mode == Mode::Time {
                    Vec::new()
                } else {
                    crate::policy::sample(&data)
                };
                let raw_copy = if o.mode != Mode::Time && exact {
                    Some(data.clone())
                } else {
                    None
                };

                // Transpose the whole segment, not one file: columns only pay
                // off when many records share a shape.
                let mut transform = 0u8;
                if o.transform {
                    if let Some(d) = fields::detect(&data) {
                        let t = fields::encode(&data, d);
                        if worth_transposing(&data, &t) {
                            data = t;
                            transform = 1;
                        }
                    }
                }
                // A transposed blob is column-major, so the default probe
                // (two contiguous windows) would judge every engine on one
                // field. Probe across columns instead.
                let probe = if transform == 0 {
                    crate::policy::sample(&data)
                } else {
                    fields::sample(&data, SAMPLE_BYTES)
                        .unwrap_or_else(|| crate::policy::sample(&data))
                };
                let mut stored = data.len();

                // The reported baseline is zstd-19 on the raw bytes, exactly
                // what `tar | zstd -19` would compress. The safety net runs on
                // the bytes actually handed to the engine, which differ under
                // a transform.
                let zprobe = if o.mode == Mode::Time {
                    None
                } else {
                    crate::engines::zstd19(&probe).ok().map(|v| v.len())
                };
                let raw_zprobe = if o.mode == Mode::Time {
                    None
                } else {
                    crate::engines::zstd19(&raw_probe).ok().map(|v| v.len())
                };

                let mut pick;
                let mut zsafe: Option<Vec<u8>> = None;
                let mut zraw: Option<Vec<u8>> = None;
                if o.mode == Mode::Time {
                    let (cand, _) = chooser.pick_on(&data, &probe);
                    pick = chooser.compress_with(&data, cand);
                } else if o.mode == Mode::Size {
                    // `compress_all` already runs zstd on these bytes, so the
                    // safety net needs nothing extra; the baseline still wants
                    // the untransformed bytes.
                    let raw = raw_copy.as_deref().unwrap_or(&data);
                    let (p, z) = rayon::join(
                        || chooser.compress_all(&data),
                        || {
                            if exact {
                                crate::engines::zstd19(raw).ok()
                            } else {
                                None
                            }
                        },
                    );
                    pick = p;
                    zraw = z;
                } else {
                    let (cand, cand_probe) = chooser.pick_on(&data, &probe);
                    // `zstd` only runs for real when it may win: always on a
                    // small segment, otherwise when its probe looks cheaper.
                    let suspect = zprobe.map_or(false, |z| z < cand_probe);
                    let run_safe = exact || suspect;
                    let raw = raw_copy.as_deref().unwrap_or(&data);
                    let (p, (safe, r)) = rayon::join(
                        || chooser.compress_with(&data, cand),
                        || {
                            if transform == 0 && exact {
                                // Same bytes as the engine sees, so one run
                                // serves as both safety net and baseline.
                                let z = crate::engines::zstd19(&data).ok();
                                (z.clone(), z)
                            } else {
                                rayon::join(
                                    || {
                                        if run_safe {
                                            crate::engines::zstd19(&data).ok()
                                        } else {
                                            None
                                        }
                                    },
                                    || {
                                        if exact {
                                            crate::engines::zstd19(raw).ok()
                                        } else {
                                            None
                                        }
                                    },
                                )
                            }
                        },
                    );
                    pick = p;
                    zsafe = safe;
                    zraw = r;
                }
                let baseline = match &zraw {
                    Some(z) => Some((z.len() as u64, true)),
                    None => raw_zprobe.map(|z| (scale(z, raw_probe.len(), raw_len), false)),
                };
                // The archive is never larger than zstd-19 on the same bytes:
                // if it won, store its output and drop the transform.
                // `zsafe` holds zstd on the bytes the engine was given, so it
                // only wins with the transform kept; `zraw` holds raw bytes.
                let mut best_z: Option<(Vec<u8>, bool)> = zsafe.map(|z| (z, false));
                if let Some(z) = zraw.take() {
                    if best_z.as_ref().map_or(true, |(b, _)| z.len() < b.len()) {
                        best_z = Some((z, true));
                    }
                }
                if let Some((z, raw)) = best_z {
                    if z.len() < pick.1.len() {
                        pick = (Engine::Zstd, z);
                        if raw {
                            transform = 0;
                            stored = raw_len;
                        }
                    }
                }
                if o.verbose {
                    eprintln!(
                        "  seg {:>4}/{}  {:>9} → {:>9}  {}{}{}",
                        i + 1,
                        tasks.len(),
                        crate::human(stored as u64),
                        crate::human(pick.1.len() as u64),
                        pick.0.name().to_string(),
                        if transform == 1 { "  +transpose" } else { "" },
                        match baseline {
                            Some((b, exact)) => format!(
                                "  (zstd-19 {}{})",
                                if exact { "" } else { "≈ " },
                                crate::human(b)
                            ),
                            None => String::new(),
                        }
                    );
                }
                Ok((pick.0 as u8, transform, baseline, stored as u32, pick.1))
            })
            .collect()
    });

    let mut segments = Vec::with_capacity(tasks.len());
    let mut blobs: Vec<Vec<u8>> = Vec::with_capacity(tasks.len());
    let mut offset = 0u64;
    let mut hist: HashMap<&'static str, usize> = HashMap::new();
    let mut new_bytes = 0u64;
    let mut transposed = (0usize, 0u64);
    let mut baseline: Option<(u64, bool)> = if o.mode == Mode::Time {
        None
    } else {
        Some((0, true))
    };
    for (r, ids) in results.into_iter().zip(&tasks) {
        let (engine, transform, base, stored, out) = r?;
        let orig: u32 = ids.iter().map(|&id| b.chunks[id as usize].len()).sum();
        new_bytes += orig as u64;
        if transform != 0 {
            transposed.0 += 1;
            transposed.1 += orig as u64;
        }
        baseline = match (baseline, base) {
            (Some((acc, exact)), Some((n, e))) => Some((acc + n, exact && e)),
            _ => None,
        };
        *hist
            .entry(Engine::from_id(engine).unwrap().name())
            .or_default() += 1;
        segments.push(Segment {
            orig_len: orig,
            stored_len: stored,
            comp_len: out.len() as u32,
            engine,
            transform,
            offset,
        });
        offset += out.len() as u64;
        blobs.push(out);
    }

    let mut from_base_bytes = 0u64;
    let mut chunks: Vec<Chunk> = Vec::with_capacity(n);
    for (id, rec) in b.chunks.iter().enumerate() {
        match rec {
            ChunkRec::Base { file, off, len } => {
                from_base_bytes += *len as u64;
                chunks.push(Chunk {
                    orig_len: *len,
                    kind: CHUNK_IN_BASE,
                    segment: 0,
                    in_seg: 0,
                    base_file: *file,
                    base_off: *off,
                });
            }
            ChunkRec::Seg { len, .. } => chunks.push(Chunk {
                orig_len: *len,
                kind: CHUNK_IN_SEGMENT,
                segment: seg_of[id],
                in_seg: in_seg[id],
                base_file: 0,
                base_off: 0,
            }),
        }
    }

    let mut flags = if root_is_dir {
        container::FLAG_ROOT_IS_DIR
    } else {
        0
    };
    let base = b.base.as_ref().map(|x| (x.name.clone(), x.hash));
    if base.is_some() {
        flags |= container::FLAG_HAS_BASE;
    }
    if dict.is_some() {
        flags |= container::FLAG_HAS_DICT;
    }

    let manifest = Manifest {
        mode: o.mode as u8,
        flags,
        avg_chunk: (chunk::MIN + chunk::MAX) as u32 / 2,
        data_len: offset,
        base,
        dict,
        entries,
        chunks,
        segments,
    };

    let header = container::encode_header(&manifest);
    let mut image = Vec::with_capacity(header.len() + offset as usize);
    image.extend_from_slice(&header);
    for blob in blobs {
        image.extend_from_slice(&blob);
    }

    let mut engines: Vec<(String, usize)> =
        hist.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    engines.sort();

    let info = PackInfo {
        raw,
        unique_bytes: b.chunks.iter().map(|c| c.len() as u64).sum(),
        new_bytes,
        from_base_bytes,
        transposed_segments: transposed.0,
        transposed_bytes: transposed.1,
        payload: offset,
        baseline,
        engines,
        dict: manifest.dict.as_ref().map(|d| d.len()).unwrap_or(0),
    };
    Ok((image, info))
}

/// Decode an image and write it to `dest`.
pub fn unpack(
    image: &[u8],
    dest: &Path,
    base: Option<&Path>,
    verbose: bool,
    jobs: Option<usize>,
) -> Result<UnpackInfo> {
    let t0 = Instant::now();
    let (m, data) = split(image)?;
    let base = open_base(&m, base)?;
    // Decode the data before creating anything, so a corrupt archive never
    // leaves a half-written tree behind.
    let mut cache = ChunkCache::new(data, &m, base, verbose, jobs)?;

    // An archive of one file decodes to `dest` itself, not to a directory that
    // holds it: `sca notes.txt` then `sca notes.txt.sca -f` round-trips.
    let flat = m.flags & container::FLAG_ROOT_IS_DIR == 0;
    if flat && m.entries.len() != 1 {
        bail!(
            "archive holds {} entries but is not marked as a directory",
            m.entries.len()
        );
    }
    if !flat {
        fs::create_dir_all(dest).with_context(|| format!("create {}", dest.display()))?;
    }

    // Directories first, then files, so parents always exist.
    for e in m.entries.iter().filter(|e| e.kind == KIND_DIR) {
        fs::create_dir_all(dest.join(&e.name)).with_context(|| format!("create dir {}", e.name))?;
    }
    let mut raw = 0u64;

    for e in m.entries.iter().filter(|e| e.kind != KIND_DIR) {
        let path = if flat {
            dest.to_path_buf()
        } else {
            dest.join(&e.name)
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut hasher = blake3::Hasher::new();

        match e.kind {
            KIND_FILE => {
                if path.exists() {
                    bail!("{} already exists", path.display());
                }
                let f =
                    File::create(&path).with_context(|| format!("create {}", path.display()))?;
                let mut w = std::io::BufWriter::with_capacity(1 << 20, f);
                for (a, b) in cache.batches(&e.chunks) {
                    cache.prepare(&e.chunks[a..b])?;
                    for &id in &e.chunks[a..b] {
                        let c = cache.get(id)?;
                        hasher.update(c);
                        w.write_all(c)?;
                        raw += c.len() as u64;
                    }
                }
                w.flush()?;
                if verbose {
                    eprintln!("  → {}  {}", e.name, crate::human(e.size));
                }
            }
            KIND_SYMLINK => {
                let target = if e.chunks.is_empty() {
                    Vec::new()
                } else {
                    cache.get(e.chunks[0])?.to_vec()
                };
                hasher.update(&target);
                #[cfg(unix)]
                {
                    use std::os::unix::ffi::OsStrExt;
                    let target = std::ffi::OsStr::from_bytes(&target);
                    std::os::unix::fs::symlink(target, &path)
                        .with_context(|| format!("symlink {}", path.display()))?;
                }
                #[cfg(not(unix))]
                bail!("symlinks are only supported on unix in this build");
                raw += e.size;
            }
            _ => bail!("unknown entry kind {}", e.kind),
        }

        if e.kind == KIND_FILE && hash8_of(hasher) != e.hash {
            bail!("checksum mismatch for {}", e.name);
        }
        apply_meta(&path, e);
    }

    // Directory metadata last: writing children changes dir mtimes.
    if !flat {
        for e in m.entries.iter().rev().filter(|e| e.kind == KIND_DIR) {
            apply_meta(&dest.join(&e.name), e);
        }
    }

    Ok(UnpackInfo {
        raw,
        elapsed: t0.elapsed(),
    })
}

/// Verify an image without writing anything.
pub fn verify(
    image: &[u8],
    base: Option<&Path>,
    verbose: bool,
    jobs: Option<usize>,
) -> Result<u64> {
    let (m, data) = split(image)?;
    let base = open_base(&m, base)?;
    let mut cache = ChunkCache::new(data, &m, base, verbose, jobs)?;
    let mut raw = 0u64;
    for e in m.entries.iter().filter(|e| e.kind == KIND_FILE) {
        let mut hasher = blake3::Hasher::new();
        for (a, b) in cache.batches(&e.chunks) {
            cache.prepare(&e.chunks[a..b])?;
            for &id in &e.chunks[a..b] {
                let c = cache.get(id)?;
                hasher.update(c);
                raw += c.len() as u64;
            }
        }
        if hash8_of(hasher) != e.hash {
            bail!("checksum mismatch for {}", e.name);
        }
    }
    Ok(raw)
}

/// Check the reference against the hash recorded in the archive.
fn open_base(m: &Manifest, given: Option<&Path>) -> Result<Option<BaseReader>> {
    let Some((name, want)) = &m.base else {
        return Ok(None);
    };
    let Some(root) = given else {
        bail!("this archive is a delta against \"{name}\"; pass --delta <reference>");
    };
    let got = base_identity(root)?;
    if &got != want {
        bail!(
            "reference \"{}\" does not match the archive (content hash differs)",
            root.display()
        );
    }
    Ok(Some(BaseReader {
        files: base_reader(root)?,
    }))
}

fn split(image: &[u8]) -> Result<(Manifest, &[u8])> {
    let (m, data_start) = container::decode_header(image)?;
    let data_end = data_start
        .checked_add(m.data_len as usize)
        .context("data length overflow")?;
    if data_end > image.len() {
        bail!("truncated data region");
    }
    Ok((m, &image[data_start..data_end]))
}

fn apply_meta(path: &Path, e: &Entry) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(e.perm));
    }
    if e.mtime > 0 {
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(e.mtime as u64);
        let times = std::fs::FileTimes::new().set_modified(t);
        let _ = std::fs::set_times(path, times);
    }
}

struct BaseReader {
    files: Vec<PathBuf>,
}

impl BaseReader {
    fn read(&self, file: u32, off: u64, len: usize) -> Result<Vec<u8>> {
        let p = self
            .files
            .get(file as usize)
            .with_context(|| format!("reference file {file} out of range"))?;
        read_range(p, off, len)
    }
}

/// Decode one segment back to its original bytes: run the engine, then undo
/// the field transform if the segment was transposed.
fn decode_segment(data: &[u8], s: &Segment, dict: Option<&[u8]>, sid: usize) -> Result<Vec<u8>> {
    let off = s.offset as usize;
    let end = off
        .checked_add(s.comp_len as usize)
        .context("segment overflow")?;
    if end > data.len() {
        bail!("segment {sid} points outside the data region");
    }
    let engine =
        Engine::from_id(s.engine).with_context(|| format!("unknown engine id {}", s.engine))?;
    let stored = s.stored_len as usize;
    let raw = engine.decompress(&data[off..end], stored, dict)?;
    if raw.len() != stored {
        bail!("segment {sid} decoded to the wrong length");
    }
    let out = if s.transform == 0 {
        raw
    } else {
        fields::decode(&raw)
            .with_context(|| format!("field transform: corrupt in segment {sid}"))?
    };
    if out.len() != s.orig_len as usize {
        bail!("segment {sid} decoded to the wrong length");
    }
    Ok(out)
}

struct ChunkCache<'a> {
    data: &'a [u8],
    manifest: &'a Manifest,
    base: Option<BaseReader>,
    cache: HashMap<u32, Vec<u8>>,
    bytes: usize,
    /// Whole decoded segments, when the archive fits in the preload budget.
    /// Filled in parallel, then only sliced; `None` means decode on demand.
    preloaded: Option<Vec<Vec<u8>>>,
    pool: rayon::ThreadPool,
}

impl<'a> ChunkCache<'a> {
    fn new(
        data: &'a [u8],
        manifest: &'a Manifest,
        base: Option<BaseReader>,
        verbose: bool,
        jobs: Option<usize>,
    ) -> Result<Self> {
        Self::new_with_cap(data, manifest, base, verbose, jobs, PRELOAD_CAP)
    }

    fn new_with_cap(
        data: &'a [u8],
        manifest: &'a Manifest,
        base: Option<BaseReader>,
        verbose: bool,
        jobs: Option<usize>,
        cap: u64,
    ) -> Result<Self> {
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        let threads = jobs.unwrap_or(cores).clamp(1, cores);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .context("cannot start worker pool")?;

        let mut preloaded = None;
        let total: u64 = manifest.segments.iter().map(|s| s.orig_len as u64).sum();
        if total <= cap {
            let t0 = Instant::now();
            let dict = manifest.dict.as_deref();
            let decoded: Result<Vec<Vec<u8>>> = pool.install(|| {
                manifest
                    .segments
                    .par_iter()
                    .enumerate()
                    .map(|(sid, s)| decode_segment(data, s, dict, sid))
                    .collect()
            });
            preloaded = Some(decoded?);
            if verbose {
                eprintln!(
                    "sca: decoded {} segments ({}) in {:?} on {} threads",
                    manifest.segments.len(),
                    crate::human(total),
                    t0.elapsed(),
                    threads
                );
            }
        } else if verbose {
            eprintln!(
                "sca: {} segments ({}) decoded in batches on {} threads",
                manifest.segments.len(),
                crate::human(total),
                threads
            );
        }
        Ok(Self {
            data,
            manifest,
            base,
            cache: HashMap::new(),
            bytes: 0,
            preloaded,
            pool,
        })
    }

    /// Decode, in parallel, every segment these chunks need that is not
    /// already cached. Called per batch before a run of chunks is written.
    fn prepare(&mut self, ids: &[u32]) -> Result<()> {
        if self.preloaded.is_some() {
            return Ok(());
        }
        let nchunks = self.manifest.chunks.len() as u32;
        let mut sids: Vec<u32> = ids
            .iter()
            .filter_map(|&id| {
                let c = &self.manifest.chunks[id as usize];
                (c.kind == CHUNK_IN_SEGMENT && !self.cache.contains_key(&(nchunks + c.segment)))
                    .then_some(c.segment)
            })
            .collect();
        sids.sort_unstable();
        sids.dedup();
        if sids.is_empty() {
            return Ok(());
        }
        let need: usize = sids
            .iter()
            .map(|&sid| self.manifest.segments[sid as usize].orig_len as usize)
            .sum();
        if self.bytes + need > CHUNK_CACHE_CAP {
            self.cache.clear();
            self.bytes = 0;
        }
        let dict = self.manifest.dict.as_deref();
        let decoded: Result<Vec<(u32, Vec<u8>)>> = self.pool.install(|| {
            sids.par_iter()
                .map(|&sid| {
                    let s = &self.manifest.segments[sid as usize];
                    decode_segment(self.data, s, dict, sid as usize).map(|v| (sid, v))
                })
                .collect()
        });
        for (sid, data) in decoded? {
            self.bytes += data.len();
            self.cache.insert(nchunks + sid, data);
        }
        Ok(())
    }

    /// Split chunk ids into runs whose decoded bytes fit one prepare batch,
    /// so a file larger than the cache is still decoded and written in pieces.
    fn batches(&self, ids: &[u32]) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        let mut start = 0;
        let mut bytes = 0usize;
        for (i, &id) in ids.iter().enumerate() {
            let size = self.manifest.chunks[id as usize].orig_len as usize;
            if i > start && bytes + size > PREPARE_BATCH {
                out.push((start, i));
                start = i;
                bytes = 0;
            }
            bytes += size;
        }
        if start < ids.len() {
            out.push((start, ids.len()));
        }
        out
    }

    fn get(&mut self, id: u32) -> Result<&[u8]> {
        let c = self
            .manifest
            .chunks
            .get(id as usize)
            .with_context(|| format!("chunk {id} out of range"))?;
        let (kind, sid, start, len, bfile, boff) = (
            c.kind,
            c.segment,
            c.in_seg as usize,
            c.orig_len as usize,
            c.base_file,
            c.base_off,
        );

        if kind == CHUNK_IN_BASE {
            let reader = self
                .base
                .as_ref()
                .context("chunk needs a reference that was not opened")?;
            let out = reader.read(bfile, boff, len)?;
            if out.len() != len {
                bail!("reference chunk {id} has the wrong length");
            }
            if self.bytes + out.len() > CHUNK_CACHE_CAP {
                self.cache.clear();
                self.bytes = 0;
            }
            self.bytes += out.len();
            self.cache.insert(id, out);
            return Ok(self.cache.get(&id).unwrap());
        }

        if let Some(pre) = &self.preloaded {
            let seg = pre
                .get(sid as usize)
                .with_context(|| format!("segment {sid} out of range"))?;
            let end = start.checked_add(len).context("chunk overflow")?;
            if end > seg.len() {
                bail!("chunk {id} points outside its segment");
            }
            return Ok(&seg[start..end]);
        }

        // Segments are cached under a key past the chunk id space: check that
        // key, not the chunk id, or every chunk would decode its segment again.
        let key = self.manifest.chunks.len() as u32 + sid;
        if !self.cache.contains_key(&key) {
            let s = self
                .manifest
                .segments
                .get(sid as usize)
                .with_context(|| format!("segment {sid} out of range"))?;
            let outp = decode_segment(self.data, s, self.manifest.dict.as_deref(), sid as usize)?;
            if self.bytes + outp.len() > CHUNK_CACHE_CAP {
                self.cache.clear();
                self.bytes = 0;
            }
            self.bytes += outp.len();
            self.cache.insert(key, outp);
        }

        let seg = self
            .cache
            .get(&key)
            .with_context(|| format!("segment {sid} not cached"))?;
        let end = start.checked_add(len).context("chunk overflow")?;
        if end > seg.len() {
            bail!("chunk {id} points outside its segment");
        }
        Ok(&seg[start..end])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The batched path (archives above the preload cap) must decode exactly
    /// like the whole-archive path.
    #[test]
    fn batched_decode_matches_the_input() {
        let dir = std::env::temp_dir().join(format!("sca-archive-unit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let src = dir.join("in");
        fs::create_dir_all(&src).unwrap();
        let mut text = String::new();
        for i in 0..40_000 {
            text.push_str(&format!(
                "line {i}: the quick brown fox jumps over the lazy dog\n"
            ));
        }
        fs::write(src.join("a.log"), &text).unwrap();

        let opts = Options {
            mode: crate::policy::Mode::Time,
            verbose: false,
            jobs: Some(1),
            ..Default::default()
        };
        let (image, _) = pack(&src, &opts).unwrap();
        let (m, data) = split(&image).unwrap();
        let mut cache = ChunkCache::new_with_cap(data, &m, None, false, Some(1), 0).unwrap();
        assert!(cache.preloaded.is_none(), "cap 0 must disable preloading");

        let mut got = Vec::new();
        for e in m.entries.iter().filter(|e| e.kind == KIND_FILE) {
            for (a, b) in cache.batches(&e.chunks) {
                cache.prepare(&e.chunks[a..b]).unwrap();
                for &id in &e.chunks[a..b] {
                    got.extend_from_slice(cache.get(id).unwrap());
                }
            }
        }
        assert_eq!(got, text.as_bytes());
        let _ = fs::remove_dir_all(&dir);
    }
}
