//! Startup repair of memory scope in the secondary projections, and the admission gate it opens.
//!
//! PostgreSQL holds each memory's authoritative scope. A legacy vector or graph node can carry a
//! missing or different scope, so the repair brings both projections in line with the rows,
//! hidden rows included, and never changes a row's scope. A vector that cannot be written keeps
//! its `vector_needs_reindex` intent for a later pass. Each graph write runs as a global writer
//! behind the project write fence and holds share locks on the rows it copies, and it is
//! conditional, so a concurrent repair of the same node is a no-op.
//!
//! In the recovery mode, native admission opens only when this spawn's recovery has published
//! the repair slot as succeeded and the lease is active. Dream runs also wait for the dream
//! reconcile of the same spawn, because they write memories and read the repaired vectors.

use std::{
    future::Future,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use gobby_core::{
    embedding_generation::ServingGeneration,
    falkor::GraphClient,
    family::{FamilyContext, LeaseState, lifecycle::HookError},
    postgres_pool::{FenceCapture, Pool, TransactionError},
    project::GLOBAL_PROJECT_ID,
    project_fence::ProjectWriteFence,
    recovery_step::{
        NativeRecoveryStep, RecoveryProgress, RecoveryRegistry, RecoverySlot, StepInput,
        StepOutput, StepTiming,
    },
    route_family::BoxFut,
};
use serde_json::{Value, json};
use tokio::sync::OwnedMutexGuard;
use uuid::Uuid;

use crate::{
    config::GraphRead,
    dream::{recovery as dream_recovery, service::DreamBinding},
    graph::MaintenanceCoordination,
    mcp::surface::class,
    search::{open_graph, run_cypher},
    store::{MemoryStore, RECORD, Result, StoreError, decode},
    write::projection::reconcile_vector_for,
};

/// The recovery slot this repair serves.
pub(crate) const SLOT: RecoverySlot = RecoverySlot::MemoryProjectionRepair;

/// The graph repair reads authoritative rows in pages of this size.
const PAGE: i64 = 500;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const GRAPH_FAILED: &str = "Memory graph scope repair failed";
const GRAPH_ERROR: StoreError = StoreError::Projection(GRAPH_FAILED);

const REPAIR_MEMORIES: &str = "UNWIND $memories AS memory
    WITH memory[0] AS memory_id, memory[1] AS project_id, memory[2] AS is_global
    MATCH (m:Memory {memory_id: memory_id})
    WHERE NOT exists(m.project_id) OR NOT exists(m.is_global)
       OR m.project_id <> project_id OR m.is_global <> is_global
    SET m.project_id = project_id, m.is_global = is_global
    RETURN count(m) AS repaired";

const REPAIR_UNSCOPED_ENTITIES: &str = "MATCH (e:_Entity)
    WHERE NOT exists(e.project_id)
    SET e.project_id = $global_project_id, e.is_global = true
    RETURN count(e) AS repaired";

const REPAIR_UNFLAGGED_ENTITIES: &str = "MATCH (e:_Entity)
    WHERE exists(e.project_id) AND NOT exists(e.is_global)
    SET e.is_global = CASE WHEN e.project_id = $global_project_id THEN true ELSE false END
    RETURN count(e) AS repaired";

/// Whether the family may claim requests, fixed at its first start.
pub(crate) enum Gate {
    /// The context carries no recovery handles: an isolated fixture outside recovery.
    Ungated,
    /// Admission waits for this spawn's repair and an active lease.
    Recovery {
        progress: RecoveryProgress,
        context: FamilyContext,
    },
    /// The context carries only one recovery handle, or registration was refused.
    Closed,
}

impl Gate {
    /// Registers the repair and the dream reconcile when the context carries both recovery
    /// handles.
    pub(crate) fn start(
        family: &'static str,
        context: &FamilyContext,
        dream: Option<&DreamBinding>,
    ) -> std::result::Result<Self, HookError> {
        let registry = context.extension::<RecoveryRegistry>();
        let progress = context.extension::<RecoveryProgress>();
        match (registry, progress) {
            (None, None) => Ok(Self::Ungated),
            (Some(registry), Some(progress)) => {
                registry
                    .register(family, SLOT, StepTiming::EveryStart, Arc::new(Repair))
                    .map_err(|refused| HookError::Ordinary {
                        message: format!("memory scope repair not registered: {refused:?}"),
                    })?;
                if let Some(dream) = dream {
                    registry
                        .register(
                            family,
                            dream_recovery::SLOT,
                            StepTiming::OncePerProcess,
                            Arc::new(dream_recovery::Reconcile(Arc::downgrade(dream))),
                        )
                        .map_err(|refused| HookError::Ordinary {
                            message: format!("memory dream reconcile not registered: {refused:?}"),
                        })?;
                }
                Ok(Self::Recovery {
                    progress: (*progress).clone(),
                    context: context.clone(),
                })
            }
            _ => Ok(Self::Closed),
        }
    }

    pub(crate) fn admits(&self) -> bool {
        self.admits_after(&[SLOT])
    }

    /// Whether dream routes and tools may run: records admission plus the dream reconcile.
    pub(crate) fn admits_dreams(&self) -> bool {
        self.admits_after(&[SLOT, dream_recovery::SLOT])
    }

    pub(crate) fn admits_served_dreams(&self) -> bool {
        matches!(self, Self::Recovery { .. }) && self.admits_dreams()
    }

    fn admits_after(&self, slots: &[RecoverySlot]) -> bool {
        match self {
            Self::Ungated => true,
            Self::Recovery { progress, context } => {
                // A new Active is published only after the preceding epoch's progress retires.
                if context.lease_state() != Some(LeaseState::Active) {
                    return false;
                }
                let reached = progress.current();
                slots.iter().all(|slot| reached.succeeded.contains(slot))
            }
            Self::Closed => false,
        }
    }
}

/// The native step for [`SLOT`].
struct Repair;

impl NativeRecoveryStep for Repair {
    fn run<'a>(
        &'a self,
        ctx: &'a FamilyContext,
        _input: StepInput<'a>,
    ) -> BoxFut<'a, std::result::Result<StepOutput, HookError>> {
        Box::pin(async move {
            let pool = ctx.serve_pool().ok_or_else(|| HookError::Ordinary {
                message: "memory scope repair has no database".to_owned(),
            })?;
            let capture = match FenceCapture::current_for(&pool) {
                Some(capture) => capture,
                None if FenceCapture::current().is_some() => {
                    return Err(HookError::Ordinary {
                        message: "memory scope repair has a foreign pool capture".to_owned(),
                    });
                }
                None => pool.capture_fence(),
            };
            capture
                .scope(repair(&MemoryStore::new(pool, ctx.clone()), ctx))
                .await
                .map_err(|error| HookError::Ordinary {
                    message: format!("memory scope repair failed: {error}"),
                })?;
            Ok(StepOutput::Done)
        })
    }
}

