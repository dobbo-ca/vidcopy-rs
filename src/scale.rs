//! The copy's luma size and chroma siting (`docs/rate.md`, Size and Chroma siting).

use crate::{Error, Unsupported};

/// The copy's luma size `(w, h)` for a source of `w x h`. `cap` is the short-side cap: 1080 by
/// default, any value in `16..=1080` for a test, `None` for no cap (full resolution).
///
/// With no cap the copy keeps the source size, odd sides included (no scaling). With a cap the
/// short side becomes `min(short, cap)` rounded down to even; the long side becomes
/// `long * S / short` rounded to the nearest even number, an exact tie rounding down. So an odd
/// short side is scaled by one pixel, and the target is never larger than the source on either
/// axis (checked; a violation is an error, not a panic). The short-side range (16..=2160) is
/// checked by the probe, not here.
pub fn size(w: u32, h: u32, cap: Option<u32>) -> Result<(u32, u32), Error> {
    const SIZE: Error = Error::Invalid("size");
    let (long, short) = (w.max(h), w.min(h));
    let Some(cap) = cap else {
        return if short == 0 { Err(SIZE) } else { Ok((w, h)) };
    };
    if !(16..=1080).contains(&cap) {
        return Err(Error::Invalid("short-side cap"));
    }
    let s = short.min(cap) & !1;
    if s == 0 {
        return Err(SIZE);
    }
    // long * s / short = x / y; the nearest even number is 2q or 2(q + 1), q = floor(x / 2y).
    let x = u64::from(long).checked_mul(u64::from(s)).ok_or(SIZE)?;
    let y = u64::from(short);
    let two_y = y.checked_mul(2).ok_or(SIZE)?;
    let (q, r) = (
        x.checked_div(two_y).ok_or(SIZE)?,
        x.checked_rem(two_y).ok_or(SIZE)?,
    );
    let half = if r > y {
        q.checked_add(1).ok_or(SIZE)?
    } else {
        q
    };
    let l = u32::try_from(half.checked_mul(2).ok_or(SIZE)?).map_err(|_| SIZE)?;
    let (tw, th) = if w >= h { (l, s) } else { (s, l) };
    if tw > w || th > h {
        return Err(Error::Invalid("target above source"));
    }
    Ok((tw, th))
}

/// AV1 `chroma_sample_position`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ChromaSamplePosition {
    /// `CSP_UNKNOWN`.
    Unknown = 0,
    /// `CSP_VERTICAL`: H.273 type 0.
    Vertical = 1,
    /// `CSP_COLOCATED`: H.273 type 2.
    Colocated = 2,
}

/// The chroma siting of the AV1 copy. `src` is the source's H.273 `chroma_sample_loc_type`, or
/// `None` when unspecified. Returns the siting the scaler writes (`None`: keep the samples, siting
/// unspecified) and the AV1 `chroma_sample_position` to signal.
///
/// Types 0 and 2 are kept and signalled. Types 1, 3, 4 and 5 have no AV1 code, so the scaler
/// resamples chroma to type 0 in the same pass, also at identity size, and the copy signals
/// vertical. A known siting is never signalled as unknown. A value above 5 is an error.
pub fn siting(src: Option<u8>) -> Result<(Option<u8>, ChromaSamplePosition), Error> {
    match src {
        None => Ok((None, ChromaSamplePosition::Unknown)),
        Some(2) => Ok((Some(2), ChromaSamplePosition::Colocated)),
        Some(0 | 1 | 3 | 4 | 5) => Ok((Some(0), ChromaSamplePosition::Vertical)),
        Some(_) => Err(Error::Unsupported(Unsupported::Colour)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_vectors() {
        // The long side's exact tie rounds down: 1281 -> 1280, not 1282.
        assert_eq!(size(1281, 720, Some(720)), Ok((1280, 720)));
        assert_eq!(size(720, 1281, Some(1080)), Ok((720, 1280)));
        // The test cap: 1280x720 at cap 360.
        assert_eq!(size(1280, 720, Some(360)), Ok((640, 360)));
        assert_eq!(size(720, 1280, Some(360)), Ok((360, 640)));
        // Default cap.
        assert_eq!(size(1920, 1080, Some(1080)), Ok((1920, 1080)));
        assert_eq!(size(3840, 2160, Some(1080)), Ok((1920, 1080)));
        assert_eq!(size(1080, 1920, Some(1080)), Ok((1080, 1920)));
        assert_eq!(size(2338, 1080, Some(1080)), Ok((2338, 1080)));
        assert_eq!(size(1922, 1082, Some(1080)), Ok((1918, 1080)));
        // An odd short side is scaled by one pixel: 1279 * 718 / 719 = 1277.2 -> 1278.
        assert_eq!(size(1279, 719, Some(1080)), Ok((1278, 718)));
        // No cap (the full-resolution opt-in): the source size is kept, odd sides included.
        assert_eq!(size(641, 361, None), Ok((641, 361)));
        assert_eq!(size(3840, 2160, None), Ok((3840, 2160)));
        assert_eq!(size(17, 16, Some(16)), Ok((16, 16)));
        assert_eq!(size(16, 16, Some(16)), Ok((16, 16)));
    }

    #[test]
    fn size_errors() {
        for cap in [Some(0), Some(15), Some(1081)] {
            assert_eq!(size(1920, 1080, cap), Err(Error::Invalid("short-side cap")));
        }
        assert_eq!(size(1, 100, Some(16)), Err(Error::Invalid("size")));
        assert_eq!(size(0, 0, None), Err(Error::Invalid("size")));
    }

    #[test]
    fn size_never_grows() {
        for w in 1..=80u32 {
            for h in 1..=80u32 {
                assert_eq!(size(w, h, None), Ok((w, h)));
                for cap in [Some(16), Some(40)] {
                    if let Ok((tw, th)) = size(w, h, cap) {
                        assert!(tw <= w && th <= h && tw.is_multiple_of(2) && th.is_multiple_of(2));
                    }
                }
            }
        }
    }

    #[test]
    fn siting_table() {
        use ChromaSamplePosition::*;
        let table = [
            (None, Ok((None, Unknown))),
            (Some(0), Ok((Some(0), Vertical))),
            (Some(1), Ok((Some(0), Vertical))),
            (Some(2), Ok((Some(2), Colocated))),
            (Some(3), Ok((Some(0), Vertical))),
            (Some(4), Ok((Some(0), Vertical))),
            (Some(5), Ok((Some(0), Vertical))),
            (Some(6), Err(Error::Unsupported(Unsupported::Colour))),
            (Some(255), Err(Error::Unsupported(Unsupported::Colour))),
        ];
        for (src, want) in table {
            assert_eq!(siting(src), want, "{src:?}");
        }
        assert_eq!(Vertical as u8, 1);
    }
}
