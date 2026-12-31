//! Vector, graph and cross-reference updates that follow a committed memory write.
//!
//! The committed row is authoritative. A projection that fails leaves `vector_needs_reindex`
//! set, so nothing here can fail the write that scheduled it.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use gobby_core::{
    config::QdrantConfig,
    embedding_generation::{
        EmbeddingGenerationState, EmbeddingServingSlot, ProjectionSourceKind, ServingGeneration,
    },
    family::ConfigEpoch,
    postgres_pool::{DedicatedSession, FenceCapture, Pool, Transaction, TransactionError},
    project_fence::ProjectWriteFence,
    qdrant::{self, UpsertRequest},
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{
    crossref,
    policy::{embedding_text, lock_key},
    store::Scope,
};
use crate::{
    config::{CrossrefSettings, GraphRead, SearchSettings},
    mcp::surface::class,
    search::{embed, remove_memory_node},
    store::{MemoryStore, Result, StoreError},
};

const PRIMARY_COLLECTION: &str = "memories";

/// Bounds each wait for the memory's lock and each SQL step.
const SQL_BUDGET: Duration = Duration::from_secs(5);
/// Bounds the embedding, vector and graph calls of one reconciliation.
const IO_BUDGET: Duration = Duration::from_secs(60);
/// Bounds the whole cleanup of one superseded memory.
const SUPERSESSION_BUDGET: Duration = Duration::from_secs(5);

/// The values a projection was computed from. A row that no longer has them is left for the
/// writer that changed it.
#[derive(Clone)]
pub(super) struct Snapshot {
    pub id: Uuid,
    pub content: String,
    pub rationale: Option<String>,
    pub project_id: Uuid,
    pub is_global: bool,
    pub memory_type: String,
}

impl Snapshot {
    fn of(record: &Value) -> Option<Self> {
        if !record["deleted_at"].is_null() {
            return None;
        }
        Some(Self {
            id: record["id"].as_str()?.parse().ok()?,
            content: record["content"].as_str()?.to_owned(),
            rationale: record["rationale"].as_str().map(str::to_owned),
            project_id: record["project_id"].as_str()?.parse().ok()?,
            is_global: record["is_global"].as_bool()?,
            memory_type: record["memory_type"].as_str()?.to_owned(),
        })
    }

    fn text(&self) -> String {
        embedding_text(&self.content, self.rationale.as_deref())
    }

    fn payload(&self) -> Map<String, Value> {
        Map::from_iter([
            ("project_id".to_owned(), json!(self.project_id.to_string())),
            ("is_global".to_owned(), json!(self.is_global)),
            ("memory_type".to_owned(), json!(self.memory_type)),
        ])
    }
}

/// Rebuild an active memory's projections and clear the record's repair flag if all converged.
/// `previous` is the visibility its graph node was written under, or `None` for a new memory.
pub(crate) async fn reconcile(
    store: &MemoryStore,
    record: &mut Value,
    previous: Option<&Scope>,
    payload_only: bool,
) {
    let Some(snapshot) = Snapshot::of(record) else {
        return;
    };
    let mut projector = Projector::new(store);
    if previous.is_some() && !payload_only {
        projector.resolve_graph(store).await;
    }
    let previous = previous.cloned();
    let converged = within(
        store.pool(),
        snapshot.id,
        IO_BUDGET + SQL_BUDGET * 3,
        async move { projector.reconcile(&snapshot, previous, payload_only).await },
    )
    .await;
    if converged == Some(true) {
        record["vector_needs_reindex"] = json!(false);
    }
}

/// How a vector write ended.
#[derive(Clone, Copy, PartialEq, Eq)]
enum VectorWrite {
    Written,
    /// The vector store refused a write.
    StoreFailed,
    /// No write was made or finished: no store or serving model, a failed embedding, a lost
    /// lease, an expired deadline, or a refused admission.
    Stopped,
}

