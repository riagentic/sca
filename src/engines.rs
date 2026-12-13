//! Engine registry. Every codec is identified by a stable byte written into the
//! container, so a file made today decodes with any future `sca`.

use anyhow::{Context, Result};
use std::io::{Read, Write};

/// Every one is a public format. Ids are never reused.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Engine {
    Store = 0,
    Zstd = 1,
    Xz = 2,
    Brotli = 3,
    Zpaq = 4,
}

impl Engine {
    pub fn from_id(id: u8) -> Option<Self> {
        [Self::Store, Self::Zstd, Self::Xz, Self::Brotli, Self::Zpaq]
            .into_iter()
            .find(|&e| e as u8 == id)
    }

    pub fn name(self) -> &'static str {
        match self {
            Engine::Store => "store",
            Engine::Zstd => "zstd",
            Engine::Xz => "xz",
            Engine::Brotli => "brotli",
            Engine::Zpaq => "zpaq",
        }
    }

    pub fn compress(self, src: &[u8], level: i32) -> Result<Vec<u8>> {
        Ok(match self {
            Engine::Store => src.to_vec(),
            Engine::Zstd => {
                zstd::bulk::compress(src, level).with_context(|| format!("zstd level {level}"))?
            }
            Engine::Xz => xz_encode(src, level)?,
            Engine::Brotli => {
                let mut enc = brotli::CompressorWriter::new(Vec::new(), 1 << 16, level as u32, 24);
                enc.write_all(src)?;
                enc.into_inner()
            }
            Engine::Zpaq => crate::zpaq::compress(src, level)?,
        })
    }

    pub fn decompress(self, src: &[u8], orig_len: usize) -> Result<Vec<u8>> {
        let read = |r: &mut dyn Read, name| -> Result<Vec<u8>> {
            let mut out = Vec::with_capacity(orig_len);
            bounded(r, orig_len)
                .read_to_end(&mut out)
                .with_context(|| format!("{name}: corrupt or truncated block"))?;
            Ok(out)
        };
        match self {
            Engine::Store => Ok(src.to_vec()),
            Engine::Zstd => {
                zstd::bulk::decompress(src, orig_len).context("zstd: corrupt or truncated block")
            }
            Engine::Xz => read(&mut xz2::read::XzDecoder::new(src), "xz"),
            Engine::Brotli => read(&mut brotli::Decompressor::new(src, 1 << 16), "brotli"),
            Engine::Zpaq => crate::zpaq::decompress(src, orig_len),
        }
    }
}

/// xz levels keep the preset in the low byte; a bit above it selects a
/// variant. An xz stream names its own filters, so any xz decoder reads all
/// of them: these are encoder choices, not new formats.
///
/// BCJ filter for x86 machine code (executables, libraries).
pub const XZ_X86: i32 = 0x100;
/// `lc=0 lp=2`: literals predicted by their position in a 4-byte word
/// (binary tables, records, some executables).
pub const XZ_LP2: i32 = 0x200;

fn xz_encode(src: &[u8], level: i32) -> Result<Vec<u8>> {
    use xz2::stream::{Check, Filters, LzmaOptions, Stream};
    let mut opts = LzmaOptions::new_preset((level & 0xff) as u32).context("xz preset")?;
    // A window larger than the input finds nothing more; sizing it to the
    // input cuts the encoder from ~700 MiB to what the segment needs.
    let dict = (src.len().next_power_of_two() as u64).clamp(1 << 16, 64 << 20);
    opts.dict_size(dict as u32);
    if level & XZ_LP2 != 0 {
        opts.literal_context_bits(0).literal_position_bits(2);
    }
    let mut filters = Filters::new();
    if level & XZ_X86 != 0 {
        filters.x86();
    }
    filters.lzma2(&opts);
    // No xz checksum: every file in the archive carries its own blake3.
    let stream = Stream::new_stream_encoder(&filters, Check::None).context("xz encoder")?;
    let mut enc = xz2::write::XzEncoder::new_stream(Vec::new(), stream);
    enc.write_all(src)?;
    Ok(enc.finish()?)
}

/// Stop a stream decoder one byte past the expected length: enough for the
/// caller to see "too long", never enough for a small payload to fill memory.
fn bounded<R: Read>(r: R, orig_len: usize) -> std::io::Take<R> {
    r.take(orig_len as u64 + 1)
}

/// zstd at level 19 with the window the `zstd` CLI uses at that level
/// (8 MiB), so the comparison is against `tar | zstd -19` and not against a
/// one-shot call that quietly grows its window to cover the whole input.
pub fn zstd19(src: &[u8]) -> Result<Vec<u8>> {
    let mut c = zstd::bulk::Compressor::new(19).context("zstd baseline")?;
    c.window_log(23).context("zstd baseline window")?;
    c.compress(src).context("zstd baseline compress")
}

/// A candidate is an engine plus the level it should run at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub engine: Engine,
    pub level: i32,
}

