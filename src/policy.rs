//! The policy: measure, don't guess.
//!
//! Every segment is probed with every candidate its size allows, and the
//! winner compresses it. Everything is deterministic: same bytes in, same
//! bytes out, on every platform.

use crate::engines::{Candidate, Engine, candidates};
use rayon::prelude::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Time = 0,
    Balanced = 1,
    Size = 2,
}

impl Mode {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Mode::Time,
            1 => Mode::Balanced,
            2 => Mode::Size,
            _ => return None,
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            Mode::Time => "time",
            Mode::Balanced => "balanced",
            Mode::Size => "size",
        }
    }
}

/// Above this size a segment is left to xz: a local predictor cannot see
/// the long-range matches that dominate a large block, brotli's window ends
/// here, and xz's 64 MiB dictionary keeps paying. Measured: cm wins a 10 MiB
/// slice by 0.7% and loses a 95 MiB file to xz by 5%. It is also the size
/// segments are cut to when nothing ties them together.
pub const CM_MAX_SEGMENT: usize = 16 << 20;

/// The native engine decodes as slowly as it encodes (about 1.5 s per MiB;
/// the LZ engines decode tens of times faster). The default mode therefore
/// only lets it have segments small enough to decode in about a second, and
/// only when its probe wins by `CM_MARGIN` percent. `--size` has no such
/// limits: there the smallest output wins.
const CM_QUICK_DECODE: usize = 1 << 20;
const CM_MARGIN: usize = 2;

/// Probe budget per segment: 1 MiB in two contiguous windows.
///
/// Contiguous, not strided: a strided sample destroys the long-range matches
/// an LZ codec lives on and flatters a predictor, which skews the choice.
pub const SAMPLE_BYTES: usize = 1 << 20;

pub fn sample(chunk: &[u8]) -> Vec<u8> {
    if chunk.len() <= SAMPLE_BYTES {
        return chunk.to_vec();
    }
    let half = SAMPLE_BYTES / 2;
    let a = chunk.len() / 4 - half / 2;
    let b = chunk.len() * 3 / 4 - half / 2;
    let mut out = Vec::with_capacity(SAMPLE_BYTES);
    out.extend_from_slice(&chunk[a..a + half]);
    out.extend_from_slice(&chunk[b..b + half]);
    out
}

pub struct Chooser {
    mode: Mode,
    all: Vec<Candidate>,
    dict: Option<Vec<u8>>,
}

const STORE: Candidate = Candidate {
    engine: Engine::Store,
    level: 0,
};

fn is_cm(c: &Candidate) -> bool {
    matches!(c.engine, Engine::Cm | Engine::Cm2)
}

impl Chooser {
    pub fn new(mode: Mode, dict: Option<Vec<u8>>) -> Self {
        Self {
            mode,
            all: candidates(mode, dict.is_some()),
            dict,
        }
    }

