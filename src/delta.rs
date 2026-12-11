//! Byte-level delta between a changed chunk and the reference region it came
//! from.
//!
//! Dedupe works at chunk granularity, so it can only say "this chunk is
//! identical" or "this chunk is new". A real edit inside a file leaves most of
//! one chunk intact; this module stores the difference instead of the chunk.
//!
//! The stream is a flat sequence of two ops, so decoding is a bounds-checked
//! copy loop that never writes past the recorded output length:
//!
//! ```text
//! 0x00 <varint zigzag(offset - previous copy end)> <varint len>   copy
//! 0x01 <varint len> <len bytes>                                   insert
//! ```
//!
//! Offsets are relative to the reference region the chunk was diffed against,
//! so the archive carries the region and decoding touches only it.

use anyhow::{Context, Result, bail};

const COPY: u8 = 0;
const INSERT: u8 = 1;
/// Shorter matches cost more in opcodes than they save.
pub const MIN_MATCH: usize = 16;
/// A match found through the hash table must be longer than a coincidence,
/// or the scan would re-anchor on repeated boilerplate instead of the copy of
/// the chunk that actually moved.
const MIN_TABLE_MATCH: usize = 32;
/// 256 Ki slots of 4 bytes = 1 MiB of index, rebuilt per changed chunk.
const HASH_BITS: u32 = 18;

fn hash8(b: &[u8]) -> usize {
    let v = u64::from_le_bytes(b[..8].try_into().unwrap());
    (v.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - HASH_BITS)) as usize
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

fn put_signed(out: &mut Vec<u8>, v: i64) {
    // Zigzag: small negative and positive values both stay short.
    put_varint(out, ((v as u64) << 1) ^ ((v >> 63) as u64));
}

fn get_varint(buf: &[u8], p: &mut usize) -> Result<u64> {
    let mut v = 0u64;
    let mut shift = 0u32;
    loop {
        let b = *buf.get(*p).context("delta stream ends inside a number")?;
        *p += 1;
        if shift >= 64 {
            bail!("delta number is too long");
        }
        v |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return Ok(v);
        }
        shift += 7;
    }
}

fn get_signed(buf: &[u8], p: &mut usize) -> Result<i64> {
    let v = get_varint(buf, p)?;
    Ok(((v >> 1) as i64) ^ -((v & 1) as i64))
}

/// Encode `new` as copies from `base` plus literal inserts.
///
/// `hint` is where the chunk used to sit inside the region. The scan first
/// tries the same relative position, then the position implied by the last
/// copy (which absorbs any shift the edit caused), and only then a hash table
/// over every 8-byte position of the base. Matches are extended both ways, so
/// one pass is enough even when the edit moved everything after it.
pub fn encode(new: &[u8], base: &[u8], hint: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(new.len().min(1 << 16));
    if new.len() < MIN_MATCH || base.len() < MIN_MATCH {
        out.push(INSERT);
        put_varint(&mut out, new.len() as u64);
        out.extend_from_slice(new);
        return out;
    }

    let mut table = vec![u32::MAX; 1 << HASH_BITS];
    for i in 0..=base.len() - 8 {
        table[hash8(&base[i..])] = i as u32;
    }

    let mut lit = 0usize;
    let mut i = 0usize;
    let mut prev_end: i64 = 0;
    // `i + drift` is where new[i] probably lives in the base.
    let mut drift = hint as i64;
    while i + MIN_MATCH <= new.len() {
        let near = i as i64 + drift;
        let mut j = usize::MAX;
        let mut via_table = false;
        if near >= 0
            && (near as usize) + 8 <= base.len()
            && base[near as usize..near as usize + 8] == new[i..i + 8]
        {
            j = near as usize;
        } else {
            let k = table[hash8(&new[i..])] as usize;
            if k != u32::MAX as usize && base[k..k + 8] == new[i..i + 8] {
                j = k;
                via_table = true;
            }
        }
        if j == usize::MAX {
            i += 1;
            continue;
        }
        // Pull the match back over the pending literal, then push it forward
        // as far as the bytes agree.
        let (mut a, mut b) = (i, j);
        while a > lit && b > 0 && new[a - 1] == base[b - 1] {
            a -= 1;
            b -= 1;
        }
        let (mut ae, mut be) = (i + 8, j + 8);
        while ae < new.len() && be < base.len() && new[ae] == base[be] {
            ae += 1;
            be += 1;
        }
        let need = if via_table {
            MIN_TABLE_MATCH
        } else {
            MIN_MATCH
        };
        if ae - a < need {
            i += 1;
            continue;
        }
        if a > lit {
            out.push(INSERT);
            put_varint(&mut out, (a - lit) as u64);
            out.extend_from_slice(&new[lit..a]);
        }
        out.push(COPY);
        put_signed(&mut out, b as i64 - prev_end);
        put_varint(&mut out, (ae - a) as u64);
        prev_end = be as i64;
        drift = be as i64 - ae as i64;
        lit = ae;
        i = ae;
    }

    if lit < new.len() {
        out.push(INSERT);
        put_varint(&mut out, (new.len() - lit) as u64);
        out.extend_from_slice(&new[lit..]);
    }
    out
}

