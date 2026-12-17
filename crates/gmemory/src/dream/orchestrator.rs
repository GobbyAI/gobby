use std::time::Duration;

use serde_json::{Value, json};
use uuid::Uuid;

use super::{DreamPlanner, DreamStore, DreamStoreError, DreamVectors};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DreamScope {
    Global,
    Project(Uuid),
    ProjectAndGlobal(Uuid),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DreamSweepMode {
    Apply,
    DryRun,
    Inventory,
}

pub struct DreamSweepOptions {
    pub scope: DreamScope,
    pub mode: DreamSweepMode,
    pub memory_type: Option<String>,
    pub skip_consolidation: bool,
}

pub struct DreamSweepConfig {
    pub redream_after: Duration,
    pub batch_size: usize,
    pub batch_max_chars: usize,
    pub dry_run_max_candidates: Option<usize>,
    pub prompt_path: String,
    pub max_tokens: Option<u32>,
    pub min_action_confidence: f64,
    pub min_delete_confidence: f64,
    pub min_rescope_confidence: f64,
    pub evidence_top_k: usize,
    pub evidence_fetch_limit: usize,
    pub evidence_channel_timeout: Duration,
    pub evidence_phase_timeout: Duration,
    pub evidence_retry_attempts: usize,
    pub work_unit_timeout: Duration,
    pub max_runtime: Option<Duration>,
}

impl Default for DreamSweepConfig {
    fn default() -> Self {
        Self {
            redream_after: Duration::from_secs(20 * 3600),
            batch_size: 25,
            batch_max_chars: 100_000,
            dry_run_max_candidates: Some(1000),
            prompt_path: String::from("memory/dream"),
            max_tokens: None,
            min_action_confidence: 0.72,
            min_delete_confidence: 0.85,
            min_rescope_confidence: 0.85,
            evidence_top_k: 5,
            evidence_fetch_limit: 20,
            evidence_channel_timeout: Duration::from_secs(30),
            evidence_phase_timeout: Duration::from_secs(210),
            evidence_retry_attempts: 3,
            work_unit_timeout: Duration::from_secs(1500),
            max_runtime: Some(Duration::from_secs(14_400)),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DreamSweepError {
    #[error(transparent)]
    Store(#[from] DreamStoreError),
    #[error("invalid dream prompt: {0}")]
    Prompt(String),
    #[error("dream planner failed: {0:?}")]
    Planner(Vec<String>),
}

#[derive(Debug)]
pub struct DreamSweepResult {
    pub summary: Value,
    pub plan: Value,
}

pub struct DreamSweep<'a, P> {
    store: &'a DreamStore,
    _planner: &'a P,
    _vectors: Option<&'a dyn DreamVectors>,
}

impl<'a, P: DreamPlanner> DreamSweep<'a, P> {
    pub fn new(store: &'a DreamStore, planner: &'a P) -> Self {
        Self {
            store,
            _planner: planner,
            _vectors: None,
        }
    }

    pub fn with_vectors(mut self, vectors: &'a dyn DreamVectors) -> Self {
        self._vectors = Some(vectors);
        self
    }

    pub async fn run(
        &self,
        run_id: Uuid,
        _options: &DreamSweepOptions,
        _config: &DreamSweepConfig,
    ) -> Result<DreamSweepResult, DreamSweepError> {
        if self.store.get(run_id).await?.is_none() {
            return Err(DreamStoreError::UnknownRun(run_id).into());
        }
        Ok(DreamSweepResult {
            summary: json!({}),
            plan: json!({"actions": []}),
        })
    }
}
