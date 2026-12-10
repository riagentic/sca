//! Pack and unpack.
//!
//! Pass 1 walks, chunks (content-defined) and hashes — no file data is kept.
//! Pass 2 groups runs of *new* chunks into segments, reads them back, compresses
//! each segment with the measured winner, and assembles the archive.
//!
//! Two sizes, two jobs: the chunk is the dedupe unit (~1 MiB), the segment is
//! the compression unit (up to 16 MiB, so long-range matches survive).

use crate::chunk;
use crate::container::{self, Chunk, Entry, KIND_DIR, KIND_FILE, KIND_SYMLINK, Manifest, Segment};
use crate::engines::Engine;
use crate::policy::{Chooser, Mode};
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

#[derive(Debug, Default)]
pub struct PackInfo {
    pub raw: u64,
    pub unique_bytes: u64,
    pub chunks: usize,
    pub segments: usize,
    pub engines: Vec<(String, usize)>,
}

#[derive(Debug, Default)]
pub struct UnpackInfo {
    pub raw: u64,
    pub elapsed: Duration,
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

#[derive(Default)]
struct Builder {
    sources: Vec<Source>,
    seen: HashMap<[u8; 32], u32>,
}

impl Builder {
    fn add(&mut self, path: &Path, off: u64, bytes: &[u8]) -> u32 {
        self.insert(
            Source {
                path: Some(path.to_path_buf()),
                off,
                len: bytes.len() as u32,
                inline: None,
            },
            bytes,
        )
    }

    fn add_inline(&mut self, bytes: &[u8]) -> u32 {
        self.insert(
            Source {
                path: None,
                off: 0,
                len: bytes.len() as u32,
                inline: Some(bytes.to_vec()),
            },
            bytes,
        )
    }