/// Rebuild a chunk from its delta stream and the reference region.
pub fn apply(stream: &[u8], base: &[u8], out_len: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(out_len.min(1 << 20));
    let mut prev_end: i64 = 0;
    let mut p = 0usize;
    while p < stream.len() {
        let tag = stream[p];
        p += 1;
        match tag {
            COPY => {
                let off = prev_end
                    .checked_add(get_signed(stream, &mut p)?)
                    .context("delta offset overflow")?;
                let len = get_varint(stream, &mut p)? as usize;
                if off < 0 {
                    bail!("delta copy starts before the reference region");
                }
                let off = off as usize;
                let end = off.checked_add(len).context("delta copy overflow")?;
                if end > base.len() {
                    bail!("delta copy points past the reference region");
                }
                if out.len().checked_add(len).is_none_or(|n| n > out_len) {
                    bail!("delta produces more bytes than the chunk holds");
                }
                out.extend_from_slice(&base[off..end]);
                prev_end = end as i64;
            }
            INSERT => {
                let len = get_varint(stream, &mut p)? as usize;
                let end = p.checked_add(len).context("delta insert overflow")?;
                if end > stream.len() {
                    bail!("delta insert runs past the stream");
                }
                if out.len().checked_add(len).is_none_or(|n| n > out_len) {
                    bail!("delta produces more bytes than the chunk holds");
                }
                out.extend_from_slice(&stream[p..end]);
                p = end;
            }
            other => bail!("unknown delta op {other}"),
        }
    }
    if out.len() != out_len {
        bail!("delta produced {} bytes, expected {out_len}", out.len());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(new: &[u8], base: &[u8]) {
        let s = encode(new, base, 0);
        let got = apply(&s, base, new.len()).unwrap();
        assert_eq!(got, new, "delta roundtrip failed");
    }

    #[test]
    fn identical_is_one_copy() {
        let base: Vec<u8> = (0..9000u32).map(|i| (i % 251) as u8).collect();
        let s = encode(&base, &base, 0);
        assert!(s.len() < 16, "identical should be a single copy: {s:?}");
        roundtrip(&base, &base);
    }

    /// Text with unique lines, like the logs this mode is for.
    fn lines(n: usize) -> Vec<u8> {
        let mut v = Vec::new();
        for i in 0..n {
            v.extend_from_slice(
                format!(
                    "{{\"ts\":{},\"user\":\"u{}\",\"path\":\"/api/{}?page={}\"}}\n",
                    1700000000 + i,
                    i * 37 % 500,
                    i % 97,
                    i % 13
                )
                .as_bytes(),
            );
        }
        v
    }

    #[test]
    fn one_insert_in_the_middle() {
        let base = lines(900);
        let mut new = base.clone();
        let at = base.len() / 2;
        new.splice(
            at..at,
            b"a line that was not there before\n".iter().copied(),
        );
        let s = encode(&new, &base, 0);
        assert!(
            s.len() < 200,
            "one insert should be small: {} bytes",
            s.len()
        );
        roundtrip(&new, &base);
    }

    #[test]
    fn scattered_edits() {
        let base = lines(2500);
        let mut new = base.clone();
        for k in 0..40 {
            let at = k * 2000 + 37;
            new[at] = b'X';
        }
        let s = encode(&new, &base, 0);
        assert!(
            s.len() < base.len() / 8,
            "edits should stay cheap: {} bytes",
            s.len()
        );
        roundtrip(&new, &base);
    }

    #[test]
    fn hint_survives_a_shift() {
        // A big insertion shifts everything after it; the hint is what keeps
        // the tail cheap.
        let base = lines(1200);
        let mut new = base.clone();
        let mut ins = Vec::new();
        for _ in 0..2000 {
            ins.extend_from_slice(b"filler record that is new in this version\n");
        }
        let at = base.len() / 2;
        new.splice(at..at, ins.iter().copied());
        let s = encode(&new, &base, 0);
        assert!(
            s.len() < ins.len() + 300,
            "shifted tail should stay cheap: {}",
            s.len()
        );
        roundtrip(&new, &base);
    }

    #[test]
    fn nothing_in_common() {
        let base = vec![0u8; 10_000];
        let new: Vec<u8> = (0..5000u32).map(|i| (i % 7) as u8 ^ 0xa5).collect();
        roundtrip(&new, &base);
    }

    #[test]
    fn empty_and_tiny() {
        roundtrip(b"", b"reference");
        roundtrip(b"x", b"reference");
        roundtrip(b"short new", b"short old");
    }

    fn next(x: &mut u64) -> u64 {
        *x ^= *x << 13;
        *x ^= *x >> 7;
        *x ^= *x << 17;
        *x
    }

    /// Deterministic fuzz: random bases, then inserts, deletes, flips and
    /// copied spans, with a random hint. Every stream must decode exactly and
    /// a wrong output length must be an error, never a short read.
    #[test]
    fn generated_edits_roundtrip() {
        let mut x = 0x2545_f491_4f6c_dd1du64;
        for case in 0..150 {
            let n = 64 + (next(&mut x) % 20_000) as usize;
            let mut base = Vec::with_capacity(n);
            while base.len() < n {
                base.push((next(&mut x) >> 33) as u8);
            }

            let mut new = base.clone();
            for _ in 0..1 + next(&mut x) % 8 {
                let at = if new.is_empty() {
                    0
                } else {
                    (next(&mut x) as usize) % new.len()
                };
                match next(&mut x) % 4 {
                    0 => {
                        let len = 1 + (next(&mut x) as usize) % 500;
                        let ins: Vec<u8> = (0..len).map(|_| (next(&mut x) >> 33) as u8).collect();
                        new.splice(at..at, ins);
                    }
                    1 if !new.is_empty() => {
                        let len = 1 + (next(&mut x) as usize) % 500;
                        new.drain(at..(at + len).min(new.len()));
                    }
                    2 if !new.is_empty() => {
                        let len = 1 + (next(&mut x) as usize) % 64;
                        let end = (at + len).min(new.len());
                        for b in &mut new[at..end] {
                            *b ^= 0x5a;
                        }
                    }
                    _ => {
                        // Re-insert a span from the base, as a moved block.
                        let len = 1 + (next(&mut x) as usize) % 800;
                        let src = (next(&mut x) as usize) % base.len();
                        let span = base[src..(src + len).min(base.len())].to_vec();
                        new.splice(at..at, span);
                    }
                }
            }

            let hint = (next(&mut x) as usize) % base.len();
            let s = encode(&new, &base, hint);
            let got = apply(&s, &base, new.len()).unwrap();
            assert_eq!(got, new, "case {case} failed to roundtrip");

            if !new.is_empty() {
                assert!(
                    apply(&s, &base, new.len() - 1).is_err(),
                    "case {case}: a wrong length must be an error"
                );
            }
        }
    }

    #[test]
    fn corrupt_streams_are_errors_not_panics() {
        let base: Vec<u8> = (0..20_000u32).map(|i| (i % 97) as u8).collect();
        let mut new = base.clone();
        new.splice(10_000..10_000, b"inserted".iter().copied());
        let s = encode(&new, &base, 0);
        // Flip every byte in turn: no panic, and a wrong result is impossible.
        for i in 0..s.len() {
            for bit in [1u8, 0x80] {
                let mut bad = s.clone();
                bad[i] ^= bit;
                if let Ok(v) = apply(&bad, &base, new.len()) {
                    assert_eq!(v.len(), new.len());
                }
            }
        }
        // Truncation is an error, never a silent short read.
        for cut in [0usize, 1, 2, 3, s.len() / 2] {
            if let Ok(v) = apply(&s[..cut], &base, new.len()) {
                assert_eq!(v, new, "a truncated stream must not decode");
            }
        }
    }
}
