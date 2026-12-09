//! Parity with `src/gobby/utils/terminal_output.py::redact_terminal_output` (D124).
//!
//! Cases replay `tests/utils/test_terminal_output.py`; expected strings are Python's output.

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

#[test]
fn terminal_redaction_leaves_empty_and_plain_text() {
    assert_eq!(redact_terminal_output(""), "");
    assert_eq!(
        redact_terminal_output_with_home("build ok in 3.2s", Some(Path::new("/Users/secrethome"))),
        "build ok in 3.2s"
    );
}
