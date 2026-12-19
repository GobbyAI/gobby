//! Webhook signature verification. It ports the verification half of Python's
//! `InboundRouter.handle_webhook` (`src/gobby/communications/inbound.py`) with
//! `verify_webhook_with_timeout` (`webhook_verification.py`), and each platform's
//! `verify_webhook`: Slack, Twilio SMS, Telegram and Discord.
//!
//! Python receives every webhook until COMMS-2 activates: only the dormant webhook route
//! calls this.
//!
//! Header names match in any case: Python's route hands the verifiers
//! `dict(request.headers)`, whose names ASGI has already lowercased
//! (`src/gobby/servers/routes/communications.py`). A body that is not UTF-8 fails
//! verification, where Python's `payload.decode("utf-8")` raises; both refuse the webhook.
//! A verifier that panics is refused like one that answers false.
//!
//! Two recorded divergences (ruling aea95c14), both on the Slack timestamp, which must be
//! a finite ASCII number. Python's `float` also reads non-ASCII decimal digits, and its
//! window check lets `NaN` through to the signature comparison; Slack sends neither.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, Mac};
use ring::signature::{ED25519, UnparsedPublicKey};
use sha1::Sha1;
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::adapter::SecretLookup;
use crate::runtime::python_repr;

/// How long a verifier may run (Python's `_WEBHOOK_VERIFICATION_TIMEOUT_SECONDS`).
pub const WEBHOOK_VERIFICATION_TIMEOUT: Duration = Duration::from_secs(5);

/// How far a Slack request timestamp may stray from now (`slack.py`: `60 * 5`).
pub const SLACK_REPLAY_WINDOW: Duration = Duration::from_secs(5 * 60);

/// A channel secret stored outside its configuration.
const SECRET_REFERENCE: &str = "$secret:";

/// Why a pushed webhook was refused before its payload was read. The text never carries
/// a secret or the payload.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WebhookRefusal {
    /// The channel's `$secret:` reference names no stored secret.
    #[error("Webhook secret for channel {} is not configured", python_repr(.0))]
    SecretNotConfigured(String),
    /// The exact bytes the platform signed are unavailable.
    #[error("raw_body must be provided for webhook signature verification")]
    RawBodyMissing,
    /// The verifier refused the request, timed out or failed.
    #[error("Webhook signature verification failed for channel {}", python_repr(.0))]
    VerificationFailed(String),
}

/// Check a pushed webhook before its payload is read.
///
/// The channel's secret is used as written unless it is a `$secret:<name>` reference,
/// which must resolve; no secret verifies against the empty string, as in Python. The
/// synchronous `verify` runs on the blocking pool so a slow verifier cannot stall the
/// runtime. Past `timeout` the webhook is refused and the verifier is left to finish on
/// its own, as Python's `asyncio.to_thread` leaves its thread.
pub async fn verify_webhook<F>(
    channel_name: &str,
    webhook_secret: Option<&str>,
    secrets: &dyn SecretLookup,
    raw_body: Option<&[u8]>,
    headers: &[(String, String)],
    timeout: Duration,
    verify: F,
) -> Result<(), WebhookRefusal>
where
    F: FnOnce(&[u8], &[(String, String)], &str) -> bool + Send + 'static,
{
    let secret = match webhook_secret {
        Some(configured) => match configured.strip_prefix(SECRET_REFERENCE) {
            Some(name) => secrets
                .resolve(name)
                .ok_or_else(|| WebhookRefusal::SecretNotConfigured(channel_name.to_owned()))?,
            None => configured.to_owned(),
        },
        None => String::new(),
    };
    let body = raw_body.ok_or(WebhookRefusal::RawBodyMissing)?.to_vec();
    let headers = headers.to_vec();
    let check = tokio::task::spawn_blocking(move || verify(&body, &headers, &secret));
    match tokio::time::timeout(timeout, check).await {
        Ok(Ok(true)) => Ok(()),
        _ => Err(WebhookRefusal::VerificationFailed(channel_name.to_owned())),
    }
}

/// Slack's `v0` request signature: HMAC-SHA256 of `v0:{timestamp}:{body}` with the
/// signing secret, from a request no more than [`SLACK_REPLAY_WINDOW`] from `now`.
///
/// The caller passes Python's effective secret: the channel's webhook secret or, when that
/// is empty, the adapter's `signing_secret` (`slack.py`: `secret or self._signing_secret`).
/// An empty effective secret refuses.
pub fn verify_slack(
    payload: &[u8],
    headers: &[(String, String)],
    signing_secret: &str,
    now: SystemTime,
) -> bool {
    if signing_secret.is_empty() {
        return false;
    }
    let (Some(timestamp), Some(signature)) = (
        present(headers, "x-slack-request-timestamp"),
        present(headers, "x-slack-signature"),
    ) else {
        return false;
    };
    let Some(sent) = python_float(timestamp) else {
        return false;
    };
    if !sent.is_finite() || (unix_seconds(now) - sent).abs() > SLACK_REPLAY_WINDOW.as_secs_f64() {
        return false;
    }
    if std::str::from_utf8(payload).is_err() {
        return false;
    }
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(signing_secret.as_bytes()) else {
        return false;
    };
    mac.update(format!("v0:{timestamp}:").as_bytes());
    mac.update(payload);
    let expected = format!("v0={}", hex::encode(mac.finalize().into_bytes()));
    same(expected.as_bytes(), signature.as_bytes())
}

