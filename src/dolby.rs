//! Dolby Vision 8.4 sources and their AV1 Dolby Vision 10.4 copies (`docs/pipeline.md`, Dolby
//! Vision): the source's configuration record and base layer, the copy's level and `dvvC`, and
//! per frame the RPU of the source sample (NAL unit 62), held until its picture leaves the
//! decoder, rewritten for the copy (a scene cut on a dropped frame moves to the next kept frame;
//! L5 follows the picture size) and attached as an ITU-T T.35 metadata OBU. Every dovi-rs call of
//! the crate is in this module, each with the limits below.

use std::sync::atomic::AtomicBool;

use dovi::Reason;
use dovi::av1::t35_from_rpu;
use dovi::config::{DoviConfig, LEVELS};
use dovi::hevc::rpu_from_nal;
use dovi::rewrite::{Rewriter, Scale};
use dovi::rpu::{Profile, Rpu};

use crate::{Error, Unsupported};

const PROFILE: Error = Error::Unsupported(Unsupported::DolbyVisionProfile);
const RPU: Error = Error::Unsupported(Unsupported::DolbyVisionRpu);
const RPU_REF: Error = Error::Unsupported(Unsupported::DolbyVisionRpuRef);
const RPU_SIZE: Error = Error::Unsupported(Unsupported::DolbyVisionRpuSize);
const DOLBY: Error = Error::Unsupported(Unsupported::DolbyVision);
const LEVEL: Error = Error::Unsupported(Unsupported::LevelLimit);

/// The limits of every dovi-rs call: 1 MiB, one thread (not `dovi::Limits::default()`, which
/// reads the core count).
const LIMITS: dovi::Limits = dovi::Limits {
    max_alloc: 1 << 20,
    max_threads: 1,
};
/// The largest RPU NAL unit, its 2-byte header included.
const NAL_MAX: usize = 64 << 10;
/// The largest RPU body: the payload without its `0x19` byte and its trailing zero bytes.
const BODY_MAX: usize = 512;
/// The most RPUs held at once: twice H.265's largest DPB (16).
const HELD: usize = 32;
/// The highest Dolby Vision level a copy may use.
const LEVEL_MAX: u8 = 9;
/// What a Dolby Vision source adds to the `frames` share: [`HELD`] RPUs, each within one dovi-rs
/// call's memory plus its own size, and two calls in flight (the NAL payload, then the parse or
/// the write).
pub(crate) const SHARE: usize =
    HELD * (LIMITS.max_alloc + size_of::<(u64, Rpu)>()) + 2 * LIMITS.max_alloc;

/// The configuration record `whole` (the whole box) of a sample entry child of type `kind`
/// (`dvcC` or `dvvC`): 32 bytes, it parses and validates, `kind` is the box its profile goes in,
/// and it is profile 8 with compatibility id 4 (HLG), an RPU and a base layer, no enhancement
/// layer, `dv_md_compression` 0 and no feature flag. Any other is `DolbyVisionProfile`.
pub(crate) fn config(whole: &[u8], kind: [u8; 4], cancel: &AtomicBool) -> Result<(), Error> {
    if whole.len() != 32 {
        return Err(PROFILE);
    }
    let payload = whole.get(8..).unwrap_or_default();
    let c = DoviConfig::parse(payload, &LIMITS, cancel);
    let c = c.map_err(probe_err)?;
    c.validate().map_err(probe_err)?;
    let ok = c.box_type() == Some(kind)
        && c.dv_profile == 8
        && c.dv_bl_signal_compatibility_id == 4
        && c.rpu_present_flag
        && !c.el_present_flag
        && c.bl_present_flag
        && c.dv_md_compression == 0
        && c.dv_feature_flags == 0;
    if !ok {
        return Err(PROFILE);
    }
    Ok(())
}

/// The base layer of a Dolby Vision source: 10-bit luma and chroma, primaries 9, matrix 9 and
/// transfer 18 (every RPU claims a 10-bit base), else `DolbyVisionProfile`.
pub(crate) fn base(luma: u8, chroma: u8, vui: &hevc::Vui) -> Result<(), Error> {
    let ok = luma == 10
        && chroma == 10
        && vui.colour_primaries == 9
        && vui.matrix_coeffs == 9
        && vui.transfer_characteristics == 18;
    if !ok {
        return Err(PROFILE);
    }
    Ok(())
}

