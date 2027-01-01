//! The AV1 copy: demux, HEVC or H.264 decode, keep or drop, scale, AV1 encode, mux
//! (`docs/pipeline.md`, Order of operations).
//!
//! Three walks over the source timestamps (A: end and class; B: kept frames, `g_min`, `s_max`;
//! C: the samples in decode order, with a timeline that says keep or drop for each output
//! picture), one reader shared by all of them. Nothing grows with the length of the source: the
//! decoder's DPB is the only picture queue, the encoder's thread holds at most one frame and the
//! writer holds one 2 s fragment. The audio, timed metadata and time code tracks are copied
//! sample for sample, walked alongside and pushed at each fragment cut.

use std::cell::{OnceCell, RefCell};
use std::collections::VecDeque;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::iter::Peekable;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::{self, Scope};

use isobmff::{
    Av1Track, Clap, CopiedTrack, Extent, MovieSpec, MovieWriter, Nclx, RawBoxes, RawHead, Sample,
    Track, TrackAperture, TrackHeader, WriteSample, copy_edits, video_flags,
};

use crate::arith::{floor_div, mul, sub};
use crate::cap::{self, ByteCap};
use crate::dolby;
use crate::rate::{self, Classifier, Keeper};
use crate::{
    Copied, Error, Head, Keep, Limits, Params, Pre, Unsupported, keep_check, scale, sei, timing,
};

const MIB: usize = 1 << 20;
/// The `max_alloc` shares (`docs/pipeline.md`, Budgets): demux, video decode, scaler, vidcopy's
/// own frame buffers, AV1 encode and the writer.
const DEMUX: usize = 64 * MIB;
const DECODE: usize = 352 * MIB;
const SCALE: usize = 32 * MIB;
const FRAMES: usize = 128 * MIB;
const ENCODE: usize = 160 * MIB;
const MUX: usize = 32 * MIB;
/// Every share together: 768 MiB.
const TOTAL: usize = 768 * MIB;

/// Most frames from one AV1 key frame to the next: the interval av1-rs's own video benches use.
/// Every 2 s fragment also starts with a key frame (`Frames::picture`), so the interval adds a key
/// frame inside a fragment only above about 30 fps.
const KEY_INTERVAL: u32 = 60;

/// The highest level the frame hierarchy may take a copy to: 4.1 (`seq_level_idx` 9).
const LEVEL_CEILING: u8 = 9;
/// The copy's frame hierarchy depth: 0 (each frame shown as it is coded). Depth 1 becomes the
/// default only by a measured keep rule (docs/pipeline.md, Encoder); tests use `encode_av1_depth`.
const DEPTH: u8 = 0;

/// The key interval of a copy at the rate `(n, d)` frames per second, `None` when it is not known.
/// A copy from 50 to 60 fps keeps one fragment's frames, `ceil(2 n / d)` (100 to 120, under the 7
/// bit order hint's 128), between key frames, so the interval adds none inside a fragment. Any
/// other rate keeps [`KEY_INTERVAL`].
fn key_interval(rate: Option<(u32, u32)>) -> u32 {
    let Some((n, d)) = rate else {
        return KEY_INTERVAL;
    };
    let (n, d) = (u64::from(n), u64::from(d));
    match (d.checked_mul(50), d.checked_mul(60), n.checked_mul(2)) {
        (Some(lo), Some(hi), Some(n2)) if d > 0 && (lo..=hi).contains(&n) => {
            u32::try_from(n2.div_ceil(d)).unwrap_or(KEY_INTERVAL)
        }
        _ => KEY_INTERVAL,
    }
}

/// The most bytes of raw metadata boxes a source may have.
const RAW_CAP: u64 = 16 << 20;
/// The most bytes of SEI NAL units for one picture (`hold_sei`): what the decoder and vidcopy
/// keep for each message is many times its bytes.
const SEI_CAP: u64 = 1 << 20;
/// The largest single box vidcopy reads whole: the headers, `hvcC`, `avcC`, `pasp`, `mdcv`,
/// `clli`, `amve`.
const BOX_CAP: u64 = 1 << 20;
/// The top-level and track boxes the copy rebuilds, left out of the raw-metadata size.
const REBUILT: [isobmff::FourCc; 14] = [
    isobmff::FourCc(*b"mdat"),
    isobmff::FourCc(*b"free"),
    isobmff::FourCc(*b"skip"),
    isobmff::FourCc(*b"wide"),
    isobmff::FourCc(*b"pnot"),
    isobmff::FourCc(*b"mvex"),
    isobmff::FourCc(*b"sidx"),
    isobmff::FourCc(*b"styp"),
    isobmff::FourCc(*b"mfra"),
    isobmff::FourCc(*b"mfro"),
    isobmff::FourCc(*b"ssix"),
    isobmff::FourCc(*b"iods"),
    isobmff::FourCc(*b"dinf"),
    isobmff::FourCc(*b"vmhd"),
];
/// The video sample entry children the copy takes besides the codec configuration
/// ([`config_kind`]), each at most once (`colr` only `nclx` or `nclc`, `fiel` only progressive,
/// `dvcC`/`dvvC` for a Dolby Vision source).
const ENTRY_CHILDREN: [&[u8; 4]; 10] = [
    b"colr", b"pasp", b"clap", b"mdcv", b"clli", b"amve", b"btrt", b"fiel", b"dvcC", b"dvvC",
];

const TIMING: Error = Error::Unsupported(Unsupported::Timing("timing"));
const OUTPUT_ORDER: Error = Error::Unsupported(Unsupported::Timing("timing: output order"));
const OUTPUT_COUNT: Error = Error::Unsupported(Unsupported::Timing("timing: output count"));
const COLOUR: Error = Error::Unsupported(Unsupported::Colour);
const CHROMA: Error = Error::Unsupported(Unsupported::ChromaOrDepth);
const CODEC: Error = Error::Unsupported(Unsupported::Codec);
const ESDS: Error = Error::Unsupported(Unsupported::AudioCodec("esds"));
const ENTRY: Error = Error::Unsupported(Unsupported::SampleEntryBox);
const APERTURE: Error = Error::Unsupported(Unsupported::ApertureBox);
const CONTAINER: Error = Error::Unsupported(Unsupported::Container);
const DOLBY: Error = Error::Unsupported(Unsupported::DolbyVision);
const DOLBY_PROFILE: Error = Error::Unsupported(Unsupported::DolbyVisionProfile);
const WRITER: Error = Error::Malformed("writer");
const SAMPLE_BYTES: Error = Error::Malformed("sample bytes");
const UNIT: Error = Error::Malformed("av1 unit");
const PLANES: Error = Error::Malformed("planes");
/// The encoder's thread is gone: it panicked, and its scope panics after the walk.
const THREAD: Error = Error::Malformed("encoder thread");

/// Writes the AV1 copy of the HEVC or H.264 video in `src`: the body (the movie fragments) goes
/// to `av1_body` as it is made and the head (`ftyp`, `moov`, `sidx`) is returned with the copy's
/// size in bytes. The stored copy is the head followed by the body; on `Err` the caller discards
/// the body (vidcopy only has a `Write`, so it cannot delete what the caller stored).
///
/// A copy that saves less than 20% of the source file's bytes is `Err(KeepOriginal)` after it
/// is written (`keep_check`): the caller discards the body and keeps the original.
///
/// The source has one HEVC (`hvc1`, `hev1`) or H.264 (`avc1`) video track and any number of
/// audio (`mp4a`, `apac`), timed metadata (`mebx`) and time code (`tmcd`) tracks, which isobmff
/// copies byte for byte when it can (`CopiedTrack`), in source order; any other track is
/// `TrackType`. The raw metadata boxes (`udta`, `meta`, `uuid`) and the `tref` of every track are
/// copied byte for byte where isobmff places them (`RawHead`); one it cannot place, two `tref`
/// boxes in a track, a `tref` naming a track the source does not have, or a `meta` whose `iloc`
/// may point at file offsets is `Container`. A video `tapt` is scaled with the picture.
///
/// A Dolby Vision 8.4 source gives an AV1 Dolby Vision 10.4 copy (`docs/pipeline.md`, Dolby
/// Vision).
///
/// A `q` above 100 or an `r` above 2 is `Invalid("params")` before anything is read.
///
/// Memory is bounded by the `max_alloc` shares of `docs/pipeline.md` (768 MiB together; a
/// smaller `limits.max_alloc` is `LimitExceeded` before anything is read). Threads: a quarter
/// of `limits.max_threads` (at least 1) decode and scale, and up to 8 of the rest encode; with
/// `max_threads` above 1 the encoder runs on its own thread, beside the decode and the scale of
/// the next frame. The copy does not depend on the thread count. The cancel flag is checked
/// before every sample, and more often inside each crate.
///
/// # Errors
///
/// Every [`Error`]; the `Unsupported` codes are listed in `docs/pipeline.md`.
pub fn encode_av1<R: Read + Seek, W: Write>(
    src: R,
    av1_body: W,
    params: &Params,
    limits: &Limits,
    cancel: &AtomicBool,
) -> Result<Copied, Error> {
    let (copy, source_bytes) =
        thread::scope(|s| encode(s, src, av1_body, params, limits, cancel, (None, DEPTH)))?;
    keep_check(source_bytes, copy.bytes).map_err(|e| match e {
        Error::KeepOriginal(k) => Error::KeepOriginal(Keep {
            pre: Some(copy.pre),
            ..k
        }),
        e => e,
    })?;
    Ok(copy)
}

/// [`encode_av1`] without the keep check, for the fixture tests.
///
/// # Errors
///
/// As [`encode_av1`], except `KeepOriginal`.
#[cfg(feature = "fixtures")]
pub fn encode_av1_unchecked<R: Read + Seek, W: Write>(
    src: R,
    av1_body: W,
    params: &Params,
    limits: &Limits,
    cancel: &AtomicBool,
) -> Result<Copied, Error> {
    thread::scope(|s| encode(s, src, av1_body, params, limits, cancel, (None, DEPTH)))
        .map(|(copy, _)| copy)
}

/// [`encode_av1_unchecked`] with the frame hierarchy at `max_depth` instead of the copy's depth,
/// for the depth 1 tests.
///
/// # Errors
///
/// As [`encode_av1_unchecked`].
#[cfg(feature = "fixtures")]
pub fn encode_av1_depth<R: Read + Seek, W: Write>(
    src: R,
    av1_body: W,
    params: &Params,
    limits: &Limits,
    cancel: &AtomicBool,
    max_depth: u8,
) -> Result<Copied, Error> {
    thread::scope(|s| encode(s, src, av1_body, params, limits, cancel, (None, max_depth)))
        .map(|(copy, _)| copy)
}

/// [`encode_av1_unchecked`] at `speed`, with av1's rate cap at `max_bytes` a second, or with no
/// rate cap when `max_bytes` is `None` (then vidcopy's own byte check of the level, `cap.rs`, is
/// skipped too), for the data runs that measure the copy against the cap. The writer still refuses
/// a 2 s fragment past its 32 MiB share (`LimitExceeded`): 67 to 130 Mbit/s.
///
/// # Errors
///
/// As [`encode_av1_unchecked`].
#[cfg(feature = "fixtures")]
pub fn encode_av1_with<R: Read + Seek, W: Write>(
    src: R,
    av1_body: W,
    params: &Params,
    limits: &Limits,
    cancel: &AtomicBool,
    max_bytes: Option<u64>,
    speed: av1::Speed,
) -> Result<Copied, Error> {
    let tune = (Some((max_bytes, speed)), DEPTH);
    thread::scope(|s| encode(s, src, av1_body, params, limits, cancel, tune)).map(|(copy, _)| copy)
}

