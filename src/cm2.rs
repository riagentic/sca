//! `cm2`: the context-mixing engine behind new archives.
//!
//! The same eight byte contexts as `cm` (orders 0–6 and 12) and the same
//! match model, but the stretched inputs feed two stage-1 mixers — one
//! selected by the byte being coded, one by a 2-byte history hash — and a
//! stage-2 mixer combines their predictions before the APM and the 12-bit
//! coder. Each stage-1 mixer learns from its own prediction, not from the
//! final error; measured, that is what makes the second stage pay (it is
//! also what sinks it when both chase the final error: 38% larger on a
//! 512 KiB JSON corpus).
//!
//! Small segments (up to `PRIOR_MAX_SEGMENT`) can additionally start the
//! model warm: it first replays one of two built-in 64 KiB prior shards —
//! text/log lines or structured data — or stays cold, whichever codes the
//! segment smallest. That is the "sharded prior": a 4 KiB file compresses
//! with the context of a large one. The choice is two bits in the payload,
//! so decoding is exact and needs nothing but the binary itself.
//!
//! Everything is integer arithmetic and tables built by integer
//! interpolation: an archive encoded on one machine decodes bit-identically
//! on any other.

use crate::cm::{Decoder, Encoder, P_SCALE, build_stretch, hash_order, hash6, squash};
use anyhow::{Result, bail};

/// Context models, by the number of previous bytes they condition on.
const ORDERS: [usize; 8] = [0, 1, 2, 3, 4, 5, 6, 12];
/// Context models.
const NC: usize = ORDERS.len();
/// Stage-1 mixer inputs: contexts plus the match model.
const N: usize = NC + 1;
/// Stage-1 mixers.
const NMIX: usize = 2;
/// Match position table, as 2^bits.
const MTBITS: usize = 20;
const MTAB: usize = 1 << MTBITS;
/// Match verification: how many bytes back the model checks.
const VERIFY: usize = 64;
const MINLEN: usize = 6;
/// Match-state table: bucket(match_len) * 2 + expected bit. The verify cap
/// keeps bucket at 64, so 65 buckets * 2.
const MT_STATE: usize = 130;

/// The built-in prior shards (see scripts/gen-prior.py).
const SHARDS: [&[u8]; 2] = [
    include_bytes!("prior/shard-text.bin"),
    include_bytes!("prior/shard-struct.bin"),
];
/// Segments up to this size try the prior shards; above it the model is
/// warm from its own bytes alone. Measured: the prior pays up to a few
/// hundred KiB and is noise above that.
const PRIOR_MAX_SEGMENT: usize = 256 << 10;

/// Match-state bucket: exact below 64, coarse above (the cap keeps it at 64).
fn mbucket(len: usize) -> usize {
    if len < 64 {
        len
    } else {
        64 + (len >> 7).min(15)
    }
}

// ----------------------------------------------------------- predictor

pub struct Cm2 {
    tsize: usize,
    t: Vec<u16>,
    ctx: [u32; NC],
    idx: [usize; NC],
    st: [i32; N],
    /// Stage-1 weights: [mixer][selector][input].
    w: Vec<i32>,
    /// Stage-2 weights: [selector][stage-1 prediction].
    v: Vec<i32>,
    /// Per-mixer selector: [0] follows the byte being coded, [1] is fixed
    /// per byte (a 2-byte history hash).
    sel: [usize; NMIX],
    mix_ctx: usize,
    pm: i32,
    /// Stretched stage-1 predictions, kept for the update.
    st2: [i32; NMIX],
    p1: [i32; NMIX],
    apm: Vec<u16>,
    apm_i: usize,
    apm_w: i32,
    hist: u64,
    c0: u32,
    bp: u32,
    stretch: Vec<i16>,

    // match model
    mtab: Vec<u32>,
    match_ptr: usize,
    match_len: u32,
    match_byte: u8,
    mt: Vec<u16>,
    mt_i: usize,
}

