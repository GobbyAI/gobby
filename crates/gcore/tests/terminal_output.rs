//! Parity with `src/gobby/utils/terminal_output.py::redact_terminal_output` (D124).
//!
//! Cases replay `tests/utils/test_terminal_output.py`; expected strings are Python's output,
//! except for a bare Google OAuth token and a bare JWT, which only this side redacts.

use std::path::Path;

use gobby_core::degradation::{redact_terminal_output, redact_terminal_output_with_home};

#[test]
fn terminal_redaction_scrubs_provider_tokens() {
    let text = "key sk-ABCDEFGHIJKLMNOPQRSTUV and token ghp_ABCDEFGHIJKLMNOPQR \
                plus github_pat_1234567890_abcdefghijklmnopqrstuv";
    let redacted = redact_terminal_output(text);
    for secret in [
        "sk-ABCDEFGHIJKLMNOPQRSTUV",
        "ghp_ABCDEFGHIJKLMNOPQR",
        "github_pat_1234567890_abcdefghijklmnopqrstuv",
    ] {
        assert!(!redacted.contains(secret), "{secret} leaked: {redacted}");
    }
    assert_eq!(
        redacted,
        "key sk-<redacted> and token gh<redacted-token> plus gh<redacted-token>"
    );
}

#[test]
fn terminal_redaction_scrubs_aws_key_and_bearer() {
    // Assembled at runtime so the synthetic key id is not a literal for secret scanners.
    let key_id = ["AKIA", "ABCDEFGHIJKLMNOP"].concat();
    let redacted = redact_terminal_output(&format!("id {key_id} auth Bearer abcdefghijklmnop.qrs"));
    assert!(!redacted.contains(&key_id), "{redacted}");
    assert_eq!(redacted, "id AKIA<redacted> auth Bearer <redacted>");
}

#[test]
fn terminal_redaction_scrubs_url_credentials() {
    let redacted = redact_terminal_output(
        "connect failed: postgresql://gobby:hunter2secret@127.0.0.1:5432/gobby",
    );
    assert!(!redacted.contains("hunter2secret"));
    assert_eq!(
        redacted,
        "connect failed: postgresql://gobby:<redacted>@127.0.0.1:5432/gobby"
    );
}

#[test]
fn terminal_redaction_scrubs_quoted_keys_and_short_values() {
    let cases: [(&str, &str, &str); 10] = [
        (
            r#"{"password":"hunter2secret"}"#,
            "hunter2secret",
            r#"{"password":<redacted>}"#,
        ),
        ("{'api_key': 'k3y 9'}", "k3y 9", "{'api_key': <redacted>}"),
        (
            "password=secret123 next",
            "secret123",
            "password=<redacted> next",
        ),
        ("token: ab1", "ab1", "token: <redacted>"),
        (
            "client_secret=s3cr retry",
            "s3cr",
            "client_secret=<redacted> retry",
        ),
        ("password=ab;c,d} retry", "c,d", "password=<redacted> retry"),
        (
            r#"{"password":"ab\"secretTAIL"}"#,
            "secretTAIL",
            r#"{"password":<redacted>}"#,
        ),
        (
            r"{'token': 'ab\'secretTAIL'}",
            "secretTAIL",
            "{'token': <redacted>}",
        ),
        (
            r#"{"password":"ab\\"} next"#,
            "ab",
            r#"{"password":<redacted>} next"#,
        ),
        (
            r#"body={"password":"hunter2 secretTAIL"#,
            "secretTAIL",
            r#"body={"password":<redacted>"#,
        ),
    ];
    for (text, secret, expected) in cases {
        let redacted = redact_terminal_output(text);
        assert!(
            !redacted.contains(secret),
            "{secret} leaked from {text}: {redacted}"
        );
        assert_eq!(redacted, expected, "input {text}");
    }
}

#[test]
fn terminal_redaction_rewrites_home_path_after_secrets() {
    let home = Path::new("/Users/secrethome");
    let redacted = redact_terminal_output_with_home("see /Users/secrethome/.gobby/x", Some(home));
    assert!(!redacted.contains("/Users/secrethome"));
    assert_eq!(redacted, "see ~/.gobby/x");

    // Python skips the rewrite for a root home.
    assert_eq!(
        redact_terminal_output_with_home("see /x ghp_ABCDEFGHIJKLMNOPQR", Some(Path::new("/"))),
        "see /x gh<redacted-token>"
    );
}

#[test]
fn terminal_redaction_matches_python_order() {
    // Bearer before the key/value pattern: the token after `token:` is redacted, not left
    // behind once `bearer` is taken as the value. Secrets before the home rewrite: a home
    // path that itself holds a key is redacted in place and no longer matches home.
    let home = Path::new("/Users/sk-ABCDEFGHIJKLMNOPQRSTUV");
    let text = "token: bearer ABCDEFGHIJKLMNOPQRST at /Users/sk-ABCDEFGHIJKLMNOPQRSTUV/x";
    let redacted = redact_terminal_output_with_home(text, Some(home));
    assert!(!redacted.contains("ABCDEFGHIJKLMNOPQRST"), "{redacted}");
    assert_eq!(
        redacted,
        "token: <redacted> <redacted> at /Users/sk-<redacted>/x"
    );
}

/// A synthetic JWT with the given payload. Built from parts, so no token literal is in the file.
fn synthetic_jwt(payload: &str) -> String {
    let header = ["ey", "J", "SYNTHETICHEADER00000"].concat();
    [header.as_str(), payload, "SYNTHETICSIGNATURE_-0"].join(".")
}

