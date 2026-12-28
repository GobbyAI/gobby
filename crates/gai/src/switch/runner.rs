use std::{collections::BTreeMap, future::Future, pin::Pin, sync::Arc};

use chrono::Utc;
use gobby_core::{
    config::{EmbeddingConfig, QdrantConfig},
    embedding_generation::{
        CollectionNameResolver, CollectionRebuildSeam, EmbeddingGenerationSnapshot,
        EmbeddingGenerationState, ProjectionSourceKind, SwitchJournal, SwitchPhase,
    },
    postgres_pool::{FenceCapture, Pool, TransactionError},
    project_fence::ProjectWriteFence,
};
use gobby_runtime::{embedding_switch::EmbeddingSwitchJournal, secrets::SecretStore};
use tokio::time::Instant;

use super::{
    StageOutcome,
    coordinator::{SwitchRun, SwitchRunInput, SwitchRunner},
    stage_and_record,
};
use crate::{config::EmbeddingBinding, host::AiHost};

const JOURNAL_KEY: &str = "ai.embeddings.switch_run";
type StoreCheck = Arc<
    dyn Fn(SwitchPhase) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> + Send + Sync,
>;

/// Dormant switch orchestration with one projection owner for each active kind.
pub struct NativeSwitchRunner {
    pub(super) pool: Arc<Pool>,
    pub(super) state: EmbeddingGenerationState,
    secrets: Arc<SecretStore>,
    host: Arc<dyn AiHost>,
    qdrant: QdrantConfig,
    memory: Arc<dyn CollectionRebuildSeam>,
    tools: Arc<dyn CollectionRebuildSeam>,
    store_write_check: Option<StoreCheck>,
}

impl NativeSwitchRunner {
    pub fn new(
        pool: Arc<Pool>,
        secrets: Arc<SecretStore>,
        host: Arc<dyn AiHost>,
        qdrant: QdrantConfig,
        memory: Arc<dyn CollectionRebuildSeam>,
        tools: Arc<dyn CollectionRebuildSeam>,
    ) -> Self {
        Self {
            state: EmbeddingGenerationState::new(pool.clone()),
            pool,
            secrets,
            host,
            qdrant,
            memory,
            tools,
            store_write_check: None,
        }
    }

    /// Install the serving deployment's authority check for collection and alias operations.
    #[must_use]
    pub fn with_store_write_check<F>(
        mut self,
        check: impl Fn(SwitchPhase) -> F + Send + Sync + 'static,
    ) -> Self
    where
        F: Future<Output = Result<(), String>> + Send + 'static,
    {
        self.store_write_check = Some(Arc::new(move |phase| Box::pin(check(phase))));
        self
    }

    async fn drive(&self, input: SwitchRunInput) -> Result<(), String> {
        let SwitchRunInput {
            mut journal,
            binding,
            control,
        } = input;
        journal.validate().map_err(message)?;
        let names = CollectionNameResolver::for_run(&journal.run_id).map_err(message)?;
        loop {
            if matches!(journal.phase, SwitchPhase::Staging | SwitchPhase::Building)
                && control.is_abort_requested()
            {
                journal.phase = SwitchPhase::Aborted;
                self.persist(&mut journal).await?;
            }
            match journal.phase {
                SwitchPhase::Staging => {
                    let binding = captured_binding(binding.as_ref())?;
                    match stage_and_record(
                        journal.clone(),
                        binding,
                        self.host.as_ref(),
                        &control,
                        &self.pool,
                        &self.secrets,
                    )
                    .await
                    .map_err(message)?
                    {
                        StageOutcome::Building(staged) => journal = *staged,
                        StageOutcome::Aborted => journal.phase = SwitchPhase::Aborted,
                    }
                }
                SwitchPhase::Building => {
                    let config = target_config(&journal, binding.as_ref())?;
                    self.build(&mut journal, &names, &config, &control).await?;
                    journal.phase = if control.try_begin_flipping() {
                        SwitchPhase::Flipping
                    } else {
                        SwitchPhase::Aborted
                    };
                    self.persist(&mut journal).await?;
                }
                SwitchPhase::Flipping => {
                    control.mark_flipping_started();
                    self.flip(&mut journal, &names, binding.as_ref()).await?;
                    journal.phase = SwitchPhase::Gc;
                }
                SwitchPhase::Active | SwitchPhase::Gc => {
                    return self.collect(&journal, &names, &control).await;
                }
                SwitchPhase::Aborted => return self.discard(&journal, &names).await,
            }
        }
    }

    pub(super) fn seam(&self, kind: ProjectionSourceKind) -> &dyn CollectionRebuildSeam {
        match kind {
            ProjectionSourceKind::Memory => self.memory.as_ref(),
            ProjectionSourceKind::Tool => self.tools.as_ref(),
        }
    }

