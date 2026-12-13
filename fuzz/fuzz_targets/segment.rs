//! Fuzz one engine payload: byte 0 is the engine id,
//! the rest is the payload. Every engine must return Err on garbage,
//! never panic or read out of bounds.
//!
//! The origin length is derived from the payload, not taken from the
//! input: engines decode ~`orig_len` bytes through their models, so an
//! arbitrary length would turn every mutated run into seconds of model
//! work. In production the length comes from the container's segment
//! record; bounding hostile length claims is the container's job, not
//! the engine's.
#![no_main]
use libfuzzer_sys::fuzz_target;
use sca::engines::Engine;

fuzz_target!(|data: &[u8]| {
    if data.len() < 5 {
        return;
    }
    let Some(engine) = Engine::from_id(data[0]) else {
        return;
    };
    let payload = &data[5..];
    // zpaq spends its time per byte, so a few KiB keep the runs coming.
    let orig_len = (payload.len() * 16 + 64).min(4096);
    let _ = engine.decompress(payload, orig_len);
});
