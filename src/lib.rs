//! Viewer copies of phone videos. This version has the rules that need only timestamps and sizes:
//!
//! - [`rate`]: the frame-rate class, the target rate and the kept frames (`docs/rate.md`).
//! - [`timing`]: the end of the source, where the copy's last frame ends.
//! - [`scale`]: the copy's luma size and its chroma siting.
//! - [`cap`]: the byte cap of the all-intra AV1 copy (`docs/cap.md`).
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
mod error;
pub mod rate;
pub mod scale;
pub mod timing;

pub use error::{Error, Unsupported};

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
