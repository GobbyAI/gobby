//! The native relaunch of runs that a daemon stop parked.
//!
//! No production caller: Python relaunches parked runs until the cutover (D78).
//!
//! The original's credential ends before its successor exists. The successor is stored as
//! `prepared`, as `launch_requested` with its terminal before the launch, and as
//! `runtime_persisted` once its process runs. Then the session is handed over. A daemon that
//! stops in between leaves the phase from which [`SpawnHost::settle_relaunches`] goes on.

mod plan;

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use deadpool_postgres::tokio_postgres::Row;
use gobby_agents::capture::TerminalIncarnation;
use gobby_agents::runs::relaunch::{self as transitions, Preparation, RelaunchError, Rollback};
use gobby_agents::spawn_initial_variables::SpawnVariableReasoning;
use gobby_agents::spawn_prepare::FreshSpawn;
use gobby_core::postgres_pool::Transaction;
use gobby_terminals::repository::{self, State};
use gobby_terminals::workspace_placement::{
    PlacementAttempt, bind_owned, insert_pending, reserve_spawn_pane, rollback_owned,
};
use gobby_terminals::write::verified_submit::{
    LaunchPromptMarker, launch_prompt_marker, reserve_launch_prompt_in,
};
use serde_json::{Value, json};
use tokio::time::Instant;
use uuid::Uuid;

use crate::hub_launch::HubLaunchRequest;
use crate::hub_launch::composition::{
    AdmittedLaunch, LaunchIdentity, LaunchOutcome, LaunchReceipt, LaunchRoute,
};
use crate::node_commands::SpawnPayload;
use crate::nodes::agents::{codex_prompt::typed_prompt, commands::PREPARE_TIMEOUT};
use crate::wake_host::{LaunchPromptDelivery, PROMPT_WINDOW};

use self::plan::{Parked, Plan, text};
use super::admission::{Attempt, Seat, pending_terminal};
use super::{
    LAUNCH_PROMPT_FOCUS_EXPIRED, LAUNCH_PROMPT_NOT_READY, LAUNCH_PROMPT_UNCONFIRMED, LaunchPlan,
    SpawnEndpoint, SpawnError, SpawnHost, TerminalHealth, dispatch, launch_prompt_source,
};

/// Failed relaunches after which a run waits for the reaper.
const FAILURE_LIMIT: i32 = 3;
const NOT_PARKED: &str = "resume_original_not_parked";

/// How one relaunch ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Relaunch {
    /// `run` owns the session and its provider process is live.
    Started { run: Uuid },
    /// Nothing runs. `run` is the successor, when one was created.
    Refused { run: Option<Uuid>, error: String },
    /// The launch of `run` has no proved outcome. It is not repeated until its terminal is
    /// proved dead.
    InDoubt { run: Uuid },
}

fn refused(run: Option<Uuid>, error: impl Into<String>) -> Relaunch {
    Relaunch::Refused {
        run,
        error: error.into(),
    }
}

/// A successor and what its launch attempt holds.
struct Successor {
    relaunch: transitions::Relaunch,
    attempt: Attempt,
}

impl Successor {
    fn new(
        relaunch: transitions::Relaunch,
        identity: LaunchIdentity,
        placement: Option<PlacementAttempt>,
    ) -> Self {
        Self {
            attempt: Attempt {
                actor: identity.parent_session_id,
                identity,
                claimed_task: None,
                docs_task: false,
                seat: Seat::Resumed {
                    previous_run: Some(relaunch.original),
                },
                placement,
            },
            relaunch,
        }
    }
}

/// A successor of an earlier attempt whose start was not settled.
struct Unsettled {
    successor: Successor,
    phase: String,
    prompt: bool,
}

impl SpawnHost {
    /// Relaunch one parked run in its recorded provider session.
    pub async fn relaunch(self: &Arc<Self>, original: Uuid) -> Result<Relaunch, SpawnError> {
        let relaunch = async {
            let _guard = self.relaunch_lock.lock().await;
            self.relaunch_from(original, false).await
        };
        self.fence.clone().scope(relaunch).await
    }

