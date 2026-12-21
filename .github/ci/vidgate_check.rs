//! CI only: runs vidgate's AV1 check on a copy vidcopy-rs made. Built inside a checkout of
//! vidgate-rs (`examples/vidcopy_check.rs`), never part of vidcopy-rs's crate.
//! Usage: vidcopy_check SOURCE COPY SHORT_SIDE_CAP
use std::fs::File;
use std::io::BufReader;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;

use vidgate::{Limits, Params, check_av1};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let [_, src, copy, cap] = args.as_slice() else {
        eprintln!("usage: vidcopy_check SOURCE COPY SHORT_SIDE_CAP");
        return ExitCode::from(2);
    };
    let Ok(cap) = cap.parse::<u32>() else {
        eprintln!("bad cap {cap}");
        return ExitCode::from(2);
    };
    let (Ok(s), Ok(c)) = (File::open(src), File::open(copy)) else {
        eprintln!("cannot open {src} or {copy}");
        return ExitCode::from(2);
    };
    // The parameters vidcopy-rs makes a copy with: its cap, no opt-in, quality 75, first try.
    let params = Params {
        short_side_cap: Some(cap),
        full_frame_rate: false,
        q: 75,
        r: 0,
    };
    let limits = Limits::new(794 << 20);
    match check_av1(
        BufReader::new(s),
        BufReader::new(c),
        &params,
        &limits,
        &AtomicBool::new(false),
    ) {
        Ok(record) => {
            println!("{copy}: {}", record.to_json());
            if record.pass() {
                ExitCode::SUCCESS
            } else {
                eprintln!("{copy}: vidgate did not pass");
                ExitCode::FAILURE
            }
        }
        Err(e) => {
            eprintln!("{copy}: {e}");
            ExitCode::FAILURE
        }
    }
}
