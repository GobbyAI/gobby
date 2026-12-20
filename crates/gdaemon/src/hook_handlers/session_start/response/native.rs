use std::time::Instant;

use gobby_core::{
    admission::py_strip,
    hook_ledger::{EpochScope, Ledger},
    postgres_pool::Pool,
    route_family::BoxFut,
};
use gobby_ingress::{
    handlers::responses::{ClaimedTaskInfo, build_claimed_task_context},
    pipeline::ordering::ResponseObservers,
    seams::HandlerError,
};
use gobby_tasks::{
    detail::load_task,
    query::{ListFilters, list_tasks_snapshot},
};
use gobby_workflows::{
    engine::{
        driver::SessionBinding,
        native_driver::{ClaimMerge, DriverStore, HubDriverStore},
    },
    event::{HookEvent, HookResponse, SessionSource},
};
use serde_json::{Map, Value};
use time::OffsetDateTime;
use tokio_postgres::Client;
use uuid::Uuid;

use super::super::admission::{StartMode, StartRow};
use super::super::materialize::LifecycleRow;
use super::context_variables::{self, UserProfileReader};
use super::startup_claim::{self, ClaimOwner, ContextEvidence};
use super::{
    ContextMode, SessionStartResponsePorts, StartEffect, StartupClaim, StartupContext, log_effect,
};

pub trait SessionStartRuntime: Sync {
    fn schedule_compact_continuation<'a>(&'a self, row: &'a LifecycleRow) -> StartEffect<'a>;

    fn resolve_model<'a>(
        &'a self,
        source: SessionSource,
        model: &'a str,
    ) -> BoxFut<'a, Option<String>>;
}

/// Dormant response effects for one admitted delivery. The caller supplies
/// trusted ownership inputs independently of the hook payload.
pub struct NativeSessionStartResponse<'a> {
    pub pool: &'a Pool,
    pub profile: &'a dyn UserProfileReader,
    pub runtime: &'a dyn SessionStartRuntime,
    pub ledger: &'a Ledger,
    pub epoch_scope: EpochScope,
    pub received_at: OffsetDateTime,
    /// The delivery's deadline.
    pub deadline: Instant,
    pub claim_owner: ClaimOwner<'a>,
    pub active_task: Option<Uuid>,
    /// The configured TDD skill name, which a claim-cache repair needs for the skill keys.
    pub tdd_skill: Option<&'a str>,
    pub observers: Option<&'a dyn ResponseObservers>,
}

impl SessionStartResponsePorts for NativeSessionStartResponse<'_> {
    fn context<'a>(
        &'a self,
        _event: &'a HookEvent,
        row: &'a LifecycleRow,
        start_mode: &'a StartMode,
        pre_created: bool,
    ) -> StartEffect<'a, StartupContext> {
        Box::pin(async move {
            let row = &row.identity;
            let (session_ref, evidence, claimed_tasks) = context_evidence(self.pool, row).await?;
            let mode = startup_claim::decide_context(start_mode, &evidence, async || {
                startup_claim::claim_context(self.pool, row, self.claim_owner).await
            })
            .await;
            log_effect(
                "seed user profile",
                context_variables::seed_user_profile(self.pool, row, self.profile).await,
            );
            if matches!(mode, ContextMode::Full { .. }) {
                log_effect(
                    "reset agent context",
                    context_variables::reset_agent_context(self.pool, row).await,
                );
            }
            let (task_id, parts) = match self
                .task_context(row, &mode, claimed_tasks.as_ref(), pre_created)
                .await
            {
                Ok(context) => context,
                Err(error) => {
                    tracing::warn!(?error, session = %row.id, "could not build SessionStart task context");
                    (None, Vec::new())
                }
            };
            Ok(StartupContext {
                session_ref,
                task_id,
                mode,
                parts,
            })
        })
    }

    fn stamp_compact_notification<'a>(&'a self, row: &'a LifecycleRow) -> StartEffect<'a> {
        Box::pin(context_variables::stamp_compact_notification(
            self.pool,
            &row.identity,
            self.received_at,
        ))
    }

    fn schedule_compact_continuation<'a>(&'a self, row: &'a LifecycleRow) -> StartEffect<'a> {
        self.runtime.schedule_compact_continuation(row)
    }

    fn before_response<'a>(&'a self, row: Option<&'a LifecycleRow>) -> StartEffect<'a> {
        Box::pin(async move {
            if let Some(row) = row {
                log_effect(
                    "clear queued context",
                    context_variables::clear_queued_context(self.pool, &row.identity).await,
                );
            }
            self.ledger
                .bump_stop_epoch_for_machine(self.epoch_scope.machine(), Some(self.received_at))
                .await
                .map_err(|error| unavailable("rotate SessionStart stop epoch", &error))
        })
    }

    fn commit_context<'a>(
        &'a self,
        row: &'a LifecycleRow,
        claim: &'a StartupClaim,
    ) -> StartEffect<'a> {
        Box::pin(async move {
            startup_claim::commit_context(self.pool, &row.identity, claim).await?;
            Ok(())
        })
    }

    fn observe_model<'a>(
        &'a self,
        event: &'a HookEvent,
        row: Option<&'a LifecycleRow>,
    ) -> StartEffect<'a> {
        Box::pin(async move {
            let Some(row) = row else { return Ok(()) };
            if event.metadata.get("_native_subagent_binding") == Some(&Value::Bool(true)) {
                return Ok(());
            }
            let Some(name) = event
                .data
                .get("model")
                .and_then(Value::as_str)
                .map(py_strip)
                .filter(|name| !name.is_empty())
            else {
                return Ok(());
            };
            let canonical = self.runtime.resolve_model(row.identity.source, name).await;
            let Some(model) = canonical
                .as_deref()
                .or_else(|| name.contains('-').then_some(name))
            else {
                return Ok(());
            };
            let row = &row.identity;
            let provider = row.source.as_str();
            self.pool.transaction(None, async |txn| {
                txn.execute(
                    "UPDATE sessions SET model = $6, updated_at = now()
                     WHERE id = $1 AND machine_id = $2 AND project_id = $3 AND external_id = $4 AND source = $5",
                    &[&row.id, &row.machine_id, &row.project_id, &row.external_id, &provider, &model],
                ).await
            }).await.map_err(|error| unavailable("record SessionStart model", &error))?;
            Ok(())
        })
    }

    fn broadcast<'a>(
        &'a self,
        event: &'a HookEvent,
        response: &'a HookResponse,
    ) -> StartEffect<'a> {
        Box::pin(async move {
            if let Some(observers) = self.observers {
                observers
                    .broadcast(event, response)
                    .await
                    .map_err(|error| unavailable("publish SessionStart frame", &error))?;
            }
            Ok(())
        })
    }
}

