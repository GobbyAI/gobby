pub mod catalog;
pub mod coordinator;
mod stage;

pub use stage::{resolve_target, stage, stage_and_record};

use std::sync::Arc;

use gobby_core::{
    config::QdrantConfig,
    embedding_generation::{CollectionRebuildSeam, SwitchJournal},
    postgres_pool::Pool,
};
use gobby_runtime::secrets::SecretStore;

use crate::host::AiHost;
use coordinator::{SwitchRun, SwitchRunInput, SwitchRunner};

/// Dormant orchestration boundary. Both projection owners are required.
pub struct NativeSwitchRunner;

impl NativeSwitchRunner {
    pub fn new(
        _pool: Arc<Pool>,
        _secrets: Arc<SecretStore>,
        _host: Arc<dyn AiHost>,
        _qdrant: QdrantConfig,
        _memory: Arc<dyn CollectionRebuildSeam>,
        _tools: Arc<dyn CollectionRebuildSeam>,
    ) -> Self {
        Self
    }
}

impl SwitchRunner for NativeSwitchRunner {
    fn run(&self, _input: SwitchRunInput) -> SwitchRun<'_> {
        Box::pin(async { Err("Embedding switch runner unavailable".into()) })
    }
}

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
