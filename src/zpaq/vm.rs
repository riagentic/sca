//! The ZPAQL machine, as far as context programs need it.

use anyhow::{Result, bail};

/// Steps one byte may take. The models here need at most a few hundred.
const MAX_STEPS: usize = 4096;

pub struct Vm {
    code: Vec<u8>,
    a: u32,
    b: u32,
    c: u32,
    d: u32,
    f: bool,
    r: [u32; 256],
    /// Byte memory; the length is a power of two.
    m: Vec<u8>,
    /// Word memory, where the program leaves the contexts.
    pub h: Vec<u32>,
}

impl Vm {
    pub fn new(code: &[u8], hbits: u8, mbits: u8) -> Self {
        Vm {
            code: code.to_vec(),
            a: 0,
            b: 0,
            c: 0,
            d: 0,
            f: false,
            r: [0; 256],
            m: vec![0; 1 << mbits],
            h: vec![0; 1 << hbits],
        }
    }

    fn mi(&self, at: u32) -> usize {
        at as usize & (self.m.len() - 1)
    }

    fn hi(&self) -> usize {
        self.d as usize & (self.h.len() - 1)
    }

    /// Operand or target number: A B C D *B *C *D.
    fn get(&self, n: u8) -> u32 {
        match n {
            0 => self.a,
            1 => self.b,
            2 => self.c,
            3 => self.d,
            4 => self.m[self.mi(self.b)] as u32,
            5 => self.m[self.mi(self.c)] as u32,
            _ => self.h[self.hi()],
        }
    }

    fn set(&mut self, n: u8, v: u32) {
        match n {
            0 => self.a = v,
            1 => self.b = v,
            2 => self.c = v,
            3 => self.d = v,
            4 => {
                let i = self.mi(self.b);
                self.m[i] = v as u8;
            }
            5 => {
                let i = self.mi(self.c);
                self.m[i] = v as u8;
            }
            _ => {
                let i = self.hi();
                self.h[i] = v;
            }
        }
    }

    /// Run the program on one byte of data.
    pub fn run(&mut self, input: u32) -> Result<()> {
        self.a = input;
        let mut pc = 0usize;
        for _ in 0..MAX_STEPS {
            let Some(&op) = self.code.get(pc) else {
                bail!("zpaq: program runs past its end");
            };
            pc += 1;
            // Operations with a constant, jumps and register moves.
            let mut arg = || {
                let v = self.code.get(pc).copied().unwrap_or(0);
                pc += 1;
                v as u32
            };
            let (group, x) = (op >> 3, op & 7);
            match op {
                56 => return Ok(()),
                59 => {
                    let v = self.a.wrapping_add(self.get(4)).wrapping_add(512);
                    self.a = v.wrapping_mul(773);
                }
                60 => {
                    let v = self.get(6).wrapping_add(self.a).wrapping_add(512);
                    self.set(6, v.wrapping_mul(773));
                }
                39 | 47 | 63 => {
                    let n = arg();
                    if op == 63 || self.f == (op == 39) {
                        pc = (pc + ((n as usize + 128) & 255)).wrapping_sub(128);
                    }
                }
                55 => {
                    let n = arg();
                    self.r[n as usize] = self.a;
                }
                255 => pc = (arg() + 256 * arg()) as usize,
                0..=31 if x == 7 => {
                    let n = arg();
                    self.set(group, self.r[n as usize]);
                }
                0..=54 => {
                    let v = self.get(group);
                    match x {
                        0 if op != 0 => {
                            let a = self.a;
                            // Only the low byte of A is swapped with a byte.
                            if group == 4 || group == 5 {
                                self.a = a & !255 | v;
                            } else {
                                self.a = v;
                            }
                            self.set(group, a);
                        }
                        1 => self.set(group, v.wrapping_add(1)),
                        2 => self.set(group, v.wrapping_sub(1)),
                        3 => self.set(group, !v),
                        4 => self.set(group, 0),
                        _ => bail!("zpaq: invalid instruction {op}"),
                    }
                }
                64..=119 => {
                    let v = if x == 7 { arg() } else { self.get(x) };
                    self.set(group - 8, v);
                }
                128..=239 => {
                    let v = if x == 7 { arg() } else { self.get(x) };
                    let a = self.a;
                    match group - 16 {
                        0 => self.a = a.wrapping_add(v),
                        1 => self.a = a.wrapping_sub(v),
                        2 => self.a = a.wrapping_mul(v),
                        3 => self.a = a.checked_div(v).unwrap_or(0),
                        4 => self.a = a.checked_rem(v).unwrap_or(0),
                        5 => self.a = a & v,
                        6 => self.a = a & !v,
                        7 => self.a = a | v,
                        8 => self.a = a ^ v,
                        9 => self.a = a << (v & 31),
                        10 => self.a = a >> (v & 31),
                        11 => self.f = a == v,
                        12 => self.f = a < v,
                        _ => self.f = a > v,
                    }
                }
                _ => bail!("zpaq: invalid instruction {op}"),
            }
        }
        bail!("zpaq: program does not stop")
    }
}