impl NativeSessionStartResponse<'_> {
    async fn task_context(
        &self,
        row: &StartRow,
        mode: &ContextMode,
        cache: Option<&Map<String, Value>>,
        pre_created: bool,
    ) -> Result<(Option<String>, Vec<(String, String)>), HandlerError> {
        let session = row.id.to_string();
        let project = row.project_id.to_string();
        let mut client = self
            .pool
            .get()
            .await
            .map_err(|error| unavailable("open SessionStart task read", &error))?;
        if let Some(task_id) = self.active_task.map(|id| id.to_string())
            && let Some(task) = read_owned_task(&client, &task_id, &project, &session).await
        {
            drop(client);
            if pre_created {
                return Ok((Some(task_id), Vec::new()));
            }
            let title = task
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Unknown Task");
            let text = format!("You are working on task: {title} ({task_id})");
            log_effect(
                "persist active task context",
                context_variables::persist_task_context(self.pool, row, &text).await,
            );
            return Ok((
                Some(task_id),
                vec![(
                    "active_task".into(),
                    format!("## Active Task Context\n\n{text}"),
                )],
            ));
        }
        let tasks: Vec<_> = if let Some(cache) = cache {
            let mut tasks = Vec::new();
            for id in cache.keys() {
                if let Some(task) = read_owned_task(&client, id, &project, &session).await {
                    tasks.push(task);
                }
            }
            tasks
        } else {
            list_tasks_snapshot(
                &mut client,
                &ListFilters {
                    project: Some(&project),
                    owner: Some(&session),
                    ..ListFilters::default()
                },
                50,
                0,
            )
            .await
            .map_err(|error| unavailable("list SessionStart tasks", &error))?
            .rows
            .into_iter()
            .filter_map(|(task, _)| match task {
                Value::Object(fields) => Some(fields),
                _ => None,
            })
            .collect()
        };
        drop(client);
        log_effect("reconcile claim cache", self.reconcile_claims(row).await);
        let tasks: Vec<_> = tasks
            .iter()
            .filter_map(|task| {
                Some(ClaimedTaskInfo {
                    reference: task.get("ref")?.as_str()?,
                    title: task.get("title")?.as_str()?,
                    status: if task.get("state")?["is_closed"] == true {
                        "closed"
                    } else if task.get("state")?["is_escalated"] == true {
                        "escalated"
                    } else {
                        "ready"
                    },
                })
            })
            .collect();
        let parts = build_claimed_task_context(&tasks, *mode == ContextMode::Live)
            .map(|text| ("claimed_tasks".into(), text))
            .into_iter()
            .collect();
        Ok((None, parts))
    }

    /// Repair the stored claim cache from the tasks the settled row owns in its own project.
    /// A cache that already matches is not written.
    ///
    /// The repair's cutoff is half the time left before the delivery's deadline. The merge
    /// starts no attempt and writes nothing after it, but its server timeouts apply to each
    /// statement, so it can run past the cutoff. The outer bound, halfway from the cutoff to the
    /// deadline, limits how long the response waits. A merge dropped there closes its
    /// connection, whose statement ends on the server within one statement bound. With no time
    /// left the repair is skipped.
    async fn reconcile_claims(&self, row: &StartRow) -> Result<(), HandlerError> {
        let now = Instant::now();
        let left = self.deadline.saturating_duration_since(now);
        if left.is_zero() {
            return Err(unavailable(
                "skip SessionStart claim repair",
                &"deadline spent",
            ));
        }
        let claims = ClaimMerge {
            keep_matching: true,
            deadline: Some(now + left / 2),
            reconcile: true,
            tdd_skill: self.tdd_skill.map(str::to_owned),
            binding: Some(SessionBinding {
                session_id: row.id,
                machine_id: row.machine_id,
                project_id: row.project_id,
                source: row.source.as_str().to_owned(),
                external_id: row.external_id.clone(),
                // A claim repair runs no tool for an agent.
                agent_matches: false,
            }),
            ..ClaimMerge::default()
        };
        let store = HubDriverStore::new(self.pool);
        let changes = Map::new();
        let repair = store.merge(row.id, &changes, &claims);
        match tokio::time::timeout_at((now + left * 3 / 4).into(), repair).await {
            Ok(merged) => {
                merged.map_err(|error| unavailable("reconcile SessionStart claims", &error))
            }
            Err(elapsed) => Err(unavailable("reconcile SessionStart claims", &elapsed)),
        }
    }
}

