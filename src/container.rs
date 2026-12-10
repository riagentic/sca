//! The container: a self-describing, versioned, per-chunk recipe.
//!
//! ```text
//! "SCA1" | u8 version | u8 mode | u8 flags | u8 reserved
//! u32 avg_chunk
//! u64 data_len
//! u32 n_entries | u32 n_chunks | u32 n_segments
//! entries  : name, kind, perm, mtime, size, hash[32], chunk ids
//! chunks   : orig_len, segment, in_seg
//! segments : orig_len, comp_len, engine, offset
//! hash[32] : blake3 of every byte above
//! data     : compressed segments, back to back, at their offsets
//! ```
//!
//! A chunk is a dedupe unit (content-defined). A segment is a compression
//! unit (a run of new chunks). Splitting those two roles is what lets a file
//! keep long-range matches while still deduping against other files.

use anyhow::{Context, Result, bail};

pub const MAGIC: &[u8; 4] = b"SCA1";
pub const VERSION: u8 = 1;

pub const KIND_FILE: u8 = 0;
pub const KIND_DIR: u8 = 1;
pub const KIND_SYMLINK: u8 = 2;

pub const FLAG_ROOT_IS_DIR: u8 = 1;

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub kind: u8,
    pub perm: u32,
    pub mtime: i64,
    pub size: u64,
    pub hash: [u8; 32],
    pub chunks: Vec<u32>,
}

/// Dedupe unit. Points into a segment.
#[derive(Clone, Debug)]
pub struct Chunk {
    pub orig_len: u32,
    pub segment: u32,
    pub in_seg: u32,
}

/// Compression unit. One engine, one blob.
#[derive(Clone, Debug)]
pub struct Segment {
    pub orig_len: u32,
    pub comp_len: u32,
    pub engine: u8,
    pub offset: u64,
}

#[derive(Clone, Debug)]
pub struct Manifest {
    pub mode: u8,
    pub flags: u8,
    pub avg_chunk: u32,
    pub data_len: u64,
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
        let end = self.p.checked_add(n).context("sca: length overflow")?;
        if end > self.b.len() {
            bail!("sca: truncated file");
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
            bail!("sca: absurd name length");
        }
        String::from_utf8(self.take(n)?.to_vec()).context("sca: name is not utf-8")
    }
}

/// Serialise the header (manifest + integrity hash). The data region follows.
pub fn encode_header(m: &Manifest) -> Vec<u8> {
    let mut w = W::new();
    w.bytes(MAGIC);
    w.u8(VERSION);
    w.u8(m.mode);
    w.u8(m.flags);
    w.u8(0);
    w.u32(m.avg_chunk);
    w.u64(m.data_len);
    w.u32(m.entries.len() as u32);
    w.u32(m.chunks.len() as u32);
    w.u32(m.segments.len() as u32);
    for e in &m.entries {
        w.str(&e.name);
        w.u8(e.kind);
        w.u32(e.perm);
        w.i64(e.mtime);
        w.u64(e.size);
        w.bytes(&e.hash);
        w.u32(e.chunks.len() as u32);
        for &c in &e.chunks {
            w.u32(c);
        }
    }
    for c in &m.chunks {
        w.u32(c.orig_len);
        w.u32(c.segment);
        w.u32(c.in_seg);
    }
    for s in &m.segments {
        w.u32(s.orig_len);
        w.u32(s.comp_len);
        w.u8(s.engine);
        w.u64(s.offset);
    }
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
        bail!("sca: unsupported version {ver} (this build reads {VERSION})");
    }
    let mode = r.u8()?;
    let flags = r.u8()?;
    let _reserved = r.u8()?;
    let avg_chunk = r.u32()?;
    let data_len = r.u64()?;
    let n_entries = r.u32()? as usize;
    let n_chunks = r.u32()? as usize;
    let n_segments = r.u32()? as usize;
    if n_entries > 50_000_000 || n_chunks > 200_000_000 || n_segments > 50_000_000 {
        bail!("sca: absurd manifest");
    }

    let mut entries = Vec::with_capacity(n_entries);
    for _ in 0..n_entries {
        let name = r.str()?;
        let kind = r.u8()?;
        let perm = r.u32()?;
        let mtime = r.i64()?;
        let size = r.u64()?;
        let mut hash = [0u8; 32];
        hash.copy_from_slice(r.take(32)?);
        let n = r.u32()? as usize;
        if n > 100_000_000 {
            bail!("sca: absurd entry");
        }
        let mut chunks = Vec::with_capacity(n);
        for _ in 0..n {
            chunks.push(r.u32()?);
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

    let mut chunks = Vec::with_capacity(n_chunks);
    for _ in 0..n_chunks {
        chunks.push(Chunk {
            orig_len: r.u32()?,
            segment: r.u32()?,
            in_seg: r.u32()?,
        });
    }

    let mut segments = Vec::with_capacity(n_segments);
    for _ in 0..n_segments {
        segments.push(Segment {
            orig_len: r.u32()?,
            comp_len: r.u32()?,
            engine: r.u8()?,
            offset: r.u64()?,
        });
    }

    let body_end = r.p;
    let stored = r.take(32)?;
    let actual = blake3::hash(&bytes[..body_end]);
    if stored != actual.as_bytes() {
        bail!("sca: header checksum mismatch (corrupt or truncated)");
    }
    let data_start = r.p;

    let m = Manifest {
        mode,
        flags,
        avg_chunk,
        data_len,
        entries,
        chunks,
        segments,
    };
    validate(&m)?;
    Ok((m, data_start))
}

fn validate(m: &Manifest) -> Result<()> {
    for (i, s) in m.segments.iter().enumerate() {
        if s.orig_len == 0 {
            bail!("sca: segment {i} has zero length");
        }
        let end = s
            .offset
            .checked_add(s.comp_len as u64)
            .context("sca: segment offset overflow")?;
        if end > m.data_len {
            bail!("sca: segment {i} points outside the data region");
        }
    }
    for (i, c) in m.chunks.iter().enumerate() {
        let s = m
            .segments
            .get(c.segment as usize)
            .with_context(|| format!("sca: chunk {i} points at a missing segment"))?;
        let end = c
            .in_seg
            .checked_add(c.orig_len)
            .context("sca: chunk overflow")?;
        if end > s.orig_len {
            bail!("sca: chunk {i} points outside its segment");
        }
    }
    for e in &m.entries {
        for &id in &e.chunks {
            if id as usize >= m.chunks.len() {
                bail!("sca: entry {} points at a missing chunk", e.name);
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
            entries: vec![Entry {
                name: "a.txt".into(),
                kind: KIND_FILE,
                perm: 0o644,
                mtime: 1234,
                size: 10,
                hash: [7u8; 32],
                chunks: vec![0, 0],
            }],
            chunks: vec![Chunk {
                orig_len: 10,
                segment: 0,
                in_seg: 0,
            }],
            segments: vec![Segment {
                orig_len: 10,
                comp_len: 10,
                engine: 0,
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
}