/// The copy and the source file's length. `knobs` (tests and data runs) replaces the level's
/// rate cap with `max_bytes` (`None`: no cap and no byte check) and `Speed::Fast` with its speed.
/// `scope` holds the encoder's thread (`Encoder::beside`).
fn encode<'s, R: Read + Seek, W: Write>(
    scope: &'s Scope<'s, '_>,
    src: R,
    av1_body: W,
    params: &Params,
    limits: &Limits,
    cancel: &'s AtomicBool,
    (knobs, max_depth): (Option<(Option<u64>, av1::Speed)>, u8),
) -> Result<(Copied, u64), Error> {
    if params.q > 100 || params.r > 2 {
        return Err(Error::Invalid("params"));
    }
    check_budget(limits.max_alloc)?;
    let (d, e) = threads(limits.max_threads);
    let demux = isobmff::Limits {
        max_alloc: DEMUX,
        max_threads: 1,
        ..isobmff::Limits::default()
    };
    let hevc_limits = hevc::Limits {
        max_alloc: DECODE,
        max_threads: d,
        // hevc drops a SEI message past this without an error, so no picture may reach it:
        // `hold_sei` refuses the source first.
        max_metadata: 64 << 20,
        ..hevc::Limits::default()
    };
    // One decode thread. h264-rs counts pictures over the decoder's life and hevc-rs per push,
    // so its default cap would end a long video.
    let h264_limits = h264::Limits {
        max_alloc: DECODE,
        max_pictures: usize::MAX,
        ..h264::Limits::default()
    };
    let av1_limits = av1::Limits {
        max_alloc: ENCODE,
        max_threads: e,
        ..av1::Limits::default()
    };
    let mux = isobmff::Limits {
        max_alloc: MUX,
        max_threads: 1,
        max_fragments: limits.max_fragments,
        ..isobmff::Limits::default()
    };
    let cell = RefCell::new(src);
    let sh = Shared(&cell);

    // Setup 1-2: the movie and the probe.
    let movie = isobmff::read_movie(sh, &demux, cancel)?;
    let track = probe(&movie)?;
    // The audio, timed metadata and time code tracks, in source order.
    let sound: Vec<&Track> = movie
        .tracks
        .iter()
        .filter(|t| &t.handler.0 != b"vide")
        .collect();
    let copied = sound
        .iter()
        .map(|t| {
            let c = CopiedTrack::read(&movie, t, sh, &demux, cancel)?;
            // The entry an AAC copy carries, one whole `mp4a` box of version 0; an `apac`
            // entry is the source's and is not read.
            if c.entry().get(4..8) == Some(&b"mp4a"[..]) {
                mp4a_esds(c.entry()).ok_or(ESDS)?;
            }
            Ok(c)
        })
        .collect::<Result<Vec<_>, Error>>()?;
    let raw = RawHead::read(&movie, sh, &demux, cancel)?;
    let entry = track.entries.first().ok_or(CODEC)?;
    let kids = isobmff::children(sh, entry.range, &demux, cancel)?;
    check_entry(entry, &kids)?;
    check_tail(&cell, entry, &kids)?;
    // A Dolby Vision source: an `hvc1` entry with an 8.4 record (`docs/pipeline.md`, Dolby
    // Vision).
    let dv = kids.iter().find(|(k, _)| dv_config(k)).copied();
    if let Some((k, x)) = dv {
        if &entry.kind.0 != b"hvc1" {
            return Err(DOLBY);
        }
        dolby::config(&read_box(&cell, x)?, k.0, cancel)?;
    }
    let dv = dv.is_some();
    let avc = &entry.kind.0 == b"avc1";
    let config = entry
        .config()
        .filter(|p| &p.kind.0 == config_kind(entry))
        .ok_or(CODEC)?;
    let record = read_box(&cell, config.range)?;
    let whole = |kind: &[u8; 4]| -> Result<Option<Vec<u8>>, Error> {
        kids.iter()
            .find(|(k, _)| &k.0 == kind)
            .map(|&(_, x)| read_box(&cell, x))
            .transpose()
    };
    let (pasp, mdcv, clli, amve) = (
        whole(b"pasp")?,
        whole(b"mdcv")?,
        whole(b"clli")?,
        whole(b"amve")?,
    );
    let info = if avc {
        // The record's first SPS. `h264_info` refuses interlace; another profile, chroma format
        // or depth is the decoder's refusal. The record's profile bytes are not compared.
        h264_info(h264::probe_avcc(&record, &h264_limits)?)?
    } else {
        let info = hevc::probe_hvcc(&record, &hevc_limits)?;
        check_format(&info)?;
        check_hvcc_profile(
            &record,
            info.profile_space,
            info.tier_flag,
            info.profile_idc,
            info.profile_compatibility_flags,
            info.profile_constraint_flags,
            info.level_idc,
        )?;
        check_profile(
            info.profile_idc,
            info.profile_compatibility_flags,
            info.profile_constraint_flags,
        )?;
        info
    };
    let vui = info.vui.ok_or(if dv { DOLBY_PROFILE } else { COLOUR })?;
    if dv {
        dolby::base(info.bit_depth_luma, info.bit_depth_chroma, &vui)?;
    }
    if !colour_allowed(&vui) || !colr_matches(entry.video.and_then(|v| v.colr), &vui) {
        return Err(COLOUR);
    }
    if !sar_kept(&vui, pasp.as_deref().map(box_payload)) {
        return Err(ENTRY);
    }
    let src_size = (info.width, info.height);
    if entry.size.map(|(w, h)| (u32::from(w), u32::from(h))) != Some(src_size) {
        return Err(ENTRY);
    }
    check_short_side(info.width, info.height)?;
    let ts = track.timescale;

    // Walk A: the end of the source and the frame-rate class, in one pass.
    let mut classifier = Classifier::new(ts)?;
    let mut walk_err = None;
    let mut first = None;
    let mut max_sample = 0u64;
    let mut video_bytes = 0u64;
    let walk = track.presentation(sh, &demux, cancel).map_while(|s| {
        let r = s.map_err(Error::from).and_then(|s| {
            let p = pts(&s)?;
            classifier.push(p)?;
            if first.is_none() {
                first = Some(p);
            }
            max_sample = max_sample.max(s.range.length);
            video_bytes = video_bytes
                .checked_add(s.range.length)
                .ok_or(SAMPLE_BYTES)?;
            Ok((i128::from(s.dts), i64::from(s.cto), s.duration))
        });
        match r {
            Ok(v) => Some(v),
            Err(e) => {
                walk_err = Some(e);
                None
            }
        }
    });
    let p_end = timing::end(walk, ts, !track.edits.is_empty());
    if let Some(e) = walk_err {
        return Err(e);
    }
    let p_end = p_end?;
    let p0 = first.ok_or(Error::Unsupported(Unsupported::VideoTrackCount))?;
    let class = classifier.finish()?;
    let target = rate::target(class, params.full_frame_rate);
    let copy_rate = match (target, class) {
        (Some(t), _) => Some(t),
        (None, rate::RateClass::Cfr { sn, sd }) => Some((sn, sd)),
        (None, _) => None,
    };

    // Walk B: the kept frames, their smallest gap and the most of them in one second.
    let mut keeper = Keeper::new(ts, target, params.full_frame_rate)?;
    let mut kept = 0u64;
    for s in track.presentation(sh, &demux, cancel) {
        kept = kept.saturating_add(u64::from(keeper.push(pts(&s?)?)? == Some(true)));
    }
    kept = kept.saturating_add(u64::from(keeper.finish()? == Some(true)));
    // The video encoder needs a gap: with one kept frame, 1 s, which gives the same level as
    // none (the picture size bounds every rate check of the level at one frame per second).
    let timing = av1::VideoTiming {
        timescale: ts,
        min_gap: Some(keeper.g_min().unwrap_or(u64::from(ts))),
        max_frames_per_second: keeper.s_max(),
    };

    // Level and byte check; the level before the encoder, so that a copy above 4.1 is
    // `LevelLimit` whatever its encoder would need.
    let size = scale::size(src_size.0, src_size.1, params.short_side_cap)?;
    let pre = Pre {
        video_bytes,
        copy_pixels: u64::from(size.0)
            .checked_mul(u64::from(size.1))
            .and_then(|p| p.checked_mul(kept))
            .ok_or(Error::Malformed("copy pixels"))?,
        bit_depth: info.bit_depth_luma,
    };
    let (base, seq_level_idx) = levels(size, &timing, max_depth, &av1_limits)?;
    let mut level = cap::Level::av1(base)?;
    // A Dolby Vision copy: its level by the same rate rule, and the lower of the two caps.
    let dvvc = if dv {
        let (l, mbps) = dolby::level(size.0, size.1, ts, keeper.g_min())?;
        level = level.with_dv(mbps);
        Some(dolby::dvvc(l, cancel)?)
    } else {
        None
    };
    let bytecap = ByteCap::new(level, size.0, size.1, ts)?;
    // A data run with no rate cap (`knobs` max_bytes `None`) skips `ByteCap` too: its byte check
    // and its two timing checks (av1 refuses the same timing as `InvalidInput`).
    let bytecap = (!matches!(knobs, Some((None, _)))).then_some(bytecap);

    // Edits: AV1 has no reorder, so delta is 0 (design 7.3). The probe refused a rate other than 1.
    let edits = copy_edits(&track.edits, 0, i128::from(p0), p_end, ts, movie.timescale)?;
    let start = u64::try_from(
        i128::from(p0)
            .checked_add(i128::from(edits.shift))
            .ok_or(TIMING)?,
    )
    .map_err(|_| TIMING)?;

    // The copied headers and the video track of the head.
    let mvhd = read_box(&cell, movie.mvhd)?;
    let tkhd = read_box(&cell, track.tkhd)?;
    let mdhd = read_box(&cell, track.mdhd)?;
    let hdlr = read_box(&cell, track.hdlr)?;
    let clap = entry
        .video
        .and_then(|v| v.clap)
        .map(|c| scale_clap(c, src_size, size))
        .transpose()?;
    let tapt = TrackAperture::read(track)?
        .map(|a| a.scaled(src_size, size))
        .transpose()?;
    let template = Av1Track {
        header: TrackHeader {
            tkhd: &tkhd,
            mdhd: &mdhd,
            hdlr: &hdlr,
            edits: &edits.edits,
            start,
        },
        width: scale_16_16(track.width, size.0, src_size.0)?,
        height: scale_16_16(track.height, size.1, src_size.1)?,
        entry_width: u16::try_from(size.0).map_err(|_| Error::Unsupported(Unsupported::Size))?,
        entry_height: u16::try_from(size.1).map_err(|_| Error::Unsupported(Unsupported::Size))?,
        av1c: &[],
        colr: Nclx {
            primaries: u16::from(vui.colour_primaries),
            transfer: u16::from(vui.transfer_characteristics),
            matrix: u16::from(vui.matrix_coeffs),
            full_range: vui.video_full_range,
        },
        pasp: pasp.as_deref(),
        mdcv: mdcv.as_deref(),
        clli: clli.as_deref(),
        amve: amve.as_deref(),
        dvvc: dvvc.as_deref(),
        clap,
        tapt,
    };

    // Scaler and our own frame buffers.
    let (dst_loc, position) =
        scale::siting(Some(vui.chroma_sample_loc_type_top)).map_err(|_| COLOUR)?;
    let src_loc = yuvscale::ChromaLoc::from_h273(vui.chroma_sample_loc_type_top).ok_or(COLOUR)?;
    let dst_loc = dst_loc
        .and_then(yuvscale::ChromaLoc::from_h273)
        .unwrap_or(src_loc);
    let depth = info.bit_depth_luma;
    let scale_limits = yuvscale::Limits {
        max_alloc: SCALE,
        max_threads: d,
        pool: if d > 1 {
            Some(yuvscale::ThreadPool::new(d)?)
        } else {
            None
        },
        ..yuvscale::Limits::default()
    };
    let scaler = if size == src_size && dst_loc == src_loc {
        None
    } else {
        let spec = yuvscale::Spec {
            src: (usize_of(src_size.0)?, usize_of(src_size.1)?),
            dst: (usize_of(size.0)?, usize_of(size.1)?),
            depth: u32::from(depth),
            filter: yuvscale::Filter::Lanczos3,
            chroma: src_loc,
            dst_chroma: dst_loc,
        };
        Some(yuvscale::Scaler::new(&spec, &scale_limits, cancel)?)
    };
    let mut bufs = Buffers::new(src_size, size, depth, scaler.is_some(), max_sample, dv)?;
    // The encoder's own thread needs a second copy picture, and takes a thread of its own.
    let spare = bufs.spare.take().filter(|_| limits.max_threads > 1);
    // The RPUs of a Dolby Vision source; L5 follows a size change only (the scaler also runs
    // for a chroma siting change alone).
    let scaled = (size != src_size).then_some((src_size, size));
    let carry = if dv {
        Some(dolby::Carry::new(vui.video_full_range, scaled)?)
    } else {
        None
    };

    // The encoder: one stream for the copy, key and inter frames, at `q - 15r` (the gate retry
    // `r`), under av1's own rate cap of the depth 0 level's bitrate over 1 s (the cap follows the
    // depth 0 level, not the one the hierarchy signals).
    let color = av1::ColorInfo {
        color_primaries: vui.colour_primaries,
        transfer_characteristics: vui.transfer_characteristics,
        matrix_coefficients: vui.matrix_coeffs,
        color_range: vui.video_full_range,
        chroma_sample_position: position as u8,
    };
    let format = av1::VideoFormat {
        width: size.0,
        height: size.1,
        bit_depth: depth,
        layout: av1::Layout::Yuv420,
        color,
    };
    let quality = u32::from(params.q).saturating_sub(params.r.saturating_mul(15));
    let (max_bytes, speed) = match knobs {
        Some(k) => k,
        None => {
            let b = u64::from(level.cap_kbps).checked_mul(125).ok_or(TIMING)?;
            // `Fast` from 2026-12-19 (`Default` before).
            (Some(b), av1::Speed::Fast)
        }
    };
    let opts = av1::VideoOptions {
        quality: u8::try_from(quality).unwrap_or(0),
        speed,
        timing,
        key_interval: key_interval(copy_rate),
        rate_cap: max_bytes.map(|max_bytes| av1::RateCap {
            max_bytes,
            window: u64::from(ts),
        }),
    };
    let hierarchy = av1::Hierarchy {
        max_depth,
        level_ceiling: LEVEL_CEILING,
    };
    let enc = av1::VideoEncoder::new_hierarchy(&format, &opts, &hierarchy, &av1_limits)?;
    // `seq_level_idx[0]`, the low 5 bits of the second `av1C` byte: the level chosen above.
    let [_, profile_level, _, _] = enc.av1c();
    if profile_level & 0x1f != seq_level_idx {
        return Err(Error::Malformed("av1 level"));
    }
    let av1c = [enc.av1c().as_slice(), enc.sequence_header()].concat();
    let seq_len = enc.sequence_header().len();
    let stream = Stream {
        enc,
        size,
        depth,
        color,
        limits: av1_limits,
    };
    let encoder = match spare {
        Some(spare) => Encoder::beside(scope, stream, spare, cancel)?,
        None => Encoder::Here(Box::new(stream)),
    };

    // Walk C with its timeline: decode order in, output order out.
    let mut frames = Frames {
        timeline: Timeline::new(track, sh, &demux, cancel, target, params.full_frame_rate)?,
        kept: Timeline::new(track, sh, &demux, cancel, target, params.full_frame_rate)?,
        next_kept: None,
        sei: sei::State::default(),
        persist_changed: false,
        mdcv: mdcv.as_deref().map(box_payload),
        clli: clli.as_deref().map(box_payload),
        pasp: pasp.as_deref().map(box_payload),
        src: info.clone(),
        vui,
        size,
        scaler,
        scale_limits,
        dst8: bufs.dst8,
        out16: bufs.out16,
        cap: bytecap,
        enc: encoder,
        seq_len,
        p0,
        p_end,
        ts,
        fragment: 0,
        delta: None,
        outputs: 0,
        pending: VecDeque::with_capacity(2),
        carry,
        cancel,
    };
    frames.next_kept = frames.kept.next_kept()?;
    let spec_cell = OnceCell::new();
    let mut out = Mux {
        writer: None,
        body: Some(Counting {
            inner: av1_body,
            n: 0,
        }),
        av1c: &av1c,
        spec: &spec_cell,
        mvhd: &mvhd,
        template,
        copied: &copied,
        raw: &raw,
        audio: sound
            .iter()
            .map(|t| AudioWalk {
                id: t.id,
                ts: t.timescale,
                walk: t.samples(sh, &demux, cancel).peekable(),
            })
            .collect(),
        cell: &cell,
        buf: Vec::new(),
        ts,
        limits: mux,
        cancel,
        id: track.id,
    };
    // `metadata`: each picture carries its VUI and SEI messages.
    let mut dec = if avc {
        let opts = h264::Options {
            metadata: true,
            ..h264::Options::default()
        };
        let dec = h264::Decoder::with_avcc(&record, &opts, &h264_limits)?;
        VideoDecoder::H264(Box::new(dec))
    } else {
        let opts = hevc::Options {
            metadata: true,
            check_hash: false,
            strict_sei: true,
            ..hevc::Options::default()
        };
        let dec = hevc::Decoder::with_hvcc(&record, &opts, &hevc_limits)?;
        VideoDecoder::Hevc(Box::new(dec))
    };
    // lengthSizeMinusOne: the low 2 bits of hvcC byte 21 or avcC byte 4 (the decoder checked the
    // record).
    let len_byte = record.get(if avc { 4 } else { 21 }).ok_or(CODEC)?;
    let len_size = usize::from(len_byte & 3).saturating_add(1);
    let mut sei_held = 0u64;
    let mut sample = bufs.sample;
    let walked = (|| -> Result<(), Error> {
        for s in track.samples(sh, &demux, cancel) {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            let s = s?;
            read_into(&cell, s.range, &mut sample)?;
            // Before the decoder reads them: its work and vidcopy's grow with every message.
            hold_sei(&sample, len_size, avc, &mut sei_held)?;
            // Only an HEVC sample is scanned for a Dolby Vision RPU.
            let nal = if avc {
                None
            } else {
                dolby::rpu_nal(&sample, len_size, dv)?
            };
            if let (Some(c), Some(nal)) = (frames.carry.as_mut(), nal) {
                c.read(s.number, nal, cancel)?;
            }
            // The tag carries the decode number: equal presentation times still have one order.
            dec.push(&sample, s.number, cancel)?;
            while let Some((tag, pic)) = dec.pull()? {
                frames.picture(tag, &pic, &mut out)?;
            }
        }
        dec.flush()?;
        while let Some((tag, pic)) = dec.pull()? {
            frames.picture(tag, &pic, &mut out)?;
        }
        frames.flush(&mut out)
    })();
    if let Err(e) = walked {
        // A frame still with the encoder comes before the one that failed, so its error does too.
        frames.drain(&mut out)?;
        return Err(e);
    }
    // Every sample gives exactly one picture (PicOutputFlag 0 is caught here), and every RPU
    // went with its picture. An RPU whose picture is never output is not dropped early: the
    // output-order check refuses the source before the carry's cap is reached.
    let held = frames.carry.as_ref().is_some_and(|c| !c.is_empty());
    if frames.outputs != track.sample_count || frames.timeline.next()?.is_some() || held {
        return Err(OUTPUT_COUNT);
    }
    let (head, body) = out.finish()?;
    let bytes = u64::try_from(head.len())
        .ok()
        .and_then(|h| h.checked_add(body))
        .ok_or(WRITER)?;
    let source_bytes = Shared(&cell).seek(SeekFrom::End(0)).map_err(io_err)?;
    Ok((Copied { head, bytes, pre }, source_bytes))
}

