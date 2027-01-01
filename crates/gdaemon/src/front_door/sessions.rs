//! Shared Sessions service binding for the daemon's transport adapters.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, PoisonError, RwLock, Weak};

use axum::Router;
use axum::http::request::Parts;
use gobby_agents::sessions_read::PoolAgentsRead;
use gobby_chat::resume_read::{
    ChatResumeObservations, ChatResumeReader, ChatResumeSource, CurrentChatPolicy,
};
use gobby_chat::ws_heartbeat::ChatRuntime;
use gobby_core::admission::{self, Admission, Caller};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::family::ConfigEpoch;
use gobby_core::machine::read_local_machine_id;
use gobby_core::postgres_pool::{Pool, RowError, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::SessionVariableError;
#[cfg(unix)]
use gobby_sessions::composer::{ComposerRelease, ComposerReleasePort};
use gobby_sessions::events::{StatusEffects, StatusTransition};
use gobby_sessions::git_views::{CheckoutMode, CheckoutRead, CheckoutSession, Workspace};
use gobby_sessions::http::{ReadServices, read_router};
use gobby_sessions::hub_reads::HubSessions;
use gobby_sessions::mcp::SessionsTools;
use gobby_sessions::model::TaskRefs;
use gobby_sessions::mutate::{STATUS_TRANSITION_OP, StatusSink};
use gobby_sessions::ports::{DefinitionCapabilities, ProjectScope, TaskRead, WebChatRead};
use gobby_sessions::processor::Processor;
use gobby_sessions::status_line::{TranscriptFlush, TranscriptFlusher};
use gobby_sessions::variables::stored_or_default;
use gobby_sessions::{SESSIONS, SessionServices, SessionsHost, StatusWorker};
use gobby_tasks::session_refs::{
    ClaimedIsolation, IsolationKind, claimed_isolations, closed_task_count, latest_landed_tip,
};
use gobby_templates::{DefinitionUnread, enabled_definition};
#[cfg(unix)]
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::watch;
#[cfg(unix)]
use tokio::time::Instant;
use tokio_postgres::GenericClient;
use uuid::Uuid;

use super::admission::local::{BreakGlassRequest, break_glass_admits, presents_machine_bearer};
use super::browser_testing::ObservedPeer;
use super::{FrontDoorState, ws};
#[cfg(unix)]
use crate::lifecycle::worker_channel::WorkerLink;
#[cfg(unix)]
use crate::lifecycle::worker_exchange::INVOKE_DEADLINE;
use crate::lifecycle::worker_exchange::{ExchangeClient, ExchangeError, Request};
#[cfg(unix)]
use crate::lifecycle::worker_handshake::WorkerChannel;
#[cfg(unix)]
use crate::lifecycle::worker_ops::{QUEUE_FULL, WorkerOps};
use crate::periodic::driver::Backoff;
use crate::sessions_ports::{
    CheckoutCommitCountRead, PoolContextOverridesRead, PoolMemoryRead, PoolPipelinesRead,
    PoolSessionVariablesRead, PoolSkillsRead, PoolVariableDefaultsRead,
};

pub mod summary_model;

pub fn services() -> Option<&'static SessionServices> {
    SESSIONS.services()
}

impl SessionsHost for FrontDoorState {
    fn session_services(&self) -> Option<SessionServices> {
        SessionServices::from_context(&self.context)
    }

    fn definitions(&self) -> Option<Arc<dyn DefinitionCapabilities>> {
        self.context.serve_pool().map(definition_capabilities)
    }

    fn proves_operator_variable_write<'a>(&'a self, parts: &'a Parts) -> BoxFut<'a, bool> {
        Box::pin(async move {
            matches!(
                admission::of(parts),
                Admission::Admitted(Caller::ApiKey { .. })
            ) && presents_machine_bearer(&self.auth.bootstrap_path, &parts.headers).await
        })
    }