    fn insert(&mut self, src: Source, bytes: &[u8]) -> u32 {
        let hash = *blake3::hash(bytes).as_bytes();
        if let Some(&id) = self.seen.get(&hash) {
            return id;
        }
        let id = self.sources.len() as u32;
        self.sources.push(src);
        self.seen.insert(hash, id);
        id
    }
}

fn read_range(path: &Path, off: u64, len: usize) -> Result<Vec<u8>> {
    let mut f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    f.seek(SeekFrom::Start(off))?;
    let mut v = vec![0u8; len];
    f.read_exact(&mut v)?;
    Ok(v)
}

/// Chunk a file, streaming, and return (chunk ids, content hash, size).
fn chunk_file(path: &Path, b: &mut Builder) -> Result<(Vec<u32>, [u8; 32], u64)> {
    let mut reader = BufReader::with_capacity(READ_BLOCK, File::open(path)?);
    let mut hasher = blake3::Hasher::new();
    let mut buf: Vec<u8> = Vec::with_capacity(READ_BLOCK + chunk::MAX);
    let mut block = vec![0u8; READ_BLOCK];
    let mut base: u64 = 0;
    let mut ids = Vec::new();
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
                let id = b.add(path, base + start as u64, &buf[start..end]);
                ids.push(id);
                start = end;
            }
            buf.drain(..start);
            base += start as u64;
        }
        if eof {
            break;
        }
    }

    Ok((ids, *hasher.finalize().as_bytes(), total))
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
                hash: *blake3::hash(bytes).as_bytes(),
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
                hash: [0u8; 32],
                chunks: Vec::new(),
            });
            raw += walk(&path, &rel, b, entries)?;
        } else {
            let (ids, hash, size) = chunk_file(&path, b)?;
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

/// Build a complete `.sca` image in memory.
pub fn pack(input: &Path, mode: Mode) -> Result<(Vec<u8>, PackInfo)> {
    let md =
        fs::symlink_metadata(input).with_context(|| format!("cannot read {}", input.display()))?;
    let root_is_dir = md.is_dir();

    let mut b = Builder::default();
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
            hash: *blake3::hash(bytes).as_bytes(),
            chunks: vec![id],
        });
        raw = bytes.len() as u64;
    } else {
        let (ids, hash, size) = chunk_file(input, &mut b)?;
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

    // Group runs of new chunks into segments (the compression unit). Runs may
    // cross file boundaries: a segment is just a blob, each chunk knows its
    // offset inside it.
    let n = b.sources.len();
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
            if seg_of[id as usize] != u32::MAX {
                // A duplicate: it already lives in an earlier segment. Skip it
                // and keep the run going, so one repeat does not fragment a
                // large segment into pieces.
                i += 1;
                continue;
            }
            let len = b.sources[id as usize].len;
            if !ids.is_empty() && total + len > MAX_SEGMENT {
                break;
            }
            // Claim it now: the same id may appear again later in this run.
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
    let mut chooser = Chooser::new(mode);
    let mut samples = Vec::new();
    for i in spread(tasks.len(), CALIBRATION_SAMPLES) {
        let mut all = Vec::new();
        for &id in &tasks[i] {
            if let Ok(v) = b.sources[id as usize].bytes() {
                all.extend_from_slice(&v);
            }
        }
        samples.push(crate::policy::sample(&all));
    }
    chooser.calibrate(&samples);

    // Compress segments in parallel, with a bounded pool: each task may hold
    // a segment plus its compressed form.
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(4);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()
        .context("sca: cannot start worker pool")?;
    let results: Vec<Result<(u8, Vec<u8>)>> = pool.install(|| {
        tasks
            .par_iter()
            .map(|ids| {
                let mut data = Vec::new();
                for &id in ids {
                    data.extend_from_slice(&b.sources[id as usize].bytes()?);
                }
                let (engine, out) = chooser.compress(&data);
                Ok((engine as u8, out))
            })
            .collect()
    });

    if std::env::var_os("SCA_DEBUG").is_some() {
        let tb: u64 = tasks
            .iter()
            .map(|t| {
                t.iter()
                    .map(|&id| b.sources[id as usize].len as u64)
                    .sum::<u64>()
            })
            .sum();
        eprintln!(
            "dbg: sources={} unique_bytes={} tasks={} task_bytes={}",
            n,
            b.sources.iter().map(|s| s.len as u64).sum::<u64>(),
            tasks.len(),
            tb
        );
    }
    let mut segments = Vec::with_capacity(tasks.len());
    let mut blobs: Vec<Vec<u8>> = Vec::with_capacity(tasks.len());
    let mut offset = 0u64;
    let mut hist: HashMap<&'static str, usize> = HashMap::new();
    for (r, ids) in results.into_iter().zip(&tasks) {
        let (engine, out) = r?;
        let orig: u32 = ids.iter().map(|&id| b.sources[id as usize].len).sum();
        *hist
            .entry(Engine::from_id(engine).unwrap().name())
            .or_default() += 1;
        segments.push(Segment {
            orig_len: orig,
            comp_len: out.len() as u32,
            engine,
            offset,
        });
        offset += out.len() as u64;
        blobs.push(out);
    }

    let chunks: Vec<Chunk> = (0..n)
        .map(|id| Chunk {
            orig_len: b.sources[id].len,
            segment: seg_of[id],
            in_seg: in_seg[id],
        })
        .collect();

    let manifest = Manifest {
        mode: mode as u8,
        flags: if root_is_dir {
            container::FLAG_ROOT_IS_DIR
        } else {
            0
        },
        avg_chunk: (chunk::MIN + chunk::MAX) as u32 / 2,
        data_len: offset,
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
        unique_bytes: b.sources.iter().map(|s| s.len as u64).sum(),
        chunks: n,
        segments: tasks.len(),
        engines,
    };
    Ok((image, info))
}

