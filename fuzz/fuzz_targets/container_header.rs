//! Fuzz the container header parser: a hostile .sca must be an error,
//! never a panic, an out-of-bounds read, or unbounded allocation.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = sca_compress::container::decode_header(data);
});