/// The level of the rate cap and `ByteCap` (depth 0) and the level written in the stream (the
/// copy's depth, up to [`LEVEL_CEILING`]): the cap follows the depth 0 level.
fn levels(
    size: (u32, u32),
    timing: &av1::VideoTiming,
    max_depth: u8,
    limits: &av1::Limits,
) -> Result<(u8, u8), Error> {
    let (w, h) = size;
    let base = av1::choose_level(w, h, timing, None, limits)?;
    let (level, _) = av1::choose_level_depth(w, h, timing, None, LEVEL_CEILING, max_depth, limits)?;
    Ok((base, level))
}

/// `max_alloc` covers every share, or `LimitExceeded`.
fn check_budget(max_alloc: usize) -> Result<(), Error> {
    if max_alloc < TOTAL {
        return Err(Error::LimitExceeded);
    }
    Ok(())
}

/// `(d, e)`: `d = max(1, T/4)` threads decode and scale, `e = min(8, T - d)` (at least 1)
/// encode, of `T = max(1, max_threads)`.
fn threads(max_threads: usize) -> (usize, usize) {
    let t = max_threads.max(1);
    let d = t.checked_div(4).unwrap_or(0).max(1);
    (d, t.saturating_sub(d).clamp(1, 8))
}

/// Adds the bytes of the SEI NAL units of the sample `s` (NAL units after `len_size`-byte
/// lengths) to `held`, and is `Unsupported(Sei)` past [`SEI_CAP`]. `held` starts again after a
/// sample with a slice: samples with none leave their messages to the next picture.
fn hold_sei(mut s: &[u8], len_size: usize, avc: bool, held: &mut u64) -> Result<(), Error> {
    let mut slice = false;
    while let Some((len, rest)) = s.split_at_checked(len_size) {
        let n = len.iter().try_fold(0usize, |a, &b| {
            a.checked_mul(256)?.checked_add(usize::from(b))
        });
        let Some((nal, tail)) = n.and_then(|n| rest.split_at_checked(n)) else {
            break;
        };
        if let Some(&b) = nal.first() {
            let (sei, vcl) = if avc {
                (b & 0x1f == 6, matches!(b & 0x1f, 1 | 5))
            } else {
                let kind = (b >> 1) & 0x3f;
                (matches!(kind, 39 | 40), kind < 32)
            };
            slice |= vcl;
            if sei {
                *held = held.saturating_add(nal.len() as u64);
                if *held > SEI_CAP {
                    return Err(Error::Unsupported(Unsupported::Sei));
                }
            }
        }
        s = tail;
    }
    if slice {
        *held = 0;
    }
    Ok(())
}

/// The probe of the movie (fail closed): the one HEVC or H.264 video track. The audio (`soun`),
/// timed metadata (`meta`) and time code (`tmcd`) tracks are checked by `CopiedTrack::read`, and
/// the `tref` boxes by `RawHead::read`. An edit with a rate other than 1 on any track is
/// `EditListRate`.
fn probe(movie: &isobmff::Movie) -> Result<&Track, Error> {
    let mut video = movie.tracks.iter().filter(|t| &t.handler.0 == b"vide");
    let track = video
        .next()
        .ok_or(Error::Unsupported(Unsupported::VideoTrackCount))?;
    if video.next().is_some() {
        return Err(Error::Unsupported(Unsupported::VideoTrackCount));
    }
    if movie
        .tracks
        .iter()
        .any(|t| !matches!(&t.handler.0, b"vide" | b"soun" | b"meta" | b"tmcd"))
    {
        return Err(Error::Unsupported(Unsupported::TrackType));
    }
    if movie
        .tracks
        .iter()
        .flat_map(|t| &t.edits)
        .any(|e| e.rate_integer != 1 || e.rate_fraction != 0)
    {
        return Err(Error::Unsupported(Unsupported::EditListRate));
    }
    let facts = movie.facts(&REBUILT)?;
    if facts.emsg > 0 || facts.prft > 0 {
        return Err(Error::Unsupported(Unsupported::PositionalBox));
    }
    if facts.tail.is_some() {
        return Err(CONTAINER);
    }
    if facts.raw_bytes > RAW_CAP {
        return Err(Error::Unsupported(Unsupported::MetadataSize));
    }
    // A `meta` whose `iloc` points at file offsets would point at the wrong bytes in the copy;
    // one that cannot be read might.
    if facts.meta_file_offset != Some(false) {
        return Err(CONTAINER);
    }
    // The raw boxes are copied where isobmff places them (`RawHead`: the top level, `moov` and
    // each `trak`). One it cannot place (fragment level, deeper in a `trak`) is never dropped
    // silently.
    let raw = |k: &isobmff::FourCc| matches!(&k.0, b"udta" | b"meta" | b"uuid");
    // Any other top-level or `moov` box the writer does not rebuild is never dropped silently.
    let head = movie
        .other_boxes
        .get(..movie.fragment_other_from)
        .unwrap_or(&movie.other_boxes);
    if head.iter().any(|(k, _)| !raw(k) && !REBUILT.contains(k)) {
        return Err(CONTAINER);
    }
    let top = movie
        .other_boxes
        .iter()
        .filter(|(k, _)| raw(k))
        .all(|&(_, e)| placed(&movie.top, e) || placed(&movie.moov, e));
    let traks = movie.tracks.iter().all(|t| {
        t.other_boxes
            .iter()
            .filter(|(k, _)| raw(k))
            .all(|&(_, e)| placed(&t.raw, e))
    });
    if !(top && traks && movie.frag_meta.is_empty()) {
        return Err(CONTAINER);
    }
    match track.entries.as_slice() {
        [e] if matches!(&e.kind.0, b"hvc1" | b"hev1" | b"avc1") => Ok(track),
        [e] if matches!(&e.kind.0, b"dvh1" | b"dvhe") => Err(DOLBY),
        _ => Err(CODEC),
    }
}

/// The box at `e` is one that `RawHead` copies at this level: a `udta` or `uuid` of the level,
/// or a `meta` of the level or inside one of its `udta`.
fn placed(level: &RawBoxes, e: Extent) -> bool {
    // isobmff lists the boxes in file order.
    let among = |v: &[Extent]| {
        v.binary_search_by_key(&e.offset, |x| x.offset)
            .is_ok_and(|i| v.get(i) == Some(&e))
    };
    among(&level.udta)
        || among(&level.uuid)
        || level
            .meta
            .binary_search_by_key(&e.offset, |m| m.whole.offset)
            .is_ok_and(|i| level.meta.get(i).is_some_and(|m| m.whole == e))
}

/// An audio decode time `dts` (timescale `ats`) before a video presentation time `pts`
/// (timescale `vts`). Both products fit `i128`.
/// Media times, edit lists left out: an audio sample can land up to the difference of
/// the two edits (tens of ms) off the fragment boundary. Map both to the movie timeline if a
/// player needs it exact.
fn before(dts: i64, ats: u32, pts: i64, vts: u32) -> bool {
    let a = i128::from(dts).checked_mul(i128::from(vts));
    let v = i128::from(pts).checked_mul(i128::from(ats));
    matches!((a, v), (Some(a), Some(v)) if a < v)
}

/// A Dolby Vision configuration record child: `dvcC` or `dvvC`.
fn dv_config(k: &isobmff::FourCc) -> bool {
    matches!(&k.0, b"dvcC" | b"dvvC")
}

/// The `esds` of the `mp4a` entry `b` (one whole box with a 32-bit size), `None` when it is
/// missing or does not read: the first `esds` (ISO/IEC 14496-14 5.6) among the children after
/// the 28 bytes of a version 0 entry, each child before it a whole box (a 32-bit size, size 1
/// with a 64-bit one, or size 0 to the end); after its version and flags, an `ES_Descriptor`
/// (ISO/IEC 14496-1 7.2.6.5), its `ES_ID` and flags, the fields the flags announce, then a
/// `DecoderConfigDescriptor` (7.2.6.6). Any `objectTypeIndication` is taken; for MPEG-4 audio
/// (0x40) the 13 bytes of fixed fields are followed by a `DecoderSpecificInfo` (7.2.6.7) that
/// holds the audio object type: 5 bits, or 11 when they are 31 (ISO/IEC 14496-3 1.6.2.1).
fn mp4a_esds(b: &[u8]) -> Option<()> {
    // Version 0 only: the children of a QuickTime entry (version 1 or 2) are not at offset 36.
    if b.get(16..18)? != [0, 0] {
        return None;
    }
    let mut rest = b.get(36..)?;
    let esds = loop {
        let (size, head) = match u32::from_be_bytes(*rest.first_chunk::<4>()?) {
            0 => (rest.len(), 8),
            1 => {
                let large = u64::from_be_bytes(*rest.get(8..)?.first_chunk::<8>()?);
                (usize::try_from(large).ok()?, 16)
            }
            n => (usize::try_from(n).ok()?, 8),
        };
        if size < head {
            return None;
        }
        let (child, tail) = rest.split_at_checked(size)?;
        if child.get(4..8)? == b"esds" {
            break child.get(head..)?;
        }
        rest = tail;
    };
    // Version and flags, then `ES_ID` and the flags of `dependsOn_ES_ID` (0x80), a URL (0x40)
    // and `OCR_ES_Id` (0x20).
    let es = descriptor(esds.get(4..)?, 3)?;
    let &[_, _, flags] = es.first_chunk::<3>()?;
    let mut at = 3usize;
    if flags & 0x80 != 0 {
        at = at.saturating_add(2);
    }
    if flags & 0x40 != 0 {
        let n = *es.get(at)?;
        at = at.saturating_add(1).saturating_add(usize::from(n));
    }
    if flags & 0x20 != 0 {
        at = at.saturating_add(2);
    }
    let dcd = descriptor(es.get(at..)?, 4)?;
    if *dcd.first()? != 0x40 {
        return Some(());
    }
    // `objectTypeIndication`, `streamType`, `bufferSizeDB`, `maxBitrate`, `avgBitrate`.
    let dsi = descriptor(dcd.get(13..)?, 5)?;
    let aot = *dsi.first()? >> 3;
    if aot == 31 && dsi.len() < 2 {
        return None;
    }
    Some(())
}

/// The payload of the descriptor at the start of `s`, which must be of tag `tag` and fit `s`:
/// the tag byte, then a size of 1 to 4 bytes of 7 bits each, the high bit set on all but the
/// last (ISO/IEC 14496-1 8.3.3).
fn descriptor(s: &[u8], tag: u8) -> Option<&[u8]> {
    let (&t, mut rest) = s.split_first()?;
    if t != tag {
        return None;
    }
    let mut size = 0usize;
    for _ in 0..4 {
        let (&b, r) = rest.split_first()?;
        rest = r;
        size = (size << 7) | usize::from(b & 0x7f);
        if b & 0x80 == 0 {
            return rest.get(..size);
        }
    }
    None
}

/// The codec configuration child of `entry`: `avcC` for `avc1`, `hvcC` for `hvc1` and `hev1`.
fn config_kind(entry: &isobmff::SampleEntry) -> &'static [u8; 4] {
    if &entry.kind.0 == b"avc1" {
        b"avcC"
    } else {
        b"hvcC"
    }
}

/// The sample entry children: the allow-list and the entry's own codec configuration, each type
/// at most once, and at most one Dolby Vision configuration record (`dvcC` or `dvvC`; two are
/// `DolbyVisionProfile`).
fn check_entry(
    entry: &isobmff::SampleEntry,
    kids: &[(isobmff::FourCc, Extent)],
) -> Result<(), Error> {
    if kids.iter().filter(|(k, _)| dv_config(k)).count() > 1 {
        return Err(Error::Unsupported(Unsupported::DolbyVisionProfile));
    }
    for (i, (k, _)) in kids.iter().enumerate() {
        let known = &k.0 == config_kind(entry) || ENTRY_CHILDREN.contains(&&k.0);
        if !known || kids.iter().take(i).any(|(p, _)| p == k) {
            return Err(ENTRY);
        }
    }
    let v = entry.video.ok_or(CODEC)?;
    let n = v.counts;
    if n.colr_icc > 0 || n.colr_other > 0 || v.invalid.is_some() {
        return Err(ENTRY);
    }
    if v.fiel.is_some_and(|f| !f.is_progressive()) {
        return Err(ENTRY);
    }
    Ok(())
}

/// The bytes of the entry after its last child: none, or the optional terminator of Apple's
/// QuickTime File Format (Video sample description), exactly 4 zero bytes. isobmff-rs skips any
/// tail under 8 bytes; every other tail is a malformed entry (`SampleEntryBox`), as the gate
/// rules. An entry without children has no `hvcC` or `avcC` and is refused later (`Codec`).
fn check_tail<R: Read + Seek>(
    r: &RefCell<R>,
    entry: &isobmff::SampleEntry,
    kids: &[(isobmff::FourCc, Extent)],
) -> Result<(), Error> {
    let Some(&(_, last)) = kids.last() else {
        return Ok(());
    };
    let from = last.end().ok_or(ENTRY)?;
    let to = entry.range.end().ok_or(ENTRY)?;
    let four = Extent {
        offset: from,
        length: 4,
    };
    match to.checked_sub(from) {
        Some(0) => Ok(()),
        Some(4) if read_box(r, four)? == [0; 4] => Ok(()),
        _ => Err(ENTRY),
    }
}

/// 4:2:0 at 8 or 10 bits, luma and chroma alike.
fn check_format(info: &hevc::Info) -> Result<(), Error> {
    if info.chroma_format != hevc::ChromaFormat::Yuv420
        || info.bit_depth_luma != info.bit_depth_chroma
        || !matches!(info.bit_depth_luma, 8 | 10)
    {
        return Err(CHROMA);
    }
    Ok(())
}

/// The `hvcC` bytes 1..13 equal the SPS's (ISO/IEC 14496-15 8.3.3.1): byte 1
/// `general_profile_space << 6 | general_tier_flag << 5 | general_profile_idc`, bytes 2..6 the
/// compatibility flags and bytes 6..12 the 48 constraint flags, big endian, and byte 12
/// `general_level_idc`. A shorter record differs.
fn check_hvcc_profile(
    hvcc: &[u8],
    space: u8,
    tier: bool,
    idc: u8,
    compat: u32,
    constraint: u64,
    level: u8,
) -> Result<(), Error> {
    let [f0, f1, f2, f3] = compat.to_be_bytes();
    let [_, _, c0, c1, c2, c3, c4, c5] = constraint.to_be_bytes();
    let byte1 = (space << 6) | (u8::from(tier) << 5) | idc;
    let sps = [byte1, f0, f1, f2, f3, c0, c1, c2, c3, c4, c5, level];
    if hvcc.get(1..13) == Some(&sps[..]) {
        Ok(())
    } else {
        Err(ENTRY)
    }
}