/// Twilio's request signature: base64 HMAC-SHA1 of the webhook URL followed by each form
/// parameter's name and value, sorted by name. A repeated name keeps its last value and a
/// blank value counts, as `dict(parse_qsl(..., keep_blank_values=True))` does. The URL is
/// the configured one, else `x-original-url`, else `x-gobby-webhook-url`.
///
/// The caller passes Python's effective token: the channel's webhook secret or, when that
/// is empty, the adapter's `auth_token` (`sms.py`: `secret or self._auth_token`). An empty
/// effective token refuses.
pub fn verify_twilio(
    payload: &[u8],
    headers: &[(String, String)],
    auth_token: &str,
    webhook_url: Option<&str>,
) -> bool {
    if auth_token.is_empty() {
        return false;
    }
    let Some(signature) = present(headers, "x-twilio-signature") else {
        return false;
    };
    let Some(url) = webhook_url
        .filter(|url| !url.is_empty())
        .or_else(|| present(headers, "x-original-url"))
        .or_else(|| present(headers, "x-gobby-webhook-url"))
    else {
        tracing::warn!(
            "SMS webhook verification failed: no webhook_url configured and no URL headers \
             present. Set webhook_url in channel config for reliable signature verification."
        );
        return false;
    };
    if std::str::from_utf8(payload).is_err() {
        return false;
    }
    let params: BTreeMap<String, String> = form_urlencoded::parse(payload).into_owned().collect();
    let Ok(mut mac) = Hmac::<Sha1>::new_from_slice(auth_token.as_bytes()) else {
        return false;
    };
    mac.update(url.as_bytes());
    for (name, value) in &params {
        mac.update(name.as_bytes());
        mac.update(value.as_bytes());
    }
    let expected = STANDARD.encode(mac.finalize().into_bytes());
    same(expected.as_bytes(), signature.as_bytes())
}

/// Telegram's webhook secret token: `x-telegram-bot-api-secret-token` equals the secret.
pub fn verify_telegram(headers: &[(String, String)], secret: &str) -> bool {
    present(headers, "x-telegram-bot-api-secret-token")
        .is_some_and(|token| same(token.as_bytes(), secret.as_bytes()))
}

/// Discord's interaction signature: Ed25519 over the timestamp followed by the body, with
/// the application's hex public key.
pub fn verify_discord(payload: &[u8], headers: &[(String, String)], public_key_hex: &str) -> bool {
    let (Some(signature), Some(timestamp)) = (
        present(headers, "x-signature-ed25519"),
        present(headers, "x-signature-timestamp"),
    ) else {
        return false;
    };
    let (Some(key), Some(signature)) = (from_hex(public_key_hex), from_hex(signature)) else {
        return false;
    };
    let mut signed = Vec::with_capacity(timestamp.len() + payload.len());
    signed.extend_from_slice(timestamp.as_bytes());
    signed.extend_from_slice(payload);
    UnparsedPublicKey::new(&ED25519, key)
        .verify(&signed, &signature)
        .is_ok()
}

/// The first header with this name in any case, when it has a value.
fn present<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
        .filter(|value| !value.is_empty())
}

/// Python's `float(text)` for ASCII text: surrounding whitespace is ignored and `_` may
/// separate digits.
fn python_float(text: &str) -> Option<f64> {
    let chars: Vec<char> = text.trim().chars().collect();
    let mut plain = String::with_capacity(chars.len());
    for (index, &current) in chars.iter().enumerate() {
        if current == '_' {
            let digit_before = index
                .checked_sub(1)
                .and_then(|before| chars.get(before))
                .is_some_and(char::is_ascii_digit);
            let digit_after = chars.get(index + 1).is_some_and(char::is_ascii_digit);
            if !(digit_before && digit_after) {
                return None;
            }
        } else {
            plain.push(current);
        }
    }
    plain.parse().ok()
}

/// `bytes.fromhex(text)`: pairs of hex digits, with ASCII whitespace allowed between pairs
/// but not inside one.
fn from_hex(text: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(text.len() / 2);
    let mut digits = text.bytes();
    while let Some(first) = digits.next() {
        if matches!(first, b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r') {
            continue;
        }
        let high = hex_digit(first)?;
        let low = hex_digit(digits.next()?)?;
        bytes.push((high << 4) | low);
    }
    Some(bytes)
}

fn hex_digit(byte: u8) -> Option<u8> {
    char::from(byte)
        .to_digit(16)
        .and_then(|digit| u8::try_from(digit).ok())
}

/// Equal bytes, compared in time independent of where they differ.
fn same(left: &[u8], right: &[u8]) -> bool {
    left.ct_eq(right).into()
}

/// Seconds since the Unix epoch, negative before it.
fn unix_seconds(at: SystemTime) -> f64 {
    match at.duration_since(UNIX_EPOCH) {
        Ok(since) => since.as_secs_f64(),
        Err(before) => -before.duration().as_secs_f64(),
    }
}
