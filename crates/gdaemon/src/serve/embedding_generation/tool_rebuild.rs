//! Tool projection from the internal registries and the durable external catalog.

use std::{collections::BTreeMap, future::Future, sync::Arc, time::Duration};

use gobby_core::{
    ai::embeddings::embed_batch,
    config::{EmbeddingConfig, QdrantConfig},
    embedding_generation::{CollectionRebuildSeam, EmbeddingGenerationError as Error},
    loopback::dial_localhost_as_loopback,
    postgres_pool::{FenceCapture, Pool, TransactionError},
    project::GLOBAL_PROJECT_ID,
    project_fence::{ProjectFenceError, ProjectWriteFence},
    qdrant::{self, DEFAULT_UPSERT_BATCH_SIZE, UpsertRequest},
    route_family::BoxFut,
};
use serde_json::{Value, json};
use tokio::time::Instant;
use tokio_postgres::Row;
use uuid::Uuid;

use super::{production::LegacyWriteGuard, switch::SwitchPointWrites};
use crate::mcp::{external::WorkerInventorySnapshot, intercept::NativeTools, routing::Backend};

const CACHE_ROWS: &str = "SELECT tools.id, tools.name, tools.description, tools.input_schema,
                                mcp_servers.id AS server_id, mcp_servers.name AS server_name,
                                mcp_servers.project_id
                           FROM tools
                           JOIN mcp_servers ON mcp_servers.id = tools.mcp_server_id
                           JOIN projects ON projects.id = mcp_servers.project_id
                          WHERE projects.deleted_at IS NULL";

pub(super) struct ToolCollectionRebuild {
    pool: Arc<Pool>,
    catalog: Arc<NativeTools>,
    guard: ToolWriteGuard,
    dimension: u32,
}

impl ToolCollectionRebuild {
    pub(super) fn new(
        pool: Arc<Pool>,
        catalog: Arc<NativeTools>,
        guard: LegacyWriteGuard,
        dimension: u32,
    ) -> Self {
        Self {
            pool,
            catalog,
            guard: ToolWriteGuard::Legacy(guard),
            dimension,
        }
    }

    pub(super) fn for_switch(
        pool: Arc<Pool>,
        catalog: Arc<NativeTools>,
        guard: SwitchPointWrites,
        dimension: u32,
    ) -> Self {
        Self {
            pool,
            catalog,
            guard: ToolWriteGuard::Switch(guard),
            dimension,
        }
    }

    async fn fill(&self, collection: &str, config: &EmbeddingConfig) -> Result<(), Error> {
        let registry = self.catalog.registry();
        let project = Uuid::parse_str(GLOBAL_PROJECT_ID).map_err(|_| Error::InvalidSnapshot)?;
        let inventory = self
            .catalog
            .worker_inventory_snapshot()
            .map_err(|_| Error::Unavailable)?;
        let worker = inventory.inventory();
        let table = self.catalog.table();
        let mut internal: Vec<_> = worker
            .iter()
            .flat_map(|inventory| inventory.iter())
            .flat_map(|(server, entries)| {
                entries.iter().filter_map(move |(name, entry)| {
                    if table.backend(server, name) == Backend::Native
                        && registry.tool(server, name).is_some()
                    {
                        return None;
                    }
                    Some(ToolProjection {
                        source_id: None,
                        name: name.clone(),
                        description: entry["description"].as_str().map(str::to_owned),
                        schema: entry.get("inputSchema")?.clone(),
                        server_id: server.clone(),
                        server_name: server.clone(),
                        project,
                    })
                })
            })
            .collect();
        internal.extend(
            registry
                .servers()
                .flat_map(|(server, _)| {
                    registry.tools(server).map(move |tool| ToolProjection {
                        source_id: None,
                        name: tool.name().to_owned(),
                        description: Some(tool.description().to_owned()),
                        schema: tool.input_schema().clone(),
                        server_id: server.to_owned(),
                        server_name: server.to_owned(),
                        project,
                    })
                })
                .filter(|tool| {
                    let provided = worker
                        .and_then(|inventory| inventory.get(&tool.server_name))
                        .is_some_and(|entries| entries.contains_key(&tool.name));
                    !provided || table.backend(&tool.server_name, &tool.name) == Backend::Native
                }),
        );
        for batch in internal.chunks(DEFAULT_UPSERT_BATCH_SIZE) {
            self.upsert(collection, config, batch, &inventory).await?;
        }

        let query = format!(
            "{CACHE_ROWS} AND ($1::uuid IS NULL OR tools.id > $1)
                          ORDER BY tools.id LIMIT $2"
        );
        let mut after: Option<Uuid> = None;
        loop {
            let rows = self
                .pool
                .get()
                .await
                .map_err(|_| Error::Unavailable)?
                .query(&query, &[&after, &(DEFAULT_UPSERT_BATCH_SIZE as i64)])
                .await
                .map_err(|_| Error::Unavailable)?;
            let rows = rows
                .into_iter()
                .map(ToolProjection::from_row)
                .collect::<Result<Vec<_>, _>>()?;
            let Some(last) = rows.last() else {
                return inventory.check_current().map_err(|_| Error::Unavailable);
            };
            after = last.source_id;
            self.upsert(collection, config, &rows, &inventory).await?;
        }
    }

