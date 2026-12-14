//! The email normalizer login and `keys/bootstrap` share, at the boundaries of Python's
//! `normalize_user_email` (`src/gobby/identity.py:18-22`, `:40-47`).
//!
//! Every expectation is what Python's function answers for the same text.

use crate::auth_family::login::normalize_user_email;

const ATEXT: &str = "!#$%&'*+/=?^_`{|}~-";

/// A valid address of `len` characters, so only its length can refuse it.
fn address_of(len: usize) -> String {
    const DOMAIN: &str = "@example.test";
    format!("{}{DOMAIN}", "a".repeat(len - DOMAIN.len()))
}

/// At most 254 characters after the strip (`src/gobby/identity.py:42-45`).
#[test]
fn email_of_254_characters_is_the_longest() {
    let longest = address_of(254);
    assert_eq!(longest.len(), 254);
    assert_eq!(normalize_user_email(&longest), Some(longest.as_str()));
    assert_eq!(normalize_user_email(&address_of(255)), None);
    assert_eq!(
        normalize_user_email(&format!(" \t{longest}\n\u{1c}")),
        Some(longest.as_str()),
        "the surrounding whitespace is not counted"
    );
}

/// Two or more labels of 1 to 63 letters, digits and hyphens, neither starting nor ending with
/// a hyphen (`src/gobby/identity.py:20-21`).
#[test]
fn domain_labels_hold_1_to_63_characters() {
    let label = "b".repeat(63);
    let hyphens = "-".repeat(61);
    for domain in [
        format!("{label}.test"),
        format!("example.{label}"),
        format!("b{hyphens}b.test"),
        "b.c".to_owned(),
        "1.2".to_owned(),
    ] {
        let email = format!("a@{domain}");
        assert_eq!(normalize_user_email(&email), Some(email.as_str()));
    }
    for domain in [
        format!("b{label}.test"),
        format!("example.b{label}"),
        format!("b-{hyphens}b.test"),
        "-b.test".to_owned(),
        "b-.test".to_owned(),
        "b.test-".to_owned(),
        "localhost".to_owned(),
        "b..test".to_owned(),
        ".test".to_owned(),
        "b.test.".to_owned(),
        "b_c.test".to_owned(),
        "\u{e9}xample.test".to_owned(),
        "example.test\nb".to_owned(),
        "b@example.test".to_owned(),
    ] {
        let email = format!("a@{domain}");
        assert_eq!(normalize_user_email(&email), None, "{email:?}");
    }
}

/// A dot in the local part separates two atoms, each of one or more atext characters
/// (`src/gobby/identity.py:19`). The local part has no length limit of its own.
#[test]
fn local_dots_separate_non_empty_atoms() {
    for local in ["a.b.c", ATEXT, &format!("-.{ATEXT}"), &"a".repeat(65)] {
        let email = format!("{local}@example.test");
        assert_eq!(normalize_user_email(&email), Some(email.as_str()));
    }
    for local in [".a", "a.", "a..b", ".", "", "\"a\"", "\u{e9}"] {
        let email = format!("{local}@example.test");
        assert_eq!(normalize_user_email(&email), None, "{email:?}");
    }
    assert_eq!(normalize_user_email("example.test"), None, "no local part");
}