/// The Dolby Vision level of a `w` x `h` copy at timescale `ts` whose shortest kept-frame gap
/// is `g_min` (`ts` for a single frame, 1 frame per second), and that level's main-tier bitrate
/// in Mbps: the lowest level with `w <= max_width` and `w * h * ts <= max_pixel_rate * g_min`,
/// the rate rule of the codec level. Above level 09, or no level, is `LevelLimit`.
pub(crate) fn level(w: u32, h: u32, ts: u32, g_min: Option<u64>) -> Result<(u8, u32), Error> {
    // dovi-rs takes the gap as a `u32`. A longer gap saturates, which raises the computed rate,
    // but only to at most `w * h` (8,912,896 under AV1 4.1), below level 1's 22,118,400: the
    // width alone sets the level, as it does for the unsaturated gap.
    let g = g_min.unwrap_or(u64::from(ts));
    let den = u32::try_from(g).unwrap_or(u32::MAX);
    let l = dovi::config::level(&LIMITS, w, h, ts, den).map_err(|e| match e {
        dovi::Error::Cancelled | dovi::Error::LimitExceeded => probe_err(e),
        _ => LEVEL,
    })?;
    if l > LEVEL_MAX {
        return Err(LEVEL);
    }
    let row = LEVELS.iter().find(|r| r.level == l).ok_or(LEVEL)?;
    Ok((l, row.main_tier_mbps))
}

/// The copy's whole `dvvC` box (32 bytes): version 1.0, profile 10, `level`, an RPU and a base
/// layer, no enhancement layer, compatibility id 4, `dv_md_compression` 0, then zeros.
pub(crate) fn dvvc(level: u8, cancel: &AtomicBool) -> Result<Vec<u8>, Error> {
    let c = DoviConfig {
        dv_version_major: 1,
        dv_version_minor: 0,
        dv_profile: 10,
        dv_level: level,
        rpu_present_flag: true,
        el_present_flag: false,
        bl_present_flag: true,
        dv_bl_signal_compatibility_id: 4,
        dv_md_compression: 0,
        dv_feature_flags: 0,
        reserved: [0; 18],
    };
    let payload = c.write(&LIMITS, cancel).map_err(probe_err)?;
    Ok([&[0, 0, 0, 32][..], b"dvvC", &payload].concat())
}

/// The RPU NAL unit (type 62) of a sample whose NAL units have length prefixes of `len_size`
/// bytes, for a source with (`dv`) or without a Dolby Vision configuration record. A bad length
/// stops the walk; the decoder rejects it.
///
/// Without one, a NAL unit of type 62 or 63 is `DolbyVision`, and the result is `None`. With
/// one, a NAL unit of type 63 is `DolbyVisionProfile`, and none or two of type 62 is
/// `DolbyVisionRpu`.
pub(crate) fn rpu_nal(mut s: &[u8], len_size: usize, dv: bool) -> Result<Option<&[u8]>, Error> {
    let mut found = None;
    while let Some((len, rest)) = s.split_at_checked(len_size) {
        let n = len.iter().try_fold(0usize, |a, &b| {
            a.checked_mul(256)?.checked_add(usize::from(b))
        });
        let Some((nal, tail)) = n.and_then(|n| rest.split_at_checked(n)) else {
            break;
        };
        match nal.first().map(|&b| b >> 1) {
            Some(63) if dv => return Err(PROFILE),
            Some(62 | 63) if !dv => return Err(DOLBY),
            Some(62) if found.is_some() => return Err(RPU),
            Some(62) => found = Some(nal),
            _ => {}
        }
        s = tail;
    }
    if dv && found.is_none() {
        return Err(RPU);
    }
    Ok(found)
}

