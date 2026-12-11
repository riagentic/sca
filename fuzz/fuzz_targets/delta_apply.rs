//! Fuzz delta application: layout is
//! [stream_len u32][base_len u32][out_len u32][stream][base],
//! lengths capped to what is actually present. A hostile diff must be an
//! error, never a panic or an out-of-bounds read.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.len() < 12 {
        return;
    }
    let u32_at = |i: usize| {
        u32::from_le_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]) as usize
    };
    let stream_len = u32_at(0) & 0xFF_FFFF;
    let base_len = u32_at(4) & 0xFF_FFFF;
    let out_len = u32_at(8) & 0x3FF_FFFF;
    let stream = data[12..12 + stream_len.min(data.len() - 12)].to_vec();
    let rest = &data[12 + stream.len()..];
    let base = rest[..base_len.min(rest.len())].to_vec();
    let _ = sca_compress::delta::apply(&stream, &base, out_len);
});
