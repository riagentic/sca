//! `sca-compress` library: the container, the engines, the policy.
//!
//! The `sca` binary is a thin CLI over this crate. The decode paths here
//! are also what the fuzz targets in `fuzz/` attack: they must return
//! `Err` on hostile input, never panic.

pub mod archive;
pub mod chunk;
pub mod cm;
pub mod cm2;
pub mod container;
pub mod delta;
pub mod engines;
pub mod fields;
pub mod policy;
pub mod progress;
pub mod zpaq;

/// Format a byte count for humans: "512 B", "1.50 MiB".
pub fn human(n: u64) -> String {
    const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i + 1 < U.len() {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.2} {}", U[i])
    }
}
