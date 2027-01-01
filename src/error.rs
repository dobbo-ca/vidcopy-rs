use std::fmt;

/// Every way a call fails. Errors carry codes only, never file data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The source uses something this crate does not copy. The original is kept.
    Unsupported(Unsupported),
    /// A bad argument: a short side below 2, a short-side cap outside `16..=1080`, a chroma siting
    /// outside H.273's `0..=5`, a target size above the source's, or a `q` above 100 or an `r`
    /// above 2 (`"params"`).
    Invalid(&'static str),
    /// A [`Limits`](crate::Limits) field would be passed, or the allocator refused.
    LimitExceeded,
    /// The cancel flag was set.
    Cancelled,
    /// The reader or the body writer failed, or the encoder's thread did not start; the kind of
    /// its error.
    Io(std::io::ErrorKind),
    /// The source breaks its format, or a crate rejected what vidcopy gave it (a bug). The
    /// detail is a static token of the crate that found it, or vidcopy's own.
    Malformed(&'static str),
    /// The copy saves less than 20% of the source's bytes (`keep_check`): keep the original and
    /// discard the copy. Not an [`Unsupported`] code and not retried automatically: the same
    /// source gives the same copy, so a later `q` or `r` is the caller's decision.
    KeepOriginal(Keep),
}

/// The byte counts behind [`Error::KeepOriginal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Keep {
    /// Where the check ran.
    pub stage: KeepStage,
    /// The source file's length in bytes.
    pub source_bytes: u64,
    /// The copy's length in bytes (one copy; each copy is checked on its own).
    pub copy_bytes: u64,
    /// The copy's pre-check inputs: `Some` from `encode_av1`, `None` from `keep_check`.
    pub pre: Option<Pre>,
}

/// The pre-check inputs, known before the first decode (docs/pipeline.md, Pre-check): the
/// source's bits per copy pixel are `8 x video_bytes / copy_pixels`. Log-only until a limit is
/// fitted; nothing is refused on them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pre {
    /// The bytes of every sample of the source video track.
    pub video_bytes: u64,
    /// The copy's width x height x kept frames.
    pub copy_pixels: u64,
    /// The source's luma bit depth (8 or 10).
    pub bit_depth: u8,
}

/// Where a keep-original check ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeepStage {
    /// After the copy was written, on its real size.
    Measured,
}

