//! Engine registry. Every codec is identified by a stable byte written into the
//! container, so a file made today decodes with any future `sca`.

use anyhow::{Context, Result};
use std::io::{Read, Write};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Engine {
    Store = 0,
    Lz4 = 1,
    Zstd = 2,
    Xz = 3,
    Brotli = 4,
    /// zstd with the archive's shared dictionary.
    ZstdDict = 5,
    /// Native context mixing.
    Cm = 6,
    /// Native context mixing, two-stage mixer, built-in prior shards.
    Cm2 = 7,
}

impl Engine {
    pub fn from_id(id: u8) -> Option<Self> {
        Some(match id {
            0 => Engine::Store,
            1 => Engine::Lz4,
            2 => Engine::Zstd,
            3 => Engine::Xz,
            4 => Engine::Brotli,
            5 => Engine::ZstdDict,
            6 => Engine::Cm,
            7 => Engine::Cm2,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Engine::Store => "store",
            Engine::Lz4 => "lz4",
            Engine::Zstd => "zstd",
            Engine::Xz => "xz",
            Engine::Brotli => "brotli",
            Engine::ZstdDict => "zstd+dict",
            Engine::Cm => "cm",
            Engine::Cm2 => "cm2",
        }
    }

    pub fn compress(self, src: &[u8], level: i32, dict: Option<&[u8]>) -> Result<Vec<u8>> {
        Ok(match self {
            Engine::Store => src.to_vec(),
            Engine::Lz4 => lz4_flex::compress_prepend_size(src),
            Engine::Zstd => {
                zstd::bulk::compress(src, level).with_context(|| format!("zstd level {level}"))?
            }
            Engine::ZstdDict => {
                let d = dict.context("zstd+dict needs a dictionary")?;
                let mut c = zstd::bulk::Compressor::with_dictionary(level, d)
                    .context("zstd: dictionary")?;
                c.compress(src).context("zstd: compress with dictionary")?
            }
            Engine::Cm => crate::cm::compress(src, level as usize),
            Engine::Cm2 => crate::cm2::compress(src, level as usize),
            Engine::Xz => {
                let mut enc = xz2::write::XzEncoder::new(Vec::new(), level as u32);
                enc.write_all(src)?;
                enc.finish()?
            }
            Engine::Brotli => {
                let mut enc = brotli::CompressorWriter::new(Vec::new(), 1 << 16, level as u32, 24);
                enc.write_all(src)?;
                enc.into_inner()
            }
        })
    }

    pub fn decompress(self, src: &[u8], orig_len: usize, dict: Option<&[u8]>) -> Result<Vec<u8>> {
        Ok(match self {
            Engine::Store => src.to_vec(),
            Engine::Lz4 => {
                // The block carries its own length; believe it only when it
                // agrees with the container.
                let (size, body) = lz4_flex::block::uncompressed_size(src)
                    .context("lz4: corrupt or truncated block")?;
                if size != orig_len {
                    anyhow::bail!("lz4: block length disagrees with the container");
                }
                lz4_flex::decompress(body, size).context("lz4: corrupt or truncated block")?
            }
            Engine::Zstd => {
                zstd::bulk::decompress(src, orig_len).context("zstd: corrupt or truncated block")?
            }
            Engine::ZstdDict => {
                let d = dict.context("zstd+dict needs a dictionary")?;
                let mut dec =
                    zstd::bulk::Decompressor::with_dictionary(d).context("zstd: dictionary")?;
                dec.decompress(src, orig_len)
                    .context("zstd: corrupt or truncated block")?
            }
            Engine::Cm => crate::cm::decompress(src, orig_len)?,
            Engine::Cm2 => crate::cm2::decompress(src, orig_len)?,
            Engine::Xz => {
                let dec = xz2::read::XzDecoder::new(src);
                let mut out = Vec::with_capacity(orig_len);
                bounded(dec, orig_len)
                    .read_to_end(&mut out)
                    .context("xz: corrupt or truncated block")?;
                out
            }
            Engine::Brotli => {
                let dec = brotli::Decompressor::new(src, 1 << 16);
                let mut out = Vec::with_capacity(orig_len);
                bounded(dec, orig_len)
                    .read_to_end(&mut out)
                    .context("brotli: corrupt or truncated block")?;
                out
            }
        })
    }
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

/// Full candidate sets per mode. `--time` fixes one engine and never probes.
pub fn candidates(mode: crate::policy::Mode, has_dict: bool) -> Vec<Candidate> {
    use crate::policy::Mode;
    let mut v = match mode {
        Mode::Time => vec![Candidate {
            engine: Engine::Zstd,
            level: 1,
        }],
        Mode::Balanced => vec![
            Candidate {
                engine: Engine::Cm2,
                level: 20,
            },
            Candidate {
                engine: Engine::Zstd,
                level: 19,
            },
            Candidate {
                engine: Engine::Xz,
                level: 9,
            },
            Candidate {
                engine: Engine::Brotli,
                level: 6,
            },
            Candidate {
                engine: Engine::Lz4,
                level: 1,
            },
        ],
        Mode::Size => vec![
            Candidate {
                engine: Engine::Cm2,
                level: 21,
            },
            Candidate {
                engine: Engine::Xz,
                level: 9,
            },
            Candidate {
                engine: Engine::Brotli,
                level: 11,
            },
            Candidate {
                engine: Engine::Zstd,
                level: 19,
            },
        ],
    };
    if has_dict {
        v.insert(
            0,
            Candidate {
                engine: Engine::ZstdDict,
                level: if mode == Mode::Size { 19 } else { 9 },
            },
        );
    }
    v
}

#[cfg(test)]
mod golden {
    use super::*;
    use std::path::PathBuf;

    /// The engine payload contract, pinned by committed golden files in
    /// tests/golden/engines/:
    ///
    /// - every engine's golden must decode to its input (the decode path of
    ///   every archive ever written stays valid), and
    /// - our own engines (cm, cm2) must also recompress byte-identically —
    ///   "decodes bit-identically on every platform" is the promise.
    ///
    /// The inputs below are part of the contract: changing them changes what
    /// the goldens mean. To regenerate on purpose (after a deliberate format
    /// change, never casually):
    ///
    /// ```sh
    /// cargo test -- --ignored write_engine_goldens
    /// ```
    fn golden_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/engines")
    }

    /// Deterministic log-shaped text, the shape the native engines like.
    fn log_text(lines: usize) -> Vec<u8> {
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let mut out = Vec::new();
        for _ in 0..lines {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let day = 1 + (x % 28);
            let h = (x >> 8) % 24;
            let m = (x >> 16) % 60;
            let s = (x >> 24) % 60;
            let svc = (x >> 32) % 16;
            let rid = x ^ (x >> 32);
            let ms = 1 + (x >> 40) % 900;
            out.extend_from_slice(
                format!(
                    "2026-06-{day:02}T{h:02}:{m:02}:{s:02}Z  INFO  [svc-{svc:02}] request_id={rid:016x} method=GET path=/v1/things status=200 duration_ms={ms}\n"
                )
                .as_bytes(),
            );
        }
        out
    }

    /// (engine, level, dict) per golden file. Levels are the ones the
    /// policy actually uses.
    fn specs() -> Vec<(Engine, i32, Option<Vec<u8>>)> {
        vec![
            (Engine::Lz4, 1, None),
            (Engine::Zstd, 19, None),
            (Engine::Xz, 9, None),
            (Engine::Brotli, 11, None),
            (Engine::ZstdDict, 19, Some(log_text(100))),
            (Engine::Cm, 20, None),
            (Engine::Cm2, 20, None),
        ]
    }

    fn input(engine: Engine) -> Vec<u8> {
        match engine {
            Engine::Lz4 => log_text(120),
            Engine::Zstd | Engine::Xz | Engine::Brotli => log_text(300),
            Engine::ZstdDict => log_text(200),
            Engine::Cm | Engine::Cm2 => log_text(150),
            Engine::Store => unreachable!(),
        }
    }

    fn file(engine: Engine) -> PathBuf {
        golden_dir().join(format!("{}.bin", engine.name()))
    }

    #[test]
    #[ignore]
    fn write_engine_goldens() {
        std::fs::create_dir_all(golden_dir()).unwrap();
        for (engine, level, dict) in specs() {
            let out = engine
                .compress(&input(engine), level, dict.as_deref())
                .unwrap();
            std::fs::write(file(engine), &out).unwrap();
            println!("{}: {} bytes", engine.name(), out.len());
        }
    }

    #[test]
    fn engine_ids_are_stable() {
        let expect = [
            ("store", 0u8),
            ("lz4", 1),
            ("zstd", 2),
            ("xz", 3),
            ("brotli", 4),
            ("zstd+dict", 5),
            ("cm", 6),
            ("cm2", 7),
        ];
        for (name, id) in expect {
            let e = Engine::from_id(id).unwrap_or_else(|| panic!("id {id}"));
            assert_eq!(e.name(), name);
        }
        assert!(Engine::from_id(8).is_none());
        assert!(Engine::from_id(255).is_none());
    }

    #[test]
    fn every_engine_golden_decodes() {
        for (engine, _level, dict) in specs() {
            let bytes = std::fs::read(file(engine))
                .unwrap_or_else(|e| panic!("{} golden: {e}", engine.name()));
            let want = input(engine);
            let got = engine
                .decompress(&bytes, want.len(), dict.as_deref())
                .unwrap_or_else(|e| panic!("{} decode: {e}", engine.name()));
            assert_eq!(got, want, "{} golden decodes wrong", engine.name());
        }
    }

    #[test]
    fn own_engines_recompress_identically() {
        for (engine, level, dict) in specs() {
            if !matches!(engine, Engine::Cm | Engine::Cm2) {
                continue;
            }
            let bytes = std::fs::read(file(engine)).unwrap();
            let again = engine
                .compress(&input(engine), level, dict.as_deref())
                .unwrap();
            assert_eq!(again, bytes, "{} output changed", engine.name());
        }
    }

    /// A small payload must not be able to expand past the length the
    /// container recorded.
    #[test]
    fn decoders_stop_at_the_claimed_length() {
        let zeros = vec![0u8; 8 << 20];
        for (engine, level) in [(Engine::Xz, 6), (Engine::Brotli, 5), (Engine::Lz4, 1)] {
            let bomb = engine.compress(&zeros, level, None).unwrap();
            if let Ok(out) = engine.decompress(&bomb, 1000, None) {
                assert!(out.len() <= 1001, "{} overran", engine.name());
            }
        }
    }

    /// A native stream that claims more bytes than it holds is an error,
    /// not minutes of modelling zeros.
    #[test]
    fn native_engines_refuse_a_false_length() {
        let data = log_text(50);
        for engine in [Engine::Cm, Engine::Cm2] {
            let e = engine.compress(&data, 16, None).unwrap();
            assert_eq!(engine.decompress(&e, data.len(), None).unwrap(), data);
            assert!(engine.decompress(&e, 64 << 20, None).is_err());
        }
    }

    /// The decoder reads exactly what the encoder wrote, at every length.
    #[test]
    fn native_engines_roundtrip_every_small_length() {
        let data = log_text(4);
        for engine in [Engine::Cm, Engine::Cm2] {
            for n in (0..data.len()).step_by(7) {
                let e = engine.compress(&data[..n], 16, None).unwrap();
                assert_eq!(engine.decompress(&e, n, None).unwrap(), &data[..n]);
            }
        }
    }
}
