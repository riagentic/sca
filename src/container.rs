//! The container: a header, a compact list of what is inside, the data, a note.
//!
//! docs/FORMAT.md is the specification. Numbers are LEB128 varints, so a small
//! archive costs tens of bytes, not hundreds, and what can be derived (sizes,
//! offsets) is not stored.

use anyhow::{Context, Result, bail};
use std::ffi::OsStr;
use std::fmt;
use std::path::PathBuf;

pub const MAGIC: &[u8; 4] = b"SCA1";
/// The format version. A change that older decoders would misread gets a new
/// one, and an archive is written under the oldest version that can hold it.
pub const VERSION: u8 = 1;

/// The archive unpacks to a directory, not to a single file.
const FLAG_DIR: u8 = 1;
/// Some content lives in a reference.
const FLAG_BASE: u8 = 2;
/// The list is a zstd frame.
const FLAG_PACKED: u8 = 4;

pub const KIND_FILE: u8 = 0;
pub const KIND_DIR: u8 = 1;
pub const KIND_SYMLINK: u8 = 2;

pub const CHUNK_IN_SEGMENT: u8 = 0;
pub const CHUNK_IN_BASE: u8 = 1;
pub const CHUNK_DELTA: u8 = 2;

/// The largest segment, and so the largest chunk, any encoder writes. A
/// decoder refuses bigger claims: every length it allocates or decodes is
/// bounded by this, whatever a hostile list says.
pub const MAX_SEGMENT: u32 = 256 << 20;
/// The largest list a decoder unpacks.
const MAX_LIST: u64 = 1 << 30;
/// No header is longer before its list.
pub const PREFIX: usize = 6 + 3 * 10;
const HASH: usize = 16;

/// The path of an entry inside the archive: parts joined by `/`, as the bytes
/// the file system uses. Usually UTF-8, but Unix does not promise it. Printing
/// replaces what is not.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Name(Vec<u8>);

impl Name {
    /// Refuses a name that cannot be kept exactly (broken UTF-16 on Windows).
    pub fn from_os(name: &OsStr) -> Result<Self> {
        #[cfg(unix)]
        let bytes = Some(std::os::unix::ffi::OsStrExt::as_bytes(name));
        #[cfg(not(unix))]
        let bytes = name.to_str().map(str::as_bytes);
        let bytes = bytes.with_context(|| format!("name {name:?} cannot be stored"))?;
        Ok(Name(bytes.to_vec()))
    }

    /// The path this name stands for on this system.
    pub fn to_path(&self) -> Result<PathBuf> {
        #[cfg(unix)]
        let path = Some(<OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(&self.0));
        #[cfg(not(unix))]
        let path = std::str::from_utf8(&self.0).ok();
        path.map(PathBuf::from)
            .with_context(|| format!("name {self:?} cannot be used on this system"))
    }

    pub fn join(&self, child: &Name) -> Name {
        Name([&self.0, &b"/"[..], &child.0].concat())
    }

    /// This name relative to `dir`, when it is in there.
    pub fn below(&self, dir: &Name) -> Option<Name> {
        let rest = self.0.strip_prefix(&dir.0[..])?.strip_prefix(b"/")?;
        Some(Name(rest.to_vec()))
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl From<&str> for Name {
    fn from(s: &str) -> Self {
        Name(s.as_bytes().to_vec())
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&String::from_utf8_lossy(&self.0))
    }
}

impl fmt::Debug for Name {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "\"{}\"", self.0.escape_ascii())
    }
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: Name,
    pub kind: u8,
    /// Unix permission bits; 0 when the system that packed it has none.
    pub perm: u32,
    /// Seconds since 1970.
    pub mtime: i64,
    /// Bytes of content: the sum of its chunks.
    pub size: u64,
    pub hash: [u8; 8],
    pub chunks: Vec<u32>,
}