/// The RPU of the NAL unit `nal` (header `7C 01`): the NAL unit at most 64 KiB and the body at
/// most 512 bytes, both checked on lengths before the parse (`DolbyVisionRpuSize`); then profile
/// 8 (`DolbyVisionProfile`), no use of the previous RPU (`DolbyVisionRpuRef`), one partition, a
/// `scene_refresh_flag` of 0 or 1 and a `bl_video_full_range_flag` equal to `full`, the VUI's
/// (`DolbyVisionRpu`).
fn take(nal: &[u8], full: bool, cancel: &AtomicBool) -> Result<Rpu, Error> {
    if nal.len() > NAL_MAX {
        return Err(RPU_SIZE);
    }
    let payload = rpu_from_nal(nal, &LIMITS, cancel).map_err(rpu_err)?;
    let zeros = payload.iter().rev().take_while(|&&b| b == 0).count();
    if payload.len().saturating_sub(zeros).saturating_sub(1) > BODY_MAX {
        return Err(RPU_SIZE);
    }
    let rpu = Rpu::parse(&payload, &LIMITS, cancel).map_err(rpu_err)?;
    let m = rpu.rpu_data_mapping.as_ref();
    let x = m.map_or(0, |p| p.num_x_partitions_minus1);
    let y = m.map_or(0, |p| p.num_y_partitions_minus1);
    let scene = rpu.vdr_dm_data.as_ref().map_or(0, |d| d.scene_refresh_flag);
    if rpu.profile() != Profile::P8 {
        return Err(PROFILE);
    }
    if rpu.header.use_prev_vdr_rpu_flag {
        return Err(RPU_REF);
    }
    if x > 0 || y > 0 || scene > 1 || rpu.header.bl_video_full_range_flag != full {
        return Err(RPU);
    }
    Ok(rpu)
}

/// The RPUs of a Dolby Vision source on their way to the copy: each sample's RPU, read in decode
/// order ([`Carry::read`]) and held by its decode number until its picture leaves the decoder in
/// presentation order ([`Carry::frame`]), then rewritten and attached.
pub(crate) struct Carry {
    /// At most [`HELD`], reserved once.
    held: Vec<(u64, Rpu)>,
    rewriter: Rewriter,
    /// The VUI full-range flag every RPU must match.
    full: bool,
}

impl Carry {
    /// The RPUs of a source whose VUI full-range flag is `full`, for a copy scaled from the
    /// source's cropped size to the copy's (`scale`, `None` when the size is kept).
    pub(crate) fn new(full: bool, scale: Option<((u32, u32), (u32, u32))>) -> Result<Self, Error> {
        let mut held = Vec::new();
        held.try_reserve_exact(HELD)
            .map_err(|_| Error::LimitExceeded)?;
        let scale = scale.map(|(from, to)| Scale { from, to });
        let rewriter = Rewriter::new(scale, &LIMITS).map_err(rpu_err)?;
        Ok(Self {
            held,
            rewriter,
            full,
        })
    }

    /// Reads and checks the RPU NAL unit `nal` of the sample of decode number `number`
    /// ([`take`]). One more than [`HELD`] held at once is `LimitExceeded`.
    pub(crate) fn read(
        &mut self,
        number: u64,
        nal: &[u8],
        cancel: &AtomicBool,
    ) -> Result<(), Error> {
        if self.held.len() >= HELD {
            return Err(Error::LimitExceeded);
        }
        let rpu = take(nal, self.full, cancel)?;
        self.held.push((number, rpu));
        Ok(())
    }

    /// The picture of the sample of decode number `tag` left the decoder, the next in
    /// presentation order, kept or not (`keep`). A dropped frame gives `None`, its scene cut
    /// carried to the next kept frame (one without DM data is then `DolbyVisionRpu`); a kept one
    /// gives its RPU, rewritten, as a T.35 metadata OBU ([`attach`]).
    pub(crate) fn frame(
        &mut self,
        tag: u64,
        keep: bool,
        cancel: &AtomicBool,
    ) -> Result<Option<av1::Metadata>, Error> {
        let at = self.held.iter().position(|&(n, _)| n == tag);
        let at = at.ok_or(Error::Malformed("dolby vision rpu"))?;
        let (_, rpu) = self.held.swap_remove(at);
        match self.rewriter.push(rpu, keep, cancel).map_err(rpu_err)? {
            Some(rpu) => attach(&rpu, cancel).map(Some),
            None => Ok(None),
        }
    }

    /// No RPU is held: every picture with one left the decoder.
    pub(crate) fn is_empty(&self) -> bool {
        self.held.is_empty()
    }
}

/// The T.35 metadata OBU (`metadata_type` 4) of `rpu`: its bytes written, then wrapped by
/// dovi-rs (country `B5`, provider `003B`, code `00000800`, the EMDF container around the RPU
/// without `0x19` and its trailing zero bytes). A body outside 6..=512 bytes is
/// `DolbyVisionRpuSize`.
fn attach(rpu: &Rpu, cancel: &AtomicBool) -> Result<av1::Metadata, Error> {
    let bytes = rpu.write(&LIMITS, cancel).map_err(rpu_err)?;
    let payload = t35_from_rpu(&bytes, &LIMITS, cancel).map_err(rpu_err)?;
    Ok(av1::Metadata {
        metadata_type: 4,
        payload,
    })
}

