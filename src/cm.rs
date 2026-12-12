//! `sca-cm`: a compact context-mixing engine.
//!
//! Eight byte-level context models (orders 0–6 and 12) plus a match model feed a
//! logistic mixer, which feeds an adaptive probability map. The bit is coded
//! with a 12-bit binary arithmetic coder.
//!
//! Everything is integer arithmetic and tables built by integer interpolation:
//! an archive encoded on one machine decodes bit-identically on any other.
//! That rules out `f64` in the predictor on purpose.

use anyhow::{Result, bail};

/// Context models, by the number of previous bytes they condition on.
const ORDERS: [usize; 8] = [0, 1, 2, 3, 4, 5, 6, 12];
/// Context models plus the match model.
const N: usize = ORDERS.len() + 1;
const MN: usize = N - 1;
/// Counters per context model, as 2^bits. The caller picks the size.
const MTBITS: usize = 20;
const MTAB: usize = 1 << MTBITS;

/// 12-bit probability scale.
pub(crate) const P_SCALE: i32 = 1 << 12;

// ---------------------------------------------------------------- coding

pub(crate) struct Encoder {
    x1: u32,
    x2: u32,
    out: Vec<u8>,
}

impl Encoder {
    pub(crate) fn new() -> Self {
        Self {
            x1: 0,
            x2: 0xffff_ffff,
            out: Vec::new(),
        }
    }

    pub(crate) fn encode(&mut self, bit: u8, p: i32) {
        let range = self.x2 - self.x1;
        let p = p.clamp(1, 4095) as u32;
        let xmid = self.x1 + ((range >> 12) * p) + (((range & 0xfff) * p) >> 12);
        if bit != 0 {
            self.x2 = xmid;
        } else {
            self.x1 = xmid + 1;
        }
        while (self.x1 ^ self.x2) & 0xff00_0000 == 0 {
            self.out.push((self.x2 >> 24) as u8);
            self.x1 <<= 8;
            self.x2 = (self.x2 << 8) | 255;
        }
    }

    pub(crate) fn finish(mut self) -> Vec<u8> {
        for _ in 0..4 {
            self.out.push((self.x1 >> 24) as u8);
            self.x1 <<= 8;
        }
        self.out
    }
}

pub(crate) struct Decoder<'a> {
    x1: u32,
    x2: u32,
    x: u32,
    inp: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    pub(crate) fn new(inp: &'a [u8]) -> Self {
        let mut d = Self {
            x1: 0,
            x2: 0xffff_ffff,
            x: 0,
            inp,
            pos: 0,
        };
        for _ in 0..4 {
            d.x = (d.x << 8) | d.next() as u32;
        }
        d
    }

    fn next(&mut self) -> u8 {
        let b = self.inp.get(self.pos).copied().unwrap_or(0);
        self.pos += 1;
        b
    }

    /// True once more bytes were read than the stream holds.
    pub(crate) fn overrun(&self) -> bool {
        self.pos > self.inp.len()
    }

    pub(crate) fn decode(&mut self, p: i32) -> u8 {
        let range = self.x2 - self.x1;
        let p = p.clamp(1, 4095) as u32;
        let xmid = self.x1 + ((range >> 12) * p) + (((range & 0xfff) * p) >> 12);
        let bit = if self.x <= xmid { 1 } else { 0 };
        if bit != 0 {
            self.x2 = xmid;
        } else {
            self.x1 = xmid + 1;
        }
        while (self.x1 ^ self.x2) & 0xff00_0000 == 0 {
            self.x1 <<= 8;
            self.x2 = (self.x2 << 8) | 255;
            let b = self.next() as u32;
            self.x = (self.x << 8) | b;
        }
        bit
    }
}

// ------------------------------------------------------------ tables

/// p = sigmoid(d): d in -2047..2047 maps to 1..4095.
/// Integer-only, interpolated over 33 anchors, so it is identical everywhere.
pub(crate) fn squash(d: i32) -> i32 {
    const T: [i32; 33] = [
        1, 2, 3, 6, 10, 16, 27, 45, 73, 120, 194, 310, 488, 747, 1101, 1546, 2047, 2549, 2994,
        3348, 3607, 3785, 3901, 3975, 4024, 4050, 4068, 4079, 4085, 4089, 4092, 4093, 4094,
    ];
    if d <= -2047 {
        return 1;
    }
    if d >= 2047 {
        return 4095;
    }
    let d = d + 2048; // 1..4095
    let w = d & 127;
    let i = (d >> 7) as usize;
    (T[i] * (128 - w) + T[i + 1] * w + 64) >> 7
}

