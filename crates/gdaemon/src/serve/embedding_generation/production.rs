//! Joint vector serving proof, composed before R4 admits the serving owner.

use std::sync::Arc;

use gobby_core::{
    config::{
        DaemonServedConfig, QdrantConfig, embedding_keys, resolve_ai_setting,
        resolve_embedding_config, resolve_qdrant_config,
    },
    embedding_generation::{
        CapturedEmbeddingConfig, CollectionRebuildSeam, EmbeddingGenerationSnapshot,
        ProjectionChangeKind, ProjectionSourceKind, SwitchJournal, SwitchPhase, serving_binding,
    },
    family::{ConfigEpoch, ConfigEpochPublisher, Extensions, FamilyContext},
    postgres_pool::Transaction,
    qdrant::{self, VectorCollectionSchema},
};
use gobby_memory::rebuild_seam::MemoryCollectionRebuild;
use gobby_runtime::active_credentials::ActiveCredentials;
use serde_json::Value;

use super::{
    BoxFut, EmbeddingGenerationState, EmbeddingServingBinding, Error, Pool, ServingConsumer,
    ServingSource, tool_fill::ToolEmbeddingFill, tool_rebuild::ToolCollectionRebuild,
};
use crate::mcp::{external::ToolVectors, registry_hook::NativeToolsSlot};

const MEMORY_COLLECTION: &str = "memories";
const TOOL_COLLECTION: &str = "tool_embeddings";
const QDRANT_KEY: &str = "databases.qdrant.api_key";

#[cfg(all(test, unix))]
#[path = "tool_rebuild_inventory_tests.rs"]
mod tool_rebuild_inventory_tests;

pub(in crate::serve) fn install(context: &FamilyContext, extensions: &mut Extensions) {
    if let Some(consumer) = context.extension::<ServingConsumer>() {
        extensions.insert_shared(consumer.slot());
        return;
    }
    let (Some(pool), Some(catalog)) = (
        context.serve_pool(),
        context
            .extension::<NativeToolsSlot>()
            .filter(|slot| slot.get().is_some()),
    ) else {
        return;
    };
    let credentials = context.extension::<ActiveCredentials>();
    let source = JointServingSource {
        state: EmbeddingGenerationState::new(Arc::clone(&pool)),
        credentials: credentials.clone(),
        pool: Arc::clone(&pool),
        config: context.config_publisher(),
        catalog,
    };
    let consumer = ServingConsumer::new(Arc::new(source));
    extensions.insert_shared(consumer.slot());
    let fill = Arc::new(ToolEmbeddingFill::new(
        pool,
        consumer.slot(),
        context.config_publisher(),
        credentials,
    ));
    extensions.insert_shared(Arc::clone(&fill));
    extensions.insert(fill as Arc<dyn ToolVectors>);
    extensions.insert(consumer);
}

struct JointServingSource {
    pool: Arc<Pool>,
    state: EmbeddingGenerationState,
    config: Arc<ConfigEpochPublisher>,
    credentials: Option<Arc<ActiveCredentials>>,
    catalog: Arc<NativeToolsSlot>,
}

async fn active_key(
    epoch: &ConfigEpoch,
    credentials: Option<&ActiveCredentials>,
    key: &str,
) -> Result<Option<String>, Error> {
    let Some(value) = epoch
        .active_values
        .get(key)
        .filter(|value| !value.is_null())
    else {
        return Ok(None);
    };
    let value = value.as_str().ok_or(Error::InvalidSnapshot)?;
    if value.is_empty() {
        return Ok(None);
    }
    let mut credentials = credentials
        .ok_or(Error::Unavailable)?
        .resolve(epoch.revision, &[key])
        .await
        .map_err(|_| Error::Unavailable)?;
    credentials
        .remove(key)
        .flatten()
        .filter(|value| !value.is_empty())
        .map(Some)
        .ok_or(Error::Unavailable)
}

/// The vector service of one configuration epoch, with its resolved key.
pub(super) async fn active_qdrant(
    epoch: &ConfigEpoch,
    credentials: Option<&ActiveCredentials>,
) -> Result<QdrantConfig, Error> {
    let mut qdrant = resolve_qdrant_config(&mut config_values(epoch)).ok_or(Error::Unavailable)?;
    qdrant.api_key = active_key(epoch, credentials, QDRANT_KEY).await?;
    Ok(qdrant)
}

