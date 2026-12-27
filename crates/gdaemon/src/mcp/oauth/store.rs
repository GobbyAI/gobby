//! Compatibility with Python's encrypted OAuth row and advisory lock.

use std::time::Duration;

use gobby_core::postgres_pool::{DedicatedSession, TransactionError};
use gobby_runtime::secret_write;
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::{OAuthError, OAuthService, OAuthTarget};

const LOCK_TIMEOUT: Duration = Duration::from_secs(30);
const REFRESH_LEAD_SECONDS: f64 = 600.0;
const MAX_BACKOFF_SECONDS: f64 = 900.0;
const MAX_RECORD_BYTES: usize = 256 * 1024;

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct Record {
    pub(super) tokens: Option<Token>,
    pub(super) client: Option<Registration>,
    pub(super) expires_at: Option<f64>,
    pub(super) metadata: Option<Metadata>,
    pub(super) resource: Option<Resource>,
    pub(super) issuer: Option<String>,
    pub(super) retry_not_before: Option<f64>,
    pub(super) retry_attempt: u32,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Token {
    pub(super) access_token: String,
    pub(super) token_type: String,
    pub(super) refresh_token: Option<String>,
    pub(super) expires_in: Option<u64>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Registration {
    pub(super) client_id: String,
    pub(super) client_secret: Option<String>,
    pub(super) redirect_uris: Vec<String>,
    pub(super) token_endpoint_auth_method: Option<String>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Metadata {
    pub(super) issuer: String,
    pub(super) authorization_endpoint: String,
    pub(super) token_endpoint: String,
    pub(super) registration_endpoint: Option<String>,
    #[serde(default)]
    pub(super) code_challenge_methods_supported: Option<Vec<String>>,
    #[serde(default)]
    pub(super) token_endpoint_auth_methods_supported: Option<Vec<String>>,
    #[serde(default)]
    pub(super) authorization_response_iss_parameter_supported: Option<bool>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Resource {
    pub(super) resource: String,
    pub(super) authorization_servers: Option<Vec<String>>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

impl Record {
    pub(super) fn refresh_ready(&self, now: f64) -> bool {
        self.retry_not_before.is_none_or(|retry| retry <= now)
            && self
                .expires_at
                .is_some_and(|expiry| expiry <= now + REFRESH_LEAD_SECONDS)
    }

    pub(super) fn replace_tokens(&mut self, tokens: Token, now: f64, keep_refresh: bool) {
        let mut tokens = tokens;
        if keep_refresh
            && tokens.refresh_token.is_none()
            && let Some(previous) = &mut self.tokens
        {
            tokens.refresh_token = previous.refresh_token.take();
        }
        self.expires_at = tokens.expires_in.map(|seconds| now + seconds as f64);
        self.tokens = Some(tokens);
        self.retry_attempt = 0;
        self.retry_not_before = None;
    }

    pub(super) fn backoff(&mut self, retry_after: Option<f64>, now: f64) {
        self.retry_attempt = self.retry_attempt.saturating_add(1);
        let delay = retry_after.unwrap_or_else(|| {
            let exponent = self.retry_attempt.saturating_sub(1).min(8);
            let span = (5.0 * f64::from(1_u16 << exponent)).min(MAX_BACKOFF_SECONDS);
            span * rand::thread_rng().gen_range(0.5..=1.0)
        });
        self.retry_not_before = Some(now + delay);
    }
}

pub(super) fn retry_delay(value: &str, now: f64) -> Option<f64> {
    let value = value.trim();
    let seconds = value.parse::<f64>().ok().or_else(|| {
        chrono::DateTime::parse_from_rfc2822(value)
            .ok()
            .map(|date| date.timestamp() as f64 - now)
    })?;
    seconds
        .is_finite()
        .then_some(seconds.clamp(0.0, MAX_BACKOFF_SECONDS))
}

impl OAuthTarget {
    pub(super) fn record_name(&self) -> String {
        let identity = format!("{}\n{}\n{}", self.project, self.server, self.configured_url);
        format!("mcp_oauth_{:x}", Sha256::digest(identity.as_bytes()))
    }
}

pub(super) async fn load_record(
    secrets: &gobby_runtime::secrets::SecretStore,
    target: &OAuthTarget,
) -> Result<Record, OAuthError> {
    let value = secrets
        .secret_scoped(&target.record_name(), Some(target.project))
        .await
        .map_err(|_| OAuthError::Storage)?;
    decode_record(value)
}

pub(super) fn decode_record(value: Option<String>) -> Result<Record, OAuthError> {
    match value {
        Some(value) if value.len() <= MAX_RECORD_BYTES => {
            serde_json::from_str(&value).map_err(|_| OAuthError::Storage)
        }
        Some(_) => Err(OAuthError::Storage),
        None => Ok(Record::default()),
    }
}

impl OAuthService {
    pub(super) async fn load(&self, target: &OAuthTarget) -> Result<Record, OAuthError> {
        load_record(&self.secrets, target).await
    }

    pub(super) async fn save(
        &self,
        target: &OAuthTarget,
        record: &Record,
    ) -> Result<(), OAuthError> {
        if let Some(lease) = &self.cli_lease {
            lease.verify().await?;
        }
        let name = target.record_name();
        let encoded = serde_json::to_string(record).map_err(|_| OAuthError::Storage)?;
        if encoded.len() > MAX_RECORD_BYTES {
            return Err(OAuthError::Storage);
        }
        let authority = self
            .pool
            .capture_fence_for(&self.fence)
            .ok_or(OAuthError::StaleLease)?;
        authority
            .scope(self.pool.fenced_transaction(None, async |tx| {
                secret_write::set_scoped(
                    tx,
                    &self.secrets,
                    &name,
                    &encoded,
                    "general",
                    None,
                    Some(target.project),
                )
                .await
                .map_err(|_| OAuthError::Storage)
            }))
            .await
    }

    pub(super) async fn ensure_authority(&self) -> Result<(), OAuthError> {
        if let Some(lease) = &self.cli_lease {
            lease.verify().await?;
        }
        let authority = self
            .pool
            .capture_fence_for(&self.fence)
            .ok_or(OAuthError::StaleLease)?;
        authority
            .scope(self.pool.fenced_transaction(None, async |_| Ok(())))
            .await
    }

    /// Drop discards the lock session, so the session lock cannot return to the pool.
    pub(super) async fn lock_identity(
        &self,
        target: &OAuthTarget,
    ) -> Result<DedicatedSession, OAuthError> {
        let name = target.record_name();
        let digest = Sha256::digest(name.as_bytes());
        let mut key = [0; 8];
        key.copy_from_slice(&digest[..8]);
        let key = i64::from_be_bytes(key);
        let session = self
            .pool
            .dedicated_session()
            .await
            .map_err(|_| OAuthError::Storage)?;
        tokio::time::timeout(
            LOCK_TIMEOUT,
            session.query("SELECT pg_advisory_lock($1)", &[&key]),
        )
        .await
        .map_err(|_| OAuthError::LockTimeout)?
        .map_err(|_| OAuthError::Storage)?;
        Ok(session)
    }
}

impl From<TransactionError> for OAuthError {
    fn from(value: TransactionError) -> Self {
        match value {
            TransactionError::Stale(_) | TransactionError::Unfenced => Self::StaleLease,
            _ => Self::Storage,
        }
    }
}