    fn proves_operator_session_delete<'a>(&'a self, parts: &'a Parts) -> BoxFut<'a, bool> {
        Box::pin(async move {
            parts
                .extensions
                .get::<ObservedPeer>()
                .is_some_and(|ObservedPeer(peer)| peer.ip().to_canonical().is_loopback())
                && self.proves_operator_variable_write(parts).await
        })
    }

    /// Admission names an API key before a recovery key, so the caller class cannot answer.
    fn presents_recovery_key(&self, parts: &Parts) -> bool {
        self.credential_home.as_deref().is_some_and(|home| {
            break_glass_admits(
                home,
                &BreakGlassRequest {
                    peer: parts
                        .extensions
                        .get::<ObservedPeer>()
                        .map(|ObservedPeer(peer)| peer.ip()),
                    websocket: ws::is_upgrade(&parts.headers),
                    headers: &parts.headers,
                },
            )
        })
    }
}

pub(crate) fn definition_capabilities(pool: Arc<Pool>) -> Arc<dyn DefinitionCapabilities> {
    Arc::new(InstalledDefinitions { pool })
}

/// The agent definitions installed in the hub.
struct InstalledDefinitions {
    pool: Arc<Pool>,
}

impl DefinitionCapabilities for InstalledDefinitions {
    /// A project's definition replaces the global one of its name, even when it is disabled or
    /// invalid. Only a definition that is valid as a whole grants anything.
    fn holds<'a>(
        &'a self,
        session_id: Uuid,
        capability: &'a str,
    ) -> BoxFut<'a, Result<bool, DomainError>> {
        Box::pin(async move {
            let seat = self
                .pool
                .transaction(None, async |tx| -> Result<_, SessionVariableError> {
                    let role = match stored_or_default(tx, session_id, "_agent_type").await? {
                        Some(Value::String(role)) if !role.is_empty() => role,
                        _ => return Ok(None),
                    };
                    let row = tx
                        .query_opt(
                            "SELECT project_id FROM sessions WHERE id = $1",
                            &[&session_id],
                        )
                        .await?;
                    Ok(row.map(|row| (role, row.get::<_, Uuid>(0))))
                })
                .await
                .map_err(DomainError::internal)?;
            let Some((role, project_id)) = seat else {
                return Ok(false);
            };
            match enabled_definition(&self.pool, &role, project_id).await {
                Ok(definition) => {
                    Ok(definition.is_some_and(|definition| definition.holds(capability)))
                }
                Err(DefinitionUnread::Invalid) => {
                    tracing::warn!(%session_id, "invalid active agent definition");
                    Ok(false)
                }
                Err(error) => Err(DomainError::internal(error)),
            }
        })
    }
}

/// Delivers committed status transitions to the worker published at that moment. A full
/// queue is retried while that worker serves. A failed delivery changes no session row.
pub fn status_worker(current: watch::Receiver<Option<ExchangeClient>>) -> StatusWorker {
    StatusWorker(Arc::new(move |op, params| {
        let Some(client) = current.borrow().clone() else {
            tracing::warn!(op, "no Python worker is published for a session transition");
            return;
        };
        tokio::spawn(async move {
            let mut backoff = Backoff::new();
            loop {
                let queued = client.try_request(Request::Invoke {
                    op: op.to_owned(),
                    params: params.clone(),
                    not_after: None,
                });
                let outcome = match queued {
                    Ok(reply) => reply.await.map(|_| ()),
                    Err(ExchangeError::Busy) => {
                        tokio::time::sleep(backoff.next_wait()).await;
                        continue;
                    }
                    Err(error) => Err(error),
                };
                if outcome.is_err() {
                    tracing::warn!(op, "a session transition was not delivered");
                }
                return;
            }
        });
    }))
}

