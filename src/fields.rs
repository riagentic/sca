//! Field transposition for line-oriented structured data (CSV, TSV, JSONL).
//!
//! LZ sees a record as one long line. This transform sees it as columns, so
//! every timestamp sits next to another timestamp and every level next to
//! another level. Reversal is exact by construction: the transform splits
//! lines on a delimiter and joins them back with the same delimiter.
//!
//! It only applies when every line has the same field count, and the caller
//! only keeps it when a real compression test says it wins.

pub const MAGIC: &[u8; 4] = b"SCT1";

/// Largest input the transform will consider, in bytes.
pub const MAX_INPUT: u64 = 32 << 20;

const TRAILING_NEWLINE: u8 = 1;

/// Lines are split on `\n`; a trailing newline is recorded as a flag and
/// restored on decode, so the round trip is byte-exact.
pub fn detect(data: &[u8]) -> Option<u8> {
    if data.len() < 4096 || data.len() as u64 > MAX_INPUT {
        return None;
    }
    if data.contains(&0) {
        return None;
    }
    let body = body_lines(data);
    if body.len() < 16 {
        return None;
    }
    for d in *b",\t|;" {
        let k = count(body[0], d);
        if k < 3 {
            continue;
        }
        if body.iter().all(|l| count(l, d) == k) {
            return Some(d);
        }
    }
    None
}

fn body_lines(data: &[u8]) -> Vec<&[u8]> {
    let mut lines: Vec<&[u8]> = data.split(|&b| b == b'\n').collect();
    if lines.len() > 1 && lines.last().map(|l| l.is_empty()).unwrap_or(false) {
        lines.pop();
    }
    lines
}

fn count(line: &[u8], d: u8) -> usize {
    line.iter().filter(|&&b| b == d).count() + 1
}

pub fn encode(data: &[u8], d: u8) -> Vec<u8> {
    let trailing = !data.is_empty() && *data.last().unwrap() == b'\n';
    let body = body_lines(data);
    let n = body.len();
    let k = body.first().map(|l| count(l, d)).unwrap_or(0);
    let fields: Vec<Vec<&[u8]>> = body
        .iter()
        .map(|l| l.split(|&b| b == d).collect())
        .collect();

    let mut out = Vec::with_capacity(data.len() + n * k * 4 + 16);
    out.extend_from_slice(MAGIC);
    out.push(d);
    out.push(if trailing { TRAILING_NEWLINE } else { 0 });
    out.extend_from_slice(&(n as u32).to_le_bytes());
    out.extend_from_slice(&(k as u32).to_le_bytes());
    for f in 0..k {
        for row in &fields {
            let v = row.get(f).copied().unwrap_or(b"");
            out.extend_from_slice(&(v.len() as u32).to_le_bytes());
            out.extend_from_slice(v);
        }
    }
    out
}

pub fn decode(blob: &[u8]) -> Option<Vec<u8>> {
    if blob.len() < 14 || &blob[..4] != MAGIC {
        return None;
    }
    let d = blob[4];
    let flags = blob[5];
    let n = u32::from_le_bytes(blob[6..10].try_into().ok()?) as usize;
    let k = u32::from_le_bytes(blob[10..14].try_into().ok()?) as usize;
    // Every field costs at least its 4-byte length, so the blob bounds the
    // field count: a tiny blob cannot claim (and allocate for) millions.
    if k > 4096 || n.checked_mul(k)? > (blob.len() - 14) / 4 {
        return None;
    }

    let mut pos = 14usize;
    let mut cols: Vec<Vec<&[u8]>> = Vec::with_capacity(k);
    for _ in 0..k {
        let mut col = Vec::with_capacity(n);
        for _ in 0..n {
            if pos + 4 > blob.len() {
                return None;
            }
            let len = u32::from_le_bytes(blob[pos..pos + 4].try_into().ok()?) as usize;
            pos += 4;
            if pos + len > blob.len() {
                return None;
            }
            col.push(&blob[pos..pos + len]);
            pos += len;
        }
        cols.push(col);
    }
    if pos != blob.len() {
        return None;
    }

    let mut out = Vec::with_capacity(blob.len());
    for r in 0..n {
        if r > 0 {
            out.push(b'\n');
        }
        for (f, col) in cols.iter().enumerate().take(k) {
            if f > 0 {
                out.push(d);
            }
            out.extend_from_slice(col[r]);
        }
    }
    if flags & TRAILING_NEWLINE != 0 {
        out.push(b'\n');
    }
    Some(out)
}

