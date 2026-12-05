//! The AI configuration snapshot read from the active configuration state, and the secret
//! source that resolves its credentials.

use std::fmt;

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::{SecretError, SecretStore};

/// Where the AI family reads sealed and named secrets.
pub trait SecretSource: Send + Sync {
    fn open_sealed<'a>(
        &'a self,
        token: &'a str,
        aad: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>>;
    fn secret<'a>(&'a self, name: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>>;
}

impl SecretSource for SecretStore {
    fn open_sealed<'a>(
        &'a self,
        token: &'a str,
        aad: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        Box::pin(SecretStore::open_sealed(self, token, aad))
    }

    fn secret<'a>(&'a self, name: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        Box::pin(SecretStore::secret(self, name))
    }
}

/// The decision kinds, in Python's `DECISION_KINDS` order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DecisionKind {
    Choice,
    Noul,
    Score,
    Box,
}

impl DecisionKind {
    pub const ALL: [DecisionKind; 4] = [
        DecisionKind::Choice,
        DecisionKind::Noul,
        DecisionKind::Score,
        DecisionKind::Box,
    ];
}

/// The fields of Python's `_decision_route`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecisionRoute {
    Available {
        provider: String,
        wire_api: String,
        model: String,
        max_input_tokens: u32,
    },
    Unavailable {
        reason: String,
    },
}

/// A configuration the snapshot cannot use. No variant carries a credential value.
#[derive(Debug)]
pub enum ConfigError {
    Unavailable,
    Database(Box<dyn std::error::Error + Send + Sync>),
    Invalid(Vec<ConfigViolation>),
}

/// One invalid key: the dotted configuration key and Python's validator text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigViolation {
    pub key: String,
    pub message: String,
}

/// The resolved embedding endpoint.
#[derive(Clone, PartialEq, Eq)]
pub struct EmbeddingBinding {
    pub model: String,
    pub api_base: Option<String>,
    pub api_key: Option<String>,
    pub dim: u32,
    pub query_prefix: Option<String>,
}

/// Prints whether the key and the API base are set, never their values: the API base can carry
/// credentials in its userinfo or query.
impl fmt::Debug for EmbeddingBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let api_key = self.api_key.as_ref().map(|_| "[redacted]");
        let api_base = self.api_base.as_ref().map(|_| "[redacted]");
        f.debug_struct("EmbeddingBinding")
            .field("model", &self.model)
            .field("api_base", &api_base)
            .field("api_key", &api_key)
            .field("dim", &self.dim)
            .field("query_prefix", &self.query_prefix)
            .finish()
    }
}

/// An embedding binding that cannot be resolved. `key` names the configuration key, never its
/// value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BindingError {
    Unavailable,
    Unresolved { key: String },
}

/// The AI configuration of one active-state revision.
#[derive(Debug)]
pub struct AiConfigSnapshot {
    revision: i64,
}

impl AiConfigSnapshot {
    pub fn from_active(_active: ActiveState, _deployment_token: &str) -> Result<Self, ConfigError> {
        Err(ConfigError::Unavailable)
    }

    /// Reads the active state once and builds the snapshot from it.
    pub async fn capture(
        _pool: &Pool,
        _deployment_token: &str,
    ) -> Result<Option<Self>, ConfigError> {
        Ok(None)
    }

    pub async fn embedding_binding(
        &self,
        _secrets: &dyn SecretSource,
    ) -> Result<EmbeddingBinding, BindingError> {
        Err(BindingError::Unavailable)
    }

    pub fn revision(&self) -> i64 {
        self.revision
    }

    pub fn decision_route(&self, _kind: DecisionKind) -> DecisionRoute {
        DecisionRoute::Unavailable {
            reason: String::new(),
        }
    }
}
