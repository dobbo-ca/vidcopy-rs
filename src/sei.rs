//! HEVC SEI messages to AV1 metadata OBUs (`docs/pipeline.md`, SEI).
//!
//! - 137 (mastering display colour volume) becomes `metadata_type` 2 (MDCV), 144 (content light
//!   level) becomes type 1 (CLL), and 5 (user data unregistered), 136 (time code), 147
//!   (alternative transfer characteristics) and 148 (ambient viewing environment) become the
//!   private type 6 as `[payloadType] ++ payload`.
//! - 0, 1, 3, 6, 129, 130 and 132 are dropped; any other type is `Unsupported(Sei)`, and a T.35
//!   message (4) with the Dolby Vision prefix is `Unsupported(DolbyVision)`.
//! - 137, 144, 147 and 148 persist: every kept frame carries the latest message of each, dropped
//!   pictures included, and the first kept frame after a change is coded as a key frame.
//!
//! H.264 messages come here too, by the same table: the carried types mean the same there.
//! H.264's type 1 is picture timing, dropped here; h264-rs refuses one that holds a time code.

use std::collections::HashSet;

use av1::Metadata;
use hevc::SeiMessage;

use crate::{Error, Unsupported};

const SEI: Error = Error::Unsupported(Unsupported::Sei);
const MDCV: Error = Error::Malformed("sei: mdcv");
const CLL: Error = Error::Malformed("sei: cll");

/// AV1 `metadata_type` 1 (HDR CLL), 2 (HDR MDCV) and the private type 6 (spec 6.7.1: 6 to 31
/// are unregistered user private).
const TYPE_CLL: u64 = 1;
const TYPE_MDCV: u64 = 2;
const TYPE_PRIVATE: u64 = 6;

/// The T.35 prefix of a Dolby Vision RPU: country code 0xB5, provider code 0x003B.
const DOLBY_T35: [u8; 3] = [0xb5, 0x00, 0x3b];

/// The persisting messages in effect, already mapped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct State {
    mdcv: Option<Metadata>,
    cll: Option<Metadata>,
    alternative_transfer: Option<Metadata>,
    ambient_viewing: Option<Metadata>,
}

impl State {
    /// Takes the SEI messages of the next picture in output order, kept or dropped, and returns
    /// the metadata OBUs of that picture's AV1 frame, which the caller discards for a dropped
    /// picture: MDCV, CLL, then the private messages, the persisting ones in effect (147, 148)
    /// first, then the others of this picture in bitstream order. An exact repeat of a 5 or 136
    /// message on one picture is carried once; on a later picture it is that picture's own
    /// (docs/pipeline.md, the shared rule "Exact repeat on one picture"). With them, whether the
    /// persisting messages in effect changed (a new value, not an exact repeat).
    ///
    /// Errors: a type outside the table is `Unsupported(Sei)`, a Dolby Vision T.35 message
    /// `Unsupported(DolbyVision)`, an MDCV value AV1 cannot hold (a chromaticity of 50000 or
    /// more, a minimum luminance of 262,144 cd/m2 or more) `Unsupported(Sei)`, and an MDCV not
    /// of 24 bytes or a CLL not of 4 bytes `Malformed`. On an error the state is unchanged.
    pub fn update(&mut self, sei: &[SeiMessage]) -> Result<(Vec<Metadata>, bool), Error> {
        let mut next = self.clone();
        let mut own = Vec::new();
        let mut seen = HashSet::new();
        for m in sei {
            match m.payload_type {
                0 | 1 | 3 | 6 | 129 | 130 | 132 => {}
                137 => {
                    next.mdcv = Some(Metadata {
                        metadata_type: TYPE_MDCV,
                        payload: mdcv(&m.payload)?,
                    });
                }
                144 => {
                    if m.payload.len() != 4 {
                        return Err(CLL);
                    }
                    next.cll = Some(Metadata {
                        metadata_type: TYPE_CLL,
                        payload: m.payload.clone(),
                    });
                }
                147 => next.alternative_transfer = Some(private(m)?),
                148 => next.ambient_viewing = Some(private(m)?),
                5 | 136 => {
                    // x265 with repeat-headers puts its info SEI in the hvcC and in band in
                    // the first access unit: one message, carried once.
                    if seen.insert((m.payload_type, m.payload.as_slice())) {
                        own.push(private(m)?);
                    }
                }
                4 if m.payload.starts_with(&DOLBY_T35) => {
                    return Err(Error::Unsupported(Unsupported::DolbyVision));
                }
                _ => return Err(SEI),
            }
        }
        let changed = next != *self;
        *self = next;
        let persisting = [
            &self.mdcv,
            &self.cll,
            &self.alternative_transfer,
            &self.ambient_viewing,
        ];
        let md: Vec<Metadata> = persisting
            .into_iter()
            .flatten()
            .cloned()
            .chain(own)
            .collect();
        Ok((md, changed))
    }
}

