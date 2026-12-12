//! The container: a self-describing, versioned, per-chunk recipe.
//!
//! ```text
//! "SCA1" | u8 version=2 | u8 mode | u8 flags | u8 reserved
//! u32 avg_chunk | u64 data_len
//! u32 n_entries | u32 n_chunks | u32 n_segments
//! [base]  str name + [32] blake3 of the reference      (flags & 2)
//! [dict]  u32 len + bytes                              (flags & 4)
//! entries | chunks | segments
//! [32] blake3 of everything above
//! data
//! ```
//!
//! A chunk is a dedupe unit. It lives either inside a segment (compressed
//! here), in a reference file whole (delta mode), or as a delta stream stored
//! in a segment and applied to a region of the reference. A segment is a
//! compression unit.

use anyhow::{Context, Result, bail};

pub const MAGIC: &[u8; 4] = b"SCA1";
pub const VERSION: u8 = 5;

pub const KIND_FILE: u8 = 0;
pub const KIND_DIR: u8 = 1;
pub const KIND_SYMLINK: u8 = 2;

pub const FLAG_ROOT_IS_DIR: u8 = 1;
pub const FLAG_HAS_BASE: u8 = 2;
pub const FLAG_HAS_DICT: u8 = 4;

pub const CHUNK_IN_SEGMENT: u8 = 0;
pub const CHUNK_IN_BASE: u8 = 1;
pub const CHUNK_DELTA: u8 = 2;

/// The largest segment, and so the largest chunk, any encoder writes. A
/// decoder refuses bigger claims: every length it allocates or decodes is
/// bounded by this, whatever a hostile manifest says.
pub const MAX_SEGMENT: u32 = 256 << 20;

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub kind: u8,
    pub perm: u32,
    pub mtime: i64,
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

#[derive(Clone, Debug)]
pub struct Manifest {
    pub mode: u8,
    pub flags: u8,
    pub avg_chunk: u32,
    pub data_len: u64,
    pub base: Option<(String, [u8; 32])>,
    pub dict: Option<Vec<u8>>,
    pub entries: Vec<Entry>,
    pub chunks: Vec<Chunk>,
    pub segments: Vec<Segment>,
}

struct W(Vec<u8>);

impl W {
    fn new() -> Self {
        W(Vec::new())
    }
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn i64(&mut self, v: i64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn bytes(&mut self, v: &[u8]) {
        self.0.extend_from_slice(v);
    }
    fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.bytes(s.as_bytes());
    }
}

