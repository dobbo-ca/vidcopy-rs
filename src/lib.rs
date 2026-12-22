//! Viewer copies of phone videos. This version has the rules that need only timestamps and sizes,
//! and the AV1 pipeline (`docs/pipeline.md`):
//!
//! - [`encode_av1`]: the AV1 copy of an HEVC video (demux, decode, keep or drop, scale, encode,
//!   mux; the AAC audio, timed metadata and time code tracks and the raw metadata boxes copied).
//! - [`rate`]: the frame-rate class, the target rate and the kept frames (`docs/rate.md`).
//! - [`timing`]: the end of the source, where the copy's last frame ends.
//! - [`scale`]: the copy's luma size and its chroma siting.
//! - [`cap`]: the byte check of the AV1 copy (`docs/cap.md`) and the AV1 level table.
//! - [`sei`]: HEVC SEI messages to AV1 metadata OBUs.
//! - [`Params`], [`Limits`], [`Head`], [`Copied`]: the types of the pipeline call; [`keep_check`],
//!   [`Keep`], [`KeepStage`] and [`Pre`]: the 20% saving rule and the pre-check inputs.
//!
//! Everything is exact integer arithmetic; no floats appear in rate or timing code.
#![deny(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects,
        clippy::todo,
        clippy::unimplemented
    )
)]

pub mod cap;
mod dolby;
mod error;
mod pipeline;
pub mod rate;
pub mod scale;
pub mod sei;
pub mod timing;

pub use error::{Error, Keep, KeepStage, Pre, Unsupported, keep_check};
pub use pipeline::encode_av1;

// The copy without the keep check, for the fixture tests that read a copy the check would
// refuse, the copy with a given rate cap, for the RateCap test, and the copy at a given speed
// with a given rate cap or none, for data runs, and the copy at a given frame hierarchy depth,
// for the depth 1 tests. Not part of the API.
#[cfg(feature = "fixtures")]
#[doc(hidden)]
pub use pipeline::{encode_av1_capped, encode_av1_depth, encode_av1_unchecked, encode_av1_with};

/// What the copy is. Only the fields the AV1 copy reads; there is no full-quality option yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Params {
    /// The largest short side of the copy (`16..=1080`); `None` keeps the source size.
    pub short_side_cap: Option<u32>,
    /// Keep every frame instead of at most 30 per second.
    pub full_frame_rate: bool,
    /// The AV1 quality (`0..=100`); the encoder's rate cap may lower a frame's by 15 or 30
    /// (`docs/cap.md`).
    pub q: u8,
    /// The gate retry number (`0..=2`): the copy is encoded at `q - 15r`.
    pub r: u32,
}

impl Default for Params {
    /// Short side at most 1080, at most 30 frames per second, quality 75 (from 2026-12-19; 85
    /// before), first try.
    fn default() -> Self {
        Self {
            short_side_cap: Some(1080),
            full_frame_rate: false,
            q: 75,
            r: 0,
        }
    }
}

/// The resource limits of one copy. Every crate of the pipeline gets its share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Bytes of working memory, all stages together.
    pub max_alloc: usize,
    /// Worker threads, all stages together.
    pub max_threads: usize,
    /// Fragments of the copy.
    pub max_fragments: usize,
}

impl Default for Limits {
    /// 1 GiB, the available parallelism (1 when unknown), 43,200 fragments (24 hours at 2 s).
    fn default() -> Self {
        Self {
            max_alloc: 1 << 30,
            max_threads: std::thread::available_parallelism().map_or(1, usize::from),
            max_fragments: 43_200,
        }
    }
}

/// The head of a copy (`ftyp`, `moov`, `sidx`): the stored copy is the head followed by
/// the body the pipeline wrote.
pub type Head = Vec<u8>;

/// A finished copy: its head, and its size in bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Copied {
    /// The head; the stored copy is the head followed by the body the call wrote.
    pub head: Head,
    /// Every byte of the copy: the head and the body. A caller passes it to [`keep_check`] for
    /// another copy it makes of the same source; each copy is checked on its own.
    pub bytes: u64,
    /// The pre-check inputs of this copy, kept or not (`docs/pipeline.md`, Pre-check).
    pub pre: Pre,
}

/// Checked `i128` arithmetic for the timestamp rules. Every product in them fits `i128` for
/// timestamps within `i64` and a `u32` timescale (`docs/rate.md`, Arithmetic), so these never fail
/// on valid input; if one did, the timestamps were the cause, so the error is `Timing`.
mod arith {
    use crate::{Error, Unsupported};

    const TIMING: Error = Error::Unsupported(Unsupported::Timing("timing"));

    pub(crate) fn add(a: i128, b: i128) -> Result<i128, Error> {
        a.checked_add(b).ok_or(TIMING)
    }

    pub(crate) fn sub(a: i128, b: i128) -> Result<i128, Error> {
        a.checked_sub(b).ok_or(TIMING)
    }

    pub(crate) fn mul(a: i128, b: i128) -> Result<i128, Error> {
        a.checked_mul(b).ok_or(TIMING)
    }

    /// `floor(a / b)` for `b > 0`.
    pub(crate) fn floor_div(a: i128, b: i128) -> Result<i128, Error> {
        a.checked_div_euclid(b).ok_or(TIMING)
    }

    pub(crate) fn abs(a: i128) -> Result<i128, Error> {
        a.checked_abs().ok_or(TIMING)
    }
}
