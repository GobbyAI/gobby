//! Teams webhook verification, a port of `TeamsAdapter.verify_webhook`
//! (`src/gobby/communications/adapters/teams.py`). Behavior lands with the GREEN order.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde_json::Value;

use crate::adapter::AdapterCall;

/// Where the Bot Framework publishes its signing keys.
pub const TEAMS_KEYS_URL: &str = "https://login.botframework.com/v1/.well-known/keys";

/// How long one fetch of the key set may take.
pub const TEAMS_KEYS_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a fetched key set is used.
pub const TEAMS_KEYS_LIFETIME: Duration = Duration::from_secs(300);

/// How long after a fetch an unknown key ID cannot cause another.
pub const TEAMS_KEYS_COOLDOWN: Duration = Duration::from_secs(30);

/// Fetches the JSON key set at [`TEAMS_KEYS_URL`].
pub trait TeamsKeySource: Send + Sync {
    fn fetch(&self) -> AdapterCall<'_, Value>;
}

/// Verifies the webhooks of one Teams channel.
pub struct TeamsWebhookVerifier;

impl TeamsWebhookVerifier {
    /// A verifier for the bot `app_id`, which fetches no keys until a webhook needs one.
    pub fn new(_app_id: &str, _source: Arc<dyn TeamsKeySource>) -> Self {
        Self
    }

    /// Whether the Bot Framework signed this request for this bot.
    pub async fn verify(
        &self,
        _payload: &[u8],
        _headers: &[(String, String)],
        _now: SystemTime,
    ) -> bool {
        false
    }
}
