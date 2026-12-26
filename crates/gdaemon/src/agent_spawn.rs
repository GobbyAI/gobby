//! The lease-scoped host for native agent spawn.

mod admission;
mod authority;
mod checkout;
mod dispatch;
#[cfg(unix)]
mod isolation;
mod preflight;
#[cfg(unix)]
pub(crate) mod production;
pub(crate) mod request;
mod retirement;
mod safety;
mod settle;

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_agents::capture::TerminalIncarnation;
use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff};
use gobby_agents::spawn_occupancy::SpawnOccupancy;
use gobby_core::mcp::ToolContext;
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_core::route_family::BoxFut;
use gobby_core::session_variables::SessionVariableTransfer;
use gobby_sessions::mutate::SessionLock;
use gobby_terminals::workspace_placement::{PlacementAttempt, is_settled, reservation_absent};
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use crate::hub_launch::composition::{AdmittedLaunch, LaunchOutcome, LaunchReceipt};
use crate::node_commands::{SpawnMode, SpawnPayload};
use crate::wake_host::{
    LaunchPromptDelivery, LaunchProof, LaunchRegistration, NativeAttentionHost, PROMPT_WINDOW,
};

use self::admission::{Attempt, Reservation};
use self::request::{SpawnArgs, refusal, routed_refusal};

/// Runtime effects used after spawn admits an attempt.
pub trait SpawnIo: Send + Sync {
    fn node_connected(&self, machine: Uuid) -> bool;

    /// Exact private prompt transport support on the authenticated node connection.
    fn node_private_prompt_supported(&self, _machine: Uuid) -> bool {
        // The current node handshake carries no private prompt transport proof.
        false
    }

    fn launch<'a>(
        &'a self,
        launch: AdmittedLaunch<'a>,
        deadline: Instant,
    ) -> BoxFut<'a, LaunchReceipt>;

    fn health(&self, run: Uuid, terminal: Uuid) -> BoxFut<'_, TerminalHealth>;

    /// Build the local provider plan before the final authority check.
    fn prepare_hub<'a>(
        &'a self,
        _: &'a SpawnPayload,
        cwd: &'a str,
    ) -> BoxFut<'a, Option<LaunchPlan>> {
        Box::pin(async move {
            Some(LaunchPlan {
                argv: Vec::new(),
                env: BTreeMap::new(),
                cwd: cwd.to_owned(),
                prompt_path: None,
            })
        })
    }

    fn build_root<'a>(&'a self, root: &'a str) -> BoxFut<'a, Option<String>> {
        Box::pin(async move { Some(root.to_owned()) })
    }

    fn compensate(&self, run: Uuid, clean_isolation: bool) -> BoxFut<'_, bool>;

    fn stop_unsettled_launch(&self, run: Uuid, terminal: TerminalIncarnation) -> BoxFut<'_, bool>;

    fn credential_authority_roots(&self) -> BoxFut<'_, Option<Vec<String>>>;

    fn sandbox_settings(&self) -> Option<Arc<Map<String, Value>>>;
}

pub struct LaunchPlan {
    argv: Vec<String>,
    env: BTreeMap<String, String>,
    cwd: String,
    prompt_path: Option<PathBuf>,
}
pub(crate) type SpawnSlot = tokio::sync::watch::Receiver<Option<Arc<SpawnHost>>>;

fn launch_uses_composer(selection: &preflight::Selection, args: &SpawnArgs) -> bool {
    match selection.provider.as_str() {
        "claude" => !args.prompt.is_empty() || selection.execution_mode(args) == "interactive",
        "droid" => args.droid_mode == "interactive",
        "grok" | "agy" => selection.execution_mode(args) == "interactive",
        _ => false,
    }
}

fn launch_prompt_source(payload: &SpawnPayload) -> Option<gobby_workflows::event::SessionSource> {
    if payload.has_private_composer_prompt() {
        gobby_workflows::event::SessionSource::from_wire(&payload.provider)
    } else {
        None
    }
}

