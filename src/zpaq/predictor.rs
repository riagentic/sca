//! Predicts the next bit from a model's components and learns from it.

use super::model::{Model, Part};
use super::vm::Vm;
use anyhow::Result;

/// libzpaq's tables: next state (1024 bytes), run lengths of the positive half
/// of `stretch` (712 bytes), the middle of `squash` (1344 u16).
const TABLES: &[u8; 4424] = include_bytes!("tables.bin");

struct Tables {
    /// Next bit-history state after a 0 and a 1, then the counts of both.
    next: [[u8; 4]; 256],
    squash: Vec<u16>,
    stretch: Vec<i16>,
    /// Adaptation rate by count.
    rate: [i32; 1024],
}

impl Tables {
    fn new() -> Self {
        let mut next = [[0; 4]; 256];
        next.copy_from_slice(&TABLES.as_chunks().0[..256]);
        let mut squash = vec![0u16; 1376];
        let words = TABLES[1736..].as_chunks().0;
        squash.extend(words.iter().map(|b| u16::from_le_bytes(*b)));
        squash.resize(4096, 32767);
        let upper: Vec<i16> = (0..712)
            .flat_map(|i| std::iter::repeat_n(i as i16, TABLES[1024 + i] as usize))
            .collect();
        let stretch = upper.iter().rev().map(|&v| -v).chain(upper.iter().copied());
        Tables {
            next,
            squash,
            stretch: stretch.collect(),
            rate: std::array::from_fn(|i| (1 << 17) / (i as i32 * 2 + 3) * 2),
        }
    }

    /// Probability (15 bits) of a logit in -2048..2048.
    fn squash(&self, x: i32) -> i32 {
        self.squash[(x + 2048) as usize & 4095] as i32
    }

    fn stretch(&self, p: u32) -> i32 {
        self.stretch[p as usize & 32767] as i32
    }

    /// The first guess for a bit history: 23 bits.
    fn initial(&self, state: usize) -> u32 {
        let [_, _, zeros, ones] = self.next[state].map(|v| v as u32);
        ((ones * 2 + 1) << 22) / (zeros + ones + 1)
    }
}

/// Bit histories in rows of 16: a check byte, then one slot per partial nibble.
struct Histories {
    rows: Vec<u8>,
    bits: u32,
    row: usize,
}

impl Histories {
    fn new(bits: u8) -> Self {
        let bits = bits as u32 + 2;
        Histories {
            rows: vec![0; 16 << bits],
            bits,
            row: 0,
        }
    }

    /// Find the row of a context, or take over the least used of three.
    fn select(&mut self, cxt: u32) {
        let check = (cxt >> self.bits) as u8;
        let first = (cxt as usize).wrapping_mul(16) & (self.rows.len() - 16);
        let tries = [first, first ^ 16, first ^ 32];
        if let Some(&hit) = tries.iter().find(|&&r| self.rows[r] == check) {
            self.row = hit;
            return;
        }
        let [a, b, c] = tries.map(|r| self.rows[r + 1]);
        self.row = if a <= b && a <= c {
            tries[0]
        } else if b < c {
            tries[1]
        } else {
            tries[2]
        };
        self.rows[self.row..self.row + 16].fill(0);
        self.rows[self.row] = check;
    }

    fn slot(&mut self, nibble: usize) -> &mut u8 {
        &mut self.rows[self.row + (nibble & 15)]
    }
}