async fn repair_pending_vectors(
    store: &MemoryStore,
    generation: Option<&ServingGeneration>,
    check: impl Fn() -> Result<()>,
) -> Result<(usize, usize)> {
    let mut vectors_repaired = 0;
    let mut failures = 0;
    for row in pending_vectors(store).await? {
        check()?;
        match reconcile_vector_for(store, &row, generation).await {
            Ok(true) => vectors_repaired += 1,
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(
                    error_class = class(&error),
                    "Memory vector scope repair failed"
                );
                failures += 1;
            }
        }
    }
    Ok((vectors_repaired, failures))
}

/// Refill flagged memory vectors after the managed generation is serving.
pub async fn refill_pending_vectors(
    pool: Arc<Pool>,
    ctx: FamilyContext,
    generation: &ServingGeneration,
) {
    let store = MemoryStore::new(pool, ctx);
    if let Err(error) = repair_pending_vectors(&store, Some(generation), || {
        generation
            .lease
            .assert_serving()
            .map_err(|_| StoreError::Projection("memory serving lease is not active"))
    })
    .await
    {
        tracing::warn!(
            error_class = class(&error),
            "Managed memory vector refill stopped"
        );
    }
}

/// One retry-safe pass. Fails when PostgreSQL or the lease is unavailable. An unavailable graph
/// is logged and left for a later pass.
async fn repair(store: &MemoryStore, ctx: &FamilyContext) -> Result<()> {
    let (vectors_repaired, mut failures) =
        repair_pending_vectors(store, None, || ensure_lease(ctx)).await?;
    let graph = repair_graph_scopes(store, ctx, true).await;
    let (memories, entities) = graph.as_ref().ok().copied().flatten().unwrap_or_default();
    if let Err(error) = &graph {
        tracing::warn!(
            error_class = class(error),
            "Memory graph scope repair failed"
        );
        failures += 1;
    }
    let pending = pending_vectors(store).await?.len();
    tracing::info!(
        "Memory projection scope repair: {vectors_repaired} vectors repaired, {pending} pending, \
         {memories} graph memories and {entities} graph entities repaired, {failures} failures"
    );
    match graph {
        // Memory serves without its graph, as in Python.
        Ok(_) | Err(StoreError::Projection(GRAPH_FAILED)) => {}
        // PostgreSQL, the write fence or the lease failed.
        Err(error) => return Err(error),
    }
    // A takeover during the last graph operation must keep admission closed.
    check_authority(store.pool(), ctx).await
}