impl Cm2 {
    fn new(bits: usize) -> Self {
        let tsize = 1usize << bits.clamp(16, 24);
        let stretch = build_stretch();
        let w = vec![1 << 14; NMIX * 256 * N];
        let v = vec![1 << 14; 256 * NMIX];
        let mut apm = vec![0u16; 256 * 33];
        for c in 0..256 {
            for i in 0..33 {
                apm[c * 33 + i] = (squash((i as i32 - 16) * 128) * 16) as u16;
            }
        }
        Self {
            tsize,
            t: vec![1 << 15; NC * tsize],
            ctx: [0; NC],
            idx: [0; NC],
            st: [0; N],
            w,
            v,
            sel: [0; NMIX],
            mix_ctx: 0,
            pm: 2048,
            st2: [0; NMIX],
            p1: [0; NMIX],
            apm,
            apm_i: 0,
            apm_w: 0,
            hist: 0,
            c0: 1,
            bp: 0,
            stretch,
            mtab: vec![0; MTAB],
            match_ptr: 0,
            match_len: 0,
            match_byte: 0,
            mt: vec![1 << 15; MT_STATE],
            mt_i: 0,
        }
    }

    /// Start a byte: roll the byte contexts and update the match model.
    fn begin_byte(&mut self, hist: &[u8]) {
        let mut h = 0u64;
        for &b in hist.iter().rev().take(8).rev() {
            h = (h << 8) | b as u64;
        }
        self.hist = h;
        for (ctx, &order) in self.ctx.iter_mut().zip(&ORDERS) {
            *ctx = hash_order(self.hist, order);
        }
        self.c0 = 1;
        self.bp = 0;
        self.mix_ctx = 0;
        self.sel[0] = 0;
        self.sel[1] = if hist.len() >= 2 {
            hash2(&hist[hist.len() - 2..]) & 255
        } else {
            0
        };
        self.match_update(hist);
    }

    fn match_update(&mut self, hist: &[u8]) {
        let pos = hist.len();
        self.match_len = 0;
        self.match_ptr = 0;
        if pos >= MINLEN {
            let h = hash6(&hist[pos - MINLEN..pos]) & (MTAB - 1);
            let cand = self.mtab[h] as usize;
            if cand >= MINLEN && cand < pos {
                let mut l = 0usize;
                while l < VERIFY && cand > l && hist[cand - 1 - l] == hist[pos - 1 - l] {
                    l += 1;
                }
                if l >= MINLEN {
                    self.match_ptr = cand;
                    self.match_len = l as u32;
                    self.match_byte = hist.get(cand).copied().unwrap_or(0);
                }
            }
            self.mtab[h] = pos as u32;
        }
    }

    fn predict(&mut self) -> i32 {
        let c = self.c0;
        for i in 0..NC {
            let idx = (self.ctx[i] ^ c.wrapping_mul(0x9E37_79B1)) as usize & (self.tsize - 1);
            self.idx[i] = idx;
            let p = self.t[i * self.tsize + idx] as i32;
            self.st[i] = self.stretch[(p >> 4) as usize] as i32;
        }

        // Match model: the byte at the matched position, if it still agrees.
        {
            let expected = ((self.match_byte >> (7 - self.bp)) & 1) as usize;
            let len = self.match_len.min(VERIFY as u32) as usize;
            self.mt_i = mbucket(len) * 2 + expected;
            let mp = self.mt[self.mt_i] as i32;
            self.st[NC] = self.stretch[(mp >> 4) as usize] as i32;
        }

        // Stage 1: one mixer per selector.
        for m in 0..NMIX {
            let mut dot: i64 = 0;
            for i in 0..N {
                let wi = self.w[self.sel[m] * N + i] as i64;
                dot += wi * (self.st[i] as i64);
            }
            self.p1[m] = squash((dot >> 16) as i32).clamp(1, 4095);
        }

        // Stage 2: mix the stage-1 predictions.
        let mut dot2: i64 = 0;
        for j in 0..NMIX {
            self.st2[j] = self.stretch[self.p1[j] as usize] as i32;
            let vj = self.v[self.mix_ctx * NMIX + j] as i64;
            dot2 += vj * (self.st2[j] as i64);
        }
        let pm = squash((dot2 >> 16) as i32).clamp(1, 4095);
        self.pm = pm;

        let s = (self.stretch[pm as usize] as i32 + 2048).clamp(0, 4095);
        let w = s & 127;
        let i = (s >> 7) as usize;
        self.apm_i = self.mix_ctx * 33 + i;
        self.apm_w = w;
        let a = self.apm[self.apm_i] as i32;
        let b = self.apm[self.apm_i + 1] as i32;
        let pa = (a * (128 - w) + b * w) >> 11;
        ((pm + 3 * pa) >> 2).clamp(1, 4095)
    }

