//! The one OS-random secret token both the break-glass credential and the generation hold use.

use base64::Engine as _;
use rand::RngCore as _;

/// The OS-random bytes one token encodes.
const RANDOM_BYTES: usize = 32;

/// 43 characters: base64url without padding of 32 OS-random bytes (Python's `token_urlsafe(32)`).
pub(crate) fn token_urlsafe() -> String {
    let mut bytes = [0_u8; RANDOM_BYTES];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}
