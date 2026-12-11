# Testing

CI (`.github/workflows/ci.yml`) has one job, `test`, on a GitHub-hosted `ubuntu-24.04` runner,
built from `.github/ci/Dockerfile`: `cargo fmt --check`, `cargo clippy --all-targets -- -D
warnings` and `cargo test`. Non-test code also denies `unwrap`, `expect`, `panic`, unchecked
indexing and unchecked arithmetic (`src/lib.rs`). The git dependencies are fetched in their own
image layer (`cargo fetch --locked`); every check after it runs offline.

## Unit tests

| Test | Where | What |
|---|---|---|
| `e1_e3_touching_windows` ... `e13_e16_vfr_and_edges` | `src/rate.rs` | every golden row of [rate.md](rate.md) (E1-E16 with E5b, E6b, E13b), expected values copied |
| `target_table` | `src/rate.rs` | the divisor table, and every-`d`-th on an exact 64-frame grid at `ts` 90000 |
| `small_clips_and_the_kept_count_bound` | `src/rate.rs` | 3 frames at 50 fps stay `AtMost30`; 5 frames at 100 fps floored at `ts` 9973 keep 0 and 3; a 60 fps grid one tick short keeps the 1001 even frames |
| `minimum_gap_examples` | `src/rate.rs` | the candidate-order example and a run of short gaps at the source timing |
| `s_max_cap` | `src/rate.rs` | 302 frames 1 tick apart: `s_max` 301 with the full frame rate, at most 60 without |
| `per_gap_half_frame_edges` | `src/rate.rs` | 60 fps at `ts` 600: gaps of exactly half and one and a half frames (5, 15) fail; 6, 14 and 16 pass |
| `window_edges_and_tie_points` | `src/rate.rs` | for 48, 60, 120 and 240: the upper edge of the `m` window, the lower edge of the `/1001` window, each one tick outside, and the tie point `2000m/2001` and one tick off it |
| `clock_drift` | `src/rate.rs` | `m` and `1000m/1001` grids drifted by -6, -5, -4, 4, 5 and 6 per 10000 |
| `errors` | `src/rate.rs` | `ts = 0` first (for `N` = 0, 1, 2, 5), `N = 0`, `pts` just outside `i64`, `pts` at both `i64` limits with `ts = u32::MAX` |
| `reorder_window` | `src/rate.rs` | B-pyramids of 1-16 levels sort correctly and plan as their sorted input; 17 levels, and one frame 17 late, are `Timing`; 16 late passes |
| `properties` | `src/rate.rs` | 600 generated cases (below) |
| `exact_grids_keep_every_dth` | `src/rate.rs` | every standard rate above 30 at every timescale, floored and rounded half up, 2001 frames: when classed as the grid rate, frames `j < N-1` are kept exactly when `d` divides `j` |
| `golden`, `reordered_end`, `errors` | `src/timing.rs` | the `timing::end` table, a B-pyramid ending exactly on its last `pts` (and one tick short), error order |
| `size_vectors`, `size_errors`, `size_never_grows` | `src/scale.rs` | the size vectors, bad caps and sizes, and every size up to 80x80 at three caps: even and never larger |
| `siting_table` | `src/scale.rs` | every H.273 value, unspecified and out of range |
| `m4_ratio_vector` | `src/cap.rs` | the M4 frame-0 vector of [cap.md](cap.md): `B` 261,360 passes, 261,361 is `RateCap` |
| `window_375000` | `src/cap.rs` | 3 Mbps: a window of exactly 375,000 bytes passes, 375,001 fails; a sample at exactly `p(f) - ts` is outside, one tick later inside |
| `window_187500` | `src/cap.rs` | AV1 2.0, 1.5 Mbps (`cap_kbps` 1500): a window of exactly 187,500 bytes passes, 187,501 fails |
| `ladder` | `src/cap.rs` | step 2 kept when steps 0-1 fail and the next frame restarts at `q`; all five fail is `RateCap`; `q` 10 asks 10 then 0; retry 1 starts at `q - 15` and counts as lowered |
| `single_frame` | `src/cap.rs` | no gap: only `5U >= 4B` (`B` 540,000 passes, 540,001 fails); the same frame with a gap fails |
| `errors` | `src/cap.rs` | `ts = 0`, a repeated or decreasing `pts`, a 302nd frame in one second (`Timing`), and `encode`'s own error |
| `av1_levels` | `src/cap.rs` | every row of the level table in [pipeline.md](pipeline.md); reserved indices and 5.2 and above are `LevelLimit`; the display rates of the design rows (640x360 at 30 and 60, 1080p at 60, 120 and 240) fit their levels |
| `mdcv_vector` | `src/sei.rs` | the BT.2020 and Display P3 1000/0.005 cd/m2 vectors of [pipeline.md](pipeline.md), each value worked by hand |
| `mdcv_edges` | `src/sei.rs` | the largest chromaticity (49999) and minimum luminance (2,621,439,999) that fit, one more (and `u32::MAX`) is `Unsupported(Sei)`; the largest maximum luminance; 23 and 25 bytes; rounding up and down |
| `table` | `src/sei.rs` | dropped types give nothing; 5, 136, 147, 148 as private type 6 bytes; CLL byte for byte; T.35, frame packing and other types are `Sei`; the Dolby Vision T.35 prefix is `DolbyVision`; wrong CLL and MDCV sizes |
| `persisting_state_and_order` | `src/sei.rs` | MDCV, CLL, private order; a CLL on a dropped picture is carried on the next kept one and its UDU is not; an error leaves the state unchanged |
| `isobmff_mapping`, `hevc_mapping`, `av1_mapping`, `yuvscale_mapping` | `src/error.rs` | the error tables of [pipeline.md](pipeline.md) |

## Generated cases

A fixed-seed `xorshift64` in the test module (no generator crate). Timescales 600, 1000, 6000,
24000, 30000, 60000, 90000, 9973 and `u32::MAX`; `n` from 1, 2, 3, 4, 5, 64 and 300 (the drops family draws from `4n` grid points, so up to about 1200 frames). Families:
CFR at each standard rate (floored or rounded half up), jitter below half a nominal frame, random
drops, VFR mixes of 1/120, 1/60, 1/30 and 1/24 s, two-gap bursts, and short gaps with duplicates;
each shifted by a random multiple of `ts`. For each case:

- the streamed class equals a two-pass version of the definitions (pairwise at-most-30 test, then
  window, tie and per-gap test), so the at-most-30 test always decides first;
- with the full frame rate every frame is kept and `short_gap` is 0;
- frame 0 is kept; kept frames are at least 1/60 s apart; `g_min` and `s_max` equal brute-force
  values; `s_max <= 60`;
- without a target, the kept set equals the source-timing loop;
- with a target, the kept-count bounds hold, computed from the test's own keys;
- shifting every `pts`, and scaling `ts` and `pts` by 7, changes nothing (`g_min` scales);
- any decode order made of reversed blocks of up to 17 frames gives the same plan.
