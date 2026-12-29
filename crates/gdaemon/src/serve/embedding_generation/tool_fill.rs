//! Dormant fill of one project's cached external tools into the tool vectors.

#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use futures_util::{
    FutureExt,
    future::{BoxFuture, Shared},
};
use gobby_core::{
    config::QdrantConfig,
    embedding_generation::{EmbeddingServingSlot, ProjectionSourceKind, ServingGeneration},
    family::ConfigEpochPublisher,
    postgres_pool::Pool,
    qdrant::{self, QdrantError},
};
use gobby_runtime::active_credentials::ActiveCredentials;
use uuid::Uuid;

use super::{
    production::active_qdrant,
    tool_rebuild::tool_point_id,
    tool_writer::{TOOL_COLLECTION, WriteError, write_cached_tool},
};
use crate::mcp::{external::ToolVectors, registry};

/// A refresh writes its changed tools behind the same permit as the fills.
impl ToolVectors for ToolEmbeddingFill {
    fn write(&self, project: Uuid, tool: Uuid) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            let _write = self.write.lock().await;
            let (serving, qdrant) = self
                .services()
                .await
                .map_err(|_| anyhow::anyhow!("the tool vector service is unavailable"))?;
            write_cached_tool(Arc::clone(&self.pool), serving, qdrant, project, tool).await
        })
    }
}

/// What a search finds before it asks for ranked tools.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::serve) enum SearchState {
    /// The project sees no cached external tool.
    NoTools,
    Present,
    /// Tools without points. A fill is running.
    Generating,
    /// No serving lease, or the vector service does not answer.
    Unavailable,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::serve) struct ServerStats {
    pub(in crate::serve) embedded: usize,
    pub(in crate::serve) skipped: usize,
    pub(in crate::serve) failed: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::serve) struct FillStats {
    pub(in crate::serve) embedded: usize,
    /// Tools deleted between the listing and their write.
    pub(in crate::serve) skipped: usize,
    pub(in crate::serve) failed: usize,
    /// `server/tool: reason`, with the writer's fixed texts only.
    pub(in crate::serve) errors: Vec<String>,
    pub(in crate::serve) by_server: BTreeMap<String, ServerStats>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(in crate::serve) enum FillError {
    #[error("tool vector service is unavailable")]
    Unavailable,
    #[error("an embedding switch to another configuration is in progress")]
    Switching,
}

type FillResult = Result<FillStats, FillError>;
type RunningFills = HashMap<Uuid, Shared<BoxFuture<'static, FillResult>>>;

pub(in crate::serve) struct ToolEmbeddingFill {
    pool: Arc<Pool>,
    slot: Arc<EmbeddingServingSlot>,
    config: Arc<ConfigEpochPublisher>,
    credentials: Option<Arc<ActiveCredentials>>,
    running: Mutex<RunningFills>,
    /// Each write holds a fence connection, so all fills together write one tool at a time.
    write: tokio::sync::Mutex<()>,
    #[cfg(test)]
    pub(in crate::serve) write_attempts: AtomicUsize,
}

struct CachedTool {
    id: Uuid,
    name: String,
    server: String,
    server_id: Uuid,
    project: Uuid,
}

/// Lets the next caller start a new fill, also after a panic in this one.
struct RunningFill {
    owner: Arc<ToolEmbeddingFill>,
    project: Uuid,
}

impl Drop for RunningFill {
    fn drop(&mut self) {
        self.owner.running().remove(&self.project);
    }
}

impl ToolEmbeddingFill {
    pub(in crate::serve) fn new(
        pool: Arc<Pool>,
        slot: Arc<EmbeddingServingSlot>,
        config: Arc<ConfigEpochPublisher>,
        credentials: Option<Arc<ActiveCredentials>>,
    ) -> Self {
        Self {
            pool,
            slot,
            config,
            credentials,
            running: Mutex::default(),
            write: tokio::sync::Mutex::new(()),
            #[cfg(test)]
            write_attempts: AtomicUsize::new(0),
        }
    }

    /// Write every cached external tool the project sees, or join its running fill.
    pub(in crate::serve) async fn fill(self: &Arc<Self>, project: Uuid) -> FillResult {
        self.join(project).await
    }

    /// Answer without waiting for a fill, and start one for tools without points.
    pub(in crate::serve) async fn for_search(self: &Arc<Self>, project: Uuid) -> SearchState {
        let Ok(tools) = self.visible_tools(project).await else {
            return SearchState::Unavailable;
        };
        if tools.is_empty() {
            return SearchState::NoTools;
        }
        let Ok((serving, qdrant)) = self.services().await else {
            return SearchState::Unavailable;
        };
        let present = count_existing_points(&serving, qdrant, &tools).await;
        if !self.is_current(&serving) {
            return SearchState::Unavailable;
        }
        match present {
            Ok(present) => {
                if present < tools.len() {
                    drop(self.join(project));
                }
                if present == 0 {
                    SearchState::Generating
                } else {
                    SearchState::Present
                }
            }
            Err(_) => SearchState::Unavailable,
        }
    }

    fn running(&self) -> MutexGuard<'_, RunningFills> {
        self.running
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// The fill has its own task, so no caller that leaves can end it.
    fn join(self: &Arc<Self>, project: Uuid) -> Shared<BoxFuture<'static, FillResult>> {
        self.running()
            .entry(project)
            .or_insert_with(|| {
                let owner = Arc::clone(self);
                // A runtime that is ending drops the task inside `spawn`, under this lock.
                // The guard locks too, so only a task that runs may create it.
                let task = tokio::spawn(async move {
                    let running = RunningFill { owner, project };
                    running.owner.run(project).await
                });
                async move { task.await.unwrap_or(Err(FillError::Unavailable)) }
                    .boxed()
                    .shared()
            })
            .clone()
    }

    async fn run(&self, project: Uuid) -> FillResult {
        let tools = self.visible_tools(project).await?;
        let mut stats = FillStats::default();
        if tools.is_empty() {
            return Ok(stats);
        }
        let initial = self.slot.current().ok_or(FillError::Unavailable)?;
        for tool in tools {
            let _write = self.write.lock().await;
            let (serving, qdrant) = self.services().await?;
            if !Arc::ptr_eq(&initial, &serving) {
                return Err(FillError::Unavailable);
            }
            // Check under the write permit. A refresh or another project's fill may
            // already have indexed this tool after the search checked the collection.
            let present =
                count_existing_points(&serving, qdrant.clone(), std::slice::from_ref(&tool))
                    .await?;
            if !self.is_current(&serving) {
                return Err(FillError::Unavailable);
            }
            if present != 0 {
                stats.skipped += 1;
                stats.by_server.entry(tool.server).or_default().skipped += 1;
                continue;
            }
            #[cfg(test)]
            self.write_attempts.fetch_add(1, Ordering::Relaxed);
            let written = write_cached_tool(
                Arc::clone(&self.pool),
                Arc::clone(&serving),
                qdrant,
                tool.project,
                tool.id,
            )
            .await;
            let server = stats.by_server.entry(tool.server.clone()).or_default();
            let Err(error) = written else {
                stats.embedded += 1;
                server.embedded += 1;
                continue;
            };
            match error.downcast_ref::<WriteError>() {
                Some(WriteError::IncompatibleStaging) => return Err(FillError::Switching),
                Some(WriteError::ToolUnavailable) => {
                    stats.skipped += 1;
                    server.skipped += 1;
                }
                _ if serving.lease.assert_serving().is_err() => {
                    return Err(FillError::Unavailable);
                }
                _ => {
                    stats.failed += 1;
                    server.failed += 1;
                    stats
                        .errors
                        .push(format!("{}/{}: {error}", tool.server, tool.name));
                }
            }
        }
        Ok(stats)
    }

    async fn visible_tools(&self, project: Uuid) -> Result<Vec<CachedTool>, FillError> {
        let servers: HashMap<_, _> = registry::list_runtime(&self.pool, project, false)
            .await
            .map_err(|_| FillError::Unavailable)?
            .into_iter()
            .map(|server| (server.id, server))
            .collect();
        let ids: Vec<_> = servers.keys().copied().collect();
        let rows = self
            .pool
            .get()
            .await
            .map_err(|_| FillError::Unavailable)?
            .query(
                "SELECT id, name, mcp_server_id FROM tools
                  WHERE mcp_server_id = ANY($1) ORDER BY mcp_server_id, name",
                &[&ids],
            )
            .await
            .map_err(|_| FillError::Unavailable)?;
        Ok(rows
            .into_iter()
            .map(|row| {
                let server_id: Uuid = row.get("mcp_server_id");
                let server = &servers[&server_id];
                CachedTool {
                    id: row.get("id"),
                    name: row.get("name"),
                    server: server.name.clone(),
                    server_id,
                    project: server.project_id,
                }
            })
            .collect())
    }

    /// The serving generation and the vector service of the same configuration epoch.
    async fn services(&self) -> Result<(Arc<ServingGeneration>, QdrantConfig), FillError> {
        // `current` answers only while the lease serves.
        let serving = self.slot.current().ok_or(FillError::Unavailable)?;
        let epoch = self.config.current();
        if epoch.revision != serving.binding.revision {
            return Err(FillError::Unavailable);
        }
        let qdrant = active_qdrant(&epoch, self.credentials.as_deref())
            .await
            .map_err(|_| FillError::Unavailable)?;
        Ok((serving, qdrant))
    }

    fn is_current(&self, serving: &Arc<ServingGeneration>) -> bool {
        self.config.current().revision == serving.binding.revision
            && self
                .slot
                .current()
                .is_some_and(|active| Arc::ptr_eq(&active, serving))
    }
}