enum State {
    Cons,
    Cm {
        cells: Vec<u32>,
        limit: u32,
        at: usize,
    },
    Icm {
        hist: Histories,
        cells: Vec<u32>,
        at: usize,
    },
    Match {
        index: Vec<u32>,
        buf: Vec<u8>,
        len: u32,
        back: u32,
        guess: u32,
        pos: usize,
        bit: u32,
    },
    Avg {
        j: usize,
        k: usize,
        weight: i32,
    },
    Mix2 {
        weights: Vec<u16>,
        j: usize,
        k: usize,
        rate: i32,
        mask: u32,
        at: usize,
    },
    Mix {
        weights: Vec<i32>,
        j: usize,
        m: usize,
        rate: i32,
        mask: u32,
        at: usize,
    },
    Isse {
        hist: Histories,
        weights: Vec<[i32; 2]>,
        j: usize,
        at: usize,
    },
    Sse {
        cells: Vec<u32>,
        j: usize,
        limit: u32,
        at: usize,
    },
}

pub struct Predictor {
    t: Tables,
    vm: Vm,
    parts: Vec<State>,
    /// Prediction of each component, as a logit.
    p: Vec<i32>,
    /// Context of each component for this byte.
    h: Vec<u32>,
    /// The bits of this byte so far, after a leading 1.
    c8: u32,
    /// The same, split into nibbles for the history rows.
    nibbles: u32,
}

fn clamp2k(x: i32) -> i32 {
    x.clamp(-2048, 2047)
}

fn clamp512k(x: i32) -> i32 {
    x.clamp(-(1 << 19), (1 << 19) - 1)
}

/// Move a 22-bit probability with a 10-bit count towards `bit`.
fn train(cell: &mut u32, bit: i32, limit: u32, rate: &[i32; 1024]) {
    let count = *cell & 1023;
    let error = bit * 32767 - (*cell >> 17) as i32;
    let step = error.wrapping_mul(rate[count as usize]) & -1024;
    *cell = cell
        .wrapping_add(step as u32)
        .wrapping_add((count < limit) as u32);
}

impl Predictor {
    pub fn new(model: Model) -> Result<Self> {
        let t = Tables::new();
        let n = model.parts.len();
        let mut p = vec![0; n];
        let parts = model
            .parts
            .iter()
            .enumerate()
            .map(|(i, part)| match *part {
                Part::Cons { value } => {
                    p[i] = (value as i32 - 128) * 4;
                    State::Cons
                }
                Part::Cm { bits, limit } => State::Cm {
                    cells: vec![1 << 31; 1 << bits],
                    limit: limit as u32 * 4,
                    at: 0,
                },
                Part::Icm { bits } => State::Icm {
                    hist: Histories::new(bits),
                    cells: (0..256).map(|s| t.initial(s)).collect(),
                    at: 0,
                },
                Part::Match { index, buf } => {
                    let mut buf = vec![0; 1 << buf];
                    buf[0] = 1;
                    State::Match {
                        index: vec![0; 1 << index],
                        buf,
                        len: 0,
                        back: 0,
                        guess: 0,
                        pos: 0,
                        bit: 0,
                    }
                }
                Part::Avg { j, k, weight } => State::Avg {
                    j: j as usize,
                    k: k as usize,
                    weight: weight as i32,
                },
                Part::Mix2 {
                    bits,
                    j,
                    k,
                    rate,
                    mask,
                } => State::Mix2 {
                    weights: vec![32768; 1 << bits],
                    j: j as usize,
                    k: k as usize,
                    rate: rate as i32,
                    mask: mask as u32,
                    at: 0,
                },
                Part::Mix {
                    bits,
                    j,
                    m,
                    rate,
                    mask,
                } => State::Mix {
                    weights: vec![65536 / m as i32; (m as usize) << bits],
                    j: j as usize,
                    m: m as usize,
                    rate: rate as i32,
                    mask: mask as u32,
                    at: 0,
                },
                Part::Isse { bits, j } => State::Isse {
                    hist: Histories::new(bits),
                    weights: (0..256)
                        .map(|s| [1 << 15, clamp512k(t.stretch(t.initial(s) >> 8) * 1024)])
                        .collect(),
                    j: j as usize,
                    at: 0,
                },
                Part::Sse {
                    bits,
                    j,
                    start,
                    limit,
                } => State::Sse {
                    cells: (0..32usize << bits)
                        .map(|i| {
                            let p = t.squash((i as i32 & 31) * 64 - 992);
                            (p as u32) << 17 | start as u32
                        })
                        .collect(),
                    j: j as usize,
                    limit: limit as u32 * 4,
                    at: 0,
                },
            })
            .collect();
        Ok(Predictor {
            t,
            vm: Vm::new(model.code, model.hbits, model.mbits),
            parts,
            p,
            h: vec![0; n],
            c8: 1,
            nibbles: 1,
        })
    }