impl JointServingSource {
    async fn capture_binding(&self) -> Result<EmbeddingServingBinding, Error> {
        let epoch = self.config.current();
        let snapshot = EmbeddingGenerationSnapshot::read(&self.pool).await?;
        if epoch.revision != snapshot.revision {
            return Err(Error::StaleRetarget);
        }
        let mut source = config_values(&epoch);
        let mut config = resolve_embedding_config(&mut source).ok_or(Error::Unavailable)?;
        config.api_key = active_key(
            &epoch,
            self.credentials.as_deref(),
            embedding_keys::AI_API_KEY,
        )
        .await?;
        if let Some(prefix) = epoch.active_values.get(embedding_keys::AI_QUERY_PREFIX) {
            config.query_prefix = prefix.as_str().map(str::to_owned);
        }
        let dim = resolve_ai_setting(&mut source, embedding_keys::AI_DIM)
            .and_then(|value| value.parse::<u32>().ok())
            .filter(|dim| *dim > 0)
            .ok_or(Error::InvalidSnapshot)?;
        // A completed switch already records joint evidence through its own bound.
        // A legacy binding has to capture the actual change ledger.
        let watermark = if snapshot.verified_completion()?.is_some() {
            0
        } else {
            self.state.watermark().await?
        };
        serving_binding(
            &snapshot,
            CapturedEmbeddingConfig {
                config,
                dim,
                revision: epoch.revision,
            },
            watermark,
        )
    }

    async fn rebuild_binding(&self, binding: &EmbeddingServingBinding) -> Result<(), Error> {
        let epoch = self.config.current();
        let managed = binding.physical_names.is_some();
        if !managed && epoch.revision != binding.revision {
            return Err(Error::StaleRetarget);
        }
        let qdrant = active_qdrant(&epoch, self.credentials.as_deref()).await?;
        let memory = binding.collection(ProjectionSourceKind::Memory, MEMORY_COLLECTION)?;
        let tools = binding.collection(ProjectionSourceKind::Tool, TOOL_COLLECTION)?;
        if managed {
            if self.capture_binding().await? != *binding || self.config.current() != epoch {
                return Err(Error::StaleRetarget);
            }
            return self
                .recover_managed(binding, &epoch, qdrant, [memory, tools])
                .await;
        }

        let guard = LegacyWriteGuard {
            pool: Arc::clone(&self.pool),
            qdrant: qdrant.clone(),
            revision: binding.revision,
        };
        for collection in [memory, tools].map(str::to_owned) {
            let size = binding.dim as usize;
            guard
                .write(move |qdrant| {
                    qdrant::ensure_collection(
                        qdrant,
                        &collection,
                        VectorCollectionSchema {
                            size,
                            distance: "Cosine".to_owned(),
                        },
                    )
                    .map(|_| ())
                    .map_err(|_| Error::Unavailable)
                })
                .await?;
        }
        let memory_guard = guard.clone();
        let memories =
            MemoryCollectionRebuild::new(Arc::clone(&self.pool), qdrant, None, binding.dim)?
                .with_point_write_check(move || {
                    let guard = memory_guard.clone();
                    async move { guard.check().await }
                });
        let catalog = self.catalog.get().ok_or(Error::Unavailable)?;
        let catalog =
            ToolCollectionRebuild::new(Arc::clone(&self.pool), catalog, guard.clone(), binding.dim);
        memories.rebuild_points(memory, &binding.config).await?;
        catalog.rebuild(tools, &binding.config).await?;
        for change in self
            .state
            .changes_after(0, Some(binding.caught_up_watermark))
            .await?
        {
            match change.source_kind {
                ProjectionChangeKind::Managed(ProjectionSourceKind::Memory) => {
                    memories
                        .replay_point(&change.source_id, memory, &binding.config)
                        .await?
                }
                ProjectionChangeKind::Managed(ProjectionSourceKind::Tool) => {
                    catalog
                        .project_change(&change.source_id, tools, &binding.config)
                        .await?
                }
                ProjectionChangeKind::RetiredGithubIssue => {}
            }
        }
        guard.check().await
    }