/// Main, Main 10, Main Intra or Main 10 Intra by the H.265 conformance rules of A.3.2, A.3.3
/// and A.3.5, from the SPS (`flag[j]` in bit `31 - j`, the constraint flags in bits 47..0):
/// `general_profile_idc` 1 or `flag[1]`, 2 or `flag[2]`, or 4 or `flag[4]` with the constraint
/// bits 43..36 (`max_12bit` to `one_picture_only`) equal to the Table A.2 row of Main Intra or
/// of Main 10 Intra. Bit 35 (`lower_bit_rate`) may be either; the other bits are not compared.
fn check_profile(profile_idc: u8, compat: u32, constraint: u64) -> Result<(), Error> {
    let main = matches!(profile_idc, 1 | 2) || compat & 0x6000_0000 != 0;
    let rext = profile_idc == 4 || compat & 0x0800_0000 != 0;
    // 1,1,1,1,1,0,1,0 (Main Intra) or 1,1,0,1,1,0,1,0 (Main 10 Intra) in bits 43..36.
    let row = constraint & 0x0FF0_0000_0000;
    if main || (rext && matches!(row, 0x0FA0_0000_0000 | 0x0DA0_0000_0000)) {
        Ok(())
    } else {
        Err(CHROMA)
    }
}

/// A source `colr` (`nclx` or `nclc`) gives the VUI's codes, and an `nclx` its range.
fn colr_matches(colr: Option<isobmff::Colr>, v: &hevc::Vui) -> bool {
    let codes = |p: u16, t: u16, m: u16| {
        (p, t, m)
            == (
                u16::from(v.colour_primaries),
                u16::from(v.transfer_characteristics),
                u16::from(v.matrix_coeffs),
            )
    };
    match colr {
        Some(isobmff::Colr::Nclx {
            primaries,
            transfer,
            matrix,
            full_range,
        }) => codes(primaries, transfer, matrix) && full_range == v.video_full_range,
        Some(isobmff::Colr::Nclc {
            primaries,
            transfer,
            matrix,
        }) => codes(primaries, transfer, matrix),
        // Any other `colr` is refused by `check_entry`.
        _ => true,
    }
}

/// The source short side must be in 16..=2160 (the allow-list's size row).
fn check_short_side(w: u32, h: u32) -> Result<(), Error> {
    if (16..=2160).contains(&w.min(h)) {
        Ok(())
    } else {
        Err(Error::Unsupported(Unsupported::Size))
    }
}

/// The colour codes the copy takes, each field on its own: primaries 1, 2, 5, 6 and 9, transfer 1,
/// 2, 6, 13, 14, 15, 16 and 18, matrix 1, 2, 5, 6 and 9 (`docs/pipeline.md`).
fn colour_allowed(v: &hevc::Vui) -> bool {
    matches!(v.colour_primaries, 1 | 2 | 5 | 6 | 9)
        && matches!(
            v.transfer_characteristics,
            1 | 2 | 6 | 13 | 14 | 15 | 16 | 18
        )
        && matches!(v.matrix_coeffs, 1 | 2 | 5 | 6 | 9)
}

/// The sample aspect ratio a VUI gives (Table E-1 of H.264 and of H.265), `None` when
/// unspecified.
fn vui_sar(v: &hevc::Vui) -> Option<(u32, u32)> {
    // aspect_ratio_idc 1 to 16; 17 to 254 are reserved and count as unspecified.
    const TABLE: [(u32, u32); 16] = [
        (1, 1),
        (12, 11),
        (10, 11),
        (16, 11),
        (40, 33),
        (24, 11),
        (20, 11),
        (32, 11),
        (80, 33),
        (18, 11),
        (15, 11),
        (64, 33),
        (160, 99),
        (4, 3),
        (3, 2),
        (2, 1),
    ];
    let (w, h) = match v.aspect_ratio_idc {
        255 => v.aspect_ratio.map(|(w, h)| (u32::from(w), u32::from(h)))?,
        n => *TABLE.get(usize::from(n).checked_sub(1)?)?,
    };
    (w > 0 && h > 0).then_some((w, h))
}

/// Whether the copy keeps the VUI's sample aspect ratio. The copy's only source of it is the
/// entry's `pasp` (`hSpacing`, `vSpacing`), so a ratio other than 1:1 needs a `pasp` of the same
/// ratio.
fn sar_kept(v: &hevc::Vui, pasp: Option<&[u8]>) -> bool {
    let Some((w, h)) = vui_sar(v) else {
        return true;
    };
    let word = |b: &[u8]| b.try_into().ok().map(u32::from_be_bytes).map(u64::from);
    let pasp = pasp.and_then(|p| Some((word(p.get(..4)?)?, word(p.get(4..8)?)?)));
    w == h
        || pasp.is_some_and(|(x, y)| {
            x > 0 && y > 0 && x.saturating_mul(h.into()) == y.saturating_mul(w.into())
        })
}

/// The payload of a whole box: what follows its 8-byte header, or its 16-byte one with a
/// `largesize`.
fn box_payload(b: &[u8]) -> &[u8] {
    let at = if b.get(..4) == Some(&[0, 0, 0, 1]) {
        16
    } else {
        8
    };
    b.get(at..).unwrap_or_default()
}

/// When the source entry has an `mdcv` (or `clli`) box, every MDCV (137) (or CLL (144)) SEI
/// payload must equal the box payload byte for byte, else `Colour`. Both have the same layout;
/// the SEI lengths are checked first (`sei::State::update`). The `hvcC` SEI messages come with
/// the first picture.
fn check_hdr_boxes(
    sei: &[hevc::SeiMessage],
    mdcv: Option<&[u8]>,
    clli: Option<&[u8]>,
) -> Result<(), Error> {
    for m in sei {
        let b = match m.payload_type {
            137 => mdcv,
            144 => clli,
            _ => None,
        };
        if b.is_some_and(|b| b != m.payload.as_slice()) {
            return Err(COLOUR);
        }
    }
    Ok(())
}

/// What every picture's VUI must share with the first: codes, range and chroma siting.
fn colour_key(v: &hevc::Vui) -> (u8, u8, u8, bool, u8) {
    (
        v.colour_primaries,
        v.transfer_characteristics,
        v.matrix_coeffs,
        v.video_full_range,
        v.chroma_sample_loc_type_top,
    )
}

/// The presentation time of a sample, checked.
fn pts(s: &Sample) -> Result<i64, Error> {
    s.dts.checked_add(i64::from(s.cto)).ok_or(TIMING)
}

fn usize_of(v: u32) -> Result<usize, Error> {
    usize::try_from(v).map_err(|_| Error::LimitExceeded)
}

/// A raw 16.16 `tkhd` size scaled by `new / src`, half up: `(2 * v * new + src) / (2 * src)`.
fn scale_16_16(v: u32, new: u32, src: u32) -> Result<u32, Error> {
    let src = u128::from(src);
    u128::from(v)
        .checked_mul(u128::from(new))
        .and_then(|n| n.checked_mul(2))
        .and_then(|n| n.checked_add(src))
        .and_then(|n| n.checked_div(src.checked_mul(2)?))
        .and_then(|n| u32::try_from(n).ok())
        .ok_or(APERTURE)
}

/// The source `clap` for the copy's size: each width fraction times `w / src_w`, each height
/// fraction times `h / src_h`, exact, reduced by their gcd. A result past 32 bits is
/// `ApertureBox`.
fn scale_clap(c: Clap, src: (u32, u32), new: (u32, u32)) -> Result<Clap, Error> {
    let (width_n, width_d) = ratio(i64::from(c.width_n), c.width_d, new.0, src.0)?;
    let (height_n, height_d) = ratio(i64::from(c.height_n), c.height_d, new.1, src.1)?;
    let (horiz_off_n, horiz_off_d) = ratio(i64::from(c.horiz_off_n), c.horiz_off_d, new.0, src.0)?;
    let (vert_off_n, vert_off_d) = ratio(i64::from(c.vert_off_n), c.vert_off_d, new.1, src.1)?;
    Ok(Clap {
        width_n: u32::try_from(width_n).map_err(|_| APERTURE)?,
        width_d,
        height_n: u32::try_from(height_n).map_err(|_| APERTURE)?,
        height_d,
        horiz_off_n: i32::try_from(horiz_off_n).map_err(|_| APERTURE)?,
        horiz_off_d,
        vert_off_n: i32::try_from(vert_off_n).map_err(|_| APERTURE)?,
        vert_off_d,
    })
}

/// `(n * new) / (d * src)` reduced: the numerator (signed) and the denominator.
fn ratio(n: i64, d: u32, new: u32, src: u32) -> Result<(i64, u32), Error> {
    let num = i128::from(n).checked_mul(i128::from(new)).ok_or(APERTURE)?;
    let den = i128::from(d)
        .checked_mul(i128::from(src))
        .filter(|&v| v > 0)
        .ok_or(APERTURE)?;
    let g = gcd(num.unsigned_abs(), den.unsigned_abs()).max(1);
    let g = i128::try_from(g).map_err(|_| APERTURE)?;
    let num = num.checked_div(g).ok_or(APERTURE)?;
    let den = den.checked_div(g).ok_or(APERTURE)?;
    Ok((
        i64::try_from(num).map_err(|_| APERTURE)?,
        u32::try_from(den).map_err(|_| APERTURE)?,
    ))
}

fn gcd(mut a: u128, mut b: u128) -> u128 {
    while let Some(r) = a.checked_rem(b) {
        a = b;
        b = r;
    }
    a
}

/// The fragment of a kept frame: `floor((pts - p0) / 2 s)`. A fragment starts at the first kept
/// frame at or after each 2 s boundary of the clock `pts - p0`.
fn fragment(pts: i64, p0: i64, ts: u32) -> Result<i128, Error> {
    floor_div(
        sub(i128::from(pts), i128::from(p0))?,
        mul(2, i128::from(ts))?,
    )
}

/// One source reader for every walk and every sample read. The walks seek before every read
/// (isobmff `read_at`), so they interleave on one reader.
struct Shared<'a, R>(&'a RefCell<R>);

impl<R> Clone for Shared<'_, R> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<R> Copy for Shared<'_, R> {}

fn busy() -> io::Error {
    io::Error::other("reader in use")
}

impl<R: Read> Read for Shared<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.try_borrow_mut().map_err(|_| busy())?.read(buf)
    }
}

impl<R: Seek> Seek for Shared<'_, R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.0.try_borrow_mut().map_err(|_| busy())?.seek(pos)
    }
}

fn io_err(e: io::Error) -> Error {
    if e.kind() == io::ErrorKind::UnexpectedEof {
        Error::Malformed("truncated")
    } else {
        Error::Io(e.kind())
    }
}

/// Reads the bytes of `e` into `buf` (resized to fit; it was reserved for the largest sample).
fn read_into<R: Read + Seek>(r: &RefCell<R>, e: Extent, buf: &mut Vec<u8>) -> Result<(), Error> {
    let len = usize::try_from(e.length).map_err(|_| Error::LimitExceeded)?;
    buf.clear();
    buf.try_reserve(len).map_err(|_| Error::LimitExceeded)?;
    buf.resize(len, 0);
    let mut r = r.try_borrow_mut().map_err(|_| io_err(busy()))?;
    r.seek(SeekFrom::Start(e.offset)).map_err(io_err)?;
    r.read_exact(buf).map_err(io_err)
}

/// A small box (at most 1 MiB) read whole.
fn read_box<R: Read + Seek>(r: &RefCell<R>, e: Extent) -> Result<Vec<u8>, Error> {
    if e.length > BOX_CAP {
        return Err(Error::LimitExceeded);
    }
    let mut v = Vec::new();
    read_into(r, e, &mut v)?;
    Ok(v)
}

/// vidcopy's own buffers, sized and checked against the frame share before decoding.
struct Buffers {
    dst8: Vec<u8>,
    out16: Vec<u16>,
    /// A second copy picture, for an encoder on its own thread; `None` when the share does not
    /// hold it.
    spare: Option<Vec<u16>>,
    sample: Vec<u8>,
}

impl Buffers {
    /// One source picture (which the decoder hands over), the copy's planes as `u16`, the 8-bit
    /// scaled planes when 8-bit is scaled, the largest sample, and for a Dolby Vision source
    /// (`dv`) its held RPUs and dovi-rs calls: within 128 MiB, or `LimitExceeded`. The second
    /// copy picture is made only when it fits in the same 128 MiB.
    fn new(
        src: (u32, u32),
        dst: (u32, u32),
        depth: u8,
        scaled: bool,
        max_sample: u64,
        dv: bool,
    ) -> Result<Self, Error> {
        const LIMIT: Error = Error::LimitExceeded;
        let samples = |(w, h): (u32, u32)| -> Result<u64, Error> {
            let luma = u64::from(w).checked_mul(u64::from(h)).ok_or(LIMIT)?;
            let chroma = u64::from(w.div_ceil(2))
                .checked_mul(u64::from(h.div_ceil(2)))
                .ok_or(LIMIT)?;
            luma.checked_add(chroma.checked_mul(2).ok_or(LIMIT)?)
                .ok_or(LIMIT)
        };
        let per = u64::from(depth.div_ceil(8));
        let n_src = samples(src)?;
        let n_dst = samples(dst)?;
        let dst8 = if scaled && depth == 8 { n_dst } else { 0 };
        let need = [
            n_src.checked_mul(per),
            n_dst.checked_mul(2),
            Some(dst8),
            Some(max_sample),
            Some(if dv { dolby::SHARE as u64 } else { 0 }),
        ]
        .into_iter()
        .try_fold(0u64, |acc, x| acc.checked_add(x?))
        .ok_or(LIMIT)?;
        if need > FRAMES as u64 {
            return Err(LIMIT);
        }
        let alloc = |n: u64| usize::try_from(n).map_err(|_| LIMIT);
        let two = n_dst
            .checked_mul(2)
            .and_then(|n| n.checked_add(need))
            .is_some_and(|n| n <= FRAMES as u64);
        let mut b = Self {
            dst8: Vec::new(),
            out16: Vec::new(),
            spare: None,
            sample: Vec::new(),
        };
        if two {
            let mut v = Vec::new();
            v.try_reserve_exact(alloc(n_dst)?).map_err(|_| LIMIT)?;
            b.spare = Some(v);
        }
        b.dst8.try_reserve_exact(alloc(dst8)?).map_err(|_| LIMIT)?;
        b.dst8.resize(alloc(dst8)?, 0);
        b.out16
            .try_reserve_exact(alloc(n_dst)?)
            .map_err(|_| LIMIT)?;
        b.sample
            .try_reserve_exact(alloc(max_sample)?)
            .map_err(|_| LIMIT)?;
        Ok(b)
    }
}

/// The source's video decoder. Both give their pictures in hevc's form, which the walk takes.
enum VideoDecoder {
    Hevc(Box<hevc::Decoder>),
    H264(Box<h264::Decoder>),
}

impl VideoDecoder {
    fn push(&mut self, sample: &[u8], tag: u64, cancel: &AtomicBool) -> Result<(), Error> {
        match self {
            Self::Hevc(d) => d.push(sample, tag, cancel)?,
            Self::H264(d) => d.push(sample, tag, cancel)?,
        }
        Ok(())
    }

