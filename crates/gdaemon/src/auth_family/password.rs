//! Argon2id password hashing and verification in the canonical Python format.

use argon2::{Algorithm, Argon2, Block, Params, Version};
use base64::{Engine as _, engine::general_purpose::STANDARD_NO_PAD};
use rand::{RngCore as _, rngs::OsRng};

use crate::front_door::admission::browser::constant_time_eq;

/// The digest length every canonical hash carries.
pub const DIGEST_LEN: usize = 32;

/// A valid canonical hash that matches no password. Login verifies an unknown user or a
/// malformed email against it, so those attempts cost a full Argon2id run.
pub const DUMMY_PASSWORD_HASH: &str = "$argon2id$v=19$m=65536,t=3,p=4$Z29iYnktZHVtbXktc2FsdA$DrxHcX6/u8pE5u8V9MMmai5FtT2HpjRCeG1EG5zvw+U";

/// The four `$`-separated parts every canonical hash starts with: an empty part before
/// the leading `$`, the variant, the version and the cost parameters, in Python's order.
const CANONICAL_PREFIX: [&str; 4] = ["", "argon2id", "v=19", "m=65536,t=3,p=4"];

/// Argon2id memory cost in KiB, time cost and parallelism, as the prefix spells them.
const MEMORY_COST_KIB: u32 = 65_536;
const TIME_COST: u32 = 3;
const PARALLELISM: u32 = 4;

/// The shortest salt a canonical hash may carry, which is also Argon2's own minimum.
const MIN_SALT_LEN: usize = 8;

/// The key derivation behind verification: Argon2id, v=19, m=65536, t=3, p=4, with a
/// 32-byte output.
pub trait PasswordKdf {
    /// Derive the digest of `password` under `salt`. Called only for a hash whose format
    /// is canonical, so the salt is at least 8 bytes.
    fn derive(&self, password: &[u8], salt: &[u8]) -> [u8; DIGEST_LEN];
}

/// The production Argon2id derivation.
#[derive(Clone, Copy, Debug, Default)]
pub struct Argon2idKdf;

impl PasswordKdf for Argon2idKdf {
    fn derive(&self, password: &[u8], salt: &[u8]) -> [u8; DIGEST_LEN] {
        let params = Params::new(MEMORY_COST_KIB, TIME_COST, PARALLELISM, Some(DIGEST_LEN))
            .expect("the canonical Argon2id parameters are valid");
        let mut memory = vec![Block::default(); params.block_count()];
        let mut digest = [0u8; DIGEST_LEN];
        // The only inputs Argon2 refuses are a salt under 8 bytes, which the format check
        // excludes, and a password or salt over 4 GiB, which no request or row carries.
        // Python's `hash_secret_raw` raises on the same inputs, so this panics rather than
        // answer a digest that a stored value could match.
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
            .hash_password_into_with_memory(password, salt, &mut digest, &mut memory[..])
            .expect("Argon2id accepts a canonical salt and a bounded password");
        digest
    }
}

/// Hash an installed user's password with the same encoding used by web login.
pub fn hash_password(password: &str) -> anyhow::Result<String> {
    anyhow::ensure!(!password.is_empty(), "Password must not be blank");
    let mut salt = [0; 16];
    OsRng
        .try_fill_bytes(&mut salt)
        .map_err(|_| anyhow::anyhow!("Cannot generate a password salt"))?;
    let digest = Argon2idKdf.derive(password.as_bytes(), &salt);
    Ok(format!(
        "{}${}${}",
        CANONICAL_PREFIX.join("$"),
        STANDARD_NO_PAD.encode(salt),
        STANDARD_NO_PAD.encode(digest),
    ))
}

/// Whether `password` matches `stored_hash`, which must be the canonical Argon2id
/// encoding. A malformed hash never matches and runs no Argon2id.
pub fn verify_password_hash(password: &str, stored_hash: &str) -> bool {
    verify_password_hash_with(&Argon2idKdf, password, stored_hash)
}

