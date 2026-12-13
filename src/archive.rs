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
    self, Base, BaseFile, CHUNK_DELTA, CHUNK_IN_BASE, CHUNK_IN_SEGMENT, Chunk, Entry, KIND_DIR,
    KIND_FILE, KIND_SYMLINK, MAX_SEGMENT, Manifest, Name, Segment,
};
use crate::delta;
use crate::engines::Engine;
use crate::fields;
use crate::policy::{Chooser, MAX_MEASURED, Mode, SAMPLE_BYTES};
use crate::progress::Progress;
use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const READ_BLOCK: usize = 8 << 20;
/// The most a zpaq model of sca takes.
const ZPAQ_MEM: u64 = 200 << 20;
/// At or below this size the zstd-19 baseline is measured on the whole
/// segment; above it, it is estimated from the probe. Measuring a whole
/// 256 MiB segment with zstd would slow every large run down for a report.
const BASELINE_EXACT: usize = 16 << 20;
/// Segment size in `--time`: zstd-3 looks back 2 MiB, so small segments lose
/// nothing and even a mid-sized file spreads over every core.
const TIME_SEGMENT: u32 = 4 << 20;
/// A file with at least this many new bytes is kept apart from its
/// neighbours (unless they look alike): one segment then holds one kind of
/// data, and the engine that suits it can win.
const OWN_SEGMENT: u64 = 1 << 20;
/// Byte histograms closer than this (L1 distance of the two distributions,
/// 0 = same, 2 = disjoint) are "the same kind of data".
const SIMILAR: f64 = 0.3;

/// Rough peak memory one compressing worker needs beyond its segment: xz-9's
/// match finder (about 12x its window, which is sized to the segment) plus
/// zpaq's tables. Workers are capped by RAM so that a 32-core
/// machine with 8 GiB does not swap.
fn engine_mem(segment: u64) -> u64 {
    12 * segment.next_power_of_two().clamp(1 << 20, 64 << 20) + ZPAQ_MEM
}

/// Byte counts of a sample of some data: a cheap fingerprint of its kind.
type Hist = [u32; 256];

fn hist_of(bytes: &[u8]) -> Hist {
    let mut h = [0u32; 256];
    for &b in bytes.iter().step_by(13) {
        h[b as usize] += 1;
    }
    h
}

fn similar(a: &Hist, b: &Hist) -> bool {
    let (na, nb) = (
        a.iter().sum::<u32>().max(1) as f64,
        b.iter().sum::<u32>().max(1) as f64,
    );
    let dist: f64 = a
        .iter()
        .zip(b)
        .map(|(&x, &y)| (x as f64 / na - y as f64 / nb).abs())
        .sum();
    dist < SIMILAR
}

/// Cut a run of chunks into segments of at most `cap` bytes that follow file
/// boundaries. `run` holds (chunk id, chunk bytes, class, file): chunks of
/// one class may share a segment, a change of class starts a new one. A full
/// segment is cut where its last file began, so that files (and the lines in
/// them) stay whole; only a file larger than `cap` is cut inside.
fn split_run(run: &[(u32, u32, u32, u32)], cap: u32) -> Vec<Vec<u32>> {
    let mut out: Vec<Vec<u32>> = Vec::new();
    let mut total = 0u32;
    let mut class = None;
    // The file being added: where it began in the open segment, its bytes.
    let (mut file, mut file_at, mut file_bytes) = (None, 0usize, 0u32);
    for &(id, len, c, f) in run {
        if file != Some(f) {
            file = Some(f);
            file_at = out.last().map_or(0, |seg| seg.len());
            file_bytes = 0;
        }
        if class != Some(c) {
            out.push(Vec::new());
            (total, file_at) = (0, 0);
        } else if total + len > cap {
            let seg = out.last_mut().expect("a class is open");
            let moved = if file_at > 0 {
                seg.split_off(file_at)
            } else {
                Vec::new()
            };
            total = if moved.is_empty() { 0 } else { file_bytes };
            out.push(moved);
            file_at = 0;
        }
        class = Some(c);
        total += len;
        file_bytes += len;
        out.last_mut().expect("pushed above").push(id);
    }
    out
}

/// Do matches reaching across the proposed segments matter? Compare a fast
/// codec with a long window over the whole run against the same codec on
/// each piece alone. When the whole wins clearly, cutting would throw away
/// what xz's large window is there to find.
fn long_range_pays(data: &[u8], pieces: &[usize]) -> bool {
    let whole = || -> Option<usize> {
        let mut c = zstd::bulk::Compressor::new(3).ok()?;
        c.long_distance_matching(true).ok()?;
        c.window_log(27).ok()?;
        c.compress(data).ok().map(|v| v.len())
    };
    let mut start = 0usize;
    let slices: Vec<&[u8]> = pieces
        .iter()
        .map(|&n| {
            let s = &data[start..start + n];
            start += n;
            s
        })
        .collect();
    let parts = || -> usize {
        slices
            .par_iter()
            .map(|s| {
                zstd::bulk::compress(s, 3)
                    .map(|v| v.len())
                    .unwrap_or(s.len())
            })
            .sum()
    };
    let (whole, parts) = rayon::join(whole, parts);
    whole.is_some_and(|w| w * 100 < parts * 95)
}

/// One unit of compression work. Tasks of one `group` cover the same chunks:
/// either its pieces, or (`whole`) all of them as a single segment. `--size`
/// runs both layouts and keeps the smaller.
struct Task {
    ids: Vec<u32>,
    group: u32,
    whole: bool,
}

/// Decoded bytes small enough to hold whole: unpack then decodes every segment
/// in parallel up front. Above it, segments are decoded per batch on demand,
/// so memory stays bounded on archives larger than RAM.
const PRELOAD_CAP: u64 = 1 << 30;
/// Decoded segments kept across files: reuse (dedupe) is common, but the
/// cache must not become a second copy of the output.
const CHUNK_CACHE_CAP: usize = 512 << 20;
/// Compressed segments kept in memory while packing. Past this, blobs are
/// spooled next to the output and streamed into the archive, so a tree much
/// larger than RAM still packs.
const SPILL_CAP: u64 = 256 << 20;

/// The layout note is always welcome when it is at most one part in this many.
const LAYOUT_SHARE: u64 = 1000;

/// One way to store a segment.
struct Blob {
    engine: Engine,
    transform: u8,
    /// Bytes the engine was given.
    stored: u32,
    bytes: Vec<u8>,
}

/// One compressed segment as a worker returns it.
struct SegmentOut {
    best: Blob,
    /// zstd-19 on the same bytes, and whether it was measured.
    baseline: Option<(u64, bool)>,
}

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
    /// Bytes that came back verbatim from the reference tree.
    pub from_base_bytes: u64,
    /// Bytes of chunks that were rebuilt as a delta against the reference.
    pub diffed_bytes: u64,
    pub transposed_segments: usize,
    pub transposed_bytes: u64,
    /// Compressed segment bytes, before the manifest.
    pub payload: u64,
    /// What zstd-19 alone would have cost for the same bytes, and whether it
    /// was measured (`true`) or estimated from a probe (`false`). `None` in
    /// `--time`, where zstd is the engine and the comparison is trivial.
    pub baseline: Option<(u64, bool)>,
    pub engines: Vec<(String, usize)>,
    /// Files of the reference this archive needs.
    pub base_files: usize,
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
    /// Compressed bytes to hold before spooling to disk while writing an
    /// archive file. `pack` keeps everything in memory and ignores it.
    pub spill_cap: u64,
    /// An archive this run will replace. It may lie inside the input, and is
    /// never packed into its own successor.
    pub replaces: Option<PathBuf>,
    /// Animated progress line on stderr; off in tests and `--bench`.
    pub progress: Progress,
}