pub(crate) fn build_stretch() -> Vec<i16> {
    let mut t = vec![0i16; 4096];
    let mut pi = 0usize;
    let mut x = -2047;
    while x <= 2047 {
        let p = squash(x).clamp(0, 4095) as usize;
        let mut j = pi;
        while j <= p {
            t[j] = x as i16;
            j += 1;
        }
        pi = p + 1;
        x += 1;
    }
    while pi < 4096 {
        t[pi] = 2047;
        pi += 1;
    }
    t
}

// ----------------------------------------------------------- predictor

pub struct Cm {
    tsize: usize,
    t: Vec<u16>,
    ctx: [u32; MN],
    idx: [usize; MN],
    st: [i32; N],
    w: Vec<i32>,
    mix_ctx: usize,
    pm: i32,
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

impl Cm {
    fn new(bits: usize) -> Self {
        let tsize = 1usize << bits.clamp(16, 24);
        let stretch = build_stretch();
        let w = vec![1 << 14; 256 * N];
        let mut apm = vec![0u16; 256 * 33];
        for c in 0..256 {
            for i in 0..33 {
                apm[c * 33 + i] = (squash((i as i32 - 16) * 128) * 16) as u16;
            }
        }
        Self {
            tsize,
            t: vec![1 << 15; MN * tsize],
            ctx: [0; MN],
            idx: [0; MN],
            st: [0; N],
            w,
            mix_ctx: 0,
            pm: 2048,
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
            mt: vec![1 << 15; 128],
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
        self.match_update(hist);
    }

    fn match_update(&mut self, hist: &[u8]) {
        let pos = hist.len();
        self.match_len = 0;
        self.match_ptr = 0;
        if pos < 6 {
            return;
        }
        let h = hash6(&hist[pos - 6..pos]) & (MTAB - 1);
        let cand = self.mtab[h] as usize;
        if cand >= 6 && cand < pos {
            let mut l = 0usize;
            while l < 64 && cand > l && hist[cand - 1 - l] == hist[pos - 1 - l] {
                l += 1;
            }
            if l >= 6 {
                self.match_ptr = cand;
                self.match_len = l as u32;
                self.match_byte = hist.get(cand).copied().unwrap_or(0);
            }
        }
        self.mtab[h] = pos as u32;
    }

    fn predict(&mut self) -> i32 {
        let c = self.c0;
        let mut dot: i64 = 0;
        for i in 0..MN {
            let idx = (self.ctx[i] ^ c.wrapping_mul(0x9E37_79B1)) as usize & (self.tsize - 1);
            self.idx[i] = idx;
            let p = self.t[i * self.tsize + idx] as i32;
            let s = self.stretch[(p >> 4) as usize] as i32;
            self.st[i] = s;
            dot += (self.w[self.mix_ctx * N + i] as i64) * (s as i64);
        }

        // Match model: the byte at the matched position, if it still agrees.
        let expected = ((self.match_byte >> (7 - self.bp)) & 1) as usize;
        let len = self.match_len.min(63) as usize;
        self.mt_i = len * 2 + expected;
        let mp = self.mt[self.mt_i] as i32;
        let ms = self.stretch[(mp >> 4) as usize] as i32;
        self.st[MN] = ms;
        dot += (self.w[self.mix_ctx * N + MN] as i64) * (ms as i64);

        let pm = squash((dot >> 16) as i32).clamp(1, 4095);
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

        for i in 0..MN {
            let slot = &mut self.t[i * self.tsize + self.idx[i]];
            let p = *slot as i32;
            *slot = (p + ((target - p) >> 4)).clamp(0, 65535) as u16;
        }
        {
            let slot = &mut self.mt[self.mt_i];
            let p = *slot as i32;
            *slot = (p + ((target - p) >> 4)).clamp(0, 65535) as u16;
        }

        let err = (if bit != 0 { P_SCALE } else { 0 }) - self.pm;
        for i in 0..N {
            let wi = self.mix_ctx * N + i;
            let nw = self.w[wi] + ((self.st[i] * err) >> 9);
            self.w[wi] = nw.clamp(-(1 << 20), 1 << 20);
        }

        let w = self.apm_w;
        let a = &mut self.apm[self.apm_i];
        let na = *a as i32 + (((target - *a as i32) * (128 - w)) >> 13);
        *a = na.clamp(0, 65535) as u16;
        let b = &mut self.apm[self.apm_i + 1];
        let nb = *b as i32 + (((target - *b as i32) * w) >> 13);
        *b = nb.clamp(0, 65535) as u16;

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
    }
}

pub(crate) fn hash_order(hist: u64, k: usize) -> u32 {
    if k == 0 {
        return 0x1234_5678;
    }
    let mask = if k >= 8 {
        u64::MAX
    } else {
        (1u64 << (8 * k)) - 1
    };
    let v = (hist & mask) as u32;
    let mut h = v.wrapping_mul(0x9E37_79B1) ^ (k as u32).wrapping_mul(0x85EB_CA6B);
    h ^= h >> 15;
    h = h.wrapping_mul(0x2545_F491);
    h ^ (h >> 13)
}

pub(crate) fn hash6(b: &[u8]) -> usize {
    let mut h = 0x811c_9dc5u32;
    for &x in b {
        h = (h ^ x as u32).wrapping_mul(0x0100_0193);
    }
    h as usize
}

// --------------------------------------------------------------- API

pub fn compress(src: &[u8], bits: usize) -> Vec<u8> {
    let bits = bits.clamp(16, 24);
    let mut enc = Encoder::new();
    let mut m = Cm::new(bits);
    for pos in 0..src.len() {
        m.begin_byte(&src[..pos]);
        let byte = src[pos];
        for k in (0..8).rev() {
            let bit = (byte >> k) & 1;
            let p = m.predict();
            enc.encode(bit, p);
            m.update(bit);
        }
    }
    let mut out = vec![bits as u8];
    out.extend_from_slice(&enc.finish());
    out
}

pub fn decompress(src: &[u8], len: usize) -> Result<Vec<u8>> {
    let bits = *src
        .first()
        .ok_or_else(|| anyhow::anyhow!("cm: empty input"))? as usize;
    if !(16..=24).contains(&bits) {
        bail!("cm: bad table size {bits}");
    }
    let src = &src[1..];
    if src.is_empty() && len > 0 {
        bail!("cm: empty input");
    }
    let mut dec = Decoder::new(src);
    let mut m = Cm::new(bits);
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        m.begin_byte(&out);
        let mut byte = 0u8;
        for _ in 0..8 {
            let p = m.predict();
            let bit = dec.decode(p);
            m.update(bit);
            byte = (byte << 1) | bit;
        }
        out.push(byte);
        // The encoder writes every byte the decoder reads. Reading past the
        // end means the length claim is false: stop instead of modelling
        // zeros for as long as the claim says.
        if dec.overrun() {
            bail!("cm: stream ends before the claimed length");
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(e.len() < data.len() / 4, "cm should compress text well");
    }

    #[test]
    fn random_roundtrip() {
        let mut x: u64 = 0xdead_beef_1234_5678;
        let data: Vec<u8> = (0..40_000)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        let e = compress(&data, 18);
        assert_eq!(decompress(&e, data.len()).unwrap(), data);
        assert!(e.len() < data.len() + data.len() / 100);
    }

    #[test]
    fn squash_and_stretch_agree() {
        // The map saturates at the extremes (many d share p=1 or p=4095), so
        // the inverse is only tight in the middle, as in every PAQ-family coder.
        let st = build_stretch();
        for x in (-1000..1000).step_by(37) {
            let p = squash(x).clamp(1, 4095);
            let s = st[p as usize] as i32;
            assert!((s - x).abs() <= 2, "stretch(squash({x})) = {s}");
        }
        let mut last = 0i32;
        for x in -2047..=2047 {
            let p = squash(x);
            assert!(p >= last, "squash must be monotonic at {x}");
            last = p;
        }
    }
}
