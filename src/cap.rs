//! The byte cap of the all-intra AV1 copy (`docs/cap.md`): the bitrate cap over a sliding 1 s
//! window and the compressed-size bound, held per frame by a fixed quality ladder.
//!
//! No encoder dependency: the caller passes the level numbers and an `encode(quality)` closure.

use std::collections::VecDeque;

use crate::arith::sub;
use crate::{Error, Unsupported};

const TIMING: Error = Error::Unsupported(Unsupported::Timing("timing"));
const PTS_ORDER: Error = Error::Unsupported(Unsupported::Timing("timing: pts not increasing"));
const WINDOW_FULL: Error =
    Error::Unsupported(Unsupported::Timing("timing: window over 301 frames"));
const RATE_CAP: Error = Error::Unsupported(Unsupported::RateCap);

/// Window entries, the frame being checked included: the rate plan's `s_max` cap. Every level
/// rejects more than 300.
const WINDOW_CAP: usize = 301;

/// Ladder steps (`q`, `q - 15`, ..., `q - 60`) and the step size.
const STEPS: u8 = 5;
const STEP: u8 = 15;

/// The numbers of the chosen AV1 level (Main tier).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Level {
    /// The bitrate cap in kbps (1000 bits per second): `MainMbps` x 1000 (1500 at 2.0), or for
    /// a Dolby Vision source the lower of that and the DV level's main-tier limit.
    pub cap_kbps: u32,
    /// `MainCR`: 2 up to 3.1, 4 at 4.x, 6 at 5.0, 8 from 5.1.
    pub main_cr: u32,
    /// `MaxDisplayRate`, luma samples per second.
    pub max_display_rate: u64,
}

impl Level {
    /// The Main-tier numbers of AV1 `seq_level_idx` (`(major - 2) * 4 + minor`), from the
    /// spec's Annex A.3 table (as in libaom `av1_level_defs`): 2.0, 2.1, 3.0, 3.1, 4.0, 4.1, 5.0
    /// and 5.1. Any other index, a higher level or one the spec leaves undefined, is
    /// `Unsupported(LevelLimit)`: 5.1 is the highest level a copy may use.
    pub fn av1(seq_level_idx: u8) -> Result<Self, Error> {
        let (cap_kbps, main_cr, max_display_rate) = match seq_level_idx {
            0 => (1500, 2, 4_423_680),
            1 => (3000, 2, 8_363_520),
            4 => (6000, 2, 19_975_680),
            5 => (10_000, 2, 31_950_720),
            8 => (12_000, 4, 70_778_880),
            9 => (20_000, 4, 141_557_760),
            12 => (30_000, 6, 267_386_880),
            13 => (40_000, 8, 534_773_760),
            _ => return Err(Error::Unsupported(Unsupported::LevelLimit)),
        };
        Ok(Self {
            cap_kbps,
            main_cr,
            max_display_rate,
        })
    }
}

/// The size of one encoded frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Encoded {
    /// The whole sample, every OBU included: what the window counts.
    pub sample_bytes: u64,
    /// The frame's OBUs (frame, frame header, metadata, tile group); `B` is this minus 128.
    pub frame_obu_bytes: u64,
}

/// The byte cap state for one copy: the `(pts, bytes)` of the kept samples of the last second.
#[derive(Debug, Clone)]
pub struct ByteCap {
    level: Level,
    /// `n = W*H` and `U = (W*H*15) >> 3` (`seq_profile` 0).
    n: u128,
    u: u128,
    ts: u32,
    q: u8,
    start: u8,
    window: VecDeque<(i64, u64)>,
    sum: u128,
    lowered: u64,
}

