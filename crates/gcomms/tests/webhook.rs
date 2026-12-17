//! Webhook signature verification: the core refusals and each platform's verifier. The
//! vectors were computed with Python's own `hmac`, `hashlib`, `urllib.parse.parse_qsl` and
//! `cryptography` Ed25519, following each adapter's `verify_webhook`.

use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, SystemTime};

use gobby_comms::adapter::SecretLookup;
use gobby_comms::webhook::{
    SLACK_REPLAY_WINDOW, WEBHOOK_VERIFICATION_TIMEOUT, WebhookRefusal, verify_discord,
    verify_slack, verify_telegram, verify_twilio, verify_webhook,
};

fn headers(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn at(unix_seconds: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(unix_seconds)
}

const SLACK_SECRET: &str = "8f742231b10e8888abcd99yyyzzz85a5";
const SLACK_TS: u64 = 1_531_420_618;
const SLACK_BODY: &[u8] =
    b"token=xyzz0WbapA4vBCDEFasx0q6G&team_id=T1DC2JH3J&command=%2Fweather&text=94070";
const SLACK_SIGNATURE: &str = "v0=a45771c0f181b7fb1752e9a26cc1ffb2c428f52ac8ab774ffa4adf8cf2874576";

fn slack_headers() -> Vec<(String, String)> {
    headers(&[
        ("x-slack-request-timestamp", "1531420618"),
        ("x-slack-signature", SLACK_SIGNATURE),
    ])
}

#[test]
fn the_limits_are_pythons() {
    assert_eq!(WEBHOOK_VERIFICATION_TIMEOUT, Duration::from_secs(5));
    assert_eq!(SLACK_REPLAY_WINDOW, Duration::from_secs(300));
}

#[test]
fn slack_accepts_a_signature_inside_the_replay_window_only() {
    let signed = slack_headers();
    assert!(verify_slack(
        SLACK_BODY,
        &signed,
        SLACK_SECRET,
        at(SLACK_TS)
    ));
    assert!(verify_slack(
        SLACK_BODY,
        &signed,
        SLACK_SECRET,
        at(SLACK_TS + 300)
    ));
    assert!(verify_slack(
        SLACK_BODY,
        &signed,
        SLACK_SECRET,
        at(SLACK_TS - 300)
    ));
    assert!(!verify_slack(
        SLACK_BODY,
        &signed,
        SLACK_SECRET,
        at(SLACK_TS + 301)
    ));
    assert!(!verify_slack(
        SLACK_BODY,
        &signed,
        SLACK_SECRET,
        at(SLACK_TS - 301)
    ));
}

#[test]
fn slack_refuses_a_wrong_or_missing_signature_timestamp_or_secret() {
    let now = at(SLACK_TS);
    let signed = slack_headers();
    assert!(verify_slack(SLACK_BODY, &signed, SLACK_SECRET, now));

    assert!(!verify_slack(b"token=other", &signed, SLACK_SECRET, now));
    assert!(!verify_slack(SLACK_BODY, &signed, "another-secret", now));
    assert!(
        !verify_slack(SLACK_BODY, &signed, "", now),
        "no secret, no pass"
    );
    assert!(!verify_slack(
        SLACK_BODY,
        &headers(&[("x-slack-signature", SLACK_SIGNATURE)]),
        SLACK_SECRET,
        now
    ));
    assert!(!verify_slack(
        SLACK_BODY,
        &headers(&[("x-slack-request-timestamp", "1531420618")]),
        SLACK_SECRET,
        now
    ));
    let blank = headers(&[
        ("x-slack-request-timestamp", ""),
        ("x-slack-signature", SLACK_SIGNATURE),
    ]);
    assert!(!verify_slack(SLACK_BODY, &blank, SLACK_SECRET, now));
}

/// Each timestamp carries a signature that is valid for it, so only the timestamp rule
/// decides. The verdicts are Python's `float(timestamp)` and its window check, except that
/// a non-finite timestamp is refused.
#[test]
fn slack_reads_the_timestamp_as_python_float_does() {
    let now = at(SLACK_TS);
    let witnesses = [
        (
            " 1531420618 ",
            "v0=5270e8d978d470c9efffbfa46b153081daf888ffb84783099a874bc3d4e94e62",
            true,
        ),
        (
            "1_531_420_618",
            "v0=2760211cfa1d5490aba6ce19563ad55c80d0b2203e7298e2ba3826a428430016",
            true,
        ),
        // Recorded divergence (ruling aea95c14): Python's NaN compares false against the
        // window and reaches the MAC; natively a timestamp must be finite.
        (
            "NaN",
            "v0=4619d6a05f14ea49a42f50814f1180d3cdf0768570ed7beb15331143a81c6b73",
            false,
        ),
        (
            "inf",
            "v0=fdb8cdefd59d56e9e9c3cdba1becaadb089c5d122c572ec03b95012f0515b845",
            false,
        ),
        (
            "soon",
            "v0=54e0777d7364d86db06a5d35935e7d3e4f8e1fa1a4e6ab66dfa1017368b96fd4",
            false,
        ),
    ];
    for (timestamp, signature, verdict) in witnesses {
        let sent = headers(&[
            ("x-slack-request-timestamp", timestamp),
            ("x-slack-signature", signature),
        ]);
        assert_eq!(
            verify_slack(SLACK_BODY, &sent, SLACK_SECRET, now),
            verdict,
            "timestamp {timestamp:?}"
        );
    }
}

/// Recorded divergence (ruling aea95c14): Python's `float` also reads non-ASCII decimal
/// digits, which a Slack timestamp never uses. The signature is valid for this timestamp.
#[test]
fn slack_reads_only_ascii_digits_in_the_timestamp() {
    let now = at(SLACK_TS);
    assert!(verify_slack(
        SLACK_BODY,
        &slack_headers(),
        SLACK_SECRET,
        now
    ));
    let arabic_indic = headers(&[
        ("x-slack-request-timestamp", "١٥٣١٤٢٠٦١٨"),
        (
            "x-slack-signature",
            "v0=f164d69ee3ed8d53d59c90d83f9da6834149bf2856dad6dd05b6a959a254c444",
        ),
    ]);
    assert!(!verify_slack(SLACK_BODY, &arabic_indic, SLACK_SECRET, now));
}

#[test]
fn slack_refuses_a_validly_signed_body_that_is_not_utf8() {
    let now = at(SLACK_TS);
    assert!(verify_slack(
        SLACK_BODY,
        &slack_headers(),
        SLACK_SECRET,
        now
    ));
    let signed = headers(&[
        ("x-slack-request-timestamp", "1531420618"),
        (
            "x-slack-signature",
            "v0=1e24759714b2509d3673aed07ee62e21470bff8e64776a1b26919606cbcaa164",
        ),
    ]);
    assert!(
        !verify_slack(b"\xff\xfe", &signed, SLACK_SECRET, now),
        "Python's payload.decode('utf-8') raises, which refuses the webhook"
    );
}

#[test]
fn slack_reads_header_names_in_any_case() {
    let mixed = headers(&[
        ("X-Slack-Request-Timestamp", "1531420618"),
        ("X-Slack-Signature", SLACK_SIGNATURE),
    ]);
    assert!(verify_slack(SLACK_BODY, &mixed, SLACK_SECRET, at(SLACK_TS)));
}

const TWILIO_TOKEN: &str = "12345";
const TWILIO_URL: &str = "https://example.com/myapp.php?foo=1&bar=2";
const TWILIO_ALT_URL: &str = "https://alt.example/hook";
/// Percent-encoded and `+` values, a blank value, a bare key and a repeated key.
const TWILIO_BODY: &[u8] = b"To=%2B18005551212&From=%2B14158675310&Called=%2B18005551212&Digits=1234&CallSid=CA1234567890ABCDE&Caller=%2B14158675310&Empty=&Bare&Body=hi+there&Dup=first&Dup=last";
/// Signed over `TWILIO_URL`.
const TWILIO_SIGNATURE: &str = "KmJpjpGGlZl5dckNep9ITBwV6Ek=";
/// Signed over `TWILIO_ALT_URL`.
const TWILIO_ALT_SIGNATURE: &str = "bUmAy/9iacG5G+arnajciabVC8k=";

#[test]
fn twilio_signs_the_url_and_the_sorted_decoded_parameters() {
    let signed = headers(&[("x-twilio-signature", TWILIO_SIGNATURE)]);
    assert!(verify_twilio(
        TWILIO_BODY,
        &signed,
        TWILIO_TOKEN,
        Some(TWILIO_URL)
    ));
    assert!(
        !verify_twilio(
            b"To=%2B18005551212&Dup=first",
            &signed,
            TWILIO_TOKEN,
            Some(TWILIO_URL)
        ),
        "a changed parameter set fails"
    );
    let mixed = headers(&[("X-Twilio-Signature", TWILIO_SIGNATURE)]);
    assert!(verify_twilio(
        TWILIO_BODY,
        &mixed,
        TWILIO_TOKEN,
        Some(TWILIO_URL)
    ));
}

#[test]
fn twilio_takes_the_configured_url_then_the_original_then_the_gobby_header() {
    let original = headers(&[
        ("x-twilio-signature", TWILIO_SIGNATURE),
        ("x-original-url", TWILIO_URL),
        ("x-gobby-webhook-url", TWILIO_ALT_URL),
    ]);
    assert!(verify_twilio(TWILIO_BODY, &original, TWILIO_TOKEN, None));

    let gobby_only = headers(&[
        ("x-twilio-signature", TWILIO_ALT_SIGNATURE),
        ("x-gobby-webhook-url", TWILIO_ALT_URL),
    ]);
    assert!(verify_twilio(TWILIO_BODY, &gobby_only, TWILIO_TOKEN, None));

    let configured_wins = headers(&[
        ("x-twilio-signature", TWILIO_SIGNATURE),
        ("x-original-url", TWILIO_ALT_URL),
    ]);
    assert!(verify_twilio(
        TWILIO_BODY,
        &configured_wins,
        TWILIO_TOKEN,
        Some(TWILIO_URL)
    ));
    assert!(!verify_twilio(
        TWILIO_BODY,
        &configured_wins,
        TWILIO_TOKEN,
        None
    ));
}

#[test]
fn twilio_refuses_without_a_url_signature_or_token() {
    let signed = headers(&[("x-twilio-signature", TWILIO_SIGNATURE)]);
    assert!(verify_twilio(
        TWILIO_BODY,
        &signed,
        TWILIO_TOKEN,
        Some(TWILIO_URL)
    ));

    assert!(
        !verify_twilio(TWILIO_BODY, &signed, TWILIO_TOKEN, None),
        "no URL"
    );
    assert!(!verify_twilio(
        TWILIO_BODY,
        &[],
        TWILIO_TOKEN,
        Some(TWILIO_URL)
    ));
    assert!(!verify_twilio(TWILIO_BODY, &signed, "", Some(TWILIO_URL)));
    assert!(!verify_twilio(
        TWILIO_BODY,
        &signed,
        "54321",
        Some(TWILIO_URL)
    ));
}

#[test]
fn twilio_refuses_a_validly_signed_body_that_is_not_utf8() {
    // Signed over the URL and the one key a lossy decode of 0xFF gives (U+FFFD), so only
    // the UTF-8 rule decides. Python's payload.decode('utf-8') raises, refusing it.
    let signed = headers(&[("x-twilio-signature", "z7K4zdwrKe3BdPUk4PTE9Pvkl6I=")]);
    assert!(!verify_twilio(
        b"\xff",
        &signed,
        TWILIO_TOKEN,
        Some(TWILIO_URL)
    ));
    assert!(verify_twilio(
        TWILIO_BODY,
        &headers(&[("x-twilio-signature", TWILIO_SIGNATURE)]),
        TWILIO_TOKEN,
        Some(TWILIO_URL)
    ));
}

#[test]
fn telegram_compares_the_secret_token_header() {
    let sent = headers(&[("x-telegram-bot-api-secret-token", "tg-secret")]);
    assert!(verify_telegram(&sent, "tg-secret"));
    assert!(!verify_telegram(&sent, "tg-secreT"));
    assert!(!verify_telegram(&sent, "tg-secret-longer"));
    assert!(!verify_telegram(&sent, ""));
    assert!(!verify_telegram(&[], "tg-secret"));
    let blank = headers(&[("x-telegram-bot-api-secret-token", "")]);
    assert!(!verify_telegram(&blank, ""), "a blank token never passes");
}

const DISCORD_PUBLIC_KEY: &str = "03a107bff3ce10be1d70dd18e74bc09967e4d6309ba50d5f1ddc8664125531b8";
const DISCORD_TS: &str = "1700000000";
const DISCORD_BODY: &[u8] = br#"{"type":1}"#;
const DISCORD_SIGNATURE: &str = "c1098e97d711377f30225d53d94b89d43537f92e5b3afaddc590781b1f9f9d4b2eeab335d370be3b9a090bc61a85b86448bc140dcd195f1569c2bff181257607";

fn discord_headers(signature: &str, timestamp: &str) -> Vec<(String, String)> {
    headers(&[
        ("x-signature-ed25519", signature),
        ("x-signature-timestamp", timestamp),
    ])
}

#[test]
fn discord_verifies_ed25519_over_the_timestamp_and_body() {
    let signed = discord_headers(DISCORD_SIGNATURE, DISCORD_TS);
    assert!(verify_discord(DISCORD_BODY, &signed, DISCORD_PUBLIC_KEY));
    let mixed = headers(&[
        ("X-Signature-Ed25519", DISCORD_SIGNATURE),
        ("X-Signature-Timestamp", DISCORD_TS),
    ]);
    assert!(verify_discord(DISCORD_BODY, &mixed, DISCORD_PUBLIC_KEY));

    assert!(!verify_discord(
        br#"{"type":2}"#,
        &signed,
        DISCORD_PUBLIC_KEY
    ));
    assert!(!verify_discord(
        DISCORD_BODY,
        &discord_headers(DISCORD_SIGNATURE, "1700000001"),
        DISCORD_PUBLIC_KEY
    ));
}

#[test]
fn discord_reads_hex_as_python_fromhex_does() {
    // bytes.fromhex skips ASCII whitespace between byte pairs and refuses it inside one.
    let spaced_key = "03a107bf f3ce10be\t1d70dd18 e74bc099\n67e4d630 9ba50d5f 1ddc8664 125531b8 ";
    let signed = discord_headers(DISCORD_SIGNATURE, DISCORD_TS);
    assert!(verify_discord(DISCORD_BODY, &signed, spaced_key));
    let spaced_signature = format!("{} {}", &DISCORD_SIGNATURE[..64], &DISCORD_SIGNATURE[64..]);
    assert!(verify_discord(
        DISCORD_BODY,
        &discord_headers(&spaced_signature, DISCORD_TS),
        DISCORD_PUBLIC_KEY
    ));
    assert!(verify_discord(
        DISCORD_BODY,
        &signed,
        &DISCORD_PUBLIC_KEY.to_uppercase()
    ));
    let split_pair = format!("0 {}", &DISCORD_PUBLIC_KEY[1..]);
    assert!(!verify_discord(DISCORD_BODY, &signed, &split_pair));
}

#[test]
fn discord_refuses_a_malformed_key_signature_or_missing_header() {
    let signed = discord_headers(DISCORD_SIGNATURE, DISCORD_TS);
    assert!(verify_discord(DISCORD_BODY, &signed, DISCORD_PUBLIC_KEY));

    assert!(!verify_discord(DISCORD_BODY, &signed, ""));
    assert!(!verify_discord(DISCORD_BODY, &signed, "not-hex"));
    assert!(!verify_discord(
        DISCORD_BODY,
        &signed,
        &DISCORD_PUBLIC_KEY[..62]
    ));
    assert!(!verify_discord(
        DISCORD_BODY,
        &discord_headers("zz", DISCORD_TS),
        DISCORD_PUBLIC_KEY
    ));
    assert!(!verify_discord(
        DISCORD_BODY,
        &discord_headers(&DISCORD_SIGNATURE[..126], DISCORD_TS),
        DISCORD_PUBLIC_KEY
    ));
    assert!(!verify_discord(
        DISCORD_BODY,
        &headers(&[("x-signature-ed25519", DISCORD_SIGNATURE)]),
        DISCORD_PUBLIC_KEY
    ));
    assert!(!verify_discord(
        DISCORD_BODY,
        &headers(&[("x-signature-timestamp", DISCORD_TS)]),
        DISCORD_PUBLIC_KEY
    ));
}

/// Secrets by name, recording each name looked up.
#[derive(Default)]
struct Secrets {
    stored: Vec<(&'static str, &'static str)>,
    asked: Mutex<Vec<String>>,
}

impl SecretLookup for Secrets {
    fn resolve(&self, name: &str) -> Option<String> {
        self.asked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(name.to_owned());
        self.stored
            .iter()
            .find(|(stored, _)| *stored == name)
            .map(|(_, value)| (*value).to_owned())
    }
}

/// What a verifier was given: the body, the headers and the secret.
type Call = (Vec<u8>, Vec<(String, String)>, String);
type Seen = Arc<Mutex<Option<Call>>>;

/// A webhook verifier the tests can hand to `verify_webhook`.
type Verify = Box<dyn FnOnce(&[u8], &[(String, String)], &str) -> bool + Send>;

/// A verifier that records what it was given and answers `verdict`.
fn recording(verdict: bool) -> (Seen, Verify) {
    let seen: Seen = Arc::default();
    let record = Arc::clone(&seen);
    let verify = move |body: &[u8], headers: &[(String, String)], secret: &str| {
        *record
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((body.to_vec(), headers.to_vec(), secret.to_owned()));
        verdict
    };
    (seen, Box::new(verify))
}

fn taken(seen: &Seen) -> Option<Call> {
    seen.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
}

#[tokio::test]
async fn a_secret_reference_resolves_and_the_verifier_sees_the_raw_body() {
    let secrets = Secrets {
        stored: vec![("slack_signing", "s3cret")],
        ..Secrets::default()
    };
    let sent = headers(&[("x-slack-signature", "v0=abc")]);
    let (seen, verify) = recording(true);
    let verdict = verify_webhook(
        "ops",
        Some("$secret:slack_signing"),
        &secrets,
        Some(b"raw body"),
        &sent,
        WEBHOOK_VERIFICATION_TIMEOUT,
        verify,
    )
    .await;
    assert_eq!(verdict, Ok(()));
    assert_eq!(
        taken(&seen),
        Some((b"raw body".to_vec(), sent, "s3cret".to_owned()))
    );
    assert_eq!(
        *secrets
            .asked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        vec!["slack_signing".to_owned()]
    );
}

#[tokio::test]
async fn a_literal_secret_passes_as_written_and_none_passes_as_empty() {
    let secrets = Secrets::default();
    let (seen, verify) = recording(true);
    let verdict = verify_webhook(
        "ops",
        Some("plain-secret"),
        &secrets,
        Some(b"{}"),
        &[],
        WEBHOOK_VERIFICATION_TIMEOUT,
        verify,
    )
    .await;
    assert_eq!(verdict, Ok(()));
    assert_eq!(
        taken(&seen).map(|(_, _, secret)| secret),
        Some("plain-secret".to_owned())
    );

    let (seen, verify) = recording(true);
    let verdict = verify_webhook(
        "ops",
        None,
        &secrets,
        Some(b"{}"),
        &[],
        WEBHOOK_VERIFICATION_TIMEOUT,
        verify,
    )
    .await;
    assert_eq!(verdict, Ok(()));
    assert_eq!(
        taken(&seen).map(|(_, _, secret)| secret),
        Some(String::new())
    );
    assert!(
        secrets
            .asked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty(),
        "only a $secret: reference is looked up"
    );
}

#[tokio::test]
async fn an_unresolved_secret_is_refused_before_the_body_is_checked() {
    let (seen, verify) = recording(true);
    let refused = verify_webhook(
        "ops",
        Some("$secret:missing"),
        &Secrets::default(),
        None,
        &[],
        WEBHOOK_VERIFICATION_TIMEOUT,
        verify,
    )
    .await;
    assert_eq!(
        refused,
        Err(WebhookRefusal::SecretNotConfigured("ops".to_owned()))
    );
    assert_eq!(
        refused.map_err(|error| error.to_string()),
        Err("Webhook secret for channel 'ops' is not configured".to_owned())
    );
    assert_eq!(taken(&seen), None, "the verifier never runs");
}

#[tokio::test]
async fn a_missing_raw_body_is_refused_without_verifying() {
    let (seen, verify) = recording(true);
    let refused = verify_webhook(
        "ops",
        Some("plain-secret"),
        &Secrets::default(),
        None,
        &[],
        WEBHOOK_VERIFICATION_TIMEOUT,
        verify,
    )
    .await;
    assert_eq!(refused, Err(WebhookRefusal::RawBodyMissing));
    assert_eq!(
        refused.map_err(|error| error.to_string()),
        Err("raw_body must be provided for webhook signature verification".to_owned())
    );
    assert_eq!(taken(&seen), None);
}

#[tokio::test]
async fn a_false_verdict_or_a_panicking_verifier_is_refused() {
    let (seen, verify) = recording(false);
    let refused = verify_webhook(
        "ops",
        Some("plain-secret"),
        &Secrets::default(),
        Some(b"{}"),
        &[],
        WEBHOOK_VERIFICATION_TIMEOUT,
        verify,
    )
    .await;
    assert_eq!(
        refused,
        Err(WebhookRefusal::VerificationFailed("ops".to_owned()))
    );
    assert_eq!(
        refused.map_err(|error| error.to_string()),
        Err("Webhook signature verification failed for channel 'ops'".to_owned())
    );
    assert!(taken(&seen).is_some());

    let refused = verify_webhook(
        "ops",
        Some("plain-secret"),
        &Secrets::default(),
        Some(b"{}"),
        &[],
        WEBHOOK_VERIFICATION_TIMEOUT,
        |_: &[u8], _: &[(String, String)], _: &str| -> bool { panic!("verifier failed") },
    )
    .await;
    assert_eq!(
        refused,
        Err(WebhookRefusal::VerificationFailed("ops".to_owned()))
    );
}

#[tokio::test]
async fn a_verifier_that_outlives_the_timeout_is_refused_in_time() {
    let (release, held) = mpsc::channel::<()>();
    let started = std::time::Instant::now();
    let refused = verify_webhook(
        "ops",
        Some("plain-secret"),
        &Secrets::default(),
        Some(b"{}"),
        &[],
        Duration::from_millis(50),
        move |_: &[u8], _: &[(String, String)], _: &str| {
            held.recv_timeout(Duration::from_secs(10)).is_ok()
        },
    )
    .await;
    let elapsed = started.elapsed();
    let _ = release.send(());
    assert_eq!(
        refused,
        Err(WebhookRefusal::VerificationFailed("ops".to_owned()))
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "refused at the timeout, not when the verifier finished: {elapsed:?}"
    );
}
