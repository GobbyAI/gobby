//! Memory projection operations for an embedding generation switch.

use std::{collections::BTreeMap, future::Future, pin::Pin, sync::Arc, time::Duration};

use gobby_core::{
    ai::embeddings::embed_batch,
    config::{EmbeddingConfig, FalkorConfig, QdrantConfig},
    embedding_generation::{CollectionRebuildSeam, EmbeddingGenerationError as Error, SwitchPhase},
    loopback::dial_localhost_as_loopback,
    postgres_pool::{FenceCapture, Pool, TransactionError},
    project_fence::{ProjectFenceError, ProjectWriteFence},
    qdrant::{self, UpsertRequest},
};
use serde_json::{Map, Value, json};
use tokio::time::Instant;
use tokio_postgres::Row;
use uuid::Uuid;

use crate::{graph::writer, store::StoreError};

const PAGE: i64 = 100;
type Result<T = ()> = std::result::Result<T, Error>;
type SwitchFuture<'a> = Pin<Box<dyn Future<Output = Result> + Send + 'a>>;
type PointWriteCheck = Arc<dyn Fn() -> SwitchFuture<'static> + Send + Sync>;
type GraphWriteCheck = Arc<dyn Fn(SwitchPhase) -> SwitchFuture<'static> + Send + Sync>;

/// Rebuilds memory points in the switch-owned physical collection and stages graph vectors.
/// The switch owns collection creation, the change ledger, and the serving flip fence.
pub struct MemoryCollectionRebuild {
    pool: Arc<Pool>,
    qdrant: QdrantConfig,
    graph: Option<(FalkorConfig, String)>,
    target_dimension: u32,
    point_write_check: Option<PointWriteCheck>,
    graph_write_check: Option<GraphWriteCheck>,
}

impl MemoryCollectionRebuild {
    /// Capture server-owned store settings and the resolved target profile dimension.
    pub fn new(
        pool: Arc<Pool>,
        qdrant: QdrantConfig,
        graph: Option<(FalkorConfig, String)>,
        target_dimension: u32,
    ) -> Result<Self> {
        if target_dimension == 0 {
            return Err(Error::InvalidSnapshot);
        }
        Ok(Self {
            pool,
            qdrant,
            graph,
            target_dimension,
            point_write_check: None,
            graph_write_check: None,
        })
    }

    /// Run a caller-owned check inside the project fence before each point mutation.
    #[must_use]
    pub fn with_point_write_check<F>(
        mut self,
        check: impl Fn() -> F + Send + Sync + 'static,
    ) -> Self
    where
        F: Future<Output = Result> + Send + 'static,
    {
        self.point_write_check = Some(Arc::new(move || Box::pin(check())));
        self
    }

    /// Keep deployment authority through switch writes and run this phase check for graph mutations.
    #[must_use]
    pub fn with_switch_write_check<F>(
        mut self,
        check: impl Fn(SwitchPhase) -> F + Send + Sync + 'static,
    ) -> Self
    where
        F: Future<Output = Result> + Send + 'static,
    {
        self.graph_write_check = Some(Arc::new(move |phase| Box::pin(check(phase))));
        self
    }

    /// Fill the supplied collection with memory points. The caller owns the
    /// collection schema and binding. Graph staging belongs to managed switches.
    pub async fn rebuild_points(&self, physical_name: &str, config: &EmbeddingConfig) -> Result {
        let mut after: Option<Uuid> = None;
        loop {
            let rows = self
                .pool
                .get()
                .await
                .map_err(|_| Error::Unavailable)?
                .query(
                    "SELECT id, project_id, content, memory_type, source_type, tags::text AS tags
                     FROM memories WHERE deleted_at IS NULL AND ($1::uuid IS NULL OR id > $1)
                     ORDER BY id LIMIT $2",
                    &[&after, &PAGE],
                )
                .await
                .map_err(|_| Error::Unavailable)?;
            let memories = rows
                .into_iter()
                .map(ProjectionRow::read)
                .collect::<Result<Vec<_>>>()?;
            let Some(last) = memories.last() else {
                return Ok(());
            };
            after = Some(last.id);
            self.upsert_points(physical_name, config, memories).await?;
        }
    }