/// `worker`, with each committed session transition also handed to `listener`, after the worker.
pub fn with_status_listener(worker: StatusWorker, listener: Option<StatusSink>) -> StatusWorker {
    let Some(listener) = listener else {
        return worker;
    };
    StatusWorker(Arc::new(move |op, params| {
        let transition = (op == STATUS_TRANSITION_OP)
            .then(|| serde_json::from_value::<StatusTransition>(params.clone()));
        (worker.0)(op, params);
        match transition {
            Some(Ok(transition)) => listener(StatusEffects {
                session_id: transition.session_id,
                project_id: transition.project_id,
                // The session event itself was published before the worker was called.
                event: "",
                transition: Some(transition),
            }),
            Some(Err(_)) => {
                tracing::warn!(op, "a session transition was unreadable to its listener");
            }
            None => {}
        }
    }))
}

/// The Sessions MCP tools over the serve pool.
pub fn tools(pool: &Arc<Pool>) -> SessionsTools {
    let tasks = Arc::new(PoolTaskRead {
        pool: Arc::clone(pool),
    });
    let checkouts = Arc::new(PoolCheckoutRead {
        pool: Arc::clone(pool),
    });
    SessionsTools::new(Arc::clone(pool), tasks, checkouts, read_local_machine_id)
}

/// The registry is built before the hook door starts its generation's processor.
#[derive(Default)]
pub(crate) struct TranscriptProcessorSlot(RwLock<Weak<Processor>>);

impl TranscriptProcessorSlot {
    pub(crate) fn bind(&self, processor: &Arc<Processor>) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(processor);
    }

    pub(crate) fn status_line_flusher(self: &Arc<Self>) -> Arc<TranscriptFlusher> {
        let slot = Arc::clone(self);
        Arc::new(move |session| slot.flush(session))
    }

    pub(crate) fn refresh_for_wake(
        &self,
        session: Uuid,
    ) -> BoxFut<'static, Result<(), DomainError>> {
        let flush = self.flush(session);
        Box::pin(async move {
            match flush.await {
                TranscriptFlush::Flushed | TranscriptFlush::Unregistered => Ok(()),
                TranscriptFlush::Unavailable => Err(DomainError::internal(std::io::Error::other(
                    "native transcript flush unavailable",
                ))),
            }
        })
    }

    fn flush(&self, session: Uuid) -> BoxFut<'static, TranscriptFlush> {
        let processor = self
            .0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .upgrade();
        Box::pin(async move {
            let Some(processor) = processor else {
                return TranscriptFlush::Unavailable;
            };
            match processor.flush(session).await {
                Ok(result) if result.flushed => TranscriptFlush::Flushed,
                Ok(result) if result.error.as_deref() == Some("session is not registered") => {
                    TranscriptFlush::Unregistered
                }
                _ => TranscriptFlush::Unavailable,
            }
        })
    }
}

/// Compose the dormant Sessions read owners with the shared web-chat runtime.
pub fn read_services_with_chat(
    pool: &Arc<Pool>,
    machine: Uuid,
    runtime: Arc<ChatRuntime>,
    policy_hash: Arc<CurrentChatPolicy>,
    observe_acp: Arc<ChatResumeSource>,
) -> ReadServices {
    read_services(
        pool,
        machine,
        Arc::new(ChatResumeReader::with_runtime(
            runtime,
            policy_hash,
            observe_acp,
        )),
    )
}

/// Build the native Sessions read routes for the caller's shared WebChat runtime.
/// Wave 2 owns installation in the front door. Until the ACP registry is available,
/// preserve the reader's fallback for unavailable observations.
pub fn native_read_mount(
    pool: &Arc<Pool>,
    machine: Uuid,
    runtime: Arc<ChatRuntime>,
    config: watch::Receiver<ConfigEpoch>,
) -> Router {
    let reads = read_services_with_chat(
        pool,
        machine,
        runtime,
        current_chat_policy(config),
        Arc::new(|_| ChatResumeObservations::default()),
    );
    read_router(Arc::new(reads))
}