/// A probe drawn from every column.
///
/// A transposed blob is column-major: one contiguous window holds a single
/// field's values, which is a poor test of how a codec will do on the whole
/// segment. This reads the head and the middle of each column instead, so the
/// engine choice sees the timestamps *and* the messages.
pub fn sample(blob: &[u8], budget: usize) -> Option<Vec<u8>> {
    if blob.len() < 14 || &blob[..4] != MAGIC {
        return None;
    }
    let n = u32::from_le_bytes(blob[6..10].try_into().ok()?) as usize;
    let k = u32::from_le_bytes(blob[10..14].try_into().ok()?) as usize;
    if n == 0 || k == 0 || k > 4096 {
        return None;
    }
    let per = (budget / (2 * k)).max(64);
    let mut out = Vec::with_capacity(budget);
    let mut pos = 14usize;
    for _ in 0..k {
        let start = pos;
        for _ in 0..n {
            if pos + 4 > blob.len() {
                return None;
            }
            let len = u32::from_le_bytes(blob[pos..pos + 4].try_into().ok()?) as usize;
            pos += 4;
            if pos + len > blob.len() {
                return None;
            }
            pos += len;
        }
        let col = &blob[start..pos];
        if col.is_empty() {
            continue;
        }
        let take = per.min(col.len());
        out.extend_from_slice(&col[..take]);
        if col.len() > take {
            let mid = col.len() / 2;
            let more = per.min(col.len() - mid);
            out.extend_from_slice(&col[mid..mid + more]);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn many(prefix: &str, rows: usize) -> Vec<u8> {
        let mut s = String::new();
        for i in 0..rows {
            s.push_str(&format!("{prefix}{i},{},{}\n", i % 7, i * 3));
        }
        s.into_bytes()
    }

    #[test]
    fn csv_roundtrip_is_exact() {
        for rows in [600usize, 601, 900] {
            let data = many("id", rows);
            let d = detect(&data).unwrap();
            assert_eq!(d, b',');
            let blob = encode(&data, d);
            assert_eq!(decode(&blob).unwrap(), data, "rows={rows}");
        }
    }

    #[test]
    fn no_trailing_newline_survives() {
        let mut data = many("id", 900);
        data.pop();
        let d = detect(&data).unwrap();
        let blob = encode(&data, d);
        assert_eq!(decode(&blob).unwrap(), data);
    }

    #[test]
    fn empty_fields_survive() {
        let mut s = String::new();
        for _ in 0..200 {
            s.push_str("a,,c\n");
        }
        let data = s.into_bytes();
        let blob = encode(&data, b',');
        assert_eq!(decode(&blob).unwrap(), data);
    }

    #[test]
    fn needs_uniform_field_count() {
        let mut s = String::new();
        for i in 0..200 {
            if i % 2 == 0 {
                s.push_str("a,b,c\n");
            } else {
                s.push_str("a,b\n");
            }
        }
        assert!(detect(s.as_bytes()).is_none());
    }

    #[test]
    fn sample_reaches_every_column() {
        let mut data = String::new();
        for i in 0..800 {
            data.push_str(&format!("{i},alpha{i},tail-mark-{}\n", i % 3));
        }
        let blob = encode(data.as_bytes(), b',');
        let probe = sample(&blob, 4096).unwrap();
        assert!(!probe.is_empty());
        assert!(probe.len() <= 4096 + 128 * 16);
        assert_eq!(probe, sample(&blob, 4096).unwrap());
        // The last column is far from the start of the blob, yet it is probed.
        let needle = b"tail-mark-";
        assert!(probe.windows(needle.len()).any(|w| w == needle));
    }

    #[test]
    fn rejects_binary() {
        assert!(detect(&[0u8; 8192]).is_none());
    }

    #[test]
    fn jsonl_is_detected_and_transposes() {
        let mut data = String::new();
        for i in 0..500 {
            data.push_str(&format!(
                "{{\"ts\":{},\"user\":\"u{}\",\"level\":\"INFO\",\"ms\":{}}}\n",
                1700000000 + i,
                i % 7,
                i % 50
            ));
        }
        let d = detect(data.as_bytes()).unwrap();
        let blob = encode(data.as_bytes(), d);
        assert_eq!(decode(&blob).unwrap(), data.as_bytes());
        let raw = zstd::bulk::compress(data.as_bytes(), 3).unwrap();
        let tr = zstd::bulk::compress(&blob, 3).unwrap();
        assert!(
            tr.len() < raw.len(),
            "transpose should help: {} vs {}",
            tr.len(),
            raw.len()
        );
    }

    #[test]
    fn a_tiny_blob_cannot_claim_millions_of_fields() {
        let mut blob = MAGIC.to_vec();
        blob.extend_from_slice(&[b',', 0]);
        blob.extend_from_slice(&50_000_000u32.to_le_bytes());
        blob.extend_from_slice(&1u32.to_le_bytes());
        assert!(decode(&blob).is_none());
    }
}