    fn update(&mut self, bit: u8) {
        let target = if bit != 0 { 1 << 16 } else { 0 };

        for i in 0..NC {
            let slot = &mut self.t[i * self.tsize + self.idx[i]];
            let p = *slot as i32;
            *slot = (p + ((target - p) >> 4)).clamp(0, 65535) as u16;
        }
        {
            let slot = &mut self.mt[self.mt_i];
            let p = *slot as i32;
            *slot = (p + ((target - p) >> 4)).clamp(0, 65535) as u16;
        }

        // Stage 2 learns from the final error.
        let err = (if bit != 0 { P_SCALE } else { 0 }) - self.pm;
        for j in 0..NMIX {
            let wi = self.mix_ctx * NMIX + j;
            let nw = self.v[wi] + ((self.st2[j] * err) >> 9);
            self.v[wi] = nw.clamp(-(1 << 20), 1 << 20);
        }
        // Each stage-1 mixer learns from its own prediction: with the final
        // error instead, both mixers chase the same signal and the pair
        // measures far worse than a single mixer.
        for m in 0..NMIX {
            let e = (if bit != 0 { P_SCALE } else { 0 }) - self.p1[m];
            for i in 0..N {
                let wi = self.sel[m] * N + i;
                let nw = self.w[wi] + ((self.st[i] * e) >> 9);
                self.w[wi] = nw.clamp(-(1 << 20), 1 << 20);
            }
        }

        {
            let w = self.apm_w;
            let a = &mut self.apm[self.apm_i];
            let na = *a as i32 + (((target - *a as i32) * (128 - w)) >> 13);
            *a = na.clamp(0, 65535) as u16;
            let b = &mut self.apm[self.apm_i + 1];
            let nb = *b as i32 + (((target - *b as i32) * w) >> 13);
            *b = nb.clamp(0, 65535) as u16;
        }

        // A mismatch kills the match for the rest of this byte.
        if self.match_len > 0 {
            let expected = (self.match_byte >> (7 - self.bp)) & 1;
            if bit != expected {
                self.match_len = 0;
            }
        }

        self.c0 = self.c0 * 2 + bit as u32;
        self.bp += 1;
        self.mix_ctx = (self.c0 & 255) as usize;
        self.sel[0] = self.mix_ctx;
    }
}

fn hash2(b: &[u8]) -> usize {
    let mut h = 0x1656_67b1u32;
    for &x in b {
        h = (h ^ x as u32).wrapping_mul(0x0100_0193);
    }
    h as usize
}

/// Run the model over `prior` without coding it: the state ends up as if
/// those bytes had just been decoded.
fn replay(m: &mut Cm2, prior: &[u8]) {
    for pos in 0..prior.len() {
        m.begin_byte(&prior[..pos]);
        let byte = prior[pos];
        for k in (0..8).rev() {
            let bit = (byte >> k) & 1;
            m.predict();
            m.update(bit);
        }
    }
}

// --------------------------------------------------------------- API

/// Payload head: bits 0..4 the table size (16..24), bit 5 "replayed a
/// prior shard", bit 6 which shard.
fn head(bits: usize, prior: Option<usize>) -> u8 {
    let mut b = bits as u8;
    if let Some(k) = prior {
        b |= 1 << 5;
        b |= (k as u8) << 6;
    }
    b
}

pub fn compress(src: &[u8], bits: usize) -> Vec<u8> {
    let bits = bits.clamp(16, 24);
    // Small segments try cold and both shards; the smallest output wins,
    // ties to the earlier attempt, so the choice is deterministic.
    let tries: Vec<Option<usize>> = if src.len() <= PRIOR_MAX_SEGMENT {
        vec![None, Some(0), Some(1)]
    } else {
        vec![None]
    };
    let mut best: Option<(u8, Vec<u8>)> = None;
    for prior in tries {
        let mut enc = Encoder::new();
        let mut m = Cm2::new(bits);
        if let Some(k) = prior {
            replay(&mut m, SHARDS[k]);
        }
        // History is the prior followed by what has been coded so far, so
        // matches may span the boundary.
        let plen = prior.map_or(0, |k| SHARDS[k].len());
        let mut hist: Vec<u8> = Vec::with_capacity(plen + src.len());
        if let Some(k) = prior {
            hist.extend_from_slice(SHARDS[k]);
        }
        for &byte in src {
            m.begin_byte(&hist);
            for k in (0..8).rev() {
                let bit = (byte >> k) & 1;
                let p = m.predict();
                enc.encode(bit, p);
                m.update(bit);
            }
            hist.push(byte);
        }
        let body = enc.finish();
        if best.as_ref().is_none_or(|(_, b)| body.len() < b.len()) {
            best = Some((head(bits, prior), body));
        }
    }
    let (b, body) = best.unwrap_or((head(bits, None), Vec::new()));
    let mut out = vec![b];
    out.extend_from_slice(&body);
    out
}