    async fn replay(
        &self,
        source_id: &str,
        collection: &str,
        config: &EmbeddingConfig,
    ) -> Result<(), Error> {
        let id = Uuid::parse_str(source_id).map_err(|_| Error::MissingSourceId)?;
        // Replay contains only external cache changes. The rebuild's snapshot
        // governs the internal inventory, which replay does not read or replace.
        let inventory = WorkerInventorySnapshot::default();
        if let Some(row) = ToolProjection::load(&self.pool, id).await? {
            return self.upsert(collection, config, &[row], &inventory).await;
        }

        let source = id.to_string();
        self.write(None, collection, move |guard, collection| async move {
            let filter = json!({"must": [term("source_id", &source)]});
            let filtered_collection = collection.clone();
            guard
                .write(&inventory, move |qdrant| {
                    qdrant::delete_points_by_filter(qdrant, &filtered_collection, filter)
                        .map_err(|_| Error::Unavailable)
                })
                .await?;
            guard
                .write(&inventory, move |qdrant| {
                    qdrant::delete_points(qdrant, &collection, &[source])
                        .map_err(|_| Error::Unavailable)
                })
                .await
        })
        .await
    }

    async fn upsert(
        &self,
        collection: &str,
        config: &EmbeddingConfig,
        rows: &[ToolProjection],
        inventory: &WorkerInventorySnapshot,
    ) -> Result<(), Error> {
        inventory.check_current().map_err(|_| Error::Unavailable)?;
        let inputs: Vec<_> = rows.iter().map(ToolProjection::embedding_text).collect();
        let embedding_config = config.clone();
        let vectors = tokio::task::spawn_blocking(move || {
            let client = dial_localhost_as_loopback(reqwest::blocking::Client::builder())
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(embedding_config.timeout_seconds))
                .build()
                .map_err(|_| Error::Unavailable)?;
            embed_batch(&client, &embedding_config, &inputs).map_err(|_| Error::Unavailable)
        })
        .await
        .map_err(|_| Error::Unavailable)??;