    fn pull(&mut self) -> Result<Option<(u64, hevc::Picture)>, Error> {
        Ok(match self {
            Self::Hevc(d) => d.pull(),
            Self::H264(d) => match d.pull() {
                Some((tag, p)) => Some((tag, h264_picture(p)?)),
                None => None,
            },
        })
    }

    fn flush(&mut self) -> Result<(), Error> {
        match self {
            Self::Hevc(d) => d.flush()?,
            Self::H264(d) => d.flush()?,
        }
        Ok(())
    }
}

/// H.264 stream facts in hevc's form. Its pictures are already cropped, so the coded size is the
/// cropped one. The profile, tier and level fields are H.265's and are not read for H.264.
fn h264_info(i: h264::Info) -> Result<hevc::Info, Error> {
    // A stream that may code fields can hold two interlaced fields in a frame picture, which the
    // decoder decodes with no other sign: scaling such a frame would mix the fields.
    if !i.frame_mbs_only {
        return Err(CODEC);
    }
    Ok(hevc::Info {
        width: i.width,
        height: i.height,
        coded_width: i.width,
        coded_height: i.height,
        conformance_window: [0; 4],
        // h264-rs takes 4:2:0 only.
        chroma_format: hevc::ChromaFormat::Yuv420,
        bit_depth_luma: i.bit_depth,
        bit_depth_chroma: i.bit_depth,
        profile_space: 0,
        tier_flag: false,
        profile_idc: 0,
        profile_compatibility_flags: 0,
        profile_constraint_flags: 0,
        level_idc: 0,
        vui: i.vui.map(|v| hevc::Vui {
            aspect_ratio_idc: v.aspect_ratio_idc,
            aspect_ratio: v.aspect_ratio,
            video_format: 5,
            video_full_range: v.video_full_range,
            colour_primaries: v.colour_primaries,
            transfer_characteristics: v.transfer_characteristics,
            matrix_coeffs: v.matrix_coeffs,
            chroma_sample_loc_type_top: v.chroma_sample_loc_type_top,
            chroma_sample_loc_type_bottom: v.chroma_sample_loc_type_top,
            default_display_window: None,
        }),
    })
}

/// An H.264 picture in hevc's form, its buffers moved.
fn h264_picture(p: h264::Picture) -> Result<hevc::Picture, Error> {
    Ok(hevc::Picture {
        info: h264_info(p.info)?,
        planes: p
            .planes
            .into_iter()
            .map(|p| hevc::Plane {
                width: p.width,
                height: p.height,
                samples: hevc::Samples::U8(p.data),
            })
            .collect(),
        poc: p.poc,
        hash_ok: None,
        sei: p
            .sei
            .into_iter()
            .map(|m| hevc::SeiMessage {
                suffix: false,
                payload_type: m.payload_type,
                payload: m.payload,
            })
            .collect(),
    })
}

/// One presentation-order walk with the keep rule: each frame's decode number, `pts` and whether
/// it is kept.
struct Timeline<'a, R> {
    walk: isobmff::Presentation<'a, Shared<'a, R>>,
    keeper: Keeper,
    pending: Option<(u64, i64)>,
}

impl<'a, R: Read + Seek> Timeline<'a, R> {
    fn new(
        track: &'a Track,
        r: Shared<'a, R>,
        limits: &isobmff::Limits,
        cancel: &'a AtomicBool,
        target: Option<(u32, u32)>,
        full_frame_rate: bool,
    ) -> Result<Self, Error> {
        Ok(Self {
            walk: track.presentation(r, limits, cancel),
            keeper: Keeper::new(track.timescale, target, full_frame_rate)?,
            pending: None,
        })
    }

    /// The next frame in presentation order (equal times in decode order): its decode number,
    /// `pts` and whether it is kept; `None` at the end.
    fn next(&mut self) -> Result<Option<(u64, i64, bool)>, Error> {
        loop {
            match self.walk.next().transpose()? {
                Some(s) => {
                    let p = pts(&s)?;
                    let prev = self.pending.replace((s.number, p));
                    if let (Some((n, prev)), Some(keep)) = (prev, self.keeper.push(p)?) {
                        return Ok(Some((n, prev, keep)));
                    }
                }
                None => {
                    return match self.pending.take() {
                        Some((n, p)) => Ok(Some((n, p, self.keeper.finish()?.unwrap_or(false)))),
                        None => Ok(None),
                    };
                }
            }
        }
    }

    /// The next frame for the picture the decoder output with `tag`, its sample's decode number:
    /// its `pts` and whether it is kept. Another number is `Timing("timing: output order")`,
    /// equal presentation times included; no frame left is `Timing("timing: output count")`.
    fn pair(&mut self, tag: u64) -> Result<(i64, bool), Error> {
        let (n, pts, keep) = self.next()?.ok_or(OUTPUT_COUNT)?;
        if tag != n {
            return Err(OUTPUT_ORDER);
        }
        Ok((pts, keep))
    }

    /// The next kept frame's `pts`.
    fn next_kept(&mut self) -> Result<Option<i64>, Error> {
        while let Some((_, p, keep)) = self.next()? {
            if keep {
                return Ok(Some(p));
            }
        }
        Ok(None)
    }
}

/// A kept frame, encoded, for the writer.
struct Kept {
    unit: av1::Unit,
    pts: i64,
    sample: WriteSample,
    /// The frame starts a new fragment.
    cut: bool,
}

/// One kept frame for the encoder.
struct Input {
    /// `[Y, U, V]` of the copy's size, one after the other.
    planes: Vec<u16>,
    pts: u64,
    force_key: bool,
    metadata: Vec<av1::Metadata>,
}

/// The copy's video encoder and what every frame of its stream shares.
struct Stream {
    enc: av1::VideoEncoder,
    size: (u32, u32),
    depth: u8,
    color: av1::ColorInfo,
    limits: av1::Limits,
}

impl Stream {
    /// Encodes `input`, or with `None` flushes: the units that are ready.
    fn run(&mut self, input: Option<&Input>, cancel: &AtomicBool) -> Result<Vec<av1::Unit>, Error> {
        let Some(f) = input else {
            return Ok(self.enc.flush(&self.limits, cancel)?);
        };
        let (w, h) = (usize_of(self.size.0)?, usize_of(self.size.1)?);
        let c = w.div_ceil(2);
        let luma = w.checked_mul(h).ok_or(PLANES)?;
        let chroma = c.checked_mul(h.div_ceil(2)).ok_or(PLANES)?;
        let frame = av1::VideoFrame {
            image: av1::Image {
                width: self.size.0,
                height: self.size.1,
                bit_depth: self.depth,
                layout: av1::Layout::Yuv420,
                planes: split3(&f.planes, luma, chroma).ok_or(PLANES)?,
                strides: [w, c, c],
                color: self.color,
            },
            pts: f.pts,
            force_key: f.force_key,
            metadata: &f.metadata,
        };
        Ok(self.enc.encode(&frame, &self.limits, cancel)?)
    }
}

/// The units of one input to the encoder's thread, and the input's planes back.
type Coded = (Result<Vec<av1::Unit>, Error>, Vec<u16>);

/// Where the encoder runs.
enum Encoder {
    /// On the caller's thread: `max_threads` 1, or no room for a second copy picture.
    Here(Box<Stream>),
    /// On its own thread, beside the decode and the scale of the next frame. The thread holds at
    /// most one frame (or the flush) and ends when `inputs` is dropped.
    Beside {
        inputs: SyncSender<Option<Input>>,
        outputs: Receiver<Coded>,
        busy: bool,
        /// The copy picture the thread does not hold.
        spare: Vec<u16>,
    },
}

impl Encoder {
    /// Starts the encoder's thread in `scope`; a thread that does not start is `Io`.
    fn beside<'s>(
        scope: &'s Scope<'s, '_>,
        mut stream: Stream,
        spare: Vec<u16>,
        cancel: &'s AtomicBool,
    ) -> Result<Self, Error> {
        let (inputs, rx) = mpsc::sync_channel::<Option<Input>>(1);
        let (tx, outputs) = mpsc::sync_channel(1);
        thread::Builder::new()
            .spawn_scoped(scope, move || {
                for input in rx {
                    let units = stream.run(input.as_ref(), cancel);
                    let planes = input.map_or_else(Vec::new, |f| f.planes);
                    if tx.send((units, planes)).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| Error::Io(e.kind()))?;
        Ok(Self::Beside {
            inputs,
            outputs,
            busy: false,
            spare,
        })
    }

    /// Gives the encoder `input`, or with `None` flushes it; [`Encoder::take`] must have been
    /// called since the last `give`. Returns the units that are ready (beside, none: `take`
    /// gives them) and a buffer for the next frame's planes.
    fn give(
        &mut self,
        input: Option<Input>,
        cancel: &AtomicBool,
    ) -> Result<(Vec<av1::Unit>, Vec<u16>), Error> {
        match self {
            Self::Here(stream) => {
                let units = stream.run(input.as_ref(), cancel)?;
                Ok((units, input.map_or_else(Vec::new, |f| f.planes)))
            }
            Self::Beside {
                inputs,
                busy,
                spare,
                ..
            } => {
                inputs.send(input).map_err(|_| THREAD)?;
                *busy = true;
                Ok((Vec::new(), std::mem::take(spare)))
            }
        }
    }

    /// Waits for the units of what the thread holds; none when it holds nothing.
    fn take(&mut self) -> Result<Vec<av1::Unit>, Error> {
        let Self::Beside {
            outputs,
            busy,
            spare,
            ..
        } = self
        else {
            return Ok(Vec::new());
        };
        if !std::mem::take(busy) {
            return Ok(Vec::new());
        }
        let (units, planes) = outputs.recv().map_err(|_| THREAD)?;
        *spare = planes;
        units
    }
}

/// A kept frame given to the encoder whose unit has not come out (at most two).
struct Pending {
    pts: i64,
    /// `pts - p0`: the `pts` of the unit that shows the frame.
    rel: u64,
    delta: Option<u64>,
    duration: u32,
    cut: bool,
}

/// The per-picture state of walk C.
struct Frames<'a, R> {
    /// Every frame in presentation order, with keep or drop.
    timeline: Timeline<'a, R>,
    /// The kept frames only, one ahead of `timeline`.
    kept: Timeline<'a, R>,
    /// The `pts` of the next kept frame.
    next_kept: Option<i64>,
    sei: sei::State,
    /// The persisting SEI messages changed since the last kept frame (dropped pictures
    /// included): the next kept frame is a key frame.
    persist_changed: bool,
    /// The payloads of the source entry's `mdcv` and `clli`, which every MDCV and CLL SEI
    /// message must equal.
    mdcv: Option<&'a [u8]>,
    clli: Option<&'a [u8]>,
    /// The payload of the source entry's `pasp`, which every picture's sample aspect ratio must
    /// agree with (`sar_kept`).
    pasp: Option<&'a [u8]>,
    /// The stream facts and VUI of the `hvcC` or `avcC` SPS, which every picture must match.
    src: hevc::Info,
    vui: hevc::Vui,
    size: (u32, u32),
    scaler: Option<yuvscale::Scaler>,
    scale_limits: yuvscale::Limits,
    dst8: Vec<u8>,
    out16: Vec<u16>,
    /// `None` only in a data run with no rate cap.
    cap: Option<ByteCap>,
    enc: Encoder,
    /// The length of the encoder's sequence header OBU.
    seq_len: usize,
    p0: i64,
    p_end: i128,
    ts: u32,
    fragment: i128,
    /// The last kept frame's decode gap, for the last frame.
    delta: Option<u64>,
    outputs: u64,
    /// The kept frames given to the encoder whose unit has not come out, oldest first.
    pending: VecDeque<Pending>,
    /// The RPUs of a Dolby Vision source.
    carry: Option<dolby::Carry>,
    cancel: &'a AtomicBool,
}

impl<R: Read + Seek> Frames<'_, R> {
    /// One output picture: the order, format, colour and SEI checks, then for a kept frame the
    /// scale, the encode and the byte check. A kept frame is a key frame when it starts a
    /// fragment, when a persisting SEI message changed since the last kept frame, or when the
    /// encoder's key interval since the last key frame is reached. With the encoder on its own
    /// thread, the frame before this one is byte checked and written here, before this one goes
    /// in, so errors keep the order of the frames.
    fn picture<W: Write>(
        &mut self,
        tag: u64,
        pic: &hevc::Picture,
        out: &mut Mux<'_, R, W>,
    ) -> Result<(), Error> {
        let (pts, keep) = self.timeline.pair(tag)?;
        self.outputs = self.outputs.checked_add(1).ok_or(OUTPUT_COUNT)?;
        let i = &pic.info;
        check_format(i)?;
        if i.bit_depth_luma != self.src.bit_depth_luma {
            return Err(CHROMA);
        }
        if (i.width, i.height) != (self.src.width, self.src.height) {
            return Err(Error::Unsupported(Unsupported::Size));
        }
        let vui = i.vui.ok_or(COLOUR)?;
        if colour_key(&vui) != colour_key(&self.vui) {
            return Err(COLOUR);
        }
        if !sar_kept(&vui, self.pasp) {
            return Err(ENTRY);
        }
        let (mut md, changed) = self.sei.update(&pic.sei)?;
        check_hdr_boxes(&pic.sei, self.mdcv, self.clli)?;
        self.persist_changed |= changed;
        // The RPU, kept or dropped; a kept frame's T.35 metadata OBU comes last.
        if let Some(c) = &mut self.carry {
            md.extend(c.frame(tag, keep, self.cancel)?);
        }
        if !keep {
            return Ok(());
        }
        if self.next_kept != Some(pts) {
            return Err(Error::Malformed("timeline"));
        }
        self.next_kept = self.kept.next_kept()?;
        let delta = match self.next_kept {
            Some(n) => {
                Some(u64::try_from(sub(i128::from(n), i128::from(pts))?).map_err(|_| TIMING)?)
            }
            None => self.delta,
        };
        self.delta = delta;
        let end = self.next_kept.map_or(self.p_end, i128::from);
        let duration = u32::try_from(sub(end, i128::from(pts))?).map_err(|_| TIMING)?;

        let (w, h) = (usize_of(self.size.0)?, usize_of(self.size.1)?);
        planes(
            pic,
            self.scaler.as_mut(),
            &self.scale_limits,
            (w, h),
            &mut self.dst8,
            &mut self.out16,
            self.cancel,
        )?;
        // The fragment cut comes before the encode: a fragment starts with a key frame.
        let frag = fragment(pts, self.p0, self.ts)?;
        let cut = frag > self.fragment;
        self.fragment = self.fragment.max(frag);
        let changed = std::mem::take(&mut self.persist_changed);
        // `p0` is the first kept frame's `pts`, so the encoder's clock starts at 0.
        let rel = u64::try_from(sub(i128::from(pts), i128::from(self.p0))?).map_err(|_| TIMING)?;
        self.drain(out)?;
        self.pending.push_back(Pending {
            pts,
            rel,
            delta,
            duration,
            cut,
        });
        let input = Input {
            planes: std::mem::take(&mut self.out16),
            pts: rel,
            force_key: cut || changed,
            metadata: md,
        };
        let (units, next) = self.enc.give(Some(input), self.cancel)?;
        self.out16 = next;
        self.write(units, out)
    }

    /// Byte checks and writes what the encoder's thread holds, waiting for it.
    fn drain<W: Write>(&mut self, out: &mut Mux<'_, R, W>) -> Result<(), Error> {
        let units = self.enc.take()?;
        self.write(units, out)
    }

    fn write<W: Write>(
        &mut self,
        units: Vec<av1::Unit>,
        out: &mut Mux<'_, R, W>,
    ) -> Result<(), Error> {
        for k in self.samples(units)? {
            out.push(k)?;
        }
        Ok(())
    }

    /// The samples of the units the encoder gave out. Each unit shows one kept frame and units
    /// come out in presentation order, so the oldest pending frame gives the unit's duration,
    /// fragment cut and decode gap.
    fn samples(&mut self, units: Vec<av1::Unit>) -> Result<Vec<Kept>, Error> {
        let mut out = Vec::with_capacity(units.len());
        for unit in units {
            let f = self.pending.pop_front().ok_or(UNIT)?;
            if unit.pts != f.rel {
                return Err(UNIT);
            }
            // The frame's OBUs: a key unit also carries the sequence header.
            let sample_bytes = u64::try_from(unit.sample().len()).map_err(|_| TIMING)?;
            let seq = if unit.key { self.seq_len } else { 0 };
            let seq = u64::try_from(seq).map_err(|_| TIMING)?;
            let size = cap::Encoded {
                sample_bytes,
                frame_obu_bytes: sample_bytes.saturating_sub(seq),
                decoded_frames: unit.decoded,
            };
            if let Some(cap) = &mut self.cap {
                cap.check(f.pts, f.delta, size)?;
            }
            // A key frame (`refresh_frame_flags` 0xFF, AV1 5.9.2) is a sync sample that depends
            // on none; an inter frame depends on earlier ones. A unit with `referenced` false (at
            // depth 1, the one that shows a hidden frame) may not be depended on
            // (`sample_is_depended_on` 2); any other may (1).
            let flags = video_flags(unit.key, unit.key, !unit.referenced);
            let sample = WriteSample {
                duration: f.duration,
                cto: 0,
                flags,
            };
            out.push(Kept {
                unit,
                pts: f.pts,
                sample,
                cut: f.cut,
            });
        }
        Ok(out)
    }

    /// The units the encoder still holds at the end of the stream; every kept frame has one.
    fn flush<W: Write>(&mut self, out: &mut Mux<'_, R, W>) -> Result<(), Error> {
        self.drain(out)?;
        let (units, _) = self.enc.give(None, self.cancel)?;
        self.write(units, out)?;
        self.drain(out)?;
        if !self.pending.is_empty() {
            return Err(OUTPUT_COUNT);
        }
        Ok(())
    }
}