impl ByteCap {
    /// A cap for a `w x h` copy at timescale `ts` and quality `q`. `retry` is the gate retry
    /// number `r`: every frame's ladder starts at `q - 15r` (saturating at 0). `ts = 0` is
    /// `Timing`.
    pub fn new(level: Level, w: u32, h: u32, ts: u32, q: u8, retry: u32) -> Result<Self, Error> {
        if ts == 0 {
            return Err(TIMING);
        }
        let n = mul(u128::from(w), u128::from(h))?;
        let u = mul(n, 15)?.checked_div(8).ok_or(TIMING)?;
        let start =
            u8::try_from(u32::from(q).saturating_sub(retry.saturating_mul(15))).unwrap_or(0);
        Ok(Self {
            level,
            n,
            u,
            ts,
            q,
            start,
            window: VecDeque::with_capacity(WINDOW_CAP),
            sum: 0,
            lowered: 0,
        })
    }

    /// Encodes the next kept frame, `pts` in increasing order, down the ladder `s`, `s - 15`, ...,
    /// `s - 60` (saturating at 0, a repeated quality not re-encoded), `s` the start of [`new`],
    /// and returns the first quality that fits and is within the frame's share. If no step is
    /// within the share, the first step that fits is kept (encoded again if it was not the last
    /// step encoded). The kept frame is the one from the last `encode` call. `delta` is the
    /// frame's decode gap `Δ_t` in ticks (the last frame uses the previous gap), `None` for a
    /// single kept frame.
    ///
    /// A frame fits when `8 * (W_f + B_f) <= cap_kbps * 1000` (`W_f` the bytes of the kept
    /// samples with `pts` in `(pts - ts, pts)`, `B_f` its `sample_bytes`), `5*U >= 4*B` and,
    /// with `delta`, `U * MaxDisplayRate * Δ_t >= B * MainCR * n * ts`. It is within its share
    /// when `8 * B_f * ts <= cap_kbps * 1000 * Δ_t` (always without `delta`): a greedy ladder
    /// that keeps frames above their share can fill the window so that no step of a later
    /// frame fits.
    ///
    /// Errors: no step fits, or the fallback's second encode no longer fits, is `RateCap`; a
    /// `pts` not above the last, more than 301 frames in one second, or an overflow is `Timing`;
    /// `encode`'s own errors pass through.
    ///
    /// [`new`]: ByteCap::new
    pub fn push<E: From<Error>>(
        &mut self,
        pts: i64,
        delta: Option<u64>,
        mut encode: impl FnMut(u8) -> Result<Encoded, E>,
    ) -> Result<u8, E> {
        if self.window.back().is_some_and(|&(last, _)| last >= pts) {
            return Err(PTS_ORDER.into());
        }
        let start = sub(i128::from(pts), i128::from(self.ts))?;
        while let Some(&(p, b)) = self.window.front() {
            if i128::from(p) > start {
                break;
            }
            self.window.pop_front();
            self.sum = self.sum.saturating_sub(u128::from(b));
        }
        if self.window.len() >= WINDOW_CAP {
            return Err(WINDOW_FULL.into());
        }
        let mut prev = None;
        let mut fallback = None;
        for i in 0..STEPS {
            let quality = self.start.saturating_sub(STEP.saturating_mul(i));
            if prev == Some(quality) {
                break;
            }
            prev = Some(quality);
            let e = encode(quality)?;
            if !self.fits(e, delta)? {
                continue;
            }
            if self.within_share(e, delta)? {
                return self.keep(pts, quality, e).map_err(E::from);
            }
            if fallback.is_none() {
                fallback = Some((quality, e));
            }
        }
        let Some((quality, mut e)) = fallback else {
            return Err(RATE_CAP.into());
        };
        if prev != Some(quality) {
            e = encode(quality)?;
            if !self.fits(e, delta)? {
                return Err(RATE_CAP.into());
            }
        }
        self.keep(pts, quality, e).map_err(E::from)
    }

    fn keep(&mut self, pts: i64, quality: u8, e: Encoded) -> Result<u8, Error> {
        self.window.push_back((pts, e.sample_bytes));
        self.sum = self
            .sum
            .checked_add(u128::from(e.sample_bytes))
            .ok_or(TIMING)?;
        if quality != self.q {
            self.lowered = self.lowered.saturating_add(1);
        }
        Ok(quality)
    }