/// Why a vector repair did not finish.
#[derive(Debug)]
pub(crate) enum VectorRepairError {
    /// Locking or reading the memory record failed.
    Load(StoreError),
    /// The vector store refused the upsert.
    Upsert,
    /// The vector was not written for any other reason.
    Backfill,
    /// Recording the outcome failed.
    Store(StoreError),
}

/// Repair a live vector using the same admitted writes and snapshot checks as mutations.
pub(crate) async fn reconcile_vector(store: &MemoryStore, record: &Value) -> Result<bool> {
    reconcile_vector_for(store, record, None).await
}

pub(crate) async fn reconcile_vector_for(
    store: &MemoryStore,
    record: &Value,
    generation: Option<&ServingGeneration>,
) -> Result<bool> {
    match repair_vector_for(store, record, generation).await {
        Ok(converged) => Ok(converged),
        Err(VectorRepairError::Load(error) | VectorRepairError::Store(error)) => Err(error),
        Err(VectorRepairError::Upsert | VectorRepairError::Backfill) => Ok(false),
    }
}

/// [`reconcile_vector`], with each unfinished repair's cause.
pub(crate) async fn repair_vector(
    store: &MemoryStore,
    record: &Value,
) -> std::result::Result<bool, VectorRepairError> {
    repair_vector_for(store, record, None).await
}

async fn repair_vector_for(
    store: &MemoryStore,
    record: &Value,
    expected: Option<&ServingGeneration>,
) -> std::result::Result<bool, VectorRepairError> {
    let Some(snapshot) = Snapshot::of(record) else {
        return Ok(false);
    };
    let projector = Projector::new(store);
    if let Some(expected) = expected
        && !matches!(&projector.serving, Serving::Current(current)
            if std::ptr::eq(current.as_ref(), expected))
    {
        return Err(VectorRepairError::Backfill);
    }
    let deadline = Instant::now() + IO_BUDGET;
    let embedding = projector.prepare_embedding(&snapshot, deadline).await;
    let load = async {
        let mut session = projector.lock_memory(snapshot.id, SQL_BUDGET).await?;
        let current = projector
            .pool
            .fenced_transaction_on(&mut session, async |tx| is_current(tx, &snapshot).await)
            .await?;
        Ok((session, current))
    };
    let (mut session, current) = load.await.map_err(VectorRepairError::Load)?;
    if !current {
        return Ok(false);
    }
    match projector
        .index(
            &mut session,
            &snapshot,
            false,
            embedding.as_deref(),
            deadline,
        )
        .await
    {
        VectorWrite::StoreFailed => return Err(VectorRepairError::Upsert),
        VectorWrite::Stopped => return Err(VectorRepairError::Backfill),
        VectorWrite::Written if Instant::now() >= deadline => {
            return Err(VectorRepairError::Backfill);
        }
        VectorWrite::Written => {}
    }
    record_repair(&projector, &mut session, &snapshot)
        .await
        .map_err(VectorRepairError::Store)
}

async fn record_repair(
    projector: &Projector,
    session: &mut DedicatedSession,
    snapshot: &Snapshot,
) -> Result<bool> {
    // A retiring generation must not clear a repair intent owned by its successor.
    let indexed = matches!(&projector.serving, Serving::Current(generation)
        if generation.lease.assert_serving().is_ok());
    projector
        .record_outcome(session, snapshot, true, indexed, None)
        .await
}

