//! The end of the source (`docs/rate.md`, End of the source).

use crate::arith::add;
use crate::{Error, Unsupported};

const TIMING: Error = Error::Unsupported(Unsupported::Timing("timing"));

/// `p_end = p0 + D_src`: the first presentation time plus the sum of the video sample durations.
/// The copy's last kept frame runs to it. `samples` are `(dts, composition offset, duration)` in
/// decode order, in ticks of the `mdhd` timescale `ts`; `edit_list` says whether the source has
/// a video edit list. One walk, O(1) memory.
///
/// Errors, in order: `ts = 0` is `Timing`; a presentation time outside `i64` is `Timing`; no
/// samples is `VideoTrackCount`; `p_end` before the last presentation time, or no edit list and
/// `p_end <= 0` (no frame would be presented), is `Timing`.
pub fn end(
    samples: impl IntoIterator<Item = (i128, i64, u32)>,
    ts: u32,
    edit_list: bool,
) -> Result<i128, Error> {
    if ts == 0 {
        return Err(TIMING);
    }
    let mut span: Option<(i128, i128)> = None;
    let mut d_src: i128 = 0;
    for (dts, offset, duration) in samples {
        let pts = add(dts, i128::from(offset))?;
        if i64::try_from(pts).is_err() {
            return Err(TIMING);
        }
        span = Some(span.map_or((pts, pts), |(lo, hi)| (lo.min(pts), hi.max(pts))));
        d_src = add(d_src, i128::from(duration))?;
    }
    let (p0, last) = span.ok_or(Error::Unsupported(Unsupported::VideoTrackCount))?;
    let p_end = add(p0, d_src)?;
    if p_end < last || (!edit_list && p_end <= 0) {
        return Err(TIMING);
    }
    Ok(p_end)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Samples from `stts` deltas and `ctts` offsets, `dts` from 0.
    fn samples(stts: &[u32], ctts: &[i64]) -> Vec<(i128, i64, u32)> {
        let mut dts = 0;
        stts.iter()
            .zip(ctts)
            .map(|(&d, &c)| {
                let s = (dts, c, d);
                dts += i128::from(d);
                s
            })
            .collect()
    }

    #[test]
    fn golden() {
        let end600 = |stts: &[u32], ctts: &[i64], edit| end(samples(stts, ctts), 600, edit);
        // Last duration 0, nominal, and out to the audio end.
        assert_eq!(end600(&[10, 10, 0], &[0, 0, 0], false), Ok(20));
        assert_eq!(end600(&[10, 10, 10], &[0, 0, 0], false), Ok(30));
        assert_eq!(end600(&[10, 10, 50], &[0, 0, 0], false), Ok(70));
        // pts 0, 30, 15 and p_end 25.
        assert_eq!(end600(&[10, 5, 10], &[0, 20, 0], false), Err(TIMING));
        // No reordering, unequal offsets: pts 0, 40 and p_end 20.
        assert_eq!(end600(&[10, 10], &[0, 30], false), Err(TIMING));
        // A truncated GOP: pts 10, 20, 30, 40, 50, 70 and p_end 60.
        let stts = [10, 10, 10, 10, 10, 0];
        let ctts = [10, 10, 10, 10, 10, 20];
        assert_eq!(end600(&stts, &ctts, false), Err(TIMING));
        // pts -30, -20 and p_end -10: no frame presented without an edit list.
        assert_eq!(end600(&[10, 10], &[-30, -30], false), Err(TIMING));
        assert_eq!(end600(&[10, 10], &[-30, -30], true), Ok(-10));
    }

    #[test]
    fn reordered_end() {
        // A B-pyramid, pts 0, 40, 20, 10, 30 in decode order: p_end = 40 is the last pts (a
        // last duration of 0) and passes; one tick less does not.
        let ctts = [0, 30, 0, -20, -10];
        assert_eq!(
            end(samples(&[10, 10, 10, 10, 0], &ctts), 600, false),
            Ok(40)
        );
        assert_eq!(
            end(samples(&[10, 10, 10, 9, 0], &ctts), 600, false),
            Err(TIMING)
        );
    }

    #[test]
    fn errors() {
        assert_eq!(end([(0, 0, 10)], 0, true), Err(TIMING));
        assert_eq!(end([(0i128, 0i64, 0u32); 0], 0, true), Err(TIMING));
        let vtc = Error::Unsupported(Unsupported::VideoTrackCount);
        assert_eq!(end([(0i128, 0i64, 0u32); 0], 600, true), Err(vtc));
        let max = i128::from(i64::MAX);
        assert_eq!(end([(max, 1, 10)], 600, true), Err(TIMING));
        assert_eq!(end([(max, 0, 0)], 600, true), Ok(max));
    }
}