async fn read_owned_task(
    client: &Client,
    id: &str,
    project: &str,
    session: &str,
) -> Option<Map<String, Value>> {
    match load_task(client, id).await {
        Ok(task) => task.filter(|task| {
            task.get("project_id").and_then(Value::as_str) == Some(project)
                && task.get("claimed_by_session_id").and_then(Value::as_str) == Some(session)
                && task
                    .get("state")
                    .and_then(|state| state["is_closed"].as_bool())
                    == Some(false)
        }),
        Err(error) => {
            tracing::debug!(?error, session, "could not read SessionStart claimed task");
            None
        }
    }
}

async fn context_evidence(
    pool: &Pool,
    row: &StartRow,
) -> Result<(Option<String>, ContextEvidence, Option<Map<String, Value>>), HandlerError> {
    let provider = row.source.as_str();
    let client = pool
        .get()
        .await
        .map_err(|error| unavailable("open SessionStart context read", &error))?;
    let evidence = client.query_opt(
        "SELECT s.seq_num, p.name, s.startup_claim_state, s.message_count, s.turn_count, v.variables
         FROM sessions s JOIN projects p ON p.id = s.project_id
         LEFT JOIN session_variables v ON v.session_id = s.id
         WHERE s.id = $1 AND s.machine_id = $2 AND s.project_id = $3 AND s.external_id = $4 AND s.source = $5",
        &[&row.id, &row.machine_id, &row.project_id, &row.external_id, &provider],
    ).await.map_err(|error| unavailable("read SessionStart context evidence", &error))?;
    let Some(evidence) = evidence else {
        return Err(HandlerError::SeamUnavailable {
            message: "settled row no longer owns SessionStart context".into(),
        });
    };
    let variables: Option<Value> = evidence.get(5);
    let flag = |key| variables.as_ref().and_then(|vars| vars.get(key)) == Some(&Value::Bool(true));
    let name: Option<String> = evidence.get(1);
    let seq: Option<i32> = evidence.get(0);
    let session_ref = seq.filter(|seq| *seq != 0).map(|seq| {
        let project = name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| row.project_id.to_string());
        format!("{project}#{seq}")
    });
    let context = ContextEvidence {
        pending_context_reset: flag("pending_context_reset"),
        agent_context_injected: flag("_agent_context_injected"),
        startup_claim_committed: evidence.get::<_, &str>(2) == "committed",
        help_deferred_activation: flag("_help_deferred_activation"),
        message_count: evidence.get::<_, Option<i32>>(3).unwrap_or_default().into(),
        turn_count: evidence.get::<_, Option<i32>>(4).unwrap_or_default().into(),
    };
    let claimed_tasks = variables
        .filter(|variables| variables["task_claimed"] == true)
        .and_then(|mut variables| match variables["claimed_tasks"].take() {
            Value::Object(tasks) if !tasks.is_empty() => Some(tasks),
            _ => None,
        });
    Ok((session_ref, context, claimed_tasks))
}

fn unavailable(operation: &str, error: &impl std::fmt::Debug) -> HandlerError {
    HandlerError::SeamUnavailable {
        message: format!("{operation}: {error:?}"),
    }
}