        let mut projects: BTreeMap<Uuid, Vec<UpsertRequest>> = BTreeMap::new();
        for (row, vector) in rows.iter().zip(vectors) {
            if vector.len() != self.dimension as usize {
                return Err(Error::InvalidSnapshot);
            }
            projects
                .entry(row.project)
                .or_default()
                .push(row.point(vector, &config.model));
        }
        for (project, points) in projects {
            let duplicates: Vec<_> = points
                .iter()
                .map(ToolProjection::duplicate_filter)
                .collect();
            let filter = json!({"should": duplicates});
            let inventory = inventory.clone();
            self.write(
                Some(project),
                collection,
                move |guard, collection| async move {
                    let upsert_collection = collection.clone();
                    guard
                        .write(&inventory, move |qdrant| {
                            qdrant::upsert(qdrant, &upsert_collection, points)
                                .map(|_| ())
                                .map_err(|_| Error::Unavailable)
                        })
                        .await?;
                    guard
                        .write(&inventory, move |qdrant| {
                            qdrant::delete_points_by_filter(qdrant, &collection, filter)
                                .map_err(|_| Error::Unavailable)
                        })
                        .await
                },
            )
            .await?;
        }
        Ok(())
    }

    async fn write<F>(
        &self,
        project: Option<Uuid>,
        collection: &str,
        operation: impl FnOnce(ToolWriteGuard, String) -> F,
    ) -> Result<(), Error>
    where
        F: Future<Output = Result<(), Error>> + Send + 'static,
    {
        if let ToolWriteGuard::Switch(guard) = &self.guard {
            guard.require_target(collection)?;
        }
        let pool = Arc::clone(&self.pool);
        let deployment_fenced = matches!(&self.guard, ToolWriteGuard::Switch(_));
        let work = operation(self.guard.clone(), collection.to_owned());
        // A cancelled caller must leave both fences attached until the bounded I/O returns.
        tokio::spawn(FenceCapture::carry(async move {
            let fence = ProjectWriteFence::new(Arc::clone(&pool));
            let result = if deployment_fenced {
                fence
                    .writer_on_session(project, async |session| {
                        pool.fenced_transaction_on_until(
                            session,
                            Instant::now() + pool.acquire_timeout(),
                            async |_| Ok::<_, TransactionError>(work.await),
                        )
                        .await
                        .map_err(|_| Error::StaleRetarget)?
                    })
                    .await
            } else {
                match project {
                    Some(project) => fence.writer(project, work).await,
                    None => fence.global_writer(work).await,
                }
            };
            match result {
                Ok(result) => result,
                Err(ProjectFenceError::MissingProject(_)) => Ok(()),
                Err(_) => Err(Error::Unavailable),
            }
        }))
        .await
        .map_err(|_| Error::Unavailable)?
    }
}

#[derive(Clone)]
enum ToolWriteGuard {
    Legacy(LegacyWriteGuard),
    Switch(SwitchPointWrites),
}

impl ToolWriteGuard {
    async fn write(
        &self,
        inventory: &WorkerInventorySnapshot,
        operation: impl FnOnce(&QdrantConfig) -> Result<(), Error> + Send + 'static,
    ) -> Result<(), Error> {
        let inventory = inventory.clone();
        let guarded = move |qdrant: &QdrantConfig| {
            inventory.check_current().map_err(|_| Error::Unavailable)?;
            operation(qdrant)
        };
        match self {
            Self::Legacy(guard) => guard.write(guarded).await,
            Self::Switch(guard) => guard.write(guarded).await,
        }
    }
}

impl CollectionRebuildSeam for ToolCollectionRebuild {
    fn rebuild<'a>(
        &'a self,
        collection: &'a str,
        config: &'a EmbeddingConfig,
    ) -> BoxFut<'a, Result<(), Error>> {
        Box::pin(self.fill(collection, config))
    }

    fn project_change<'a>(
        &'a self,
        source_id: &'a str,
        collection: &'a str,
        config: &'a EmbeddingConfig,
    ) -> BoxFut<'a, Result<(), Error>> {
        Box::pin(self.replay(source_id, collection, config))
    }
}

pub(super) struct ToolProjection {
    source_id: Option<Uuid>,
    name: String,
    description: Option<String>,
    schema: Value,
    server_id: String,
    server_name: String,
    pub(super) project: Uuid,
}