    pub(super) fn writer(&self) -> EmbeddingSwitchJournal<'_> {
        EmbeddingSwitchJournal::new(&self.pool, &self.secrets)
    }

    pub(super) async fn persist(&self, journal: &mut SwitchJournal) -> Result<(), String> {
        let revision = self.current(journal).await?.revision;
        journal.updated_at = Utc::now().to_rfc3339();
        journal.error = None;
        self.writer()
            .compare_and_set_switch_journal(revision, Some(&journal.run_id), Some(journal))
            .await
            .map(|_| ())
            .map_err(message)
    }

    pub(super) async fn current(
        &self,
        journal: &SwitchJournal,
    ) -> Result<EmbeddingGenerationSnapshot, String> {
        let snapshot = EmbeddingGenerationSnapshot::read(&self.pool)
            .await
            .map_err(message)?;
        if !current_journal(&snapshot)?.is_some_and(|active| active.run_id == journal.run_id) {
            return Err("Embedding switch journal is no longer current".into());
        }
        Ok(snapshot)
    }

    async fn record_error(&self, run_id: &str, error: &str) -> Result<(), String> {
        let snapshot = EmbeddingGenerationSnapshot::read(&self.pool)
            .await
            .map_err(message)?;
        let Some(mut active) = current_journal(&snapshot)?.filter(|active| active.run_id == run_id)
        else {
            return Ok(());
        };
        active.error = Some(error.to_owned());
        active.updated_at = Utc::now().to_rfc3339();
        self.writer()
            .compare_and_set_switch_journal(snapshot.revision, Some(run_id), Some(&active))
            .await
            .map(|_| ())
            .map_err(message)
    }

    pub(super) async fn qdrant<T: Send + 'static>(
        &self,
        phase: SwitchPhase,
        operation: impl FnOnce(&QdrantConfig) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let config = self.qdrant.clone();
        let work = async move {
            tokio::task::spawn_blocking(move || operation(&config))
                .await
                .map_err(message)?
        };
        let Some(check) = self.store_write_check.clone() else {
            return work.await;
        };
        let pool = Arc::clone(&self.pool);
        tokio::spawn(FenceCapture::carry(async move {
            ProjectWriteFence::new(Arc::clone(&pool))
                .writer_on_session(None, async |session| {
                    pool.fenced_transaction_on_until(
                        session,
                        Instant::now() + pool.acquire_timeout(),
                        async |_| {
                            let result = async {
                                check(phase).await?;
                                work.await
                            }
                            .await;
                            Ok::<_, TransactionError>(result)
                        },
                    )
                    .await
                    .map_err(message)?
                })
                .await
                .map_err(message)?
        }))
        .await
        .map_err(message)?
    }
}

impl SwitchRunner for NativeSwitchRunner {
    fn run(&self, input: SwitchRunInput) -> SwitchRun<'_> {
        Box::pin(async move {
            let run_id = input.journal.run_id.clone();
            let result = self.drive(input).await;
            if let Err(error) = &result
                && let Err(record_error) = self.record_error(&run_id, error).await
            {
                tracing::warn!(%run_id, %record_error, "could not record embedding switch phase failure");
            }
            result
        })
    }
}

pub(super) fn current_journal(
    snapshot: &EmbeddingGenerationSnapshot,
) -> Result<Option<SwitchJournal>, String> {
    snapshot
        .rows
        .iter()
        .find(|row| row.key == JOURNAL_KEY)
        .map(|row| serde_json::from_value(row.value.clone()).map_err(message))
        .transpose()
}

pub(super) fn named_collections(names: &CollectionNameResolver) -> BTreeMap<String, String> {
    names
        .active_aliases
        .iter()
        .map(|(kind, alias)| (alias.clone(), names.physical_names[kind].clone()))
        .collect()
}

fn captured_binding(binding: Option<&EmbeddingBinding>) -> Result<&EmbeddingBinding, String> {
    binding.ok_or_else(|| "Embedding switch phase requires a captured embedding binding".into())
}

pub(super) fn target_config(
    journal: &SwitchJournal,
    binding: Option<&EmbeddingBinding>,
) -> Result<EmbeddingConfig, String> {
    let binding = captured_binding(binding)?;
    let api_base = journal
        .target_api_base
        .clone()
        .ok_or_else(|| "Embedding switch target has no API base".to_owned())?;
    let api_key = super::provider_key_for(binding, &api_base)
        .map_err(message)?
        .map(str::to_owned);
    Ok(EmbeddingConfig {
        api_base,
        model: journal.target_model.clone(),
        api_key,
        query_prefix: journal.target_query_prefix.clone(),
        timeout_seconds: 10,
    })
}

pub(super) fn message(error: impl std::fmt::Display) -> String {
    error.to_string()
}