/// Use one active revision per read, including reloads after the mount was built.
pub fn current_chat_policy(config: watch::Receiver<ConfigEpoch>) -> Arc<CurrentChatPolicy> {
    Arc::new(move || {
        crate::chat_launch::web_chat_sandbox(&config.borrow())
            .map(|snapshot| Arc::from(snapshot.policy_hash))
            .unwrap_or_default()
    })
}

/// The owners of the Sessions read routes over the serve pool, on `machine`.
/// One value serves every request, so the overrides reader keeps its last good read.
pub fn read_services(
    pool: &Arc<Pool>,
    machine: Uuid,
    web_chat: Arc<dyn WebChatRead>,
) -> ReadServices {
    let checkouts: Arc<dyn CheckoutRead> = Arc::new(PoolCheckoutRead {
        pool: Arc::clone(pool),
    });
    ReadServices {
        pool: Arc::clone(pool),
        serving_machine: machine,
        agents: Arc::new(PoolAgentsRead::new(Arc::clone(pool), machine)),
        tasks: Arc::new(PoolTaskRead {
            pool: Arc::clone(pool),
        }),
        pipelines: Arc::new(PoolPipelinesRead(Arc::clone(pool))),
        web_chat,
        memory: Arc::new(PoolMemoryRead(Arc::clone(pool))),
        skills: Arc::new(PoolSkillsRead(Arc::clone(pool))),
        variable_defaults: Arc::new(PoolVariableDefaultsRead(Arc::clone(pool))),
        variables: Arc::new(PoolSessionVariablesRead(Arc::clone(pool))),
        commits: Arc::new(CheckoutCommitCountRead {
            serving_machine: machine,
            checkouts: Arc::clone(&checkouts),
        }),
        checkouts,
        overrides: Arc::new(PoolContextOverridesRead::new(Arc::clone(pool))),
    }
}

/// The Sessions tool of the hub server over the serve pool.
pub fn hub_tools(pool: &Arc<Pool>) -> HubSessions {
    HubSessions::new(Arc::clone(pool))
}

/// Checkout reads over the serve pool.
pub(crate) struct PoolCheckoutRead {
    pool: Arc<Pool>,
}

impl PoolCheckoutRead {
    pub(crate) fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }
}

impl CheckoutRead for PoolCheckoutRead {
    /// Scope is not applied: the changes resolver refuses an out-of-scope candidate
    /// before it stats anything. A base-branch or tip failure keeps the workspace with
    /// that field empty, as `_isolation_base_branch` and `_landed_base_tip` do.
    fn isolated_workspace(
        &self,
        session: CheckoutSession,
        _scope: ProjectScope,
    ) -> BoxFut<'_, Result<Vec<Workspace>, DomainError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(DomainError::internal)?;
            let claimed = claimed_isolations(&**client, session.id)
                .await
                .map_err(DomainError::internal)?;
            let mut workspaces = Vec::with_capacity(claimed.len());
            for isolation in claimed {
                let base_branch = isolation_base_branch(&**client, &isolation)
                    .await
                    .ok()
                    .flatten();
                // Python's `if not base_branch` skips the tip for an empty branch too.
                let base_tip = match base_branch.as_deref() {
                    Some(branch) if !branch.is_empty() => {
                        latest_landed_tip(&**client, isolation.project_id, branch)
                            .await
                            .ok()
                            .flatten()
                    }
                    _ => None,
                };
                workspaces.push(Workspace {
                    directory: PathBuf::from(isolation.path),
                    project_id: isolation.project_id,
                    base_ref: isolation.base_commit_sha.unwrap_or_else(|| "HEAD".into()),
                    mode: match isolation.kind {
                        IsolationKind::Worktree => CheckoutMode::Worktree,
                        IsolationKind::Clone => CheckoutMode::Clone,
                    },
                    base_branch,
                    base_tip,
                });
            }
            Ok(workspaces)
        })
    }

    fn primary_checkout(
        &self,
        project_id: Uuid,
        machine_id: Uuid,
    ) -> BoxFut<'_, Result<Option<PathBuf>, DomainError>> {
        Box::pin(async move {
            let root: Option<String> = self
                .pool
                .transaction(None, async |tx| {
                    let row = tx
                        .query_opt(
                            "SELECT root_path FROM project_checkouts
                             WHERE machine_id = $1 AND project_id = $2",
                            &[&machine_id, &project_id],
                        )
                        .await?;
                    let root = row.map(|row| row.try_get(0)).transpose();
                    root.map_err(|error| TransactionError::from(RowError::from(error)))
                })
                .await
                .map_err(DomainError::internal)?;
            Ok(root.map(PathBuf::from))
        })
    }
}

