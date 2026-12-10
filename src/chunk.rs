//! Content-defined chunking (gear hash).
//!
//! Boundaries depend on content, not offsets, so inserting bytes in one file
//! does not re-align every chunk after it. That is what makes dedupe work
//! across near-identical files (backups, versions, node_modules, logs).

pub const MIN: usize = 256 * 1024;
pub const MAX: usize = 4 * 1024 * 1024;

/// Average chunk size 1 MiB: a cut when the low 20 bits are zero.
const MASK: u64 = (1 << 20) - 1;

/// Deterministic gear table (splitmix64, fixed seed).
const fn gear() -> [u64; 256] {
    let mut t = [0u64; 256];
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut i = 0;
    while i < 256 {
        x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        t[i] = z ^ (z >> 31);
        i += 1;
    }
    t
}

static GEAR: [u64; 256] = gear();

/// Split `buf` into chunks, returning the end offset of each chunk.
///
/// The final chunk always ends at `buf.len()`, so callers that are not at EOF
/// should drop it and keep it as the remainder of the next pass.
pub fn split(buf: &[u8]) -> Vec<usize> {
    let mut ends = Vec::new();
    let mut h: u64 = 0;
    let mut start = 0usize;
    for (i, &b) in buf.iter().enumerate() {
        h = (h << 1).wrapping_add(GEAR[b as usize]);
        let len = i + 1 - start;
        if len >= MIN && (h & MASK) == 0 {
            ends.push(i + 1);
            start = i + 1;
            h = 0;
        } else if len >= MAX {
            ends.push(i + 1);
            start = i + 1;
            h = 0;
        }
    }
    if start < buf.len() {
        ends.push(buf.len());
    }
    ends
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_is_empty() {
        assert!(split(&[]).is_empty());
    }

    #[test]
    fn small_is_one_chunk() {
        assert_eq!(split(&vec![7u8; 1000]), vec![1000]);
    }

    #[test]
    fn every_chunk_within_bounds() {
        let data: Vec<u8> = (0u32..(12 * 1024 * 1024))
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        let ends = split(&data);
        let mut prev = 0;
        for &e in &ends {
            let len = e - prev;
            assert!(len >= MIN || e == data.len());
            assert!(len <= MAX);
            prev = e;
        }
        assert_eq!(*ends.last().unwrap(), data.len());
        assert!(ends.len() >= 3);
    }

    #[test]
    fn deterministic() {
        let data: Vec<u8> = (0..(3 * 1024 * 1024)).map(|i| i as u8).collect();
        assert_eq!(split(&data), split(&data));
    }
}