    /// The candidates worth running on a segment of `len` bytes: past the
    /// cap only xz (in its variants) has a window that still covers it.
    fn allowed(&self, len: usize) -> impl Iterator<Item = Candidate> + '_ {
        let quick = self.mode == Mode::Size || len <= CM_QUICK_DECODE;
        self.all.iter().copied().filter(move |c| {
            (len <= CM_MAX_SEGMENT || c.engine == Engine::Xz) && (quick || !is_cm(c))
        })
    }

    /// True when a zstd-1 probe cannot make the bytes smaller. No engine
    /// beats store on such data, so the expensive candidates are pointless.
    fn flat(&self, probe: &[u8]) -> bool {
        Engine::Zstd
            .compress(probe, 1, self.dict.as_deref())
            .map(|v| v.len() * 100 >= probe.len() * 97)
            .unwrap_or(false)
    }

    /// Pick the engine for one segment, judging on `probe`; also returns the
    /// winner's probe size (`usize::MAX` when nothing was measured).
    ///
    /// A transposed segment is column-major, so the caller passes a probe that
    /// reads across columns instead of one contiguous window of a column.
    pub fn pick_on(&self, chunk: &[u8], probe: &[u8]) -> (Candidate, usize) {
        // xz-9 spends minutes on 256 MiB of random bytes only to fall back to
        // store, and media files are the common large input: ask a fast
        // probe first whether there is anything to win.
        if !chunk.is_empty() && self.flat(probe) {
            return (STORE, 0);
        }
        if self.mode == Mode::Time || chunk.is_empty() {
            return (self.all[0], usize::MAX);
        }
        let scored: Vec<(Candidate, usize)> = self
            .allowed(chunk.len())
            .collect::<Vec<_>>()
            .into_par_iter()
            .map(|c| {
                let len = c
                    .engine
                    .compress(probe, c.level, self.dict.as_deref())
                    .map(|v| v.len())
                    .unwrap_or(usize::MAX);
                (c, len)
            })
            .collect();
        // Ties go to the earlier candidate, so the choice is deterministic.
        let best = |cm: bool| {
            scored
                .iter()
                .filter(|(c, _)| is_cm(c) == cm)
                .min_by_key(|(_, len)| *len)
                .copied()
        };
        match (best(true), best(false)) {
            (Some(cm), Some(lz)) if cm.1 * 100 >= lz.1 * (100 - CM_MARGIN) => lz,
            (Some(cm), _) => cm,
            (None, Some(lz)) => lz,
            (None, None) => (self.all[0], usize::MAX),
        }
    }

    /// Compress one segment with a candidate chosen elsewhere.
    pub fn compress_with(&self, chunk: &[u8], c: Candidate) -> (Engine, Vec<u8>) {
        match c.engine.compress(chunk, c.level, self.dict.as_deref()) {
            Ok(out) if out.len() < chunk.len() => (c.engine, out),
            _ => (Engine::Store, chunk.to_vec()),
        }
    }

    /// `--size`: run every candidate for real and keep the smallest. Past the
    /// cap that would be several passes of xz-9 over hundreds of MiB, so there
    /// the probe names the one xz variant to run.
    pub fn compress_all(&self, chunk: &[u8]) -> (Engine, Vec<u8>) {
        if chunk.len() > CM_MAX_SEGMENT {
            let (c, _) = self.pick_on(chunk, &sample(chunk));
            return self.compress_with(chunk, c);
        }
        let outs: Vec<(Engine, Vec<u8>)> = self
            .allowed(chunk.len())
            .collect::<Vec<_>>()
            .into_par_iter()
            .filter_map(|c| {
                let out = c.engine.compress(chunk, c.level, self.dict.as_deref());
                out.ok().map(|out| (c.engine, out))
            })
            .collect();
        match outs.into_iter().min_by_key(|(_, out)| out.len()) {
            Some((e, out)) if out.len() < chunk.len() => (e, out),
            _ => (Engine::Store, chunk.to_vec()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_is_bounded_and_deterministic() {
        let data = vec![42u8; 2_000_000];
        let s = sample(&data);
        assert_eq!(s.len(), SAMPLE_BYTES);
        assert_eq!(s, sample(&data));
    }

    #[test]
    fn small_chunk_is_its_own_sample() {
        let data = vec![1u8; 100];
        assert_eq!(sample(&data), data);
    }

    #[test]
    fn repetitive_data_picks_a_compressor() {
        let ch = Chooser::new(Mode::Balanced, None);
        let data = "the quick brown fox jumps over the lazy dog\n".repeat(20_000);
        let bytes = data.as_bytes();
        let (c, _) = ch.pick_on(bytes, &sample(bytes));
        let (engine, out) = ch.compress_with(bytes, c);
        assert_ne!(engine, Engine::Store);
        assert!(out.len() < bytes.len() / 2);
    }

    fn noise(n: usize) -> Vec<u8> {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut out = Vec::with_capacity(n);
        while out.len() < n {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            out.extend_from_slice(&x.to_le_bytes());
        }
        out.truncate(n);
        out
    }

    #[test]
    fn large_incompressible_data_skips_xz() {
        // Big segments normally go straight to xz for its 64 MiB window. On
        // random bytes that costs minutes and then stores anyway, so a cheap
        // probe has to stop it. `--time` must not pick xz at all.
        let chunk = noise(CM_MAX_SEGMENT + 1);
        let probe = sample(&chunk);
        let (c, _) = Chooser::new(Mode::Balanced, None).pick_on(&chunk, &probe);
        assert_eq!(c.engine, Engine::Store);
        let (c, _) = Chooser::new(Mode::Time, None).pick_on(&chunk, &probe);
        assert_eq!(c.engine, Engine::Store);
        let (engine, out) = Chooser::new(Mode::Size, None).compress_all(&chunk);
        assert_eq!(engine, Engine::Store);
        assert_eq!(out.len(), chunk.len());
    }

    #[test]
    fn large_compressible_data_still_uses_xz() {
        let chunk = b"the quick brown fox jumps over the lazy dog\n".repeat(400_000);
        let probe = sample(&chunk);
        let (c, _) = Chooser::new(Mode::Balanced, None).pick_on(&chunk, &probe);
        assert_eq!(c.engine, Engine::Xz);
    }

    #[test]
    fn random_data_falls_back_to_store() {
        let ch = Chooser::new(Mode::Size, None);
        // blake3 output: incompressible by construction.
        let data: Vec<u8> = (0..64u32 * 1024)
            .map(|i| blake3::hash(&i.to_le_bytes()).as_bytes()[0])
            .collect();
        let (engine, out) = ch.compress_all(&data);
        assert_eq!(engine, Engine::Store);
        assert_eq!(out.len(), data.len());
    }

    /// The native engine decodes slowly, so the default keeps it to small
    /// segments; `--size` lets it win wherever it is smallest.
    #[test]
    fn default_keeps_the_native_engine_to_small_segments() {
        let balanced = Chooser::new(Mode::Balanced, None);
        let size = Chooser::new(Mode::Size, None);
        let has_cm = |ch: &Chooser, len| ch.allowed(len).any(|c| is_cm(&c));
        assert!(has_cm(&balanced, CM_QUICK_DECODE));
        assert!(!has_cm(&balanced, CM_QUICK_DECODE + 1));
        assert!(has_cm(&size, CM_MAX_SEGMENT));
        assert!(!has_cm(&size, CM_MAX_SEGMENT + 1));
    }
}