/// Candidate sets per mode. `--time` fixes one engine and never probes;
/// the others measure every candidate on each segment.
pub fn candidates(mode: crate::policy::Mode) -> Vec<Candidate> {
    use crate::policy::Mode;
    let c = |engine, level| Candidate { engine, level };
    match mode {
        Mode::Time => vec![c(Engine::Zstd, 3)],
        Mode::Balanced | Mode::Size => vec![
            c(Engine::Zpaq, 5),
            c(Engine::Zpaq, 4),
            c(Engine::Xz, 9),
            c(Engine::Xz, 9 | XZ_X86),
            c(Engine::Xz, 9 | XZ_LP2),
            c(Engine::Brotli, 11),
            c(Engine::Zstd, 19),
        ],
    }
}

#[cfg(test)]
mod golden {
    use super::*;
    use std::path::PathBuf;

    /// The payload contract, pinned by files in tests/golden/engines/: each one
    /// must decode to its input for ever. The zpaq ones must also come out of
    /// the encoder byte for byte, on every system; they were checked with
    /// libzpaq, which reads them and writes the same model and data.
    ///
    /// The input is part of the contract. To add a file for a new engine:
    ///
    /// ```sh
    /// cargo test -- --ignored write_missing_goldens
    /// ```
    const GOLDENS: [(&str, Engine, i32); 7] = [
        ("zstd", Engine::Zstd, 19),
        ("xz", Engine::Xz, 9),
        ("xz-x86", Engine::Xz, 9 | XZ_X86),
        ("xz-lp2", Engine::Xz, 9 | XZ_LP2),
        ("brotli", Engine::Brotli, 11),
        ("zpaq-4", Engine::Zpaq, 4),
        ("zpaq-5", Engine::Zpaq, 5),
    ];

    fn file(stem: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/golden/engines")
            .join(format!("{stem}.bin"))
    }

    /// Deterministic log-shaped text.
    fn log_text(lines: usize) -> Vec<u8> {
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let mut out = Vec::new();
        for _ in 0..lines {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let (h, m, s) = ((x >> 8) % 24, (x >> 16) % 60, (x >> 24) % 60);
            let (svc, id, ms) = ((x >> 32) % 16, x ^ (x >> 32), 1 + (x >> 40) % 900);
            out.extend_from_slice(
                format!("{h:02}:{m:02}:{s:02}Z INFO [svc-{svc:02}] request_id={id:016x} path=/v1/things status=200 duration_ms={ms}\n").as_bytes(),
            );
        }
        out
    }

    #[test]
    #[ignore]
    fn write_missing_goldens() {
        for (stem, engine, level) in GOLDENS {
            if !file(stem).exists() {
                let out = engine.compress(&log_text(300), level).unwrap();
                std::fs::write(file(stem), out).unwrap();
            }
        }
    }

    #[test]
    fn goldens_decode() {
        let want = log_text(300);
        for (stem, engine, level) in GOLDENS {
            let bytes = std::fs::read(file(stem)).unwrap();
            let got = engine.decompress(&bytes, want.len()).unwrap();
            assert!(got == want, "{stem} decodes wrong");
            if engine == Engine::Zpaq {
                assert!(engine.compress(&want, level).unwrap() == bytes, "{stem}");
            }
        }
    }

    #[test]
    fn engine_ids_are_stable() {
        let known = [
            (0, "store"),
            (1, "zstd"),
            (2, "xz"),
            (3, "brotli"),
            (4, "zpaq"),
        ];
        for id in 0..=255 {
            let name = known.iter().find(|(i, _)| *i == id).map(|(_, n)| *n);
            assert_eq!(Engine::from_id(id).map(Engine::name), name);
        }
    }

    /// A small payload must not be able to expand past the length the
    /// container recorded.
    #[test]
    fn decoders_stop_at_the_claimed_length() {
        let zeros = vec![0u8; 1 << 20];
        for (_, engine, level) in GOLDENS {
            let bomb = engine.compress(&zeros, level).unwrap();
            if let Ok(out) = engine.decompress(&bomb, 1000) {
                assert!(out.len() <= 1001, "{} overran", engine.name());
            }
        }
    }

    #[test]
    fn zpaq_roundtrips_every_small_length() {
        let data = log_text(2);
        for n in (0..data.len()).step_by(5) {
            for level in [4, 5] {
                let e = Engine::Zpaq.compress(&data[..n], level).unwrap();
                assert_eq!(Engine::Zpaq.decompress(&e, n).unwrap(), &data[..n]);
            }
        }
    }

    /// Garbage and cut data end in an error, whatever byte is hit.
    #[test]
    fn damaged_zpaq_never_panics() {
        let data = log_text(3);
        let good = Engine::Zpaq.compress(&data, 4).unwrap();
        for i in 0..good.len() {
            let _ = Engine::Zpaq.decompress(&good[..i], data.len());
            for flip in [1, 0x80, 0xff] {
                let mut bad = good.clone();
                bad[i] ^= flip;
                let _ = Engine::Zpaq.decompress(&bad, data.len());
            }
        }
    }
}