    async fn upsert_points(
        &self,
        physical_name: &str,
        config: &EmbeddingConfig,
        memories: Vec<ProjectionRow>,
    ) -> Result {
        let inputs = memories
            .iter()
            .map(|memory| memory.content.clone())
            .collect();
        let vectors = target_vectors(config, self.target_dimension, inputs).await?;
        let mut projects: BTreeMap<Uuid, Vec<UpsertRequest>> = BTreeMap::new();
        for (memory, vector) in memories.into_iter().zip(vectors) {
            projects
                .entry(memory.project)
                .or_default()
                .push(memory.point(vector));
        }
        for (project, points) in projects {
            let qdrant = self.qdrant.clone();
            let physical_name = physical_name.to_owned();
            let check = self.point_write_check.clone();
            self.write(Some(project), async move {
                if let Some(check) = check {
                    check().await?;
                }
                tokio::task::spawn_blocking(move || {
                    qdrant::upsert(&qdrant, &physical_name, points)
                })
                .await
                .map_err(|_| Error::Unavailable)?
                .map_err(|_| Error::Unavailable)?;
                Ok(())
            })
            .await?;
        }
        Ok(())
    }

    /// Reproject a ledger row from current memory storage into the supplied collection.
    pub async fn replay_point(
        &self,
        source_id: &str,
        physical_name: &str,
        config: &EmbeddingConfig,
    ) -> Result {
        let id: Uuid = source_id.parse().map_err(|_| Error::MissingSourceId)?;
        let row = self
            .pool
            .get()
            .await
            .map_err(|_| Error::Unavailable)?
            .query_opt(
                "SELECT id, project_id, content, memory_type, source_type, tags::text AS tags
                 FROM memories WHERE id = $1 AND deleted_at IS NULL",
                &[&id],
            )
            .await
            .map_err(|_| Error::Unavailable)?;
        if let Some(row) = row {
            return self
                .upsert_points(physical_name, config, vec![ProjectionRow::read(row)?])
                .await;
        }
        let qdrant = self.qdrant.clone();
        let physical_name = physical_name.to_owned();
        let check = self.point_write_check.clone();
        self.write(None, async move {
            if let Some(check) = check {
                check().await?;
            }
            tokio::task::spawn_blocking(move || {
                qdrant::delete_points(&qdrant, &physical_name, &[id.to_string()])
            })
            .await
            .map_err(|_| Error::Unavailable)?
            .map_err(|_| Error::Unavailable)
        })
        .await
    }

    async fn stage_graph(&self, config: &EmbeddingConfig) -> Result {
        let Some(graph) = &self.graph else {
            return Ok(());
        };
        let mut after = String::new();
        let dimension = self.target_dimension;
        loop {
            let entities = writer::switch_graph_operation(graph.clone(), move |connection| {
                writer::entities_to_stage(connection, dimension, &after, PAGE)
            })
            .await
            .map_err(|_| Error::Unavailable)?;
            let Some(last) = entities.last() else {
                return Ok(());
            };
            after = last.key.clone();
            let names = entities.iter().map(|entity| entity.name.clone()).collect();
            let vectors = target_vectors(config, dimension, names).await?;
            let mut projects: BTreeMap<Option<Uuid>, Vec<_>> = BTreeMap::new();
            for (entity, vector) in entities.into_iter().zip(vectors) {
                projects
                    .entry(entity.owner())
                    .or_default()
                    .push((entity, vector));
            }
            for (project, vectors) in projects {
                let graph = graph.clone();
                let check = self.graph_write_check.clone();
                self.write(project, async move {
                    if let Some(check) = check {
                        check(SwitchPhase::Building).await?;
                    }
                    writer::switch_graph_operation(graph, move |connection| {
                        writer::stage_entity_vectors(connection, dimension, &vectors)
                    })
                    .await
                    .map_err(|_| Error::Unavailable)
                })
                .await?;
            }
        }
    }

    async fn update_graph(
        &self,
        phase: SwitchPhase,
        update: impl FnOnce(&mut gobby_core::falkor::GraphClient) -> std::result::Result<(), StoreError>
        + Send
        + 'static,
    ) -> Result {
        let Some(graph) = self.graph.clone() else {
            return Ok(());
        };
        let check = self.graph_write_check.clone();
        self.write(None, async move {
            if let Some(check) = check {
                check(phase).await?;
            }
            writer::switch_graph_operation(graph, update)
                .await
                .map_err(|_| Error::Unavailable)
        })
        .await
    }

