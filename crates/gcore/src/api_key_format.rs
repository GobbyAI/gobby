//! The API-key format, mirroring Python's `gobby.utils.api_key_format`: a key is `gobby_`, then
//! 43 base62 characters encoding 32 secret bytes (big-endian, zero-padded), then 6 base62
//! characters of the zero-padded CRC32 of that body. Keys are stored only as their SHA-256 hex.

const BASE62: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const PREFIX: &str = "gobby_";
const BODY_LEN: usize = 43;
const KEY_LEN: usize = PREFIX.len() + BODY_LEN + 6;

pub fn parse(key: &str) -> Option<&str> {
    if key.len() != KEY_LEN
        || !key.starts_with(PREFIX)
        || !key.as_bytes()[PREFIX.len()..]
            .iter()
            .all(u8::is_ascii_alphanumeric)
    {
        return None;
    }
    let body_end = PREFIX.len() + BODY_LEN;
    let encoded = checksum(&key.as_bytes()[PREFIX.len()..body_end]);
    openssl::memcmp::eq(&encoded, &key.as_bytes()[body_end..]).then_some(key)
}

pub fn hash(key: &str) -> String {
    openssl::sha::sha256(key.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Encodes a 32-byte secret as a key (Python's `api_key_format.encode`).
pub fn encode(secret: &[u8; 32]) -> String {
    // Repeated long division of the big-endian value by 62; 62^43 exceeds 2^256, so the 43
    // digits hold every secret.
    let mut value = *secret;
    let mut body = [b'0'; BODY_LEN];
    for digit in body.iter_mut().rev() {
        let mut remainder = 0_u32;
        for byte in &mut value {
            let current = (remainder << 8) | u32::from(*byte);
            *byte = (current / 62) as u8;
            remainder = current % 62;
        }
        *digit = BASE62[remainder as usize];
    }
    let mut key = String::with_capacity(KEY_LEN);
    key.push_str(PREFIX);
    key.extend(
        body.iter()
            .chain(checksum(&body).iter())
            .map(|&b| char::from(b)),
    );
    key
}

/// A new random key (Python's `api_key_format.generate`).
pub fn generate() -> String {
    encode(&random_secret())
}

/// The last four body characters, shown to identify a key (Python's `api_key_format.hint`).
pub fn hint(key: &str) -> &str {
    let end = key.len().min(PREFIX.len() + BODY_LEN);
    let start = end.min(PREFIX.len() + BODY_LEN - 4);
    key.get(start..end).unwrap_or("")
}

/// The six base62 digits of the CRC32 of a key body, zero-padded.
fn checksum(body: &[u8]) -> [u8; 6] {
    let mut value = crc32fast::hash(body);
    let mut encoded = [b'0'; 6];
    for digit in encoded.iter_mut().rev() {
        *digit = BASE62[(value % 62) as usize];
        value /= 62;
    }
    encoded
}

/// The 32 secret bytes of a new key, from OpenSSL's CSPRNG (Python's `secrets.token_bytes`).
fn random_secret() -> [u8; 32] {
    let mut secret = [0_u8; 32];
    if let Err(error) = openssl::rand::rand_bytes(&mut secret) {
        // Python's secrets module has no failure path either; a key from unseeded bytes must
        // never be minted.
        panic!("the system random source failed: {error}");
    }
    secret
}

#[cfg(test)]
mod tests;