    /// Probability that the next bit is 1, in 15 bits.
    pub fn predict(&mut self) -> u32 {
        let Predictor {
            t,
            parts,
            p,
            h,
            c8,
            nibbles,
            ..
        } = self;
        let (c8, nibbles) = (*c8, *nibbles);
        let new_row = c8 == 1 || c8 & 0xf0 == 16;
        for (i, part) in parts.iter_mut().enumerate() {
            let cxt = h[i];
            p[i] = match part {
                State::Cons => p[i],
                State::Cm { cells, at, .. } => {
                    *at = (cxt ^ nibbles) as usize & (cells.len() - 1);
                    t.stretch(cells[*at] >> 17)
                }
                State::Icm { hist, cells, at } => {
                    if new_row {
                        hist.select(cxt.wrapping_add(16 * c8));
                    }
                    *at = *hist.slot(nibbles as usize) as usize;
                    t.stretch(cells[*at] >> 8)
                }
                State::Match {
                    buf,
                    len,
                    back,
                    guess,
                    pos,
                    bit,
                    ..
                } => {
                    if *len == 0 {
                        0
                    } else {
                        let at = pos.wrapping_sub(*back as usize) & (buf.len() - 1);
                        *guess = (buf[at] >> (7 - *bit) & 1) as u32;
                        let odds = 2048 / *len as i32 * (1 - 2 * *guess as i32);
                        t.stretch((odds & 32767) as u32)
                    }
                }
                State::Avg { j, k, weight } => (p[*j] * *weight + p[*k] * (256 - *weight)) >> 8,
                State::Mix2 {
                    weights,
                    j,
                    k,
                    mask,
                    at,
                    ..
                } => {
                    *at = cxt.wrapping_add(c8 & *mask) as usize & (weights.len() - 1);
                    let w = weights[*at] as i32;
                    (w * p[*j] + (65536 - w) * p[*k]) >> 16
                }
                State::Mix {
                    weights,
                    j,
                    m,
                    mask,
                    at,
                    ..
                } => {
                    let rows = weights.len() / *m;
                    *at = (cxt.wrapping_add(c8 & *mask) as usize & (rows - 1)) * *m;
                    let row = &weights[*at..*at + *m];
                    let inputs = &p[*j..*j + *m];
                    let dot: i32 = row.iter().zip(inputs).map(|(w, p)| (w >> 8) * p).sum();
                    clamp2k(dot >> 8)
                }
                State::Isse {
                    hist,
                    weights,
                    j,
                    at,
                } => {
                    if new_row {
                        hist.select(cxt.wrapping_add(16 * c8));
                    }
                    *at = *hist.slot(nibbles as usize) as usize;
                    let [a, b] = weights[*at];
                    clamp2k((a * p[*j] + b * 64) >> 16)
                }
                State::Sse { cells, j, at, .. } => {
                    let row = cxt.wrapping_add(c8).wrapping_mul(32) as usize & (cells.len() - 1);
                    let x = (p[*j] + 992).clamp(0, 1983) as usize;
                    let (cell, weight) = (row + (x >> 6), x as u32 & 63);
                    *at = cell + (weight >> 5) as usize;
                    let (a, b) = (cells[cell] >> 10, cells[cell + 1] >> 10);
                    t.stretch((a * (64 - weight) + b * weight) >> 13)
                }
            };
        }
        t.squash(p[p.len() - 1]) as u32
    }