/// `[payloadType] ++ payload` as private metadata. Every carried type is below 256.
fn private(m: &SeiMessage) -> Result<Metadata, Error> {
    let ty = u8::try_from(m.payload_type).map_err(|_| SEI)?;
    let mut payload = Vec::new();
    payload
        .try_reserve_exact(m.payload.len().checked_add(1).ok_or(SEI)?)
        .map_err(|_| Error::LimitExceeded)?;
    payload.push(ty);
    payload.extend_from_slice(&m.payload);
    Ok(Metadata {
        metadata_type: TYPE_PRIVATE,
        payload,
    })
}

/// H.265 D.2.28 `mastering_display_colour_volume` to AV1 `metadata_hdr_mdcv` (spec 5.8.4).
///
/// H.265: `display_primaries_x/y[c]` for `c` 0, 1, 2 (green, blue, red, D.3.28), white point,
/// in units of 0.00002 (`u(16)`), then the maximum and minimum luminance in units of 0.0001
/// cd/m2 (`u(32)`). AV1: the red, green and blue primaries and the white point in 0.16 fixed
/// point (`f(16)`), the maximum luminance in 24.8 and the minimum in 18.14 fixed point
/// (`f(32)`). Each value is `v * 2^k / d` rounded half up, in exact integers (no tie occurs: the
/// denominators reduced by 16 are odd multiples of 625 against a power of two).
fn mdcv(p: &[u8]) -> Result<Vec<u8>, Error> {
    let p: &[u8; 24] = p.try_into().map_err(|_| MDCV)?;
    let (chroma, lum) = p.split_at(16);
    let mut v = [0u64; 8];
    for (d, b) in v.iter_mut().zip(chroma.as_chunks::<2>().0) {
        *d = u64::from(u16::from_be_bytes(*b));
    }
    let mut l = [0u64; 2];
    for (d, b) in l.iter_mut().zip(lum.as_chunks::<4>().0) {
        *d = u64::from(u32::from_be_bytes(*b));
    }
    // AV1 order: red (H.265 index 2), green (0), blue (1), white point. The AV1 spec
    // (AOMediaCodec/av1-spec, 07.bitstream.semantics.md, metadata_hdr_mdcv): "primary_chromaticity_x[ i ]
    // ... where i = 0,1,2 specifies Red, Green, Blue respectively".
    let [gx, gy, bx, by, rx, ry, wx, wy] = v;
    let [max, min] = l;
    let mut out = Vec::with_capacity(24);
    for c in [rx, ry, gx, gy, bx, by, wx, wy] {
        let c = u16::try_from(round(c, 65536, 50000)?).map_err(|_| SEI)?;
        out.extend_from_slice(&c.to_be_bytes());
    }
    for (value, scale) in [(max, 256), (min, 16384)] {
        let l = u32::try_from(round(value, scale, 10000)?).map_err(|_| SEI)?;
        out.extend_from_slice(&l.to_be_bytes());
    }
    Ok(out)
}