pub(super) fn tool_point_id(server: &str, name: &str) -> Uuid {
    let key = format!("{server}/{name}");
    Uuid::new_v5(&Uuid::NAMESPACE_DNS, key.as_bytes())
}

impl ToolProjection {
    pub(super) async fn load(pool: &Pool, id: Uuid) -> Result<Option<Self>, Error> {
        let row = pool
            .get()
            .await
            .map_err(|_| Error::Unavailable)?
            .query_opt(&format!("{CACHE_ROWS} AND tools.id = $1"), &[&id])
            .await
            .map_err(|_| Error::Unavailable)?;
        row.map(Self::from_row).transpose()
    }

    fn from_row(row: Row) -> Result<Self, Error> {
        let read = || -> Result<_, tokio_postgres::Error> {
            Ok(Self {
                source_id: Some(row.try_get("id")?),
                name: row.try_get("name")?,
                description: row.try_get("description")?,
                schema: row
                    .try_get::<_, Option<Value>>("input_schema")?
                    .unwrap_or(Value::Null),
                server_id: row.try_get::<_, Uuid>("server_id")?.to_string(),
                server_name: row.try_get("server_name")?,
                project: row.try_get("project_id")?,
            })
        };
        read().map_err(|_| Error::InvalidSnapshot)
    }

    pub(super) fn embedding_text(&self) -> String {
        let mut text = format!("Tool: {}", self.name);
        if let Some(description) = self.description.as_deref().filter(|text| !text.is_empty()) {
            text.push_str("\nDescription: ");
            text.push_str(description);
        }
        if let Some(properties) = self.schema["properties"]
            .as_object()
            .filter(|map| !map.is_empty())
        {
            let parameters: Vec<_> = properties
                .iter()
                .map(|(name, definition)| {
                    let value = &definition["type"];
                    let kind = match value {
                        Value::String(text) => text.clone(),
                        Value::Array(types) => format!(
                            "[{}]",
                            types
                                .iter()
                                .map(|kind| format!("'{}'", kind.as_str().unwrap_or("any")))
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                        Value::Null => "any".to_owned(),
                        value => value.to_string(),
                    };
                    let label = format!("{name} ({kind})");
                    match definition["description"]
                        .as_str()
                        .filter(|text| !text.is_empty())
                    {
                        Some(description) => format!("{label}: {description}"),
                        None => label,
                    }
                })
                .collect();
            text.push_str("\nParameters: ");
            text.push_str(&parameters.join(", "));
        }
        text
    }

    pub(super) fn point(&self, vector: Vec<f32>, model: &str) -> UpsertRequest {
        let id = tool_point_id(&self.server_id, &self.name);
        let mut payload = serde_json::Map::from_iter([
            ("server_id".to_owned(), json!(self.server_id)),
            ("server_name".to_owned(), json!(self.server_name)),
            ("tool_name".to_owned(), json!(self.name)),
            ("description".to_owned(), json!(self.description)),
            ("project_id".to_owned(), json!(self.project)),
            ("embedding_model".to_owned(), json!(model)),
            (
                "updated_at".to_owned(),
                json!(chrono::Utc::now().to_rfc3339()),
            ),
        ]);
        if let Some(source) = self.source_id.filter(|source| *source != id) {
            payload.insert("source_id".to_owned(), json!(source));
        }
        UpsertRequest {
            id: id.to_string(),
            vector,
            payload,
        }
    }

    pub(super) fn duplicate_filter(point: &UpsertRequest) -> Value {
        json!({
            "must": [
                term("server_id", &point.payload["server_id"]),
                term("tool_name", &point.payload["tool_name"]),
            ],
            "must_not": [{"has_id": [point.id]}],
        })
    }
}

fn term(key: &str, value: impl serde::Serialize) -> Value {
    json!({"key": key, "match": {"value": value}})
}
