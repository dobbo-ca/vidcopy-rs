#![no_main]
use libfuzzer_sys::fuzz_target;
use vidcopy::cap::{ByteCap, Encoded, Level};
use vidcopy::{rate, scale, timing};

// data = ts, w, h, short-side cap (u32 LE each), a flags byte, a chroma location byte, then
// 20-byte samples: dts (i64), composition offset (i64), duration (u32).
fuzz_target!(|data: &[u8]| {
    let Some((head, rest)) = data.split_first_chunk::<18>() else {
        return;
    };
    let word = |i: usize| u32::from_le_bytes([head[i], head[i + 1], head[i + 2], head[i + 3]]);
    let (ts, w, h, cap) = (word(0), word(4), word(8), word(12));
    let (flags, loc) = (head[16], head[17]);
    let samples: Vec<(i64, i64, u32)> = rest
        .chunks_exact(20)
        .filter_map(|c| {
            let (dts, c) = c.split_first_chunk()?;
            let (offset, c) = c.split_first_chunk()?;
            let (dur, _) = c.split_first_chunk()?;
            Some((
                i64::from_le_bytes(*dts),
                i64::from_le_bytes(*offset),
                u32::from_le_bytes(*dur),
            ))
        })
        .collect();
    let pts = samples.iter().map(|s| i128::from(s.0) + i128::from(s.1));
    let _ = rate::plan(pts, ts, flags & 1 != 0);
    let all = samples.iter().map(|&(d, o, n)| (i128::from(d), o, n));
    let _ = timing::end(all, ts, flags & 2 != 0);
    let _ = scale::size(w, h, (flags & 4 != 0).then_some(cap));
    let _ = scale::siting((flags & 8 != 0).then_some(loc));
    if let Ok(level) = Level::av1(flags >> 4)
        && let Ok(mut bytes) = ByteCap::new(level, w, h, ts)
    {
        for &(pts, size, dur) in &samples {
            let sample = Encoded {
                sample_bytes: size.unsigned_abs(),
                frame_obu_bytes: size.unsigned_abs(),
                decoded_frames: u32::from(loc & 3),
            };
            let _ = bytes.check(pts, Some(u64::from(dur)), sample);
        }
    }
});
