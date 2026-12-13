//! The note at the end of every archive: how to unpack it without sca.
//!
//! The engines are public formats; only the file layout is known here alone.
//! So public knowledge is enough to unpack an archive even when every copy of
//! sca is gone:
//!
//! ```text
//! ... data | one line of text saying what follows | xz(layout.txt)
//! ```
//!
//! An archive too small to carry that gets one line that names its parts.
//!
//! The note sits past the data region, where no decoder looks.
//! `scripts/unpack-by-recipe.py` follows it.

use crate::engines::Engine;
use anyhow::Result;

const LAYOUT: &str = include_str!("recipe/layout.txt");

/// The file layout, packed, after a line that says so.
pub fn note() -> Result<Vec<u8>> {
    let packed = Engine::Xz.compress(LAYOUT.as_bytes(), 9)?;
    let n = packed.len();
    let mut out =
        format!("\n\nTo unpack this without sca, read: tail -c {n} FILE | xz -d\n\n").into_bytes();
    out.extend_from_slice(&packed);
    Ok(out)
}

/// The one-line version: where the file list is and what the data is.
pub fn hint(list_at: usize, list_is_packed: bool, engines: &[&str]) -> Vec<u8> {
    let list = if list_is_packed { "zstd" } else { "raw" };
    let data = engines.join(", ");
    format!("\nSCA: file list at byte {list_at} ({list}), BLAKE3, data ({data})\n").into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_note_says_where_the_steps_are() {
        let note = note().unwrap();
        let text = String::from_utf8_lossy(&note);
        let n: usize = text
            .split("tail -c ")
            .nth(1)
            .and_then(|s| s.split(' ').next())
            .and_then(|n| n.parse().ok())
            .unwrap();
        let got = Engine::Xz
            .decompress(&note[note.len() - n..], LAYOUT.len())
            .unwrap();
        assert_eq!(got, LAYOUT.as_bytes());
        assert!(note.len() < 1000, "the note grew to {} bytes", note.len());
    }
}
