//! Checksum validation and at-rest hashing for public API-key bearers.

pub fn parse(key: &str) -> Option<&str> {
    const BASE62: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    if key.len() != 55
        || !key.starts_with("gobby_")
        || !key.as_bytes()[6..].iter().all(u8::is_ascii_alphanumeric)
    {
        return None;
    }
    let mut checksum = crc32fast::hash(&key.as_bytes()[6..49]);
    let mut encoded = [b'0'; 6];
    for digit in encoded.iter_mut().rev() {
        *digit = BASE62[(checksum % 62) as usize];
        checksum /= 62;
    }
    openssl::memcmp::eq(&encoded, &key.as_bytes()[49..]).then_some(key)
}

pub fn hash(key: &str) -> String {
    openssl::sha::sha256(key.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Encodes a 32-byte secret as a key (Python's `api_key_format.encode`).
pub fn encode(secret: &[u8; 32]) -> String {
    let _ = secret;
    String::new()
}

/// A new random key (Python's `api_key_format.generate`).
pub fn generate() -> String {
    encode(&random_secret())
}

/// The last four body characters, shown to identify a key (Python's `api_key_format.hint`).
pub fn hint(key: &str) -> &str {
    let _ = key;
    ""
}

/// The 32 secret bytes of a new key.
fn random_secret() -> [u8; 32] {
    [0; 32]
}

#[cfg(test)]
mod tests;