/// Runs the pending scope repair before the scheduled graph sweep.
pub(crate) async fn retry_graph_scopes(store: &MemoryStore, ctx: &FamilyContext) -> Result<bool> {
    match repair_graph_scopes(store, ctx, false).await {
        Ok(Some((memories, entities))) => tracing::info!(
            "Memory graph scope repair: {memories} memories and {entities} entities repaired"
        ),
        Ok(None) => {}
        Err(error @ StoreError::Projection(GRAPH_FAILED)) => {
            tracing::warn!(
                error_class = class(&error),
                "Memory graph scope repair failed"
            );
            return Ok(true);
        }
        Err(error) => return Err(error),
    }
    Ok(false)
}

async fn repair_graph_scopes(
    store: &MemoryStore,
    ctx: &FamilyContext,
    startup: bool,
) -> Result<Option<(u64, u64)>> {
    let Some(coordination) = ctx.extension::<MaintenanceCoordination>() else {
        return match store.settings().graph_store() {
            Some(_) => Err(StoreError::Projection(
                "Memory maintenance coordination is unavailable",
            )),
            None => Ok(None),
        };
    };
    let guard = Arc::new(Arc::clone(&coordination.graph_exclusion).lock_owned().await);
    let repaired = &coordination.graph_scopes_repaired;
    if startup {
        // The current attempt owns a fresh repair, even without graph settings yet.
        repaired.store(false, Ordering::Relaxed);
    } else if repaired.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let Some(graph) = store.settings().graph_store() else {
        return Ok(None);
    };
    let graph = graph.resolve(ctx).await.map_err(|_| GRAPH_ERROR)?;
    let counts = repair_graph(store, ctx, graph, &guard).await?;
    check_authority(store.pool(), ctx).await?;
    repaired.store(true, Ordering::Relaxed);
    Ok(Some(counts))
}

async fn check_authority(pool: &Pool, ctx: &FamilyContext) -> Result<()> {
    pool.fenced_transaction(None, async |_| Ok::<_, TransactionError>(()))
        .await?;
    ensure_lease(ctx)
}

/// Only the active lease holder may write a projection; a missing lease is not active.
fn ensure_lease(ctx: &FamilyContext) -> Result<()> {
    match ctx.lease_state() {
        Some(LeaseState::Active) => Ok(()),
        _ => Err(StoreError::Projection("memory serving lease is not active")),
    }
}

/// Visible memories whose vector is behind their row, oldest intent first by id.
async fn pending_vectors(store: &MemoryStore) -> Result<Vec<Value>> {
    let sql = format!(
        "SELECT {RECORD}::text AS record FROM memories m
         WHERE m.vector_needs_reindex IS TRUE AND m.deleted_at IS NULL
         ORDER BY m.id"
    );
    store
        .pool()
        .get()
        .await?
        .query(&sql, &[])
        .await?
        .iter()
        .map(|row| decode(row, "record"))
        .collect()
}

