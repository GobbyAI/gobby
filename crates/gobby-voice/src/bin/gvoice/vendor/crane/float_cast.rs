// SPDX-License-Identifier: MIT
//! Saturating conversion for sizes derived from float math.

/// Converts `value` to `usize`, saturating at `0` and `usize::MAX`.
///
/// NaN converts to `0`. The fractional part is truncated, so round first
/// with `floor`/`ceil`/`round` where a specific rounding is wanted.
#[must_use]
#[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
pub fn f64_to_usize(value: f64) -> usize {
    // `as` from float saturates (Rust reference, numeric cast semantics).
    value as usize
}