#[cfg(test)]
fn prompt_test_attempt(identity: crate::hub_launch::composition::LaunchIdentity) -> Attempt {
    Attempt {
        actor: identity.parent_session_id,
        identity,
        claimed_task: None,
        seat: admission::Seat::Fresh,
        placement: None,
    }
}

const LAUNCH_PROMPT_DRAFT: &str = "agent_running_without_launch_prompt_operator_draft";
const LAUNCH_PROMPT_NOT_READY: &str = "launch_prompt_not_ready";
const LAUNCH_PROMPT_FOCUS_EXPIRED: &str = "launch_prompt_focus_expired";
const LAUNCH_PROMPT_UNCONFIRMED: &str = "launch_prompt_submission_unconfirmed";
const LAUNCH_PROMPT_RECOVERED: &str = "launch_prompt_recovered_before_paste";

fn remote_composer_refusal() -> Value {
    routed_refusal(
        "remote_composer_ledger_unavailable",
        "Remote interactive launch requires a local composer ledger",
    )
}

/// A health probe distinguishes authoritative death from a missing answer.
pub enum TerminalHealth {
    Live,
    Uncertain,
    Dead { snapshot: Option<String> },
}

/// Shared native entry point for authenticated spawn callers in this daemon lifetime.
pub struct SpawnHost {
    pub(crate) pool: Arc<Pool>,
    pub(crate) machine: Uuid,
    pub(crate) io: Arc<dyn SpawnIo>,
    pub(crate) health_delay: Duration,
    fence: FenceCapture,
    generation: Uuid,
    stop: watch::Sender<bool>,
    work: Mutex<JoinSet<()>>,
    recovery_lock: Arc<tokio::sync::Mutex<()>>,
    retirement_lock: tokio::sync::Mutex<()>,
    completion: Option<Arc<dyn CompletionDelivery>>,
    occupancy: Option<Arc<SpawnOccupancy>>,
    launch_attention: Option<Arc<NativeAttentionHost>>,
}

#[derive(Debug)]
pub enum SpawnError {
    Unavailable,
    Failed,
}

impl fmt::Display for SpawnError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => formatter.write_str("Native agent spawn is unavailable"),
            Self::Failed => formatter.write_str("Native agent spawn could not prepare the attempt"),
        }
    }
}

impl std::error::Error for SpawnError {}

impl SpawnHost {
    pub fn new(
        pool: Arc<Pool>,
        machine: Uuid,
        io: Arc<dyn SpawnIo>,
        health_delay: Duration,
    ) -> Result<Self, SpawnError> {
        let fence = pool.capture_fence();
        if !fence.is_armed_for(&pool) {
            return Err(SpawnError::Unavailable);
        }
        Ok(Self {
            pool,
            machine,
            io,
            health_delay,
            fence,
            generation: Uuid::new_v4(),
            stop: watch::channel(false).0,
            work: Mutex::new(JoinSet::new()),
            recovery_lock: Arc::new(tokio::sync::Mutex::new(())),
            retirement_lock: tokio::sync::Mutex::new(()),
            completion: None,
            occupancy: None,
            launch_attention: None,
        })
    }

    pub(crate) fn with_launch_attention(mut self, host: Option<Arc<NativeAttentionHost>>) -> Self {
        self.launch_attention = host;
        self
    }

    pub(crate) fn with_completion(
        mut self,
        completion: Option<Arc<dyn CompletionDelivery>>,
    ) -> Self {
        self.completion = completion;
        self
    }

    pub(crate) fn with_occupancy(mut self, occupancy: Option<Arc<SpawnOccupancy>>) -> Self {
        self.occupancy = occupancy;
        self
    }

