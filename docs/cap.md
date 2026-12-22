# AV1 byte cap

This is the specification of the `cap` module. The copy stays within its level's bitrate cap and
compressed-size bound in two places:

- **The encoder's rate cap.** av1-rs's video encoder takes a `RateCap` of `max_bytes =
  cap_kbps * 125` (the level's bitrate over one second) and `window = ts`. A frame whose unit
  (every OBU, the 2-byte temporal delimiter included) would put the units with `pts` in
  `(pts - ts, pts]` over `max_bytes` is coded again at `quality - 15`, then `quality - 30` (at
  least 0); if none fits, the encoder returns `RateCap` and leaves its state as it was, and the
  copy is `Unsupported(RateCap)`. The quality starts at `q - 15r` (`r` the gate retry), so
  every frame is at `q - 15r`, 15 or 30 below it. The cap is greedy: it holds no share for later
  frames.
- **The byte check (`ByteCap`).** After each unit, vidcopy checks the compressed-size bound,
  which the encoder does not, and the same 1 s window again on the sample bytes (without the
  temporal delimiter, so it cannot fail where the encoder's passed; it is a guard). A frame that
  fails is `Unsupported(RateCap)`. The module has no encoder dependency: the caller passes the
  level numbers and each frame's sizes.

## Inputs

- `Level`: `cap_kbps` (`MainMbps` of the chosen level in kbps, so 1500 at 2.0 and 3000 at 2.1,
  or for a Dolby Vision source the lower of that and the DV level's main-tier limit,
  `Level::with_dv`), `main_cr` (`MainCR`: 2 up to 3.1, 4 at 4.x) and `max_display_rate`
  (`MaxDisplayRate`).
- The copy's coded size `W x H` and the timescale `ts`.
- Per unit (one per kept frame), in increasing `pts`: its `pts`, its planned decode gap `Δ_t` from
  the timestamp
  pass (the last frame uses the previous gap; `None` when only one frame is kept), the sample
  bytes `B_f` (every OBU) and the frame OBU bytes (frame, frame header, metadata, tile group):
  the sample less the sequence header on a key frame, the whole sample on an inter frame.

## Rule

`n = W*H`, `U = (W*H*15) >> 3` (`seq_profile` 0, any bit depth), `B` = frame OBU bytes - 128
(saturating). `W_f` is the sum of `B_f` over the kept samples with `pts` in `(p(f) - ts, p(f))`.
Frame `f` passes when all of these hold, in `u128` checked arithmetic:

1. `8 * (W_f + B_f) <= cap_kbps * 1000` (the bitrate cap over the 1 s window ending at `f`; the
   windows ending at later frames are checked when those frames come).
2. `5*U >= 4*B`.
3. `U * MaxDisplayRate * Δ_t >= B * MainCR * n * d * ts`, where `d` is the frames decoded from the
   unit (1; 2 with a hidden frame; 0 for `show_existing`). `B` is the unit's bytes, both frames
   together, which is conservative per frame. Skipped when `Δ_t` is `None`.

The level of the cap and the check is the depth-0 level (`choose_level`), also when the copy's
frame hierarchy signals a higher one (`choose_level_depth`). Decision: 12 Mbps cap kept at
1080p30; the cap follows the depth-0 level. Reason: the cap budgets the bytes of each second of
shown video. A hidden frame changes the decode work, not the frames the viewer gets. Raising the
cap with the signalled level (4.0's 12 Mbps to 4.1's 20 Mbps) would let a depth-1 copy spend two
thirds more bytes on the same frames, and its keep rule would compare copies under different
caps. The lower level's numbers are at or below the signalled level's in every column, so the
copy conforms to the level it signals.

## Check

`check(pts, Δ_t, sizes)` passes a frame that meets the rule and adds its sample to the window;
a frame that does not is `Unsupported(RateCap)` and is not added. The frame has
already been coded and the encoder has moved on, so there is nothing to code again: the copy
stops. Before 0.3.0 (all key frames) vidcopy coded each frame itself down a ladder of five
qualities with a share rule; the encoder's own rate cap replaces it.

The record of how often the rate cap lowered a frame is in the frames themselves: a frame coded
below `q - 15r` has a higher `base_q_idx` (the pipeline tests print the count per copy,
`docs/testing.md`). A pipeline test sets the encoder's cap to 1,000 bytes a second: the copy is
`Unsupported(RateCap)` and stops early, with nothing written and most of the source unread.

## Limits and errors

The window holds at most 301 entries, the frame being checked included (the rate plan's `s_max`
cap; every level rejects more than 300). A 302nd frame within one second is
`Unsupported(Timing("timing: window over 301 frames"))`, a `pts` not above the previous one is
`Unsupported(Timing("timing: pts not increasing"))`; the kept-set rules make both impossible, so
they are guards. `ts = 0` or an arithmetic overflow is `Unsupported(Timing("timing"))`.

## Golden vectors

At AV1 2.1 (3 Mbps, `MainCR` 2, `MaxDisplayRate` 8,363,520), 640x360, `ts` 600:

- M4 frame 0, `Δ` 20: `U = 432,000`, `n = 230,400`. `B <= 432,000 * 121 / 200 = 261,360`
  (`432,000 * 8,363,520 * 20 = 72,260,812,800,000 = 261,360 * 276,480,000`), that is 261,488
  bytes of frame OBUs; 261,361 fails.
- Window: the cap is 375,000 bytes per second. A window total of exactly 375,000 passes; 375,001
  fails. A sample at exactly `p(f) - ts` is outside the window.
- A single kept frame: only `5*U >= 4*B`, so `B <= 540,000`.
- Two decoded frames in the unit (`d` 2), M4 `Δ` 20: the bound halves to `B <= 130,680` (`130,680 *
  552,960,000 = 72,260,812,800,000`), that is 130,808 bytes of frame OBUs; 130,809 fails. A unit
  with 0 decoded frames (`show_existing`) passes rule 3 at any size; only `5*U >= 4*B` bounds it.

At AV1 2.0 (1.5 Mbps, `cap_kbps` 1500), 320x240, `ts` 600: the cap is 187,500 bytes per second.
A window total of exactly 187,500 passes; 187,501 fails.
