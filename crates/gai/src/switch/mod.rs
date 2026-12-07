pub mod catalog;
pub mod coordinator;

use chrono::{DateTime, Utc};
use gobby_core::embedding_generation::SwitchJournal;

use crate::{config::EmbeddingBinding, host::AiHost};
use coordinator::SwitchControl;

/// Inputs for selecting a target provider and its concrete model.
pub struct StageRequest<'a> {
    pub catalog_key: &'a str,
    pub provider: Option<&'a str>,
    pub api_base: Option<&'a str>,
    pub model: Option<&'a str>,
}

/// Stage diagnostics are categories and never contain remote response data.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StageError {
    Unavailable,
    UnsupportedProvider,
    UnsupportedApi,
    InvalidModel,
    NoLoadedModel,
    MultipleLoadedModels,
    InvalidResponse,
    ProviderSetup,
    DimensionMismatch,
    SemanticSmoke,
}

impl std::fmt::Display for StageError {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(output, "{self:?}")
    }
}

impl std::error::Error for StageError {}

#[derive(Debug, Eq, PartialEq)]
pub enum StageOutcome {
    Building(Box<SwitchJournal>),
    Aborted,
}

pub async fn resolve_target(
    _request: StageRequest<'_>,
    _binding: &EmbeddingBinding,
    _host: &dyn AiHost,
    _now: DateTime<Utc>,
    _run_suffix: &str,
) -> Result<SwitchJournal, StageError> {
    Err(StageError::Unavailable)
}

pub async fn stage(
    _journal: SwitchJournal,
    _binding: &EmbeddingBinding,
    _host: &dyn AiHost,
    _control: &SwitchControl,
) -> Result<StageOutcome, StageError> {
    Err(StageError::Unavailable)
}
