//! Dormant writer for a cached external tool's vector projection.

use std::{sync::Arc, time::Duration};

use gobby_core::{
    ai::embeddings::embed_one,
    config::{EmbeddingConfig, QdrantConfig},
    embedding_generation::{
        EmbeddingGenerationError as GenerationError, EmbeddingGenerationSnapshot,
        ProjectionSourceKind, ServingGeneration, SwitchJournal, managed_projection_targets,
    },
    loopback::dial_localhost_as_loopback,
    postgres_pool::Pool,
    project_fence::{ProjectFenceError, ProjectWriteFence},
    qdrant::{self, VectorCollectionSchema},
};
use uuid::Uuid;

use super::tool_rebuild::ToolProjection;

pub(super) const TOOL_COLLECTION: &str = "tool_embeddings";
const SWITCH_JOURNAL: &str = "ai.embeddings.switch_run";

#[derive(Debug, thiserror::Error)]
pub(super) enum WriteError {
    #[error("cached tool is unavailable in the requested project")]
    ToolUnavailable,
    #[error("tool projection project admission failed")]
    ProjectAdmission,
    #[error("staged tool collection uses a different embedding configuration")]
    IncompatibleStaging,
    #[error("tool vector collection could not be ensured; check the schema before rebuilding")]
    CollectionUnavailable,
    #[error("tool vector point write failed")]
    PointWrite,
    #[error("stale tool vector cleanup failed")]
    PointCleanup,
}

/// `qdrant` must come from the same active configuration epoch as `serving`.
pub(in crate::serve) async fn write_cached_tool(
    pool: Arc<Pool>,
    serving: Arc<ServingGeneration>,
    qdrant: QdrantConfig,
    project: Uuid,
    tool: Uuid,
) -> anyhow::Result<()> {
    // A request can stop waiting while a blocking HTTP call is in flight. The
    // owned task keeps the project fence until those bounded calls finish.
    tokio::spawn(async move {
        ProjectWriteFence::new(Arc::clone(&pool))
            .writer(
                project,
                write_admitted(&pool, &serving, qdrant, project, tool),
            )
            .await
            .map_err(|error| match error {
                ProjectFenceError::Busy => anyhow::Error::from(ProjectFenceError::Busy),
                _ => anyhow::Error::from(WriteError::ProjectAdmission),
            })?
    })
    .await
    .map_err(|_| GenerationError::Unavailable)?
}

async fn write_admitted(
    pool: &Pool,
    serving: &ServingGeneration,
    qdrant: QdrantConfig,
    project: Uuid,
    tool: Uuid,
) -> anyhow::Result<()> {
    let row = ToolProjection::load(pool, tool)
        .await?
        .filter(|row| row.project == project)
        .ok_or(WriteError::ToolUnavailable)?;
    let collections = targets(pool, serving).await?;
    let vector = embed(serving.binding.config.clone(), row.embedding_text()).await?;
    let dimension = serving.binding.dim as usize;
    if vector.len() != dimension {
        return Err(GenerationError::InvalidSnapshot.into());
    }

    let guard = WriteGuard {
        pool,
        serving,
        qdrant,
        collections,
    };
    // Ensure every target before storing a point. Incompatible schemas are
    // rebuilt by the embedding switch, which stages a separate collection.
    for collection in &guard.collections {
        guard
            .write(collection, move |qdrant, name| {
                qdrant::ensure_collection(
                    qdrant,
                    name,
                    VectorCollectionSchema {
                        size: dimension,
                        distance: "Cosine".into(),
                    },
                )
                .map(drop)
                .map_err(|_| WriteError::CollectionUnavailable)
            })
            .await?;
    }

    let point = row.point(vector, &serving.binding.config.model);
    let stale = ToolProjection::duplicate_filter(&point);
    for collection in &guard.collections {
        let point = point.clone();
        guard
            .write(collection, move |qdrant, name| {
                qdrant::upsert(qdrant, name, vec![point])
                    .map(drop)
                    .map_err(|_| WriteError::PointWrite)
            })
            .await?;
        let stale = stale.clone();
        guard
            .write(collection, move |qdrant, name| {
                qdrant::delete_points_by_filter(qdrant, name, stale)
                    .map_err(|_| WriteError::PointCleanup)
            })
            .await?;
    }
    Ok(())
}

async fn targets(pool: &Pool, serving: &ServingGeneration) -> anyhow::Result<Vec<String>> {
    serving.lease.assert_serving()?;
    let snapshot = EmbeddingGenerationSnapshot::read(pool)
        .await
        .map_err(|_| GenerationError::Unavailable)?;
    if snapshot.revision != serving.binding.revision {
        return Err(GenerationError::StaleRetarget.into());
    }
    let kind = ProjectionSourceKind::Tool;
    if let Some(row) = snapshot
        .rows
        .iter()
        .find(|row| row.key == SWITCH_JOURNAL && !row.value.is_null())
    {
        let journal: SwitchJournal = serde_json::from_value(row.value.clone())
            .map_err(|_| GenerationError::InvalidSwitchJournal)?;
        let config = &serving.binding.config;
        if journal.physical_names.contains_key(TOOL_COLLECTION)
            && (journal.target_model != config.model
                || journal.target_dim != serving.binding.dim
                || journal.target_api_base.is_some_and(|base| {
                    base.trim_end_matches('/') != config.api_base.trim_end_matches('/')
                }))
        {
            return Err(WriteError::IncompatibleStaging.into());
        }
    }
    let primary = serving.binding.collection(kind, TOOL_COLLECTION)?;
    Ok(managed_projection_targets(&snapshot, kind, primary)?)
}

async fn embed(config: EmbeddingConfig, text: String) -> Result<Vec<f32>, GenerationError> {
    tokio::task::spawn_blocking(move || {
        let client = dial_localhost_as_loopback(reqwest::blocking::Client::builder())
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(config.timeout_seconds))
            .build()
            .map_err(|_| GenerationError::Unavailable)?;
        embed_one(&client, &config, &text).map_err(|_| GenerationError::Unavailable)
    })
    .await
    .map_err(|_| GenerationError::Unavailable)?
}

struct WriteGuard<'a> {
    pool: &'a Pool,
    serving: &'a ServingGeneration,
    qdrant: QdrantConfig,
    collections: Vec<String>,
}

impl WriteGuard<'_> {
    async fn write(
        &self,
        collection: &str,
        operation: impl FnOnce(&QdrantConfig, &str) -> Result<(), WriteError> + Send + 'static,
    ) -> anyhow::Result<()> {
        if targets(self.pool, self.serving).await? != self.collections {
            return Err(GenerationError::StaleRetarget.into());
        }
        let lease = Arc::clone(&self.serving.lease);
        let qdrant = self.qdrant.clone();
        let collection = collection.to_owned();
        tokio::task::spawn_blocking(move || {
            lease.assert_serving()?;
            operation(&qdrant, &collection).map_err(anyhow::Error::from)
        })
        .await
        .map_err(|_| GenerationError::Unavailable)?
    }
}
