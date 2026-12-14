mod build;
pub mod catalog;
pub mod coordinator;
mod flip;
mod runner;
mod stage;

pub use runner::NativeSwitchRunner;
pub use stage::{resolve_target, stage, stage_and_record};

use gobby_core::embedding_generation::SwitchJournal;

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