/// Dedupe unit. A slice of a segment, a slice of the reference, or a delta
/// stream (also stored in a segment) against a region of the reference.
#[derive(Clone, Debug)]
pub struct Chunk {
    /// Bytes of the file this chunk expands to.
    pub orig_len: u32,
    /// Bytes the chunk occupies in its segment: the chunk itself, or its delta
    /// stream. Equal to `orig_len` for a plain chunk.
    pub slice_len: u32,
    pub kind: u8,
    pub segment: u32,
    pub in_seg: u32,
    pub base_file: u32,
    /// Start and length of the reference region a delta is written against.
    pub base_off: u64,
    pub base_len: u32,
}

/// Compression unit. One engine, one blob.
#[derive(Clone, Debug)]
pub struct Segment {
    /// Bytes of the segment once decoded (chunks are sliced from this).
    pub orig_len: u32,
    /// Bytes handed to the engine: equal to `orig_len` unless a transform
    /// changed the representation.
    pub stored_len: u32,
    pub comp_len: u32,
    pub engine: u8,
    /// 0 = raw, 1 = field-transposed (see `fields.rs`).
    pub transform: u8,
    pub offset: u64,
}

/// A file of the reference that this archive needs.
#[derive(Clone, Debug, PartialEq)]
pub struct BaseFile {
    pub name: Name,
    pub size: u64,
    pub hash: [u8; HASH],
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Base {
    /// What the reference was called, for messages.
    pub name: String,
    pub files: Vec<BaseFile>,
}

#[derive(Clone, Debug)]
pub struct Manifest {
    pub is_dir: bool,
    pub data_len: u64,
    pub base: Option<Base>,
    pub entries: Vec<Entry>,
    pub chunks: Vec<Chunk>,
    pub segments: Vec<Segment>,
}

struct W(Vec<u8>);

impl W {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn num(&mut self, mut v: u64) {
        while v > 127 {
            self.0.push(v as u8 | 128);
            v >>= 7;
        }
        self.0.push(v as u8);
    }
    /// The step from `from` to `to`, small in either direction.
    fn step(&mut self, from: i64, to: i64) {
        let d = to.wrapping_sub(from);
        self.num((d << 1 ^ d >> 63) as u64);
    }
    fn bytes(&mut self, v: &[u8]) {
        self.0.extend_from_slice(v);
    }
    fn str(&mut self, s: &[u8]) {
        self.num(s.len() as u64);
        self.bytes(s);
    }
}

struct R<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> R<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.p.checked_add(n).context("length overflow")?;
        let s = self.b.get(self.p..end).context("truncated file")?;
        self.p = end;
        Ok(s)
    }
    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self.take(N)?.try_into().unwrap())
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn num(&mut self) -> Result<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let b = self.u8()?;
            let bits = (b & 127) as u64;
            if bits << shift >> shift != bits {
                bail!("number too large");
            }
            v |= bits << shift;
            if b < 128 {
                return Ok(v);
            }
        }
        bail!("number too long")
    }
    fn u32(&mut self) -> Result<u32> {
        u32::try_from(self.num()?).context("number too large")
    }
    fn step(&mut self, from: i64) -> Result<i64> {
        let v = self.num()?;
        Ok(from.wrapping_add((v >> 1) as i64 ^ -((v & 1) as i64)))
    }
    /// A step that has to land on a u32.
    fn step32(&mut self, from: i64) -> Result<u32> {
        u32::try_from(self.step(from)?).context("number out of range")
    }
    fn str(&mut self) -> Result<&'a [u8]> {
        let n = self.num()?;
        if n > 1 << 20 {
            bail!("absurd name length");
        }
        self.take(n as usize)
    }
    /// `n` items. Each takes at least a byte, so the list bounds the count.
    fn list<T>(&mut self, mut item: impl FnMut(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let n = self.num()?;
        if n > (self.b.len() - self.p) as u64 {
            bail!("absurd count");
        }
        (0..n).map(|_| item(self)).collect()
    }
}

/// Where a chunk is expected: right behind the one before it.
#[derive(Default)]
struct Spot {
    segment: u32,
    end: u32,
}