/// Recompute the source's links against the serving generation and commit only a current snapshot.
pub(crate) async fn rebuild_links(store: &MemoryStore, record: &Value) -> Result<i64> {
    let projector = Projector::new(store);
    let Some(settings) = projector.crossref else {
        return Ok(0);
    };
    let Some(snapshot) = Snapshot::of(record) else {
        return Ok(0);
    };
    let deadline = Instant::now() + IO_BUDGET;
    let embedding = projector.embed(&snapshot, deadline).await;
    let Some(candidates) = projector.links(&snapshot, embedding, deadline).await? else {
        return Ok(0);
    };
    let mut session = projector.lock_memory(snapshot.id, SQL_BUDGET).await?;
    projector
        .pool
        .fenced_transaction_on(&mut session, async |tx| {
            if !is_current(tx, &snapshot).await? {
                return Ok(0);
            }
            crossref::replace(tx, &snapshot, &candidates, settings).await?;
            let row = tx
                .query_one(
                    "SELECT count(*) FROM memory_crossrefs WHERE source_id = $1",
                    &[&snapshot.id],
                )
                .await?;
            Ok(row.try_get::<_, i64>(0)?)
        })
        .await
}

/// Remove a superseded memory's projections while it stays hidden.
pub(crate) async fn purge_hidden(store: &MemoryStore, id: Uuid) {
    let mut projector = Projector::new(store);
    projector.resolve_graph(store).await;
    within(store.pool(), id, SUPERSESSION_BUDGET, async move {
        let deadline = Instant::now() + SUPERSESSION_BUDGET;
        let mut session = projector.lock_memory(id, SUPERSESSION_BUDGET).await?;
        let hidden = projector
            .pool
            .fenced_transaction_on(&mut session, async |tx| {
                tx.execute("SET LOCAL statement_timeout = '2500ms'", &[])
                    .await?;
                tx.execute("SET LOCAL lock_timeout = '2500ms'", &[]).await?;
                tx.query_opt(
                    "SELECT project_id::text AS project_id, is_global FROM memories
                 WHERE id = $1 AND deleted_at IS NOT NULL FOR UPDATE",
                    &[&id],
                )
                .await
            })
            .await?;
        if let Some(row) = hidden {
            let scope = Scope {
                project_id: row.try_get("project_id")?,
                is_global: row.try_get("is_global")?,
            };
            projector.remove(id, scope, deadline).await;
        }
        Ok(())
    })
    .await;
}

/// Remove a deleted memory's projections. If a writer recreated it meanwhile, mark the new row
/// for repair, because this removal may have taken its vector.
pub(crate) async fn purge_deleted(store: &MemoryStore, id: Uuid, scope: &Scope) {
    let mut projector = Projector::new(store);
    projector.resolve_graph(store).await;
    let scope = scope.clone();
    within(store.pool(), id, IO_BUDGET + SQL_BUDGET, async move {
        projector
            .pool
            .fenced_transaction_until(tokio::time::Instant::now() + SQL_BUDGET, None, async |_| {
                Ok::<_, TransactionError>(())
            })
            .await?;
        projector
            .remove(id, scope, Instant::now() + IO_BUDGET)
            .await;
        mark_recreated(&projector.pool, &[id]).await?;
        Ok(())
    })
    .await;
}

/// Queue again each memory in `ids` that came back while its projections were being removed.
pub(crate) async fn mark_recreated(
    pool: &Pool,
    ids: &[Uuid],
) -> std::result::Result<(), TransactionError> {
    pool.fenced_transaction_until(tokio::time::Instant::now() + SQL_BUDGET, None, async |tx| {
        tx.execute(MARK_RECREATED_PENDING, &[&ids]).await?;
        Ok(())
    })
    .await
}

const MARK_RECREATED_PENDING: &str = "UPDATE memories
    SET vector_needs_reindex = TRUE, graph_processed = FALSE, graph_attempts = 0,
        graph_status = 'pending'
    WHERE id = ANY($1) AND deleted_at IS NULL";

pub(crate) async fn purge_deleted_batch(
    store: &MemoryStore,
    epoch: ConfigEpoch,
    deleted: Vec<(Uuid, Scope)>,
) {
    let mut projector = Projector::with_settings(store, SearchSettings::from_epoch(epoch));
    if !deleted.is_empty() {
        projector.resolve_graph(store).await;
    }
    for (id, scope) in deleted {
        projector
            .remove(id, scope, Instant::now() + IO_BUDGET)
            .await;
        // A concurrent writer can recreate a committed ID while projection I/O runs.
        // The repaired row, if present, must remain eligible for projection repair.
        if mark_recreated(&projector.pool, &[id]).await.is_err() {
            tracing::warn!("Dream purge projection repair failed");
        }
    }
}