    /// Settle the successors an earlier daemon left before their hand-off, or handed over by
    /// their first hook before their start was recorded or their prompt confirmed. Returns how
    /// many were settled.
    pub async fn settle_relaunches(self: &Arc<Self>) -> Result<usize, SpawnError> {
        let settle = async {
            let _guard = self.relaunch_lock.lock().await;
            if !self.authorized().await {
                return Err(SpawnError::Unavailable);
            }
            let mut settled = 0;
            for unsettled in self.unsettled_relaunches().await? {
                settled += usize::from(self.settle_relaunch(unsettled).await);
            }
            Ok(settled)
        };
        self.fence.clone().scope(settle).await
    }

    /// Relaunch the parked runs that no task owns. Returns how many were relaunched.
    pub async fn retry_parked(self: &Arc<Self>) -> Result<usize, SpawnError> {
        self.fence.clone().scope(self.retry_parked_scoped()).await
    }

    async fn retry_parked_scoped(self: &Arc<Self>) -> Result<usize, SpawnError> {
        let _guard = self.relaunch_lock.lock().await;
        if !self.authorized().await {
            return Err(SpawnError::Unavailable);
        }
        let rows = self
            .pool
            .read_snapshot(async |tx| {
                tx.query(
                    "SELECT r.id FROM agent_runs r JOIN sessions s ON s.id = r.child_session_id
                     WHERE r.task_id IS NULL AND r.machine_id = $1 AND r.status = 'cancelled'
                       AND r.terminal_reason = 'daemon_stop' AND s.agent_run_id = r.id
                       AND s.status <> 'deleted'
                       AND COALESCE(r.resume_metadata_json ->> 'daemon_stop_resume_consumed_at', '') = ''
                       AND COALESCE(r.resume_metadata_json ->> 'daemon_stop_orphan_reap_started_at', '') = ''
                       AND COALESCE(r.resume_metadata_json ->> 'daemon_stop_orphan_reap_requested_at', '') = ''
                       AND COALESCE((r.resume_metadata_json ->> $2)::timestamptz,
                                    r.completed_at, r.updated_at, r.created_at)
                           > now() - interval '24 hours'
                     ORDER BY r.created_at, r.id LIMIT 20",
                    &[&self.machine, &transitions::PARKED_SINCE],
                )
                .await
            })
            .await
            .map_err(|_| SpawnError::Failed)?;
        let mut relaunched = 0;
        for row in rows {
            let run: Uuid = row.try_get(0).map_err(|_| SpawnError::Failed)?;
            if !self.may_retry(run).await? {
                continue;
            }
            match self.relaunch_from(run, false).await {
                Ok(Relaunch::Started { .. }) => relaunched += 1,
                Ok(Relaunch::InDoubt { .. }) => {}
                Err(SpawnError::Unavailable) => return Err(SpawnError::Unavailable),
                Ok(Relaunch::Refused { .. }) | Err(SpawnError::Failed) => {
                    // A parked successor has taken the count over.
                    if self.parked(run).await?.is_some() {
                        transitions::count_failure(&self.pool, run)
                            .await
                            .map_err(|_| SpawnError::Failed)?;
                    }
                }
            }
        }
        Ok(relaunched)
    }

    async fn may_retry(&self, run: Uuid) -> Result<bool, SpawnError> {
        Ok(self
            .parked(run)
            .await?
            .is_some_and(|parked| transitions::failures(&parked.metadata) < FAILURE_LIMIT))
    }

