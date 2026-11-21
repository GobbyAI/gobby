use std::collections::HashSet;

use super::{encode, generate, hash, hint, parse, random_secret};

const BASE62: &str = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// One shared vector of tests/utils/test_api_key_format.py:11-39.
struct Vector {
    secret: [u8; 32],
    encoded: &'static str,
    digest: &'static str,
    hint: &'static str,
}

/// The shared vectors: the secret, its key, the key's SHA-256 hex and its hint.
fn vectors() -> [Vector; 3] {
    let mut counting = [0_u8; 32];
    for (index, byte) in counting.iter_mut().enumerate() {
        *byte = index as u8;
    }
    [
        Vector {
            secret: [0x00; 32],
            encoded: "gobby_00000000000000000000000000000000000000000002CZclj",
            digest: "a9f63698d531f354cfaa4434bab6790e56968528916f7a1be277d0d8d300b707",
            hint: "0000",
        },
        Vector {
            secret: [0xff; 32],
            encoded: "gobby_yhjskwdA6OZ1AL1YmHWZWm8LLG7HjnuCA2j5rOw8Xp13sRzl1",
            digest: "52387dbd37befc4de42e256ed58cc5ac1f678918547901b6a22f79c18b92ea65",
            hint: "8Xp1",
        },
        Vector {
            secret: counting,
            encoded: "gobby_003aUlTJC7tjlCTQj2uNU3MFagCXG9LRKRcwGkBIDlf1Yo7hP",
            digest: "5b285b61a8eb6a6c67f270bdf5cc6334bf9d0c63fe0fade7e744469d60f0c974",
            hint: "IDlf",
        },
    ]
}

/// The secret a parsed key's 43-character base62 body encodes, when it fits in 32 bytes.
fn decoded_secret(key: &str) -> Option<[u8; 32]> {
    let body = parse(key)?.get(6..49)?;
    let mut value = [0_u8; 33];
    for digit in body.chars() {
        let mut carry = BASE62.find(digit)? as u32;
        for byte in value.iter_mut().rev() {
            let next = u32::from(*byte) * 62 + carry;
            *byte = (next & 0xff) as u8;
            carry = next >> 8;
        }
        if carry != 0 {
            return None;
        }
    }
    let (overflow, secret) = value.split_first()?;
    (*overflow == 0).then(|| secret.try_into().ok()).flatten()
}

#[test]
fn matches_shared_vectors() {
    // The same vectors as tests/utils/test_api_key_format.py, so both parsers agree.
    let vectors = vectors();
    for vector in &vectors {
        assert_eq!(parse(vector.encoded), Some(vector.encoded));
        assert_eq!(hash(vector.encoded), vector.digest);
    }
    let key = vectors[2].encoded;
    let bad_checksum = format!("{}Q", &key[..key.len() - 1]);
    let bad_alphabet = format!("{}-{}", &key[..10], &key[11..]);
    for invalid in [
        bad_checksum,
        bad_alphabet,
        key[..key.len() - 1].to_owned(),
        format!("{key}0"),
        format!("gobbi_{}", &key[6..]),
        String::new(),
        "gobby_😀".to_owned(),
    ] {
        assert_eq!(parse(&invalid), None, "{invalid}");
    }
}

#[test]
fn encode_matches_the_shared_vectors() {
    for vector in vectors() {
        assert_eq!(
            encode(&vector.secret),
            vector.encoded,
            "the secret of {} encodes to its key",
            vector.encoded
        );
    }
}

#[test]
fn generate_parses_and_differs() {
    let mut seen = HashSet::new();
    for _ in 0..1_000 {
        let key = generate();
        assert_eq!(parse(&key), Some(key.as_str()), "a generated key parses");
        assert!(seen.insert(key), "no generated key repeats");
    }
}

#[test]
fn generate_draws_32_random_bytes() {
    let first = random_secret();
    let second = random_secret();

    assert_ne!(first, second, "two random secrets differ");
    for secret in [first, second] {
        assert_eq!(
            decoded_secret(&encode(&secret)),
            Some(secret),
            "an encoded secret decodes back through parse to its 32 bytes"
        );
    }
}

#[test]
fn hint_is_last_four_body_chars() {
    for vector in vectors() {
        assert_eq!(
            hint(vector.encoded),
            vector.hint,
            "the hint of {}",
            vector.encoded
        );
    }
}

#[test]
fn decoded_secret_reads_the_shared_vectors() {
    for vector in vectors() {
        assert_eq!(
            decoded_secret(vector.encoded),
            Some(vector.secret),
            "{}",
            vector.encoded
        );
    }
}