/// `v * n / d` rounded half up: `floor((2*v*n + d) / (2*d))`.
fn round(v: u64, n: u64, d: u64) -> Result<u64, Error> {
    v.checked_mul(n)
        .and_then(|x| x.checked_mul(2))
        .and_then(|x| x.checked_add(d))
        .and_then(|x| x.checked_div(d.checked_mul(2)?))
        .ok_or(SEI)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sei(payload_type: u32, payload: &[u8]) -> SeiMessage {
        SeiMessage {
            suffix: false,
            payload_type,
            payload: payload.to_vec(),
        }
    }

    fn md(metadata_type: u64, payload: &[u8]) -> Metadata {
        Metadata {
            metadata_type,
            payload: payload.to_vec(),
        }
    }

    /// Eight 16-bit chromaticities, then the maximum and minimum luminance, big-endian.
    fn mdcv_bytes(c: [u16; 8], max: u32, min: u32) -> Vec<u8> {
        let mut p = Vec::new();
        for v in c {
            p.extend_from_slice(&v.to_be_bytes());
        }
        p.extend_from_slice(&max.to_be_bytes());
        p.extend_from_slice(&min.to_be_bytes());
        p
    }

    /// The H.265 MDCV payload of x265 `master-display` `G(8500,39850)B(6550,2300)
    /// R(35400,14600)WP(15635,16450)L(10000000,50)`: BT.2020 primaries, D65, 1000 and 0.005
    /// cd/m2.
    fn bt2020_1000() -> Vec<u8> {
        mdcv_bytes(
            [8500, 39850, 6550, 2300, 35400, 14600, 15635, 16450],
            10_000_000,
            50,
        )
    }

    /// The AV1 payload of the same: R, G, B, white point in 0.16, 1000 cd/m2 in 24.8, 0.005
    /// cd/m2 in 18.14. Each value by hand, `v * 1.31072` for the chromaticities:
    /// 35400 -> 46399.488 -> 46399, 14600 -> 19136.512 -> 19137, 8500 -> 11141.12 -> 11141,
    /// 39850 -> 52232.192 -> 52232, 6550 -> 8585.216 -> 8585, 2300 -> 3014.656 -> 3015,
    /// 15635 -> 20493.1072 -> 20493, 16450 -> 21561.344 -> 21561; 10,000,000 * 256 / 10000 =
    /// 256,000; 50 * 16384 / 10000 = 81.92 -> 82.
    fn bt2020_1000_av1() -> Vec<u8> {
        mdcv_bytes(
            [46399, 19137, 11141, 52232, 8585, 3015, 20493, 21561],
            256_000,
            82,
        )
    }

    #[test]
    fn mdcv_vector() {
        assert_eq!(mdcv(&bt2020_1000()), Ok(bt2020_1000_av1()));
        // Display P3, D65, 1000 and 0.005 cd/m2: x265 `G(13250,34500)B(7500,3000)
        // R(34000,16000)WP(15635,16450)L(10000000,50)`. 34000 -> 44564.48 -> 44564,
        // 16000 -> 20971.52 -> 20972, 13250 -> 17367.04 -> 17367, 34500 -> 45219.84 -> 45220,
        // 7500 -> 9830.4 -> 9830, 3000 -> 3932.16 -> 3932.
        let p3 = mdcv_bytes(
            [13250, 34500, 7500, 3000, 34000, 16000, 15635, 16450],
            10_000_000,
            50,
        );
        let p3_av1 = mdcv_bytes(
            [44564, 20972, 17367, 45220, 9830, 3932, 20493, 21561],
            256_000,
            82,
        );
        assert_eq!(mdcv(&p3), Ok(p3_av1));
    }

    #[test]
    fn mdcv_edges() {
        // Red x (H.265 bytes 8..10, AV1 bytes 0..2): 49999 -> 65534.69 -> 65535 is the largest
        // that 0.16 holds; 50000 (1.0) -> 65536 does not fit.
        let mut p = vec![0u8; 24];
        p[8..10].copy_from_slice(&49999u16.to_be_bytes());
        let got = mdcv(&p).unwrap();
        assert_eq!(&got[0..2], &65535u16.to_be_bytes());
        p[8..10].copy_from_slice(&50000u16.to_be_bytes());
        assert_eq!(mdcv(&p), Err(SEI));
        // The largest maximum luminance fits 24.8: 4,294,967,295 * 0.0256 = 109,951,162.75.
        // The minimum fits 18.14 up to 2,621,439,999 * 1.6384 = 4,294,967,294.36; one more is
        // exactly 2^32.
        let mut p = vec![0u8; 24];
        p[16..20].copy_from_slice(&u32::MAX.to_be_bytes());
        p[20..24].copy_from_slice(&2_621_439_999u32.to_be_bytes());
        let got = mdcv(&p).unwrap();
        assert_eq!(&got[16..20], &109_951_163u32.to_be_bytes());
        assert_eq!(&got[20..24], &4_294_967_294u32.to_be_bytes());
        p[20..24].copy_from_slice(&2_621_440_000u32.to_be_bytes());
        assert_eq!(mdcv(&p), Err(SEI));
        p[20..24].copy_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(mdcv(&p), Err(SEI));
        assert_eq!(mdcv(&[0; 23]), Err(MDCV));
        assert_eq!(mdcv(&[0; 25]), Err(MDCV));
        // Half up: 1 * 65536 / 50000 = 1.31 -> 1; 2 -> 2.62 -> 3.
        assert_eq!(round(1, 65536, 50000), Ok(1));
        assert_eq!(round(2, 65536, 50000), Ok(3));
    }

    #[test]
    fn table() {
        let mut s = State::default();
        // Dropped types give nothing.
        let dropped: Vec<_> = [0, 1, 3, 6, 129, 130, 132]
            .iter()
            .map(|&t| sei(t, &[1, 2]))
            .collect();
        assert_eq!(s.update(&dropped), Ok((vec![], false)));
        // UDU, time code, alternative transfer and ambient viewing become private type 6.
        let (got, changed) = s.update(&[sei(5, &[9; 17]), sei(136, &[7])]).unwrap();
        let mut udu = vec![5];
        udu.extend_from_slice(&[9; 17]);
        assert_eq!(got, vec![md(6, &udu), md(6, &[136, 7])]);
        // 5 and 136 do not persist.
        assert!(!changed);
        let (got, changed) = s.update(&[sei(148, &[1, 2, 3]), sei(147, &[18])]).unwrap();
        assert_eq!(got, vec![md(6, &[147, 18]), md(6, &[148, 1, 2, 3])]);
        assert!(changed);
        // CLL byte for byte.
        let (got, changed) = s.update(&[sei(144, &[0x03, 0xe8, 0x01, 0x90])]).unwrap();
        assert_eq!(got[0], md(1, &[0x03, 0xe8, 0x01, 0x90]));
        assert!(changed);
        // The same CLL again changes nothing.
        let (_, changed) = s.update(&[sei(144, &[0x03, 0xe8, 0x01, 0x90])]).unwrap();
        assert!(!changed);
        // Anything else is Sei: T.35 (HDR10+), frame packing, an MVC/SVC type, a big type.
        for t in [4, 45, 37, 180, 256] {
            assert_eq!(s.update(&[sei(t, &[0xb5, 0, 0x3c])]), Err(SEI), "{t}");
        }
        // A Dolby Vision T.35 message.
        assert_eq!(
            s.update(&[sei(4, &[0xb5, 0x00, 0x3b, 0, 1])]),
            Err(Error::Unsupported(Unsupported::DolbyVision))
        );
        // Wrong sizes.
        assert_eq!(s.update(&[sei(144, &[1, 2, 3])]), Err(CLL));
        assert_eq!(s.update(&[sei(144, &[1, 2, 3, 4, 5])]), Err(CLL));
        assert_eq!(s.update(&[sei(137, &[0; 23])]), Err(MDCV));
        assert_eq!(s.update(&[sei(137, &[0; 25])]), Err(MDCV));
    }

    #[test]
    fn persisting_state_and_order() {
        let mdcv_av1 = md(2, &bt2020_1000_av1());
        let cll = md(1, &[0x03, 0xe8, 0x01, 0x90]);
        let mut s = State::default();
        // Picture 0 (kept): private messages in the source come first, then the HDR ones; the
        // output order is MDCV, CLL, persisting private, then this picture's own.
        let (got, changed) = s
            .update(&[
                sei(5, &[1]),
                sei(147, &[18]),
                sei(144, &[0x03, 0xe8, 0x01, 0x90]),
                sei(137, &bt2020_1000()),
                sei(136, &[2]),
            ])
            .unwrap();
        assert!(changed);
        assert_eq!(
            got,
            vec![
                mdcv_av1.clone(),
                cll.clone(),
                md(6, &[147, 18]),
                md(6, &[5, 1]),
                md(6, &[136, 2]),
            ]
        );
        // Picture 1 (dropped): a new CLL and a UDU. The caller discards the metadata and keeps
        // the change for the next kept frame.
        let (_, changed) = s.update(&[sei(144, &[0, 1, 0, 2]), sei(5, &[3])]).unwrap();
        assert!(changed);
        // Picture 2 (kept), no SEI: the persisting state, with picture 1's CLL; its UDU is gone.
        let (got, changed) = s.update(&[]).unwrap();
        assert_eq!(got, vec![mdcv_av1, md(1, &[0, 1, 0, 2]), md(6, &[147, 18])]);
        assert!(!changed);
        // An error leaves the state as it was.
        let before = s.clone();
        assert_eq!(s.update(&[sei(144, &[9, 9, 9, 9]), sei(45, &[])]), Err(SEI));
        assert_eq!(s, before);
    }

    /// The x265 info SEI of the `hvcC` and the same message in band on picture 0 (repeat-headers)
    /// are one message; different 5 and 136 messages all stay, in bitstream order.
    #[test]
    fn exact_repeat_carried_once() {
        let mut s = State::default();
        let (got, _) = s
            .update(&[
                sei(5, &[7, 7]),
                sei(137, &bt2020_1000()),
                sei(5, &[8]),
                sei(5, &[7, 7]),
                sei(136, &[2]),
                sei(136, &[2]),
            ])
            .unwrap();
        let want = vec![
            md(2, &bt2020_1000_av1()),
            md(6, &[5, 7, 7]),
            md(6, &[5, 8]),
            md(6, &[136, 2]),
        ];
        assert_eq!(got, want);
        // The same bytes on a later picture are that picture's own message.
        let (got, changed) = s.update(&[sei(5, &[7, 7])]).unwrap();
        assert_eq!(got, vec![md(2, &bt2020_1000_av1()), md(6, &[5, 7, 7])]);
        assert!(!changed);
    }
}
