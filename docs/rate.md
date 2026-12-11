# Frame rate, timing and size

This is the specification of the `rate`, `timing` and `scale` modules. vidgate-rs, an
independent verifier, will implement the same rules with its own code, and a comparison will run
both on generated timestamp sets; each crate keeps the golden vectors below as its own unit tests.

## Arithmetic

Everything is exact integer arithmetic in `i128`. `floor(a / b)` is floor division with `b > 0`.
`ts` is the video `mdhd` timescale in ticks per second (`u32`). Rates are fractions `sn/sd` or
`tn/td` from the standard list. Numbers written with decimals (59.94, 16.7 ms) are labels, not
inputs. With every `pts` within `i64`, `ts < 2^32` and fewer than `2^32` samples, every product
below fits `i128` (the largest, the tie cross-multiplication, stays below `2^100`); the code still
uses checked operations and reports an overflow as `Timing`.

## Inputs

- **Timeline.** The rules work on the media timeline, before the edit list. The edit list only
  affects the copy's own edit list.
- **Timestamps.** For each video sample, `pts = dts + composition offset`. A `pts` outside `i64`
  is `Unsupported(Timing)`. `ts = 0` is `Unsupported(Timing)`, checked first, before anything
  else. Every sample counts, including samples outside the presented window.
- **Presentation order.** Samples are sorted by `pts`, equal values keeping decode order, with a
  min-heap of at most 17 entries `(pts, decode index)`: push in decode order; while the heap holds
  17, pop the smallest; drain it at the end. A pushed `pts` below the last popped one means a
  reorder deeper than 16 frames (more than any HEVC or H.264 DPB holds): `Unsupported(Timing)`.
- **Counts.** `N` is the number of samples; `N = 0` is `Unsupported(VideoTrackCount)`. `p[0..N)`
  are the sorted values, `p0 = p[0]`, gaps `g[i] = p[i] - p[i-1]`.
- **Mean.** `A = (N - 1) * ts` and `P = p[N-1] - p0`; the mean rate is `A / P` (defined for
  `N >= 2` and `P > 0`). The `mdhd` duration and the last sample's duration are not used.

## End of the source

`p_end = p0 + D_src`, with `D_src` the sum of the video sample durations (the `mdhd` duration in
a non-fragmented file). The copy's last kept frame runs to `p_end`, so the copy's duration equals
the source's. `timing::end` takes `(dts, composition offset, duration)` per sample and returns
`p_end`, or `Unsupported(Timing)` when `p_end < p[N-1]` (some frame would start after the end),
or when the source has no edit list and `p_end <= 0` (no frame would be presented).
`p_end = p[N-1]` is allowed: the last duration is then 0. `ts = 0` is `Unsupported(Timing)`,
checked first; a `pts` outside `i64` is `Unsupported(Timing)`; no samples is
`Unsupported(VideoTrackCount)`.

## Classifier

**Standard rates** `S`, in this order: 24000/1001, 24, 25, 30000/1001, 30, 48000/1001, 48, 50,
60000/1001, 60, 100, 120000/1001, 120, 200, 240000/1001, 240. The first five are the targets
`T30`. A rate is above 30 when `sn > 30 * sd`.

**At-most-30 test.** With `G(i) = 6003 * p[i] - 200 * i * ts`, it passes when for every `j`,
`max(G(0..=j)) - G(j) <= 200 * ts`: the same as `6003 * (p[j] - p[i]) >= 200 * ts * (j - i - 1)`
for all `i < j`, a bound of 30 frames per second plus 0.05%. One running maximum; `N = 1` passes.

**CFR test.**
1. Window (inclusive): rate `sn/sd` holds the mean when `2000 * |A*sd - sn*P| <= sn * P`. With
   `N < 2` or `P = 0` the test fails.
2. Nominal rate: of the rates whose window holds the mean, the nearest by relative distance
   (`s1` is nearer than `s2` when `|A*sd1 - sn1*P| * sn2 < |A*sd2 - sn2*P| * sn1`); an exact tie
   goes to the `/1001` rate. None: the test fails.
3. Per gap, against the nominal rate only: `k = floor((2*sn*g + ts*sd) / (2*ts*sd))`; the gap
   passes when `k >= 1` and `|2*sn*g - 2*k*ts*sd| < ts*sd`. A gap of exactly half or one and a
   half nominal frames fails. Streamed with one flag per standard rate.

**Class**, in this order:

```
1. at-most-30 test passes       -> AtMost30
2. CFR test passes with (sn,sd) -> Cfr { sn, sd }
3. otherwise                    -> VfrAbove30
```

Testing at-most-30 first means a source at or below 30 is never decimated, whatever `N`. Only
clips of at most 3 frames can pass it with a mean in a window above 30.

## Mode and target rate

