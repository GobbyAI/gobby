use std::cell::Cell;
use std::fs;
use std::path::PathBuf;

use argon2::{Algorithm, Argon2, Block, Params, Version};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use serde_json::json;

use crate::auth_family::password::{
    DIGEST_LEN, DUMMY_PASSWORD_HASH, PasswordKdf, verify_password_hash, verify_password_hash_with,
};

/// Minted by Python's `hash_password("python-minted-password", salt=b"gobby-py-salt-16")`
/// (`src/gobby/identity.py:74-86`), which emits unpadded standard base64.
const PYTHON_HASH: &str = "$argon2id$v=19$m=65536,t=3,p=4$Z29iYnktcHktc2FsdC0xNg$TmyNJi5L+Dwrgm17YnAmQcCyNaSvnM4YRiwicE50Nqg";
const PYTHON_PASSWORD: &str = "python-minted-password";

/// The synthetic password and fixed 16-byte salt behind the native golden.
const NATIVE_PASSWORD: &str = "native-minted-password";
const NATIVE_SALT: &[u8; 16] = b"gobby-rs-salt-16";

/// Argon2id with Python's parameters (`src/gobby/identity.py:10-15`), computed here with the
/// argon2 crate directly so the vectors do not depend on the code under test.
fn argon2id(password: &[u8], salt: &[u8]) -> [u8; DIGEST_LEN] {
    let params = Params::new(65_536, 3, 4, Some(DIGEST_LEN)).expect("Python's parameters");
    let mut memory = vec![Block::default(); params.block_count()];
    let mut out = [0u8; DIGEST_LEN];
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into_with_memory(password, salt, &mut out, &mut memory[..])
        .expect("argon2id over a canonical salt");
    out
}

fn canonical(salt: &[u8], digest: &[u8]) -> String {
    format!(
        "$argon2id$v=19$m=65536,t=3,p=4${}${}",
        STANDARD_NO_PAD.encode(salt),
        STANDARD_NO_PAD.encode(digest)
    )
}

/// Counts every derivation, so a test can tell whether a hash reached Argon2id.
#[derive(Default)]
struct CountingKdf {
    calls: Cell<usize>,
}

impl PasswordKdf for CountingKdf {
    fn derive(&self, password: &[u8], salt: &[u8]) -> [u8; DIGEST_LEN] {
        self.calls.set(self.calls.get() + 1);
        argon2id(password, salt)
    }
}

fn verify_counting(password: &str, stored_hash: &str) -> (bool, usize) {
    let kdf = CountingKdf::default();
    let verified = verify_password_hash_with(&kdf, password, stored_hash);
    (verified, kdf.calls.get())
}

/// `DUMMY_PASSWORD_HASH` (`src/gobby/identity.py:26-29`) is valid format, so it costs one
/// Argon2id run like a real user's hash (`src/gobby/servers/auth_service.py:744-745`), and
/// it matches no password.
#[test]
fn dummy_hash_verifies_nothing() {
    assert_eq!(
        DUMMY_PASSWORD_HASH,
        "$argon2id$v=19$m=65536,t=3,p=4$Z29iYnktZHVtbXktc2FsdA$DrxHcX6/u8pE5u8V9MMmai5FtT2HpjRCeG1EG5zvw+U",
        "Python's dummy hash, byte for byte"
    );
    for password in ["", "password", "gobby-dummy-salt", PYTHON_PASSWORD] {
        assert_eq!(
            verify_counting(password, DUMMY_PASSWORD_HASH),
            (false, 1),
            "the dummy hash matches nothing and still runs Argon2id once for {password:?}"
        );
    }
}

