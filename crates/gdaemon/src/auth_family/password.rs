//! Argon2id password verification over the canonical encoded hash, as Python's
//! `verify_password_hash` does it. The daemon writes no password, so it hashes none.

/// The digest length every canonical hash carries.
pub const DIGEST_LEN: usize = 32;

/// A valid canonical hash that matches no password. Login verifies an unknown user or a
/// malformed email against it, so those attempts cost a full Argon2id run.
pub const DUMMY_PASSWORD_HASH: &str = "";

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
        unimplemented!(
            "Argon2idKdf::derive over a {}-byte password and a {}-byte salt",
            password.len(),
            salt.len()
        )
    }
}

/// Whether `password` matches `stored_hash`, which must be the canonical Argon2id
/// encoding. A malformed hash never matches and runs no Argon2id.
pub fn verify_password_hash(password: &str, stored_hash: &str) -> bool {
    verify_password_hash_with(&Argon2idKdf, password, stored_hash)
}

/// `verify_password_hash` over a given derivation.
pub fn verify_password_hash_with(
    kdf: &impl PasswordKdf,
    password: &str,
    stored_hash: &str,
) -> bool {
    let _ = kdf;
    unimplemented!(
        "verify_password_hash over a {}-byte password and {stored_hash:?}",
        password.len()
    )
}
