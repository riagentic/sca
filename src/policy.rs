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
    pub fn label(self) -> &'static str {
        match self {
            Mode::Time => "time",
            Mode::Balanced => "balanced",
            Mode::Size => "size",
        }
    }
}

/// Above this size a segment is left to xz: zpaq cannot see the long-range
/// matches that dominate a large block and takes a minute for it, brotli's
/// window ends here, and xz's 64 MiB dictionary keeps paying. It is also the
/// size segments are cut to when nothing ties them together.
pub const MAX_MEASURED: usize = 16 << 20;

/// zpaq decodes as slowly as it encodes: about 0.7 s per MiB at level 4, 2 s
/// at level 5, where the others take milliseconds. So the default only lets it
/// have segments that decode in a second or two, and only when its probe wins
/// by `SLOW_MARGIN` percent. `--size` has no such limits: there the smallest
/// output wins.
const QUICK_LEVEL_5: usize = 1 << 20;
const QUICK_LEVEL_4: usize = 2 << 20;
const SLOW_MARGIN: usize = 2;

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

/// A compressed segment: the engine and its output.
pub type Packed = (Engine, Vec<u8>);

pub struct Chooser {
    mode: Mode,
    all: Vec<Candidate>,
}

const STORE: Candidate = Candidate {
    engine: Engine::Store,
    level: 0,
};

impl Chooser {
    pub fn new(mode: Mode) -> Self {
        Self {
            mode,
            all: candidates(mode),
        }
    }

    /// The candidates worth running on a segment of `len` bytes.
    fn allowed(&self, len: usize) -> impl Iterator<Item = Candidate> + '_ {
        self.all.iter().copied().filter(move |c| {
            let limit = match (c.engine, self.mode, c.level) {
                (Engine::Xz, ..) => usize::MAX,
                (Engine::Zpaq, Mode::Balanced, 5) => QUICK_LEVEL_5,
                (Engine::Zpaq, Mode::Balanced, _) => QUICK_LEVEL_4,
                _ => MAX_MEASURED,
            };
            len <= limit
        })
    }

    /// True when a zstd-1 probe cannot make the bytes smaller. No engine
    /// beats store on such data, so the expensive candidates are pointless.
    fn flat(&self, probe: &[u8]) -> bool {
        Engine::Zstd
            .compress(probe, 1)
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
                let len = c.engine.compress(probe, c.level).map(|v| v.len());
                (c, len.unwrap_or(usize::MAX))
            })
            .collect();
        // Ties go to the earlier candidate, so the choice is deterministic.
        let best = |slow: bool| {
            scored
                .iter()
                .filter(|(c, _)| (c.engine == Engine::Zpaq) == slow)
                .min_by_key(|(_, len)| *len)
                .copied()
        };
        match (best(true), best(false)) {
            (Some(slow), Some(fast)) if slow.1 * 100 >= fast.1 * (100 - SLOW_MARGIN) => fast,
            (Some(slow), _) => slow,
            (None, Some(fast)) => fast,
            (None, None) => (self.all[0], usize::MAX),
        }
    }

    /// Compress one segment with a candidate chosen elsewhere.
    pub fn compress_with(&self, chunk: &[u8], c: Candidate) -> Packed {
        match c.engine.compress(chunk, c.level) {
            Ok(out) if out.len() < chunk.len() => (c.engine, out),
            _ => (Engine::Store, chunk.to_vec()),
        }
    }

    /// `--size`: run every candidate for real and keep the smallest. Past the
    /// cap that would be several passes of xz-9 over hundreds of MiB, so there
    /// the probe names the one xz variant to run.
    pub fn compress_all(&self, chunk: &[u8], probe: &[u8]) -> Packed {
        if chunk.len() > MAX_MEASURED {
            let (c, _) = self.pick_on(chunk, probe);
            // On columns zstd-19 can beat xz, whatever the probe said.
            let (best, zstd) = rayon::join(
                || self.compress_with(chunk, c),
                || crate::engines::zstd19(chunk).ok(),
            );
            return match zstd {
                Some(z) if z.len() < best.1.len() => (Engine::Zstd, z),
                _ => best,
            };
        }
        self.allowed(chunk.len())
            .collect::<Vec<_>>()
            .into_par_iter()
            .filter_map(|c| Some((c.engine, c.engine.compress(chunk, c.level).ok()?)))
            .min_by_key(|(_, out)| out.len())
            .filter(|(_, out)| out.len() < chunk.len())
            .unwrap_or_else(|| (Engine::Store, chunk.to_vec()))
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
        let ch = Chooser::new(Mode::Balanced);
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
        let chunk = noise(MAX_MEASURED + 1);
        let probe = sample(&chunk);
        let c = Chooser::new(Mode::Balanced).pick_on(&chunk, &probe).0;
        assert_eq!(c.engine, Engine::Store);
        let (c, _) = Chooser::new(Mode::Time).pick_on(&chunk, &probe);
        assert_eq!(c.engine, Engine::Store);
        let (engine, out) = Chooser::new(Mode::Size).compress_all(&chunk, &sample(&chunk));
        assert_eq!(engine, Engine::Store);
        assert_eq!(out.len(), chunk.len());
    }

    #[test]
    fn large_compressible_data_still_uses_xz() {
        let chunk = b"the quick brown fox jumps over the lazy dog\n".repeat(400_000);
        let probe = sample(&chunk);
        let c = Chooser::new(Mode::Balanced).pick_on(&chunk, &probe).0;
        assert_eq!(c.engine, Engine::Xz);
    }

    #[test]
    fn random_data_falls_back_to_store() {
        let ch = Chooser::new(Mode::Size);
        // blake3 output: incompressible by construction.
        let data: Vec<u8> = (0..64u32 * 1024)
            .map(|i| blake3::hash(&i.to_le_bytes()).as_bytes()[0])
            .collect();
        let (engine, out) = ch.compress_all(&data, &sample(&data));
        assert_eq!(engine, Engine::Store);
        assert_eq!(out.len(), data.len());
    }

    /// zpaq decodes slowly, so the default keeps it to small segments;
    /// `--size` lets it win wherever it is smallest.
    #[test]
    fn default_keeps_zpaq_to_small_segments() {
        let levels = |mode, len| -> Vec<i32> {
            let ch = Chooser::new(mode);
            let zpaq = ch.allowed(len).filter(|c| c.engine == Engine::Zpaq);
            zpaq.map(|c| c.level).collect()
        };
        assert_eq!(levels(Mode::Balanced, QUICK_LEVEL_5), [5, 4]);
        assert_eq!(levels(Mode::Balanced, QUICK_LEVEL_4), [4]);
        assert!(levels(Mode::Balanced, QUICK_LEVEL_4 + 1).is_empty());
        assert_eq!(levels(Mode::Size, MAX_MEASURED), [5, 4]);
        assert!(levels(Mode::Size, MAX_MEASURED + 1).is_empty());
    }
}