    /// Append the successor to the session. `Err` holds the refusal; nothing is written then.
    async fn prepare_successor(
        &self,
        parked: &Parked,
        plan: &Plan,
        endpoint: Option<&SpawnEndpoint>,
        run: Uuid,
    ) -> Result<Result<(), String>, SpawnError> {
        let mut metadata = transitions::inherited(&parked.metadata);
        let mut variables = metadata
            .get("initial_variables")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        variables.insert("daemon_stop_resume".into(), json!(true));
        variables.insert("resumed_from_agent_run_id".into(), json!(parked.run));
        let context = endpoint.and_then(|endpoint| endpoint.local_context.clone());
        let (route, observation) = context.unwrap_or_default();
        variables.insert("_local_context_route".into(), route);
        variables.insert("_local_context_observation".into(), observation);
        metadata.insert("initial_variables".into(), json!(&variables));
        metadata.insert("provider_native_session_id".into(), json!(&plan.thread));
        metadata.insert("spawn_host_generation".into(), json!(self.generation));
        let id = |key| text(&metadata, key).and_then(|id| Uuid::parse_str(id).ok());
        let spawn = FreshSpawn {
            child_id: parked.child,
            run_id: run,
            external_id: None,
            parent_session_id: plan.parent,
            project_id: plan.project,
            machine_id: self.machine,
            provider: &parked.provider,
            agent_name: parked.agent.as_deref(),
            spawned_by_agent_id: None,
            workflow_name: text(&metadata, "workflow"),
            git_branch: text(&metadata, "branch_name"),
            workspace_path: Some(&plan.cwd),
            owns_workspace: true,
            is_local: endpoint.map_or(parked.is_local, |endpoint| endpoint.launch.is_local),
            sandbox_enabled: true,
            sandbox_policy_hash: None,
            prompt: &plan.prompt,
            model: endpoint
                .map(|endpoint| endpoint.launch.model.as_str())
                .or(parked.model.as_deref()),
            reasoning: SpawnVariableReasoning {
                requested_effort: text(&metadata, "requested_reasoning_effort"),
                effective_effort: text(&metadata, "effective_reasoning_effort"),
                required: metadata.get("reasoning_required") == Some(&Value::Bool(true)),
                status: text(&metadata, "reasoning_status").unwrap_or("not_requested"),
            },
            reasoning_message: text(&metadata, "reasoning_message"),
            timeout_seconds: parked.timeout,
            worktree_id: id("worktree_id"),
            clone_id: id("clone_id"),
            claimed_session_id: parked.claimed,
            task_lease: None,
            initial_variables: &variables,
            resume_metadata: Some(&metadata),
        };
        let prepared = transitions::prepare(
            &self.pool,
            parked.run,
            &parked.metadata,
            &spawn,
            async |tx| parked.recheck(tx, plan.project).await,
        )
        .await;
        match prepared {
            Ok(Preparation::Prepared) => Ok(Ok(())),
            Ok(Preparation::Changed) => Ok(Err(NOT_PARKED.to_owned())),
            Ok(Preparation::Refused(error)) => Ok(Err(error)),
            Err(RelaunchError::Prepare(error)) => {
                Ok(Err(format!("resume_preflight_failed:{error}")))
            }
            Err(_) => Err(SpawnError::Failed),
        }
    }