/// The unsupported-source codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unsupported {
    /// The video timestamps cannot be copied: a timescale of 0, a presentation time outside
    /// `i64`, presentation order more than 16 frames deeper than decode order, an end of the
    /// source before the last presentation time, or no edit list and an end at or before 0.
    /// The detail is `"timing"`, or for the byte-cap guards (`docs/cap.md`) `"timing: window
    /// over 301 frames"` and `"timing: pts not increasing"`, for a decoded picture out of
    /// presentation order (equal times in decode order) `"timing: output order"`; isobmff's own
    /// `"timing..."` details pass through.
    Timing(&'static str),
    /// No video track, or a video track with no samples.
    VideoTrackCount,
    /// An AV1 copy frame breaks the level's bitrate cap at every quality the encoder tries
    /// (`q - 15r` for gate retry `r`, then 15 and 30 below it), or the frame it kept breaks the
    /// compressed-size bound or the 1 s window (`docs/cap.md`).
    RateCap,
    /// An SEI message the copy does not carry (`docs/pipeline.md`), a time code in an H.264
    /// picture timing message among them.
    Sei,
    /// No VUI, colour codes outside the allowed sets, codes that change between pictures, a
    /// source `colr` that differs from the VUI, or an MDCV or CLL SEI message that differs from
    /// the entry's `mdcv` or `clli`.
    Colour,
    /// Not 4:2:0, a luma or chroma depth other than 8 and 10, or none of Main, Main 10, Main Intra
    /// and Main 10 Intra (H.265 A.3.2, A.3.3, A.3.5 Table A.2). For H.264, a profile other than
    /// Baseline, Main, Extended and High (High 10, 4:2:2 and 4:4:4 among them).
    ChromaOrDepth,
    /// The copy needs an AV1 level above 4.1.
    LevelLimit,
    /// A short side outside `16..=2160`.
    Size,
    /// A container feature the copy does not carry.
    Container,
    /// A box whose meaning depends on its file position (`emsg`, `prft`).
    PositionalBox,
    /// More than 16 MiB of raw metadata boxes.
    MetadataSize,
    /// A sample entry child outside the allow-list, an entry size other than the SPS size, or
    /// `hvcC` bytes 1..13 (profile space, tier, `general_profile_idc`, compatibility flags,
    /// constraint flags, `general_level_idc`) other than the SPS's; a timed metadata or time code
    /// track with other than one sample entry.
    SampleEntryBox,
    /// A `clap`, `tapt` or aperture that cannot be scaled.
    ApertureBox,
    /// A track other than one video track and audio, timed metadata (`meta` with a `mebx`
    /// entry) and time code (`tmcd` with a `tmcd` entry) tracks.
    TrackType,
    /// An audio sample entry the copy does not carry, with the reason: `"sample entry"` (not
    /// `mp4a` or `apac`), `"sample entries"` (not one), `"wave"` (a `wave` in a version 0 entry), `"chan"`
    /// (a `chan` whose channel order differs from the `esds` channel configuration),
    /// `"mp4a ..."` (a QuickTime entry that cannot be written as version 0, or a short entry),
    /// `"apac version"` (sound description version 2 or higher), `"apac stsd version"` (an
    /// `apac` entry in an `stsd` of a version other than 0) or
    /// `"esds"` (no `esds` that reads to the audio object type; `docs/pipeline.md`, Probe).
    AudioCodec(&'static str),
    /// A sample table box the copy does not carry (`sdtp`, `padb`, `saiz` and the like).
    SampleTable,
    /// An edit list shape the copy does not carry.
    EditList,
    /// An edit with a rate other than 1.
    EditListRate,
    /// A Dolby Vision form the copy does not read: a `dvh1`/`dvhe` entry, an `hev1` entry with a
    /// configuration record, a NAL unit of type 62 or 63 in a source without one, or a Dolby
    /// Vision T.35 SEI message.
    DolbyVision,
    /// A Dolby Vision source outside profile 8.4: a configuration record (`dvcC`/`dvvC`) that is
    /// not a 32-byte box that parses and validates, is in the box its profile does not go in, or
    /// is not profile 8, compatibility id 4, RPU and base layer only, `dv_md_compression` 0 and
    /// no feature flag; two records; a base layer other than 10-bit luma and chroma with
    /// primaries 9, matrix 9 and transfer 18; a NAL unit of type 63; an RPU of profile 5 or 7.
    DolbyVisionProfile,
    /// An RPU the copy cannot carry: none or two in a sample, a NAL header other than `7C 01`, an
    /// RPU that does not parse (CRC included), a `scene_refresh_flag` above 1, a
    /// `bl_video_full_range_flag` other than the VUI's, more than one mapping partition, or a
    /// scene cut that must move to a kept frame without DM data.
    DolbyVisionRpu,
    /// An RPU that reuses the previous RPU (`use_prev_vdr_rpu_flag`).
    DolbyVisionRpuRef,
    /// An RPU too large for AV1: a NAL unit of type 62 over 64 KiB, or an RPU body (without
    /// `0x19` and its trailing zero bytes) outside 6..=512 bytes before or after the rewrite.
    DolbyVisionRpuSize,
    /// A video codec, profile or coding tool the decoder does not handle.
    Codec,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(code) => write!(f, "vidcopy: unsupported: {code:?}"),
            Self::Invalid(why) => write!(f, "vidcopy: invalid argument: {why}"),
            Self::LimitExceeded => f.write_str("vidcopy: limit exceeded"),
            Self::Cancelled => f.write_str("vidcopy: cancelled"),
            Self::Io(kind) => write!(f, "vidcopy: i/o error: {kind}"),
            Self::Malformed(what) => write!(f, "vidcopy: malformed: {what}"),
            Self::KeepOriginal(k) => write!(
                f,
                "vidcopy: keep original: {:?}: {} of {} bytes",
                k.stage, k.copy_bytes, k.source_bytes
            ),
        }
    }
}

