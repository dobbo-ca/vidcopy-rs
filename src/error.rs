use std::fmt;

/// Every way a call fails. Errors carry codes only, never file data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The source uses something this crate does not copy. The original is kept.
    Unsupported(Unsupported),
    /// A bad argument: a short side below 2, a short-side cap outside `16..=1080`, a chroma siting
    /// outside H.273's `0..=5`, or a target size above the source's.
    Invalid(&'static str),
}

/// The unsupported-source codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unsupported {
    /// The video timestamps cannot be copied: a timescale of 0, a presentation time outside
    /// `i64`, presentation order more than 16 frames deeper than decode order, an end of the
    /// source before the last presentation time, or no edit list and an end at or before 0.
    /// The detail is `"timing"`, or for the byte-cap guards (`docs/cap.md`) `"timing: window
    /// over 301 frames"` and `"timing: pts not increasing"`.
    Timing(&'static str),
    /// No video track, or a video track with no samples.
    VideoTrackCount,
    /// An AV1 copy frame fits neither the level's bitrate cap nor its compressed-size bound at
    /// any step of the quality ladder (`docs/cap.md`).
    RateCap,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(code) => write!(f, "vidcopy: unsupported: {code:?}"),
            Self::Invalid(why) => write!(f, "vidcopy: invalid argument: {why}"),
        }
    }
}

impl std::error::Error for Error {}