/// The base branch of the worktree or clone row the isolation names.
async fn isolation_base_branch(
    client: &impl GenericClient,
    isolation: &ClaimedIsolation,
) -> Result<Option<String>, tokio_postgres::Error> {
    let Some(id) = isolation.workspace_id else {
        return Ok(None);
    };
    let sql = match isolation.kind {
        IsolationKind::Worktree => "SELECT base_branch FROM worktrees WHERE id = $1",
        IsolationKind::Clone => "SELECT base_branch FROM clones WHERE id = $1",
    };
    let row = client.query_opt(sql, &[&id]).await?;
    Ok(row
        .map(|row| row.try_get::<_, Option<String>>(0))
        .transpose()?
        .flatten())
}

/// One row per (session, role), as Python's `fetch_task_refs_by_session`. A null
/// `$2` reads every project; tasks without a sequence number are skipped.
const TASK_REFS: &str = "
    SELECT session_id, role, array_agg(seq_num ORDER BY seq_num) AS seq_nums
    FROM (
        SELECT claimed_by_session_id AS session_id, 'claimed' AS role, seq_num, project_id
        FROM tasks WHERE claimed_by_session_id = ANY($1)
        UNION ALL
        SELECT created_in_session_id, 'created', seq_num, project_id
        FROM tasks WHERE created_in_session_id = ANY($1)
        UNION ALL
        SELECT closed_in_session_id, 'closed', seq_num, project_id
        FROM tasks WHERE closed_in_session_id = ANY($1)
    ) AS refs
    WHERE seq_num IS NOT NULL AND ($2::uuid IS NULL OR project_id = $2)
    GROUP BY session_id, role";

/// Interim Sessions task reads over the serve pool, until Tasks publishes its own.
struct PoolTaskRead {
    pool: Arc<Pool>,
}

impl TaskRead for PoolTaskRead {
    fn task_refs_by_session<'a>(
        &'a self,
        session_ids: &'a [Uuid],
        scope: ProjectScope,
    ) -> BoxFut<'a, Result<BTreeMap<Uuid, TaskRefs>, DomainError>> {
        Box::pin(async move {
            // Every requested session answers, with empty lists when it has no tasks.
            let empty = || Some(Some(Vec::new()));
            let mut refs: BTreeMap<Uuid, TaskRefs> = session_ids
                .iter()
                .map(|&id| {
                    let none = TaskRefs {
                        claimed_task_refs: empty(),
                        created_task_refs: empty(),
                        closed_task_refs: empty(),
                    };
                    (id, none)
                })
                .collect();
            if refs.is_empty() {
                return Ok(refs);
            }
            let project = match scope {
                ProjectScope::Unconfined => None,
                ProjectScope::Confined(project) => Some(project),
            };
            let rows: Vec<(Uuid, String, Vec<i32>)> = self
                .pool
                .transaction(None, async |tx| {
                    tx.query(TASK_REFS, &[&session_ids, &project])
                        .await?
                        .iter()
                        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?)))
                        .collect::<Result<_, RowError>>()
                        .map_err(TransactionError::from)
                })
                .await
                .map_err(DomainError::internal)?;
            for (session, role, numbers) in rows {
                if let Some(entry) = refs.get_mut(&session) {
                    let field = match role.as_str() {
                        "claimed" => &mut entry.claimed_task_refs,
                        "created" => &mut entry.created_task_refs,
                        _ => &mut entry.closed_task_refs,
                    };
                    *field = Some(Some(numbers));
                }
            }
            Ok(refs)
        })
    }

    /// The scope is not applied: Python counts the session's closed links from any
    /// project, and the caller has already admitted the session under its scope.
    fn closed_task_count(
        &self,
        session_id: Uuid,
        _scope: ProjectScope,
    ) -> BoxFut<'_, Result<i64, DomainError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(DomainError::internal)?;
            closed_task_count(&**client, session_id)
                .await
                .map_err(DomainError::internal)
        })
    }
}