| Full frame rate | Class | Mode |
|---|---|---|
| off (default) | `AtMost30`, or `Cfr` at or below 30 | source timing: no decimation; minimum gap |
| off | `Cfr` above 30 | decimate to the divisor target |
| off | `VfrAbove30` | decimate to 30/1 |
| on | any | keep every frame; the class is recorded for the level choice |

Divisor target for `Cfr { sn, sd }` above 30: for `d = 2, 3, ..., 10`, the first `d` for which a
`tn/td` in `T30` has `sn * td = tn * sd * d`.

| Source | `d` | Target | Kept on an exact grid |
|---|---|---|---|
| 48000/1001 | 2 | 24000/1001 | every 2nd |
| 48 | 2 | 24 | every 2nd |
| 50 | 2 | 25 | every 2nd |
| 60000/1001 | 2 | 30000/1001 | every 2nd |
| 60 | 2 | 30 | every 2nd |
| 100 | 4 | 25 | every 4th |
| 120000/1001 | 4 | 30000/1001 | every 4th |
| 120 | 4 | 30 | every 4th |
| 200 | 8 | 25 | every 8th |
| 240000/1001 | 8 | 30000/1001 | every 8th |
| 240 | 8 | 30 | every 8th |
| VFR above 30 | none | 30 | slot rule |

## Slot rule

One rule for every decimated class, using the midpoint to the next frame:

```
K(f) = p[f] + p[f+1]           for f < N-1
K(N-1) = 3*p[N-1] - p[N-2]     (N >= 2: the last gap repeated)
K(0) = 2*p[0]                  (N = 1)
slot(f) = floor((K(f) - 2*p0) * tn / (2 * ts * td))
```

`K` never decreases, so neither does `slot`. Keeping the first frame of each slot keeps the frame
nearest each instant `p0 + k*td/tn`, a tie going to the earlier frame. On a constant grid it keeps
every `d`-th frame; jitter under half a frame does not change the kept set for any frame but the
last. Slots are counted from `p0`, so frame 0 is always kept and the A/V offset does not move.

Kept-count bound: with `M` kept frames, the last at `q`, `T = ts*td/tn` and `g` the source gap
after `q` (the last gap when `q = p[N-1]`), `(M-1)*T <= q - p0 + g/2` and, for `M >= 2`,
`(M-2)*T <= q - p0`.

## Minimum gap

No two kept frames are closer than 1/60 s without the full-frame-rate option. One loop serves both default modes;
`s(f)` is `slot(f)` when decimating and `f` itself at the source timing:

```
next = 0; last = None; short_gap = 0
for f in 0..N (presentation order):
    if s(f) < next { continue }                                  // not first in its slot
    if let Some(l) = last {
        if 60 * (p[f] - p[l]) < ts { short_gap += 1; continue }  // closer than 1/60 s
    }
    keep f; last = Some(f); next = s(f) + 1
```

The gap is measured to the last kept frame, and it is a condition on the candidate: a candidate
too close yields to a later frame of the same slot. `short_gap` counts rejected candidates in both
modes. With the full-frame-rate option the loop does not run and every frame is kept.

## Plan

`rate::plan(pts, ts, full_frame_rate)` takes `pts` in decode order and returns:

- `class` and `target` (`None` when not decimated);
- `kept`: one flag per frame in presentation order (O(N), for tests and tools);
- `short_gap`;
- `g_min`: the smallest gap between consecutive kept frames, `None` below 2 kept frames;
- `s_max`: the most kept frames in any window `(p(f) - ts, p(f)]` ending on a kept frame, as
  `min(true maximum, 301)`. Every codec level rejects 301, but `plan` still returns it; the
  level choice reports the limit.

Production uses the streaming core, O(1) in memory: `rate::presentation` (the 17-entry heap),
`rate::Classifier` (first walk: class), then `rate::target` and `rate::Keeper` (second walk: keep
or drop per frame, `short_gap`, `g_min`, `s_max`, with a window queue bounded at 301 entries).

## Size

`scale::size(w, h, cap)`. `cap` is the short-side cap: 1080 by default, `None` for full
resolution, and any value in `16..=1080` for tests.

- No cap: the copy keeps the source size, odd sides included (no scaling).
- With a cap: short side `S = min(short, cap)` rounded down to even.
- Long side `long * S / short` rounded to the nearest even number, an exact tie rounding down.
- So with a cap an odd short side is scaled by one pixel. The target never exceeds the source on
  either axis; a violation is an error, never a panic, and so is a short side that rounds to 0.
- The source short side must be in 16..=2160; the probe checks that (`Unsupported(Size)`).

Vectors: 1281x720 at short side 720 is 1280x720 (the tie). 1280x720 at cap 360 is 640x360.
1279x719 at cap 1080 is 1278x718. 641x361 with no cap is 641x361.

## Chroma siting

`scale::siting(chroma_sample_loc_type)` for the AV1 copy, from the source's H.273 value:

| Source | Scaler writes | AV1 `chroma_sample_position` |
|---|---|---|
| 0 | 0 (kept) | `CSP_VERTICAL` |
| 2 | 2 (kept) | `CSP_COLOCATED` |
| 1, 3, 4, 5 | 0 (resampled in the same pass, also at identity size) | `CSP_VERTICAL` |
| unspecified | the samples unchanged | `CSP_UNKNOWN` |

A known siting is never signalled as unknown. A value above 5 is `Unsupported(Colour)`.

## Golden vectors

Each row is the whole input, sorted, with the full-frame-rate option off ("all" means every frame kept).

| # | `ts`, `N`: `p` | Class | Target | Kept `p`; `short_gap`, `g_min` |
|---|---|---|---|---|
| E1 | 90000, 5: 0, 1500, 3001, 4502, 6003 | Cfr 60000/1001 (tie) | 30000/1001 | 0, 3001, 6003; 0, 3001 |
| E2 | 90000, 5: 0, 1500, 3000, 4501, 6002 | Cfr 60 | 30 | 0, 3000, 6002; 0, 3000 |
| E3 | 90000, 5: 0, 1500, 3001, 4502, 6004 | Cfr 60000/1001 | 30000/1001 | 0, 3001, 6004; 0, 3001 |
| E4 | 600, 2000: `10j` for `j = 0..=2000` except 1000 | Cfr 60000/1001 | 30000/1001 | 1000 frames, last 20000; 0, 20 |
| E5 | 600, 2000: `10j` for `j = 0..=2002` except 500, 1000, 1500 | Cfr 60000/1001 (window edge) | 30000/1001 | 1001 frames, last 20020; 0, 20 |
| E5b | 600, 1999: `10j` for `j = 0..=2002` except 400, 800, 1200, 1600 | VfrAbove30 | 30 | 1002 frames, last 20020; 0, 10 |
| E6 | 600, 6004: `p[0] = 0`, gap `i` is 9 when 200 divides `i`, else 10; last 60000 | Cfr 60 (window edge) | 30 | 3001 frames, last 60000; 0, 19 |
| E6b | E6 with gap 6003 also 9; last 59999 | VfrAbove30 | 30 | 3001 frames, last 59999; 0, 19 |
| E7 | 6000, 7: 0, 54, 200, 254, 400, 454, 600 | Cfr 60 | 30 | 0, 200, 400, 600; 0, 200 |
| E8 | 6000, 150: gaps 51, 51, 200, 51, 200, 200, then 51 five times, then (51, 51, 200) 46 times | Cfr 60 | 30 | 76 frames (indices in the test); 0, 102 |
| E9 | 6000, 7: 0, 101, 400, 501, 800, 901, 1200 | AtMost30 | none | all; 0, 101 |
| E10 | 6000, 7: 0, 99, 400, 499, 800, 899, 1200 | AtMost30 | none | 0, 400, 800, 1200; 3, 400 |
| E11 | 6000, 61: `101j` for `j <= 30`, then `3030 + 299(j - 30)` | Cfr 30 | none | all; 0, 101 |
| E12 | 600, 2001: `10j + floor(j/100)` | Cfr 60000/1001 | 30000/1001 | the even indices; 0, 20 |
| E13 | 600, 9: 0, 10, 30, 40, 60, 70, 90, 100, 120 | VfrAbove30 | 30 | 0, 10, 40, 60, 70, 100, 120; 0, 10 |
| E13b | 600, 7: the first 7 of E13 | VfrAbove30 | 30 | 0, 10, 40, 60, 70, 90; 0, 10 |
| E14 | 600, 1: 0 | AtMost30 | none | 0; 0, none |
| E15 | 600, 2: 0, 1 | AtMost30 | none | 0; 1, none |
| E16 | 0, 3: 0, 1, 2 | `Unsupported(Timing)` | - | - |

Also: the minimum-gap order example (`ts` 600, target 30, `p` = 0, 9, 31, 45: kept 0, 31, 45,
`short_gap` 1); the `s_max` cap (full frame rate, `ts` 600, 302 frames at `pts` 0..=301:
`s_max` 301, `g_min` 1); and `timing::end` at `ts` 600:

| `stts` | `ctts` | Edit list | Result |
|---|---|---|---|
| 10, 10, 0 | 0, 0, 0 | no | 20 |
| 10, 10, 10 | 0, 0, 0 | no | 30 |
| 10, 10, 50 | 0, 0, 0 | no | 70 |
| 10, 5, 10 | 0, 20, 0 | no | `Timing` (`pts` 0, 30, 15; `p_end` 25) |
| 10, 10 | 0, 30 | no | `Timing` (`pts` 0, 40; `p_end` 20) |
| 10, 10, 10, 10, 10, 0 | 10, 10, 10, 10, 10, 20 | no | `Timing` (`p_end` 60 < 70) |
| 10, 10 | -30, -30 | no | `Timing` (`p_end` -10) |
| 10, 10 | -30, -30 | yes | -10 |