/// Python mints and verifies these (`src/gobby/identity.py:74-86`, `:94-123`); the password
/// is hashed as its UTF-8 bytes (`:111`).
#[test]
fn python_minted_hash_verifies() {
    assert!(
        verify_password_hash(PYTHON_PASSWORD, PYTHON_HASH),
        "the right password verifies"
    );
    assert!(
        !verify_password_hash("python-minted-passwore", PYTHON_HASH),
        "a one-character change does not"
    );
    assert!(
        !verify_password_hash("Python-minted-password", PYTHON_HASH),
        "the comparison is case-sensitive"
    );
    let utf8_hash = "$argon2id$v=19$m=65536,t=3,p=4$Z29iYnktdXRmOC1zYWx0IQ$lYlbSScjOldc/zhUpWpcxBYXlxs2lr/rEajSZdiBA8o";
    assert!(
        verify_password_hash("p\u{e4}ssw\u{f6}rd-\u{2603}", utf8_hash),
        "a non-ASCII password verifies over its UTF-8 bytes"
    );
}

/// `_decode_argon2_component` (`src/gobby/identity.py:89-91`) re-pads before decoding, so
/// padded and unpadded components both verify. CPython's decoder ignores the unused low
/// bits of the last character, so a non-canonical final character that decodes to the same
/// bytes verifies too (`verify_password_hash` answers True for it).
#[test]
fn padded_and_unpadded() {
    let padded = "$argon2id$v=19$m=65536,t=3,p=4$Z29iYnktcHktc2FsdC0xNg==$TmyNJi5L+Dwrgm17YnAmQcCyNaSvnM4YRiwicE50Nqg=";
    let non_canonical_bits = "$argon2id$v=19$m=65536,t=3,p=4$Z29iYnktcHktc2FsdC0xNh$TmyNJi5L+Dwrgm17YnAmQcCyNaSvnM4YRiwicE50Nqg";
    for (label, stored) in [
        ("unpadded", PYTHON_HASH),
        ("padded", padded),
        ("non-canonical trailing bits", non_canonical_bits),
    ] {
        assert_eq!(
            verify_counting(PYTHON_PASSWORD, stored),
            (true, 1),
            "{label} components verify"
        );
    }
}

/// `_decode_argon2_component` (`src/gobby/identity.py:89-91`) pads to a multiple of four and
/// then decodes strictly, so one `=` short of full padding still verifies, while a
/// dangling character, a padding-only quad, padding that leads or splits the data, inner
/// whitespace and a non-ASCII character are refused before Argon2id. Each expectation is
/// what Python's `verify_password_hash` answered for the same string.
#[test]
fn partial_padding_and_strict_decode() {
    let salt = "Z29iYnktcHktc2FsdC0xNg";
    let digest = "TmyNJi5L+Dwrgm17YnAmQcCyNaSvnM4YRiwicE50Nqg";
    let with = |salt: &str, digest: &str| format!("$argon2id$v=19$m=65536,t=3,p=4${salt}${digest}");
    for (label, stored) in [
        ("salt one `=` short", with(&format!("{salt}="), digest)),
        ("digest with one `=`", with(salt, &format!("{digest}="))),
    ] {
        assert_eq!(
            verify_counting(PYTHON_PASSWORD, &stored),
            (true, 1),
            "{label} verifies"
        );
    }
    for (label, stored) in [
        (
            "one character past a quad",
            with(&format!("{salt}AAA"), digest),
        ),
        (
            "a padding-only quad",
            with(&format!("{salt}======"), digest),
        ),
        ("three `=`", with(&format!("{salt}==="), digest)),
        ("leading `=`", with(&format!("={salt}"), digest)),
        (
            "`=` inside the data",
            with("Z29iYnktcHkt=c2FsdC0xNg", digest),
        ),
        ("an inner space", with("Z29iYnktcHkt c2FsdC0xNg", digest)),
        ("an inner newline", with("Z29iYnktcHkt\nc2FsdC0xNg", digest)),
        (
            "a non-ASCII character",
            with(&format!("{salt}\u{e9}"), digest),
        ),
    ] {
        assert_eq!(
            verify_counting(PYTHON_PASSWORD, &stored),
            (false, 0),
            "a salt with {label} is refused before Argon2id"
        );
    }
}