impl Spot {
    fn start(&self, segment: u32) -> i64 {
        if segment == self.segment {
            self.end as i64
        } else {
            0
        }
    }
    fn advance(&mut self, c: &Chunk) {
        *self = Spot {
            segment: c.segment,
            end: c.in_seg.saturating_add(c.slice_len),
        };
    }
}

fn encode_list(m: &Manifest) -> Vec<u8> {
    let mut w = W(Vec::new());
    if let Some(base) = &m.base {
        w.str(base.name.as_bytes());
        w.num(base.files.len() as u64);
        for f in &base.files {
            w.str(f.name.as_bytes());
            w.num(f.size);
            w.bytes(&f.hash);
        }
    }
    w.num(m.entries.len() as u64);
    let (mut mtime, mut next) = (0, 0);
    for e in &m.entries {
        w.str(e.name.as_bytes());
        w.u8(e.kind);
        w.num(e.perm as u64);
        w.step(mtime, e.mtime);
        mtime = e.mtime;
        if e.kind != KIND_DIR {
            w.bytes(&e.hash);
            w.num(e.chunks.len() as u64);
            for &c in &e.chunks {
                w.step(next, c as i64);
                next = c as i64 + 1;
            }
        }
    }
    w.num(m.chunks.len() as u64);
    let mut spot = Spot::default();
    for c in &m.chunks {
        w.num(c.orig_len as u64);
        w.u8(c.kind);
        if c.kind != CHUNK_IN_BASE {
            w.step(spot.segment as i64, c.segment as i64);
            w.step(spot.start(c.segment), c.in_seg as i64);
            spot.advance(c);
        }
        if c.kind == CHUNK_DELTA {
            w.num(c.slice_len as u64);
            w.num(c.base_len as u64);
        }
        if c.kind != CHUNK_IN_SEGMENT {
            w.num(c.base_file as u64);
            w.num(c.base_off);
        }
    }
    w.num(m.segments.len() as u64);
    for s in &m.segments {
        w.num(s.orig_len as u64);
        w.num(s.comp_len as u64);
        w.u8(s.engine);
        w.u8(s.transform);
        if s.transform != 0 {
            w.num(s.stored_len as u64);
        }
    }
    w.0
}

fn decode_list(raw: &[u8], has_base: bool) -> Result<Manifest> {
    let mut r = R { b: raw, p: 0 };
    let base = if has_base {
        let name = String::from_utf8_lossy(r.str()?).into_owned();
        let files = r.list(|r| {
            Ok(BaseFile {
                name: Name(r.str()?.to_vec()),
                size: r.num()?,
                hash: r.array()?,
            })
        })?;
        Some(Base { name, files })
    } else {
        None
    };
    let (mut mtime, mut next) = (0, 0);
    let mut entries = r.list(|r| {
        let name = Name(r.str()?.to_vec());
        let kind = r.u8()?;
        let perm = r.u32()?;
        mtime = r.step(mtime)?;
        let (hash, chunks) = match kind {
            KIND_DIR => ([0; 8], Vec::new()),
            KIND_FILE | KIND_SYMLINK => (
                r.array()?,
                r.list(|r| {
                    let id = r.step32(next)?;
                    next = id as i64 + 1;
                    Ok(id)
                })?,
            ),
            other => bail!("unknown entry kind {other}"),
        };
        Ok(Entry {
            name,
            kind,
            perm,
            mtime,
            size: 0,
            hash,
            chunks,
        })
    })?;
    let mut spot = Spot::default();
    let chunks = r.list(|r| {
        let orig_len = r.u32()?;
        let kind = r.u8()?;
        let mut c = Chunk {
            orig_len,
            slice_len: if kind == CHUNK_IN_BASE { 0 } else { orig_len },
            kind,
            segment: 0,
            in_seg: 0,
            base_file: 0,
            base_off: 0,
            base_len: 0,
        };
        if kind > CHUNK_DELTA {
            bail!("unknown chunk kind {kind}");
        }
        if kind != CHUNK_IN_BASE {
            c.segment = r.step32(spot.segment as i64)?;
            c.in_seg = r.step32(spot.start(c.segment))?;
        }
        if kind == CHUNK_DELTA {
            c.slice_len = r.u32()?;
            c.base_len = r.u32()?;
        }
        if kind != CHUNK_IN_BASE {
            spot.advance(&c);
        }
        if kind != CHUNK_IN_SEGMENT {
            c.base_file = r.u32()?;
            c.base_off = r.num()?;
        }
        Ok(c)
    })?;
    let mut offset = 0u64;
    let segments = r.list(|r| {
        let (orig_len, comp_len) = (r.u32()?, r.u32()?);
        let (engine, transform) = (r.u8()?, r.u8()?);
        let stored_len = if transform == 0 { orig_len } else { r.u32()? };
        let s = Segment {
            orig_len,
            stored_len,
            comp_len,
            engine,
            transform,
            offset,
        };
        offset += comp_len as u64;
        Ok(s)
    })?;
    if r.p != raw.len() {
        bail!("bytes left over after the list");
    }
    for e in &mut entries {
        for &id in &e.chunks {
            let c = chunks.get(id as usize);
            let c = c.with_context(|| format!("entry {} points at a missing chunk", e.name))?;
            e.size += c.orig_len as u64;
        }
    }
    Ok(Manifest {
        is_dir: false,
        data_len: offset,
        base,
        entries,
        chunks,
        segments,
    })
}