/// The caller's answer is the same for every cause, so the log names it. The worker call has
/// already logged a full queue.
#[cfg(unix)]
fn release_refused(class: &'static str) -> DomainError {
    if class != QUEUE_FULL {
        tracing::warn!(target: "gobby.daemon", class, "composer release refused");
    }
    DomainError::new(
        DomainErrorClass::Unavailable,
        "Terminal manager not available",
    )
}

#[cfg(unix)]
struct WorkerComposer<C = WorkerLink> {
    worker: WorkerOps<C>,
    pool: Arc<Pool>,
}

#[cfg(unix)]
#[derive(Deserialize)]
#[serde(untagged)]
enum WorkerComposerResult {
    Released(String),
    Refused { error_code: String, error: String },
}

#[cfg(unix)]
impl<C: WorkerChannel + Send + Sync + 'static> WorkerComposer<C> {
    /// Asks the worker for the release, under the caller's lease.
    async fn ask(
        &self,
        session_id: &str,
        caller_session_id: Option<&str>,
    ) -> Result<String, DomainError> {
        let params = json!({"session_id": session_id, "caller_session_id": caller_session_id});
        let deadline = Instant::now() + INVOKE_DEADLINE;
        // A full queue is waited out on this worker and under this lease.
        let answer = match self.worker.under_lease(&self.pool).current() {
            None => Err("no_worker_attached"),
            Some(client) => client
                .invoke_classed("release_composer", params, deadline)
                .await
                .map_err(|(_, class)| class),
        };
        let reply = answer.map_err(release_refused)?;
        match serde_json::from_value(reply).map_err(DomainError::internal)? {
            WorkerComposerResult::Released(terminal) => Ok(terminal),
            WorkerComposerResult::Refused { error_code, error } => {
                let class = match error_code.as_str() {
                    "self_release" => DomainErrorClass::Forbidden,
                    "no_live_terminal" => DomainErrorClass::Missing,
                    "ledger_unavailable" => DomainErrorClass::Unavailable,
                    _ => DomainErrorClass::Internal,
                };
                Err(DomainError::new(class, error).with_detail(json!({"error_code": error_code})))
            }
        }
    }
}

#[cfg(unix)]
impl<C: WorkerChannel + Send + Sync + 'static> ComposerRelease for WorkerComposer<C> {
    fn release<'a>(
        &'a self,
        session_id: &'a str,
        caller_session_id: Option<&'a str>,
    ) -> BoxFut<'a, Result<String, DomainError>> {
        Box::pin(async move {
            let bound = crate::terminal_tools::terminal_for_session(
                &self.pool, session_id, None, "", None, false,
            )
            .await
            .map_err(|_| release_refused("terminal_lookup_failed"))?;
            if bound.is_none() {
                return Err(DomainError::new(
                    DomainErrorClass::Missing,
                    format!("Session {session_id} has no live terminal"),
                )
                .with_detail(json!({"error_code": "no_live_terminal"})));
            }
            self.ask(session_id, caller_session_id).await
        })
    }
}

#[cfg(unix)]
pub(crate) fn composer_worker(worker: WorkerOps, pool: Arc<Pool>) -> ComposerReleasePort {
    ComposerReleasePort(Arc::new(WorkerComposer { worker, pool }))
}

#[cfg(all(test, unix))]
#[path = "sessions/lost_lease_tests.rs"]
mod lost_lease_tests;