/// The salt must decode to at least 8 bytes and the digest to exactly 32
/// (`src/gobby/identity.py:108`); outside that, no Argon2id runs.
#[test]
fn short_salt_and_digest() {
    let eight_byte_salt =
        "$argon2id$v=19$m=65536,t=3,p=4$OGJ5dGVzISE$l3aEEpz9Tnfr76IOohrm2j1fUGC6cvgVOWTPCkI9FIY";
    assert_eq!(
        verify_counting("eight-byte-salt-password", eight_byte_salt),
        (true, 1),
        "an 8-byte salt is the shortest accepted"
    );
    let seven_byte_salt =
        "$argon2id$v=19$m=65536,t=3,p=4$N2J5dGVzIQ$TmyNJi5L+Dwrgm17YnAmQcCyNaSvnM4YRiwicE50Nqg";
    let digest_31 = "$argon2id$v=19$m=65536,t=3,p=4$Z29iYnktcHktc2FsdC0xNg$TmyNJi5L+Dwrgm17YnAmQcCyNaSvnM4YRiwicE50Ng";
    let digest_33 = "$argon2id$v=19$m=65536,t=3,p=4$Z29iYnktcHktc2FsdC0xNg$TmyNJi5L+Dwrgm17YnAmQcCyNaSvnM4YRiwicE50NqgA";
    for (label, stored) in [
        ("7-byte salt", seven_byte_salt),
        ("31-byte digest", digest_31),
        ("33-byte digest", digest_33),
    ] {
        assert_eq!(
            verify_counting(PYTHON_PASSWORD, stored),
            (false, 0),
            "a {label} is refused before Argon2id"
        );
    }
}

/// Verification does not strip the stored value (`src/gobby/identity.py:99`); only the
/// write-side `validate_password_hash` does (`:59`). Leading whitespace breaks the prefix
/// and trailing whitespace fails the strict base64 decode (`:91`).
#[test]
fn stripped_stored_value() {
    for (label, stored) in [
        ("leading space", format!(" {PYTHON_HASH}")),
        ("trailing newline", format!("{PYTHON_HASH}\n")),
        ("trailing space", format!("{PYTHON_HASH} ")),
    ] {
        assert_eq!(
            verify_counting(PYTHON_PASSWORD, &stored),
            (false, 0),
            "a stored value with a {label} is not stripped and does not verify"
        );
    }
}

/// Verification never rejects a blank password itself; only `hash_password` does
/// (`src/gobby/identity.py:50-54`, `:78`). A hash of the empty password, minted with
/// `argon2.low_level.hash_secret(b"", b"gobby-blank-salt", ...)`, verifies it.
#[test]
fn blank_password() {
    let blank_hash = "$argon2id$v=19$m=65536,t=3,p=4$Z29iYnktYmxhbmstc2FsdA$4XuRlmGanih0xroGb7M49iZARSoW/HwEpNNGwl8o5Z4";
    assert_eq!(
        verify_counting("", blank_hash),
        (true, 1),
        "the blank password matches its own hash"
    );
    assert_eq!(
        verify_counting("", PYTHON_HASH),
        (false, 1),
        "the blank password runs Argon2id and matches nothing else"
    );
}

