//! The byte check of the AV1 copy (`docs/cap.md`): the compressed-size bound and the bitrate cap
//! over a sliding 1 s window, checked on every frame the encoder returns. The encoder holds the
//! window itself (av1's `RateCap`); the check here is an independent guard, and the only check
//! of the compressed-size bound.
//!
//! No encoder dependency: the caller passes the level numbers and each frame's sizes.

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

/// The numbers of the chosen AV1 level (Main tier).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Level {
    /// The bitrate cap in kbps (1000 bits per second): `MainMbps` x 1000 (1500 at 2.0);
    /// [`Level::with_dv`] lowers it for a Dolby Vision source.
    pub cap_kbps: u32,
    /// `MainCR`: 2 up to 3.1, 4 at 4.x.
    pub main_cr: u32,
    /// `MaxDisplayRate`, luma samples per second.
    pub max_display_rate: u64,
}

impl Level {
    /// The Main-tier numbers of AV1 `seq_level_idx` (`(major - 2) * 4 + minor`), from the
    /// spec's Annex A.3 table (as in libaom `av1_level_defs`): 2.0, 2.1, 3.0, 3.1, 4.0 and 4.1.
    /// Any other index, a higher level or one the spec leaves undefined, is
    /// `Unsupported(LevelLimit)`: 4.1 is the highest level a copy may use until a level 5 copy
    /// is proven to decode on hardware.
    pub fn av1(seq_level_idx: u8) -> Result<Self, Error> {
        let (cap_kbps, main_cr, max_display_rate) = match seq_level_idx {
            0 => (1500, 2, 4_423_680),
            1 => (3000, 2, 8_363_520),
            4 => (6000, 2, 19_975_680),
            5 => (10_000, 2, 31_950_720),
            8 => (12_000, 4, 70_778_880),
            9 => (20_000, 4, 141_557_760),
            _ => return Err(Error::Unsupported(Unsupported::LevelLimit)),
        };
        Ok(Self {
            cap_kbps,
            main_cr,
            max_display_rate,
        })
    }

    /// This level with its cap lowered to a Dolby Vision level's main-tier rate `dv_mbps` (Mbps)
    /// when that is lower: the cap of a copy of a Dolby Vision source.
    pub fn with_dv(self, dv_mbps: u32) -> Self {
        Self {
            cap_kbps: self.cap_kbps.min(dv_mbps.saturating_mul(1000)),
            ..self
        }
    }
}

/// The size of one encoded sample (temporal unit).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Encoded {
    /// The whole sample, every OBU included: what the window counts.
    pub sample_bytes: u64,
    /// The frame's OBUs (frame, frame header, metadata, tile group); `B` is this minus 128.
    pub frame_obu_bytes: u64,
    /// The frames decoded from the sample: 1; 2 with a hidden frame; 0 for a `show_existing_frame`.
    pub decoded_frames: u32,
}

/// The byte check state for one copy: the `(pts, bytes)` of the kept samples of the last second.
#[derive(Debug, Clone)]
pub struct ByteCap {
    level: Level,
    /// `n = W*H` and `U = (W*H*15) >> 3` (`seq_profile` 0).
    n: u128,
    u: u128,
    ts: u32,
    window: VecDeque<(i64, u64)>,
    sum: u128,
}

impl ByteCap {
    /// The check for a `w x h` copy at timescale `ts`. `ts = 0` is `Timing`.
    pub fn new(level: Level, w: u32, h: u32, ts: u32) -> Result<Self, Error> {
        if ts == 0 {
            return Err(TIMING);
        }
        let n = mul(u128::from(w), u128::from(h))?;
        let u = mul(n, 15)?.checked_div(8).ok_or(TIMING)?;
        Ok(Self {
            level,
            n,
            u,
            ts,
            window: VecDeque::with_capacity(WINDOW_CAP),
            sum: 0,
        })
    }