/// The 20% rule: `Err(KeepOriginal)` when the copy saves less than 20% of the source's bytes,
/// that is when `5 * copy_bytes > 4 * source_bytes`; a copy at exactly 80% passes. `copy_bytes`
/// is the bytes of one copy: each copy is checked on its own. Pure and allocation free, so it
/// takes no [`Limits`](crate::Limits), like `timing::end` and `scale::size`.
///
/// # Errors
///
/// [`Error::KeepOriginal`] with [`KeepStage::Measured`].
pub fn keep_check(source_bytes: u64, copy_bytes: u64) -> Result<(), Error> {
    let (c, s) = (u128::from(copy_bytes), u128::from(source_bytes));
    if c.saturating_mul(5) > s.saturating_mul(4) {
        return Err(Error::KeepOriginal(Keep {
            stage: KeepStage::Measured,
            source_bytes,
            copy_bytes,
            pre: None,
        }));
    }
    Ok(())
}

impl std::error::Error for Error {}

const fn unsupported(code: Unsupported) -> Error {
    Error::Unsupported(code)
}

impl From<isobmff::Error> for Error {
    /// `Unsupported` by its detail (an `EditListRate` source is caught from the edits before
    /// isobmff sees it); the other non-movie errors are `Container`.
    fn from(e: isobmff::Error) -> Self {
        use isobmff::Error as E;
        match e {
            E::Unsupported(what) => match what {
                "edit list" => unsupported(Unsupported::EditList),
                "tapt" => unsupported(Unsupported::ApertureBox),
                "track entries" => unsupported(Unsupported::SampleEntryBox),
                "track entry" => unsupported(Unsupported::TrackType),
                "sample entry" | "sample entries" | "wave" | "chan" => {
                    unsupported(Unsupported::AudioCodec(what))
                }
                _ if what.starts_with("mp4a ") || what.starts_with("apac ") => {
                    unsupported(Unsupported::AudioCodec(what))
                }
                "sdtp"
                | "padb"
                | "stdp"
                | "subs"
                | "stps"
                | "stsh"
                | "saiz"
                | "saio"
                | "fragment sample groups"
                | "group index" => unsupported(Unsupported::SampleTable),
                _ if what.starts_with("timing") => unsupported(Unsupported::Timing(what)),
                _ => unsupported(Unsupported::Container),
            },
            E::UnknownFormat | E::NoMeta | E::NoMoov | E::NoSuchItem(_) => {
                unsupported(Unsupported::Container)
            }
            E::LimitExceeded(_) | E::OutOfMemory => Self::LimitExceeded,
            E::Truncated => Self::Malformed("truncated"),
            E::Malformed(what) => Self::Malformed(what),
            E::Cancelled => Self::Cancelled,
            E::Io(kind) => Self::Io(kind),
        }
    }
}

impl From<hevc::Error> for Error {
    fn from(e: hevc::Error) -> Self {
        use hevc::Error as E;
        match e {
            E::Unsupported("chroma format" | "chroma_format_idc 2 or 3") => {
                unsupported(Unsupported::ChromaOrDepth)
            }
            E::Unsupported(what) if what.starts_with("bit depth") => {
                unsupported(Unsupported::ChromaOrDepth)
            }
            E::Unsupported(_) => unsupported(Unsupported::Codec),
            E::WidthLimit
            | E::HeightLimit
            | E::PixelLimit
            | E::PictureLimit
            | E::AllocLimit
            | E::OutOfMemory => Self::LimitExceeded,
            E::Cancelled => Self::Cancelled,
            E::InvalidData(what) => Self::Malformed(what),
            E::InterSlice => Self::Malformed("inter slice"),
            E::NoPicture => Self::Malformed("no picture"),
            // The copy would lose the messages after the fault.
            E::MalformedSei => unsupported(Unsupported::Sei),
            // `hevc::Error` is non-exhaustive.
            _ => Self::Malformed("hevc"),
        }
    }
}