/// Wait for `work` up to `budget`. Work that runs over finishes in the background, still holding
/// its lock, so a slow call can never write after the memory's lock was released.
async fn within<T: Send + 'static>(
    pool: &Pool,
    id: Uuid,
    budget: Duration,
    work: impl Future<Output = Result<T>> + Send + 'static,
) -> Option<T> {
    let capture = FenceCapture::current_for(pool).unwrap_or_else(|| pool.capture_fence());
    match tokio::time::timeout(budget, tokio::spawn(capture.scope(work))).await {
        Ok(Ok(Ok(done))) => Some(done),
        Ok(Ok(Err(error))) => {
            tracing::warn!(
                error_class = class(&error),
                "Memory projection failed for {id}"
            );
            None
        }
        Ok(Err(_)) => {
            tracing::warn!("Memory projection worker failed for {id}");
            None
        }
        Err(_) => {
            tracing::warn!("Memory projection deadline expired for {id}");
            None
        }
    }
}

/// Prove the captured daemon authority before starting an external vector batch.
pub(crate) async fn write_vector_batch<T: Send + 'static>(
    pool: &Pool,
    authority: &FenceCapture,
    session: Option<&mut DedicatedSession>,
    deadline: Instant,
    write: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    // Keep the transaction future out of the surrounding request's stack frame.
    Box::pin(authority.clone().scope(async {
        if let Some(session) = session {
            pool.fenced_transaction_on(session, async |_| Ok::<_, TransactionError>(()))
                .await
        } else {
            pool.fenced_transaction_until(deadline.into(), None, async |_| {
                Ok::<_, TransactionError>(())
            })
            .await
        }
    }))
    .await?;
    let authority = authority.clone();
    tokio::task::spawn_blocking(move || {
        if Instant::now() >= deadline {
            return Err(StoreError::Projection(
                "Memory vector write deadline expired",
            ));
        }
        // The blocking worker may have queued since the PostgreSQL proof.
        if !authority.is_current() {
            authority.note_refused();
            return Err(StoreError::Projection("Memory vector write authority lost"));
        }
        write()
    })
    .await
    .map_err(|_| StoreError::Projection("Memory vector write failed"))?
}

enum Serving {
    /// No embedding generation is published to this process.
    Absent,
    /// This process lost its serving lease and may not touch any collection.
    Lost,
    Current(Arc<ServingGeneration>),
}

struct Projector {
    pool: Arc<Pool>,
    authority: FenceCapture,
    qdrant: Option<QdrantConfig>,
    graph: Option<GraphRead>,
    crossref: Option<CrossrefSettings>,
    serving: Serving,
    serving_slot: Option<Arc<EmbeddingServingSlot>>,
}

impl Projector {
    fn new(store: &MemoryStore) -> Self {
        Self::with_settings(store, store.settings())
    }

    fn with_settings(store: &MemoryStore, mut settings: SearchSettings) -> Self {
        let serving_slot = store.serving_slot();
        let serving = match &serving_slot {
            None => Serving::Absent,
            Some(slot) => slot.current().map_or(Serving::Lost, Serving::Current),
        };
        Self {
            pool: store.shared_pool(),
            authority: store.pool().effective_capture(),
            qdrant: settings.qdrant(),
            graph: settings.graph_store(),
            crossref: settings.crossref(),
            serving,
            serving_slot,
        }
    }

