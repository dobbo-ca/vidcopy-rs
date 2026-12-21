//! CI only: runs vidgate's AV1 check on a copy vidcopy-rs made. Built inside a checkout of
//! vidgate-rs (`examples/vidcopy_check.rs`), never part of vidcopy-rs's crate.
//! Usage: vidcopy_check SOURCE COPY SHORT_SIDE_CAP [score-floor-waived]
//! With `score-floor-waived` (a copy too small for the score floors), the copy passes when
//! `reference.ssimulacra2` is the only check that fails and its p1 is at least 5500; every other
//! check must pass.
use std::fs::File;
use std::io::BufReader;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;

use vidgate::{Limits, Params, check_av1};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let (src, copy, cap, waived) = match args.as_slice() {
        [_, s, c, k] => (s, c, k, false),
        [_, s, c, k, w] if w == "score-floor-waived" => (s, c, k, true),
        _ => {
            eprintln!("usage: vidcopy_check SOURCE COPY SHORT_SIDE_CAP [score-floor-waived]");
            return ExitCode::from(2);
        }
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
            let json = record.to_json();
            println!("{copy}: {json}");
            let failed = failed_checks(&json);
            let low = record.ssimulacra2.is_some_and(|f| f.p1 >= 5500);
            let ok = record.pass() || (waived && low && failed == ["reference.ssimulacra2"]);
            if ok {
                ExitCode::SUCCESS
            } else {
                eprintln!("{copy}: vidgate did not pass: {failed:?}");
                ExitCode::FAILURE
            }
        }
        Err(e) => {
            eprintln!("{copy}: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The names in the record's `checks` object whose entry does not start `[true,true`: each
/// entry is `"name":[ran,pass,value,detail]`.
fn failed_checks(json: &str) -> Vec<&str> {
    let Some(checks) = json.split("\"checks\":{").nth(1) else {
        return vec!["checks"];
    };
    let checks = checks.split('}').next().unwrap_or("");
    checks
        .split("],")
        .filter_map(|e| e.split_once("\":["))
        .filter(|(_, v)| !v.starts_with("true,true"))
        .map(|(n, _)| n.trim_start_matches('"'))
        .collect()
}
