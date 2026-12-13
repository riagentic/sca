//! Models: the component list and context program at the start of a block.

use anyhow::{Context, Result, bail};

/// Bytes per component description, by type.
const SIZE: [usize; 10] = [0, 2, 3, 2, 3, 4, 6, 6, 3, 5];
/// What a hostile archive may ask for. The models of sca take 200 MiB at most.
/// A fuzzer gets tiny tables: filling big ones would take all its time.
const MAX_BITS: u8 = if cfg!(fuzzing) { 12 } else { 26 };
const MAX_MEMORY: usize = 1 << 30;

#[derive(Clone, Copy, Debug)]
pub enum Part {
    Cons {
        value: u8,
    },
    Cm {
        bits: u8,
        limit: u8,
    },
    Icm {
        bits: u8,
    },
    Match {
        index: u8,
        buf: u8,
    },
    Avg {
        j: u8,
        k: u8,
        weight: u8,
    },
    Mix2 {
        bits: u8,
        j: u8,
        k: u8,
        rate: u8,
        mask: u8,
    },
    Mix {
        bits: u8,
        j: u8,
        m: u8,
        rate: u8,
        mask: u8,
    },
    Isse {
        bits: u8,
        j: u8,
    },
    Sse {
        bits: u8,
        j: u8,
        start: u8,
        limit: u8,
    },
}

pub struct Model<'a> {
    pub hbits: u8,
    pub mbits: u8,
    pub parts: Vec<Part>,
    pub code: &'a [u8],
}

impl<'a> Model<'a> {
    /// Read and check a model; also returns how many bytes it takes.
    pub fn parse(src: &'a [u8]) -> Result<(Self, usize)> {
        let cut = || "zpaq: model is cut short";
        let size = src.first_chunk::<2>().with_context(cut)?;
        let end = 2 + u16::from_le_bytes(*size) as usize;
        let body = src.get(2..end).with_context(cut)?;
        let &[hbits, mbits, _, _, n] = body.first_chunk::<5>().with_context(cut)?;
        let mut p = 5;
        let mut memory = 0usize;
        let mut parts = Vec::with_capacity(n as usize);
        for i in 0..n {
            let kind = *body.get(p).with_context(cut)? as usize;
            let size = SIZE.get(kind).copied().unwrap_or(0);
            if size == 0 {
                bail!("zpaq: unknown component {kind}");
            }
            let a = body.get(p + 1..p + size).with_context(cut)?;
            p += size;
            let (part, bits, inputs, unit) = match kind {
                1 => (Part::Cons { value: a[0] }, 0, 0, 0),
                2 => (
                    Part::Cm {
                        bits: a[0],
                        limit: a[1],
                    },
                    a[0],
                    0,
                    4,
                ),
                3 => (Part::Icm { bits: a[0] }, a[0], 0, 64),
                4 => (
                    Part::Match {
                        index: a[0],
                        buf: a[1],
                    },
                    a[0].max(a[1]),
                    0,
                    5,
                ),
                5 => (
                    Part::Avg {
                        j: a[0],
                        k: a[1],
                        weight: a[2],
                    },
                    0,
                    a[0].max(a[1]) as u32 + 1,
                    0,
                ),
                6 => (
                    Part::Mix2 {
                        bits: a[0],
                        j: a[1],
                        k: a[2],
                        rate: a[3],
                        mask: a[4],
                    },
                    a[0],
                    a[1].max(a[2]) as u32 + 1,
                    2,
                ),
                7 => (
                    Part::Mix {
                        bits: a[0],
                        j: a[1],
                        m: a[2],
                        rate: a[3],
                        mask: a[4],
                    },
                    a[0],
                    a[1] as u32 + a[2] as u32,
                    4 * a[2] as usize,
                ),
                8 => (
                    Part::Isse {
                        bits: a[0],
                        j: a[1],
                    },
                    a[0],
                    a[1] as u32 + 1,
                    64,
                ),
                _ => (
                    Part::Sse {
                        bits: a[0],
                        j: a[1],
                        start: a[2],
                        limit: a[3],
                    },
                    a[0],
                    a[1] as u32 + 1,
                    128,
                ),
            };
            if inputs > i as u32 || (kind == 7 && a[2] == 0) {
                bail!("zpaq: component {i} reads one that comes later");
            }
            if bits > MAX_BITS {
                bail!("zpaq: component {i} is too large");
            }
            memory += unit << bits;
            parts.push(part);
        }
        if n == 0 || hbits > MAX_BITS || mbits > MAX_BITS || memory > MAX_MEMORY {
            bail!("zpaq: model is empty or too large");
        }
        if body.get(p) != Some(&0) || body.last() != Some(&0) || p + 2 > body.len() {
            bail!("zpaq: model has no end mark");
        }
        let code = &body[p + 1..body.len() - 1];
        Ok((
            Model {
                hbits,
                mbits,
                parts,
                code,
            },
            end,
        ))
    }
}

