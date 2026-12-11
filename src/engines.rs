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
            Engine::Lz4 => lz4_flex::decompress_size_prepended(src)
                .context("lz4: corrupt or truncated block")?,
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
                let mut dec = xz2::read::XzDecoder::new(src);
                let mut out = Vec::with_capacity(orig_len);
                dec.read_to_end(&mut out)
                    .context("xz: corrupt or truncated block")?;
                out
            }
            Engine::Brotli => {
                let mut dec = brotli::Decompressor::new(src, 1 << 16);
                let mut out = Vec::with_capacity(orig_len);
                dec.read_to_end(&mut out)
                    .context("brotli: corrupt or truncated block")?;
                out
            }
        })
    }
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