/// Everything before the data. The list is packed when that makes it smaller;
/// also returns whether it was.
pub fn encode_header(m: &Manifest) -> (Vec<u8>, bool) {
    let raw = encode_list(m);
    let zstd = zstd::bulk::compress(&raw, 19).unwrap_or_default();
    // A packed list also records its unpacked length.
    let packed = !zstd.is_empty() && zstd.len() + 3 < raw.len();
    let flag = |on, bit| if on { bit } else { 0 };
    let mut w = W(MAGIC.to_vec());
    w.u8(VERSION);
    w.u8(flag(m.is_dir, FLAG_DIR) | flag(m.base.is_some(), FLAG_BASE) | flag(packed, FLAG_PACKED));
    w.num(m.data_len);
    if packed {
        w.num(zstd.len() as u64);
    }
    w.num(raw.len() as u64);
    w.bytes(if packed { &zstd } else { &raw });
    let hash = blake3::hash(&w.0);
    w.bytes(&hash.as_bytes()[..HASH]);
    (w.0, packed)
}

/// The part before the list.
struct Prefix {
    flags: u8,
    data_len: u64,
    stored: u64,
    raw: u64,
    /// Where the list starts.
    at: usize,
}

fn decode_prefix(bytes: &[u8]) -> Result<Prefix> {
    let mut r = R { b: bytes, p: 0 };
    if r.take(4).ok() != Some(MAGIC) {
        bail!("not an sca archive");
    }
    let version = r.u8()?;
    let flags = r.u8()?;
    if version != VERSION || flags > 7 {
        bail!("made by a newer sca (format {version}); update sca to open it");
    }
    let data_len = r.num()?;
    let stored = r.num()?;
    let raw = if flags & FLAG_PACKED != 0 {
        r.num()?
    } else {
        stored
    };
    if stored > MAX_LIST || raw > MAX_LIST {
        bail!("absurd list length");
    }
    Ok(Prefix {
        flags,
        data_len,
        stored,
        raw,
        at: r.p,
    })
}

/// Length of the whole header, judged from its first bytes (`PREFIX` are
/// always enough).
pub fn header_len(start: &[u8]) -> Result<usize> {
    let p = decode_prefix(start)?;
    Ok(p.at + p.stored as usize + HASH)
}

/// Bytes the list takes in a header.
pub fn list_len(header: &[u8]) -> Result<usize> {
    Ok(decode_prefix(header)?.stored as usize)
}