    async fn write(
        &self,
        project: Option<Uuid>,
        operation: impl Future<Output = Result> + Send + 'static,
    ) -> Result {
        let pool = Arc::clone(&self.pool);
        let deployment_fenced = self.graph_write_check.is_some();
        // A cancelled caller must leave both fences attached until the bounded I/O returns.
        tokio::spawn(FenceCapture::carry(async move {
            let fence = ProjectWriteFence::new(Arc::clone(&pool));
            let result = if deployment_fenced {
                fence
                    .writer_on_session(project, async |session| {
                        pool.fenced_transaction_on_until(
                            session,
                            Instant::now() + pool.acquire_timeout(),
                            async |_| Ok::<_, TransactionError>(operation.await),
                        )
                        .await
                        .map_err(|_| Error::StaleRetarget)?
                    })
                    .await
            } else {
                match project {
                    Some(project) => fence.writer(project, operation).await,
                    None => fence.global_writer(operation).await,
                }
            };
            match result {
                Ok(result) => result,
                Err(ProjectFenceError::Busy | ProjectFenceError::MissingProject(_))
                    if project.is_some() =>
                {
                    Ok(())
                }
                Err(_) => Err(Error::Unavailable),
            }
        }))
        .await
        .map_err(|_| Error::Unavailable)?
    }
}

impl CollectionRebuildSeam for MemoryCollectionRebuild {
    fn rebuild<'a>(
        &'a self,
        physical_name: &'a str,
        config: &'a EmbeddingConfig,
    ) -> SwitchFuture<'a> {
        Box::pin(async move {
            validate_target(physical_name)?;
            self.rebuild_points(physical_name, config).await?;
            self.stage_graph(config).await
        })
    }

    fn project_change<'a>(
        &'a self,
        source_id: &'a str,
        physical_name: &'a str,
        config: &'a EmbeddingConfig,
    ) -> SwitchFuture<'a> {
        Box::pin(async move {
            validate_target(physical_name)?;
            self.replay_point(source_id, physical_name, config).await
        })
    }

    fn promote<'a>(&'a self, _config: &'a EmbeddingConfig) -> SwitchFuture<'a> {
        let dimension = self.target_dimension;
        Box::pin(self.update_graph(SwitchPhase::Flipping, move |graph| {
            writer::promote_entity_vectors(graph, dimension)
        }))
    }

    fn discard(&self) -> SwitchFuture<'_> {
        Box::pin(self.update_graph(SwitchPhase::Aborted, writer::discard_entity_vectors))
    }
}

fn validate_target(physical_name: &str) -> Result {
    if physical_name.is_empty() || physical_name == "memories" {
        return Err(Error::MissingCollection);
    }
    Ok(())
}

struct ProjectionRow {
    id: Uuid,
    project: Uuid,
    content: String,
    payload: Map<String, Value>,
}

impl ProjectionRow {
    fn read(row: Row) -> Result<Self> {
        let id = row.try_get("id").map_err(|_| Error::Unavailable)?;
        let project: Uuid = row.try_get("project_id").map_err(|_| Error::Unavailable)?;
        let memory_type: &str = row.try_get("memory_type").map_err(|_| Error::Unavailable)?;
        let source_type: Option<&str> =
            row.try_get("source_type").map_err(|_| Error::Unavailable)?;
        let tags: Option<&str> = row.try_get("tags").map_err(|_| Error::Unavailable)?;
        let tags: Vec<String> =
            serde_json::from_str(tags.unwrap_or("[]")).map_err(|_| Error::Unavailable)?;
        Ok(Self {
            id,
            project,
            content: row.try_get("content").map_err(|_| Error::Unavailable)?,
            payload: Map::from_iter([
                ("project_id".to_owned(), json!(project)),
                ("memory_type".to_owned(), json!(memory_type)),
                ("source_type".to_owned(), json!(source_type)),
                ("tags".to_owned(), json!(tags)),
            ]),
        })
    }

    fn point(self, vector: Vec<f32>) -> UpsertRequest {
        UpsertRequest {
            id: self.id.to_string(),
            vector,
            payload: self.payload,
        }
    }
}

async fn target_vectors(
    config: &EmbeddingConfig,
    dimension: u32,
    inputs: Vec<String>,
) -> Result<Vec<Vec<f32>>> {
    let config = config.clone();
    tokio::task::spawn_blocking(move || {
        let client = dial_localhost_as_loopback(reqwest::blocking::Client::builder())
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(config.timeout_seconds))
            .build()
            .map_err(|_| Error::Unavailable)?;
        let vectors = embed_batch(&client, &config, &inputs).map_err(|_| Error::Unavailable)?;
        if vectors
            .iter()
            .any(|vector| vector.len() != dimension as usize)
        {
            return Err(Error::InvalidSnapshot);
        }
        Ok(vectors)
    })
    .await
    .map_err(|_| Error::Unavailable)?
}
