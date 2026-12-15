mod build;
pub mod catalog;
pub mod coordinator;
mod flip;
mod routes;
mod runner;
mod stage;

pub use routes::{AI_EMBEDDING_SWITCH, EmbeddingSwitchFamily, SwitchRouteInputs};
pub use runner::NativeSwitchRunner;
pub use stage::{resolve_target, stage, stage_and_record};

/// A captured provider credential belongs to the configured HTTP(S) origin.
fn provider_key_for<'a>(
    binding: &'a crate::config::EmbeddingBinding,
    target: &str,
) -> Result<Option<&'a str>, StageError> {
    let Some(key) = binding.api_key.as_deref().filter(|key| !key.is_empty()) else {
        return Ok(None);
    };
    let configured = binding.api_base.as_deref().and_then(provider_origin);
    if configured.is_none() || configured != provider_origin(target) {
        return Err(StageError::CredentialOriginMismatch);
    }
    Ok(Some(key))
}

fn provider_origin(endpoint: &str) -> Option<url::Origin> {
    let url = url::Url::parse(endpoint).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    Some(url.origin())
}

use gobby_core::embedding_generation::SwitchJournal;

/// Inputs for selecting a target provider and its concrete model.
pub struct StageRequest<'a> {
    pub catalog_key: &'a str,
    pub provider: Option<&'a str>,
    pub api_base: Option<&'a str>,
    pub model: Option<&'a str>,
}

/// Switch diagnostics omit remote response data and credentials.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StageError {
    Unavailable,
    CredentialOriginMismatch,
    UnsupportedProvider,
    /// Location is a validated configured origin or a fixed label.
    ProviderDetectionFailed(String),
    UnsupportedApi,
    InvalidModel,
    NoLoadedModel,
    MultipleLoadedModels,
    LmStudioLoadedModelCount(usize),
    InvalidResponse,
    ProviderSetup,
    DimensionMismatch,
    SemanticSmoke,
}

impl std::fmt::Display for StageError {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ProviderDetectionFailed(location) => write!(
                output,
                "Cannot identify the embedding server at {location}; pass --provider explicitly."
            ),
            _ => write!(output, "{self:?}"),
        }
    }
}

impl std::error::Error for StageError {}

#[derive(Debug, Eq, PartialEq)]
pub enum StageOutcome {
    Building(Box<SwitchJournal>),
    Aborted,
}