/// Decode an image and write it to `dest`.
pub fn unpack(image: &[u8], dest: &Path) -> Result<UnpackInfo> {
    let t0 = Instant::now();
    let (m, data) = split(image)?;

    fs::create_dir_all(dest).with_context(|| format!("create {}", dest.display()))?;

    // Directories first, then files, so parents always exist.
    for e in m.entries.iter().filter(|e| e.kind == KIND_DIR) {
        fs::create_dir_all(dest.join(&e.name)).with_context(|| format!("create dir {}", e.name))?;
    }

    let mut cache = ChunkCache::new(data, &m.segments, &m.chunks);
    let mut raw = 0u64;

    for e in m.entries.iter().filter(|e| e.kind != KIND_DIR) {
        let path = dest.join(&e.name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut hasher = blake3::Hasher::new();

        match e.kind {
            KIND_FILE => {
                if path.exists() {
                    bail!("sca: {} already exists", path.display());
                }
                let f =
                    File::create(&path).with_context(|| format!("create {}", path.display()))?;
                let mut w = std::io::BufWriter::with_capacity(1 << 20, f);
                for &id in &e.chunks {
                    let c = cache.get(id)?;
                    hasher.update(c);
                    w.write_all(c)?;
                    raw += c.len() as u64;
                }
                w.flush()?;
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
                bail!("sca: symlinks are only supported on unix in this build");
                raw += e.size;
            }
            _ => bail!("sca: unknown entry kind {}", e.kind),
        }

        if e.kind == KIND_FILE && hasher.finalize().as_bytes() != &e.hash {
            bail!("sca: checksum mismatch for {}", e.name);
        }
        apply_meta(&path, e);
    }

    // Directory metadata last: writing children changes dir mtimes.
    for e in m.entries.iter().rev().filter(|e| e.kind == KIND_DIR) {
        apply_meta(&dest.join(&e.name), e);
    }

    Ok(UnpackInfo {
        raw,
        elapsed: t0.elapsed(),
    })
}

/// Verify an image without writing anything.
pub fn verify(image: &[u8]) -> Result<u64> {
    let (m, data) = split(image)?;
    let mut cache = ChunkCache::new(data, &m.segments, &m.chunks);
    let mut raw = 0u64;
    for e in m.entries.iter().filter(|e| e.kind == KIND_FILE) {
        let mut hasher = blake3::Hasher::new();
        for &id in &e.chunks {
            let c = cache.get(id)?;
            hasher.update(c);
            raw += c.len() as u64;
        }
        if hasher.finalize().as_bytes() != &e.hash {
            bail!("sca: checksum mismatch for {}", e.name);
        }
    }
    Ok(raw)
}

fn split(image: &[u8]) -> Result<(Manifest, &[u8])> {
    let (m, data_start) = container::decode_header(image)?;
    let data_end = data_start
        .checked_add(m.data_len as usize)
        .context("sca: data length overflow")?;
    if data_end > image.len() {
        bail!("sca: truncated data region");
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

struct ChunkCache<'a> {
    data: &'a [u8],
    segments: &'a [Segment],
    chunks: &'a [Chunk],
    cache: HashMap<u32, Vec<u8>>,
    bytes: usize,
}

impl<'a> ChunkCache<'a> {
    fn new(data: &'a [u8], segments: &'a [Segment], chunks: &'a [Chunk]) -> Self {
        Self {
            data,
            segments,
            chunks,
            cache: HashMap::new(),
            bytes: 0,
        }
    }

    fn get(&mut self, id: u32) -> Result<&[u8]> {
        let c = self
            .chunks
            .get(id as usize)
            .with_context(|| format!("sca: chunk {id} out of range"))?;
        let (sid, start, len) = (c.segment, c.in_seg as usize, c.orig_len as usize);

        if !self.cache.contains_key(&sid) {
            let s = self
                .segments
                .get(sid as usize)
                .with_context(|| format!("sca: segment {sid} out of range"))?;
            let (off, clen, olen, eng) = (
                s.offset as usize,
                s.comp_len as usize,
                s.orig_len as usize,
                s.engine,
            );
            let end = off.checked_add(clen).context("sca: segment overflow")?;
            if end > self.data.len() {
                bail!("sca: segment {sid} points outside the data region");
            }
            let engine =
                Engine::from_id(eng).with_context(|| format!("sca: unknown engine id {eng}"))?;
            let out = engine.decompress(&self.data[off..end], olen)?;
            if out.len() != olen {
                bail!("sca: segment {sid} decoded to the wrong length");
            }
            if self.bytes + out.len() > (512 << 20) {
                self.cache.clear();
                self.bytes = 0;
            }
            self.bytes += out.len();
            self.cache.insert(sid, out);
        }

        let seg = self.cache.get(&sid).unwrap();
        let end = start.checked_add(len).context("sca: chunk overflow")?;
        if end > seg.len() {
            bail!("sca: chunk {id} points outside its segment");
        }
        Ok(&seg[start..end])
    }
}
