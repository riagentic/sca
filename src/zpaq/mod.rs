//! ZPAQ: context mixing in a public format.
//!
//! An engine payload is one complete ZPAQ level 1 block, as the standard
//! describes it and any ZPAQ decoder reads it. The block starts with the model
//! it was coded with: a list of components and a small program (ZPAQL) that
//! computes their contexts. The encoder writes the models of `model.rs`.
//!
//! The format and the tables are those of libzpaq by Matt Mahoney, which is in
//! the public domain. This is a port of the parts that are needed, without its
//! run-time code generation: a hostile archive meets bounds-checked code, a
//! memory limit and a step limit.

mod model;
mod predictor;
mod vm;

use anyhow::{Context, Result, bail};
use model::Model;
use predictor::Predictor;

/// `zPQ`, level 1 (modelled data only), ZPAQL type 1.
const BLOCK: [u8; 5] = *b"zPQ\x01\x01";
/// Segment start, empty file name, empty comment, reserved zero.
const SEGMENT: [u8; 4] = [1, 0, 0, 0];
/// End of the coded data, no checksum, end of the block. sca checks every
/// file itself.
const END: [u8; 6] = [0, 0, 0, 0, 254, 255];

struct Encoder {
    low: u32,
    high: u32,
    out: Vec<u8>,
}

impl Encoder {
    /// Code `bit`, where a 1 has probability `p` / 65536.
    fn encode(&mut self, bit: u32, p: u32) {
        let range = (self.high - self.low) as u64;
        let mid = self.low + ((range * p as u64) >> 16) as u32;
        if bit != 0 {
            self.high = mid;
        } else {
            self.low = mid + 1;
        }
        while (self.high ^ self.low) < 1 << 24 {
            self.out.push((self.high >> 24) as u8);
            self.high = self.high << 8 | 255;
            self.low <<= 8;
            // Never four zero bytes in a row: those end the data.
            self.low += (self.low == 0) as u32;
        }
    }

    fn byte(&mut self, model: &mut Predictor, byte: u8) -> Result<()> {
        self.encode(0, 0);
        for i in (0..8).rev() {
            let bit = (byte >> i & 1) as u32;
            self.encode(bit, model.predict() * 2 + 1);
            model.update(bit)?;
        }
        Ok(())
    }
}

/// `level` 4 is quick, 5 is thorough: the models libzpaq uses for its levels.
pub fn compress(src: &[u8], level: i32) -> Result<Vec<u8>> {
    let header = model::build(level, src);
    let mut model = Predictor::new(Model::parse(&header)?.0)?;
    let mut e = Encoder {
        low: 1,
        high: u32::MAX,
        out: [&BLOCK[..], &header, &SEGMENT].concat(),
    };
    // The first decoded byte names the post-processor: none.
    e.byte(&mut model, 0)?;
    for &b in src {
        e.byte(&mut model, b)?;
    }
    e.encode(1, 0);
    e.out.extend_from_slice(&END);
    Ok(e.out)
}

struct Decoder<'a> {
    low: u32,
    high: u32,
    curr: u32,
    src: std::slice::Iter<'a, u8>,
}

impl Decoder<'_> {
    fn decode(&mut self, p: u32) -> Result<u32> {
        if self.curr < self.low || self.curr > self.high {
            bail!("zpaq: corrupt data");
        }
        let range = (self.high - self.low) as u64;
        let mid = self.low + ((range * p as u64) >> 16) as u32;
        let bit = (self.curr <= mid) as u32;
        if bit != 0 {
            self.high = mid;
        } else {
            self.low = mid + 1;
        }
        while (self.high ^ self.low) < 1 << 24 {
            self.high = self.high << 8 | 255;
            self.low <<= 8;
            self.low += (self.low == 0) as u32;
            let next = *self.src.next().context("zpaq: data ends too early")?;
            self.curr = self.curr << 8 | next as u32;
        }
        Ok(bit)
    }

    /// The next byte, or `None` at the end of the data.
    fn byte(&mut self, model: &mut Predictor) -> Result<Option<u8>> {
        if self.decode(0)? != 0 {
            return Ok(None);
        }
        let mut c = 0;
        for _ in 0..8 {
            let bit = self.decode(model.predict() * 2 + 1)?;
            model.update(bit)?;
            c = c << 1 | bit;
        }
        Ok(Some(c as u8))
    }
}

/// Decode one block that holds `len` bytes.
pub fn decompress(src: &[u8], len: usize) -> Result<Vec<u8>> {
    let src = src.strip_prefix(&BLOCK).context("zpaq: not a block")?;
    let (model, used) = Model::parse(src)?;
    let src = src[used..]
        .strip_prefix(&SEGMENT)
        .context("zpaq: unexpected segment header")?;
    let mut d = Decoder {
        low: 1,
        high: u32::MAX,
        curr: 0,
        src: src.iter(),
    };
    for _ in 0..4 {
        d.curr = d.curr << 8 | *d.src.next().context("zpaq: no data")? as u32;
    }
    let mut model = Predictor::new(model)?;
    if d.byte(&mut model)? != Some(0) {
        bail!("zpaq: post-processing is not supported");
    }
    let mut out = Vec::with_capacity(len);
    while let Some(b) = d.byte(&mut model)? {
        if out.len() == len {
            bail!("zpaq: holds more than the container says");
        }
        out.push(b);
    }
    Ok(out)
}
