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

/// Probe budget per segment: 512 KiB spread over eight slices.
const SAMPLE_BYTES: usize = 512 * 1024;
const SLICES: usize = 8;

/// A deterministic, representative slice of a segment: eight windows spread evenly.
pub fn sample(chunk: &[u8]) -> Vec<u8> {
    if chunk.len() <= SAMPLE_BYTES {
        return chunk.to_vec();
    }
    let per = SAMPLE_BYTES / SLICES;
    let step = chunk.len() / SLICES;
    let mut out = Vec::with_capacity(SAMPLE_BYTES);
    for i in 0..SLICES {
        let start = i * step;
        let end = (start + per).min(chunk.len());
        out.extend_from_slice(&chunk[start..end]);
    }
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

    /// Pick the engine for one segment.
    pub fn pick(&self, chunk: &[u8]) -> Candidate {
        if self.shortlist.len() <= 1 || chunk.is_empty() {
            return self.shortlist[0];
        }
        let s = sample(chunk);
        let mut best = self.shortlist[0];
        let mut best_len = usize::MAX;
        for c in &self.shortlist {
            let len = c
                .engine
                .compress(&s, c.level, self.dict.as_deref())
                .map(|v| v.len())
                .unwrap_or(usize::MAX);
            if len < best_len {
                best_len = len;
                best = *c;
            }
        }
        best
    }

    /// Compress one segment, falling back to `Store` when compression loses.
    /// In `Size` mode every candidate runs and the smallest output wins.
    pub fn compress(&self, chunk: &[u8]) -> (Engine, Vec<u8>) {
        if self.mode == Mode::Size {
            let mut best: Option<(Engine, Vec<u8>)> = None;
            for c in candidates(self.mode, self.dict.is_some()) {
                if let Ok(out) = c.engine.compress(chunk, c.level, self.dict.as_deref()) {
                    if best.as_ref().map_or(true, |(_, b)| out.len() < b.len()) {
                        best = Some((c.engine, out));
                    }
                }
            }
            if let Some((e, out)) = best {
                if out.len() < chunk.len() {
                    return (e, out);
                }
            }
            return (Engine::Store, chunk.to_vec());
        }
        let c = self.pick(chunk);
        match c.engine.compress(chunk, c.level, self.dict.as_deref()) {
            Ok(out) if out.len() < chunk.len() => (c.engine, out),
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
        let (engine, out) = ch.compress(bytes);
        assert_ne!(engine, Engine::Store);
        assert!(out.len() < bytes.len() / 2);
    }

    #[test]
    fn random_data_falls_back_to_store() {
        let ch = Chooser::new(Mode::Size, None);
        let mut x: u64 = 0x1234_5678_9abc_def0;
        let data: Vec<u8> = (0..64 * 1024)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        let (engine, out) = ch.compress(&data);
        assert_eq!(engine, Engine::Store);
        assert_eq!(out.len(), data.len());
    }
}