async fn count_existing_points(
    serving: &ServingGeneration,
    qdrant: QdrantConfig,
    tools: &[CachedTool],
) -> Result<usize, FillError> {
    let collection = serving
        .binding
        .collection(ProjectionSourceKind::Tool, TOOL_COLLECTION)
        .map_err(|_| FillError::Unavailable)?
        .to_owned();
    // The server UUIDs came from the visible registry for this project. Together
    // with tool names they identify the same points the writer would produce.
    let ids: Vec<_> = tools
        .iter()
        .map(|tool| tool_point_id(&tool.server_id.to_string(), &tool.name).to_string())
        .collect();
    tokio::task::spawn_blocking(move || {
        let mut present = 0;
        for batch in ids.chunks(qdrant::DEFAULT_UPSERT_BATCH_SIZE) {
            match qdrant::retrieve_point_vectors(
                &qdrant,
                &collection,
                batch,
                Duration::from_secs(5),
            ) {
                Ok(points) => present += batch.iter().filter(|id| points.contains_key(*id)).count(),
                Err(error)
                    if matches!(error.downcast_ref::<QdrantError>(),
                    Some(QdrantError::HttpStatus { status, .. }) if status.as_u16() == 404) =>
                {
                    return Ok(0);
                }
                Err(_) => return Err(FillError::Unavailable),
            }
        }
        Ok(present)
    })
    .await
    .map_err(|_| FillError::Unavailable)?
}