/// Parse the header; returns the manifest and the byte offset of the data region.
pub fn decode_header(bytes: &[u8]) -> Result<(Manifest, usize)> {
    let p = decode_prefix(bytes)?;
    let mut r = R { b: bytes, p: p.at };
    let list = r.take(p.stored as usize)?;
    let end = r.p;
    let hash = r.take(HASH)?;
    // A fuzzer cannot guess the hash, and would never get past it.
    if !cfg!(fuzzing) && hash != &blake3::hash(&bytes[..end]).as_bytes()[..HASH] {
        bail!("header checksum mismatch (corrupt or truncated)");
    }
    let unpacked;
    let raw = if p.flags & FLAG_PACKED != 0 {
        unpacked = zstd::bulk::decompress(list, p.raw as usize).context("list: corrupt")?;
        if unpacked.len() as u64 != p.raw {
            bail!("list: wrong length");
        }
        &unpacked[..]
    } else {
        list
    };
    let mut m = decode_list(raw, p.flags & FLAG_BASE != 0)?;
    m.is_dir = p.flags & FLAG_DIR != 0;
    if m.data_len != p.data_len {
        bail!("the segments do not add up to the data");
    }
    validate(&m)?;
    Ok((m, r.p))
}

/// An entry name is a relative path of plain parts joined by `/`: nothing
/// empty, no `.` or `..`, no NUL. Anything else could land outside the
/// output directory.
pub fn safe_name(name: &[u8]) -> bool {
    !name.contains(&0)
        && name
            .split(|&b| b == b'/')
            .all(|part| !matches!(part, b"" | b"." | b".."))
}

