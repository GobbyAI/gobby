//! `redact_and_bound` scrubs secrets, then cuts the text to a character bound, and
//! `redact_for_attachment` scrubs secrets and omits text over the byte cap, as Python's
//! `src/gobby/communications/redaction.py` does.

use gobby_core::redaction::{
    BoundTooSmall, MAX_LOG_ATTACHMENT_BYTES, TRUNCATION_MARKER, redact_and_bound,
    redact_for_attachment,
};

/// Text inside the bound comes back as it went in.
#[test]
fn text_within_the_bound_is_kept() {
    assert_eq!(redact_and_bound("hello", 512), Ok("hello".to_owned()));
    let exact = "a".repeat(512);
    assert_eq!(redact_and_bound(&exact, 512), Ok(exact.clone()));
}

/// A longer text is cut to exactly the bound and ends with the 13-character marker.
#[test]
fn longer_text_is_cut_to_the_bound_with_the_marker() {
    let bounded = redact_and_bound(&"a".repeat(600), 512);
    let expected = format!("{}{TRUNCATION_MARKER}", "a".repeat(499));
    assert_eq!(bounded, Ok(expected));
    assert_eq!(TRUNCATION_MARKER.chars().count(), 13);
}

/// The bound counts characters, as Python's `len` does, so a multibyte text is never split
/// inside a character and is not cut short by its byte length.
#[test]
fn the_bound_counts_characters() {
    let bounded = redact_and_bound(&"é".repeat(600), 100);
    let expected = format!("{}{TRUNCATION_MARKER}", "é".repeat(87));
    assert_eq!(bounded, Ok(expected));
    let fits = "é".repeat(100);
    assert_eq!(redact_and_bound(&fits, 100), Ok(fits.clone()));
}

/// A bound with no room beside the marker is refused with Python's message.
#[test]
fn a_bound_without_room_for_text_is_refused() {
    assert_eq!(redact_and_bound("text", 13), Err(BoundTooSmall));
    assert_eq!(redact_and_bound("text", 0), Err(BoundTooSmall));
    assert_eq!(BoundTooSmall.to_string(), "max_chars must exceed 13");
    let smallest = redact_and_bound("abcdefghijklmnopq", 14);
    assert_eq!(smallest, Ok(format!("a{TRUNCATION_MARKER}")));
}

/// A bot API URL's token is replaced, for API calls and file downloads, in any letter case.
#[test]
fn bot_url_tokens_are_redacted() {
    assert_eq!(
        redact_and_bound(
            "GET https://api.telegram.org/bot123456:ABC-def_ghi/getMe failed",
            512
        ),
        Ok("GET https://api.telegram.org/bot<redacted>/getMe failed".to_owned())
    );
    assert_eq!(
        redact_and_bound("http://api.telegram.org/file/bot42:xyz/photos/a.jpg", 512),
        Ok("http://api.telegram.org/file/bot<redacted>/photos/a.jpg".to_owned())
    );
    assert_eq!(
        redact_and_bound("HTTPS://API.TELEGRAM.ORG/BOT9:Q?offset=1", 512),
        Ok("HTTPS://API.TELEGRAM.ORG/BOT<redacted>?offset=1".to_owned())
    );
}

/// A bare Google OAuth access token that straddles the bound leaves no fragment. The token is
/// built from parts, so no token literal is in the file.
#[test]
fn a_google_oauth_token_across_the_cut_is_redacted_whole() {
    let token = ["ya", "29", ".", "a0SYNTHETIC_-TOKEN00"].concat();
    let bounded = redact_and_bound(&format!("{} {token}", "a".repeat(490)), 512);
    // Compared without printing it, so a failure puts no token fragment in the log.
    assert!(
        bounded == Ok(format!("{} ya29.<redacted>", "a".repeat(490))),
        "the token was not redacted whole"
    );
}

/// A bare JWT that straddles the bound leaves no fragment.
#[test]
fn a_jwt_across_the_cut_is_redacted_whole() {
    let header = ["ey", "J", "SYNTHETICHEADER00000"].concat();
    let token = [header.as_str(), "SYNTHETICPAYLOAD", "SYNTHETICSIGNATURE"].join(".");
    let bounded = redact_and_bound(&format!("{} {token}", "a".repeat(490)), 512);
    assert!(
        bounded == Ok(format!("{} eyJ<redacted>", "a".repeat(490))),
        "the token was not redacted whole"
    );
}

/// The shared terminal patterns run too, and before the cut: a key that straddles the bound
/// is redacted whole and leaves no fragment.
#[test]
fn redaction_runs_before_the_cut() {
    let key = "sk-abcdefghijklmnopqrstuvwxyz0123";
    let text = format!("{} {key}", "a".repeat(490));
    let bounded = redact_and_bound(&text, 512);
    assert_eq!(bounded, Ok(format!("{} sk-<redacted>", "a".repeat(490))));

    let long = format!("{} {key} {}", "a".repeat(495), "b".repeat(100));
    let bounded = redact_and_bound(&long, 512).unwrap_or_default();
    assert!(
        !bounded.contains("abcdefgh"),
        "no key fragment: {bounded:?}"
    );
    assert_eq!(bounded.chars().count(), 512);
    assert!(bounded.ends_with(TRUNCATION_MARKER));
}

/// An attachment is scrubbed but never cut: past the byte cap it is omitted whole.
#[test]
fn attachments_are_scrubbed_and_capped_in_utf8_bytes() {
    assert_eq!(
        redact_for_attachment("line one\n"),
        Some("line one\n".to_owned())
    );
    assert_eq!(
        redact_for_attachment("get https://api.telegram.org/bot123:SYNTHETIC/getMe\n"),
        Some("get https://api.telegram.org/bot<redacted>/getMe\n".to_owned())
    );
    let at_cap = "x".repeat(MAX_LOG_ATTACHMENT_BYTES);
    assert_eq!(redact_for_attachment(&at_cap), Some(at_cap.clone()));
    assert_eq!(redact_for_attachment(&format!("{at_cap}x")), None);
    let wide = "✓".repeat(MAX_LOG_ATTACHMENT_BYTES / 3 + 1);
    assert!(wide.chars().count() < MAX_LOG_ATTACHMENT_BYTES);
    assert_eq!(redact_for_attachment(&wide), None);
}