    /// The caller holds the relaunch lock. `revoked` when the original's credential has ended.
    async fn relaunch_from(
        self: &Arc<Self>,
        original: Uuid,
        revoked: bool,
    ) -> Result<Relaunch, SpawnError> {
        if !self.authorized().await {
            return Err(SpawnError::Unavailable);
        }
        let Some(parked) = self.parked(original).await? else {
            return Ok(refused(None, NOT_PARKED));
        };
        let mut plan = match self.plan(&parked).await? {
            Ok(plan) => plan,
            Err(error) => return Ok(refused(None, error)),
        };
        let endpoint = match &parked.model {
            Some(model) => {
                let prepared = self
                    .io
                    .local_endpoint(self.machine, &parked.provider, model);
                match prepared.await {
                    Ok(endpoint) => endpoint,
                    Err(error) => return Ok(refused(None, error)),
                }
            }
            None => None,
        };
        // Loading a model can take minutes.
        if !self.authorized().await {
            return Err(SpawnError::Unavailable);
        }
        if endpoint.is_some() {
            // Its definition or project may have gone meanwhile.
            plan = match self.plan(&parked).await? {
                Ok(plan) => plan,
                Err(error) => return Ok(refused(None, error)),
            };
        }
        // A selected endpoint brings its own key.
        let own_key = if endpoint
            .as_ref()
            .is_none_or(|endpoint| endpoint.launch.api_base.is_none())
        {
            match dispatch::own_key(&*self.io, &plan.definition).await {
                Ok(key) => key,
                Err(error) => return Ok(refused(None, error)),
            }
        } else {
            None
        };
        if !revoked && !self.io.compensate(original, false).await {
            return Ok(refused(None, "resume_credential_not_revoked"));
        }
        let run = Uuid::new_v4();
        let successor = self.prepare_successor(&parked, &plan, endpoint.as_ref(), run);
        if let Err(error) = successor.await? {
            return Ok(refused(None, error));
        }
        let terminal = Uuid::new_v4();
        let identity = LaunchIdentity {
            attempt_id: run,
            machine_id: self.machine,
            project_id: plan.project,
            run_id: run,
            child_session_id: parked.child,
            parent_session_id: plan.parent,
            terminal_id: Some(terminal),
        };
        let relaunch = transitions::Relaunch {
            original,
            successor: run,
            child_session: parked.child,
        };
        let mut payload = plan.payload(&parked, &identity, terminal);
        dispatch::use_own_endpoint(&mut payload, &plan.definition, own_key);
        if let Some(endpoint) = &endpoint {
            dispatch::use_endpoint(&mut payload, &endpoint.launch);
        }
        let mut prompt = None;
        if let Some(source) = launch_prompt_source(&payload) {
            prompt = self.launch_attention.as_ref().and_then(|host| {
                host.register_launch_prompt(&identity, source, true, self.fence.clone())
            });
            if prompt.is_none() {
                self.take_back(relaunch).await;
                return Ok(refused(Some(run), LAUNCH_PROMPT_NOT_READY));
            }
        }

        let deadline = Instant::now() + PREPARE_TIMEOUT;
        let mut preparation = self.io.prepare_hub(&payload, &plan.cwd);
        let launch = match tokio::time::timeout_at(deadline, &mut preparation).await {
            Ok(launch) => launch.ok(),
            Err(_) => {
                // It may still issue a credential, which only a finished one lets us revoke.
                let _ = preparation.await;
                None
            }
        };
        if !self.authorized().await {
            return Err(SpawnError::Unavailable);
        }
        let attached = match (&mut prompt, &launch) {
            (Some(prompt), Some(launch)) => launch
                .prompt_path
                .clone()
                .map(|path| prompt.attach_prompt(path))
                .is_some(),
            _ => true,
        };
        let Some(launch) = launch.filter(|_| attached) else {
            self.take_back(relaunch).await;
            return Ok(refused(Some(run), "resume_sandbox_failed_closed"));
        };

        let target = match self.resolve_placement(&parked, plan.project).await? {
            Ok(target) => target,
            Err(code) => return self.refuse_placement(relaunch, &identity, code).await,
        };
        let placement = target.as_ref().map(|_| PlacementAttempt {
            pane_id: Uuid::new_v4(),
            terminal_id: terminal,
            attempt_id: run,
        });
        if placement.is_some_and(|placement| !self.mark_placement(placement)) {
            return self
                .refuse_placement(relaunch, &identity, "placement_unavailable")
                .await;
        }
        let requested = transitions::advance(
            &self.pool,
            relaunch,
            "prepared",
            "launch_requested",
            async |tx| {
                let title = parked.agent.as_deref();
                let row = pending_terminal(&identity, terminal, terminal, title, Utc::now());
                if let (Some(target), Some(placement)) = (&target, placement) {
                    reserve_spawn_pane(tx, target, placement, self.machine, plan.project).await?;
                    insert_pending(tx, placement, &row).await?;
                } else {
                    repository::insert(tx, &row).await?;
                }
                tx.execute(
                    "UPDATE agent_runs SET terminal_id = $2 WHERE id = $1",
                    &[&run, &terminal],
                )
                .await?;
                if prompt.is_some() {
                    // Before the process exists, so none is handed over without its prompt.
                    tx.execute(
                        "UPDATE agent_runs SET resume_metadata_json = resume_metadata_json
                             || '{\"native_spawn_phase\":\"prompt\"}'::jsonb
                         WHERE id = $1",
                        &[&run],
                    )
                    .await?;
                }
                Ok::<_, anyhow::Error>(())
            },
        )
        .await;
        if !matches!(requested, Ok(Some(()))) {
            if let Some(placement) = placement {
                self.release_placement(placement);
                if requested.is_err() {
                    return self
                        .refuse_placement(relaunch, &identity, "not_found")
                        .await;
                }
            }
            self.take_back(relaunch).await;
            return Ok(refused(Some(run), "resume_launch_phase_cas_failed"));
        }

        let successor = Successor::new(relaunch, identity, placement);
        if !self.authorized().await {
            return Err(SpawnError::Unavailable);
        }
        let pid = match self
            .launch_successor(&successor, &payload, &launch, deadline)
            .await
        {
            LaunchOutcome::HubReply(reply) if reply.success => reply.pid,
            LaunchOutcome::HubReply(_)
            | LaunchOutcome::NodeRefused(_)
            | LaunchOutcome::NotDispatched => {
                return Ok(if self.bury(&successor).await {
                    refused(Some(run), "resume_spawn_failed")
                } else {
                    Relaunch::InDoubt { run }
                });
            }
            LaunchOutcome::InDoubt | LaunchOutcome::NodeAccepted(_) => {
                return Ok(Relaunch::InDoubt { run });
            }
        };
        if !self
            .record_start(&successor, "launch_requested", pid, prompt.is_some())
            .await
        {
            return Ok(Relaunch::InDoubt { run });
        }
        self.release_settled_placement(&successor.attempt).await;
        self.schedule_codex_prompt(successor.attempt.identity.clone(), typed_prompt(&payload));
        if let Some(mut prompt) = prompt {
            let window = Instant::now() + PROMPT_WINDOW;
            let delivery = self
                .deliver_and_settle_prompt(&prompt, &successor.attempt, false, window)
                .await;
            let reason = match delivery {
                LaunchPromptDelivery::Confirmed(_) => None,
                // The process goes on without its prompt, and its parent is told.
                LaunchPromptDelivery::OperatorDraft(bound) => {
                    prompt.retire_artifact();
                    self.settle_launch_draft(&prompt, &successor.attempt, false, &bound)
                        .await;
                    None
                }
                LaunchPromptDelivery::NotReady => Some(LAUNCH_PROMPT_NOT_READY),
                LaunchPromptDelivery::FocusExpired => Some(LAUNCH_PROMPT_FOCUS_EXPIRED),
                LaunchPromptDelivery::Unconfirmed(_) => Some(LAUNCH_PROMPT_UNCONFIRMED),
            };
            drop(prompt);
            if let Some(reason) = reason {
                return Ok(
                    if self.stop(&successor).await && self.bury(&successor).await {
                        refused(Some(run), reason)
                    } else {
                        Relaunch::InDoubt { run }
                    },
                );
            }
            if !self
                .record_start(&successor, "launch_requested", None, false)
                .await
            {
                return Ok(Relaunch::InDoubt { run });
            }
        }
        let message = format!(
            "Child agent relaunched after daemon restart as run {run}; session state preserved."
        );
        Ok(
            if self
                .hand_over(&successor, "agent_relaunched", &message)
                .await
            {
                Relaunch::Started { run }
            } else {
                Relaunch::InDoubt { run }
            },
        )
    }