/// What an archive holds.
#[derive(Clone, Copy)]
pub enum Input<'a> {
    /// One file, or the contents of one directory: unpacks to itself.
    One(&'a Path),
    /// Files and directories side by side in one folder, each by its name.
    Named(&'a [PathBuf]),
}

impl Default for Options {
    fn default() -> Self {
        Self {
            mode: Mode::Balanced,
            base: None,
            transform: true,
            verbose: false,
            jobs: None,
            spill_cap: SPILL_CAP,
            replaces: None,
            progress: Progress::default(),
        }
    }
}

enum ChunkRec {
    Base {
        file: u32,
        off: u64,
        len: u32,
    },
    Seg {
        src: u32,
        /// Bytes this chunk occupies in its segment: the chunk itself, or a
        /// delta stream written against the reference.
        len: u32,
        delta: Option<DeltaRef>,
    },
}

impl ChunkRec {
    /// Bytes handed to the segment codec.
    fn len(&self) -> u32 {
        match self {
            ChunkRec::Base { len, .. } | ChunkRec::Seg { len, .. } => *len,
        }
    }
}

/// Where a delta stream finds the bytes it copies.
struct DeltaRef {
    file: u32,
    off: u64,
    len: u32,
    /// Bytes the chunk expands to.
    out_len: u32,
}

struct Source {
    path: Option<PathBuf>,
    off: u64,
    len: u32,
    inline: Option<Vec<u8>>,
    /// The bytes a delta chunk replaced, kept only so the reported zstd-19
    /// baseline still measures the input instead of the delta stream.
    orig: Option<Vec<u8>>,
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
    files: Vec<PathBuf>,
    /// What the archive records about each of them.
    records: Vec<BaseFile>,
    by_name: HashMap<Name, u32>,
    name: String,
}

impl BaseIndex {
    /// Reference bytes a chunk at `off` in `rel` should be diffed against,
    /// with their file and absolute offset.
    fn region(
        &self,
        rel: &Name,
        off: u64,
        len: usize,
        unnamed: bool,
    ) -> Option<(u32, u64, Vec<u8>)> {
        let file = match self.by_name.get(rel) {
            Some(&i) => i,
            None if unnamed && self.files.len() == 1 => 0,
            None => return None,
        };
        let path = &self.files[file as usize];
        let size = fs::metadata(path).ok()?.len();
        if size == 0 {
            return None;
        }
        // An edit shifts everything after it by its own length; one chunk of
        // margin covers any edit that leaves this chunk mostly intact.
        let margin = (chunk::MAX as u64).max(len as u64);
        let start = off.saturating_sub(margin);
        let end = off
            .saturating_add(len as u64)
            .saturating_add(margin)
            .min(size);
        let n = (end - start) as usize;
        if n < delta::MIN_MATCH {
            return None;
        }
        let bytes = read_range(path, start, n).ok()?;
        Some((file, start, bytes))
    }
}

#[derive(Default)]
struct Builder {
    chunks: Vec<ChunkRec>,
    /// Fingerprint of each new chunk's bytes, aligned with `chunks`.
    hists: Vec<Hist>,
    sources: Vec<Source>,
    seen: HashMap<[u8; 32], u32>,
    base: Option<BaseIndex>,
    /// A single-file reference diffs against the input even when the names
    /// differ, because there is nothing else it could mean.
    base_unnamed: bool,
    /// Prefix the reference does not know: the name of a lone directory that
    /// is stored by name.
    base_strip: Option<Name>,
    /// The archive being replaced (canonical path and length), to be skipped.
    skip: Option<(PathBuf, u64)>,
    verbose: bool,
    progress: Progress,
    /// Files seen so far, for the progress line.
    nfiles: u64,
}

impl Builder {
    fn add(&mut self, rel: &Name, path: &Path, off: u64, bytes: &[u8]) -> u32 {
        self.insert(rel, Some(path.to_path_buf()), off, None, bytes)
    }

    fn add_inline(&mut self, bytes: &[u8]) -> u32 {
        self.insert(&"".into(), None, 0, Some(bytes.to_vec()), bytes)
    }

    fn insert(
        &mut self,
        rel: &Name,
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

        let exact = self
            .base
            .as_ref()
            .and_then(|b| b.map.get(&hash))
            .map(|&(file, off, len)| ChunkRec::Base { file, off, len });
        self.hists.push(hist_of(bytes));
        if let Some(rec) = exact {
            self.chunks.push(rec);
            self.seen.insert(hash, id);
            return id;
        }

        // New byte for byte, but if the same path exists in the reference the
        // chunk is probably an edit of the chunk that used to be here: store
        // the difference instead of the whole thing.
        let known = self.base_strip.as_ref().and_then(|dir| rel.below(dir));
        let known = known.as_ref().unwrap_or(rel);
        let diff = self
            .base
            .as_ref()
            .and_then(|b| b.region(known, off, bytes.len(), self.base_unnamed))
            .and_then(|(file, base_off, region)| {
                let stream = delta::encode(bytes, &region, (off - base_off) as usize);
                worth_diffing(&stream, bytes).then_some((file, base_off, region.len(), stream))
            });
        if let Some((file, base_off, base_len, stream)) = diff {
            let src = self.sources.len() as u32;
            self.sources.push(Source {
                path: None,
                off: 0,
                len: stream.len() as u32,
                inline: Some(stream),
                orig: Some(bytes.to_vec()),
            });
            self.chunks.push(ChunkRec::Seg {
                src,
                len: self.sources[src as usize].len,
                delta: Some(DeltaRef {
                    file,
                    off: base_off,
                    len: base_len as u32,
                    out_len: bytes.len() as u32,
                }),
            });
            self.seen.insert(hash, id);
            return id;
        }

        let src = self.sources.len() as u32;
        self.sources.push(Source {
            path,
            off,
            len: bytes.len() as u32,
            inline,
            orig: None,
        });
        self.chunks.push(ChunkRec::Seg {
            src,
            len: bytes.len() as u32,
            delta: None,
        });
        self.seen.insert(hash, id);
        id
    }
}

/// A delta stream only earns its opcodes when it is far smaller than the
/// chunk; just below that the segment codec does better on the raw bytes.
fn worth_diffing(stream: &[u8], chunk: &[u8]) -> bool {
    stream.len() + 256 < chunk.len() - chunk.len() / 8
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

/// Read exactly `len` bytes at `off` from an open file. The read carries its
/// own offset, so parallel readers share one handle without racing on the
/// cursor (a seek followed by a read would hand one worker another's bytes).
fn read_at(f: &File, path: &Path, off: u64, len: usize) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    #[cfg(unix)]
    let read = {
        use std::os::unix::fs::FileExt;
        f.read_exact_at(&mut buf, off)
    };
    #[cfg(windows)]
    let read = {
        use std::io::ErrorKind;
        use std::os::windows::fs::FileExt;
        let mut done = 0usize;
        loop {
            if done == len {
                break Ok(());
            }
            match f.seek_read(&mut buf[done..], off + done as u64) {
                Ok(0) => break Err(std::io::Error::from(ErrorKind::UnexpectedEof)),
                Ok(n) => done += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => break Err(e),
            }
        }
    };
    read.with_context(|| format!("read {}", path.display()))?;
    Ok(buf)
}

/// Feed every content-defined chunk of a file to `f`, in order.
fn stream_chunks<F>(path: &Path, hasher: &mut blake3::Hasher, mut f: F) -> Result<u64>
where
    F: FnMut(u64, &[u8]) -> Result<()>,
{
    let mut reader = File::open(path)?;
    // Buffers sized to the file: a tree of small files must not pay for (and
    // zero) megabytes per file. A file that grows while it is read still
    // works, block by block.
    let hint = reader.metadata().map(|m| m.len()).unwrap_or(0) as usize;
    let mut buf: Vec<u8> = Vec::with_capacity(hint.min(READ_BLOCK + chunk::MAX));
    let mut block = vec![0u8; hint.clamp(4096, READ_BLOCK)];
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

fn chunk_file(rel: &Name, path: &Path, b: &mut Builder) -> Result<(Vec<u32>, [u8; 8], u64)> {
    let mut hasher = blake3::Hasher::new();
    let mut ids = Vec::new();
    let total = stream_chunks(path, &mut hasher, |off, bytes| {
        ids.push(b.add(rel, path, off, bytes));
        // Bytes read, not bytes stored: duplicates still cross the disk.
        b.progress.add(bytes.len() as u64);
        Ok(())
    })?;
    Ok((ids, hash8_of(hasher), total))
}

fn walk(
    dir: &Path,
    prefix: Option<&Name>,
    b: &mut Builder,
    entries: &mut Vec<Entry>,
) -> Result<u64> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .with_context(|| format!("read dir {}", dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()?;
    names.sort_by_key(|a| a.file_name());

    let mut raw = 0u64;
    for de in names {
        let name = Name::from_os(&de.file_name())?;
        let rel = match prefix {
            Some(dir) => dir.join(&name),
            None => name,
        };
        raw += add_path(rel, &de.path(), b, entries)?;
    }
    Ok(raw)
}

/// Add one file, symlink or directory tree under the name `rel`.
fn add_path(rel: Name, path: &Path, b: &mut Builder, entries: &mut Vec<Entry>) -> Result<u64> {
    let md =
        fs::symlink_metadata(path).with_context(|| format!("cannot read {}", path.display()))?;
    let file_type = md.file_type();
    let perm = perm_of(&md);
    let mtime = mtime_of(&md);

    if file_type.is_symlink() {
        let target = fs::read_link(path)?;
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
        Ok(bytes.len() as u64)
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
        walk(path, Some(&rel), b, entries)
    } else if b.skip.as_ref().is_some_and(|(skip, len)| {
        md.len() == *len && path.canonicalize().is_ok_and(|p| p == *skip)
    }) {
        Ok(0)
    } else {
        let (ids, hash, size) = chunk_file(&rel, path, b)?;
        b.nfiles += 1;
        b.progress.detail(&format!(
            "{} {}",
            b.nfiles,
            if b.nfiles == 1 { "file" } else { "files" }
        ));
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
        Ok(size)
    }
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

/// Collect the regular files of a tree in a deterministic order.
fn base_files(root: &Path) -> Result<Vec<(Name, PathBuf)>> {
    fn go(dir: &Path, prefix: Option<&Name>, out: &mut Vec<(Name, PathBuf)>) -> Result<()> {
        let mut names: Vec<_> = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
        names.sort_by_key(|a| a.file_name());
        for de in names {
            let name = Name::from_os(&de.file_name())?;
            let rel = prefix.map_or_else(|| name.clone(), |dir| dir.join(&name));
            let file_type = de.file_type()?;
            if file_type.is_dir() {
                go(&de.path(), Some(&rel), out)?;
            } else if file_type.is_file() {
                out.push((rel, de.path()));
            }
        }
        Ok(())
    }

    let md = fs::symlink_metadata(root)
        .with_context(|| format!("cannot read reference {}", root.display()))?;
    if md.is_file() {
        Ok(vec![(entry_name(root)?, root.to_path_buf())])
    } else if md.is_dir() {
        let mut out = Vec::new();
        go(root, None, &mut out)?;
        Ok(out)
    } else {
        bail!("reference must be a file or a directory")
    }
}

/// Build the reference index. Also reports whether the reference is a single
/// file, whose name then does not have to match the input's: there is only one
/// candidate to diff against.
fn build_base(root: &Path, progress: &Progress) -> Result<(BaseIndex, bool)> {
    let mut index = BaseIndex {
        map: HashMap::new(),
        files: Vec::new(),
        records: Vec::new(),
        by_name: HashMap::new(),
        name: root
            .file_name()
            .map_or_else(|| "ref".into(), |s| s.to_string_lossy().into_owned()),
    };
    for (i, (name, path)) in base_files(root)?.into_iter().enumerate() {
        progress.detail(&format!("{} file{}", i + 1, if i == 0 { "" } else { "s" }));
        let i = i as u32;
        let mut hasher = blake3::Hasher::new();
        let size = stream_chunks(&path, &mut hasher, |off, bytes| {
            let chunk = (i, off, bytes.len() as u32);
            index.map.insert(*blake3::hash(bytes).as_bytes(), chunk);
            progress.add(bytes.len() as u64);
            Ok(())
        })?;
        index.by_name.insert(name.clone(), i);
        index.files.push(path);
        index.records.push(BaseFile {
            name,
            size,
            hash: hash16(&hasher),
        });
    }
    Ok((index, fs::symlink_metadata(root)?.is_file()))
}

fn hash16(h: &blake3::Hasher) -> [u8; 16] {
    h.finalize().as_bytes()[..16].try_into().unwrap()
}

/// Memory the machine can spare, used only to size the worker pool and the
/// decode preload: what is available now on Linux and Windows, the installed
/// RAM on macOS (callers take half). `None` when the OS will not say.
fn available_memory() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let text = fs::read_to_string("/proc/meminfo").ok()?;
        let line = text.lines().find_map(|l| l.strip_prefix("MemAvailable:"))?;
        let kb: u64 = line.split_whitespace().next()?.parse().ok()?;
        Some(kb.saturating_mul(1024))
    }
    #[cfg(target_os = "macos")]
    {
        let mut bytes: u64 = 0;
        let mut len = std::mem::size_of::<u64>();
        // SAFETY: `hw.memsize` is a u64; `bytes` and `len` describe exactly
        // that much writable memory, and nothing is being set.
        let rc = unsafe {
            libc::sysctlbyname(
                c"hw.memsize".as_ptr(),
                (&raw mut bytes).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        (rc == 0 && bytes > 0).then_some(bytes)
    }
    #[cfg(windows)]
    {
        #[repr(C)]
        struct MemoryStatusEx {
            length: u32,
            memory_load: u32,
            total_phys: u64,
            avail_phys: u64,
            total_page_file: u64,
            avail_page_file: u64,
            total_virtual: u64,
            avail_virtual: u64,
            avail_extended_virtual: u64,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GlobalMemoryStatusEx(status: *mut MemoryStatusEx) -> i32;
        }
        // SAFETY: an all-zero MEMORYSTATUSEX is valid; `length` tells the
        // call how much it may write, which is the size of the struct.
        let mut status: MemoryStatusEx = unsafe { std::mem::zeroed() };
        status.length = std::mem::size_of::<MemoryStatusEx>() as u32;
        let ok = unsafe { GlobalMemoryStatusEx(&mut status) } != 0;
        (ok && status.avail_phys > 0).then_some(status.avail_phys)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    None
}

/// A spool file for compressed segments, removed when it goes out of scope.
struct Spool {
    file: File,
    path: PathBuf,
}

impl Drop for Spool {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Create a spool file without ever truncating one that already exists (it
/// could be somebody's data): try `name.blobs.tmp`, then numbered variants.
fn create_spool(base: &Path) -> Result<Spool> {
    for n in 0..100 {
        let path = if n == 0 {
            base.with_extension("blobs.tmp")
        } else {
            base.with_extension(format!("{n}.blobs.tmp"))
        };
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok(Spool { file, path }),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).with_context(|| format!("create {}", path.display())),
        }
    }
    bail!("cannot find a free spool name next to {}", base.display())
}

/// Where compressed segments wait while the manifest is being built. The
/// manifest has to come first in the file, but its contents (segment lengths)
/// are only known after compression, so blobs are spooled until then.
struct BlobSink {
    cap: u64,
    path: Option<PathBuf>,
    mem: Vec<Vec<u8>>,
    spool: Option<Spool>,
    len: u64,
}

impl BlobSink {
    fn memory() -> Self {
        Self {
            cap: u64::MAX,
            path: None,
            mem: Vec::new(),
            spool: None,
            len: 0,
        }
    }

    fn spilling(cap: u64, path: PathBuf) -> Self {
        Self {
            cap,
            path: Some(path),
            ..Self::memory()
        }
    }

    fn len(&self) -> u64 {
        self.len
    }

    fn put(&mut self, blob: &[u8]) -> Result<()> {
        if self.spool.is_none() && self.len.saturating_add(blob.len() as u64) > self.cap {
            let base = self
                .path
                .as_ref()
                .expect("a spilling sink has a spool path");
            let mut spool = create_spool(base)?;
            for b in self.mem.drain(..) {
                spool.file.write_all(&b)?;
            }
            self.spool = Some(spool);
        }
        match &mut self.spool {
            Some(s) => s.file.write_all(blob)?,
            None => self.mem.push(blob.to_vec()),
        }
        self.len += blob.len() as u64;
        Ok(())
    }

    fn copy_to(&mut self, w: &mut impl Write) -> Result<()> {
        match &mut self.spool {
            Some(s) => {
                s.file.flush()?;
                let mut f = File::open(&s.path)?;
                std::io::copy(&mut f, w)?;
            }
            None => {
                for b in &self.mem {
                    w.write_all(b)?;
                }
            }
        }
        Ok(())
    }
}

/// A writer that reports every byte to the progress line.
struct Counted<'a, W: Write + ?Sized> {
    w: &'a mut W,
    p: &'a Progress,
}

impl<W: Write + ?Sized> Write for Counted<'_, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.w.write(buf)?;
        self.p.add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.w.flush()
    }
}

/// Build a complete `.sca` image in memory. Tests and `--bench` use this; the
/// CLI writes straight to a file with [`pack_file`], so a large tree does not
/// have to fit in RAM twice.
pub fn pack(input: Input, o: &Options) -> Result<(Vec<u8>, PackInfo)> {
    let mut sink = BlobSink::memory();
    let (header, note, info) = pack_to(input, o, &mut sink)?;
    let mut image = Vec::with_capacity(header.len() + sink.len() as usize + note.len());
    image.extend_from_slice(&header);
    sink.copy_to(&mut image)?;
    image.extend_from_slice(&note);
    Ok((image, info))
}

/// Pack straight to `dest`. Compressed segments are spooled to a sibling file
/// once they pass `o.spill_cap`, so the archive itself is never held in memory.
/// Returns the image length and the receipt data.
pub fn pack_file(input: Input, o: &Options, dest: &Path) -> Result<(u64, PackInfo)> {
    let result = (|| {
        let mut sink = BlobSink::spilling(o.spill_cap, dest.to_path_buf());
        let (header, note, info) = pack_to(input, o, &mut sink)?;
        let image_len = header.len() as u64 + sink.len() + note.len() as u64;
        o.progress.phase_total("writing", image_len);
        let file = File::create(dest).with_context(|| format!("create {}", dest.display()))?;
        let mut out = std::io::BufWriter::with_capacity(1 << 20, file);
        let mut w = Counted {
            w: &mut out,
            p: &o.progress,
        };
        w.write_all(&header)?;
        sink.copy_to(&mut w)?;
        w.write_all(&note)?;
        w.flush()
            .with_context(|| format!("write {}", dest.display()))?;
        Ok((image_len, info))
    })();
    if result.is_err() {
        let _ = fs::remove_file(dest);
    }
    result
}

/// The name an input gets inside an archive; `.` and `..` are resolved.
pub fn entry_name(path: &Path) -> Result<Name> {
    let full;
    let name = match path.file_name() {
        Some(n) => n,
        None => {
            full = path
                .canonicalize()
                .with_context(|| format!("cannot read {}", path.display()))?;
            full.file_name()
                .with_context(|| format!("{} has no name to store", path.display()))?
        }
    };
    Name::from_os(name)
}

/// Write a segment's bytes and record where they went.
fn place(s: &mut Segment, blob: &Blob, sink: &mut BlobSink) -> Result<()> {
    s.engine = blob.engine as u8;
    s.transform = blob.transform;
    s.stored_len = blob.stored;
    s.comp_len = blob.bytes.len() as u32;
    s.offset = sink.len();
    sink.put(&blob.bytes)
}

/// Returns the header, the note that follows the data, and the receipt.
fn pack_to(input: Input, o: &Options, sink: &mut BlobSink) -> Result<(Vec<u8>, Vec<u8>, PackInfo)> {
    // The only path, when there is just one.
    let lone = match input {
        Input::One(p) => Some(p),
        Input::Named([p]) => Some(p.as_path()),
        Input::Named(_) => None,
    };
    let lone_md = lone
        .map(|p| fs::symlink_metadata(p).with_context(|| format!("cannot read {}", p.display())))
        .transpose()?;
    let lone_is_dir = lone_md.as_ref().is_some_and(|md| md.is_dir());
    let root_is_dir = lone_is_dir || matches!(input, Input::Named(_));

    let mut b = Builder {
        verbose: o.verbose,
        progress: o.progress.clone(),
        ..Default::default()
    };
    if let Some(p) = &o.base {
        o.progress.phase("reading reference");
        let (index, single) = build_base(p, &o.progress)?;
        b.base = Some(index);
        b.base_unnamed = single && lone.is_some() && !lone_is_dir;
        if let Input::Named([p]) = input
            && lone_is_dir
        {
            b.base_strip = Some(entry_name(p)?);
        }
    }
    if let Some(p) = &o.replaces
        && let Ok(md) = fs::symlink_metadata(p)
        && md.is_file()
    {
        b.skip = Some((p.canonicalize()?, md.len()));
    }
    o.progress.phase("reading");
    let mut entries = Vec::new();

    let raw = match input {
        Input::One(dir) if lone_is_dir => walk(dir, None, &mut b, &mut entries)?,
        Input::One(path) => {
            // One file's size is known up front, so `reading` shows a real
            // percentage; chunk_file counts every chunk as it crosses the disk.
            if let Some(md) = lone_md.filter(|md| md.is_file()) {
                o.progress.phase_total("reading", md.len());
            }
            add_path(entry_name(path)?, path, &mut b, &mut entries)?
        }
        Input::Named(paths) => {
            let mut named = paths
                .iter()
                .map(|p| Ok((entry_name(p)?, p)))
                .collect::<Result<Vec<_>>>()?;
            named.sort();
            if let Some(w) = named.windows(2).find(|w| w[0].0 == w[1].0) {
                bail!(
                    "two inputs are named {}: {} and {}",
                    w[0].0,
                    w[0].1.display(),
                    w[1].1.display()
                );
            }
            let mut raw = 0;
            for (name, path) in named {
                raw += add_path(name, path, &mut b, &mut entries)?;
            }
            raw
        }
    };

    entries.sort_by(|a, b| a.name.cmp(&b.name));

    // Lay out the segments (the compression unit). New chunks are taken in
    // file order; each chunk knows its offset inside its segment.
    let n = b.chunks.len();
    let len_of = |id: u32| b.chunks[id as usize].len();
    // (chunk id, bytes, class, file). A class is "files that may share a
    // segment": all small files together, a big file alone or with look-alike
    // big neighbours.
    let mut stream: Vec<(u32, u32, u32, u32)> = Vec::new();
    {
        let mut placed = vec![false; n];
        let mut prev_big: Option<(u32, Hist)> = None;
        let mut classes = 1u32;
        for (file, e) in entries.iter().enumerate() {
            let ids: Vec<u32> = e
                .chunks
                .iter()
                .copied()
                .filter(|&id| {
                    // Taken from the reference, or already placed: skip.
                    let new = matches!(b.chunks[id as usize], ChunkRec::Seg { .. })
                        && !placed[id as usize];
                    placed[id as usize] = true;
                    new
                })
                .collect();
            let bytes: u64 = ids.iter().map(|&id| len_of(id) as u64).sum();
            let class = if bytes < OWN_SEGMENT {
                0
            } else {
                let mut h = [0u32; 256];
                for &id in &ids {
                    for (a, x) in h.iter_mut().zip(&b.hists[id as usize]) {
                        *a += x;
                    }
                }
                let class = match &prev_big {
                    Some((c, ph)) if similar(ph, &h) => *c,
                    _ => {
                        classes += 1;
                        classes - 1
                    }
                };
                prev_big = Some((class, h));
                class
            };
            stream.extend(ids.iter().map(|&id| (id, len_of(id), class, file as u32)));
        }
    }
    // Runs of up to MAX_SEGMENT: the largest thing one engine ever sees.
    let mut runs: Vec<&[(u32, u32, u32, u32)]> = Vec::new();
    {
        let (mut start, mut total) = (0usize, 0u32);
        for (i, &(_, len, _, _)) in stream.iter().enumerate() {
            if i > start && total + len > MAX_SEGMENT {
                runs.push(&stream[start..i]);
                start = i;
                total = 0;
            }
            total += len;
        }
        if start < stream.len() {
            runs.push(&stream[start..]);
        }
    }
    // Per run: cut it along file boundaries, or keep it whole when a fast
    // measurement says far-apart repeats are worth more than the cut.
    o.progress.phase("planning");
    let cap = if o.mode == Mode::Time {
        TIME_SEGMENT
    } else {
        MAX_MEASURED as u32
    };
    let mut tasks: Vec<Task> = Vec::new();
    for (group, run) in runs.iter().enumerate() {
        let group = group as u32;
        let pieces = split_run(run, cap);
        let whole = || Task {
            ids: run.iter().map(|&(id, ..)| id).collect(),
            group,
            whole: true,
        };
        let cut = |tasks: &mut Vec<Task>| {
            tasks.extend(pieces.iter().map(|ids| Task {
                ids: ids.clone(),
                group,
                whole: false,
            }))
        };
        let load = || -> Result<Vec<u8>> {
            let mut data = Vec::new();
            for &(id, ..) in run.iter() {
                if let ChunkRec::Seg { src, .. } = b.chunks[id as usize] {
                    data.extend_from_slice(&b.sources[src as usize].bytes()?);
                }
            }
            Ok(data)
        };
        let run_bytes: u64 = run.iter().map(|&(_, len, ..)| len as u64).sum();
        if pieces.len() == 1 {
            cut(&mut tasks);
        } else if o.mode == Mode::Size {
            tasks.push(whole());
            cut(&mut tasks);
        } else {
            let data = if o.mode == Mode::Balanced || run_bytes <= fields::MAX_INPUT {
                load()?
            } else {
                Vec::new()
            };
            // Table-like data small enough to transpose in one piece gains
            // more from long columns than from separate segments.
            let columns =
                o.transform && run_bytes <= fields::MAX_INPUT && fields::detect(&data).is_some();
            let lens: Vec<usize> = pieces
                .iter()
                .map(|ids| ids.iter().map(|&id| len_of(id) as usize).sum())
                .collect();
            if columns || (o.mode == Mode::Balanced && long_range_pays(&data, &lens)) {
                tasks.push(whole());
            } else {
                cut(&mut tasks);
            }
        }
    }
    let mut seg_of = vec![u32::MAX; n];
    let mut in_seg = vec![0u32; n];

    // How much is being compressed, and how many workers can safely run at
    // once. Two limits keep max cores safe: a worker needs `engine_mem`, and
    // each task holds its segment plus a raw copy for the baseline. `--jobs`
    // overrides the count, capped at the core count; the default also respects
    // memory.
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let seg_bytes: u64 = tasks
        .iter()
        .flat_map(|t| t.ids.iter())
        .map(|&id| b.chunks[id as usize].len() as u64)
        .sum();
    let max_seg = tasks
        .iter()
        .map(|t| {
            t.ids
                .iter()
                .map(|&id| b.chunks[id as usize].len() as u64)
                .sum::<u64>()
        })
        .max()
        .unwrap_or(0);
    let budget = available_memory().map(|m| m / 2).unwrap_or(4 << 30);
    let per_task = max_seg.saturating_mul(4) + engine_mem(max_seg);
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
    // Engine selection is part of compressing, so the line moves into that
    // phase before calibrating: it must not sit on `reading` while real work
    // runs. One long segment reports nothing until it finishes, so the size
    // of the work stands in for a percentage that would sit at 0% for minutes.
    o.progress.phase_total("compressing", seg_bytes);
    o.progress.detail(&format!(
        "{} segment{}",
        tasks.len(),
        if tasks.len() == 1 { "" } else { "s" }
    ));
    let chooser = Chooser::new(o.mode);
    let done_segs = AtomicUsize::new(0);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()
        .context("cannot start worker pool")?;
    let mut segments = Vec::with_capacity(tasks.len());
    let mut finished: Vec<Option<SegmentOut>> = Vec::with_capacity(tasks.len());
    let mut emitted = 0usize;
    let mut new_bytes = 0u64;
    let mut baseline: Option<(u64, bool)> = if o.mode == Mode::Time {
        None
    } else {
        Some((0, true))
    };
    // Compress a memory-sized wave of segments at a time: its blobs are
    // written to the sink and dropped before the next wave starts, so packing
    // never holds the whole archive.
    for (wave_index, wave) in tasks.chunks(threads).enumerate() {
        let lens: Vec<u64> = wave
            .iter()
            .map(|t| {
                t.ids
                    .iter()
                    .map(|&id| b.chunks[id as usize].len() as u64)
                    .sum()
            })
            .collect();
        let results: Vec<Result<SegmentOut>> = pool.install(|| {
            wave.par_iter()
                .enumerate()
                .map(|(j, task)| {
                    let ids = &task.ids;
                    let i = wave_index * threads + j;
                    let mut data = Vec::new();
                    // Chunks stored as deltas are not the bytes that arrived, so
                    // the reported baseline is measured on the originals instead.
                    let mut raw_data: Option<Vec<u8>> = None;
                    for &id in ids {
                        if let ChunkRec::Seg { src, .. } = b.chunks[id as usize] {
                            let s = &b.sources[src as usize];
                            let v = s.bytes()?;
                            data.extend_from_slice(&v);
                            match &s.orig {
                                Some(o) => {
                                    let rd = raw_data.get_or_insert_with(|| {
                                        data[..data.len() - v.len()].to_vec()
                                    });
                                    rd.extend_from_slice(o);
                                }
                                None => {
                                    if let Some(rd) = raw_data.as_mut() {
                                        rd.extend_from_slice(&v);
                                    }
                                }
                            }
                        }
                    }
                    let raw_all: &[u8] = raw_data.as_deref().unwrap_or(&data);
                    // What `tar | zstd -19` would see: the bytes as they arrived,
                    // before any transform. On a small segment the baseline is
                    // measured whole (in parallel, so it costs no wall time); on a
                    // large one it is estimated from a probe.
                    let raw_len = raw_all.len();
                    // Media and archives are the common large input, and no
                    // engine shrinks them. A zstd-1 pass over the whole
                    // segment costs milliseconds; when it cannot save even
                    // 1%, store the bytes and skip every measurement
                    // (zstd-19 would gain no more than that either).
                    let flat = o.mode != Mode::Time
                        && zstd::bulk::compress(&data, 1)
                            .is_ok_and(|z| z.len() as u64 * 100 >= data.len() as u64 * 99);
                    let measure = o.mode != Mode::Time && !flat;
                    let exact = raw_len <= BASELINE_EXACT;
                    let raw_probe = if !measure {
                        Vec::new()
                    } else {
                        crate::policy::sample(raw_all)
                    };
                    let raw_copy = if measure && exact {
                        Some(raw_all.to_vec())
                    } else {
                        None
                    };

                    // Transpose the whole segment, not one file: columns only pay
                    // off when many records share a shape.
                    let mut transform = 0u8;
                    if o.transform
                        && let Some(d) = fields::detect(&data)
                    {
                        let t = fields::encode(&data, d);
                        if worth_transposing(&data, &t) {
                            data = t;
                            transform = 1;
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
                    let stored = data.len();

                    // The reported baseline is zstd-19 on the raw bytes, exactly
                    // what `tar | zstd -19` would compress. The safety net runs on
                    // the bytes actually handed to the engine, which differ under
                    // a transform.
                    let zprobe = if !measure {
                        None
                    } else {
                        crate::engines::zstd19(&probe).ok().map(|v| v.len())
                    };
                    let raw_zprobe = if !measure {
                        None
                    } else {
                        crate::engines::zstd19(&raw_probe).ok().map(|v| v.len())
                    };

                    let pick;
                    let mut zsafe: Option<Vec<u8>> = None;
                    let mut zraw: Option<Vec<u8>> = None;
                    if flat {
                        pick = (Engine::Store, std::mem::take(&mut data));
                    } else if o.mode == Mode::Time {
                        let cand = chooser.pick_on(&data, &probe).0;
                        pick = if cand.engine == Engine::Store {
                            (Engine::Store, std::mem::take(&mut data))
                        } else {
                            chooser.compress_with(&data, cand)
                        };
                    } else if o.mode == Mode::Size {
                        // `compress_all` already runs zstd on these bytes, so the
                        // safety net needs nothing extra; the baseline still wants
                        // the untransformed bytes.
                        let raw = raw_copy.as_deref().unwrap_or(&data);
                        let (p, z) = rayon::join(
                            || chooser.compress_all(&data, &probe),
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
                        let (choice, probed) = chooser.pick_on(&data, &probe);
                        // `zstd` only runs for real when it may win: always on a
                        // small segment, otherwise when its probe looks cheaper.
                        let suspect = zprobe.is_some_and(|z| z < probed);
                        let run_safe = exact || suspect;
                        let raw = raw_copy.as_deref().unwrap_or(&data);
                        let (p, (safe, r)) = rayon::join(
                            || chooser.compress_with(&data, choice),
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
                    let mut baseline = match &zraw {
                        _ if flat => Some((raw_len as u64, false)),
                        Some(z) => Some((z.len() as u64, true)),
                        None => raw_zprobe.map(|z| (scale(z, raw_probe.len(), raw_len), false)),
                    };
                    // The archive is never larger than zstd-19 on the same bytes:
                    // if it won, store its output and drop the transform.
                    // `zsafe` holds zstd on the bytes the engine was given, so it
                    // only wins with the transform kept; `zraw` holds raw bytes.
                    let mut best_z: Option<(Vec<u8>, bool)> = zsafe.map(|z| (z, false));
                    if let Some(z) = zraw.take()
                        && best_z.as_ref().is_none_or(|(b, _)| z.len() < b.len())
                    {
                        best_z = Some((z, true));
                    }
                    let blob = |(engine, bytes): crate::policy::Packed| Blob {
                        engine,
                        transform,
                        stored: stored as u32,
                        bytes,
                    };
                    let raw_zstd = |bytes| Blob {
                        engine: Engine::Zstd,
                        transform: 0,
                        stored: raw_len as u32,
                        bytes,
                    };
                    let mut best = blob(pick);
                    if let Some((z, raw)) = best_z {
                        let z = if raw {
                            raw_zstd(z)
                        } else {
                            blob((Engine::Zstd, z))
                        };
                        if z.bytes.len() < best.bytes.len() {
                            best = z;
                        }
                    }
                    // A stored segment already is its bytes: hand them
                    // over instead of holding a second copy while the rest
                    // of the segment finishes.
                    if best.engine == Engine::Store {
                        if !data.is_empty() {
                            best.bytes = std::mem::take(&mut data);
                        }
                    } else if !exact
                        && measure
                        && matches!(best.engine, Engine::Xz | Engine::Brotli | Engine::Zpaq)
                    {
                        // Above the measured-baseline size the estimate can
                        // be close but not exact. When it says zstd-19 could
                        // beat the winner, run it for real rather than ship
                        // an archive that loses to the baseline.
                        // Incompressible data picks store or zstd-1, so this
                        // never spends minutes of zstd-19 on random bytes.
                        // The raw bytes are gone if the segment was
                        // transposed and no copy was kept.
                        let raw_now: Option<&[u8]> =
                            raw_data
                                .as_deref()
                                .or(if transform == 0 { Some(&data) } else { None });
                        if let (Some((est, _)), Some(raw_now)) = (baseline, raw_now) {
                            let size = best.bytes.len() as u64;
                            if est <= size + size / 50
                                && let Ok(z) = crate::engines::zstd19(raw_now)
                            {
                                baseline = Some((z.len() as u64, true));
                                if z.len() < best.bytes.len() {
                                    best = raw_zstd(z);
                                }
                            }
                        }
                    }
                    if o.verbose {
                        eprintln!(
                            "  seg {:>4}/{}  {:>9} → {:>9}  {}{}{}",
                            i + 1,
                            tasks.len(),
                            crate::human(best.stored as u64),
                            crate::human(best.bytes.len() as u64),
                            best.engine.name(),
                            if best.transform == 1 {
                                "  +transpose"
                            } else {
                                ""
                            },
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
                    o.progress.add(lens[j]);
                    let done = done_segs.fetch_add(1, Ordering::Relaxed) + 1;
                    o.progress.detail(&format!(
                        "{done}/{} segment{}",
                        tasks.len(),
                        if tasks.len() == 1 { "" } else { "s" }
                    ));
                    Ok(SegmentOut { best, baseline })
                })
                .collect()
        });
        for r in results {
            finished.push(Some(r?));
        }
        // Emit every group whose tasks are all in. A group with both layouts
        // keeps the smaller one; segment ids follow emission order.
        while emitted < finished.len() {
            let group = tasks[emitted].group;
            let end = emitted
                + tasks[emitted..]
                    .iter()
                    .take_while(|t| t.group == group)
                    .count();
            if end > finished.len() {
                break;
            }
            let size = |whole: bool| -> Option<usize> {
                let mut sizes = (emitted..end)
                    .filter(|&i| tasks[i].whole == whole)
                    .filter_map(|i| finished[i].as_ref())
                    .map(|s| s.best.bytes.len())
                    .peekable();
                sizes.peek().is_some().then(|| sizes.sum())
            };
            let keep_whole = match (size(true), size(false)) {
                (Some(w), Some(p)) => w < p,
                (w, _) => w.is_some(),
            };
            for i in emitted..end {
                let out = std::mem::take(&mut finished[i]).expect("emitted once");
                if tasks[i].whole != keep_whole {
                    continue;
                }
                let ids = &tasks[i].ids;
                let seg_id = segments.len() as u32;
                let mut orig = 0u32;
                for &id in ids {
                    seg_of[id as usize] = seg_id;
                    in_seg[id as usize] = orig;
                    orig += b.chunks[id as usize].len();
                }
                new_bytes += orig as u64;
                baseline = match (baseline, out.baseline) {
                    (Some((acc, exact)), Some((n, e))) => Some((acc + n, exact && e)),
                    _ => None,
                };
                segments.push(Segment {
                    orig_len: orig,
                    stored_len: 0,
                    comp_len: 0,
                    engine: 0,
                    transform: 0,
                    offset: 0,
                });
                place(&mut segments[seg_id as usize], &out.best, sink)?;
            }
            emitted = end;
        }
    }

    let offset = sink.len();
    let mut hist: HashMap<&'static str, usize> = HashMap::new();
    let mut transposed = (0usize, 0u64);
    for s in &segments {
        *hist
            .entry(Engine::from_id(s.engine).unwrap().name())
            .or_default() += 1;
        if s.transform != 0 {
            transposed.0 += 1;
            transposed.1 += s.orig_len as u64;
        }
    }

    o.progress.phase("building manifest");
    let mut from_base_bytes = 0u64;
    let mut diffed_bytes = 0u64;
    let mut chunks: Vec<Chunk> = Vec::with_capacity(n);
    for (id, rec) in b.chunks.iter().enumerate() {
        match rec {
            ChunkRec::Base { file, off, len } => {
                from_base_bytes += *len as u64;
                chunks.push(Chunk {
                    orig_len: *len,
                    slice_len: 0,
                    kind: CHUNK_IN_BASE,
                    segment: 0,
                    in_seg: 0,
                    base_file: *file,
                    base_off: *off,
                    base_len: 0,
                });
            }
            ChunkRec::Seg { len, delta, .. } => {
                let (kind, orig_len, base_file, base_off, base_len) = match delta {
                    Some(d) => {
                        diffed_bytes += d.out_len as u64;
                        (CHUNK_DELTA, d.out_len, d.file, d.off, d.len)
                    }
                    None => (CHUNK_IN_SEGMENT, *len, 0, 0, 0),
                };
                chunks.push(Chunk {
                    orig_len,
                    slice_len: *len,
                    kind,
                    segment: seg_of[id],
                    in_seg: in_seg[id],
                    base_file,
                    base_off,
                    base_len,
                });
            }
        }
    }

    // Record only the reference files this archive reads, in order of use.
    let base = b.base.as_ref().and_then(|index| {
        let mut files = Vec::new();
        let mut at: HashMap<u32, u32> = HashMap::new();
        for c in chunks.iter_mut().filter(|c| c.kind != CHUNK_IN_SEGMENT) {
            c.base_file = *at.entry(c.base_file).or_insert_with(|| {
                files.push(index.records[c.base_file as usize].clone());
                files.len() as u32 - 1
            });
        }
        let name = index.name.clone();
        (!files.is_empty()).then_some(Base { name, files })
    });

    let manifest = Manifest {
        is_dir: root_is_dir,
        data_len: offset,
        base,
        entries,
        chunks,
        segments,
    };

    let (header, packed) = container::encode_header(&manifest);
    // The layout, while the archive stays within zstd-19 (2% below an estimate)
    // or hardly notices; otherwise one line. A delta is beyond guessing without
    // it, and far below zstd-19 on its input.
    let layout = crate::recipe::note()?;
    let size = header.len() as u64 + offset + layout.len() as u64;
    let fits = baseline.is_some_and(|(z, exact)| size <= if exact { z } else { z - z / 50 });
    let note = if fits || manifest.base.is_some() || layout.len() as u64 * LAYOUT_SHARE <= size {
        layout
    } else {
        let mut names: Vec<&str> = hist.keys().copied().collect();
        names.sort();
        let list_at = header.len() - 16 - container::list_len(&header)?;
        crate::recipe::hint(list_at, packed, &names)
    };

    let mut engines: Vec<(String, usize)> =
        hist.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    engines.sort();

    let info = PackInfo {
        raw,
        unique_bytes: b.chunks.iter().map(|c| c.len() as u64).sum(),
        new_bytes,
        from_base_bytes,
        diffed_bytes,
        transposed_segments: transposed.0,
        transposed_bytes: transposed.1,
        payload: offset,
        baseline,
        engines,
        base_files: manifest.base.map_or(0, |b| b.files.len()),
    };
    Ok((header, note, info))
}

/// Decode an archive file without reading the whole image into memory.
pub fn unpack_file(
    path: &Path,
    dest: &Path,
    base: Option<&Path>,
    verbose: bool,
    jobs: Option<usize>,
    progress: &Progress,
) -> Result<UnpackInfo> {
    let (m, blobs) = open_image(path)?;
    unpack_blobs(blobs, m, dest, base, verbose, jobs, progress)
}

fn unpack_blobs(
    blobs: Blobs<'_>,
    m: Manifest,
    dest: &Path,
    base: Option<&Path>,
    verbose: bool,
    jobs: Option<usize>,
    progress: &Progress,
) -> Result<UnpackInfo> {
    let t0 = Instant::now();
    if m.base.is_some() {
        progress.phase("reading reference");
    }
    let base = open_base(&m, base, progress)?;
    let total: u64 = m
        .entries
        .iter()
        .filter(|e| e.kind != KIND_DIR)
        .map(|e| e.size)
        .sum();
    progress.phase_total("restoring", total);
    // Decode the data before creating anything, so a corrupt archive never
    // leaves a half-written tree behind.
    let mut cache = ChunkCache::new(blobs, &m, base, verbose, jobs)?;

    // An archive of one file decodes to `dest` itself, not to a directory that
    // holds it: `sca notes.txt` then `sca notes.txt.sca -f` round-trips.
    let flat = !m.is_dir;
    if flat && m.entries.len() != 1 {
        bail!(
            "archive holds {} entries but is not marked as a directory",
            m.entries.len()
        );
    }
    if !flat {
        if cfg!(windows)
            && let Some(e) = m
                .entries
                .iter()
                .find(|e| !windows_safe(&e.name.to_string()))
        {
            bail!("entry name {:?} cannot be created on Windows", e.name);
        }
        fs::create_dir_all(dest).with_context(|| format!("create {}", dest.display()))?;
    }

    // Directories first, then files, so parents always exist.
    for e in m.entries.iter().filter(|e| e.kind == KIND_DIR) {
        fs::create_dir_all(dest.join(e.name.to_path()?))
            .with_context(|| format!("create dir {}", e.name))?;
    }
    let mut raw = 0u64;

    for e in m.entries.iter().filter(|e| e.kind != KIND_DIR) {
        let path = if flat {
            dest.to_path_buf()
        } else {
            dest.join(e.name.to_path()?)
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        progress.detail(&e.name.to_string());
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
                        progress.add(c.len() as u64);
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
                make_symlink(&target, &path)?;
                raw += e.size;
                progress.add(e.size);
            }
            _ => bail!("unknown entry kind {}", e.kind),
        }

        if e.kind == KIND_FILE && hash8_of(hasher) != e.hash {
            bail!("checksum mismatch for {}", e.name);
        }
        // Not for symlinks: mode and time calls follow the link, and would
        // change whatever it points at, inside the output or not.
        if e.kind == KIND_FILE {
            apply_meta(&path, e);
        }
    }

    // Directory metadata last: writing children changes dir mtimes.
    if !flat {
        for e in m.entries.iter().rev().filter(|e| e.kind == KIND_DIR) {
            apply_meta(&dest.join(e.name.to_path()?), e);
        }
    }

    Ok(UnpackInfo {
        raw,
        elapsed: t0.elapsed(),
    })
}

/// Verify an in-memory image without writing anything.
pub fn verify(
    image: &[u8],
    base: Option<&Path>,
    verbose: bool,
    jobs: Option<usize>,
    progress: &Progress,
) -> Result<u64> {
    let (m, data) = split(image)?;
    verify_blobs(Blobs::Memory { data }, m, base, verbose, jobs, progress)
}

/// Verify an archive file, reading only its manifest and segments.
pub fn verify_file(
    path: &Path,
    base: Option<&Path>,
    verbose: bool,
    jobs: Option<usize>,
    progress: &Progress,
) -> Result<u64> {
    let (m, blobs) = open_image(path)?;
    verify_blobs(blobs, m, base, verbose, jobs, progress)
}

fn verify_blobs(
    blobs: Blobs<'_>,
    m: Manifest,
    base: Option<&Path>,
    verbose: bool,
    jobs: Option<usize>,
    progress: &Progress,
) -> Result<u64> {
    if m.base.is_some() {
        progress.phase("reading reference");
    }
    let base = open_base(&m, base, progress)?;
    let total: u64 = m
        .entries
        .iter()
        .filter(|e| e.kind == KIND_FILE)
        .map(|e| e.size)
        .sum();
    progress.phase_total("verifying", total);
    let mut cache = ChunkCache::new(blobs, &m, base, verbose, jobs)?;
    let mut raw = 0u64;
    for e in m.entries.iter().filter(|e| e.kind == KIND_FILE) {
        let mut hasher = blake3::Hasher::new();
        progress.detail(&e.name.to_string());
        for (a, b) in cache.batches(&e.chunks) {
            cache.prepare(&e.chunks[a..b])?;
            for &id in &e.chunks[a..b] {
                let c = cache.get(id)?;
                hasher.update(c);
                raw += c.len() as u64;
                progress.add(c.len() as u64);
            }
        }
        if hash8_of(hasher) != e.hash {
            bail!("checksum mismatch for {}", e.name);
        }
    }
    Ok(raw)
}

/// Find the files this archive needs in the reference and check each one.
/// The rest of the reference does not matter.
fn open_base(
    m: &Manifest,
    given: Option<&Path>,
    progress: &Progress,
) -> Result<Option<BaseReader>> {
    let Some(base) = &m.base else {
        return Ok(None);
    };
    let Some(root) = given else {
        bail!(
            "this archive is a delta against \"{}\"; pass --delta <reference>",
            base.name
        );
    };
    let single = fs::metadata(root)
        .with_context(|| format!("cannot read reference {}", root.display()))?
        .is_file();
    if single && base.files.len() > 1 {
        bail!(
            "the reference was a directory, {} is a file",
            root.display()
        );
    }
    let mut files = Vec::with_capacity(base.files.len());
    for f in &base.files {
        progress.detail(&f.name.to_string());
        let path = if single {
            root.to_path_buf()
        } else {
            root.join(f.name.to_path()?)
        };
        let mut hasher = blake3::Hasher::new();
        let size = stream_chunks(&path, &mut hasher, |_, bytes| {
            progress.add(bytes.len() as u64);
            Ok(())
        })
        .with_context(|| format!("this archive needs {}", path.display()))?;
        if (size, hash16(&hasher)) != (f.size, f.hash) {
            bail!("{} changed since this archive was made", path.display());
        }
        files.push(path);
    }
    Ok(Some(BaseReader {
        files,
        handles: Mutex::new(Vec::new()),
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

/// Where the compressed segment bytes live: already in memory (`unpack` on a
/// slice, tests), or in the archive file, read on demand (`unpack_file`).
enum Blobs<'a> {
    Memory {
        data: &'a [u8],
    },
    File {
        file: File,
        path: PathBuf,
        start: u64,
        len: u64,
    },
}

impl Blobs<'_> {
    fn len(&self) -> u64 {
        match self {
            Blobs::Memory { data } => data.len() as u64,
            Blobs::File { len, .. } => *len,
        }
    }

    fn read(&self, off: u64, len: usize) -> Result<Vec<u8>> {
        let end = off.checked_add(len as u64).context("segment overflow")?;
        if end > self.len() {
            bail!("segment points outside the data region");
        }
        match self {
            Blobs::Memory { data } => Ok(data[off as usize..end as usize].to_vec()),
            Blobs::File {
                file, path, start, ..
            } => read_at(file, path, start + off, len),
        }
    }
}

/// Read the manifest without touching the data region. `file_len` bounds the
/// allocation, so a tiny file cannot claim a huge manifest.
fn read_header_parts(f: &File, file_len: u64) -> Result<(Manifest, u64)> {
    let mut start = Vec::new();
    f.take(container::PREFIX as u64).read_to_end(&mut start)?;
    let len = container::header_len(&start)?;
    if len as u64 > file_len {
        bail!("truncated header");
    }
    f.take((len as u64).saturating_sub(start.len() as u64))
        .read_to_end(&mut start)
        .context("truncated header")?;
    let (m, data_start) = container::decode_header(&start)?;
    Ok((m, data_start as u64))
}

/// Read only the manifest of an archive file (`--list`).
pub fn manifest(path: &Path) -> Result<Manifest> {
    let f = File::open(path).with_context(|| format!("read {}", path.display()))?;
    let file_len = f.metadata()?.len();
    Ok(read_header_parts(&f, file_len)?.0)
}

/// Open an archive file and locate its data region.
fn open_image(path: &Path) -> Result<(Manifest, Blobs<'static>)> {
    let file = File::open(path).with_context(|| format!("read {}", path.display()))?;
    let file_len = file.metadata()?.len();
    let (m, data_start) = read_header_parts(&file, file_len)?;
    let len = m.data_len;
    let end = data_start
        .checked_add(len)
        .context("data length overflow")?;
    if end > file_len {
        bail!("truncated data region");
    }
    Ok((
        m,
        Blobs::File {
            file,
            path: path.to_path_buf(),
            start: data_start,
            len,
        },
    ))
}

/// Can this entry name be created on Windows without leaving the output
/// directory? There `\` also separates parts and `:` names a drive or a
/// stream, so both are refused (on Unix they are ordinary characters).
fn windows_safe(name: &str) -> bool {
    !name.contains(['\\', ':'])
}

/// Create the symlink an entry describes.
#[cfg(unix)]
fn make_symlink(target: &[u8], path: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(target), path)
        .with_context(|| format!("symlink {}", path.display()))
}

/// Create the symlink an entry describes. Windows only allows this in
/// Developer Mode or as administrator; elsewhere the link is reported and
/// skipped, so one link does not make a whole archive impossible to unpack.
#[cfg(windows)]
fn make_symlink(target: &[u8], path: &Path) -> Result<()> {
    use std::os::windows::fs::{symlink_dir, symlink_file};
    let target = PathBuf::from(String::from_utf8_lossy(target).replace('/', "\\"));
    let to_dir = path.parent().is_some_and(|p| p.join(&target).is_dir());
    let made = if to_dir {
        symlink_dir(&target, path)
    } else {
        symlink_file(&target, path)
    };
    if let Err(e) = made {
        eprintln!(
            "warning: symlink {} was skipped ({e}); Windows needs Developer Mode or administrator rights to create links",
            path.display()
        );
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn make_symlink(_target: &[u8], path: &Path) -> Result<()> {
    bail!("symlink {}: not supported on this platform", path.display())
}

fn apply_meta(path: &Path, e: &Entry) {
    // Mode 0 means "packed where there are no mode bits" (a real Unix mode
    // always carries the file type): keep what the OS gave the new file.
    #[cfg(unix)]
    if e.perm != 0 {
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
    /// Handles opened on first use and shared afterwards. `pread` needs no
    /// cursor, so parallel delta chunks read one file at once. Opening all
    /// files up front would also blow the descriptor limit on big trees.
    handles: Mutex<Vec<Option<Arc<File>>>>,
}

impl BaseReader {
    fn read(&self, file: u32, off: u64, len: usize) -> Result<Vec<u8>> {
        let p = self
            .files
            .get(file as usize)
            .with_context(|| format!("reference file {file} out of range"))?;
        let handle = {
            let mut handles = self.handles.lock().unwrap();
            let idx = file as usize;
            if handles.len() <= idx {
                handles.resize_with(idx + 1, || None);
            }
            match &handles[idx] {
                Some(f) => Arc::clone(f),
                None => {
                    let f =
                        Arc::new(File::open(p).with_context(|| format!("open {}", p.display()))?);
                    handles[idx] = Some(Arc::clone(&f));
                    f
                }
            }
        };
        read_at(&handle, p, off, len)
    }
}

/// Decode one segment back to its original bytes: run the engine, then undo
/// the field transform if the segment was transposed.
fn decode_segment(blobs: &Blobs<'_>, s: &Segment, sid: usize) -> Result<Vec<u8>> {
    let comp = blobs.read(s.offset, s.comp_len as usize)?;
    let engine =
        Engine::from_id(s.engine).with_context(|| format!("unknown engine id {}", s.engine))?;
    let stored = s.stored_len as usize;
    // A stored segment *is* its bytes; cloning them would double peak memory
    // on archives of media, which are mostly stored.
    let raw = if engine == Engine::Store {
        comp
    } else {
        engine.decompress(&comp, stored)?
    };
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
    blobs: Blobs<'a>,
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
        blobs: Blobs<'a>,
        manifest: &'a Manifest,
        base: Option<BaseReader>,
        verbose: bool,
        jobs: Option<usize>,
    ) -> Result<Self> {
        // Do not preload a gibibyte on a machine that cannot spare it; the
        // batched path decodes the same archive with a bounded footprint.
        let cap = available_memory()
            .map(|m| m / 2)
            .unwrap_or(PRELOAD_CAP)
            .min(PRELOAD_CAP);
        Self::new_with_cap(blobs, manifest, base, verbose, jobs, cap)
    }

    fn new_with_cap(
        blobs: Blobs<'a>,
        manifest: &'a Manifest,
        base: Option<BaseReader>,
        verbose: bool,
        jobs: Option<usize>,
        cap: u64,
    ) -> Result<Self> {
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        // A zpaq decoder needs the tables its encoder had. As in packing, the
        // workers together may take half of the memory that is free.
        let zpaq = manifest
            .segments
            .iter()
            .filter(|s| s.engine == Engine::Zpaq as u8);
        let by_mem = zpaq.map(|s| s.orig_len as u64).max().map_or(cores, |len| {
            let budget = available_memory().map_or(4 << 30, |m| m / 2);
            (budget / (len + ZPAQ_MEM)).max(1) as usize
        });
        let threads = jobs.unwrap_or(cores.min(by_mem)).clamp(1, cores);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .context("cannot start worker pool")?;

        let mut preloaded = None;
        let total: u64 = manifest.segments.iter().map(|s| s.orig_len as u64).sum();
        if total <= cap {
            let t0 = Instant::now();
            let decoded: Result<Vec<Vec<u8>>> = pool.install(|| {
                manifest
                    .segments
                    .par_iter()
                    .enumerate()
                    .map(|(sid, s)| decode_segment(&blobs, s, sid))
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
            blobs,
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
                (matches!(c.kind, CHUNK_IN_SEGMENT | CHUNK_DELTA)
                    && !self.cache.contains_key(&(nchunks + c.segment)))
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
        let decoded: Result<Vec<(u32, Vec<u8>)>> = self.pool.install(|| {
            sids.par_iter()
                .map(|&sid| {
                    let s = &self.manifest.segments[sid as usize];
                    decode_segment(&self.blobs, s, sid as usize).map(|v| (sid, v))
                })
                .collect()
        });
        for (sid, data) in decoded? {
            self.bytes += data.len();
            self.cache.insert(nchunks + sid, data);
        }
        Ok(())
    }

    /// Split chunk ids into runs whose *segments* fit one prepare batch, so a
    /// file larger than the cache is decoded and written in pieces and the
    /// decoded set stays under `CHUNK_CACHE_CAP` (plus one segment).
    fn batches(&self, ids: &[u32]) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        let mut start = 0;
        let mut bytes = 0usize;
        let mut segs: Vec<u32> = Vec::new();
        for (i, &id) in ids.iter().enumerate() {
            let c = &self.manifest.chunks[id as usize];
            let seg = match c.kind {
                CHUNK_IN_SEGMENT | CHUNK_DELTA => Some(c.segment),
                _ => None,
            };
            let mut add = seg
                .filter(|s| !segs.contains(s))
                .map(|s| self.manifest.segments[s as usize].orig_len as usize)
                .unwrap_or(0);
            if i > start && bytes + add > CHUNK_CACHE_CAP {
                out.push((start, i));
                start = i;
                bytes = 0;
                segs.clear();
                add = seg
                    .map(|s| self.manifest.segments[s as usize].orig_len as usize)
                    .unwrap_or(0);
            }
            if let Some(s) = seg
                && !segs.contains(&s)
            {
                segs.push(s);
            }
            bytes += add;
        }
        if start < ids.len() {
            out.push((start, ids.len()));
        }
        out
    }

    /// Cache decoded bytes under a chunk id, evicting everything if the cache
    /// would grow past its cap.
    fn remember(&mut self, id: u32, bytes: Vec<u8>) {
        if self.bytes + bytes.len() > CHUNK_CACHE_CAP {
            self.cache.clear();
            self.bytes = 0;
        }
        self.bytes += bytes.len();
        self.cache.insert(id, bytes);
    }

    /// A chunk's stored bytes: its slice of the decoded segment, whether the
    /// archive was preloaded or the segment has to be decoded now.
    fn stored(&mut self, sid: u32, start: usize, len: usize) -> Result<Vec<u8>> {
        let key = self.manifest.chunks.len() as u32 + sid;
        if let Some(pre) = &self.preloaded {
            let seg = pre
                .get(sid as usize)
                .with_context(|| format!("segment {sid} out of range"))?;
            let end = start.checked_add(len).context("chunk overflow")?;
            if end > seg.len() {
                bail!("chunk points outside segment {sid}");
            }
            return Ok(seg[start..end].to_vec());
        }
        // Segments are cached under a key past the chunk id space: check that
        // key, not the chunk id, or every chunk would decode its segment again.
        if !self.cache.contains_key(&key) {
            let s = self
                .manifest
                .segments
                .get(sid as usize)
                .with_context(|| format!("segment {sid} out of range"))?;
            let outp = decode_segment(&self.blobs, s, sid as usize)?;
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
            bail!("chunk points outside segment {sid}");
        }
        Ok(seg[start..end].to_vec())
    }

    fn get(&mut self, id: u32) -> Result<&[u8]> {
        let c = self
            .manifest
            .chunks
            .get(id as usize)
            .with_context(|| format!("chunk {id} out of range"))?;
        let (kind, sid, start, slice, len, bfile, boff, blen) = (
            c.kind,
            c.segment,
            c.in_seg as usize,
            c.slice_len as usize,
            c.orig_len as usize,
            c.base_file,
            c.base_off,
            c.base_len as usize,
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
            self.remember(id, out);
            return Ok(self.cache.get(&id).unwrap());
        }

        if kind == CHUNK_DELTA {
            if self.cache.contains_key(&id) {
                return Ok(self.cache.get(&id).unwrap());
            }
            let stream = self.stored(sid, start, slice)?;
            let reader = self
                .base
                .as_ref()
                .context("chunk needs a reference that was not opened")?;
            let region = reader.read(bfile, boff, blen)?;
            if region.len() != blen {
                bail!("reference region for chunk {id} has the wrong length");
            }
            let out = delta::apply(&stream, &region, len)
                .with_context(|| format!("delta chunk {id} cannot be rebuilt"))?;
            self.remember(id, out);
            return Ok(self.cache.get(&id).unwrap());
        }

        if let Some(pre) = &self.preloaded {
            let seg = pre
                .get(sid as usize)
                .with_context(|| format!("segment {sid} out of range"))?;
            let end = start.checked_add(slice).context("chunk overflow")?;
            if end > seg.len() {
                bail!("chunk {id} points outside its segment");
            }
            return Ok(&seg[start..end]);
        }

        let key = self.manifest.chunks.len() as u32 + sid;
        if !self.cache.contains_key(&key) {
            let s = self
                .manifest
                .segments
                .get(sid as usize)
                .with_context(|| format!("segment {sid} out of range"))?;
            let outp = decode_segment(&self.blobs, s, sid as usize)?;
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
        let end = start.checked_add(slice).context("chunk overflow")?;
        if end > seg.len() {
            bail!("chunk {id} points outside its segment");
        }
        Ok(&seg[start..end])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Spooling the compressed segments to disk must produce exactly the
    /// same archive the in-memory path produces, and leave no spool behind.
    #[test]
    fn spilled_pack_writes_the_same_bytes() {
        let dir = std::env::temp_dir().join(format!("sca-spill-unit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let src = dir.join("in");
        fs::create_dir_all(&src).unwrap();
        let mut text = Vec::new();
        for i in 0..120_000 {
            text.extend_from_slice(
                format!("row {i},value {},note {}\n", i % 977, i % 31).as_bytes(),
            );
        }
        fs::write(src.join("a.csv"), &text).unwrap();
        fs::write(
            src.join("b.bin"),
            (0..1u32 << 20)
                .map(|i| (i.wrapping_mul(2_654_435_761) >> 11) as u8)
                .collect::<Vec<u8>>(),
        )
        .unwrap();

        let opts = Options {
            jobs: Some(2),
            ..Default::default()
        };
        let (image, _) = pack(Input::One(&src), &opts).unwrap();

        let dest = dir.join("out.sca");
        let spilled = Options {
            spill_cap: 0,
            ..opts
        };
        let (len, _) = pack_file(Input::One(&src), &spilled, &dest).unwrap();
        assert_eq!(len as usize, image.len());
        assert_eq!(fs::read(&dest).unwrap(), image, "spilled image differs");
        assert!(
            !dir.join("out.blobs.tmp").exists(),
            "the spool must be removed"
        );

        let out = dir.join("restored");
        unpack_file(&dest, &out, None, false, Some(2), &Progress::off()).unwrap();
        assert_eq!(fs::read(out.join("a.csv")).unwrap(), text);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_tiny_file_cannot_claim_a_huge_manifest() {
        // The length is checked before allocating, so this 36-byte file must
        // fail without trying to reserve a gibibyte.
        let dir = std::env::temp_dir().join(format!("sca-bigclaim-unit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("fake.sca");
        let mut b = Vec::new();
        b.extend_from_slice(container::MAGIC);
        b.extend_from_slice(&[container::VERSION, 1, 0, 0]);
        b.extend_from_slice(&(1u32 << 20).to_le_bytes());
        b.extend_from_slice(&0u64.to_le_bytes());
        b.extend_from_slice(&(1u32 << 30).to_le_bytes());
        fs::write(&p, &b).unwrap();
        assert!(manifest(&p).is_err());
        assert!(verify_file(&p, None, false, None, &Progress::off()).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_truncated_archive_file_is_rejected() {
        let dir = std::env::temp_dir().join(format!("sca-trunc-unit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("in");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.txt"), "hello\n".repeat(100_000)).unwrap();

        let opts = Options {
            jobs: Some(1),
            ..Default::default()
        };
        let dest = dir.join("out.sca");
        pack_file(Input::One(&src), &opts, &dest).unwrap();
        let full = fs::read(&dest).unwrap();
        fs::write(&dest, &full[..full.len() / 2]).unwrap();
        assert!(verify_file(&dest, None, false, Some(1), &Progress::off()).is_err());
        assert!(
            unpack_file(
                &dest,
                &dir.join("restored"),
                None,
                false,
                Some(1),
                &Progress::off()
            )
            .is_err()
        );
        let _ = fs::remove_dir_all(&dir);
    }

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
        let (image, _) = pack(Input::One(&src), &opts).unwrap();
        let (m, data) = split(&image).unwrap();
        let mut cache =
            ChunkCache::new_with_cap(Blobs::Memory { data }, &m, None, false, Some(1), 0).unwrap();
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

    #[test]
    fn windows_refuses_names_with_its_own_separators() {
        for bad in ["a\\..\\x", "C:x", "a/b:stream"] {
            assert!(!windows_safe(bad), "{bad:?}");
        }
        assert!(windows_safe("a/b c/d.txt"));
    }

    #[test]
    fn segments_follow_classes_and_the_cap() {
        // (id, bytes, class, file): a class change starts a segment.
        let run = [
            (0, 6, 0, 0),
            (1, 6, 0, 1),
            (2, 4, 1, 2),
            (3, 4, 1, 2),
            (4, 4, 0, 3),
        ];
        assert_eq!(split_run(&run, 12), vec![vec![0, 1], vec![2, 3], vec![4]]);
        // A full segment is cut where its last file began, not inside it...
        let run = [(0, 5, 0, 0), (1, 4, 0, 1), (2, 4, 0, 1), (3, 4, 0, 2)];
        assert_eq!(split_run(&run, 12), vec![vec![0], vec![1, 2, 3]]);
        // ...unless that one file is larger than a segment.
        let run = [(0, 6, 0, 0), (1, 6, 0, 0), (2, 6, 0, 0)];
        assert_eq!(split_run(&run, 12), vec![vec![0, 1], vec![2]]);
        assert!(split_run(&[], 12).is_empty());
    }

    #[test]
    fn histograms_tell_kinds_of_data_apart() {
        let text = hist_of(
            "the quick brown fox jumps over the lazy dog\n"
                .repeat(4000)
                .as_bytes(),
        );
        let more = hist_of(
            "a lazy dog jumps over the quick brown fox\n"
                .repeat(3000)
                .as_bytes(),
        );
        let binary: Vec<u8> = (0..200_000u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 24) as u8)
            .collect();
        assert!(similar(&text, &more));
        assert!(!similar(&text, &hist_of(&binary)));
    }

    #[test]
    fn far_apart_repeats_keep_a_run_whole() {
        let noise = |seed: u64, n: usize| -> Vec<u8> {
            let mut x = seed;
            (0..n)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x as u8
                })
                .collect()
        };
        let a = noise(1, 3 << 20);
        // The same bytes twice: only a long window sees the second copy.
        let twice = [a.clone(), a.clone()].concat();
        assert!(long_range_pays(&twice, &[a.len(), a.len()]));
        let apart = [a.clone(), noise(2, 3 << 20)].concat();
        assert!(!long_range_pays(&apart, &[a.len(), a.len()]));
    }
}