    pub(crate) async fn shutdown(&self) {
        self.stop.send_replace(true);
        let mut work = {
            let mut work = self
                .work
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *work)
        };
        work.shutdown().await;
        self.fence.clone().scope(self.retire_unlaunched()).await;
    }

    pub(crate) async fn spawn(
        self: &Arc<Self>,
        ctx: &ToolContext,
        args: SpawnArgs,
    ) -> Result<Value, SpawnError> {
        let capture = FenceCapture::current_for(&self.pool).unwrap_or_else(|| self.fence.clone());
        if *self.stop.borrow()
            || !capture.same_authority(&self.fence)
            || !capture.is_armed_for(&self.pool)
        {
            capture.note_refused();
            return Err(SpawnError::Unavailable);
        }
        capture.scope(self.spawn_scoped(ctx, args)).await
    }

    fn remote_prompt_refusal(
        &self,
        selection: &preflight::Selection,
        args: &SpawnArgs,
    ) -> Option<Value> {
        if selection.machine == self.machine {
            return None;
        }
        if launch_uses_composer(selection, args) {
            return Some(remote_composer_refusal());
        }
        if !self.io.node_connected(selection.machine) {
            return Some(routed_refusal("node_offline", "Launch node is offline"));
        }
        if (!args.prompt.is_empty() || selection.execution_mode(args) == "interactive")
            && !self.io.node_private_prompt_supported(selection.machine)
        {
            return Some(routed_refusal(
                "remote_prompt_transport_unavailable",
                "Launch node has not proved private prompt transport support",
            ));
        }
        None
    }

    async fn spawn_scoped(
        self: &Arc<Self>,
        ctx: &ToolContext,
        args: SpawnArgs,
    ) -> Result<Value, SpawnError> {
        if !self.authorized().await {
            return Err(SpawnError::Unavailable);
        }
        let selection = self
            .pool
            .read_snapshot(async |tx| preflight::select(tx, ctx, &args, self.machine).await)
            .await
            .map_err(|_| SpawnError::Failed)?;
        let mut selection = match selection {
            Ok(selection) => selection,
            Err(refusal) => return Ok(refusal),
        };
        if let Some(refusal) = self.remote_prompt_refusal(&selection, &args) {
            return Ok(refusal);
        }
        if !self.authorized().await {
            return Err(SpawnError::Unavailable);
        }
        let Some(credential_roots) = self.io.credential_authority_roots().await else {
            return Ok(routed_refusal(
                "sandbox_required",
                "The bound daemon bootstrap is unavailable for sandbox policy",
            ));
        };
        let grant = match self.write_grant(&selection, &args).await? {
            Ok(grant) => grant,
            Err(error) => return Ok(refusal(error)),
        };
        selection.build_root = self
            .io
            .build_root(&selection.root)
            .await
            .ok_or(SpawnError::Failed)?;
        self.recover_before_retry(&selection, &args).await?;
        self.queue_recovery().await;
        let reservation = match Reservation::new(&selection, &args) {
            Ok(reservation) => reservation,
            Err(error) => return Ok(error),
        };
        if let Some(attempt) = reservation.placement
            && !self.mark_placement(attempt)
        {
            return Ok(
                json!({"success": false, "placement_error": "busy", "error": "Workspace placement is busy"}),
            );
        }
        let child = reservation.child;
        let result = self
            .pool
            .transaction(None, async |tx| {
                // Task claims take the task row before session-variable locks.
                let locked_task = match args.task_id.as_deref() {
                    Some(reference) => {
                        admission::lock_task(tx, selection.project, reference).await?
                    }
                    None => None,
                };
                let actor = &selection.authority.actor;
                let parent = &selection.authority.parent;
                let mut machines = [actor.machine, parent.machine_id, selection.machine];
                machines.sort_unstable();
                // Fresh registration takes the machine row before its registration lock.
                tx.query(
                    "SELECT id FROM machines WHERE id = ANY($1) ORDER BY id FOR NO KEY UPDATE",
                    &[&&machines[..]],
                )
                .await?;
                if selection.resume.is_none() {
                    let external_id = child.to_string();
                    tx.acquire_lock(&SessionLock::Registration {
                        external_id: &external_id,
                        source: &selection.provider,
                        session_type: "terminal",
                    })
                    .await?;
                    tx.acquire_lock(&SessionLock::Sequence(selection.project))
                        .await?;
                    tx.acquire_lock(&gobby_sessions::variables::StepInstanceMutation::new(child))
                        .await?;
                }
                let seats = SessionVariableTransfer::new([actor.id, parent.id, child]);
                tx.acquire_lock(&seats).await?;
                tx.query(
                    "SELECT id FROM sessions WHERE id = ANY($1) ORDER BY id FOR UPDATE",
                    &[&seats.session_ids()],
                )
                .await?;
                let current = preflight::select(tx, ctx, &args, self.machine).await?;
                let current = match current {
                    Ok(current) => current,
                    Err(error) => return Ok::<_, anyhow::Error>(Err(error)),
                };
                if let Some(refusal) = self.remote_prompt_refusal(&current, &args) {
                    return Ok(Err(refusal));
                }
                if current.authority.actor.id != selection.authority.actor.id
                    || current.authority.actor.owner != selection.authority.actor.owner
                    || current.authority.actor.run != selection.authority.actor.run
                    || current.authority.actor.machine != selection.authority.actor.machine
                    || current.authority.parent.id != selection.authority.parent.id
                    || current.authority.parent.machine_id != selection.authority.parent.machine_id
                    || current.machine != selection.machine
                    || current.project != selection.project
                    || current.provider != selection.provider
                    || current.root != selection.root
                    || current.depth != selection.depth
                    || current.checkout != selection.checkout
                    || current.placement != selection.placement
                    || current
                        .resume
                        .as_ref()
                        .map(|resume| resume.target.session_id)
                        != selection
                            .resume
                            .as_ref()
                            .map(|resume| resume.target.session_id)
                {
                    return Ok(Err(refusal(
                        "Spawn authority or checkout changed during admission",
                    )));
                }
                selection.model = current.model;
                selection.effort = current.effort;
                selection.body = current.body;
                selection.resume = current.resume;
                let settings = self.io.sandbox_settings();
                let Some(sandbox) =
                    dispatch::resolve_sandbox(&selection, settings.as_deref(), grant.as_ref())
                else {
                    return Ok(Err(routed_refusal(
                        "sandbox_required",
                        "Native spawn requires an enabled SRT sandbox policy",
                    )));
                };
                admission::prepare(
                    self,
                    tx,
                    &selection,
                    &args,
                    locked_task,
                    &reservation,
                    (grant.as_ref(), &sandbox),
                )
                .await
                .map(|result| result.map(|attempt| (attempt, sandbox)))
            })
            .await;
        if let Some(attempt) = reservation.placement
            && !matches!(result, Ok(Ok(_)))
            && self
                .pool
                .read_snapshot(async |tx| reservation_absent(tx, attempt).await)
                .await
                .is_ok_and(|absent| absent)
        {
            self.release_placement(attempt);
        }
        let result = result.map_err(|_| SpawnError::Failed)?;
        let (attempt, sandbox) = match result {
            Ok(prepared) => prepared,
            Err(refusal) => return Ok(refusal),
        };
        let id = &attempt.identity;
        let remote = id.machine_id != self.machine;
        let answer = if remote {
            json!({
                "success": true, "status": "pending", "run_id": id.run_id,
                "child_session_id": id.child_session_id, "terminal_id": id.terminal_id,
                "claim": args.claim,
            })
        } else {
            let reasoning = selection.reasoning(&args);
            json!({
                "success": true, "status": "starting", "run_id": id.run_id,
                "child_session_id": id.child_session_id, "claim": args.claim,
                "external_write_grant": grant,
                "worktree_id": selection.checkout.worktree, "clone_id": selection.checkout.clone,
                "branch_name": selection.checkout.branch, "checkout_mode": selection.checkout.mode_name(),
                "reasoning": {
                    "requested_effort": reasoning.requested_effort,
                    "effective_effort": reasoning.effective_effort,
                    "required": reasoning.reasoning_required,
                    "status": reasoning.status.as_str(),
                    "message": reasoning.message,
                },
            })
        };
        let mut payload = dispatch::payload(&attempt, &selection, &args, sandbox);
        payload.credential_authority_roots = credential_roots;
        if !remote {
            let mode = if selection.checkout.worktree.is_some() {
                SpawnMode::Worktree
            } else if selection.checkout.clone.is_some() {
                SpawnMode::Clone
            } else {
                SpawnMode::None
            };
            dispatch::add_isolation_context(
                &mut payload.prompt,
                mode,
                selection.checkout.branch.as_deref(),
                &selection.checkout.cwd,
                &selection.root,
            );
        }
        payload.prompt_transport = (!payload.prompt.is_empty())
            .then_some(crate::node_commands::PromptTransport::PrivateV1);
        let run = id.run_id;
        let terminal = id.terminal_id;
        let wait_for_prompt = !remote && launch_prompt_source(&payload).is_some();
        let (response, receipt) = tokio::sync::oneshot::channel();
        {
            let mut work = self
                .work
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *self.stop.borrow() {
                return Err(SpawnError::Unavailable);
            }
            while work.try_join_next().is_some() {}
            let host = Arc::clone(self);
            let mut stop = self.stop.subscribe();
            work.spawn(FenceCapture::carry(async move {
                tokio::select! {
                    _ = stop.wait_for(|stopping| *stopping) => {}
                    () = host.execute(attempt, payload, args, response) => {}
                }
            }));
        }
        if remote || wait_for_prompt {
            match receipt.await {
                Ok(RemoteAnswer::Accepted) => {}
                Ok(RemoteAnswer::PromptFailed(reason)) => {
                    return Ok(json!({
                        "success": false,
                        "error_code": reason,
                        "error": reason,
                        "run_id": run,
                        "terminal_id": terminal,
                    }));
                }
                Ok(RemoteAnswer::Refused) => {
                    return Ok(routed_refusal(
                        "spawn_not_dispatched",
                        "Launch node did not admit the attempt",
                    ));
                }
                Ok(RemoteAnswer::InDoubt) | Err(_) => {
                    return Ok(json!({
                        "success": false, "error_code": "spawn_in_doubt", "error": "node_reply_lost",
                        "stage": null, "run_id": run, "terminal_id": terminal,
                    }));
                }
            }
        }
        Ok(answer)
    }

    async fn authorized(&self) -> bool {
        if *self.stop.borrow() {
            return false;
        }
        self.holds_lease().await
    }

    async fn holds_lease(&self) -> bool {
        if !self.fence.is_armed_for(&self.pool) {
            return false;
        }
        let Ok(mut client) = self.pool.get().await else {
            return false;
        };
        let Ok(tx) = client.transaction().await else {
            return false;
        };
        self.pool.check_external_authority(&tx).await.is_ok()
    }

    fn mark_placement(&self, attempt: PlacementAttempt) -> bool {
        let Some(owner) = &self.occupancy else {
            return false;
        };
        let [pane, terminal] = crate::workspace_effects::placement::claims(attempt);
        if owner.mark(pane).is_err() {
            return false;
        }
        if owner.mark(terminal).is_err() {
            let _ = owner.settle(pane);
            return false;
        }
        true
    }

    fn release_placement(&self, attempt: PlacementAttempt) {
        if let Some(owner) = &self.occupancy {
            for claim in crate::workspace_effects::placement::claims(attempt) {
                let _ = owner.settle(claim);
            }
        }
    }

    async fn release_settled_placement(&self, attempt: &Attempt) {
        if let Some(placement) = attempt.placement
            && self
                .pool
                .read_snapshot(async |tx| is_settled(tx, placement).await)
                .await
                .is_ok_and(|settled| settled)
        {
            self.release_placement(placement);
        }
    }

    async fn execute(
        &self,
        attempt: Attempt,
        payload: SpawnPayload,
        args: SpawnArgs,
        response: tokio::sync::oneshot::Sender<RemoteAnswer>,
    ) {
        let clean_isolation = args.cleanup_isolation_on_failure;
        let mut launch = if let Some(source) = launch_prompt_source(&payload) {
            let registered = self.launch_attention.as_ref().and_then(|host| {
                host.register_launch_prompt(
                    &attempt.identity,
                    source,
                    payload.resume_session_id.is_some(),
                    self.fence.clone(),
                )
            });
            let Some(registered) = registered else {
                self.fail(&attempt, LAUNCH_PROMPT_NOT_READY, clean_isolation)
                    .await;
                let _ = response.send(RemoteAnswer::PromptFailed(LAUNCH_PROMPT_NOT_READY));
                return;
            };
            Some(registered)
        } else {
            None
        };
        match dispatch::run(self, &attempt, payload, launch.as_mut()).await {
            LaunchOutcome::HubReply(reply) if reply.success => {
                let id = &attempt.identity;
                let receipt_terminal = reply.terminal_id.as_deref().and_then(|id| id.parse().ok());
                let receipt_child = reply
                    .child_session_id
                    .as_deref()
                    .and_then(|id| id.parse().ok());
                if receipt_terminal != id.terminal_id
                    || reply.run_id.parse::<Uuid>().ok() != Some(id.run_id)
                    || receipt_child != Some(id.child_session_id)
                {
                    self.record_uncertain(&attempt).await;
                    return;
                }
                let started = self
                    .pool
                    .transaction(None, async |tx| {
                        settle::started(tx, &attempt, args.claim, reply.pid, None, launch.is_some())
                            .await
                    })
                    .await;
                if started.is_ok_and(|started| started) {
                    self.release_settled_placement(&attempt).await;
                    if let Some(mut prompt) = launch {
                        let deadline = Instant::now() + PROMPT_WINDOW;
                        match prompt.deliver(deadline).await {
                            LaunchPromptDelivery::Confirmed(proof) => {
                                if !timeout_at(
                                    deadline,
                                    self.commit_prompt(
                                        &prompt,
                                        &attempt,
                                        args.claim,
                                        &proof.terminal,
                                        Some(&proof),
                                    ),
                                )
                                .await
                                .unwrap_or(false)
                                {
                                    drop(prompt);
                                    self.end_unsubmitted_launch(
                                        &attempt,
                                        Some(proof.terminal),
                                        LAUNCH_PROMPT_UNCONFIRMED,
                                        clean_isolation,
                                    )
                                    .await;
                                    let _ = response.send(RemoteAnswer::PromptFailed(
                                        LAUNCH_PROMPT_UNCONFIRMED,
                                    ));
                                    return;
                                }
                            }
                            LaunchPromptDelivery::OperatorDraft(bound) => {
                                prompt.retire_artifact();
                                let _ =
                                    response.send(RemoteAnswer::PromptFailed(LAUNCH_PROMPT_DRAFT));
                                self.settle_launch_draft(&prompt, &attempt, args.claim, &bound)
                                    .await;
                                return;
                            }
                            outcome @ (LaunchPromptDelivery::NotReady
                            | LaunchPromptDelivery::FocusExpired) => {
                                let reason =
                                    if matches!(outcome, LaunchPromptDelivery::FocusExpired) {
                                        LAUNCH_PROMPT_FOCUS_EXPIRED
                                    } else {
                                        LAUNCH_PROMPT_NOT_READY
                                    };
                                drop(prompt);
                                self.end_unsubmitted_launch(
                                    &attempt,
                                    None,
                                    reason,
                                    clean_isolation,
                                )
                                .await;
                                let _ = response.send(RemoteAnswer::PromptFailed(reason));
                                return;
                            }
                            LaunchPromptDelivery::Unconfirmed(terminal) => {
                                drop(prompt);
                                self.end_unsubmitted_launch(
                                    &attempt,
                                    Some(terminal),
                                    LAUNCH_PROMPT_UNCONFIRMED,
                                    clean_isolation,
                                )
                                .await;
                                let _ = response
                                    .send(RemoteAnswer::PromptFailed(LAUNCH_PROMPT_UNCONFIRMED));
                                return;
                            }
                        }
                        let _ = response.send(RemoteAnswer::Accepted);
                    }
                    self.health_check(&attempt, &args.prompt, clean_isolation)
                        .await;
                } else {
                    tracing::warn!(run_id = %id.run_id, stage = "settle_start", "Agent start was not committed");
                    let stopping = if let Some(terminal) = receipt_terminal {
                        self.stop_after_refused_start(id.run_id, terminal, clean_isolation)
                            .await
                    } else {
                        false
                    };
                    if !stopping {
                        self.record_uncertain(&attempt).await;
                    }
                }
            }
            LaunchOutcome::NodeAccepted => {
                let _ = response.send(RemoteAnswer::Accepted);
            }
            LaunchOutcome::InDoubt => {
                self.record_uncertain(&attempt).await;
                let _ = response.send(RemoteAnswer::InDoubt);
            }
            LaunchOutcome::HubReply(_) | LaunchOutcome::NotDispatched => {
                self.fail(
                    &attempt,
                    "Agent launch failed before startup",
                    clean_isolation,
                )
                .await;
                let _ = response.send(RemoteAnswer::Refused);
            }
        }
    }

    async fn commit_prompt(
        &self,
        prompt: &LaunchRegistration<'_>,
        attempt: &Attempt,
        claim: bool,
        bound: &TerminalIncarnation,
        proof: Option<&LaunchProof>,
    ) -> bool {
        let deadline = Instant::now() + PROMPT_WINDOW;
        while prompt.holds_authority() && Instant::now() < deadline {
            let result = tokio::time::timeout_at(
                deadline,
                self.pool.fenced_transaction_until(
                    deadline.min(Instant::now() + Duration::from_secs(2)),
                    None,
                    async |tx| {
                        let finished =
                            settle::finish_prompt(tx, attempt, claim, bound, proof).await?;
                        anyhow::ensure!(prompt.holds_authority(), "launch prompt lost authority");
                        Ok::<_, anyhow::Error>(finished)
                    },
                ),
            )
            .await;
            match result {
                Ok(Ok(finished)) => return finished,
                Ok(Err(error)) if settle::retry_prompt_settlement(&error) => {
                    tokio::time::sleep_until(
                        deadline.min(Instant::now() + Duration::from_millis(100)),
                    )
                    .await;
                }
                _ => return false,
            }
        }
        false
    }

    async fn settle_launch_draft(
        &self,
        prompt: &LaunchRegistration<'_>,
        attempt: &Attempt,
        claim: bool,
        bound: &TerminalIncarnation,
    ) {
        if self
            .commit_prompt(prompt, attempt, claim, bound, None)
            .await
        {
            self.complete_launch_attention(attempt).await;
        } else {
            tracing::warn!(run_id = %attempt.identity.run_id, "launch prompt draft settlement refused");
        }
    }

    #[cfg(test)]
    pub(crate) async fn test_settle_launch_draft(
        &self,
        prompt: &LaunchRegistration<'_>,
        identity: crate::hub_launch::composition::LaunchIdentity,
        bound: &TerminalIncarnation,
    ) {
        self.settle_launch_draft(prompt, &prompt_test_attempt(identity), false, bound)
            .await;
    }

    #[cfg(test)]
    pub(crate) fn test_generation(&self) -> Uuid {
        self.generation
    }

    #[cfg(test)]
    pub(crate) async fn test_recover_launches(&self) {
        self.recover_unsettled(false).await;
    }

    #[cfg(test)]
    pub(crate) async fn test_end_unsubmitted_launch(
        &self,
        identity: crate::hub_launch::composition::LaunchIdentity,
        bound: TerminalIncarnation,
    ) {
        let attempt = prompt_test_attempt(identity);
        self.end_unsubmitted_launch(&attempt, Some(bound), LAUNCH_PROMPT_UNCONFIRMED, false)
            .await;
    }

    #[cfg(test)]
    pub(crate) async fn test_finish_prompt(
        tx: &gobby_core::postgres_pool::Transaction<'_>,
        identity: crate::hub_launch::composition::LaunchIdentity,
        bound: &TerminalIncarnation,
        proof: Option<&LaunchProof>,
    ) -> anyhow::Result<bool> {
        settle::finish_prompt(tx, &prompt_test_attempt(identity), false, bound, proof).await
    }

    async fn end_unsubmitted_launch(
        &self,
        attempt: &Attempt,
        bound: Option<TerminalIncarnation>,
        reason: &'static str,
        clean_isolation: bool,
    ) {
        let id = &attempt.identity;
        let Some(terminal) = id.terminal_id else {
            return;
        };
        let bound = match bound {
            Some(bound) => Some(bound),
            None => self
                .pool
                .read_snapshot(async |tx| gobby_terminals::repository::get(tx, terminal).await)
                .await
                .ok()
                .flatten()
                .filter(|row| {
                    row.agent_run_id == Some(id.run_id)
                        && row.project_id == id.project_id
                        && row.machine_id == id.machine_id
                })
                .map(|row| TerminalIncarnation::from(&row)),
        };
        tracing::warn!(run_id = %id.run_id, reason, "Native launch prompt was not submitted");
        self.retire_prompt_launch(attempt, bound, reason, clean_isolation, false)
            .await;
    }

    async fn health_check(&self, attempt: &Attempt, prompt: &str, clean_isolation: bool) {
        let Some(terminal) = attempt.identity.terminal_id else {
            return;
        };
        for delay in [Duration::ZERO, self.health_delay] {
            tokio::time::sleep(delay).await;
            if !self.authorized().await {
                return;
            }
            let observed = tokio::time::timeout(
                Duration::from_secs(5),
                self.io.health(attempt.identity.run_id, terminal),
            )
            .await;
            if let Ok(TerminalHealth::Dead { snapshot }) = observed {
                if delay.is_zero() {
                    continue;
                }
                let error = settle::health_error(snapshot.as_deref(), prompt);
                self.fail(attempt, &error, clean_isolation).await;
                return;
            }
        }
    }

    async fn fail(&self, attempt: &Attempt, error: &str, clean_isolation: bool) {
        let committed = self
            .pool
            .transaction(None, async |tx| {
                settle::failed(
                    tx,
                    attempt,
                    "error",
                    error,
                    attempt.identity.machine_id == self.machine,
                    None,
                )
                .await
            })
            .await;
        match committed {
            Ok(true) => {}
            Ok(false) if attempt.identity.machine_id == self.machine => {
                if let Some(terminal) = attempt.identity.terminal_id {
                    self.retire_finished_preparation(
                        attempt.identity.run_id,
                        terminal,
                        clean_isolation,
                    )
                    .await;
                }
                return;
            }
            _ => return,
        }
        self.release_settled_placement(attempt).await;
        if attempt.identity.machine_id == self.machine {
            self.finish_retirement(attempt.identity.run_id, clean_isolation)
                .await;
        }
        self.deliver_failed_completion(attempt.identity.run_id)
            .await;
    }

    async fn deliver_failed_completion(&self, run_id: Uuid) {
        if let Some(completion) = &self.completion
            && self.holds_lease().await
        {
            let _ = completion
                .deliver_completion(CompletionHandoff::Existing {
                    run_id,
                    message: None,
                })
                .await;
        }
    }
}

enum RemoteAnswer {
    Accepted,
    Refused,
    InDoubt,
    PromptFailed(&'static str),
}