/// A synthetic Google OAuth access token with the given body.
fn synthetic_google_token(body: &str) -> String {
    ["ya", "29", ".", body].concat()
}

/// Compares without printing the redactor's output, so a failure puts no token in the log.
#[track_caller]
fn assert_redacts(text: &str, expected: &str) {
    assert!(
        redact_terminal_output(text) == expected,
        "output differs from: {expected}"
    );
}

/// A bare Google OAuth access token carries no key name, so its own form must be enough.
/// Python leaves it as it is.
#[test]
fn terminal_redaction_scrubs_bare_google_oauth_tokens() {
    for body in ["a0SYNTHETIC_-TOKEN00", "c.b0SYNTHETIC_-TOKEN00"] {
        let token = synthetic_google_token(body);
        for (text, expected) in [
            (
                format!("login failed for {token} (expired)"),
                "login failed for ya29.<redacted> (expired)",
            ),
            (format!("got '{token}'"), "got 'ya29.<redacted>'"),
            (token.clone(), "ya29.<redacted>"),
        ] {
            assert_redacts(&text, expected);
        }
    }
}

/// A bare JWT goes whole: header, payload and signature. Python leaves it as it is.
#[test]
fn terminal_redaction_scrubs_bare_jwts() {
    let token = synthetic_jwt("SYNTHETIC_-PAYLOAD00");
    for (text, expected) in [
        (format!("id {token} rejected"), "id eyJ<redacted> rejected"),
        (format!("(\"{token}\")"), "(\"eyJ<redacted>\")"),
        (token.clone(), "eyJ<redacted>"),
    ] {
        assert_redacts(&text, expected);
    }
}

/// Redacts a bare synthetic token whose parts after the header are `rest`. It must go whole.
#[track_caller]
fn assert_token_goes_whole(rest: &[&str]) {
    let header = ["ey", "J", "SYNTHETICHEADER00000"].concat();
    let token = format!("{header}.{}", rest.join("."));
    assert_redacts(&format!("id {token} rejected"), "id eyJ<redacted> rejected");
}

/// An encrypted token with a direct key has an empty second part.
#[test]
fn terminal_redaction_scrubs_an_encrypted_token_with_an_empty_key_part() {
    assert_token_goes_whole(&["", "SYNTHETICIV", "SYNTHETIC_-TEXT", "SYNTHETICTAG"]);
}

#[test]
fn terminal_redaction_scrubs_all_five_parts_of_an_encrypted_token() {
    assert_token_goes_whole(&[
        "SYNTHETICKEY",
        "SYNTHETICIV",
        "SYNTHETIC_-TEXT",
        "SYNTHETICTAG",
    ]);
}

/// An unsigned JWT ends in a dot.
#[test]
fn terminal_redaction_scrubs_a_jwt_with_an_empty_signature() {
    assert_token_goes_whole(&["SYNTHETIC_-PAYLOAD00", ""]);
}

/// A part of a JWT can look like another key form. Replacing that piece first would break the
/// token up and leave the rest of it readable.
#[test]
fn terminal_redaction_scrubs_a_jwt_that_holds_another_key_form() {
    let payload = ["SYNTHETICs", "k-", "ABCDEFGHIJKLMNOPQRSTUV"].concat();
    let token = synthetic_jwt(&payload);
    assert_redacts(&format!("id {token} rejected"), "id eyJ<redacted> rejected");
}

/// After `Bearer` both forms keep their prefix, where Python prints only `<redacted>`.
#[test]
fn terminal_redaction_names_the_token_form_after_bearer() {
    let jwt = synthetic_jwt("SYNTHETIC_-PAYLOAD00");
    let google = synthetic_google_token("a0SYNTHETIC_-TOKEN00");
    assert_redacts(
        &format!("Authorization: Bearer {jwt} and Bearer {google} sent"),
        "Authorization: Bearer eyJ<redacted> and Bearer ya29.<redacted> sent",
    );
}

/// Under a secret-bearing key the whole value is still replaced, as for any other token.
#[test]
fn terminal_redaction_keeps_whole_value_redaction_for_keyed_tokens() {
    for token in [
        synthetic_jwt("SYNTHETIC_-PAYLOAD00"),
        synthetic_google_token("a0SYNTHETIC_-TOKEN00"),
    ] {
        assert_redacts(
            &format!(r#"{{"access_token":"{token}"}} next"#),
            r#"{"access_token":<redacted>} next"#,
        );
        assert_redacts(
            &format!("id_token={token} next"),
            "id_token=<redacted> next",
        );
    }
}

/// Dotted text that is no token stays as it is, account names and email addresses included.
#[test]
fn terminal_redaction_leaves_dotted_identifiers() {
    for text in [
        "gcore 1.98.0 built from 0.9.0-rc.1",
        "crates/gcore/src/degradation.rs and archive.tar.gz",
        "gobby_core.degradation.redact_terminal_output",
        "keyJoinedWithUnderscores_long.on.clause",
        "eyJson.parse.result",
        "ya29.py",
        "signed in as some.person@example.com",
        "https://docs.example.com/a.b.c",
    ] {
        assert_eq!(redact_terminal_output(text), text);
    }
}

#[test]
fn terminal_redaction_leaves_empty_and_plain_text() {
    assert_eq!(redact_terminal_output(""), "");
    assert_eq!(
        redact_terminal_output_with_home("build ok in 3.2s", Some(Path::new("/Users/secrethome"))),
        "build ok in 3.2s"
    );
}