/// Every malformed stored value answers false with no Argon2id run: six `$` parts and the
/// exact `["", "argon2id", "v=19", "m=65536,t=3,p=4"]` prefix (`src/gobby/identity.py:99-101`),
/// then a strict standard-alphabet decode (`:89-91`, `:105-106`). The comparison still runs,
/// over two fixed unequal digests (`:96-97`, `:122`). A valid-format hash runs Argon2id once.
#[test]
fn malformed_skips_argon2() {
    let malformed = [
        "",
        "$argon2i$v=19$m=65536,t=3,p=4$Z29iYnktcHktc2FsdC0xNg$TmyNJi5L+Dwrgm17YnAmQcCyNaSvnM4YRiwicE50Nqg",
        "$argon2id$v=16$m=65536,t=3,p=4$Z29iYnktcHktc2FsdC0xNg$TmyNJi5L+Dwrgm17YnAmQcCyNaSvnM4YRiwicE50Nqg",
        "$argon2id$v=19$t=3,m=65536,p=4$Z29iYnktcHktc2FsdC0xNg$TmyNJi5L+Dwrgm17YnAmQcCyNaSvnM4YRiwicE50Nqg",
        "$argon2id$v=19$m=65536,t=2,p=4$Z29iYnktcHktc2FsdC0xNg$TmyNJi5L+Dwrgm17YnAmQcCyNaSvnM4YRiwicE50Nqg",
        "$argon2id$v=19$m=65536,t=3,p=4$Z29iYnktcHktc2FsdC0xNg$TmyNJi5L+Dwrgm17YnAmQcCyNaSvnM4YRiwicE50Nqg$",
        "$argon2id$v=19$m=65536,t=3,p=4$Z29iYnktcHktc2FsdC0xNg",
        "argon2id$v=19$m=65536,t=3,p=4$Z29iYnktcHktc2FsdC0xNg$TmyNJi5L+Dwrgm17YnAmQcCyNaSvnM4YRiwicE50Nqg",
        "$argon2id$v=19$m=65536,t=3,p=4$Z29iYnktZHVtbXktc2FsdA$DrxHcX6_u8pE5u8V9MMmai5FtT2HpjRCeG1EG5zvw-U",
        "$argon2id$v=19$m=65536,t=3,p=4$Z29iYnktcHktc2FsdC0xN*$TmyNJi5L+Dwrgm17YnAmQcCyNaSvnM4YRiwicE50Nqg",
        "$argon2id$v=19$m=65536,t=3,p=4$Z29iYnktcHktc2FsdC0xNgA==$TmyNJi5L+Dwrgm17YnAmQcCyNaSvnM4YRiwicE50Nqg",
    ];
    for stored in malformed {
        assert_eq!(
            verify_counting(PYTHON_PASSWORD, stored),
            (false, 0),
            "{stored:?} is malformed and skips Argon2id"
        );
    }
    assert_eq!(
        verify_counting("wrong-password", PYTHON_HASH),
        (false, 1),
        "a valid-format hash runs Argon2id once even for a wrong password"
    );
}

fn golden_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/argon2/native_hash.json")
}

/// Mints a fixed-salt Argon2id hash with Python's parameters (`src/gobby/identity.py:10-15`),
/// checks the native verifier accepts it, then writes it once for
/// `tests/storage/test_argon2_native_golden.py`, which asserts Python's
/// `verify_password_hash` accepts it. Write-once as `crates/gterminal/tests/wire_golden.rs`.
#[test]
fn writes_native_golden() {
    let stored = canonical(
        NATIVE_SALT,
        &argon2id(NATIVE_PASSWORD.as_bytes(), NATIVE_SALT),
    );
    assert!(
        verify_password_hash(NATIVE_PASSWORD, &stored),
        "the native verifier accepts the native golden"
    );
    assert!(
        !verify_password_hash("native-minted-passwore", &stored),
        "and refuses a wrong password against it"
    );

    let golden = json!({
        "password": NATIVE_PASSWORD,
        "salt": String::from_utf8_lossy(NATIVE_SALT),
        "hash": stored,
    });
    let mut bytes = serde_json::to_string_pretty(&golden)
        .expect("golden serializes")
        .into_bytes();
    bytes.push(b'\n');
    let path = golden_path();
    fs::create_dir_all(path.parent().expect("golden has a parent")).expect("golden dir");
    if fs::read(&path).unwrap_or_default().is_empty() {
        fs::write(&path, &bytes).expect("golden written");
    }
    assert_eq!(
        fs::read(&path).expect("golden read"),
        bytes,
        "the committed golden matches what the native side mints"
    );
}