pub fn decompress(src: &[u8], len: usize) -> Result<Vec<u8>> {
    let h = *src
        .first()
        .ok_or_else(|| anyhow::anyhow!("cm2: empty input"))?;
    let bits = (h & 0x1f) as usize;
    if !(16..=24).contains(&bits) {
        bail!("cm2: bad table size {bits}");
    }
    let has_prior = h & (1 << 5) != 0;
    let shard = (h >> 6) as usize;
    if has_prior && shard >= SHARDS.len() {
        bail!("cm2: bad prior shard {shard}");
    }
    let src = &src[1..];
    if src.is_empty() && len > 0 {
        bail!("cm2: empty input");
    }
    let mut dec = Decoder::new(src);
    let mut m = Cm2::new(bits);
    if has_prior {
        replay(&mut m, SHARDS[shard]);
    }
    // History keeps the prior in view, exactly as on the encoding side.
    let mut hist: Vec<u8> =
        Vec::with_capacity(if has_prior { SHARDS[shard].len() } else { 0 } + len);
    if has_prior {
        hist.extend_from_slice(SHARDS[shard]);
    }
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        m.begin_byte(&hist);
        let mut byte = 0u8;
        for _ in 0..8 {
            let p = m.predict();
            let bit = dec.decode(p);
            m.update(bit);
            byte = (byte << 1) | bit;
        }
        out.push(byte);
        hist.push(byte);
        // The encoder writes every byte the decoder reads. Reading past the
        // end means the length claim is false: stop instead of modelling
        // zeros for as long as the claim says.
        if dec.overrun() {
            bail!("cm2: stream ends before the claimed length");
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Log-shaped text, the shape the text shard was generated from.
    fn log_like(lines: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for i in 0..lines {
            let day = i % 28 + 1;
            let h = i % 24;
            let s = i % 8;
            out.extend_from_slice(
                format!(
                    "2026-01-{day:02}T{h:02}:00:00.000Z  INFO  [svc-api-{s:02}] request_id={:08x} method=GET path=/v1/items status=200 duration_ms={}\n",
                    (i as u32).wrapping_mul(2654435761),
                    i % 900 + 1
                )
                .as_bytes(),
            );
        }
        out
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
    fn empty_roundtrip() {
        let e = compress(&[], 18);
        assert_eq!(decompress(&e, 0).unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn text_roundtrip_and_beats_store() {
        let data = "the quick brown fox jumps over the lazy dog\n".repeat(500);
        let e = compress(data.as_bytes(), 18);
        assert_eq!(decompress(&e, data.len()).unwrap(), data.as_bytes());
        assert!(e.len() < data.len() / 4, "cm2 should compress text well");
    }

    #[test]
    fn random_roundtrip_and_no_expansion() {
        let data = noise(40_000);
        let e = compress(&data, 18);
        assert_eq!(decompress(&e, data.len()).unwrap(), data);
        assert!(e.len() < data.len() + data.len() / 100);
    }

    #[test]
    fn log_like_text_picks_a_prior_and_compresses() {
        let data = log_like(40);
        assert!(data.len() < PRIOR_MAX_SEGMENT);
        let e = compress(&data, 18);
        assert_eq!(decompress(&e, data.len()).unwrap(), data);
        // Shard-shaped data must take the warm path, and take it well.
        assert_ne!(e[0] & (1 << 5), 0, "expected a prior shard to win");
        assert!(e.len() < data.len() / 4);
    }

    #[test]
    fn deterministic() {
        let data = log_like(20);
        assert_eq!(compress(&data, 18), compress(&data, 18));
    }
}