impl From<h264::Error> for Error {
    fn from(e: h264::Error) -> Self {
        use h264::Error as E;
        match e {
            // High 10, 4:2:2 and 4:4:4 are profiles of their own, so h264-rs refuses them by
            // profile.
            E::Unsupported("profile_idc" | "chroma_format_idc" | "bit depth") => {
                unsupported(Unsupported::ChromaOrDepth)
            }
            // A time code in a picture timing SEI message, which the copy does not carry, and
            // an SEI fault, after which the copy would lose the messages.
            E::Unsupported("pic_timing clock timestamp") | E::MalformedSei => {
                unsupported(Unsupported::Sei)
            }
            E::Unsupported(_) => unsupported(Unsupported::Codec),
            E::WidthLimit
            | E::HeightLimit
            | E::PixelLimit
            | E::PictureLimit
            | E::AllocLimit
            | E::OutOfMemory => Self::LimitExceeded,
            E::Cancelled => Self::Cancelled,
            E::InvalidData(what) => Self::Malformed(what),
            E::NoPicture => Self::Malformed("no picture"),
            // `h264::Error` is non-exhaustive.
            _ => Self::Malformed("h264"),
        }
    }
}

impl From<av1::Error> for Error {
    /// vidcopy only encodes, so every error other than a level, a limit, the rate cap or the
    /// cancel flag is a bug: `Malformed`.
    fn from(e: av1::Error) -> Self {
        use av1::Error as E;
        match e {
            E::LevelLimit => unsupported(Unsupported::LevelLimit),
            E::AllocLimit | E::OutOfMemory | E::WidthLimit | E::HeightLimit | E::PixelLimit => {
                Self::LimitExceeded
            }
            E::Cancelled => Self::Cancelled,
            // The source's SEI: more than av1 takes for one frame.
            E::MetadataLimit => unsupported(Unsupported::Sei),
            E::InvalidInput(what)
            | E::Invalid(what)
            | E::Unsupported(what)
            | E::Container(what) => Self::Malformed(what),
            E::Truncated => Self::Malformed("truncated"),
            E::InterFrame => Self::Malformed("inter frame"),
            E::RateCap => unsupported(Unsupported::RateCap),
        }
    }
}

