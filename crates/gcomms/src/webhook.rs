//! Webhook signature verification. It ports the verification half of Python's
//! `InboundRouter.handle_webhook` (`src/gobby/communications/inbound.py`) with
//! `verify_webhook_with_timeout` (`webhook_verification.py`), and each platform's
//! `verify_webhook`: Slack, Twilio SMS, Telegram and Discord.
//!
//! Python receives every webhook until COMMS-2 activates, so nothing calls this yet.

use std::time::{Duration, SystemTime};

use crate::adapter::SecretLookup;

/// How long a verifier may run (Python's `_WEBHOOK_VERIFICATION_TIMEOUT_SECONDS`).
pub const WEBHOOK_VERIFICATION_TIMEOUT: Duration = Duration::from_secs(5);

/// How far a Slack request timestamp may stray from now (`slack.py`: `60 * 5`).
pub const SLACK_REPLAY_WINDOW: Duration = Duration::from_secs(5 * 60);

/// Why a pushed webhook was refused before its payload was read. The text never carries
/// a secret or the payload.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WebhookRefusal {
    /// The channel's `$secret:` reference names no stored secret.
    #[error("Webhook secret for channel '{0}' is not configured")]
    SecretNotConfigured(String),
    /// The exact bytes the platform signed are unavailable.
    #[error("raw_body must be provided for webhook signature verification")]
    RawBodyMissing,
    /// The verifier refused the request, timed out or failed.
    #[error("Webhook signature verification failed for channel '{0}'")]
    VerificationFailed(String),
}

/// Check a pushed webhook before its payload is read (RED skeleton: accepts everything).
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
    let _ = (
        channel_name,
        webhook_secret,
        secrets,
        raw_body,
        headers,
        timeout,
        verify,
    );
    Ok(())
}

/// Slack's `v0` request signature (RED skeleton: refuses everything).
pub fn verify_slack(
    payload: &[u8],
    headers: &[(String, String)],
    signing_secret: &str,
    now: SystemTime,
) -> bool {
    let _ = (payload, headers, signing_secret, now);
    false
}

/// Twilio's request signature (RED skeleton: refuses everything).
pub fn verify_twilio(
    payload: &[u8],
    headers: &[(String, String)],
    auth_token: &str,
    webhook_url: Option<&str>,
) -> bool {
    let _ = (payload, headers, auth_token, webhook_url);
    false
}

/// Telegram's webhook secret token (RED skeleton: refuses everything).
pub fn verify_telegram(headers: &[(String, String)], secret: &str) -> bool {
    let _ = (headers, secret);
    false
}

/// Discord's Ed25519 interaction signature (RED skeleton: refuses everything).
pub fn verify_discord(payload: &[u8], headers: &[(String, String)], public_key_hex: &str) -> bool {
    let _ = (payload, headers, public_key_hex);
    false
}