/// `verify_password_hash` over a given derivation.
///
/// A malformed hash still runs the comparison, over two fixed unequal digests, and the
/// answer needs both a canonical format and a matching digest.
pub fn verify_password_hash_with(
    kdf: &impl PasswordKdf,
    password: &str,
    stored_hash: &str,
) -> bool {
    let mut expected = [0xFF; DIGEST_LEN];
    let mut derived = [0x00; DIGEST_LEN];
    let mut valid_format = false;
    if let Some((salt, candidate)) = canonical_components(stored_hash) {
        expected = candidate;
        derived = kdf.derive(password.as_bytes(), &salt);
        valid_format = true;
    }
    let password_matches = constant_time_eq(&derived, &expected);
    valid_format && password_matches
}

/// Whether `stored_hash` is the canonical encoding, the only one a password is derived for.
pub(super) fn is_canonical_hash(stored_hash: &str) -> bool {
    canonical_components(stored_hash).is_some()
}

/// The salt and digest of a canonical hash: exactly six `$` parts, the canonical prefix,
/// two components that decode as Python decodes them, a salt of at least 8 bytes and a
/// digest of exactly 32. The stored value is not trimmed.
fn canonical_components(stored_hash: &str) -> Option<(Vec<u8>, [u8; DIGEST_LEN])> {
    let parts: Vec<&str> = stored_hash.split('$').collect();
    if parts.len() != 6 || parts[..4] != CANONICAL_PREFIX {
        return None;
    }
    let salt = decode_component(parts[4])?;
    let digest = decode_component(parts[5])?;
    if salt.len() < MIN_SALT_LEN {
        return None;
    }
    let digest: [u8; DIGEST_LEN] = digest.try_into().ok()?;
    Some((salt, digest))
}

/// Python's `_decode_argon2_component`: pad the component to a multiple of four with `=`,
/// then decode it as `base64.b64decode(..., validate=True)` does.
fn decode_component(component: &str) -> Option<Vec<u8>> {
    let padding = (4 - component.len() % 4) % 4;
    let input: Vec<u8> = component
        .bytes()
        .chain(std::iter::repeat_n(b'=', padding))
        .collect();
    strict_base64_decode(&input)
}

/// CPython's `binascii.a2b_base64` in strict mode over the standard alphabet. Any byte
/// outside the alphabet, padding that leads a quad or the input, data after the padding
/// or in the middle of it, and a dangling final character are errors. The unused low bits
/// of the final character are ignored, as CPython ignores them.
fn strict_base64_decode(input: &[u8]) -> Option<Vec<u8>> {
    if input.first() == Some(&b'=') {
        return None;
    }
    let mut out = Vec::with_capacity(input.len() / 4 * 3);
    let mut quad_pos = 0u8;
    let mut carry = 0u8;
    let mut pads = 0u8;
    let mut padding_started = false;
    for (index, &byte) in input.iter().enumerate() {
        if byte == b'=' {
            padding_started = true;
            if quad_pos == 0 {
                return None;
            }
            if quad_pos >= 2 {
                pads += 1;
                if quad_pos + pads >= 4 {
                    return (index + 1 == input.len()).then_some(out);
                }
            }
            continue;
        }
        let value = sextet(byte)?;
        if padding_started {
            return None;
        }
        pads = 0;
        match quad_pos {
            0 => {
                carry = value;
                quad_pos = 1;
            }
            1 => {
                out.push((carry << 2) | (value >> 4));
                carry = value & 0x0f;
                quad_pos = 2;
            }
            2 => {
                out.push((carry << 4) | (value >> 2));
                carry = value & 0x03;
                quad_pos = 3;
            }
            _ => {
                out.push((carry << 6) | value);
                quad_pos = 0;
            }
        }
    }
    (quad_pos == 0).then_some(out)
}

/// The value of one standard-alphabet base64 character.
fn sextet(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}