    async fn resolve_graph(&mut self, store: &MemoryStore) {
        if let Some(graph) = self.graph.take() {
            match tokio::time::timeout(SQL_BUDGET, graph.resolve(store.family_context())).await {
                Ok(Ok(graph)) => self.graph = Some(graph),
                _ => tracing::warn!("Memory graph cleanup credential unavailable"),
            }
        }
    }

    async fn reconcile(
        &self,
        snapshot: &Snapshot,
        previous: Option<Scope>,
        payload_only: bool,
    ) -> Result<bool> {
        let deadline = Instant::now() + IO_BUDGET;
        let embedding = if payload_only {
            None
        } else {
            self.prepare_embedding(snapshot, deadline).await
        };
        let mut session = self.lock_memory(snapshot.id, SQL_BUDGET).await?;
        // Commit before any I/O, so that this holds no row lock while it waits.
        let current = self
            .pool
            .fenced_transaction_on(&mut session, async |tx| is_current(tx, snapshot).await)
            .await?;
        if !current {
            return Ok(false);
        }

        let written = self
            .index(
                &mut session,
                snapshot,
                payload_only,
                embedding.as_deref(),
                deadline,
            )
            .await;
        let indexed = written == VectorWrite::Written;
        let mut links = None;
        if !payload_only {
            if let Some(previous) = previous {
                self.remove_from_graph(snapshot.id, previous, deadline)
                    .await;
            }
            if embedding.is_some() && !self.serving_is_current() {
                return Ok(false);
            }
            links = self.links(snapshot, embedding, deadline).await?;
        }
        if Instant::now() >= deadline {
            return Err(StoreError::Projection("secondary I/O deadline expired"));
        }

        self.record_outcome(&mut session, snapshot, payload_only, indexed, links)
            .await
    }

    /// Write the vector, or only its payload, to every collection. Returns how the write
    /// ended, and the embedding if one was computed.
    async fn index(
        &self,
        session: &mut DedicatedSession,
        snapshot: &Snapshot,
        payload_only: bool,
        embedding: Option<&[f32]>,
        deadline: Instant,
    ) -> VectorWrite {
        let Some(qdrant) = &self.qdrant else {
            return VectorWrite::Stopped;
        };
        if !self.serving_is_current() || (!payload_only && embedding.is_none()) {
            return VectorWrite::Stopped;
        }
        // Read before admission: the fence takes its own connection.
        let targets = match self.targets().await {
            Ok(targets) => targets,
            Err(error) => {
                tracing::warn!(
                    error_class = class(&error),
                    "Memory vector targets unavailable"
                );
                return VectorWrite::Stopped;
            }
        };
        let write = async {
            let current = self
                .pool
                .fenced_transaction_on(session, async |tx| is_current(tx, snapshot).await)
                .await;
            match current {
                Ok(true) if self.serving_is_current() => {}
                Ok(_) => return VectorWrite::Stopped,
                Err(error) => {
                    tracing::warn!(
                        memory_id = %snapshot.id,
                        error_class = class(&error),
                        "Memory vector snapshot check failed"
                    );
                    return VectorWrite::Stopped;
                }
            }
            let id = snapshot.id.to_string();
            let payload = snapshot.payload();
            let qdrant = qdrant.clone();
            let Some(vector) = embedding.map(<[f32]>::to_vec) else {
                let ids = [id];
                return self
                    .write_each(Some(session), targets, deadline, move |collection| {
                        qdrant::set_payload(&qdrant, collection, &ids, &payload).map(drop)
                    })
                    .await;
            };
            self.write_each(Some(session), targets, deadline, move |collection| {
                let point = UpsertRequest {
                    id: id.clone(),
                    vector: vector.clone(),
                    payload: payload.clone(),
                };
                qdrant::upsert(&qdrant, collection, vec![point]).map(drop)
            })
            .await
        };
        ProjectWriteFence::new(Arc::clone(&self.pool))
            .writer(snapshot.project_id, write)
            .await
            .unwrap_or_else(|_| {
                tracing::warn!(memory_id = %snapshot.id, "Memory vector write not admitted");
                VectorWrite::Stopped
            })
    }