    async fn check_recovery(
        &self,
        tx: &Transaction<'_>,
        epoch: &ConfigEpoch,
        binding: &EmbeddingServingBinding,
    ) -> Result<(), Error> {
        let snapshot = EmbeddingGenerationSnapshot::read_locked(tx).await?;
        let current = serving_binding(
            &snapshot,
            CapturedEmbeddingConfig {
                config: binding.config.clone(),
                dim: binding.dim,
                revision: epoch.revision,
            },
            0,
        )?;
        if &current != binding || &self.config.current() != epoch {
            return Err(Error::StaleRetarget);
        }
        if let Some(row) = snapshot
            .rows
            .iter()
            .find(|row| row.key == "ai.embeddings.switch_run")
        {
            let journal: SwitchJournal =
                serde_json::from_value(row.value.clone()).map_err(|_| Error::InvalidSnapshot)?;
            match journal.phase {
                SwitchPhase::Aborted => (),
                SwitchPhase::Active | SwitchPhase::Gc if journal.run_id == binding.generation => (),
                _ => return Err(Error::StaleRetarget),
            }
        }
        tx.check_external_authority(&self.pool).await?;
        Ok(())
    }

    async fn recover_managed(
        &self,
        binding: &EmbeddingServingBinding,
        epoch: &ConfigEpoch,
        qdrant: QdrantConfig,
        collections: [&str; 2],
    ) -> Result<(), Error> {
        let (missing, refill_memory) =
            probe_managed_collections(&qdrant, collections, binding.dim, true).await?;
        self.pool
            .fenced_transaction(None, async |tx| {
                self.check_recovery(tx, epoch, binding).await?;
                if refill_memory {
                    // Commit the work list before creating a collection. A restarted refill can
                    // then resume from the flags even when the index already contains points.
                    tx.execute(
                        "UPDATE memories SET vector_needs_reindex = TRUE
                         WHERE deleted_at IS NULL AND NOT vector_needs_reindex",
                        &[],
                    )
                    .await
                    .map_err(|_| Error::Unavailable)?;
                }
                Ok::<_, Error>(())
            })
            .await?;
        if missing.into_iter().any(|missing| missing) {
            self.pool
                .fenced_transaction(None, async |tx| {
                    for (collection, missing) in collections.into_iter().zip(missing) {
                        if !missing {
                            continue;
                        }
                        self.check_recovery(tx, epoch, binding).await?;
                        let qdrant = qdrant.clone();
                        let collection = collection.to_owned();
                        let size = binding.dim as usize;
                        let authority = self.pool.effective_capture();
                        // If the owner is cancelled while the blocking probe is queued or
                        // reading aliases, its transaction can no longer guard a new write.
                        let (write, caller) = tokio::sync::oneshot::channel::<()>();
                        tokio::task::spawn_blocking(move || {
                            refuse_physical_aliases(&qdrant, [&collection])?;
                            if write.is_closed() || !authority.is_current() {
                                return Err(Error::StaleRetarget);
                            }
                            qdrant::create_collection(
                                &qdrant,
                                &collection,
                                &VectorCollectionSchema {
                                    size,
                                    distance: "Cosine".to_owned(),
                                },
                            )
                            .map_err(|_| Error::Unavailable)
                        })
                        .await
                        .map_err(|_| Error::Unavailable)??;
                        drop(caller);
                    }
                    Ok::<_, Error>(())
                })
                .await?;
            let (still_missing, _) =
                probe_managed_collections(&qdrant, collections, binding.dim, false).await?;
            if still_missing.into_iter().any(|missing| missing) {
                return Err(Error::MissingCollection);
            }
        }
        if &self.config.current() != epoch {
            return Err(Error::StaleRetarget);
        }
        Ok(())
    }
}

impl ServingSource for JointServingSource {
    fn capture(&self) -> BoxFut<'_, Result<EmbeddingServingBinding, Error>> {
        Box::pin(self.capture_binding())
    }

    fn rebuild<'a>(
        &'a self,
        binding: &'a EmbeddingServingBinding,
    ) -> BoxFut<'a, Result<(), Error>> {
        Box::pin(self.rebuild_binding(binding))
    }
}

