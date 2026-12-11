# AV1 byte cap

This is the specification of the `cap` module. av1-rs encodes every frame at one fixed `quality`
and has no rate control, so until the AV1 inter encoder brings rate control, vidcopy keeps the
all-intra AV1 copy within its level's bitrate cap and compressed-size bound itself. The module
has no encoder dependency: the caller passes the level numbers and an `encode(quality)` closure.

## Inputs

- `Level`: `cap_kbps` (`MainMbps` of the chosen level in kbps, so 1500 at 2.0 and 3000 at 2.1,
  or for a Dolby Vision source the lower of that and the DV level's main-tier limit), `main_cr` (`MainCR`: 2 up to 3.1, 4 at 4.x, 6 at 5.0,
  8 from 5.1) and `max_display_rate` (`MaxDisplayRate`).
- The copy's coded size `W x H`, the timescale `ts`, the copy's quality `q` and the gate retry
  number `r`.
- Per kept frame, in increasing `pts`: its `pts`, its planned decode gap `Δ_t` from the timestamp
  pass (the last frame uses the previous gap; `None` when only one frame is kept), and
  `encode(quality)`, which returns the sample bytes `B_f` (every OBU) and the frame OBU bytes
  (frame, frame header, metadata, tile group).

## Rule

`n = W*H`, `U = (W*H*15) >> 3` (`seq_profile` 0, any bit depth), `B` = frame OBU bytes - 128
(saturating). `W_f` is the sum of `B_f` over the kept samples with `pts` in `(p(f) - ts, p(f))`.
Frame `f` fits when all of these hold, in `u128` checked arithmetic:

1. `8 * (W_f + B_f) <= cap_kbps * 1000` (the bitrate cap over the 1 s window ending at `f`; the
   windows ending at later frames are checked when those frames come).
2. `5*U >= 4*B`.
3. `U * MaxDisplayRate * Δ_t >= B * MainCR * n * ts` (all-intra: one decoded frame per unit).
   Skipped when `Δ_t` is `None`.

## Ladder

Each frame is encoded at `s`, `s - 15`, `s - 30`, `s - 45`, `s - 60` (saturating at 0), with
`s = q - 15r` (saturating at 0), until one fits and is within the frame's share:
`8 * B_f * ts <= cap_kbps * 1000 * Δ_t` (`u128` checked; always true when `Δ_t` is `None`). That
one is kept and the next frame starts again at `s`. A quality equal to the previous step (after
saturation) is not encoded again, so `q` 10 asks 10 then 0.

The share rule exists because a greedy per-frame ladder can fill the window: at 640x360 30 fps
and 3 Mbps the share is 12,500 bytes, and 29 frames of 12,900 bytes leave 900 bytes of the
375,000, so no step of frame 30 fits. Keeping each frame within its share leaves room for the
next one.

If no step is within the share, the first step that fits is kept. When it was not the last step
encoded, it is encoded again (so the kept frame is the last `encode` call) and must still fit. If
no step fits, or the second encode does not, the result is `Unsupported(RateCap)`.

`push` returns the kept quality; the kept frame is the one from the last `encode` call.
`lowered()` counts the frames kept at a quality other than `q` (so at a `base_q_idx` other than
`q`'s), for the record.

## Limits and errors

The window holds at most 301 entries, the frame being checked included (the rate plan's `s_max`
cap; every level rejects more than 300). A 302nd frame within one second is
`Unsupported(Timing("timing: window over 301 frames"))`, a `pts` not above the previous one is
`Unsupported(Timing("timing: pts not increasing"))`; the kept-set rules make both impossible, so
they are guards. `ts = 0` or an arithmetic overflow is `Unsupported(Timing("timing"))`. Errors from
`encode` pass through unchanged.

## Golden vectors

At AV1 2.1 (3 Mbps, `MainCR` 2, `MaxDisplayRate` 8,363,520), 640x360, `ts` 600:

- M4 frame 0, `Δ` 20: `U = 432,000`, `n = 230,400`. `B <= 432,000 * 121 / 200 = 261,360`
  (`432,000 * 8,363,520 * 20 = 72,260,812,800,000 = 261,360 * 276,480,000`), that is 261,488
  bytes of frame OBUs; 261,361 fails.
- Window: the cap is 375,000 bytes per second. A window total of exactly 375,000 passes; 375,001
  fails. A sample at exactly `p(f) - ts` is outside the window.
- A single kept frame: only `5*U >= 4*B`, so `B <= 540,000`.

At AV1 2.0 (1.5 Mbps, `cap_kbps` 1500), 320x240, `ts` 600: the cap is 187,500 bytes per second.
A window total of exactly 187,500 passes; 187,501 fails.