/// `[Y, U, V]` of `p` split at `luma` and `luma + chroma`.
fn split3<T>(p: &[T], luma: usize, chroma: usize) -> Option<[&[T]; 3]> {
    let (y, rest) = p.split_at_checked(luma)?;
    let (u, v) = rest.split_at_checked(chroma)?;
    Some([y, u, v.get(..chroma)?])
}

fn split3_mut<T>(p: &mut [T], luma: usize, chroma: usize) -> Option<[&mut [T]; 3]> {
    let (y, rest) = p.split_at_mut_checked(luma)?;
    let (u, v) = rest.split_at_mut_checked(chroma)?;
    Some([y, u, v.get_mut(..chroma)?])
}

/// The copy's planes into `out` as `u16` (`av1::Image` takes `u16` at every depth), Y, U and V
/// one after the other: a 10-bit picture at identity size as it is; otherwise scaled (8-bit as
/// `u8`).
fn planes(
    pic: &hevc::Picture,
    scaler: Option<&mut yuvscale::Scaler>,
    lim: &yuvscale::Limits,
    (w, h): (usize, usize),
    dst8: &mut [u8],
    out: &mut Vec<u16>,
    cancel: &AtomicBool,
) -> Result<(), Error> {
    use hevc::Samples::{U8, U16};
    const BAD: Error = PLANES;
    let [y, u, v] = pic.planes.as_slice() else {
        return Err(CHROMA);
    };
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let luma = w.checked_mul(h).ok_or(BAD)?;
    let chroma = cw.checked_mul(ch).ok_or(BAD)?;
    let total = chroma
        .checked_mul(2)
        .and_then(|c| c.checked_add(luma))
        .ok_or(BAD)?;
    let src_w = usize_of(y.width)?;
    let src_h = usize_of(y.height)?;
    let strides = [w, cw, cw];
    let src_strides = [src_w, usize_of(u.width)?, usize_of(v.width)?];
    match (&y.samples, &u.samples, &v.samples) {
        (U16(a), U16(b), U16(c)) => {
            let Some(s) = scaler else {
                out.clear();
                for (p, n) in [(a, luma), (b, chroma), (c, chroma)] {
                    out.extend_from_slice(p.get(..n).ok_or(BAD)?);
                }
                return Ok(());
            };
            out.resize(total, 0);
            let [oy, ou, ov] = split3_mut(out.as_mut_slice(), luma, chroma).ok_or(BAD)?;
            let src = yuvscale::Frame420 {
                planes: [a.as_slice(), b.as_slice(), c.as_slice()],
                strides: src_strides,
                w: src_w,
                h: src_h,
            };
            let mut dst = yuvscale::Frame420Mut {
                planes: [oy, ou, ov],
                strides,
                w,
                h,
            };
            s.scale(&mut dst, &src, lim, cancel)?;
        }
        (U8(a), U8(b), U8(c)) => {
            let narrow: [&[u8]; 3] = match scaler {
                None => [a.as_slice(), b.as_slice(), c.as_slice()],
                Some(s) => {
                    let [oy, ou, ov] = split3_mut(dst8, luma, chroma).ok_or(BAD)?;
                    let src = yuvscale::Frame420 {
                        planes: [a.as_slice(), b.as_slice(), c.as_slice()],
                        strides: src_strides,
                        w: src_w,
                        h: src_h,
                    };
                    let mut dst = yuvscale::Frame420Mut {
                        planes: [oy, ou, ov],
                        strides,
                        w,
                        h,
                    };
                    s.scale(&mut dst, &src, lim, cancel)?;
                    split3(dst8, luma, chroma).ok_or(BAD)?
                }
            };
            out.clear();
            out.extend(narrow.iter().flat_map(|p| p.iter().map(|&s| u16::from(s))));
        }
        _ => return Err(CHROMA),
    }
    Ok(())
}

/// One copied audio track's samples, in decode order, not yet written.
struct AudioWalk<'a, R: Read + Seek> {
    id: u32,
    ts: u32,
    walk: Peekable<isobmff::Samples<'a, Shared<'a, R>>>,
}

/// The writer, made at the first kept frame.
struct Mux<'a, R: Read + Seek, W> {
    writer: Option<MovieWriter<'a, W>>,
    body: Option<W>,
    /// The encoder's `av1C`: its four bytes, then the sequence header OBU.
    av1c: &'a [u8],
    spec: &'a OnceCell<MovieSpec<'a>>,
    mvhd: &'a [u8],
    /// The video track; `av1c` is filled at the first frame.
    template: Av1Track<'a>,
    copied: &'a [CopiedTrack],
    raw: &'a RawHead,
    audio: Vec<AudioWalk<'a, R>>,
    cell: &'a RefCell<R>,
    /// One audio sample.
    buf: Vec<u8>,
    /// The video timescale.
    ts: u32,
    limits: isobmff::Limits,
    cancel: &'a AtomicBool,
    id: u32,
}

impl<R: Read + Seek, W: Write> Mux<'_, R, W> {
    /// Writes the audio samples whose decode time is before `until` (a video `pts`), every one
    /// left with `None`, into the open fragment.
    fn audio(&mut self, until: Option<i64>) -> Result<(), Error> {
        let w = self.writer.as_mut().ok_or(WRITER)?;
        let vts = self.ts;
        for a in &mut self.audio {
            let ats = a.ts;
            let due = |s: &Result<Sample, isobmff::Error>| match (s, until) {
                (Ok(s), Some(p)) => before(s.dts, ats, p, vts),
                _ => true,
            };
            while let Some(s) = a.walk.next_if(due) {
                let s = s?;
                if s.range.length > BOX_CAP {
                    return Err(Error::LimitExceeded);
                }
                read_into(self.cell, s.range, &mut self.buf)?;
                w.push(a.id, WriteSample::copy(&s), &self.buf)?;
            }
        }
        Ok(())
    }

    fn push(&mut self, k: Kept) -> Result<(), Error> {
        if self.writer.is_none() {
            let spec_cell = self.spec;
            let _ = spec_cell.set(MovieSpec {
                mvhd: self.mvhd,
                video: Av1Track {
                    av1c: self.av1c,
                    ..self.template
                },
                audio: self.copied,
                raw: Some(self.raw),
            });
            let spec = spec_cell.get().ok_or(WRITER)?;
            let body = self.body.take().ok_or(WRITER)?;
            self.writer = Some(MovieWriter::new(body, spec, &self.limits, self.cancel)?);
        }
        if k.cut {
            // The audio before the new fragment's first frame closes the open one.
            self.audio(Some(k.pts))?;
            self.writer.as_mut().ok_or(WRITER)?.cut()?;
        }
        let w = self.writer.as_mut().ok_or(WRITER)?;
        w.push(self.id, k.sample, k.unit.sample())?;
        Ok(())
    }
}

impl<R: Read + Seek, W: Write> Mux<'_, R, Counting<W>> {
    /// The audio left goes in the last fragment, then the head; with the bytes of the body.
    fn finish(mut self) -> Result<(Head, u64), Error> {
        if self.writer.is_none() {
            return Err(OUTPUT_COUNT);
        }
        self.audio(None)?;
        let (head, body) = self.writer.ok_or(OUTPUT_COUNT)?.finish()?;
        Ok((head, body.n))
    }
}

/// The body writer, counting the bytes it takes.
struct Counting<W> {
    inner: W,
    n: u64,
}