/// Brings every graph memory node, hidden rows included, and every legacy entity in line with
/// the authoritative scope. Returns the memory and entity counts written.
async fn repair_graph(
    store: &MemoryStore,
    ctx: &FamilyContext,
    graph: GraphRead,
    guard: &Arc<OwnedMutexGuard<()>>,
) -> Result<(u64, u64)> {
    let mut memories = 0;
    let mut after = None;
    loop {
        let pool = store.shared_pool();
        let (ctx, graph) = (ctx.clone(), graph.clone());
        let page = fenced(store, Arc::clone(guard), async move {
            let mut db = pool.get().await?;
            let tx = db
                .build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::ReadCommitted)
                .start()
                .await?;
            // The rows stay locked until the graph write ends, so no scope change or purge
            // of a row can commit between this read and the write that copies it.
            let rows = tx
                .query(
                    "SELECT id, project_id::text, is_global FROM memories
                     WHERE $1::uuid IS NULL OR id > $1 ORDER BY id LIMIT $2 FOR SHARE",
                    &[&after, &PAGE],
                )
                .await?;
            let Some(last) = rows.last().map(|row| row.get::<_, Uuid>(0)) else {
                return Ok(None);
            };
            let page: Vec<Value> = rows
                .iter()
                .map(|row| {
                    json!([
                        row.get::<_, Uuid>(0).to_string(),
                        row.get::<_, String>(1),
                        row.get::<_, bool>(2)
                    ])
                })
                .collect();
            let read = page.len();
            let params = json!({"memories": page});
            let mut client = open_graph(&graph, CONNECT_TIMEOUT).map_err(|_| GRAPH_ERROR)?;
            // Row locks and the graph connection may have waited through a takeover.
            // Check on the held connection immediately before submitting the graph write.
            pool.check_external_authority(&tx).await?;
            ensure_lease(&ctx)?;
            let written = write_graph(&mut client, REPAIR_MEMORIES, &params)?;
            tx.commit().await?;
            Ok(Some((written, last, read)))
        })
        .await?;
        let Some((written, last, read)) = page else {
            break;
        };
        memories += written;
        if read < PAGE as usize {
            break;
        }
        after = Some(last);
    }
    let mut entities = 0;
    for cypher in [REPAIR_UNSCOPED_ENTITIES, REPAIR_UNFLAGGED_ENTITIES] {
        let pool = store.shared_pool();
        let (ctx, graph) = (ctx.clone(), graph.clone());
        entities += fenced(store, Arc::clone(guard), async move {
            let params = json!({"global_project_id": GLOBAL_PROJECT_ID});
            let mut client = open_graph(&graph, CONNECT_TIMEOUT).map_err(|_| GRAPH_ERROR)?;
            check_authority(&pool, &ctx).await?;
            write_graph(&mut client, cypher, &params)
        })
        .await?;
    }
    Ok((memories, entities))
}

/// Runs `work` as a global writer, so no project purge runs while it writes rows of any
/// project or ownerless entities. The fence stays held until the work ends, even when the
/// caller stops waiting.
async fn fenced<T: Send + 'static>(
    store: &MemoryStore,
    guard: Arc<OwnedMutexGuard<()>>,
    work: impl Future<Output = Result<T>> + Send + 'static,
) -> Result<T> {
    let fence = ProjectWriteFence::new(store.shared_pool());
    let runtime = tokio::runtime::Handle::current();
    let work = FenceCapture::carry(async move { fence.global_writer(work).await });
    // Own both the row transaction and the synchronous graph client on this worker.
    // Its writer guard survives caller cancellation and there is no dispatch queue
    // between the final authority check and the graph submission.
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        runtime.block_on(work)
    })
    .await
    .map_err(|_| StoreError::Projection("memory scope repair task failed"))?
    .map_err(|_| StoreError::Projection("memory scope repair was not admitted"))?
}

fn write_graph(client: &mut GraphClient, cypher: &'static str, params: &Value) -> Result<u64> {
    let rows = run_cypher(client, cypher, params, None).map_err(|_| GRAPH_ERROR)?;
    Ok(rows
        .first()
        .and_then(|row| row["repaired"].as_u64())
        .unwrap_or(0))
}