struct R<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> R<'a> {
    fn new(b: &'a [u8]) -> Self {
        R { b, p: 0 }
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.p.checked_add(n).context("length overflow")?;
        if end > self.b.len() {
            bail!("truncated file");
        }
        let s = &self.b[self.p..end];
        self.p = end;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn i64(&mut self) -> Result<i64> {
        Ok(i64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn str(&mut self) -> Result<String> {
        let n = self.u32()? as usize;
        if n > 1 << 20 {
            bail!("absurd name length");
        }
        String::from_utf8(self.take(n)?.to_vec()).context("name is not utf-8")
    }
    fn hash(&mut self) -> Result<[u8; 32]> {
        let mut h = [0u8; 32];
        h.copy_from_slice(self.take(32)?);
        Ok(h)
    }
    fn hash8(&mut self) -> Result<[u8; 8]> {
        let mut h = [0u8; 8];
        h.copy_from_slice(self.take(8)?);
        Ok(h)
    }
}

/// Serialise the header (manifest + integrity hash). The data region follows.
///
/// The manifest is zstd-compressed: with thousands of small files it can be
/// larger than the payload otherwise.
pub fn encode_header(m: &Manifest) -> Vec<u8> {
    let mut b = W::new();
    if let Some((name, hash)) = &m.base {
        b.str(name);
        b.bytes(hash);
    } else {
        b.str("");
    }
    if let Some(dict) = &m.dict {
        b.u32(dict.len() as u32);
        b.bytes(dict);
    } else {
        b.u32(0);
    }
    b.u32(m.entries.len() as u32);
    for e in &m.entries {
        b.str(&e.name);
        b.u8(e.kind);
        b.u32(e.perm);
        b.i64(e.mtime);
        b.u64(e.size);
        b.bytes(&e.hash);
        b.u32(e.chunks.len() as u32);
        for &c in &e.chunks {
            b.u32(c);
        }
    }
    b.u32(m.chunks.len() as u32);
    for c in &m.chunks {
        b.u32(c.orig_len);
        b.u8(c.kind);
        match c.kind {
            CHUNK_IN_BASE => {
                b.u32(c.base_file);
                b.u64(c.base_off);
            }
            CHUNK_DELTA => {
                b.u32(c.segment);
                b.u32(c.in_seg);
                b.u32(c.slice_len);
                b.u32(c.base_file);
                b.u64(c.base_off);
                b.u32(c.base_len);
            }
            _ => {
                b.u32(c.segment);
                b.u32(c.in_seg);
            }
        }
    }
    b.u32(m.segments.len() as u32);
    for s in &m.segments {
        b.u32(s.orig_len);
        b.u32(s.stored_len);
        b.u32(s.comp_len);
        b.u8(s.engine);
        b.u8(s.transform);
        b.u64(s.offset);
    }

    let raw = b.0;
    let comp = zstd::bulk::compress(&raw, 9).unwrap_or_else(|_| raw.clone());
    let comp = if comp.len() < raw.len() {
        comp
    } else {
        raw.clone()
    };

    let mut w = W::new();
    w.bytes(MAGIC);
    w.u8(VERSION);
    w.u8(m.mode);
    w.u8(m.flags);
    w.u8(0);
    w.u32(m.avg_chunk);
    w.u64(m.data_len);
    w.u32(comp.len() as u32);
    w.u32(raw.len() as u32);
    w.bytes(&comp);
    let hash = *blake3::hash(&w.0).as_bytes();
    w.bytes(&hash);
    w.0
}

/// Parse the header; returns the manifest and the byte offset of the data region.
pub fn decode_header(bytes: &[u8]) -> Result<(Manifest, usize)> {
    let mut r = R::new(bytes);
    if r.take(4)? != MAGIC {
        bail!("not an sca file (bad magic)");
    }
    let ver = r.u8()?;
    if ver != VERSION {
        // Compatibility promise: archives written by sca 0.8.0 (the first
        // tagged release) and later stay decodable by any future sca.
        // Versions 1-4 only ever existed in untagged pre-0.8 development;
        // nothing in the wild holds them, so they are rejected, not emulated.
        bail!("unsupported version {ver} (this build reads {VERSION})");
    }
    let mode = r.u8()?;
    let flags = r.u8()?;
    let _reserved = r.u8()?;
    let avg_chunk = r.u32()?;
    let data_len = r.u64()?;
    let comp_len = r.u32()? as usize;
    let raw_len = r.u32()? as usize;
    if comp_len > (1 << 30) || raw_len > (1 << 30) {
        bail!("absurd manifest");
    }
    let comp = r.take(comp_len)?;

    let body_end = r.p;
    let stored = r.take(32)?;
    let actual = blake3::hash(&bytes[..body_end]);
    if stored != actual.as_bytes() {
        bail!("header checksum mismatch (corrupt or truncated)");
    }
    let data_start = r.p;

    let raw = if comp_len == raw_len {
        comp.to_vec()
    } else {
        zstd::bulk::decompress(comp, raw_len).context("manifest: corrupt")?
    };
    if raw.len() != raw_len {
        bail!("manifest: wrong decompressed length");
    }

    let mut m = R::new(&raw);
    let base_name = m.str()?;
    let base = if flags & FLAG_HAS_BASE != 0 {
        Some((base_name, m.hash()?))
    } else {
        None
    };

    let dlen = m.u32()? as usize;
    if dlen > (1 << 24) {
        bail!("absurd dictionary");
    }
    let dict = if dlen == 0 {
        None
    } else {
        Some(m.take(dlen)?.to_vec())
    };

    let n_entries = m.u32()? as usize;
    if n_entries > 50_000_000 {
        bail!("absurd manifest counts");
    }

    let mut entries = Vec::with_capacity(n_entries.min(1 << 20));
    for _ in 0..n_entries {
        let name = m.str()?;
        let kind = m.u8()?;
        let perm = m.u32()?;
        let mtime = m.i64()?;
        let size = m.u64()?;
        let hash = m.hash8()?;
        let n = m.u32()? as usize;
        if n > 100_000_000 {
            bail!("absurd entry");
        }
        let mut chunks = Vec::with_capacity(n.min(1 << 20));
        for _ in 0..n {
            chunks.push(m.u32()?);
        }
        entries.push(Entry {
            name,
            kind,
            perm,
            mtime,
            size,
            hash,
            chunks,
        });
    }

    let n_chunks = m.u32()? as usize;
    if n_chunks > 200_000_000 {
        bail!("absurd manifest counts");
    }
    let mut chunks = Vec::with_capacity(n_chunks.min(1 << 20));
    for _ in 0..n_chunks {
        let orig_len = m.u32()?;
        let kind = m.u8()?;
        let mut c = Chunk {
            orig_len,
            slice_len: orig_len,
            kind,
            segment: 0,
            in_seg: 0,
            base_file: 0,
            base_off: 0,
            base_len: 0,
        };
        match kind {
            CHUNK_IN_BASE => {
                c.base_file = m.u32()?;
                c.base_off = m.u64()?;
                c.slice_len = 0;
            }
            CHUNK_IN_SEGMENT => {
                c.segment = m.u32()?;
                c.in_seg = m.u32()?;
            }
            CHUNK_DELTA => {
                c.segment = m.u32()?;
                c.in_seg = m.u32()?;
                c.slice_len = m.u32()?;
                c.base_file = m.u32()?;
                c.base_off = m.u64()?;
                c.base_len = m.u32()?;
            }
            other => bail!("unknown chunk kind {other}"),
        }
        chunks.push(c);
    }

    let n_segments = m.u32()? as usize;
    if n_segments > 50_000_000 {
        bail!("absurd manifest counts");
    }
    let mut segments = Vec::with_capacity(n_segments.min(1 << 20));
    for _ in 0..n_segments {
        segments.push(Segment {
            orig_len: m.u32()?,
            stored_len: m.u32()?,
            comp_len: m.u32()?,
            engine: m.u8()?,
            transform: m.u8()?,
            offset: m.u64()?,
        });
    }

    let man = Manifest {
        mode,
        flags,
        avg_chunk,
        data_len,
        base,
        dict,
        entries,
        chunks,
        segments,
    };
    validate(&man)?;
    Ok((man, data_start))
}

/// An entry name is a relative path of plain parts joined by `/`: nothing
/// empty, no `.` or `..`, no NUL. Anything else could land outside the
/// output directory.
pub fn safe_name(name: &str) -> bool {
    !name.contains('\0')
        && name
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

fn validate(m: &Manifest) -> Result<()> {
    let links: std::collections::HashSet<&str> = m
        .entries
        .iter()
        .filter(|e| e.kind == KIND_SYMLINK)
        .map(|e| e.name.as_str())
        .collect();
    for e in &m.entries {
        if !safe_name(&e.name) {
            bail!("entry name {:?} is not a safe relative path", e.name);
        }
        // Writing through a symlink the archive itself created would leave
        // the output directory.
        if !links.is_empty()
            && e.name
                .match_indices('/')
                .any(|(i, _)| links.contains(&e.name[..i]))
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
        let end = s
            .offset
            .checked_add(s.comp_len as u64)
            .context("segment offset overflow")?;
        if end > m.data_len {
            bail!("segment {i} points outside the data region");
        }
    }
    for (i, c) in m.chunks.iter().enumerate() {
        if c.orig_len == 0 {
            bail!("chunk {i} has zero length");
        }
        if c.orig_len > MAX_SEGMENT || c.base_len > MAX_SEGMENT {
            bail!("chunk {i} is larger than any encoder writes");
        }
        if c.kind == CHUNK_IN_BASE {
            if m.base.is_none() {
                bail!("chunk {i} references a base, but the file has none");
            }
            continue;
        }
        if c.kind == CHUNK_DELTA {
            if m.base.is_none() {
                bail!("chunk {i} is a delta, but the file has no base");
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
    for e in &m.entries {
        for &id in &e.chunks {
            if id as usize >= m.chunks.len() {
                bail!("entry {} points at a missing chunk", e.name);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_manifest() -> Manifest {
        Manifest {
            mode: 1,
            flags: 0,
            avg_chunk: 1 << 20,
            data_len: 10,
            base: None,
            dict: None,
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
        let h = encode_header(&m);
        let (m2, off) = decode_header(&h).unwrap();
        assert_eq!(off, h.len());
        assert_eq!(m2.entries[0].name, "a.txt");
        assert_eq!(m2.entries[0].chunks, vec![0, 0]);
        assert_eq!(m2.data_len, 10);
    }

    #[test]
    fn delta_and_dict_roundtrip() {
        let mut m = sample_manifest();
        m.flags = FLAG_HAS_BASE | FLAG_HAS_DICT;
        m.base = Some(("ref".into(), [3u8; 32]));
        m.dict = Some(vec![1, 2, 3, 4]);
        m.chunks[0] = Chunk {
            orig_len: 10,
            slice_len: 0,
            kind: CHUNK_IN_BASE,
            segment: 0,
            in_seg: 0,
            base_file: 2,
            base_off: 99,
            base_len: 0,
        };
        let h = encode_header(&m);
        let (m2, _) = decode_header(&h).unwrap();
        assert_eq!(m2.base.unwrap().0, "ref");
        assert_eq!(m2.dict.unwrap(), vec![1, 2, 3, 4]);
        assert_eq!(m2.chunks[0].kind, CHUNK_IN_BASE);
        assert_eq!(m2.chunks[0].base_off, 99);
    }

    #[test]
    fn delta_chunk_roundtrip() {
        let mut m = sample_manifest();
        m.flags = FLAG_HAS_BASE;
        m.base = Some(("ref".into(), [3u8; 32]));
        m.chunks[0] = Chunk {
            orig_len: 4096,
            slice_len: 40,
            kind: CHUNK_DELTA,
            segment: 0,
            in_seg: 0,
            base_file: 1,
            base_off: 1 << 20,
            base_len: 8192,
        };
        // The segment now holds the delta stream, not 4096 bytes.
        m.data_len = 40;
        m.segments[0].orig_len = 40;
        m.segments[0].stored_len = 40;
        m.segments[0].comp_len = 40;
        let h = encode_header(&m);
        let (m2, _) = decode_header(&h).unwrap();
        let c = &m2.chunks[0];
        assert_eq!(c.kind, CHUNK_DELTA);
        assert_eq!(c.orig_len, 4096);
        assert_eq!(c.slice_len, 40);
        assert_eq!(c.base_off, 1 << 20);
        assert_eq!(c.base_len, 8192);
    }

    #[test]
    fn delta_chunk_without_base_is_rejected() {
        let mut m = sample_manifest();
        m.chunks[0].kind = CHUNK_DELTA;
        m.chunks[0].slice_len = 10;
        m.chunks[0].base_len = 10;
        let h = encode_header(&m);
        assert!(decode_header(&h).is_err());
    }

    #[test]
    fn corruption_is_caught() {
        let m = sample_manifest();
        let mut h = encode_header(&m);
        h[20] ^= 0xff;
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
        let h = encode_header(&m);
        assert!(decode_header(&h).is_err());
    }

    #[test]
    fn base_chunk_without_base_is_rejected() {
        let mut m = sample_manifest();
        m.chunks[0].kind = CHUNK_IN_BASE;
        let h = encode_header(&m);
        assert!(decode_header(&h).is_err());
    }

    fn rejected(edit: impl FnOnce(&mut Manifest)) -> bool {
        let mut m = sample_manifest();
        edit(&mut m);
        decode_header(&encode_header(&m)).is_err()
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