impl<W: Write> Write for Counting<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let k = self.inner.write(buf)?;
        self.n = self.n.saturating_add(u64::try_from(k).unwrap_or(u64::MAX));
        Ok(k)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn key_interval_by_rate() {
        assert_eq!(key_interval(None), 60);
        assert_eq!(key_interval(Some((24, 1))), 60);
        assert_eq!(key_interval(Some((30, 1))), 60);
        assert_eq!(key_interval(Some((30000, 1001))), 60);
        assert_eq!(key_interval(Some((50, 1))), 100);
        assert_eq!(key_interval(Some((60000, 1001))), 120);
        assert_eq!(key_interval(Some((60, 1))), 120);
        assert_eq!(key_interval(Some((120, 1))), 60);
        assert_eq!(key_interval(Some((1, 0))), 60);
    }

    #[test]
    fn budget_edge() {
        assert_eq!(DEMUX + DECODE + SCALE + FRAMES + ENCODE + MUX, TOTAL);
        assert_eq!(check_budget(768 << 20), Ok(()));
        assert_eq!(check_budget((768 << 20) - 1), Err(Error::LimitExceeded));
        assert_eq!(check_budget(767 << 20), Err(Error::LimitExceeded));
        assert_eq!(check_budget(usize::MAX), Ok(()));
    }

    #[test]
    fn levels_at_depth() {
        let timing = |gap, fps| av1::VideoTiming {
            timescale: 600,
            min_gap: Some(gap),
            max_frames_per_second: fps,
        };
        let l = av1::Limits::default();
        let (t30, t60) = (timing(20, 30), timing(10, 60));
        assert_eq!(levels((1920, 1080), &t30, 0, &l), Ok((8, 8)));
        assert_eq!(levels((1920, 1080), &t30, 1, &l), Ok((8, 9)));
        assert_eq!(levels((1920, 1080), &t60, 1, &l), Ok((9, 9)));
        assert_eq!(levels((640, 360), &t30, 1, &l), Ok((1, 4)));
        assert_eq!(cap::Level::av1(8).map(|l| l.cap_kbps), Ok(12_000));
    }

    #[test]
    fn params_range() {
        let cancel = AtomicBool::new(false);
        let run = |q: u8, r: u32| {
            let p = Params {
                q,
                r,
                ..Params::default()
            };
            encode_av1(
                Cursor::new(&[0u8; 0][..]),
                Vec::new(),
                &p,
                &Limits::default(),
                &cancel,
            )
            .err()
        };
        let bad = Some(Error::Invalid("params"));
        assert_eq!(run(101, 0), bad);
        assert_eq!(run(85, 3), bad);
        // 100 and 2 pass the check; the empty source then fails elsewhere.
        assert_ne!(run(100, 2), bad);
    }

    #[test]
    fn thread_split() {
        assert_eq!(threads(0), (1, 1));
        assert_eq!(threads(1), (1, 1));
        assert_eq!(threads(2), (1, 1));
        assert_eq!(threads(4), (1, 3));
        assert_eq!(threads(8), (2, 6));
        assert_eq!(threads(16), (4, 8));
        assert_eq!(threads(64), (16, 8));
    }

    #[test]
    fn short_side_range() {
        let size = Err(Error::Unsupported(Unsupported::Size));
        assert_eq!(check_short_side(16, 16), Ok(()));
        assert_eq!(check_short_side(3840, 2160), Ok(()));
        assert_eq!(check_short_side(100, 15), size);
        assert_eq!(check_short_side(4096, 2162), size);
    }

    #[test]
    fn colr_against_vui() {
        use isobmff::Colr;
        let mut v = hevc::Vui {
            aspect_ratio_idc: 0,
            aspect_ratio: None,
            video_format: 5,
            video_full_range: false,
            colour_primaries: 1,
            transfer_characteristics: 1,
            matrix_coeffs: 1,
            chroma_sample_loc_type_top: 0,
            chroma_sample_loc_type_bottom: 0,
            default_display_window: None,
        };
        let nclx = |p, t, m, full_range| {
            Some(Colr::Nclx {
                primaries: p,
                transfer: t,
                matrix: m,
                full_range,
            })
        };
        let nclc = |p, t, m| {
            Some(Colr::Nclc {
                primaries: p,
                transfer: t,
                matrix: m,
            })
        };
        assert!(colr_matches(None, &v));
        assert!(colr_matches(nclx(1, 1, 1, false), &v));
        assert!(colr_matches(nclc(1, 1, 1), &v));
        for (p, t, m) in [(9, 1, 1), (1, 14, 1), (1, 1, 9), (257, 1, 1)] {
            assert!(!colr_matches(nclx(p, t, m, false), &v), "{p} {t} {m}");
            assert!(!colr_matches(nclc(p, t, m), &v), "{p} {t} {m}");
        }
        // The range bit: nclx only.
        assert!(!colr_matches(nclx(1, 1, 1, true), &v));
        v.video_full_range = true;
        assert!(colr_matches(nclx(1, 1, 1, true), &v));
        assert!(!colr_matches(nclx(1, 1, 1, false), &v));
        assert!(colr_matches(nclc(1, 1, 1), &v));
    }

    #[test]
    fn h264_field_streams_refused() {
        let info = |frame_mbs_only| h264::Info {
            width: 16,
            height: 16,
            coded_width: 16,
            coded_height: 16,
            profile_idc: 77,
            level_idc: 30,
            chroma_format_idc: 1,
            bit_depth: 8,
            frame_mbs_only,
            vui: None,
        };
        assert!(h264_info(info(true)).is_ok());
        assert_eq!(h264_info(info(false)).err(), Some(CODEC));
    }

    #[test]
    fn sar_against_pasp() {
        let vui = |idc, sar| hevc::Vui {
            aspect_ratio_idc: idc,
            aspect_ratio: sar,
            video_format: 5,
            video_full_range: false,
            colour_primaries: 1,
            transfer_characteristics: 1,
            matrix_coeffs: 1,
            chroma_sample_loc_type_top: 0,
            chroma_sample_loc_type_bottom: 0,
            default_display_window: None,
        };
        let pasp = |h: u32, v: u32| [h.to_be_bytes(), v.to_be_bytes()].concat();
        // Unspecified or 1:1: nothing to keep.
        for v in [
            vui(0, None),
            vui(1, None),
            vui(17, None),
            vui(255, Some((0, 3))),
            vui(255, Some((5, 5))),
        ] {
            assert!(sar_kept(&v, None), "{v:?}");
            assert!(sar_kept(&v, Some(&pasp(4, 3))), "{v:?}");
        }
        // 4:3 (idc 14, or Extended_SAR) needs a pasp of that ratio.
        for v in [vui(14, None), vui(255, Some((4, 3)))] {
            assert!(sar_kept(&v, Some(&pasp(4, 3))));
            assert!(sar_kept(&v, Some(&pasp(8, 6))));
            assert!(!sar_kept(&v, None));
            assert!(!sar_kept(&v, Some(&pasp(1, 1))));
            assert!(!sar_kept(&v, Some(&pasp(3, 4))));
            assert!(!sar_kept(&v, Some(&pasp(0, 0))));
            assert!(!sar_kept(&v, Some(&[0; 4])));
        }
    }

    #[test]
    fn colour_allow_list() {
        let vui = |p, t, m| hevc::Vui {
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
        };
        let ok = |code: u8, list: &[u8]| list.contains(&code);
        // Every H.273 value of each field, the other two at 1.
        for c in 0..=u8::MAX {
            let p = ok(c, &[1, 2, 5, 6, 9]);
            let t = ok(c, &[1, 2, 6, 13, 14, 15, 16, 18]);
            let m = ok(c, &[1, 2, 5, 6, 9]);
            assert_eq!(colour_allowed(&vui(c, 1, 1)), p, "primaries {c}");
            assert_eq!(colour_allowed(&vui(1, c, 1)), t, "transfer {c}");
            assert_eq!(colour_allowed(&vui(1, 1, c)), m, "matrix {c}");
        }
        // BT.601 625 and 525, unspecified, HDR10 and HLG.
        for (p, t, m) in [(5, 6, 5), (6, 6, 6), (2, 2, 2), (9, 16, 9), (9, 18, 9)] {
            assert!(colour_allowed(&vui(p, t, m)), "{p} {t} {m}");
        }
        // Still refused: BT.470 M (4), SMPTE 240M (7), linear (8), ICtCp (14).
        for (p, t, m) in [(4, 1, 1), (7, 1, 1), (1, 8, 1), (9, 16, 14)] {
            assert!(!colour_allowed(&vui(p, t, m)), "{p} {t} {m}");
        }
    }

    #[test]
    fn hdr_boxes_against_sei() {
        let sei = |payload_type, payload: &[u8]| hevc::SeiMessage {
            suffix: false,
            payload_type,
            payload: payload.to_vec(),
        };
        let mdcv: Vec<u8> = (0..24).collect();
        let clli = [0x03, 0xe8, 0x01, 0x90];
        let mut mdcv_box = vec![0, 0, 0, 32];
        mdcv_box.extend_from_slice(b"mdcv");
        mdcv_box.extend_from_slice(&mdcv);
        let mut clli_box = vec![0, 0, 0, 12];
        clli_box.extend_from_slice(b"clli");
        clli_box.extend_from_slice(&clli);
        assert_eq!(box_payload(&mdcv_box), mdcv.as_slice());
        assert_eq!(box_payload(&clli_box), clli.as_slice());
        // A largesize header is 16 bytes.
        let mut large = vec![0, 0, 0, 1];
        large.extend_from_slice(b"clli");
        large.extend_from_slice(&20u64.to_be_bytes());
        large.extend_from_slice(&clli);
        assert_eq!(box_payload(&large), clli.as_slice());
        assert_eq!(box_payload(&[0, 0, 0]), &[] as &[u8]);

        let (m, c) = (Some(box_payload(&mdcv_box)), Some(box_payload(&clli_box)));
        let both = [sei(137, &mdcv), sei(144, &clli), sei(5, &[1, 2, 3])];
        assert_eq!(check_hdr_boxes(&both, m, c), Ok(()));
        assert_eq!(check_hdr_boxes(&[], m, c), Ok(()));
        // No box: any SEI value goes.
        let mut other = mdcv.clone();
        other[23] ^= 1;
        let cll = [0x03, 0xe8, 0x01, 0x91];
        assert_eq!(check_hdr_boxes(&[sei(137, &other)], None, None), Ok(()));
        assert_eq!(check_hdr_boxes(&[sei(144, &cll)], m, None), Ok(()));
        // A box and a different SEI, for each of the two.
        assert_eq!(check_hdr_boxes(&[sei(137, &other)], m, c), Err(COLOUR));
        assert_eq!(check_hdr_boxes(&[sei(144, &cll)], m, c), Err(COLOUR));
    }

    #[test]
    fn profile_annex_a3() {
        let (f1, f2) = (1u32 << 30, 1u32 << 29);
        assert_eq!(check_profile(4, f1, 0), Ok(()));
        assert_eq!(check_profile(4, f2, 0), Ok(()));
        assert_eq!(check_profile(4, 0, 0), Err(CHROMA));
        assert_eq!(check_profile(1, 0, 0), Ok(()));
        assert_eq!(check_profile(2, 0, 0), Ok(()));
        assert_eq!(check_profile(3, 0, 0), Err(CHROMA));
        // flag[0] and flag[3] do not count, nor flag[4] without an intra row.
        assert_eq!(
            check_profile(4, (1 << 31) | (1 << 28) | (1 << 27), 0),
            Err(CHROMA)
        );
        // x265 keyint=1: Main Intra, idc 4, flag[4], lower_bit_rate set.
        let f4 = 0x0800_0000;
        assert_eq!(check_profile(4, f4, 0x9FA8_0000_0000), Ok(()));
        // max_8bit clear: Main 10 Intra.
        assert_eq!(check_profile(4, f4, 0x9DA8_0000_0000), Ok(()));
        // lower_bit_rate clear.
        assert_eq!(check_profile(4, f4, 0x9FA0_0000_0000), Ok(()));
        // flag[4] alone with idc 0 counts too.
        assert_eq!(check_profile(0, f4, 0x9FA8_0000_0000), Ok(()));
        // Main 12 Intra.
        assert_eq!(check_profile(4, f4, 0x99A8_0000_0000), Err(CHROMA));
        // Intra clear: a 4:2:0 RExt row that is not intra.
        assert_eq!(check_profile(4, f4, 0x9F88_0000_0000), Err(CHROMA));
    }

    #[test]
    fn hvcc_profile_against_sps() {
        // hvcC bytes 0..13: version; space 2, tier, idc 4; flag[4]; constraints 0x9FA8_0000_0000;
        // level 93.
        let hvcc = [1, 0xa4, 0x08, 0, 0, 0, 0x9f, 0xa8, 0, 0, 0, 0, 93, 0xff];
        let (f, c) = (0x0800_0000, 0x9FA8_0000_0000);
        let ok = |h: &[u8]| check_hvcc_profile(h, 2, true, 4, f, c, 93);
        assert_eq!(ok(&hvcc), Ok(()));
        for at in [1, 2, 5, 7, 11, 12] {
            let mut h = hvcc;
            h[at] ^= 0x02;
            assert_eq!(ok(&h), Err(ENTRY), "{at}");
        }
        assert_eq!(ok(&hvcc[..12]), Err(ENTRY));
        assert_eq!(check_hvcc_profile(&hvcc, 0, true, 4, f, c, 93), Err(ENTRY));
        assert_eq!(check_hvcc_profile(&hvcc, 2, false, 4, f, c, 93), Err(ENTRY));
        assert_eq!(check_hvcc_profile(&hvcc, 2, true, 1, f, c, 93), Err(ENTRY));
        assert_eq!(check_hvcc_profile(&hvcc, 2, true, 4, f, c, 90), Err(ENTRY));
    }

    #[test]
    fn tkhd_and_clap_scaling() {
        // 1920x1080 to 1280x720: the tkhd size and an identity clap.
        assert_eq!(scale_16_16(1920 << 16, 1280, 1920), Ok(1280 << 16));
        assert_eq!(scale_16_16(1080 << 16, 720, 1080), Ok(720 << 16));
        // The tapt example of the writer: 1916.0 becomes 0x04FD5555 (rounded down).
        assert_eq!(scale_16_16(0x077C_0000, 1280, 1920), Ok(0x04FD_5555));
        // Halves round up.
        assert_eq!(scale_16_16(3, 960, 1920), Ok(2));
        assert_eq!(scale_16_16(1, 540, 1080), Ok(1));
        let c = Clap {
            width_n: 1920,
            width_d: 1,
            height_n: 1080,
            height_d: 1,
            horiz_off_n: 0,
            horiz_off_d: 1,
            vert_off_n: 0,
            vert_off_d: 1,
        };
        let s = scale_clap(c, (1920, 1080), (1280, 720)).unwrap();
        assert_eq!(
            (s.width_n, s.width_d, s.height_n, s.height_d),
            (1280, 1, 720, 1)
        );
        assert_eq!((s.horiz_off_n, s.horiz_off_d), (0, 1));
        // 1916/1 x 1280/1920 = 3832/3; an offset of -2/1 becomes -4/3.
        let c = Clap {
            width_n: 1916,
            horiz_off_n: -2,
            ..c
        };
        let s = scale_clap(c, (1920, 1080), (1280, 720)).unwrap();
        assert_eq!((s.width_n, s.width_d), (3832, 3));
        assert_eq!((s.horiz_off_n, s.horiz_off_d), (-4, 3));
        // A zero denominator and a result past 32 bits.
        assert_eq!(
            scale_clap(Clap { width_d: 0, ..c }, (1920, 1080), (1280, 720)),
            Err(APERTURE)
        );
        let big = Clap {
            width_n: u32::MAX,
            width_d: 1,
            ..c
        };
        assert_eq!(scale_clap(big, (1, 1080), (2, 720)), Err(APERTURE));
    }

    #[test]
    fn fragment_cuts() {
        // ts 600, p0 100: the boundaries are 1300 and 2500 (2 s after p0).
        assert_eq!(fragment(100, 100, 600), Ok(0));
        assert_eq!(fragment(1299, 100, 600), Ok(0));
        assert_eq!(fragment(1300, 100, 600), Ok(1));
        assert_eq!(fragment(2499, 100, 600), Ok(1));
        assert_eq!(fragment(2500, 100, 600), Ok(2));
        // A negative p0 counts from p0, not from 0.
        assert_eq!(fragment(1198, -1, 600), Ok(0));
        assert_eq!(fragment(1199, -1, 600), Ok(1));
        // Audio at 48000 against video at 600: 1 s is 48000 and 600 ticks; equal is not before.
        assert!(before(47_999, 48_000, 600, 600));
        assert!(!before(48_000, 48_000, 600, 600));
        assert!(before(-1024, 48_000, 0, 600));
    }

    /// A descriptor of tag `tag` with a 1-byte size.
    fn desc(tag: u8, payload: &[u8]) -> Vec<u8> {
        [&[tag, payload.len() as u8][..], payload].concat()
    }

    /// An `ES_Descriptor` with `flags`, the bytes they announce, and a `DecoderConfigDescriptor`
    /// of `object` whose `DecoderSpecificInfo` is `asc` (none when `None`).
    fn es(flags: u8, extra: &[u8], object: u8, asc: Option<&[u8]>) -> Vec<u8> {
        let dsi = asc.map(|a| desc(5, a)).unwrap_or_default();
        let dcd = desc(4, &[&[object, 0x15][..], &[0; 11], &dsi].concat());
        desc(3, &[&[0, 1, flags][..], extra, &dcd].concat())
    }

    fn boxed(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        [&(payload.len() as u32 + 8).to_be_bytes()[..], kind, payload].concat()
    }

    /// An `mp4a` entry of version 0 with these children.
    fn mp4a(children: &[u8]) -> Vec<u8> {
        boxed(b"mp4a", &[&[0u8; 28][..], children].concat())
    }

    /// The `esds` check of an entry whose only child is an `esds` with this payload.
    fn esds_ok(payload: &[u8]) -> bool {
        let esds = boxed(b"esds", &[&[0u8; 4][..], payload].concat());
        mp4a_esds(&mp4a(&esds)).is_some()
    }

    #[test]
    fn mp4a_esds_rules() {
        let lc = es(0, &[], 0x40, Some(&[0x12, 0x10]));
        // AAC-LC, with an `SLConfigDescriptor` after it, and after another child.
        assert!(esds_ok(&lc));
        assert!(esds_ok(&[&lc[..], &desc(6, &[2])].concat()));
        let btrt = boxed(b"btrt", &[0; 12]);
        let esds = boxed(b"esds", &[&[0u8; 4][..], &lc].concat());
        assert!(mp4a_esds(&mp4a(&[&btrt[..], &esds].concat())).is_some());
        // An `esds` of size 0 runs to the end of the entry.
        let open = [&[0u8, 0, 0, 0][..], b"esds", &[0; 4], &lc].concat();
        assert!(mp4a_esds(&mp4a(&open)).is_some());
        // A 4-byte size.
        let dcd = lc.get(5..).unwrap();
        assert!(esds_ok(
            &[&[3, 0x80, 0x80, 0x80, lc[1]][..], &[0, 1, 0], dcd].concat()
        ));
        // Another object type needs no `DecoderSpecificInfo`.
        assert!(esds_ok(&es(0, &[], 0x6b, None)));

        // No `esds`; a child before it that is not a whole box; an entry too short.
        assert!(mp4a_esds(&mp4a(&[])).is_none());
        assert!(mp4a_esds(&mp4a(&btrt)).is_none());
        assert!(mp4a_esds(&mp4a(&[&[0u8, 0, 0, 4][..], b"btrt", &esds].concat())).is_none());
        assert!(mp4a_esds(&boxed(b"mp4a", &[0; 20])).is_none());
        // A QuickTime entry of version 1, its fields read as children: refused.
        let mut v1 = mp4a(&esds);
        v1[17] = 1;
        assert!(mp4a_esds(&v1).is_none());
        // No `ES_Descriptor`, no `DecoderConfigDescriptor`, no `DecoderSpecificInfo`.
        assert!(!esds_ok(lc.get(2..).unwrap()));
        assert!(!esds_ok(&desc(
            3,
            &[&[0, 1, 0][..], &desc(5, &[0x12, 0x10])].concat()
        )));
        assert!(!esds_ok(&es(0, &[], 0x40, None)));
        // A size with the high bit set on all 4 bytes, or cut off.
        assert!(!esds_ok(&[3, 0x80, 0x80, 0x80, 0x80, 0]));
        assert!(!esds_ok(&[3, 0x80]));
        // A size past the end of its parent.
        let mut long = lc;
        long[1] += 1;
        assert!(!esds_ok(&long));

        // `streamDependenceFlag`, `URL_Flag`, `OCRstreamFlag`: each with its bytes, all three
        // together; each without them fails.
        let lc_asc: &[u8] = &[0x12, 0x10];
        assert!(esds_ok(&es(0x80, &[0, 2], 0x40, Some(lc_asc))));
        assert!(esds_ok(&es(
            0x40,
            &[3, b'a', b'b', b'c'],
            0x40,
            Some(lc_asc)
        )));
        assert!(esds_ok(&es(0x20, &[0, 3], 0x40, Some(lc_asc))));
        let all = [0, 2, 3, b'a', b'b', b'c', 0, 3];
        assert!(esds_ok(&es(0xe0, &all, 0x40, Some(lc_asc))));
        for flags in [0x80, 0x40, 0x20] {
            assert!(!esds_ok(&es(flags, &[], 0x40, Some(lc_asc))));
        }

        // The escape: 31 takes 6 more bits (USAC, 42: 0xf9 0x40); one byte alone fails.
        assert!(esds_ok(&es(0, &[], 0x40, Some(&[0xf9, 0x40]))));
        assert!(!esds_ok(&es(0, &[], 0x40, Some(&[0xf9]))));
        assert!(esds_ok(&es(0, &[], 0x40, Some(&[0xf0]))));
        assert!(!esds_ok(&es(0, &[], 0x40, Some(&[]))));
    }

    #[test]
    fn frame_budget() {
        // 4K 10-bit to 1080p: well within 128 MiB.
        assert!(Buffers::new((3840, 2160), (1920, 1080), 10, true, 8 << 20, false).is_ok());
        // 4096x2176, the largest picture of HEVC level 5.1, uncapped: 10-bit as it is (a Dolby
        // Vision source too), 8-bit through the scaler for a chroma siting change.
        let big = (4096, 2176);
        assert!(Buffers::new(big, big, 10, false, 8 << 20, false).is_ok());
        assert!(Buffers::new(big, big, 10, false, 8 << 20, true).is_ok());
        assert!(Buffers::new(big, big, 8, true, 8 << 20, false).is_ok());
        // The largest sample alone over the share.
        assert!(matches!(
            Buffers::new((64, 64), (64, 64), 8, false, 128 << 20, false),
            Err(Error::LimitExceeded)
        ));
        // The second copy picture, for the encoder's thread, only when the share holds it: a
        // 64x64 8-bit copy needs 18,432 B and the second picture 12,288 B more.
        let spare = |sample: u64| {
            Buffers::new((64, 64), (64, 64), 8, false, sample, false).map(|b| b.spare.is_some())
        };
        assert_eq!(spare((128 << 20) - 30_720), Ok(true));
        assert_eq!(spare((128 << 20) - 30_719), Ok(false));
        assert_eq!(spare((128 << 20) - 18_432), Ok(false));
        // 96 MiB of sample fits, and with a Dolby Vision source's RPUs does not.
        let small = (64, 64);
        assert!(Buffers::new(small, small, 8, false, 96 << 20, false).is_ok());
        assert!(matches!(
            Buffers::new(small, small, 8, false, 96 << 20, true),
            Err(Error::LimitExceeded)
        ));
    }

    /// The scale share at 4096x2176 to the same size, siting 3 (top) to 0 (left): both chroma
    /// axes change. The need is 4,519,216 bytes: one 16-bit plane of 2048x1088, 20 bytes of
    /// filter per output column and row, and one row of 48.
    #[test]
    fn scale_budget() {
        let cancel = AtomicBool::new(false);
        let (w, h) = (4096, 2176);
        let (d, _) = threads(32);
        let lim = yuvscale::Limits {
            max_alloc: SCALE,
            max_threads: d,
            pool: Some(yuvscale::ThreadPool::new(d).unwrap()),
            ..yuvscale::Limits::default()
        };
        let spec = yuvscale::Spec {
            src: (w, h),
            dst: (w, h),
            depth: 10,
            filter: yuvscale::Filter::Lanczos3,
            chroma: yuvscale::ChromaLoc::Top,
            dst_chroma: yuvscale::ChromaLoc::Left,
        };
        let mut s = yuvscale::Scaler::new(&spec, &lim, &cancel).unwrap();
        let strides = [w, w / 2, w / 2];
        let (y, c) = (vec![500u16; w * h], vec![600u16; w * h / 4]);
        let (mut oy, mut ou) = (vec![0; w * h], vec![0; w * h / 4]);
        let mut ov = ou.clone();
        let src = yuvscale::Frame420 {
            planes: [y.as_slice(), c.as_slice(), c.as_slice()],
            strides,
            w,
            h,
        };
        let mut dst = yuvscale::Frame420Mut {
            planes: [oy.as_mut_slice(), ou.as_mut_slice(), ov.as_mut_slice()],
            strides,
            w,
            h,
        };
        s.scale(&mut dst, &src, &lim, &cancel).unwrap();
        assert!(oy == y && ou == c && ov == c);
    }

    /// A fragmented file of 40 samples 20 ticks apart at `ts` 600, in four fragments, made with
    /// the isobmff writer, for the reader tests.
    fn movie() -> Vec<u8> {
        movie_first(20)
    }

    /// [`movie`] with a duration of `first` ticks for the first sample.
    fn movie_first(first: u32) -> Vec<u8> {
        let mvhd = [&[0u8; 12][..], &600u32.to_be_bytes(), &[0; 84]].concat();
        let tkhd = [
            &[0u8, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1][..],
            &[0; 68],
        ]
        .concat();
        let mdhd = [&[0u8; 12][..], &600u32.to_be_bytes(), &[0; 8]].concat();
        let hdlr = [
            &[0u8, 0, 0, 33, b'h', b'd', b'l', b'r'][..],
            &[0; 8],
            b"vide",
            &[0; 13],
        ]
        .concat();
        let spec = MovieSpec {
            mvhd: &mvhd,
            video: Av1Track {
                header: TrackHeader {
                    tkhd: &tkhd,
                    mdhd: &mdhd,
                    hdlr: &hdlr,
                    edits: &[],
                    start: 0,
                },
                width: 64 << 16,
                height: 48 << 16,
                entry_width: 64,
                entry_height: 48,
                av1c: &[0x81, 0x00, 0x0c, 0x00],
                colr: Nclx {
                    primaries: 1,
                    transfer: 1,
                    matrix: 1,
                    full_range: false,
                },
                pasp: None,
                mdcv: None,
                clli: None,
                amve: None,
                dvvc: None,
                clap: None,
                tapt: None,
            },
            audio: &[],
            raw: None,
        };
        let cancel = AtomicBool::new(false);
        let mut w =
            MovieWriter::new(Vec::new(), &spec, &isobmff::Limits::default(), &cancel).unwrap();
        let key = WriteSample {
            duration: 20,
            cto: 0,
            flags: video_flags(true, true, false),
        };
        for i in 0..40u8 {
            if i.is_multiple_of(10) && i > 0 {
                w.cut().unwrap();
            }
            let duration = if i == 0 { first } else { 20 };
            w.push(1, WriteSample { duration, ..key }, &[0x12, 0x00, i])
                .unwrap();
        }
        let (head, body) = w.finish().unwrap();
        [head, body].concat()
    }

    /// A top-level `meta` (ISO/IEC 14496-12 8.11) with a `pict` `hdlr` and an `iloc` version 1
    /// of one item: base offset 16 and one extent of 4 bytes, by construction `method` (0 is a
    /// file offset).
    fn meta_box(method: u8) -> Vec<u8> {
        let hdlr = [
            &[
                0u8, 0, 0, 33, b'h', b'd', b'l', b'r', 0, 0, 0, 0, 0, 0, 0, 0,
            ][..],
            b"pict",
            &[0; 13],
        ]
        .concat();
        let iloc = [
            0u8, 0, 0, 36, b'i', b'l', b'o', b'c', 1, 0, 0, 0, // version 1
            0x44, 0x40, // offset and length 4 bytes, base offset 4 bytes, no index
            0, 1, // one item
            0, 1, 0, method, 0, 0, // item 1, construction method, data reference 0
            0, 0, 0, 16, // base offset
            0, 1, 0, 0, 0, 0, 0, 0, 0, 4, // one extent: offset 0, length 4
        ];
        [
            &[0u8, 0, 0, 81, b'm', b'e', b't', b'a', 0, 0, 0, 0][..],
            &hdlr[..],
            &iloc[..],
        ]
        .concat()
    }

    #[test]
    fn meta_iloc_file_offsets() {
        fn probe_with(extra: &[u8]) -> Result<(), Error> {
            let file = [movie(), extra.to_vec()].concat();
            let cancel = AtomicBool::new(false);
            let m = isobmff::parse_movie(&file, &isobmff::Limits::default(), &cancel).unwrap();
            probe(&m).map(|_| ())
        }
        // The test movie is av01, so a probe past the raw-box rules ends at `Codec`.
        assert_eq!(probe_with(&[]), Err(CODEC));
        // A top-level udta is placed; a meta with an iloc of construction method 1 is copied.
        assert_eq!(
            probe_with(&[0, 0, 0, 8, b'u', b'd', b't', b'a']),
            Err(CODEC)
        );
        assert_eq!(probe_with(&meta_box(1)), Err(CODEC));
        // Construction method 0: the iloc points at file offsets.
        assert_eq!(probe_with(&meta_box(0)), Err(CONTAINER));
        // A top-level box that is neither copied nor rebuilt.
        assert_eq!(
            probe_with(&[0, 0, 0, 8, b'X', b't', b'r', b'a']),
            Err(CONTAINER)
        );
    }

    /// The probe's work grows with the number of raw boxes, not its square: 20,000 empty `udta`
    /// boxes (160 KB) take it no longer than 20 times what isobmff needs to parse them.
    #[test]
    fn probe_is_linear_in_raw_boxes() {
        let file = [movie(), b"\0\0\0\x08udta".repeat(20_000)].concat();
        let cancel = AtomicBool::new(false);
        let t = std::time::Instant::now();
        let m = isobmff::parse_movie(&file, &isobmff::Limits::default(), &cancel).unwrap();
        let parse = t.elapsed();
        let t = std::time::Instant::now();
        // The test movie is av01, so a probe past the raw-box rules ends at `Codec`.
        assert_eq!(probe(&m).map(|_| ()), Err(CODEC));
        let probe = t.elapsed();
        assert!(probe < parse * 20, "probe {probe:?}, parse {parse:?}");
    }

    /// The SEI cap, HEVC and H.264: the bytes of one sample, with those of the samples without a
    /// slice before it.
    #[test]
    fn sei_cap() {
        let nal = |header: u8, len: u64| {
            let mut v = (len as u32).to_be_bytes().to_vec();
            v.resize(4 + len as usize, 0);
            v[4] = header;
            v
        };
        for (avc, sei, slice) in [
            (false, 39 << 1, 1 << 1),
            (false, 40 << 1, 19 << 1),
            (true, 6, 5),
        ] {
            let mut held = 0;
            let mut add = |s: &[Vec<u8>]| hold_sei(&s.concat(), 4, avc, &mut held);
            let over = Err(Error::Unsupported(Unsupported::Sei));
            assert_eq!(add(&[nal(sei, SEI_CAP), nal(slice, 2)]), Ok(()));
            // A slice ends the count; samples without one add up.
            assert_eq!(add(&[nal(sei, SEI_CAP / 2)]), Ok(()));
            assert_eq!(add(&[nal(sei, SEI_CAP / 2)]), Ok(()));
            assert_eq!(add(&[nal(sei, 1), nal(slice, 2)]), over);
        }
    }

    #[test]
    fn shared_interleave() {
        let file = movie();
        let cancel = AtomicBool::new(false);
        let limits = isobmff::Limits::default();
        let cell = RefCell::new(Cursor::new(file.clone()));
        let sh = Shared(&cell);
        let m = isobmff::read_movie(sh, &limits, &cancel).unwrap();
        let t = &m.tracks[0];
        // Separate readers.
        let alone: Vec<Sample> = t
            .samples(Cursor::new(file.clone()), &limits, &cancel)
            .map(Result::unwrap)
            .collect();
        let pres: Vec<Sample> = t
            .presentation(Cursor::new(file.clone()), &limits, &cancel)
            .map(Result::unwrap)
            .collect();
        // One shared reader: two walks and the sample reads, interleaved.
        let mut a = t.samples(sh, &limits, &cancel);
        let mut b = t.presentation(sh, &limits, &cancel);
        let mut buf = Vec::new();
        for (x, y) in alone.iter().zip(&pres) {
            let s = a.next().unwrap().unwrap();
            read_into(&cell, s.range, &mut buf).unwrap();
            assert_eq!(
                &buf[..],
                &file[s.range.offset as usize..][..s.range.length as usize]
            );
            assert_eq!(s, *x);
            assert_eq!(b.next().unwrap().unwrap(), *y);
        }
        assert!(a.next().is_none() && b.next().is_none());
        assert_eq!(alone.len(), 40);
    }

    #[test]
    fn timeline_matches_plan() {
        let file = movie();
        let cancel = AtomicBool::new(false);
        let limits = isobmff::Limits::default();
        let cell = RefCell::new(Cursor::new(file));
        let sh = Shared(&cell);
        let m = isobmff::read_movie(sh, &limits, &cancel).unwrap();
        let t = &m.tracks[0];
        // 40 frames 20 ticks apart at ts 600: 30 fps, every frame kept.
        let mut tl = Timeline::new(t, sh, &limits, &cancel, None, false).unwrap();
        let mut n = 0;
        while let Some((_, p, keep)) = tl.next().unwrap() {
            assert_eq!(p, 20 * n);
            assert!(keep);
            n += 1;
        }
        assert_eq!(n, 40);
        // A 15 fps target keeps every other frame.
        let mut tl = Timeline::new(t, sh, &limits, &cancel, Some((15, 1)), false).unwrap();
        let mut kept = Vec::new();
        while let Some(p) = tl.next_kept().unwrap() {
            kept.push(p);
        }
        let want = rate::plan((0..40).map(|i| i128::from(20 * i)), 600, false).unwrap();
        assert_eq!(want.kept.iter().filter(|&&k| k).count(), 40);
        let plan: Vec<i64> = (0..40).step_by(2).map(|i| 20 * i).collect();
        assert_eq!(kept, plan);
    }

    #[test]
    fn output_order_by_decode_number() {
        // The first sample lasts 0 ticks, so samples 1 and 2 both present at 0.
        let file = movie_first(0);
        let cancel = AtomicBool::new(false);
        let limits = isobmff::Limits::default();
        let cell = RefCell::new(Cursor::new(file));
        let sh = Shared(&cell);
        let m = isobmff::read_movie(sh, &limits, &cancel).unwrap();
        let t = &m.tracks[0];
        let mut tl = Timeline::new(t, sh, &limits, &cancel, None, false).unwrap();
        for want in [(1u64, 0i64), (2, 0), (3, 20)] {
            let (n, p, _) = tl.next().unwrap().unwrap();
            assert_eq!((n, p), want);
        }
        // Pictures in decode order pair; the equal-time pair swapped is `OUTPUT_ORDER`.
        let mut tl = Timeline::new(t, sh, &limits, &cancel, None, false).unwrap();
        assert_eq!(tl.pair(1).map(|(p, _)| p), Ok(0));
        assert_eq!(tl.pair(2).map(|(p, _)| p), Ok(0));
        assert_eq!(tl.pair(3).map(|(p, _)| p), Ok(20));
        let mut tl = Timeline::new(t, sh, &limits, &cancel, None, false).unwrap();
        assert_eq!(tl.pair(2), Err(OUTPUT_ORDER));
    }
}
