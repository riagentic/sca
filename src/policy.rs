//! The policy: measure, don't guess.
//!
//! `calibrate` probes a handful of real segments with every candidate and keeps
//! the best `n`. `pick` then probes each segment against that shortlist and
//! returns the winner. Everything is deterministic: same bytes in, same bytes
//! out, on every platform.

use crate::engines::{Candidate, Engine, candidates};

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

    /// How many engines a segment is probed against.
    fn shortlist_len(self) -> usize {
        match self {
            Mode::Time => 1,
            Mode::Balanced => 2,
            Mode::Size => usize::MAX,
        }
    }
}

/// Above this size a segment is left to the LZ engines: a local predictor
/// cannot see the long-range matches that dominate a large block, and xz's
/// 64 MiB dictionary keeps paying. Measured: cm wins a 10 MiB slice by 0.7%
/// and loses a 95 MiB file to xz by 5%.
const CM_MAX_SEGMENT: usize = 16 << 20;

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
    shortlist: Vec<Candidate>,
    dict: Option<Vec<u8>>,
}

impl Chooser {
    pub fn new(mode: Mode, dict: Option<Vec<u8>>) -> Self {
        let mut shortlist = candidates(mode, dict.is_some());
        if mode == Mode::Time {
            shortlist.truncate(1);
        }
        Self {
            mode,
            shortlist,
            dict,
        }
    }

    /// Rank the full candidate set on a few real segments and keep the best ones.
    pub fn calibrate(&mut self, samples: &[Vec<u8>]) {
        let all = candidates(self.mode, self.dict.is_some());
        if all.len() <= 1 || samples.is_empty() {
            return;
        }
        let mut score = vec![0f64; all.len()];
        let mut bytes = 0f64;
        for s in samples {
            if s.is_empty() {
                continue;
            }
            for (i, c) in all.iter().enumerate() {
                if let Ok(out) = c.engine.compress(s, c.level, self.dict.as_deref()) {
                    score[i] += out.len() as f64;
                } else {
                    score[i] += s.len() as f64;
                }
            }
            bytes += s.len() as f64;
        }
        if bytes == 0.0 {
            return;
        }
        let mut order: Vec<usize> = (0..all.len()).collect();
        order.sort_by(|&a, &b| score[a].total_cmp(&score[b]));
        let keep = self.mode.shortlist_len().min(order.len());
        self.shortlist = order[..keep].iter().map(|&i| all[i]).collect();
    }

    fn allowed(c: Candidate, len: usize) -> bool {
        !(matches!(c.engine, Engine::Cm | Engine::Cm2) && len > CM_MAX_SEGMENT)
    }

    /// True when a 1 MiB zstd-1 probe cannot make the bytes smaller. No
    /// engine can beat store on such data, so expensive candidates are
    /// pointless. Used for segments above the CM cap.
    fn flat(probe: &[u8], dict: Option<&[u8]>) -> bool {
        Engine::Zstd
            .compress(probe, 1, dict)
            .map(|v| v.len() * 100 >= probe.len() * 97)
            .unwrap_or(false)
    }

    /// Pick the engine for one segment, judging on `probe`.
    ///
    /// A transposed segment is column-major, so the caller passes a probe that
    /// reads across columns instead of one contiguous window of a column.
    pub fn pick_on(&self, chunk: &[u8], probe: &[u8]) -> (Candidate, usize) {
        // Past the CM cap the choice is between long-window LZ engines, and a
        // 1 MiB probe cannot see the long-range matches that decide such a
        // segment: xz's 64 MiB window wins there in practice. `--time` must
        // never pay for that. Nor should data that a fast probe shows to be
        // incompressible: xz-9 spends minutes on 256 MiB of random bytes only
        // to fall back to store.
        if chunk.len() > CM_MAX_SEGMENT {
            // A cheap probe decides whether there is anything to win. If the
            // bytes do not compress, no engine can beat store, and xz-9 would
            // spend minutes on 256 MiB of random bytes only to fall back.
            if Self::flat(probe, self.dict.as_deref()) {
                return (
                    Candidate {
                        engine: Engine::Store,
                        level: 0,
                    },
                    0,
                );
            }
            if self.mode != Mode::Time {
                let xz = Candidate {
                    engine: Engine::Xz,
                    level: 9,
                };
                if Self::allowed(xz, chunk.len()) {
                    return (xz, 0);
                }
            }
        }
        if self.shortlist.len() <= 1 || chunk.is_empty() {
            return (self.shortlist[0], usize::MAX);
        }
        let s = probe;
        let mut best = self.shortlist[0];
        let mut best_len = usize::MAX;
        for c in self
            .shortlist
            .iter()
            .filter(|c| Self::allowed(**c, chunk.len()))
        {
            let len = c
                .engine
                .compress(s, c.level, self.dict.as_deref())
                .map(|v| v.len())
                .unwrap_or(usize::MAX);
            if len < best_len {
                best_len = len;
                best = *c;
            }
        }
        (best, best_len)
    }

    /// Compress one segment with a candidate chosen elsewhere.
    pub fn compress_with(&self, chunk: &[u8], c: Candidate) -> (Engine, Vec<u8>) {
        match c.engine.compress(chunk, c.level, self.dict.as_deref()) {
            Ok(out) if out.len() < chunk.len() => (c.engine, out),
            _ => (Engine::Store, chunk.to_vec()),
        }
    }

    /// `--size`: run every candidate and keep the smallest. On data a probe
    /// shows to be incompressible, that would mean minutes of xz and brotli
    /// for no gain, so store it.
    pub fn compress_all(&self, chunk: &[u8]) -> (Engine, Vec<u8>) {
        if chunk.len() > CM_MAX_SEGMENT && Self::flat(&sample(chunk), self.dict.as_deref()) {
            return (Engine::Store, chunk.to_vec());
        }
        let mut best: Option<(Engine, Vec<u8>)> = None;
        for c in candidates(self.mode, self.dict.is_some())
            .into_iter()
            .filter(|c| Self::allowed(*c, chunk.len()))
        {
            if let Ok(out) = c.engine.compress(chunk, c.level, self.dict.as_deref())
                && best.as_ref().is_none_or(|(_, b)| out.len() < b.len())
            {
                best = Some((c.engine, out));
            }
        }
        match best {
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
        let mut ch = Chooser::new(Mode::Balanced, None);
        let data = "the quick brown fox jumps over the lazy dog\n".repeat(20_000);
        let bytes = data.as_bytes();
        ch.calibrate(&[sample(bytes)]);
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
        assert_eq!((c.engine, c.level), (Engine::Xz, 9));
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
}
