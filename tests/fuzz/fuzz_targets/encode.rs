#![no_main]
use libfuzzer_sys::fuzz_target;
use std::io::{Cursor, sink};
use std::sync::atomic::AtomicBool;
use vidcopy::{Limits, Params, encode_av1};

// data = the source file. The decode is at full size; a short side of 64 keeps the encode cheap.
// max_alloc is the smallest the fixed shares of the pipeline allow (docs/pipeline.md).
fuzz_target!(|data: &[u8]| {
    let limits = Limits {
        max_alloc: 768 << 20,
        max_threads: 1,
        max_fragments: 64,
    };
    let params = Params {
        short_side_cap: Some(64),
        ..Params::default()
    };
    let cancel = AtomicBool::new(false);
    let _ = encode_av1(Cursor::new(data), sink(), &params, &limits, &cancel);
});