    /// `8 * B_f * ts <= cap_kbps * 1000 * Δ_t`; true without `delta`.
    fn within_share(&self, e: Encoded, delta: Option<u64>) -> Result<bool, Error> {
        let Some(delta) = delta else {
            return Ok(true);
        };
        let lhs = mul(mul(8, u128::from(e.sample_bytes))?, u128::from(self.ts))?;
        let rhs = mul(
            mul(u128::from(self.level.cap_kbps), 1000)?,
            u128::from(delta),
        )?;
        Ok(lhs <= rhs)
    }

    /// Frames kept at a quality other than `q` (so at a `base_q_idx` other than `q`'s), for the
    /// record.
    pub fn lowered(&self) -> u64 {
        self.lowered
    }

    fn fits(&self, e: Encoded, delta: Option<u64>) -> Result<bool, Error> {
        let window = self
            .sum
            .checked_add(u128::from(e.sample_bytes))
            .ok_or(TIMING)?;
        if mul(8, window)? > mul(u128::from(self.level.cap_kbps), 1000)? {
            return Ok(false);
        }
        let b = u128::from(e.frame_obu_bytes.saturating_sub(128));
        if mul(5, self.u)? < mul(4, b)? {
            return Ok(false);
        }
        let Some(delta) = delta else {
            return Ok(true);
        };
        let lhs = mul(
            mul(self.u, u128::from(self.level.max_display_rate))?,
            u128::from(delta),
        )?;
        let rhs = mul(
            mul(mul(b, u128::from(self.level.main_cr))?, self.n)?,
            u128::from(self.ts),
        )?;
        Ok(lhs >= rhs)
    }
}