    /// Checks the next kept frame, `pts` in increasing order, and on success adds it to the
    /// window. `delta` is the frame's decode gap `Δ_t` in ticks (the last frame uses the previous
    /// gap), `None` for a single kept frame.
    ///
    /// A frame passes when `8 * (W_f + B_f) <= cap_kbps * 1000` (`W_f` the bytes of the kept
    /// samples with `pts` in `(pts - ts, pts)`, `B_f` its `sample_bytes`), `5*U >= 4*B` and, with
    /// `delta`, `U * MaxDisplayRate * Δ_t >= B * MainCR * n * d * ts` (`d` the decoded frames).
    ///
    /// Errors: a frame that does not pass is `RateCap`; a `pts` not above the last, more than
    /// 301 frames in one second, or an overflow is `Timing`.
    pub fn check(&mut self, pts: i64, delta: Option<u64>, e: Encoded) -> Result<(), Error> {
        if self.window.back().is_some_and(|&(last, _)| last >= pts) {
            return Err(PTS_ORDER);
        }
        let start = sub(i128::from(pts), i128::from(self.ts))?;
        // The window changes only once the frame passes: what leaves it is counted first.
        let gone = self
            .window
            .partition_point(|&(p, _)| i128::from(p) <= start);
        let held = self
            .window
            .iter()
            .take(gone)
            .fold(self.sum, |s, &(_, b)| s.saturating_sub(u128::from(b)));
        if self.window.len().saturating_sub(gone) >= WINDOW_CAP {
            return Err(WINDOW_FULL);
        }
        if !self.fits(held, e, delta)? {
            return Err(RATE_CAP);
        }
        let sum = held.checked_add(u128::from(e.sample_bytes)).ok_or(TIMING)?;
        self.window.drain(..gone);
        self.window.push_back((pts, e.sample_bytes));
        self.sum = sum;
        Ok(())
    }