/// Bits needed to write `x`.
fn lg(x: u32) -> u32 {
    32 - x.leading_zeros()
}

/// Assembles a model. The program keeps the last 64 KiB of data in M, newest
/// byte at C, and the place each byte value was last seen in H[255..511].
struct Builder {
    /// log2 of the memory a large component may take.
    bits: u32,
    /// Bits of context the last component saw.
    seen: u32,
    n: u8,
    comp: Vec<u8>,
    code: Vec<u8>,
}

impl Builder {
    fn new(bits: u32) -> Self {
        Builder {
            bits,
            seen: 5,
            n: 0,
            comp: Vec::new(),
            // c-- *c=a a+=255 d=a *d=c
            code: vec![18, 104, 135, 255, 88, 114],
        }
    }

    fn op(&mut self, code: &[u8]) {
        self.code.extend_from_slice(code);
    }

    fn part(&mut self, bytes: &[u8]) {
        self.comp.extend_from_slice(bytes);
        self.n += 1;
    }

    /// A direct (`limit` > 0) or indirect context model over: the position
    /// modulo `period` (or, from 1000 on, the distance to the last byte that
    /// was `period` - 1000), then the bytes before it under `masks`; a mask
    /// from 1000 on skips that many bytes.
    fn context(&mut self, limit: u32, period: u32, masks: &[u32]) {
        let mut seen = 11 + if period < 256 { lg(period) } else { 6 };
        for &m in masks.iter().filter(|&&m| m < 512) {
            seen += m.count_ones() * 3 / 4;
        }
        self.seen = seen.min(self.bits);
        let n = self.n;
        if limit == 0 {
            self.part(&[3, (self.seen - 6) as u8]);
        } else {
            self.part(&[2, (self.seen - 2) as u8, (limit - 1) as u8]);
        }
        self.op(&[95, n, 52]); // d=n *d=0
        if (2..=255).contains(&period) {
            if period.is_power_of_two() {
                self.op(&[66, 175, (period - 1) as u8, 60]); // a=c a&=p-1 hashd
            } else {
                self.op(&[66, 167, period as u8, 60]); // a=c a%=p hashd
            }
        } else if (1000..=1255).contains(&period) {
            // a=255 a+=k d=a a=*d a-=c a>255 if a=255 endif d=n hashd
            let k = (period - 1000) as u8;
            self.op(&[
                71, 255, 135, k, 88, 70, 138, 239, 255, 47, 2, 71, 255, 95, n, 60,
            ]);
        }
        for (i, &m) in masks.iter().enumerate() {
            if i == 0 {
                self.op(&[74]); // b=c
            }
            match m {
                0 => {}
                255 => self.op(&[68, 60]), // a=*b hashd
                1..255 => self.op(&[68, 175, m as u8, 60]),
                _ => {
                    // a=hi a<<=8 a+=lo a+=b b=a
                    let skip = m - 1000;
                    if skip > 255 {
                        self.op(&[71, (skip >> 8) as u8, 207, 8, 135, skip as u8, 129, 72]);
                    } else {
                        self.op(&[71, skip as u8, 129, 72]);
                    }
                }
            }
            if m < 512 && i + 1 < masks.len() {
                self.op(&[9]); // b++
            }
        }
    }

    /// A chain that refines the previous component with ever longer contexts.
    fn chain(&mut self, steps: &[u32]) {
        self.op(&[95, self.n - 1, 74, 70, 25]); // d=n-1 b=c a=*d d++
        for (i, &step) in steps.iter().enumerate() {
            let last = i + 1 == steps.len();
            for j in 0..step {
                self.op(&[59]); // hash
                if !last || j + 1 < step {
                    self.op(&[9]);
                }
                self.seen += 6;
            }
            self.op(&[112]); // *d=a
            if !last {
                self.op(&[25]);
            }
            self.seen = self.seen.min(self.bits);
            self.part(&[8, (self.seen - 6) as u8, self.n - 1]);
        }
    }

    /// The longest match, found by a hash of recent bytes.
    fn matches(&mut self) {
        let n = self.n;
        self.part(&[4, (self.bits - 2) as u8, self.bits as u8]);
        self.op(&[95, n, 70, 151, 24, 133, 1, 112]); // d=n a=*d a*=24 a+=*c a++ *d=a
        self.seen = 5 + self.bits * 3 / 4;
    }