    async fn prepare_embedding(&self, snapshot: &Snapshot, deadline: Instant) -> Option<Vec<f32>> {
        if self.qdrant.is_none() || !self.serving_is_current() {
            return None;
        }
        // Preserve refusal when a purge is already active, then release admission before I/O.
        if ProjectWriteFence::new(Arc::clone(&self.pool))
            .writer(snapshot.project_id, async {})
            .await
            .is_err()
        {
            tracing::warn!(memory_id = %snapshot.id, "Memory vector write not admitted");
            return None;
        }
        self.embed(snapshot, deadline).await
    }

    async fn embed(&self, snapshot: &Snapshot, deadline: Instant) -> Option<Vec<f32>> {
        let (Some(_), Serving::Current(serving)) = (&self.qdrant, &self.serving) else {
            return None;
        };
        let embedding = embed_document(serving, snapshot.text(), deadline).await;
        if embedding.is_none() {
            tracing::warn!(memory_id = %snapshot.id, "Memory embedding failed");
        }
        embedding
    }

    fn serving_is_current(&self) -> bool {
        let (Some(slot), Serving::Current(serving)) = (&self.serving_slot, &self.serving) else {
            return false;
        };
        slot.current()
            .is_some_and(|current| Arc::ptr_eq(&current, serving))
            && serving.lease.assert_serving().is_ok()
    }

    /// The similar memories to link, or `None` when links are off or cannot be searched.
    async fn links(
        &self,
        snapshot: &Snapshot,
        embedding: Option<Vec<f32>>,
        deadline: Instant,
    ) -> Result<Option<Vec<(Uuid, f64)>>> {
        let (Some(crossref), Some(qdrant), Serving::Current(serving)) =
            (&self.crossref, &self.qdrant, &self.serving)
        else {
            return Ok(None);
        };
        let embedding = embedding.ok_or(StoreError::Embedding)?;
        let collection = serving
            .binding
            .collection(ProjectionSourceKind::Memory, PRIMARY_COLLECTION)?
            .to_owned();
        let (qdrant, snapshot, crossref) = (qdrant.clone(), snapshot.clone(), *crossref);
        tokio::task::spawn_blocking(move || {
            crossref::candidates(
                &qdrant,
                &collection,
                &snapshot,
                embedding,
                crossref,
                deadline,
            )
        })
        .await
        .map_err(|_| StoreError::Projection("cross-reference search worker failed"))?
        .map(Some)
    }

    async fn record_outcome(
        &self,
        session: &mut DedicatedSession,
        snapshot: &Snapshot,
        payload_only: bool,
        indexed: bool,
        links: Option<Vec<(Uuid, f64)>>,
    ) -> Result<bool> {
        self.pool
            .fenced_transaction_on(session, async |tx| {
                if !is_current(tx, snapshot).await? {
                    return Ok(false);
                }
                let mut linked = true;
                if !payload_only {
                    tx
                        .execute(
                            "UPDATE memories
                             SET graph_processed = FALSE, graph_attempts = 0, graph_status = 'pending'
                             WHERE id = $1",
                            &[&snapshot.id],
                        )
                        .await?;
                    match (&self.crossref, links) {
                        (Some(crossref), Some(links)) => {
                            crossref::replace(tx, snapshot, &links, *crossref).await?;
                        }
                        (crossref, _) => {
                            linked = crossref.is_none();
                            tx.execute(
                                "DELETE FROM memory_crossrefs WHERE source_id = $1 OR target_id = $1",
                                &[&snapshot.id],
                            ).await?;
                        }
                    }
                }
                if !indexed || !linked {
                    return Ok(false);
                }
                // The row is still the snapshot: `is_current` locked it in this transaction.
                tx
                    .execute(
                        "UPDATE memories SET vector_needs_reindex = FALSE WHERE id = $1",
                        &[&snapshot.id],
                    )
                    .await?;
                Ok(true)
            })
            .await
    }

