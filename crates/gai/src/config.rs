//! The AI configuration snapshot read from the active configuration state, and the secret
//! source that resolves its credentials.

mod generation;
mod snapshot;

pub use generation::{GenerationBudgets, GenerationCandidate, GenerationEndpoint};
pub(crate) use snapshot::{DecisionEndpoint, DecisionIdentity, DecisionWire};

use std::collections::BTreeMap;
use std::fmt;

use gobby_core::config::embedding_keys;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_runtime::config::{ActiveState, active_state};
use gobby_runtime::json::Json;
use gobby_runtime::secrets::{SecretError, SecretStore};

use snapshot::{Reference, field, text, unsigned};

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

/// Why the active state could not be read, in fixed text only: a driver's or the parser's
/// message can quote the stored state, a credential included.
#[derive(Debug, PartialEq, Eq)]
enum StateReadError {
    Malformed { line: usize, column: usize },
    Unreadable,
}

impl fmt::Display for StateReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StateReadError::Malformed { line, column } => write!(
                f,
                "the stored active configuration state is malformed at line {line}, column {column}"
            ),
            StateReadError::Unreadable => {
                f.write_str("the active configuration state could not be read")
            }
        }
    }
}

impl std::error::Error for StateReadError {}

/// Replaces an `active_state` failure with its fixed category, dropping the cause.
fn state_read_error(error: &(dyn std::error::Error + Send + Sync + 'static)) -> ConfigError {
    let category = match error.downcast_ref::<serde_json::Error>() {
        Some(parse) => StateReadError::Malformed {
            line: parse.line(),
            column: parse.column(),
        },
        None => StateReadError::Unreadable,
    };
    ConfigError::Database(Box::new(category))
}

#[cfg(test)]
#[path = "config/tests.rs"]
mod tests;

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

/// The AI configuration of one active-state revision: the validated `ai` and `voice` trees,
/// and every secret reference with the sealed binding of that same revision.
pub struct AiConfigSnapshot {
    revision: i64,
    deployment_token: String,
    tree: Json,
    references: BTreeMap<String, Reference>,
    literals: BTreeMap<String, String>,
}

/// Prints the revision only: the tree and the bindings can carry credentials.
impl fmt::Debug for AiConfigSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AiConfigSnapshot")
            .field("revision", &self.revision)
            .finish_non_exhaustive()
    }
}

impl AiConfigSnapshot {
    /// Whether a key feeds this subscriber's configuration snapshot.
    pub fn reads_key(key: &str) -> bool {
        snapshot::reads_key(key)
    }

    pub fn from_active(active: ActiveState, deployment_token: &str) -> Result<Self, ConfigError> {
        let revision = active.revision;
        let parts = snapshot::parts(active)?;
        Ok(Self {
            revision,
            deployment_token: deployment_token.to_owned(),
            tree: parts.tree,
            references: parts.references,
            literals: parts.literals,
        })
    }

    /// Reads the active state once and builds the snapshot from it.
    pub async fn capture(pool: &Pool, deployment_token: &str) -> Result<Option<Self>, ConfigError> {
        match active_state(pool, deployment_token).await {
            Ok(Some(active)) => Self::from_active(active, deployment_token).map(Some),
            Ok(None) => Ok(None),
            Err(error) => Err(state_read_error(&*error)),
        }
    }

    /// The embedding endpoint, its key opened from this revision's sealed binding.
    pub async fn embedding_binding(
        &self,
        secrets: &dyn SecretSource,
    ) -> Result<EmbeddingBinding, BindingError> {
        let embeddings = field(&self.tree, "embeddings");
        let (Some(model), Some(dim)) = (
            text(field(embeddings, "model")),
            unsigned(field(embeddings, "dim")),
        ) else {
            return Err(BindingError::Unavailable);
        };
        Ok(EmbeddingBinding {
            model: model.to_owned(),
            api_base: text(field(embeddings, "api_base")).map(str::to_owned),
            api_key: self
                .secret_value(embedding_keys::AI_API_KEY, secrets)
                .await?,
            dim,
            query_prefix: text(field(embeddings, "query_prefix")).map(str::to_owned),
        })
    }

    /// Whether a non-empty key is configured, from the snapshot's own maps; never reads or
    /// opens a secret. Mirrors Python's `bool(api_key)`.
    pub(crate) fn has_secret_value(&self, key: &str) -> bool {
        self.references.contains_key(key)
            || self
                .literals
                .get(key)
                .is_some_and(|literal| !literal.is_empty())
    }

    /// A secret-reference key's value: a literal as stored, a reference opened from its own
    /// sealed binding with the binding's AAD. A reference never falls back to a named secret.
    async fn secret_value(
        &self,
        key: &str,
        secrets: &dyn SecretSource,
    ) -> Result<Option<String>, BindingError> {
        if let Some(literal) = self.literals.get(key) {
            return Ok(Some(literal.clone()));
        }
        let Some(reference) = self.references.get(key) else {
            return Ok(None);
        };
        let unresolved = || BindingError::Unresolved {
            key: key.to_owned(),
        };
        let binding = reference
            .binding
            .as_ref()
            .filter(|binding| binding.reference == reference.reference)
            .ok_or_else(unresolved)?;
        let sealed = binding.sealed.as_deref().ok_or_else(unresolved)?;
        let aad = format!(
            "config-binding:{}:{key}:{}",
            self.deployment_token, binding.fingerprint
        );
        let plaintext = secrets
            .open_sealed(sealed, aad.as_bytes())
            .await
            .map_err(|_| unresolved())?;
        String::from_utf8(plaintext)
            .map(Some)
            .map_err(|_| unresolved())
    }

    pub fn revision(&self) -> i64 {
        self.revision
    }

    pub(crate) fn model_metadata_aliases(&self) -> BTreeMap<(String, String), String> {
        let Json::Array(aliases) = field(field(&self.tree, "ai"), "model_metadata_aliases") else {
            return BTreeMap::new();
        };
        aliases
            .iter()
            .filter_map(|entry| {
                let provider = text(field(entry, "provider"))?.trim();
                let model = text(field(entry, "provider_model_id"))?.trim();
                let target = text(field(entry, "openrouter_model_id"))?.trim();
                if provider.is_empty() || model.is_empty() || target.is_empty() {
                    return None;
                }
                let fold = gobby_core::casefold::casefold;
                Some(((fold(provider), fold(model)), target.to_owned()))
            })
            .collect()
    }

    pub fn decision_route(&self, kind: DecisionKind) -> DecisionRoute {
        snapshot::decision_route(field(field(&self.tree, "ai"), "decisions"), kind)
    }
}