pub(super) fn config_values(epoch: &ConfigEpoch) -> DaemonServedConfig {
    active_config_values(epoch.revision, &epoch.active_values)
}

pub(super) fn active_config_values(
    revision: i64,
    values: &serde_json::Map<String, Value>,
) -> DaemonServedConfig {
    DaemonServedConfig::new(
        revision,
        values
            .iter()
            .filter_map(|(key, value)| match value {
                Value::Null => None,
                Value::String(text) => Some((key.clone(), text.clone())),
                value => Some((key.clone(), value.to_string())),
            })
            .collect(),
    )
}

#[derive(Clone)]
pub(super) struct LegacyWriteGuard {
    pool: Arc<Pool>,
    qdrant: QdrantConfig,
    revision: i64,
}

impl LegacyWriteGuard {
    async fn check(&self) -> Result<(), Error> {
        let qdrant = self.qdrant.clone();
        let aliases = tokio::task::spawn_blocking(move || qdrant::list_aliases(&qdrant))
            .await
            .map_err(|_| Error::Unavailable)?
            .map_err(|_| Error::Unavailable)?;
        if [MEMORY_COLLECTION, TOOL_COLLECTION]
            .into_iter()
            .any(|collection| aliases.contains_key(collection))
        {
            return Err(Error::StaleRetarget);
        }
        let snapshot = EmbeddingGenerationSnapshot::read(&self.pool).await?;
        if snapshot.revision != self.revision || snapshot.verified_completion()?.is_some() {
            return Err(Error::StaleRetarget);
        }
        if let Some(row) = snapshot
            .rows
            .iter()
            .find(|row| row.key == "ai.embeddings.switch_run")
        {
            let journal: SwitchJournal =
                serde_json::from_value(row.value.clone()).map_err(|_| Error::InvalidSnapshot)?;
            if journal.phase != SwitchPhase::Aborted {
                return Err(Error::StaleRetarget);
            }
        }
        Ok(())
    }

    pub(super) async fn write(
        &self,
        operation: impl FnOnce(&QdrantConfig) -> Result<(), Error> + Send + 'static,
    ) -> Result<(), Error> {
        self.check().await?;
        let qdrant = self.qdrant.clone();
        tokio::task::spawn_blocking(move || operation(&qdrant))
            .await
            .map_err(|_| Error::Unavailable)?
    }
}

fn refuse_physical_aliases<const N: usize>(
    qdrant: &QdrantConfig,
    collections: [&str; N],
) -> Result<(), Error> {
    let aliases = qdrant::list_aliases(qdrant).map_err(|_| Error::Unavailable)?;
    if collections
        .into_iter()
        .any(|collection| aliases.contains_key(collection))
    {
        return Err(Error::InvalidCompletion);
    }
    Ok(())
}

async fn probe_managed_collections(
    qdrant: &QdrantConfig,
    collections: [&str; 2],
    dim: u32,
    count_memory: bool,
) -> Result<([bool; 2], bool), Error> {
    let qdrant = qdrant.clone();
    let collections = collections.map(str::to_owned);
    tokio::task::spawn_blocking(move || {
        refuse_physical_aliases(&qdrant, collections.each_ref().map(String::as_str))?;
        let mut missing = [false; 2];
        for (index, collection) in collections.iter().enumerate() {
            let Some(found) =
                qdrant::collection_schema(&qdrant, collection).map_err(|_| Error::Unavailable)?
            else {
                missing[index] = true;
                continue;
            };
            if found.size != Some(dim as usize)
                || !found
                    .distance
                    .is_some_and(|distance| distance.eq_ignore_ascii_case("Cosine"))
            {
                return Err(Error::InvalidCompletion);
            }
        }
        let refill = count_memory
            && (missing[0]
                || qdrant::exact_point_count(&qdrant, &collections[0])
                    .map_err(|_| Error::Unavailable)?
                    == 0);
        Ok((missing, refill))
    })
    .await
    .map_err(|_| Error::Unavailable)?
}