fn validate(m: &Manifest) -> Result<()> {
    for f in m.base.iter().flat_map(|b| &b.files) {
        if !safe_name(f.name.as_bytes()) {
            bail!("reference name {:?} is not a safe relative path", f.name);
        }
    }
    let links: std::collections::HashSet<&[u8]> = m
        .entries
        .iter()
        .filter(|e| e.kind == KIND_SYMLINK)
        .map(|e| e.name.as_bytes())
        .collect();
    for e in &m.entries {
        if !safe_name(e.name.as_bytes()) {
            bail!("entry name {:?} is not a safe relative path", e.name);
        }
        // Writing through a symlink the archive itself created would leave
        // the output directory.
        if !links.is_empty()
            && (0..e.name.as_bytes().len())
                .filter(|&i| e.name.as_bytes()[i] == b'/')
                .any(|i| links.contains(&e.name.as_bytes()[..i]))
        {
            bail!("entry {:?} sits below a symlink", e.name);
        }
    }
    for (i, s) in m.segments.iter().enumerate() {
        if s.orig_len == 0 || s.stored_len == 0 {
            bail!("segment {i} has zero length");
        }
        if s.orig_len > MAX_SEGMENT || s.stored_len > MAX_SEGMENT {
            bail!("segment {i} is larger than any encoder writes");
        }
        if s.transform == 0 && s.stored_len != s.orig_len {
            bail!("segment {i} changes length without a transform");
        }
        if s.transform > 1 {
            bail!("segment {i} uses an unknown transform");
        }
    }
    for (i, c) in m.chunks.iter().enumerate() {
        if c.orig_len == 0 {
            bail!("chunk {i} has zero length");
        }
        if c.orig_len > MAX_SEGMENT || c.base_len > MAX_SEGMENT {
            bail!("chunk {i} is larger than any encoder writes");
        }
        if c.kind != CHUNK_IN_SEGMENT {
            let files = m.base.as_ref().map_or(&[][..], |b| &b.files);
            let file = files
                .get(c.base_file as usize)
                .with_context(|| format!("chunk {i} points at a missing reference file"))?;
            let len = if c.kind == CHUNK_DELTA {
                c.base_len
            } else {
                c.orig_len
            };
            if c.base_off
                .checked_add(len as u64)
                .is_none_or(|end| end > file.size)
            {
                bail!("chunk {i} points outside its reference file");
            }
            if c.kind == CHUNK_IN_BASE {
                continue;
            }
            if c.slice_len == 0 || c.base_len == 0 {
                bail!("chunk {i} is an empty delta");
            }
        }
        let s = m
            .segments
            .get(c.segment as usize)
            .with_context(|| format!("chunk {i} points at a missing segment"))?;
        let end = c
            .in_seg
            .checked_add(c.slice_len)
            .context("chunk overflow")?;
        if end > s.orig_len {
            bail!("chunk {i} points outside its segment");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_manifest() -> Manifest {
        Manifest {
            is_dir: false,
            data_len: 10,
            base: None,
            entries: vec![Entry {
                name: "a.txt".into(),
                kind: KIND_FILE,
                perm: 0o644,
                mtime: 1234,
                size: 10,
                hash: [7u8; 8],
                chunks: vec![0, 0],
            }],
            chunks: vec![Chunk {
                orig_len: 10,
                slice_len: 10,
                kind: CHUNK_IN_SEGMENT,
                segment: 0,
                in_seg: 0,
                base_file: 0,
                base_off: 0,
                base_len: 0,
            }],
            segments: vec![Segment {
                orig_len: 10,
                stored_len: 10,
                comp_len: 10,
                engine: 0,
                transform: 0,
                offset: 0,
            }],
        }
    }

    #[test]
    fn roundtrip() {
        let m = sample_manifest();
        let h = encode_header(&m).0;
        let (m2, off) = decode_header(&h).unwrap();
        assert_eq!(off, h.len());
        assert_eq!(m2.entries[0].name, "a.txt".into());
        assert_eq!(m2.entries[0].chunks, vec![0, 0]);
        assert_eq!(m2.data_len, 10);
    }

    fn reference() -> Base {
        Base {
            name: "ref".into(),
            files: vec![BaseFile {
                name: "dir/old".into(),
                size: 5000,
                hash: [3; 16],
            }],
        }
    }

    #[test]
    fn reference_chunks_roundtrip() {
        let mut m = sample_manifest();
        m.base = Some(reference());
        let copy = Chunk {
            slice_len: 0,
            kind: CHUNK_IN_BASE,
            base_off: 99,
            ..m.chunks[0].clone()
        };
        let delta = Chunk {
            orig_len: 4096,
            slice_len: 4,
            in_seg: 10,
            kind: CHUNK_DELTA,
            base_off: 3,
            base_len: 4997,
            ..m.chunks[0].clone()
        };
        m.chunks.extend([copy, delta]);
        m.segments[0].orig_len = 14;
        m.segments[0].stored_len = 14;
        let (m2, _) = decode_header(&encode_header(&m).0).unwrap();
        assert_eq!(m2.base, m.base);
        assert_eq!(format!("{:?}", m2.chunks), format!("{:?}", m.chunks));
        // One byte further is outside the reference file.
        m.chunks[2].base_off += 1;
        assert!(decode_header(&encode_header(&m).0).is_err());
    }

    #[test]
    fn a_big_list_roundtrips_packed() {
        let mut m = sample_manifest();
        m.is_dir = true;
        for i in 0..2000u32 {
            m.segments.push(Segment {
                orig_len: 100 + i,
                stored_len: if i % 3 == 0 { 100 + i } else { 900 },
                comp_len: 50 + i % 7,
                engine: 2,
                transform: (i % 3 != 0) as u8,
                offset: m.data_len,
            });
            m.data_len += (50 + i % 7) as u64;
            // Out of order on purpose.
            m.chunks.push(Chunk {
                orig_len: 10,
                slice_len: 10,
                segment: 2000 - i,
                in_seg: i % 80,
                ..m.chunks[0].clone()
            });
            m.entries.push(Entry {
                name: format!("d/{i}").as_str().into(),
                mtime: if i % 2 == 0 {
                    i64::MIN
                } else {
                    i64::MAX - i as i64
                },
                perm: i,
                chunks: vec![i, i / 2, i + 1],
                size: 30,
                ..m.entries[0].clone()
            });
        }
        m.entries[0].size = 20;
        let (h, packed) = encode_header(&m);
        assert!(packed);
        assert_eq!(header_len(&h[..PREFIX]).unwrap(), h.len());
        let (m2, _) = decode_header(&h).unwrap();
        assert_eq!(format!("{m2:?}"), format!("{m:?}"));
    }

    #[test]
    fn other_versions_and_unknown_flags_are_named() {
        let edit = |at: usize, v: u8| {
            let mut h = encode_header(&sample_manifest()).0;
            h[at] = v;
            decode_header(&h).unwrap_err().to_string()
        };
        assert!(edit(4, 2).contains("newer sca"));
        assert!(edit(5, 8).contains("newer sca"));
    }

    #[test]
    fn a_small_header_is_small() {
        let (h, _) = encode_header(&sample_manifest());
        assert!(h.len() < 60, "{} bytes", h.len());
    }

    #[test]
    fn delta_chunk_without_base_is_rejected() {
        let mut m = sample_manifest();
        m.chunks[0].kind = CHUNK_DELTA;
        m.chunks[0].slice_len = 10;
        m.chunks[0].base_len = 10;
        let h = encode_header(&m).0;
        assert!(decode_header(&h).is_err());
    }

    #[test]
    fn corruption_is_caught() {
        let m = sample_manifest();
        let mut h = encode_header(&m).0;
        let last = h.len() - 1;
        h[last] ^= 0xff;
        assert!(decode_header(&h).is_err());
    }

    #[test]
    fn bad_magic() {
        assert!(decode_header(b"XXXX\0\0\0\0").is_err());
    }

    #[test]
    fn chunk_outside_segment_is_rejected() {
        let mut m = sample_manifest();
        m.chunks[0].in_seg = 5;
        let h = encode_header(&m).0;
        assert!(decode_header(&h).is_err());
    }

    #[test]
    fn base_chunk_without_base_is_rejected() {
        let mut m = sample_manifest();
        m.chunks[0].kind = CHUNK_IN_BASE;
        let h = encode_header(&m).0;
        assert!(decode_header(&h).is_err());
    }

    fn rejected(edit: impl FnOnce(&mut Manifest)) -> bool {
        let mut m = sample_manifest();
        edit(&mut m);
        decode_header(&encode_header(&m).0).is_err()
    }

    #[test]
    fn names_that_leave_the_output_are_rejected() {
        for bad in [
            "../x",
            "a/../../x",
            "/etc/x",
            "a//b",
            "a/./b",
            "",
            "a/",
            "a\0b",
        ] {
            assert!(rejected(|m| m.entries[0].name = bad.into()), "{bad:?}");
        }
        for good in ["a", "a/b.txt", "..a/b..", "a b/c\\d"] {
            assert!(!rejected(|m| m.entries[0].name = good.into()), "{good:?}");
        }
    }

    #[test]
    fn entry_below_a_symlink_is_rejected() {
        let link = |name: &str| Entry {
            name: name.into(),
            kind: KIND_SYMLINK,
            perm: 0,
            mtime: 0,
            size: 0,
            hash: [0u8; 8],
            chunks: vec![],
        };
        assert!(rejected(|m| {
            m.entries[0].name = "out/evil.txt".into();
            m.entries.push(link("out"));
        }));
        // A sibling that merely shares the prefix is fine.
        assert!(!rejected(|m| {
            m.entries[0].name = "outer/ok.txt".into();
            m.entries.push(link("out"));
        }));
    }

    #[test]
    fn oversized_length_claims_are_rejected() {
        assert!(rejected(|m| {
            m.segments[0].orig_len = MAX_SEGMENT + 1;
            m.segments[0].stored_len = MAX_SEGMENT + 1;
        }));
        assert!(rejected(|m| m.chunks[0].orig_len = MAX_SEGMENT + 1));
    }
}