/// A dovi-rs error: `Cancelled` and `LimitExceeded` are themselves, never a Dolby Vision code;
/// an RPU profile the copy does not take is `DolbyVisionProfile`. Any other error of the
/// configuration record (`probe`) is `DolbyVisionProfile`; of an RPU, `DolbyVisionRpuRef` for
/// a reuse of the previous RPU, `DolbyVisionRpuSize` for a T.35 payload size and
/// `DolbyVisionRpu` for the rest (dovi-rs's errors are non-exhaustive).
fn map(e: dovi::Error, probe: bool) -> Error {
    match e {
        dovi::Error::Cancelled => Error::Cancelled,
        dovi::Error::LimitExceeded => Error::LimitExceeded,
        dovi::Error::Unsupported(Reason::Profile) => PROFILE,
        _ if probe => PROFILE,
        dovi::Error::Unsupported(Reason::PrevRpu) => RPU_REF,
        dovi::Error::Unsupported(Reason::Av1PayloadSize) => RPU_SIZE,
        _ => RPU,
    }
}

fn probe_err(e: dovi::Error) -> Error {
    map(e, true)
}

fn rpu_err(e: dovi::Error) -> Error {
    map(e, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dovi::av1::rpu_from_t35;
    use dovi::rpu::dm::{DmData, VdrDmData};
    use dovi::rpu::ext::{ExtMetadataBlock, ExtMetadataBlockLevel1, ExtMetadataBlockLevel5};
    use dovi::rpu::header::RpuDataHeader;
    use dovi::rpu::mapping::{
        DoviMappingMethod, DoviPolynomialCurve, DoviReshapingCurve, RpuDataMapping,
    };

    static GO: AtomicBool = AtomicBool::new(false);
    static STOP: AtomicBool = AtomicBool::new(true);

    /// The first bytes of an 8.4 record: version 1.0, profile 8, level 1, RPU and BL, compat 4.
    const P84: [u8; 5] = [1, 0, 0x10, 0x0D, 0x40];

    /// A 32-byte configuration box of `kind` whose payload starts with `head`, zeros after it.
    fn record(kind: &[u8; 4], head: &[u8]) -> Vec<u8> {
        let mut b = [&[0, 0, 0, 32][..], kind].concat();
        b.extend_from_slice(head);
        b.resize(32, 0);
        b
    }

    /// [`config`] of a `dvvC` box whose payload starts with `head`.
    fn dvvc_of(head: &[u8], cancel: &AtomicBool) -> Result<(), Error> {
        config(&record(b"dvvC", head), *b"dvvC", cancel)
    }

    #[test]
    fn config_records() {
        assert_eq!(dvvc_of(&P84, &GO), Ok(()));
        // Profile 8 in a `dvcC`.
        assert_eq!(config(&record(b"dvcC", &P84), *b"dvcC", &GO), Err(PROFILE));
        // Compatibility id 1, md_compression 1, the Dolby Vision 2 flag, version 0, an EL.
        for (at, v) in [(4, 0x10), (4, 0x44), (4, 0x42), (0, 0), (3, 0x0F)] {
            let mut p = P84;
            p[at] = v;
            assert_eq!(dvvc_of(&p, &GO), Err(PROFILE), "{at} {v}");
        }
        // A box of 33 bytes, and the record after a 16-byte header (`largesize`).
        let mut long = record(b"dvvC", &P84);
        long[3] = 33;
        long.push(0);
        assert_eq!(config(&long, *b"dvvC", &GO), Err(PROFILE));
        let mut large = [&[0, 0, 0, 1][..], b"dvvC", &40u64.to_be_bytes()].concat();
        large.extend_from_slice(&record(b"dvvC", &P84)[8..]);
        assert_eq!(config(&large, *b"dvvC", &GO), Err(PROFILE));
        assert_eq!(dvvc_of(&P84, &STOP), Err(Error::Cancelled));
    }

    fn vui(p: u8, t: u8, m: u8) -> hevc::Vui {
        hevc::Vui {
            aspect_ratio_idc: 0,
            aspect_ratio: None,
            video_format: 5,
            video_full_range: false,
            colour_primaries: p,
            transfer_characteristics: t,
            matrix_coeffs: m,
            chroma_sample_loc_type_top: 0,
            chroma_sample_loc_type_bottom: 0,
            default_display_window: None,
        }
    }

    #[test]
    fn base_layer() {
        assert_eq!(base(10, 10, &vui(9, 18, 9)), Ok(()));
        let bad = [
            (8, 10, 9, 18, 9),
            (10, 8, 9, 18, 9),
            (10, 10, 1, 18, 9),
            (10, 10, 9, 18, 1),
            (10, 10, 9, 16, 9),
        ];
        for (luma, chroma, p, t, m) in bad {
            assert_eq!(base(luma, chroma, &vui(p, t, m)), Err(PROFILE));
        }
    }

    #[test]
    fn dv_levels() {
        let rows = [
            // 24, 30 (to 04), just over 30 (to 05) and 60 frames a second (06 at 2160 wide).
            ((256, 144, 600, Some(25)), Ok((1, 20))),
            ((1920, 1080, 600, Some(20)), Ok((4, 20))),
            ((1920, 1080, 90_000, Some(2_999)), Ok((5, 20))),
            ((2160, 1080, 600, Some(10)), Ok((6, 25))),
            // One frame: 1 frame a second. A gap past `u32::MAX`: the width alone.
            ((32, 24, 600, None), Ok((1, 20))),
            ((1920, 1080, 600, Some(u64::MAX)), Ok((3, 20))),
            // Wider than 3840 is level 11, past 09; a zero gap has no level.
            ((4096, 2160, 600, None), Err(LEVEL)),
            ((16, 16, 600, Some(0)), Err(LEVEL)),
        ];
        for ((w, h, ts, g), want) in rows {
            assert_eq!(level(w, h, ts, g), want, "{w}x{h} {ts} {g:?}");
        }
    }

    #[test]
    fn dvvc_bytes() {
        let mut want = vec![0, 0, 0, 32];
        want.extend_from_slice(b"dvvC");
        want.extend_from_slice(&[1, 0, 0x14, 0x0D, 0x40, 0]);
        want.resize(32, 0);
        assert_eq!(dvvc(1, &GO), Ok(want));
        let b = dvvc(9, &GO).unwrap();
        assert_eq!(b[8..14], [1, 0, 0x14, 0x4D, 0x40, 0]);
        let b = dvvc(4, &GO).unwrap();
        assert_eq!(b[10..12], [0x14, 0x25]);
        assert_eq!(dvvc(1, &STOP), Err(Error::Cancelled));
    }

    /// A sample of the NAL units `nals`, each after a 4-byte length.
    fn sample(nals: &[&[u8]]) -> Vec<u8> {
        let mut s = Vec::new();
        for n in nals {
            s.extend_from_slice(&(n.len() as u32).to_be_bytes());
            s.extend_from_slice(n);
        }
        s
    }

    #[test]
    fn rpu_nals() {
        let idr: &[u8] = &[0x26, 0x01, 0xAF];
        let rpu: &[u8] = &[0x7C, 0x01, 0x19];
        let el: &[u8] = &[0x7E, 0x01, 0x80];
        // No configuration record: no RPU is right, a type 62 or 63 is `DolbyVision`.
        assert_eq!(rpu_nal(&sample(&[idr]), 4, false), Ok(None));
        assert_eq!(rpu_nal(&sample(&[idr, rpu]), 4, false), Err(DOLBY));
        assert_eq!(rpu_nal(&sample(&[el]), 4, false), Err(DOLBY));
        // A length past the data stops the walk.
        assert_eq!(rpu_nal(&[0, 9, 0x7C, 0x01], 2, false), Ok(None));
        // A configuration record: one type 62, no 63.
        assert_eq!(rpu_nal(&sample(&[idr, rpu]), 4, true), Ok(Some(rpu)));
        assert_eq!(rpu_nal(&sample(&[rpu, idr, rpu]), 4, true), Err(RPU));
        assert_eq!(rpu_nal(&sample(&[idr]), 4, true), Err(RPU));
        assert_eq!(rpu_nal(&sample(&[idr, rpu, el]), 4, true), Err(PROFILE));
        // A `7D 01` unit is returned; `take` refuses its header.
        let other: &[u8] = &[0x7D, 0x01, 0x19];
        assert_eq!(rpu_nal(&sample(&[other]), 4, true), Ok(Some(other)));
        assert_eq!(take(other, false, &GO).err(), Some(RPU));
    }

    /// A profile 8 RPU without DM data: the same two-piece polynomial curve for each component.
    fn base_rpu() -> Rpu {
        let curve = DoviReshapingCurve {
            num_pivots_minus2: 1,
            pivots: vec![0, 512, 1023],
            mapping_idc: DoviMappingMethod::Polynomial,
            polynomial: Some(DoviPolynomialCurve {
                poly_order_minus1: vec![0, 1],
                linear_interp_flag: vec![false, false],
                poly_coef_int: vec![vec![0, 1], vec![0, 1, -2]],
                poly_coef: vec![vec![0, 0], vec![5, 6, 7]],
            }),
            mmr: None,
        };
        Rpu {
            header: RpuDataHeader {
                rpu_type: 2,
                rpu_format: 18,
                vdr_rpu_profile: 1,
                vdr_seq_info_present_flag: true,
                coefficient_log2_denom: 23,
                vdr_rpu_normalized_idc: 1,
                bl_bit_depth_minus8: 2,
                el_bit_depth_minus8: 2,
                vdr_bit_depth_minus8: 4,
                disable_residual_flag: true,
                ..Default::default()
            },
            rpu_data_mapping: Some(RpuDataMapping {
                vdr_rpu_id: 0,
                mapping_color_space: 0,
                mapping_chroma_format_idc: 0,
                num_x_partitions_minus1: 0,
                num_y_partitions_minus1: 0,
                curves: [curve.clone(), curve.clone(), curve],
                nlq_method_idc: None,
                nlq_num_pivots_minus2: None,
                nlq_pred_pivot_value: None,
                nlq: None,
            }),
            vdr_dm_data: None,
            remaining: None,
            rpu_data_crc32: 0,
            trailing_zeroes: 0,
        }
    }

    /// [`base_rpu`] with DM data: `scene_refresh_flag` `scene` and, in its CM v2.9 data, an L1
    /// and, with `l5`, an L5 of the offsets left, right, top and bottom.
    fn dm_rpu(scene: u64, l5: Option<[u16; 4]>) -> Rpu {
        let mut blocks = vec![ExtMetadataBlock::Level1(ExtMetadataBlockLevel1 {
            min_pq: 20,
            max_pq: 3000,
            avg_pq: 1200,
        })];
        if let Some([left, right, top, bottom]) = l5 {
            blocks.push(ExtMetadataBlock::Level5(ExtMetadataBlockLevel5 {
                active_area_left_offset: left,
                active_area_right_offset: right,
                active_area_top_offset: top,
                active_area_bottom_offset: bottom,
            }));
        }
        let mut r = base_rpu();
        r.header.vdr_dm_metadata_present_flag = true;
        r.vdr_dm_data = Some(VdrDmData {
            scene_refresh_flag: scene,
            signal_eotf: 65535,
            signal_bit_depth: 12,
            cmv29_metadata: Some(DmData {
                ext_metadata_blocks: blocks,
            }),
            ..Default::default()
        });
        r
    }

    /// The NAL unit of `rpu` written: `7C 01`, then the payload with an emulation prevention byte
    /// after every `00 00` that a byte up to 3 follows.
    fn nal_of(rpu: &Rpu) -> Vec<u8> {
        let mut out = vec![0x7C, 0x01];
        let mut zeros = 0;
        for b in rpu.write(&LIMITS, &GO).unwrap() {
            if zeros >= 2 && b <= 3 {
                out.push(3);
                zeros = 0;
            }
            out.push(b);
            zeros = if b == 0 { zeros + 1 } else { 0 };
        }
        out
    }

    /// [`take`] of the NAL unit of `rpu`.
    fn took(rpu: &Rpu, full: bool) -> Result<Rpu, Error> {
        take(&nal_of(rpu), full, &GO)
    }

    /// [`base_rpu`] with tail bytes so that its body (written, without `0x19`) is `n` bytes.
    fn padded(n: usize) -> Rpu {
        let len = base_rpu().write(&LIMITS, &GO).unwrap().len();
        let mut rpu = base_rpu();
        rpu.remaining = Some(vec![0x55; n + 1 - len]);
        rpu
    }

    #[test]
    fn take_rules() {
        assert!(took(&base_rpu(), false).is_ok());
        // The VUI range differs.
        assert_eq!(took(&base_rpu(), true).err(), Some(RPU));
        // The previous RPU is used: no mapping.
        let mut prev = base_rpu();
        prev.header.use_prev_vdr_rpu_flag = true;
        prev.rpu_data_mapping = None;
        assert_eq!(took(&prev, false).err(), Some(RPU_REF));
        // Two partitions.
        let mut parts = base_rpu();
        if let Some(m) = parts.rpu_data_mapping.as_mut() {
            m.num_x_partitions_minus1 = 1;
        }
        assert_eq!(took(&parts, false).err(), Some(RPU));
        // Profile 5 (full range, as profile 5 requires): it parses, and it is not profile 8.
        let mut p5 = base_rpu();
        p5.header.vdr_rpu_profile = 0;
        p5.header.bl_video_full_range_flag = true;
        assert_eq!(took(&p5, true).err(), Some(PROFILE));
        // A scene refresh flag of 1 passes, of 2 does not.
        assert!(took(&dm_rpu(1, None), false).is_ok());
        assert_eq!(took(&dm_rpu(2, None), false).err(), Some(RPU));
        // A `7C 02` header, and a terminator of 0x81.
        let mut nal = nal_of(&base_rpu());
        nal[1] = 2;
        assert_eq!(take(&nal, false, &GO).err(), Some(RPU));
        let mut nal = nal_of(&base_rpu());
        *nal.last_mut().unwrap() = 0x81;
        assert_eq!(take(&nal, false, &GO).err(), Some(RPU));
        // On lengths, before the parse (which would refuse both as malformed): a NAL unit of
        // 64 KiB and one byte, and a body of 513 bytes.
        let mut big = vec![0x7C, 0x01];
        big.resize(NAL_MAX + 1, 0x55);
        assert_eq!(take(&big, false, &GO).err(), Some(RPU_SIZE));
        let mut body = vec![0x7C, 0x01, 0x19];
        body.resize(3 + 513, 0x55);
        assert_eq!(take(&body, false, &GO).err(), Some(RPU_SIZE));
        // Valid RPUs with bodies of 512 and 513 bytes; trailing zero bytes do not count.
        assert!(took(&padded(512), false).is_ok());
        assert_eq!(took(&padded(513), false).err(), Some(RPU_SIZE));
        let mut zeros = padded(512);
        zeros.trailing_zeroes = 600;
        assert!(took(&zeros, false).is_ok());
    }

    #[test]
    fn carry_cap() {
        let nal = nal_of(&base_rpu());
        let mut c = Carry::new(false, None).unwrap();
        for n in 0..32 {
            assert_eq!(c.read(n, &nal, &GO), Ok(()));
        }
        assert_eq!(c.read(32, &nal, &GO), Err(Error::LimitExceeded));
        // One leaves: one more may be held.
        assert!(c.frame(0, true, &GO).unwrap().is_some());
        assert_eq!(c.read(32, &nal, &GO), Ok(()));
        assert!(!c.is_empty());
    }

    /// The T.35 payloads a copy carries for `frames` (`(rpu, kept)` in presentation order),
    /// scaled by `scale`; a dropped frame gives none.
    fn carried(
        frames: &[(Rpu, bool)],
        scale: Option<((u32, u32), (u32, u32))>,
    ) -> Result<Vec<Vec<u8>>, Error> {
        let mut c = Carry::new(false, scale)?;
        let mut out = Vec::new();
        for (n, (rpu, kept)) in (0u64..).zip(frames) {
            c.read(n, &nal_of(rpu), &GO)?;
            if let Some(m) = c.frame(n, *kept, &GO)? {
                assert_eq!(m.metadata_type, 4);
                out.push(m.payload);
            }
        }
        assert!(c.is_empty());
        Ok(out)
    }

    /// The T.35 payload of `rpu` as dovi-rs wraps it.
    fn t35(rpu: &Rpu) -> Vec<u8> {
        let b = rpu.write(&LIMITS, &GO).unwrap();
        t35_from_rpu(&b, &LIMITS, &GO).unwrap()
    }

    /// The RPU of a T.35 payload.
    fn back(t35: &[u8]) -> Rpu {
        let p = rpu_from_t35(t35, &LIMITS, &GO).unwrap();
        Rpu::parse(&p, &LIMITS, &GO).unwrap()
    }

    /// The L5 offsets (left, right, top, bottom) of the CM v2.9 DM data of `rpu`.
    fn l5(rpu: &Rpu) -> Option<[u16; 4]> {
        let cm = rpu.vdr_dm_data.as_ref()?.cmv29_metadata.as_ref()?;
        for b in &cm.ext_metadata_blocks {
            if let ExtMetadataBlock::Level5(b) = b {
                let (l, r) = (b.active_area_left_offset, b.active_area_right_offset);
                let (t, d) = (b.active_area_top_offset, b.active_area_bottom_offset);
                return Some([l, r, t, d]);
            }
        }
        None
    }

    #[test]
    fn carry_rewrite() {
        // The same size and no cut moved: the source RPU's bytes, its trailing zeros dropped.
        let mut src = dm_rpu(0, Some([10, 11, 20, 21]));
        src.trailing_zeroes = 3;
        let got = carried(&[(src.clone(), true)], None).unwrap();
        assert_eq!(got, [t35(&src)]);
        let bytes = src.write(&LIMITS, &GO).unwrap();
        let unwrapped = rpu_from_t35(&got[0], &LIMITS, &GO).unwrap();
        assert_eq!(unwrapped, bytes[..bytes.len() - 3]);
        assert_eq!(l5(&back(&got[0])), Some([10, 11, 20, 21]));
        // A cut on a dropped frame moves to the next kept frame, once.
        let frames = [
            (dm_rpu(0, None), true),
            (dm_rpu(1, None), false),
            (dm_rpu(0, None), true),
            (dm_rpu(0, None), true),
        ];
        let got = carried(&frames, None).unwrap();
        assert_eq!(got.len(), 3);
        assert_eq!(got[1], t35(&dm_rpu(1, None)));
        for (t, scene) in got.iter().zip([0, 1, 0]) {
            let flag = back(t).vdr_dm_data.map(|d| d.scene_refresh_flag);
            assert_eq!(flag, Some(scene));
        }
        // A moved cut on a kept frame without DM data.
        let frames = [(dm_rpu(1, None), false), (base_rpu(), true)];
        assert_eq!(carried(&frames, None).err(), Some(RPU));
        // Half the size: L5 scaled half up (11 / 2 is 6, 21 / 2 is 11).
        let scale = Some(((64, 48), (32, 24)));
        let got = carried(&[(src, true)], scale).unwrap();
        assert_eq!(l5(&back(&got[0])), Some([5, 6, 10, 11]));
    }

    #[test]
    fn attach_size() {
        assert!(attach(&padded(512), &GO).is_ok());
        assert_eq!(attach(&padded(513), &GO).err(), Some(RPU_SIZE));
    }

    /// vidgate's hand vector of its own EMDF wrapper: the same bytes.
    #[test]
    fn t35_vector() {
        let got = t35_from_rpu(&[0x19, 0x11, 0x22, 0x33, 0x44, 0x55, 0x80], &LIMITS, &GO);
        let want = [
            0xB5, 0x00, 0x3B, 0x00, 0x00, 0x08, 0x00, 0x37, 0xCD, 0x08, 0x20, 0xC1, 0x12, 0x23,
            0x34, 0x45, 0x58, 0x00, 0x20, 0x07,
        ];
        assert_eq!(got, Ok(want.to_vec()));
    }

    #[test]
    fn dovi_errors() {
        let (dc, dl) = (dovi::Error::Cancelled, dovi::Error::LimitExceeded);
        let (c, l) = (Error::Cancelled, Error::LimitExceeded);
        let m = dovi::Error::Malformed;
        let u = dovi::Error::Unsupported;
        // Each error from the configuration record and from an RPU.
        let rows = [
            (dc, c, c),
            (dl, l, l),
            (m(Reason::Crc), PROFILE, RPU),
            (u(Reason::Profile), PROFILE, PROFILE),
            (u(Reason::PrevRpu), PROFILE, RPU_REF),
            (u(Reason::Partitions), PROFILE, RPU),
            (u(Reason::SceneCut), PROFILE, RPU),
            (u(Reason::Av1PayloadSize), PROFILE, RPU_SIZE),
            (u(Reason::FieldRange), PROFILE, RPU),
        ];
        for (e, probe, rpu) in rows {
            assert_eq!((map(e, true), map(e, false)), (probe, rpu), "{e:?}");
        }
    }
}