    /// Remove a memory's vector and graph node. Neither waits for a project purge.
    async fn remove(&self, id: Uuid, scope: Scope, deadline: Instant) {
        if let Some(qdrant) = self.qdrant.clone() {
            match self.targets().await {
                Ok(mut targets) => {
                    // A legacy collection may still have a point from before the switch.
                    // Deleting from a missing collection is already a successful no-op.
                    if !targets.iter().any(|target| target == PRIMARY_COLLECTION) {
                        targets.push(PRIMARY_COLLECTION.to_owned());
                    }
                    let ids = [id.to_string()];
                    self.write_each(None, targets, deadline, move |collection| {
                        qdrant::delete_points(&qdrant, collection, &ids)
                    })
                    .await;
                }
                Err(_) => tracing::warn!("Memory vector targets unavailable"),
            }
        }
        self.remove_from_graph(id, scope, deadline).await;
    }

    async fn remove_from_graph(&self, id: Uuid, scope: Scope, deadline: Instant) {
        let Some(graph) = self.graph.clone() else {
            return;
        };
        let removed = tokio::task::spawn_blocking(move || {
            let budget = deadline.saturating_duration_since(Instant::now());
            !budget.is_zero()
                && remove_memory_node(
                    &graph,
                    &id.to_string(),
                    &scope.project_id,
                    scope.is_global,
                    budget,
                )
                .is_ok()
        })
        .await;
        if !matches!(removed, Ok(true)) {
            tracing::warn!("Failed to delete memory node from the graph");
        }
    }

    /// Every collection that holds or is being built to hold this projection.
    async fn targets(&self) -> Result<Vec<String>> {
        let primary = match &self.serving {
            Serving::Current(serving) => serving
                .binding
                .collection(ProjectionSourceKind::Memory, PRIMARY_COLLECTION)?,
            Serving::Absent | Serving::Lost => PRIMARY_COLLECTION,
        };
        Ok(EmbeddingGenerationState::new(Arc::clone(&self.pool))
            .projection_targets(ProjectionSourceKind::Memory, primary)
            .await?)
    }

    /// Run `write` on each collection, checking the lease and the deadline before each one.
    async fn write_each<E>(
        &self,
        mut session: Option<&mut DedicatedSession>,
        targets: Vec<String>,
        deadline: Instant,
        write: impl Fn(&str) -> std::result::Result<(), E> + Send + Sync + 'static,
    ) -> VectorWrite {
        let lease = match &self.serving {
            Serving::Absent => None,
            Serving::Lost => return VectorWrite::Stopped,
            Serving::Current(serving) => Some(Arc::clone(&serving.lease)),
        };
        let write = Arc::new(write);
        for collection in targets {
            let lease = lease.clone();
            let write = Arc::clone(&write);
            let result = write_vector_batch(
                &self.pool,
                &self.authority,
                session.as_deref_mut(),
                deadline,
                move || {
                    if lease
                        .as_ref()
                        .is_some_and(|lease| lease.assert_serving().is_err())
                    {
                        return Ok(VectorWrite::Stopped);
                    }
                    if write(&collection).is_err() {
                        tracing::warn!("Memory vector write failed");
                        return Ok(VectorWrite::StoreFailed);
                    }
                    Ok(VectorWrite::Written)
                },
            )
            .await
            .unwrap_or_else(|_| {
                tracing::warn!("Memory vector write stopped before submission");
                VectorWrite::Stopped
            });
            if result != VectorWrite::Written {
                return result;
            }
        }
        VectorWrite::Written
    }