impl From<yuvscale::Error> for Error {
    fn from(e: yuvscale::Error) -> Self {
        use yuvscale::Error as E;
        match e {
            E::Invalid(what) => Self::Malformed(what),
            E::Upscale => Self::Malformed("upscale"),
            E::PixelLimit { .. } | E::AllocLimit { .. } | E::OutOfMemory => Self::LimitExceeded,
            E::Cancelled => Self::Cancelled,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;

    fn code(c: Unsupported) -> Error {
        Error::Unsupported(c)
    }

    fn keep(source_bytes: u64, copy_bytes: u64) -> Result<(), Error> {
        Err(Error::KeepOriginal(Keep {
            stage: KeepStage::Measured,
            source_bytes,
            copy_bytes,
            pre: None,
        }))
    }

    #[test]
    fn keep_check_boundaries() {
        // Exactly 80% passes; one byte more keeps the original.
        assert_eq!(keep_check(100, 80), Ok(()));
        assert_eq!(keep_check(100, 81), keep(100, 81));
        assert_eq!(keep_check(1_000_000, 800_000), Ok(()));
        assert_eq!(keep_check(1_000_000, 800_001), keep(1_000_000, 800_001));
        // 80% of 101 is 80.8: 80 passes, 81 keeps.
        assert_eq!(keep_check(101, 80), Ok(()));
        assert_eq!(keep_check(101, 81), keep(101, 81));
        // No source bytes: only an empty copy passes.
        assert_eq!(keep_check(0, 0), Ok(()));
        assert_eq!(keep_check(0, 1), keep(0, 1));
        // No overflow at the top of `u64`.
        assert_eq!(keep_check(u64::MAX, u64::MAX), keep(u64::MAX, u64::MAX));
        assert_eq!(keep_check(u64::MAX, 0), Ok(()));
        assert_eq!(keep_check(0, u64::MAX), keep(0, u64::MAX));
        let eighty = u64::MAX / 5 * 4;
        assert_eq!(keep_check(u64::MAX / 5 * 5, eighty), Ok(()));
        assert_eq!(
            keep_check(u64::MAX / 5 * 5, eighty + 1),
            keep(u64::MAX / 5 * 5, eighty + 1)
        );
    }

    #[test]
    fn keep_original_display() {
        assert_eq!(
            keep(100, 81).unwrap_err().to_string(),
            "vidcopy: keep original: Measured: 81 of 100 bytes"
        );
    }

    #[test]
    fn isobmff_mapping() {
        use isobmff::Error as E;
        let cases = [
            (E::Unsupported("edit list"), code(Unsupported::EditList)),
            (E::Unsupported("tapt"), code(Unsupported::ApertureBox)),
            (
                E::Unsupported("sample entry"),
                code(Unsupported::AudioCodec("sample entry")),
            ),
            (
                E::Unsupported("sample entries"),
                code(Unsupported::AudioCodec("sample entries")),
            ),
            (
                E::Unsupported("mp4a version"),
                code(Unsupported::AudioCodec("mp4a version")),
            ),
            (
                E::Unsupported("mp4a esds count"),
                code(Unsupported::AudioCodec("mp4a esds count")),
            ),
            (
                E::Unsupported("wave"),
                code(Unsupported::AudioCodec("wave")),
            ),
            (
                E::Unsupported("chan"),
                code(Unsupported::AudioCodec("chan")),
            ),
            (E::Unsupported("sdtp"), code(Unsupported::SampleTable)),
            (E::Unsupported("saio"), code(Unsupported::SampleTable)),
            (
                E::Unsupported("fragment sample groups"),
                code(Unsupported::SampleTable),
            ),
            (
                E::Unsupported("timing"),
                code(Unsupported::Timing("timing")),
            ),
            (
                E::Unsupported("timing: empty edit with media_time"),
                code(Unsupported::Timing("timing: empty edit with media_time")),
            ),
            (E::Unsupported("cmov"), code(Unsupported::Container)),
            (E::Unsupported("track box"), code(Unsupported::Container)),
            (E::Unsupported("handler"), code(Unsupported::Container)),
            (E::Unsupported("tref"), code(Unsupported::Container)),
            (E::Unsupported("tref id"), code(Unsupported::Container)),
            (
                E::Unsupported("track entries"),
                code(Unsupported::SampleEntryBox),
            ),
            (E::Unsupported("track entry"), code(Unsupported::TrackType)),
            (E::NoMoov, code(Unsupported::Container)),
            (
                E::LimitExceeded(isobmff::Limit::Alloc),
                Error::LimitExceeded,
            ),
            (E::OutOfMemory, Error::LimitExceeded),
            (E::Truncated, Error::Malformed("truncated")),
            (E::Malformed("stts"), Error::Malformed("stts")),
            (E::Cancelled, Error::Cancelled),
            (
                E::Io(ErrorKind::PermissionDenied),
                Error::Io(ErrorKind::PermissionDenied),
            ),
        ];
        for (from, to) in cases {
            assert_eq!(Error::from(from.clone()), to, "{from:?}");
        }
        // Every sample table isobmff's `CopiedTrack::read` refuses in an audio track (its `stbl`
        // or a `traf`), and a `traf` `sgpd` or `sbgp`.
        for what in [
            "sdtp",
            "padb",
            "stdp",
            "subs",
            "stps",
            "stsh",
            "saiz",
            "saio",
            "fragment sample groups",
            "group index",
        ] {
            assert_eq!(
                Error::from(E::Unsupported(what)),
                code(Unsupported::SampleTable),
                "{what}"
            );
        }
    }

    #[test]
    fn hevc_mapping() {
        use hevc::Error as E;
        let cases = [
            (
                E::Unsupported("chroma format"),
                code(Unsupported::ChromaOrDepth),
            ),
            (
                E::Unsupported("chroma_format_idc 2 or 3"),
                code(Unsupported::ChromaOrDepth),
            ),
            (
                E::Unsupported("bit depth over 12"),
                code(Unsupported::ChromaOrDepth),
            ),
            (
                E::Unsupported("sps range extension tool"),
                code(Unsupported::Codec),
            ),
            (
                E::Unsupported("chroma_qp_offset_list"),
                code(Unsupported::Codec),
            ),
            (E::AllocLimit, Error::LimitExceeded),
            (E::PictureLimit, Error::LimitExceeded),
            (E::OutOfMemory, Error::LimitExceeded),
            (E::Cancelled, Error::Cancelled),
            (E::InvalidData("slice"), Error::Malformed("slice")),
            (E::InterSlice, Error::Malformed("inter slice")),
            (E::MalformedSei, code(Unsupported::Sei)),
        ];
        for (from, to) in cases {
            assert_eq!(Error::from(from.clone()), to, "{from:?}");
        }
    }

    #[test]
    fn h264_mapping() {
        use h264::Error as E;
        let chroma = code(Unsupported::ChromaOrDepth);
        let cases = [
            (E::Unsupported("profile_idc"), chroma),
            (E::Unsupported("chroma_format_idc"), chroma),
            (E::Unsupported("bit depth"), chroma),
            (E::Unsupported("interlace"), code(Unsupported::Codec)),
            (E::Unsupported("FMO"), code(Unsupported::Codec)),
            (
                E::Unsupported("pic_timing clock timestamp"),
                code(Unsupported::Sei),
            ),
            (E::MalformedSei, code(Unsupported::Sei)),
            (E::AllocLimit, Error::LimitExceeded),
            (E::PictureLimit, Error::LimitExceeded),
            (E::OutOfMemory, Error::LimitExceeded),
            (E::Cancelled, Error::Cancelled),
            (E::InvalidData("slice"), Error::Malformed("slice")),
            (E::NoPicture, Error::Malformed("no picture")),
        ];
        for (from, to) in cases {
            assert_eq!(Error::from(from.clone()), to, "{from:?}");
        }
    }

    #[test]
    fn av1_mapping() {
        use av1::Error as E;
        let cases = [
            (E::LevelLimit, code(Unsupported::LevelLimit)),
            (E::AllocLimit, Error::LimitExceeded),
            (E::PixelLimit, Error::LimitExceeded),
            (E::Cancelled, Error::Cancelled),
            (E::InvalidInput("plane"), Error::Malformed("plane")),
            (E::MetadataLimit, code(Unsupported::Sei)),
            (E::RateCap, code(Unsupported::RateCap)),
        ];
        for (from, to) in cases {
            assert_eq!(Error::from(from), to, "{from:?}");
        }
    }

    #[test]
    fn yuvscale_mapping() {
        use yuvscale::Error as E;
        let cases = [
            (E::Invalid("stride"), Error::Malformed("stride")),
            (E::Upscale, Error::Malformed("upscale")),
            (E::AllocLimit { got: 2, max: 1 }, Error::LimitExceeded),
            (E::PixelLimit { got: 2, max: 1 }, Error::LimitExceeded),
            (E::Cancelled, Error::Cancelled),
        ];
        for (from, to) in cases {
            assert_eq!(Error::from(from), to, "{from:?}");
        }
    }
}