    /// The letters of the current word, whatever their case.
    fn word(&mut self) {
        let n = self.n;
        self.part(&[3, (self.bits - 6) as u8]);
        // a=*c a&=223 a-=65 a&=255 a<26 if d=n a=*d a*=20 a+=*c a++ *d=a
        // else d=n *d=0 endif
        self.op(&[69, 175, 223, 143, 65, 175, 255, 231, 26, 47, 10]);
        self.op(&[95, n, 70, 151, 20, 133, 1, 112, 63, 3, 95, n, 52]);
        self.seen = self.bits;
    }

    /// Set the context of the component to come to the newest `bits` bits of
    /// history before the current byte.
    fn history(&mut self, mut bits: u32) {
        if bits <= 8 {
            return;
        }
        self.op(&[95, self.n, 52, 74, 4]); // d=n *d=0 b=c a=0
        while bits >= 16 {
            self.op(&[207, 8, 132]); // a<<=8 a+=*b
            if bits > 16 {
                self.op(&[9]);
            }
            bits -= 8;
        }
        if bits > 8 {
            self.op(&[207, 8, 132, 215, (16 - bits) as u8]);
        }
        self.op(&[207, 8, 112]); // a<<=8 *d=a
    }

    /// Mix everything so far.
    fn mix(&mut self, bits: u32) {
        self.history(bits);
        self.part(&[7, bits as u8, 0, self.n, 24, 255]);
    }

    /// Mix the last two.
    fn mix2(&mut self, bits: u32) {
        self.history(bits);
        self.part(&[6, bits as u8, self.n - 1, self.n - 2, 24, 255]);
    }

    /// Correct the last prediction by what followed it before.
    fn refine(&mut self, bits: u32) {
        self.history(bits);
        self.part(&[9, bits as u8, self.n - 1, 32, 255]);
    }

    fn finish(mut self) -> Vec<u8> {
        self.op(&[56, 0]); // halt, end
        let mut out = vec![0, 0, 9, 16, 0, 0, self.n];
        out.extend_from_slice(&self.comp);
        out.push(0);
        out.extend_from_slice(&self.code);
        let size = (out.len() - 2) as u16;
        out[..2].copy_from_slice(&size.to_le_bytes());
        out
    }
}

/// Up to two distances at which bytes tend to repeat: the width of records.
fn periods(data: &[u8]) -> Vec<u32> {
    const MAX: usize = 1 << 12;
    let mut last = [0usize; 256];
    let mut gaps = vec![0u32; MAX];
    for (i, &b) in data.iter().enumerate() {
        let gap = i - last[b as usize];
        if gap > 0 && gap < MAX {
            gaps[gap] += 1;
        }
        last[b as usize] = i;
    }
    let mut left = data.len() as i64 - gaps[1..4].iter().map(|&g| g as i64).sum::<i64>();
    let mut found = Vec::new();
    for _ in 0..2 {
        let (mut best, mut period, mut total) = (0.0, 0, 0i64);
        for (j, &gap) in gaps.iter().enumerate().skip(5) {
            if total >= left {
                break;
            }
            let score = gap as f64 / (256.0 + (left - total) as f64);
            if score > best {
                (best, period) = (score, j);
            }
            total += gap as i64;
        }
        if period <= 4 || best <= 0.1 {
            break;
        }
        found.push(period as u32);
        left -= gaps[period] as i64;
        gaps[period] = 0;
    }
    found
}

/// The model for `data`, as the bytes that go into the block.
pub fn build(level: i32, data: &[u8]) -> Vec<u8> {
    // Tables a few times the data lose nothing to collisions. Past 8 MiB each
    // (200 MiB in all) they gain 0.3% per doubling.
    let bits = (lg(data.len() as u32) + 2).clamp(18, 23);
    build_sized(level, data, bits)
}

fn build_sized(level: i32, data: &[u8], bits: u32) -> Vec<u8> {
    let mut b = Builder::new(bits);
    if level < 5 {
        b.context(0, 0, &[]);
        b.chain(&[1, 1, 1, 1, 2]);
        b.matches();
        b.mix(8);
        return b.finish();
    }
    b.word();
    b.chain(&[1]);
    b.context(256, 0, &[]);
    b.context(0, 0, &[]);
    b.chain(&[1, 1, 1, 1, 1, 1, 2]);
    b.matches();
    for period in periods(data) {
        b.context(0, 0, &[999 + period, 255]);
        b.chain(&[1]);
        if period <= 255 {
            b.context(0, period, &[]);
            b.chain(&[1]);
        }
    }
    for masks in [&[0, 255][..], &[0, 0, 255], &[0, 0, 0, 255]] {
        b.context(0, masks.len() as u32, masks);
        b.chain(&[1]);
    }
    b.mix(8);
    b.mix(16);
    b.mix2(8);
    b.refine(19);
    b.mix2(0);
    b.finish()
}