    /// Hold the memory's advisory lock until the session drops, with no open transaction.
    async fn lock_memory(&self, id: Uuid, budget: Duration) -> Result<DedicatedSession> {
        let session = self.pool.dedicated_session().await?;
        // Dedicated sessions are discarded on drop. Bound the fence prelude as well as
        // the body, including waits for candidate locks in a later transaction.
        let millis = budget.as_millis();
        session
            .simple_query(&format!(
                "SET statement_timeout = {millis}; SET lock_timeout = {millis}"
            ))
            .await?;
        session
            .query("SELECT pg_advisory_lock($1)", &[&lock_key(id)])
            .await?;
        Ok(session)
    }
}

/// Embed stored text. The configured prefix is for queries only.
async fn embed_document(
    serving: &ServingGeneration,
    text: String,
    deadline: Instant,
) -> Option<Vec<f32>> {
    let remaining = deadline.saturating_duration_since(Instant::now()).as_secs();
    if remaining == 0 {
        return None;
    }
    let mut config = serving.binding.config.clone();
    config.query_prefix = None;
    config.timeout_seconds = config.timeout_seconds.min(remaining);
    let dim = serving.binding.dim;
    tokio::task::spawn_blocking(move || embed(&config, &text, dim))
        .await
        .ok()
        .flatten()
}

/// Whether the active row still holds the snapshot. Locks it against writers if so.
async fn is_current(session: &Transaction<'_>, snapshot: &Snapshot) -> Result<bool> {
    let rows = session
        .query(
            "SELECT 1 FROM memories
             WHERE id = $1 AND content = $2 AND rationale IS NOT DISTINCT FROM $3
               AND project_id = $4 AND is_global = $5 AND memory_type = $6
               AND deleted_at IS NULL
             FOR SHARE",
            &[
                &snapshot.id,
                &snapshot.content,
                &snapshot.rationale,
                &snapshot.project_id,
                &snapshot.is_global,
                &snapshot.memory_type,
            ],
        )
        .await?;
    Ok(!rows.is_empty())
}

#[cfg(test)]
mod fence_tests {
    use super::*;
    use crate::fence_tests::{Fixture, PROJECT, SOURCE, TARGET};

    #[tokio::test]
    async fn purge_deleted() {
        let fixture = Fixture::new().await;
        let scope = Scope {
            project_id: PROJECT.to_string(),
            is_global: false,
        };
        let pending = fixture
            .check(
                "SELECT vector_needs_reindex::text FROM memories WHERE content = 'Source'",
                async || {
                    super::purge_deleted(&fixture.store, SOURCE, &scope).await;
                },
            )
            .await;
        assert_eq!(pending, "true");
    }

    #[tokio::test]
    async fn record_outcome() {
        let fixture = Fixture::new().await;
        let row = fixture
            .store
            .get(&SOURCE.to_string(), None)
            .await
            .unwrap()
            .unwrap();
        let processed = fixture
            .check(
                "SELECT graph_processed::text FROM memories WHERE content = 'Source'",
                async || {
                    let mut record = row.clone();
                    reconcile(&fixture.store, &mut record, None, false).await;
                },
            )
            .await;
        assert_eq!(processed, "false");
    }

    #[tokio::test]
    async fn replace() {
        let fixture = Fixture::new().await;
        let row = fixture
            .store
            .get(&SOURCE.to_string(), None)
            .await
            .unwrap()
            .unwrap();
        let snapshot = Snapshot::of(&row).unwrap();
        let mut projector = Projector::new(&fixture.store);
        projector.crossref = Some(CrossrefSettings {
            threshold: 0.3,
            max_links: 5,
        });
        let similarity = fixture
            .check(
                "SELECT similarity::text FROM memory_crossrefs",
                async || {
                    let mut session = projector.lock_memory(SOURCE, SQL_BUDGET).await.unwrap();
                    let links = Some(vec![(TARGET, 0.9)]);
                    let _ = projector
                        .record_outcome(&mut session, &snapshot, false, true, links)
                        .await;
                },
            )
            .await;
        assert_eq!(similarity, "0.9");
    }
}