    async fn launch_successor(
        &self,
        successor: &Successor,
        payload: &SpawnPayload,
        plan: &LaunchPlan,
        deadline: Instant,
    ) -> LaunchOutcome {
        let identity = &successor.attempt.identity;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return LaunchOutcome::NotDispatched;
        }
        let machine = identity.machine_id.to_string();
        let route = LaunchRoute::Hub(HubLaunchRequest {
            argv: &plan.argv,
            env: &plan.env,
            project_id: &payload.project_id,
            machine_id: &machine,
            child_session_id: &payload.session_id,
            parent_session_id: payload.parent_session_id.as_deref().unwrap_or_default(),
            agent_run_id: &payload.run_id,
            title: payload.agent_name.as_deref(),
            auth_cli: &payload.provider,
            cwd: &plan.cwd,
            timeout_ms: NonZeroU32::new(remaining.as_millis() as u32).unwrap_or(NonZeroU32::MIN),
            retry_terminal_id: Some(&payload.terminal_id),
        });
        let launch = AdmittedLaunch {
            identity: identity.clone(),
            route,
        };
        let receipt = tokio::time::timeout_at(deadline, self.io.launch(launch, deadline)).await;
        let outcome = match receipt {
            Ok(LaunchReceipt {
                identity: launched,
                outcome,
            }) if launched == *identity => outcome,
            _ => return LaunchOutcome::InDoubt,
        };
        if let LaunchOutcome::HubReply(reply) = &outcome {
            let same = |text: Option<&str>, id: Option<Uuid>| {
                text.and_then(|text| text.parse().ok()) == id
            };
            if reply.success
                && !(same(reply.terminal_id.as_deref(), identity.terminal_id)
                    && same(Some(&reply.run_id), Some(identity.run_id))
                    && same(
                        reply.child_session_id.as_deref(),
                        Some(identity.child_session_id),
                    ))
            {
                return LaunchOutcome::InDoubt;
            }
        }
        outcome
    }

    /// Record the live process. With a prompt still to deliver the phase stays, so a daemon that
    /// stops before the confirmation leaves a process that is stopped.
    async fn record_start(
        &self,
        successor: &Successor,
        from: &str,
        pid: Option<i64>,
        prompt: bool,
    ) -> bool {
        let id = &successor.attempt.identity;
        let to = if prompt { from } else { "runtime_persisted" };
        let pid = pid.and_then(|pid| i32::try_from(pid).ok());
        let written = transitions::advance(&self.pool, successor.relaunch, from, to, async |tx| {
            tx.execute(
                "UPDATE agent_runs SET status = 'running', pid = COALESCE($2, pid),
                     started_at = COALESCE(started_at, now()), updated_at = now()
                 WHERE id = $1",
                &[&id.run_id, &pid],
            )
            .await?;
            if let Some(placement) = successor.attempt.placement {
                let row = repository::get(tx, placement.terminal_id)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("launch placement terminal is missing"))?;
                anyhow::ensure!(
                    bind_owned(tx, placement, &row).await?,
                    "launch placement is no longer owned"
                );
            }
            if prompt {
                let terminal = id
                    .terminal_id
                    .ok_or_else(|| anyhow::anyhow!("launch terminal missing"))?;
                let row = repository::get_for_update(tx, terminal)
                    .await?
                    .filter(|row| row.agent_run_id == Some(id.run_id))
                    .ok_or_else(|| anyhow::anyhow!("launch terminal missing"))?;
                reserve_launch_prompt_in(tx, &row, &format!("launch:{}", id.attempt_id)).await?;
                let phase = json!({"native_spawn_phase": "prompt",
                    "native_spawn_prompt_terminal_generation": row.attempt_generation});
                tx.execute(
                    "UPDATE agent_runs SET resume_metadata_json = resume_metadata_json || $2
                     WHERE id = $1",
                    &[&id.run_id, &phase],
                )
                .await?;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await;
        if !matches!(written, Ok(Some(()))) {
            tracing::warn!(run_id = %id.run_id, "Relaunched agent start was not committed");
            return false;
        }
        true
    }

    /// Hand the session to a live successor and tell its parent once.
    async fn hand_over(&self, successor: &Successor, event: &str, content: &str) -> bool {
        let id = &successor.attempt.identity;
        if let Err(error) = transitions::finalize(&self.pool, successor.relaunch).await {
            tracing::warn!(run_id = %id.run_id, %error, "Relaunched agent was not handed over");
            return false;
        }
        let message = Uuid::new_v5(
            &Uuid::NAMESPACE_URL,
            format!("gobby:agent-relaunch:{event}:{}", id.run_id).as_bytes(),
        );
        let metadata = json!({"child_session_id": id.child_session_id, "event": event,
            "run_id": id.run_id});
        let told = self
            .pool
            .transaction(None, async |tx| {
                tx.execute(
                    "INSERT INTO inter_session_messages
                     (id, from_session, to_session, content, priority, sent_at, message_type,
                      metadata_json)
                     VALUES ($1, $2, $3, $4, 'normal', now(), 'agent_recovery', $5)
                     ON CONFLICT (id) DO NOTHING",
                    &[
                        &message,
                        &id.child_session_id,
                        &id.parent_session_id,
                        &content,
                        &metadata,
                    ],
                )
                .await
            })
            .await;
        if let Err(error) = told {
            tracing::warn!(run_id = %id.run_id, %error, "Parent was not told of the relaunch");
        }
        true
    }

    /// Give the session of a successor that never launched back to the original. Until its
    /// credential is revoked the successor stays, and [`Self::settle_relaunches`] repeats this.
    async fn take_back(&self, relaunch: transitions::Relaunch) -> bool {
        self.io.compensate(relaunch.successor, false).await
            && matches!(
                transitions::rollback_prepared(&self.pool, relaunch).await,
                Ok(Rollback::RolledBack)
            )
    }

    async fn refuse_placement(
        &self,
        relaunch: transitions::Relaunch,
        identity: &LaunchIdentity,
        code: &str,
    ) -> Result<Relaunch, SpawnError> {
        let run = relaunch.successor;
        let successor = Successor::new(relaunch, identity.clone(), None);
        if !self.bury(&successor).await {
            tracing::warn!(run_id = %run, "Refused relaunch was not parked");
        }
        Ok(refused(Some(run), format!("placement_error:{code}")))
    }

    /// Stop a live successor. `true` once its process is proved dead.
    async fn stop(&self, successor: &Successor) -> bool {
        let id = &successor.attempt.identity;
        let Some(terminal) = id.terminal_id else {
            return false;
        };
        let row = self
            .pool
            .read_snapshot(async |tx| repository::get(tx, terminal).await)
            .await;
        let Ok(Some(row)) = row else {
            return false;
        };
        if row.agent_run_id != Some(id.run_id) || !self.holds_lease().await {
            return false;
        }
        row.state == State::Exited
            || self
                .io
                .stop_unsettled_launch(id.run_id, TerminalIncarnation::from(&row))
                .await
    }

    /// Park a successor whose process never ran or is proved dead, once its terminal is stored
    /// as exited and its credential has ended. Each step can be repeated after a daemon stop.
    async fn bury(&self, successor: &Successor) -> bool {
        let id = &successor.attempt.identity;
        let placement = successor.attempt.placement;
        let exited = self
            .pool
            .transaction(None, async |tx: &Transaction<'_>| {
                tx.execute(
                    "UPDATE agent_runs SET resume_metadata_json = resume_metadata_json
                         - 'native_spawn_phase' - 'native_spawn_prompt_terminal_generation'
                     WHERE id = $1",
                    &[&id.run_id],
                )
                .await?;
                if let Some(terminal) = id.terminal_id {
                    repository::exit_run_terminal_in(tx, terminal, &[]).await?;
                    if let Some(placement) = placement
                        && let Some(row) = repository::get(tx, terminal).await?
                    {
                        rollback_owned(tx, placement, &row).await?;
                    }
                }
                Ok::<_, anyhow::Error>(())
            })
            .await;
        if exited.is_err() {
            return false;
        }
        self.release_settled_placement(&successor.attempt).await;
        self.io.compensate(id.run_id, false).await
            && matches!(
                transitions::park(&self.pool, successor.relaunch).await,
                Ok(true)
            )
    }

    async fn unsettled_relaunches(&self) -> Result<Vec<Unsettled>, SpawnError> {
        let rows = self
            .pool
            .read_snapshot(async |tx| {
                tx.query(
                    "SELECT r.id, r.resume_metadata_json ->> 'resumed_from_run_id',
                            r.child_session_id, r.parent_session_id, s.project_id, r.terminal_id,
                            t.spawn_key, r.resume_metadata_json ->> 'daemon_stop_resume_phase',
                            COALESCE(r.resume_metadata_json ->> 'native_spawn_phase' = 'prompt', false)
                     FROM agent_runs r JOIN sessions s ON s.id = r.child_session_id
                     LEFT JOIN terminals t ON t.id = r.terminal_id
                     WHERE r.machine_id = $1 AND r.status IN ('pending', 'running')
                       AND (r.resume_metadata_json ->> 'daemon_stop_resume_phase'
                               IN ('prepared', 'launch_requested', 'runtime_persisted')
                           OR (r.resume_metadata_json ->> 'daemon_stop_resume_phase' = 'finalized'
                               AND (r.status = 'pending'
                                   OR r.resume_metadata_json ->> 'native_spawn_phase' = 'prompt')))
                     ORDER BY r.created_at, r.id",
                    &[&self.machine],
                )
                .await
            })
            .await
            .map_err(|_| SpawnError::Failed)?;
        let read = |row: &Row| -> anyhow::Result<Unsettled> {
            let run = row.try_get(0)?;
            let child = row.try_get(2)?;
            let terminal: Option<Uuid> = row.try_get(5)?;
            let key: Option<String> = row.try_get(6)?;
            let relaunch = transitions::Relaunch {
                original: row.try_get::<_, Option<&str>>(1)?.unwrap_or("").parse()?,
                successor: run,
                child_session: child,
            };
            let identity = LaunchIdentity {
                attempt_id: run,
                machine_id: self.machine,
                project_id: row.try_get(4)?,
                run_id: run,
                child_session_id: child,
                parent_session_id: row.try_get(3)?,
                terminal_id: terminal,
            };
            let placement = match (terminal, key.as_deref()) {
                (Some(terminal), Some(key)) => PlacementAttempt::from_key(terminal, key).ok(),
                _ => None,
            };
            Ok(Unsettled {
                successor: Successor::new(relaunch, identity, placement),
                phase: row.try_get(7)?,
                prompt: row.try_get(8)?,
            })
        };
        Ok(rows
            .iter()
            .filter_map(|row| match read(row) {
                Ok(unsettled) => Some(unsettled),
                Err(error) => {
                    tracing::warn!(%error, "Unreadable relaunch was left alone");
                    None
                }
            })
            .collect())
    }

    async fn settle_relaunch(self: &Arc<Self>, unsettled: Unsettled) -> bool {
        let Unsettled {
            successor,
            phase,
            prompt,
        } = unsettled;
        let run = successor.relaunch.successor;
        if !self.authorized().await {
            return false;
        }
        if phase == "prepared" {
            return self.take_back(successor.relaunch).await;
        }
        let health = self.successor_health(&successor).await;
        let live = matches!(health, TerminalHealth::Live);
        match health {
            TerminalHealth::Dead { .. } => {}
            _ if prompt => {
                if let Some(settled) = self.keep_possible_draft(&successor, &phase, live).await {
                    return settled;
                }
                if !self.stop(&successor).await {
                    return false;
                }
            }
            TerminalHealth::Live => {
                let message = format!("Reconnected agent run {run} after daemon restart.");
                return self.record_start(&successor, &phase, None, false).await
                    && self.hand_over(&successor, "reconnected", &message).await;
            }
            TerminalHealth::Uncertain => return false,
        }
        if !self.bury(&successor).await {
            return false;
        }
        match self.may_retry(run).await {
            Ok(true) => {
                let outcome = self.relaunch_from(run, true).await;
                tracing::info!(run_id = %run, ?outcome, "Relaunched after a dead launch");
            }
            Ok(false) => {}
            Err(error) => tracing::warn!(run_id = %run, %error, "Dead relaunch stays parked"),
        }
        true
    }

    /// A pane whose prompt was never sent can hold an operator's draft. Unless its composer is
    /// proven empty, the pane stays, its run ends with an error and the parent is told, as after
    /// a fresh launch. `None` when the process can be stopped, else whether the run is settled.
    async fn keep_possible_draft(
        &self,
        successor: &Successor,
        phase: &str,
        live: bool,
    ) -> Option<bool> {
        let id = &successor.attempt.identity;
        let terminal = id.terminal_id?;
        let row = self
            .pool
            .read_snapshot(async |tx| repository::get(tx, terminal).await)
            .await;
        let Ok(row) = row else {
            return Some(false);
        };
        let row = row?;
        let key = format!("launch:{}", id.attempt_id);
        let recorded = match launch_prompt_marker(&row, &key) {
            Some(LaunchPromptMarker::Reserved) => true,
            // The daemon stopped before it recorded the start, which reserves the prompt.
            None if row.unresolved_writes.get(&key).is_none() => false,
            _ => return None,
        };
        if let Some(host) = &self.launch_attention
            && host.composer_proven_empty(terminal).await
        {
            return None;
        }
        if !live || !(recorded || self.record_start(successor, phase, None, true).await) {
            return Some(false);
        }
        if let Err(error) = transitions::finalize(&self.pool, successor.relaunch).await {
            tracing::warn!(run_id = %id.run_id, %error, "Relaunched agent was not handed over");
            return Some(false);
        }
        self.retire_prompt_launch(
            &successor.attempt,
            None,
            LAUNCH_PROMPT_UNCONFIRMED,
            false,
            true,
        )
        .await;
        Some(true)
    }

    async fn successor_health(&self, successor: &Successor) -> TerminalHealth {
        let id = &successor.attempt.identity;
        let Some(terminal) = id.terminal_id else {
            return TerminalHealth::Uncertain;
        };
        let row = self
            .pool
            .read_snapshot(async |tx| repository::get(tx, terminal).await)
            .await;
        match row {
            Ok(Some(row)) if row.agent_run_id == Some(id.run_id) => {
                if row.state == State::Exited {
                    return TerminalHealth::Dead { snapshot: None };
                }
            }
            _ => return TerminalHealth::Uncertain,
        }
        tokio::time::timeout(Duration::from_secs(5), self.io.health(id.run_id, terminal))
            .await
            .unwrap_or(TerminalHealth::Uncertain)
    }
}