    pub fn update(&mut self, bit: u32) -> Result<()> {
        let Predictor {
            t,
            parts,
            p,
            h,
            nibbles,
            ..
        } = self;
        let y = bit as i32;
        for (i, part) in parts.iter_mut().enumerate() {
            match part {
                State::Cons | State::Avg { .. } => {}
                State::Cm { cells, limit, at }
                | State::Sse {
                    cells, limit, at, ..
                } => train(&mut cells[*at], y, *limit, &t.rate),
                State::Icm { hist, cells, at } => {
                    *hist.slot(*nibbles as usize) = t.next[*at][bit as usize];
                    let cell = &mut cells[*at];
                    let step = (y * 32767 - (*cell >> 8) as i32) >> 2;
                    *cell = cell.wrapping_add(step as u32);
                }
                State::Match {
                    index,
                    buf,
                    len,
                    back,
                    guess,
                    pos,
                    bit: at,
                } => {
                    if *guess != bit {
                        *len = 0;
                    }
                    let mask = buf.len() - 1;
                    buf[*pos] = buf[*pos] << 1 | bit as u8;
                    *at += 1;
                    if *at == 8 {
                        *at = 0;
                        *pos = (*pos + 1) & mask;
                        let slot = h[i] as usize & (index.len() - 1);
                        if *len == 0 {
                            *back = (*pos as u32).wrapping_sub(index[slot]);
                            let far = *back as usize;
                            if far & mask != 0 {
                                let byte = |d: usize| buf[pos.wrapping_sub(d) & mask];
                                while *len < 255
                                    && byte(*len as usize + 1) == byte(*len as usize + far + 1)
                                {
                                    *len += 1;
                                }
                            }
                        } else if *len < 255 {
                            *len += 1;
                        }
                        index[slot] = *pos as u32;
                    }
                }
                State::Mix2 {
                    weights,
                    j,
                    k,
                    rate,
                    at,
                    ..
                } => {
                    let err = ((y * 32767 - t.squash(p[i])) * *rate) >> 5;
                    let w = weights[*at] as i32 + ((err * (p[*j] - p[*k]) + (1 << 12)) >> 13);
                    weights[*at] = w.clamp(0, 65535) as u16;
                }
                State::Mix {
                    weights,
                    j,
                    m,
                    rate,
                    at,
                    ..
                } => {
                    let err = ((y * 32767 - t.squash(p[i])) * *rate) >> 4;
                    let inputs = &p[*j..*j + *m];
                    for (w, p) in weights[*at..*at + *m].iter_mut().zip(inputs) {
                        *w = clamp512k(*w + ((err.wrapping_mul(*p).wrapping_add(1 << 12)) >> 13));
                    }
                }
                State::Isse {
                    hist,
                    weights,
                    j,
                    at,
                } => {
                    let err = y * 32767 - t.squash(p[i]);
                    let [a, b] = &mut weights[*at];
                    *a = clamp512k(*a + ((err * p[*j] + (1 << 12)) >> 13));
                    *b = clamp512k(*b + ((err + 16) >> 5));
                    *hist.slot(*nibbles as usize) = t.next[*at][bit as usize];
                }
            }
        }
        self.c8 = self.c8 << 1 | bit;
        if self.c8 >= 256 {
            self.vm.run(self.c8 - 256)?;
            self.c8 = 1;
            self.nibbles = 1;
            let mask = self.vm.h.len() - 1;
            for (i, h) in self.h.iter_mut().enumerate() {
                *h = self.vm.h[i & mask];
            }
        } else if (16..32).contains(&self.c8) {
            self.nibbles = (self.nibbles & 15) << 5 | bit << 4 | 1;
        } else {
            self.nibbles = self.nibbles & 0x1f0 | (self.nibbles << 1 | bit) & 15;
        }
        Ok(())
    }
}