    fn fits(&self, held: u128, e: Encoded, delta: Option<u64>) -> Result<bool, Error> {
        let window = held.checked_add(u128::from(e.sample_bytes)).ok_or(TIMING)?;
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
        let decoded = mul(self.n, u128::from(e.decoded_frames))?;
        let rhs = mul(
            mul(mul(b, u128::from(self.level.main_cr))?, decoded)?,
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

    fn m4() -> ByteCap {
        ByteCap::new(L21, 640, 360, 600).unwrap()
    }

    fn sized(sample_bytes: u64, frame_obu_bytes: u64) -> Encoded {
        Encoded {
            sample_bytes,
            frame_obu_bytes,
            decoded_frames: 1,
        }
    }

    #[test]
    fn av1_levels() {
        // The design's table: 2.1 for M4, 3.0 at 640x360 60, 4.0/4.1 at 1080p30/60.
        assert_eq!(Level::av1(1), Ok(L21));
        let rows = [
            (0, 1500, 2, 4_423_680),
            (4, 6000, 2, 19_975_680),
            (5, 10_000, 2, 31_950_720),
            (8, 12_000, 4, 70_778_880),
            (9, 20_000, 4, 141_557_760),
        ];
        for (idx, cap_kbps, main_cr, max_display_rate) in rows {
            let want = Level {
                cap_kbps,
                main_cr,
                max_display_rate,
            };
            assert_eq!(Level::av1(idx), Ok(want), "{idx}");
        }
        // Reserved indices (2.2, 2.3, 3.2, 3.3, 4.2, 4.3), 5.0 and above, and 31 (no level).
        for idx in [2, 3, 6, 7, 10, 11, 12, 13, 14, 15, 16, 19, 23, 31] {
            assert_eq!(
                Level::av1(idx),
                Err(Error::Unsupported(Unsupported::LevelLimit)),
                "{idx}"
            );
        }
        // The display rates fit their rows: 640x360 at 30 and 60, 1080p at 60.
        assert!(230_400 * 30 <= Level::av1(1).unwrap().max_display_rate);
        assert!(230_400 * 60 > Level::av1(1).unwrap().max_display_rate);
        assert!(230_400 * 60 <= Level::av1(4).unwrap().max_display_rate);
        assert!(2_073_600 * 60 <= Level::av1(9).unwrap().max_display_rate);
    }

    #[test]
    fn dv_cap() {
        // AV1 5.0 (30 Mbps, beyond what `Level::av1` gives today) against DV level 04 (20): the
        // DV cap binds and nothing else changes.
        let l50 = Level {
            cap_kbps: 30_000,
            main_cr: 4,
            max_display_rate: 267_386_880,
        };
        let want = Level {
            cap_kbps: 20_000,
            ..l50
        };
        assert_eq!(l50.with_dv(20), want);
        // AV1 4.1 against DV 06 (25): the AV1 cap stays; so does any cap against `u32::MAX`.
        let l41 = Level::av1(9).unwrap();
        assert_eq!(l41.with_dv(25), l41);
        assert_eq!(l41.with_dv(u32::MAX), l41);
    }

    #[test]
    fn m4_ratio_vector() {
        // B <= 261,360 (U = 432,000, bound 200/121), that is 261,488 bytes of frame OBUs.
        assert_eq!(m4().check(0, Some(20), sized(261_488, 261_488)), Ok(()));
        assert_eq!(
            m4().check(0, Some(20), sized(261_489, 261_489)),
            Err(RATE_CAP)
        );
    }

    #[test]
    fn window_375000() {
        // 3 Mbps is 375,000 bytes per second; frame OBUs small so only the window binds.
        let mut cap = m4();
        assert_eq!(cap.check(0, Some(300), sized(300_000, 0)), Ok(()));
        assert_eq!(cap.check(300, Some(300), sized(75_000, 0)), Ok(()));
        let mut cap = m4();
        assert_eq!(cap.check(0, Some(300), sized(300_000, 0)), Ok(()));
        assert_eq!(cap.check(300, Some(300), sized(75_001, 0)), Err(RATE_CAP));
        // A frame that fails is not added: the same frame one byte smaller then passes.
        assert_eq!(cap.check(300, Some(300), sized(75_000, 0)), Ok(()));
        assert_eq!(cap.sum, 375_000);
        // A sample at exactly p(f) - ts is outside the window; one tick later it is inside.
        let mut cap = m4();
        assert_eq!(cap.check(0, Some(600), sized(300_000, 0)), Ok(()));
        assert_eq!(cap.check(600, Some(600), sized(375_000, 0)), Ok(()));
        let mut cap = m4();
        assert_eq!(cap.check(0, Some(599), sized(1, 0)), Ok(()));
        assert_eq!(cap.check(599, Some(599), sized(375_000, 0)), Err(RATE_CAP));
    }

    #[test]
    fn window_187500() {
        // AV1 2.0: 1.5 Mbps is 187,500 bytes per second.
        let l20 = Level {
            cap_kbps: 1500,
            main_cr: 2,
            max_display_rate: 4_423_680,
        };
        let mut cap = ByteCap::new(l20, 320, 240, 600).unwrap();
        assert_eq!(cap.check(0, None, sized(187_500, 0)), Ok(()));
        let mut cap = ByteCap::new(l20, 320, 240, 600).unwrap();
        assert_eq!(cap.check(0, None, sized(187_501, 0)), Err(RATE_CAP));
    }

    #[test]
    fn decoded_frames_scale_the_ratio_bound() {
        // Two decoded frames halve the bound: B <= 130,680, that is 130,808 bytes of frame OBUs.
        let two = |bytes| Encoded {
            decoded_frames: 2,
            ..sized(bytes, bytes)
        };
        assert_eq!(m4().check(0, Some(20), two(130_808)), Ok(()));
        assert_eq!(m4().check(0, Some(20), two(130_809)), Err(RATE_CAP));
        // A `show_existing_frame` unit decodes nothing: only 5U >= 4B (540,128) applies.
        let none = Encoded {
            decoded_frames: 0,
            ..sized(0, 540_128)
        };
        assert_eq!(m4().check(0, Some(20), none), Ok(()));
    }

    #[test]
    fn single_frame() {
        // Without a gap only 5U >= 4B applies: B <= 540,000.
        assert_eq!(m4().check(0, None, sized(0, 540_128)), Ok(()));
        assert_eq!(m4().check(0, None, sized(0, 540_129)), Err(RATE_CAP));
        // The same frame with a gap breaks the per-unit bound.
        assert_eq!(m4().check(0, Some(20), sized(0, 540_128)), Err(RATE_CAP));
    }

    /// A refused frame changes nothing: what was accepted still counts for the next one.
    #[test]
    fn refused_frame_keeps_the_window() {
        let refused = || {
            let mut cap = m4();
            assert_eq!(cap.check(0, None, sized(375_000, 0)), Ok(()));
            assert_eq!(cap.check(600, None, sized(375_001, 0)), Err(RATE_CAP));
            cap
        };
        // The 1 s window that ends at 1 still holds the 375,000 bytes at 0.
        assert_eq!(refused().check(1, None, sized(375_000, 0)), Err(RATE_CAP));
        // 0 is still the last accepted `pts`.
        assert_eq!(refused().check(-5, None, sized(1, 0)), Err(PTS_ORDER));
    }

    #[test]
    fn errors() {
        assert_eq!(ByteCap::new(L21, 640, 360, 0).err(), Some(TIMING));
        let mut cap = m4();
        assert_eq!(cap.check(10, Some(20), sized(1, 0)), Ok(()));
        assert_eq!(cap.check(10, Some(20), sized(1, 0)), Err(PTS_ORDER));
        assert_eq!(cap.check(9, Some(20), sized(1, 0)), Err(PTS_ORDER));
        // 301 frames in one second pass the window bound; the 302nd is rejected.
        let mut cap = m4();
        for p in 0..301 {
            assert_eq!(cap.check(p, Some(1), sized(1, 0)), Ok(()));
        }
        assert_eq!(cap.check(301, Some(1), sized(1, 0)), Err(WINDOW_FULL));
    }
}