fn mul(a: u128, b: u128) -> Result<u128, Error> {
    a.checked_mul(b).ok_or(TIMING)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AV1 2.1: 3 Mbps, `MainCR` 2, `MaxDisplayRate` 8,363,520.
    const L21: Level = Level {
        cap_kbps: 3000,
        main_cr: 2,
        max_display_rate: 8_363_520,
    };

    fn m4(q: u8, retry: u32) -> ByteCap {
        ByteCap::new(L21, 640, 360, 600, q, retry).unwrap()
    }

    fn sized(sample_bytes: u64, frame_obu_bytes: u64) -> Result<Encoded, Error> {
        Ok(Encoded {
            sample_bytes,
            frame_obu_bytes,
        })
    }

    #[test]
    fn av1_levels() {
        // The design's table: 2.1 for M4, 3.0 at 640x360 60, 4.0/4.1 at 1080p30/60, 5.0/5.1.
        assert_eq!(Level::av1(1), Ok(L21));
        let rows = [
            (0, 1500, 2, 4_423_680),
            (4, 6000, 2, 19_975_680),
            (5, 10_000, 2, 31_950_720),
            (8, 12_000, 4, 70_778_880),
            (9, 20_000, 4, 141_557_760),
            (12, 30_000, 6, 267_386_880),
            (13, 40_000, 8, 534_773_760),
        ];
        for (idx, cap_kbps, main_cr, max_display_rate) in rows {
            let want = Level {
                cap_kbps,
                main_cr,
                max_display_rate,
            };
            assert_eq!(Level::av1(idx), Ok(want), "{idx}");
        }
        // Reserved indices (2.2, 2.3, 3.2, 3.3, 4.2, 4.3), 5.2 and above, and 31 (no level).
        for idx in [2, 3, 6, 7, 10, 11, 14, 15, 16, 19, 23, 31] {
            assert_eq!(
                Level::av1(idx),
                Err(Error::Unsupported(Unsupported::LevelLimit)),
                "{idx}"
            );
        }
        // The display rates fit their rows: 640x360 at 30 and 60, 1080p at 60, 120 and 240.
        assert!(230_400 * 30 <= Level::av1(1).unwrap().max_display_rate);
        assert!(230_400 * 60 > Level::av1(1).unwrap().max_display_rate);
        assert!(230_400 * 60 <= Level::av1(4).unwrap().max_display_rate);
        assert!(2_073_600 * 60 <= Level::av1(9).unwrap().max_display_rate);
        assert!(2_073_600 * 120 <= Level::av1(12).unwrap().max_display_rate);
        assert!(2_073_600 * 240 <= Level::av1(13).unwrap().max_display_rate);
    }

    #[test]
    fn m4_ratio_vector() {
        // B <= 261,360 (U = 432,000, bound 200/121), that is 261,488 bytes of frame OBUs.
        let mut cap = m4(85, 0);
        assert_eq!(cap.push(0, Some(20), |_| sized(261_488, 261_488)), Ok(85));
        let mut cap = m4(85, 0);
        assert_eq!(
            cap.push(0, Some(20), |_| sized(261_489, 261_489)),
            Err(RATE_CAP)
        );
    }

    #[test]
    fn window_375000() {
        // 3 Mbps is 375,000 bytes per second; frame OBUs small so only the window binds.
        let mut cap = m4(85, 0);
        assert_eq!(cap.push(0, Some(300), |_| sized(300_000, 0)), Ok(85));
        assert_eq!(cap.push(300, Some(300), |_| sized(75_000, 0)), Ok(85));
        let mut cap = m4(85, 0);
        assert_eq!(cap.push(0, Some(300), |_| sized(300_000, 0)), Ok(85));
        assert_eq!(
            cap.push(300, Some(300), |_| sized(75_001, 0)),
            Err(RATE_CAP)
        );
        // A sample at exactly p(f) - ts is outside the window; one tick later it is inside.
        let mut cap = m4(85, 0);
        assert_eq!(cap.push(0, Some(600), |_| sized(300_000, 0)), Ok(85));
        assert_eq!(cap.push(600, Some(600), |_| sized(375_000, 0)), Ok(85));
        let mut cap = m4(85, 0);
        assert_eq!(cap.push(0, Some(599), |_| sized(1, 0)), Ok(85));
        assert_eq!(
            cap.push(599, Some(599), |_| sized(375_000, 0)),
            Err(RATE_CAP)
        );
    }

    #[test]
    fn window_187500() {
        // AV1 2.0: 1.5 Mbps is 187,500 bytes per second.
        let l20 = Level {
            cap_kbps: 1500,
            main_cr: 2,
            max_display_rate: 4_423_680,
        };
        let mut cap = ByteCap::new(l20, 320, 240, 600, 85, 0).unwrap();
        assert_eq!(cap.push(0, None, |_| sized(187_500, 0)), Ok(85));
        let mut cap = ByteCap::new(l20, 320, 240, 600, 85, 0).unwrap();
        assert_eq!(cap.push(0, None, |_| sized(187_501, 0)), Err(RATE_CAP));
    }

    #[test]
    fn ladder() {
        // Steps 0 and 1 do not fit, step 2 does; the next frame starts again at q.
        let mut cap = m4(85, 0);
        let mut asked = Vec::new();
        let got = cap.push(0, Some(20), |q| {
            asked.push(q);
            sized(if q > 55 { 400_000 } else { 100 }, 0)
        });
        assert_eq!((got, asked), (Ok(55), vec![85, 70, 55]));
        assert_eq!(cap.lowered(), 1);
        let mut asked = Vec::new();
        let got = cap.push(20, Some(20), |q| {
            asked.push(q);
            sized(100, 0)
        });
        assert_eq!((got, asked), (Ok(85), vec![85]));
        assert_eq!(cap.lowered(), 1);

        // All five steps fail.
        let mut asked = Vec::new();
        let got = m4(85, 0).push(0, Some(20), |q| {
            asked.push(q);
            sized(400_000, 0)
        });
        assert_eq!((got, asked), (Err(RATE_CAP), vec![85, 70, 55, 40, 25]));

        // q = 10 saturates to 0, and 0 is encoded once.
        let mut asked = Vec::new();
        let got = m4(10, 0).push(0, Some(20), |q| {
            asked.push(q);
            sized(400_000, 0)
        });
        assert_eq!((got, asked), (Err(RATE_CAP), vec![10, 0]));

        // Retry 1 starts at q - 15, and its first step counts as lowered.
        let mut cap = m4(85, 1);
        let mut asked = Vec::new();
        let got = cap.push(0, Some(20), |q| {
            asked.push(q);
            sized(400_000, 0)
        });
        assert_eq!((got, asked), (Err(RATE_CAP), vec![70, 55, 40, 25, 10]));
        let mut cap = m4(85, 1);
        assert_eq!(cap.push(0, Some(20), |_| sized(100, 0)), Ok(70));
        assert_eq!(cap.lowered(), 1);
        // A retry past q starts at 0.
        assert_eq!(m4(85, u32::MAX).push(0, None, |_| sized(100, 0)), Ok(0));
    }

    #[test]
    fn share_cfr() {
        // 30 fps (Δ 20 at ts 600): the share is 12,500 bytes. q 85 frames of 12,900 B would
        // fill 29 * 12,900 = 374,100 B, so frame 30 failed every step under the greedy rule.
        let mut cap = m4(85, 0);
        for f in 0..60 {
            let got = cap.push(f * 20, Some(20), |q| {
                sized(if q == 85 { 12_900 } else { 9_200 }, 0)
            });
            assert_eq!(got, Ok(70), "{f}");
            assert!(cap.sum <= 375_000, "{f}");
        }
    }

    #[test]
    fn share_fallback() {
        // No step within the 12,500 B share; 70 is the first that fits, encoded again last.
        let mut cap = m4(85, 0);
        let mut asked = Vec::new();
        let got = cap.push(0, Some(20), |q| {
            asked.push(q);
            sized(
                if q == 85 {
                    400_000
                } else {
                    20_000 + u64::from(q)
                },
                0,
            )
        });
        assert_eq!((got, asked), (Ok(70), vec![85, 70, 55, 40, 25, 70]));
        assert_eq!(cap.sum, 20_070);
        assert_eq!(cap.lowered(), 1);
        // The first that fits is the last encoded: no second encode.
        let mut cap = m4(10, 0);
        let mut asked = Vec::new();
        let got = cap.push(0, Some(20), |q| {
            asked.push(q);
            sized(if q == 10 { 400_000 } else { 20_000 }, 0)
        });
        assert_eq!((got, asked), (Ok(0), vec![10, 0]));
        assert_eq!(cap.sum, 20_000);
        // The second encode no longer fits.
        let mut asked = Vec::new();
        let got = m4(85, 0).push(0, Some(20), |q| {
            asked.push(q);
            let again = asked.len() > 5;
            sized(if q == 85 || again { 400_000 } else { 20_000 }, 0)
        });
        assert_eq!((got, asked), (Err(RATE_CAP), vec![85, 70, 55, 40, 25, 70]));
    }

    /// 640x360 at AV1 2.1 with the MP4 timescale of the copy, 15360.
    fn m4a(q: u8) -> ByteCap {
        ByteCap::new(L21, 640, 360, 15_360, q, 0).unwrap()
    }

    #[test]
    fn share_m4a_trace() {
        // The CI trace: ts 15360, Δ 512 (30 fps). Share: 3,000,000 * 512 / (8 * 15360)
        // = 1,536,000,000 / 122,880 = 12,500 B. Window: 3,000,000 / 8 = 375,000 B.
        assert_eq!(3_000_000u64 * 512 / (8 * 15_360), 12_500);
        // The old failure: 29 frames of 12,900 B are 374,100 B; frame 30 at q85 (12,594 B)
        // makes 386,694 B > 375,000, and even q25 (3,427 B) makes 377,527 B.
        assert_eq!(29 * 12_900, 374_100);
        assert_eq!(374_100 + 12_594, 386_694);
        assert_eq!(374_100 + 3_427, 377_527);
        let trace = |q: u8| match q {
            85 => 12_594,
            70 => 9_203,
            55 => 6_429,
            40 => 4_447,
            _ => 3_427,
        };
        // Without a gap the share is not checked: the greedy rule. Frame 30 fails every step.
        let mut cap = m4a(85);
        for i in 0..29i64 {
            assert_eq!(cap.push(i * 512, None, |_| sized(12_900, 12_900)), Ok(85));
        }
        assert_eq!(cap.sum, 374_100);
        let got = cap.push(29 * 512, None, |q| sized(trace(q), trace(q)));
        assert_eq!(got, Err(RATE_CAP));
        // Now: q85 at 12,900 B is over its share (8 * 12,900 * 15,360 = 1,585,152,000 >
        // 1,536,000,000), q70 at 9,203 B is within it (1,130,864,640). 30 frames fill the
        // window ((pts - 15360, pts] holds pts - 512k for k = 0..29), so the most it holds is
        // 30 * 9,203 = 276,090 B.
        let size = |q: u8| if q == 85 { 12_900 } else { trace(q) };
        let mut cap = m4a(85);
        for i in 0..60i64 {
            let got = cap.push(i * 512, Some(512), |q| sized(size(q), size(q)));
            assert_eq!(got, Ok(70), "{i}");
            assert!(cap.sum <= 375_000, "{i}");
            let kept = u128::try_from(i.min(29) + 1).unwrap();
            assert_eq!(cap.sum, kept * 9_203, "{i}");
        }
        assert_eq!(cap.sum, 276_090);
        assert_eq!(cap.lowered(), 60);
    }

    #[test]
    fn share_fallback_golden() {
        // ts 15360, Δ 512: share 12,500 B, and every step is 13,000 B or more, so none is
        // within it. 20,000 B fits the empty window (20,000 <= 375,000; B = 19,872 <= 261,360),
        // so q85 is the fallback, encoded again after q25: calls 85, 70, 55, 40, 25, 85.
        let size = |q: u8| match q {
            85 => 20_000,
            70 => 18_000,
            55 => 16_000,
            40 => 14_000,
            _ => 13_000,
        };
        let mut cap = m4a(85);
        let mut asked = Vec::new();
        let got = cap.push(0, Some(512), |q| {
            asked.push(q);
            sized(size(q), size(q))
        });
        assert_eq!((got, asked), (Ok(85), vec![85, 70, 55, 40, 25, 85]));
        assert_eq!(cap.sum, 20_000);
        assert_eq!(cap.lowered(), 0);
    }

    #[test]
    fn share_vfr() {
        // ts 600, gaps 15, 25, 10 repeated: pts 0, 15, 40, 50, 65, 90, 100, ... (50 ticks per 3
        // frames). share(Δ) = 3,000,000 * Δ / (8 * 600) = 625 * Δ exactly: 9,375, 15,625 and
        // 6,250 B. q85 = 2 * share is over it, q70 = share is within it (8 * 625Δ * 600 =
        // 3,000,000Δ). A frame's kept bytes are 625 times its gap, so a window of frames j..i
        // holds 625 * (pts[i + 1] - pts[j]). From frame 35 on, (pts - 600, pts] holds frames
        // i - 35..=i (600 ticks = 12 periods = 36 frames), so the sum is 625 * 600 = 375,000
        // exactly: frame 35 at pts 590 holds 0..=35, 625 * pts[36] = 625 * 600; frame 34 at
        // 565 holds 625 * pts[35] = 625 * 590 = 368,750. The last frame (90, at pts 1500, gap
        // 15) uses the previous gap, 10: frames 55..=89 hold 625 * (1500 - 915) = 365,625, plus
        // 6,250 is 371,875. 91 frames, so the last one's previous gap (10) is not above its own
        // (15); with 90 frames the last (gap 10) would use 25: 625 * (600 - 10 + 25) = 384,375
        // > 375,000.
        let share = |delta: i64| u64::try_from(3_000_000 * delta / (8 * 600)).unwrap();
        assert_eq!((share(15), share(25), share(10)), (9_375, 15_625, 6_250));
        let size = |q: u8, delta: i64| match q {
            85 => 2 * share(delta),
            70 => share(delta),
            55 => share(delta) / 2,
            40 => share(delta) / 4,
            _ => share(delta) / 8,
        };
        let n = 91;
        // pts[i] = 50 * (i / 3) + [0, 15, 40][i % 3]; one past the last frame for its gap.
        let pts: Vec<i64> = (0..=n)
            .map(|i| 50 * (i / 3) as i64 + [0, 15, 40][i % 3])
            .collect();
        let mut cap = m4(85, 0);
        let mut kept: Vec<(i64, u64)> = Vec::new();
        for i in 0..n {
            let delta = if i + 1 < n {
                pts[i + 1] - pts[i]
            } else {
                pts[i] - pts[i - 1]
            };
            let got = cap.push(pts[i], Some(delta as u64), |q| {
                sized(size(q, delta), size(q, delta))
            });
            assert_eq!(got, Ok(70), "{i}");
            kept.push((pts[i], size(70, delta)));
            let window: u64 = kept
                .iter()
                .filter(|&&(p, _)| p > pts[i] - 600)
                .map(|&(_, b)| b)
                .sum();
            assert!(window <= 375_000, "{i}");
            assert_eq!(u128::from(window), cap.sum, "{i}");
            match i {
                34 => assert_eq!(window, 368_750),
                35..=89 => assert_eq!(window, 375_000, "{i}"),
                90 => assert_eq!(window, 371_875),
                _ => {}
            }
        }
        assert_eq!(pts[90], 1_500);
        assert_eq!(cap.lowered(), 91);
        // q70 one byte over the share (9,376 B at Δ 15) is not kept; q55 (4,687 B) is.
        let mut asked = Vec::new();
        let got = m4(85, 0).push(0, Some(15), |q| {
            asked.push(q);
            let b = if q == 70 { 9_376 } else { size(q, 15) };
            sized(b, b)
        });
        assert_eq!((got, asked), (Ok(55), vec![85, 70, 55]));
    }

    #[test]
    fn share_skipped_without_delta() {
        let mut cap = m4(85, 0);
        let mut asked = Vec::new();
        let got = cap.push(0, None, |q| {
            asked.push(q);
            sized(300_000, 0)
        });
        assert_eq!((got, asked), (Ok(85), vec![85]));
        // With a gap the same frame is above its share and walks the ladder.
        let mut cap = m4(85, 0);
        let mut asked = Vec::new();
        let got = cap.push(0, Some(20), |q| {
            asked.push(q);
            sized(300_000, 0)
        });
        assert_eq!((got, asked), (Ok(85), vec![85, 70, 55, 40, 25, 85]));
    }

    #[test]
    fn single_frame() {
        // Without a gap only 5U >= 4B applies: B <= 540,000.
        let mut cap = m4(85, 0);
        assert_eq!(cap.push(0, None, |_| sized(0, 540_128)), Ok(85));
        let mut cap = m4(85, 0);
        assert_eq!(cap.push(0, None, |_| sized(0, 540_129)), Err(RATE_CAP));
        // The same frame with a gap breaks the per-unit bound.
        let mut cap = m4(85, 0);
        assert_eq!(cap.push(0, Some(20), |_| sized(0, 540_128)), Err(RATE_CAP));
    }

    #[test]
    fn errors() {
        assert_eq!(ByteCap::new(L21, 640, 360, 0, 85, 0).err(), Some(TIMING));
        let mut cap = m4(85, 0);
        assert_eq!(cap.push(10, Some(20), |_| sized(1, 0)), Ok(85));
        assert_eq!(cap.push(10, Some(20), |_| sized(1, 0)), Err(PTS_ORDER));
        assert_eq!(cap.push(9, Some(20), |_| sized(1, 0)), Err(PTS_ORDER));
        // 301 frames in one second pass the window bound; the 302nd is rejected.
        let mut cap = m4(85, 0);
        for p in 0..301 {
            assert_eq!(cap.push(p, Some(1), |_| sized(1, 0)), Ok(85));
        }
        assert_eq!(cap.push(301, Some(1), |_| sized(1, 0)), Err(WINDOW_FULL));
        // encode's own error passes through.
        let mut cap = m4(85, 0);
        let fail = Error::Invalid("encode");
        assert_eq!(cap.push(0, None, |_| Err(fail)), Err(fail));
    }
}
