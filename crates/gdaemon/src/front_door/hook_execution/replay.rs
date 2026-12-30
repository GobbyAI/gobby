//! Dispatches detached inbox envelopes through the hook door's admission and execution.

use std::path::PathBuf;
use std::sync::{
    Arc, OnceLock, Weak,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use anyhow::Context as _;
use gobby_core::{
    checkout_admission,
    hook_ledger::{EpochScope, Ledger},
    postgres_pool::{FenceCapture, Pool, Transaction, TransactionError},
    route_family::BoxFut,
};
use gobby_ingress::adapter_execution::{AdapterExecutionError, AdapterOutcome, AdmittedDelivery};
use gobby_ingress::adapters::parse_enqueued_at;
use gobby_ingress::envelope::Envelope;
use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::pipeline::receipt::{
    PreparedReceipt, ReceiptPreparation, ReceiptRequest, prepare_delivery_receipt,
};
use gobby_ingress::{Door, Replay, ReplayOutcome, SessionAdmission};
use gobby_sessions::{
    hook_rows::{HookMutationScope, HookRows},
    model::SessionRow,
};
use gobby_workflows::event::HookEvent;
use gobby_workflows::{
    engine::driver::{AdmissionRelease, DriverError},
    event::HookEventType,
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::binding_reads::{bound_session, proven_row, refuse_missing_claude_node_session};
use super::lanes::{DoorPass, resolve_project};
use super::run_session::refuse_session;
use super::session_claim::settles;
use super::{
    Held, HookExecution, PassBinding, Passed, SweepMode, archived_call::log_unproven, failed_pass,
    unavailable,
};
use crate::hook_inbox_drain::{
    BARRIER_BUDGET, DispatchOutcome, ReplayBinding, ReplayDispatch, record_dispatch_settled,
};

pub(crate) type ExecutionSlot = Arc<OnceLock<Weak<HookExecution>>>;

pub(crate) async fn close_archived(
    slot: &ExecutionSlot,
    envelope: &Value,
    binding: ReplayBinding,
    scope: EpochScope,
    budget: Duration,
) -> anyhow::Result<()> {
    let Some(session) = binding.session else {
        return Ok(());
    };
    let Ok(envelope) = Envelope::parse(envelope) else {
        log_unproven("envelope");
        return Ok(());
    };
    // Adapters fill in absent time with the present, which cannot prove a stored call match.
    if envelope
        .enqueued_at
        .as_deref()
        .and_then(parse_enqueued_at)
        .is_none()
    {
        log_unproven("event_time");
        return Ok(());
    }
    let execution = slot
        .get()
        .and_then(Weak::upgrade)
        .context("no hook execution is bound")?;
    let pool = execution
        .context
        .serve_pool()
        .context("no hook pool is bound")?;
    let deadline = std::time::Instant::now() + budget;
    let delivery = AdmittedDelivery {
        envelope,
        admitted_header: None,
        live_decision_id: None,
        platform_session_id: Some(session.id.to_string()),
        verified_agent: None,
        key_machine: None,
        agent_run: false,
        replayed: true,
        interaction_authority: None,
        peer: None,
        scope,
        hub: Some(binding.hub_machine),
        deadline,
        admission: Box::new(Held),
    };
    let capture = FenceCapture::current_for(&pool).unwrap_or_else(|| pool.capture_fence());
    let mut proven = None;
    let close = execution.adapt(
        delivery,
        SweepMode::Replay,
        &mut proven,
        Some(Detached::CloseArchived(binding, scope)),
    );
    tokio::time::timeout_at(deadline.into(), capture.scope(close)).await??;
    Ok(())
}

const BINDING_CHANGED: &str = "hook_replay_binding_changed";

tokio::task_local! {
    static DETACHED_REPLAY: ReplayContext;
}

struct ReplayContext {
    deadline: std::time::Instant,
    binding: Option<(Uuid, HookMutationScope)>,
    spool_key: String,
    report: Arc<ReplayReport>,
}

#[derive(Default)]
struct ReplayReport {
    archive: OnceLock<&'static str>,
    binding_changed: AtomicBool,
    adapter_succeeded: AtomicBool,
}

pub(crate) fn replay_spool_key() -> Option<String> {
    DETACHED_REPLAY
        .try_with(|context| context.spool_key.clone())
        .ok()
}

pub(crate) fn archive_replay_end(reason: &'static str) {
    let _ = DETACHED_REPLAY.try_with(|context| context.report.archive.set(reason));
}

pub(crate) fn replay_binding_changed() {
    let _ = DETACHED_REPLAY.try_with(|context| {
        context
            .report
            .binding_changed
            .store(true, Ordering::Relaxed);
    });
}

/// A lane running inside the adapter's owned detached callback must await its effects.
pub(crate) fn detached_replay() -> bool {
    replay_deadline().is_some()
}

pub(crate) fn replay_deadline() -> Option<std::time::Instant> {
    DETACHED_REPLAY.try_with(|replay| replay.deadline).ok()
}

pub(crate) fn replay_binding() -> Option<(Uuid, HookMutationScope)> {
    DETACHED_REPLAY
        .try_with(|replay| replay.binding)
        .ok()
        .flatten()
}

pub(crate) struct InboxReplay {
    door: Door,
    ledger: Ledger,
    pool: Arc<Pool>,
    execution: ExecutionSlot,
    #[cfg(test)]
    test_budget: std::time::Duration,
}

impl InboxReplay {
    pub(crate) fn new(
        pool: Arc<Pool>,
        admission: Arc<SessionAdmission>,
        inbox: PathBuf,
        execution: ExecutionSlot,
    ) -> Self {
        Self {
            door: Door::new(admission),
            ledger: Ledger::new(inbox),
            pool,
            execution,
            #[cfg(test)]
            test_budget: BARRIER_BUDGET,
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) fn with_test_budget(mut self, budget: std::time::Duration) -> Self {
        self.test_budget = budget;
        self
    }

    pub(crate) async fn replay_with(
        &self,
        envelope_id: &str,
        envelope: &Value,
        binding: ReplayBinding,
        execute: impl FnOnce(
            AdmittedDelivery,
            ReplayBinding,
        ) -> BoxFut<'static, Result<AdapterOutcome, AdapterExecutionError>>
        + Send
        + 'static,
    ) -> DispatchOutcome {
        let report = Arc::<ReplayReport>::default();
        let adapter_report = Arc::clone(&report);
        let spool_key = envelope_id.to_owned();
        let capture =
            FenceCapture::current_for(&self.pool).unwrap_or_else(|| self.pool.capture_fence());
        let outcome = capture
            .scope(self.door.replay(
                Replay {
                    ledger: &self.ledger,
                    envelope_id,
                    envelope,
                    hub: binding.hub_machine,
                    session: binding.session.map(|session| session.id),
                    #[cfg(not(test))]
                    timeout: BARRIER_BUDGET,
                    #[cfg(test)]
                    timeout: self.test_budget,
                },
                move |delivery| {
                    Box::pin(async move {
                        let context = ReplayContext {
                            deadline: delivery.deadline,
                            binding: binding.mutation_scope(),
                            spool_key,
                            report: Arc::clone(&adapter_report),
                        };
                        let result = DETACHED_REPLAY
                            .scope(context, execute(delivery, binding))
                            .await;
                        if matches!(
                            &result,
                            Err(AdapterExecutionError::Forbidden {
                                code: BINDING_CHANGED
                            })
                        ) {
                            adapter_report
                                .binding_changed
                                .store(true, Ordering::Relaxed);
                        }
                        if let Some(&code) = adapter_report.archive.get() {
                            Err(AdapterExecutionError::Forbidden { code })
                        } else if adapter_report.binding_changed.load(Ordering::Relaxed) {
                            Err(AdapterExecutionError::Forbidden {
                                code: BINDING_CHANGED,
                            })
                        } else {
                            if result.is_ok() {
                                adapter_report
                                    .adapter_succeeded
                                    .store(true, Ordering::Relaxed);
                            }
                            result
                        }
                    })
                },
            ))
            .await;
        match outcome {
            ReplayOutcome::Settled => {
                if report.adapter_succeeded.load(Ordering::Relaxed) {
                    record_dispatch_settled(envelope_id);
                }
                DispatchOutcome::Settled
            }
            ReplayOutcome::Duplicate => DispatchOutcome::Duplicate,
            ReplayOutcome::AdapterTimeout => DispatchOutcome::AdapterTimeout,
            ReplayOutcome::MachineMismatch => DispatchOutcome::MachineMismatch,
            ReplayOutcome::Failed if report.archive.get().is_some() => DispatchOutcome::Archived(
                report.archive.get().copied().unwrap_or("superseded_hook"),
            ),
            ReplayOutcome::Failed if report.binding_changed.load(Ordering::Relaxed) => {
                DispatchOutcome::BindingChanged
            }
            ReplayOutcome::Failed => DispatchOutcome::Failed,
        }
    }
}

/// What a queued hook is adapted for.
#[derive(Clone, Copy)]
pub(super) enum Detached {
    Run(ReplayBinding),
    /// Only to close the call it ended.
    CloseArchived(ReplayBinding, EpochScope),
}

impl Detached {
    pub(super) fn binding(self) -> ReplayBinding {
        match self {
            Self::Run(binding) | Self::CloseArchived(binding, _) => binding,
        }
    }

    pub(super) fn mutation_scope(self) -> Option<(Uuid, HookMutationScope)> {
        let (session, mut scope) = self.binding().mutation_scope()?;
        if let Self::CloseArchived(_, EpochScope::Remote(machine)) = self {
            scope.machine_id = machine;
        }
        Some((session, scope))
    }
}

impl ReplayDispatch for InboxReplay {
    fn recover_end(
        &self,
        pending: crate::hook_inbox_drain::session_end::PendingEnd,
    ) -> BoxFut<'_, DispatchOutcome> {
        Box::pin(async move {
            let Some(execution) = self.execution.get().and_then(Weak::upgrade) else {
                return DispatchOutcome::Failed;
            };
            let Some(door) = execution.door() else {
                return DispatchOutcome::Failed;
            };
            #[cfg(not(test))]
            let budget = BARRIER_BUDGET;
            #[cfg(test)]
            let budget = self.test_budget;
            let deadline = tokio::time::Instant::now() + budget;
            let session = pending.session.to_string();
            let Some(_admission) = self
                .door
                .admission()
                .acquire(&session, budget, deadline)
                .await
            else {
                return DispatchOutcome::Duplicate;
            };
            let capture =
                FenceCapture::current_for(&self.pool).unwrap_or_else(|| self.pool.capture_fence());
            tokio::time::timeout_at(
                deadline,
                capture.scope(door.lanes.recover_pending_session_end(pending)),
            )
            .await
            .unwrap_or(DispatchOutcome::Failed)
        })
    }

    fn dispatch<'a>(
        &'a self,
        envelope_id: &'a str,
        envelope: &'a Value,
        binding: ReplayBinding,
    ) -> BoxFut<'a, DispatchOutcome> {
        Box::pin(async move {
            let Some(execution) = self.execution.get().and_then(Weak::upgrade) else {
                return DispatchOutcome::Failed;
            };
            self.replay_with(envelope_id, envelope, binding, move |delivery, binding| {
                Box::pin(async move {
                    execution
                        .adapt(
                            delivery,
                            SweepMode::Replay,
                            &mut None,
                            Some(Detached::Run(binding)),
                        )
                        .await
                })
            })
            .await
        })
    }

    /// Runs outside the door's replay, which would claim the hook and mark it as run.
    fn close_archived<'a>(
        &'a self,
        envelope: &'a Value,
        binding: ReplayBinding,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            #[cfg(not(test))]
            let budget = BARRIER_BUDGET;
            #[cfg(test)]
            let budget = self.test_budget;
            close_archived(
                &self.execution,
                envelope,
                binding,
                EpochScope::Local,
                budget,
            )
            .await
        })
    }
}

pub(super) async fn scoped_row(
    rows: &HookRows<'_>,
    (id, scope): (Uuid, HookMutationScope),
) -> Result<SessionRow, AdapterExecutionError> {
    rows.get(id)
        .await
        .map_err(|error| unavailable(error.to_string()))?
        .filter(|row| row.machine_id == scope.machine_id && row.project_id == scope.project_id)
        .ok_or(AdapterExecutionError::Forbidden {
            code: BINDING_CHANGED,
        })
}

pub(super) async fn event_row(
    rows: &HookRows<'_>,
    scope: (Uuid, HookMutationScope),
    event: &HookEvent,
) -> Result<SessionRow, AdapterExecutionError> {
    let row = scoped_row(rows, scope).await?;
    if row.external_id == event.session_id && row.source == event.source.as_str() {
        Ok(row)
    } else {
        Err(AdapterExecutionError::Forbidden {
            code: BINDING_CHANGED,
        })
    }
}

enum CheckoutStart {
    Unregistered,
    Bound,
    Refused,
}

pub(super) async fn admit_replayed_start(
    pool: &Pool,
    home: &std::path::Path,
    row: &SessionRow,
    envelope: &gobby_ingress::envelope::Envelope,
) -> Result<(), AdapterExecutionError> {
    let session_start =
        gobby_ingress::adapters::capabilities::provider_capabilities(&envelope.source)
            .and_then(|capabilities| capabilities.get_hook(&envelope.hook_type))
            .is_some_and(|hook| hook.event_type == HookEventType::SessionStart.as_str());
    if session_start
        && let Some(path) = envelope.input_data["cwd"]
            .as_str()
            .filter(|path| std::path::Path::new(path).is_absolute())
            .or(row.workspace_path.as_deref())
    {
        let checkout = pool
            .transaction(None, async |tx| check_replayed_binding(tx, row, path).await)
            .await
            .map_err(|_| unavailable("checkout admission deferred for replay"))?;
        if matches!(checkout, CheckoutStart::Refused) {
            return Err(AdapterExecutionError::Failed {
                message: "Managed checkout session is no longer bound for replay".to_owned(),
            });
        }
        if matches!(checkout, CheckoutStart::Unregistered) {
            let home = home.to_owned();
            let path = std::path::PathBuf::from(path);
            let managed = tokio::task::spawn_blocking(move || {
                use gobby_core::deployment::resolve_user_path;

                let root = resolve_user_path(&home);
                let path = resolve_user_path(&path);
                path.starts_with(root.join("worktrees")) || path.starts_with(root.join("clones"))
            })
            .await
            .map_err(|_| unavailable("checkout admission deferred for replay"))?;
            if managed {
                return Err(AdapterExecutionError::Failed {
                    message: "Managed checkout has no registration for replay".to_owned(),
                });
            }
        }
    }
    Ok(())
}

async fn check_replayed_binding(
    tx: &Transaction<'_>,
    row: &SessionRow,
    path: &str,
) -> Result<CheckoutStart, checkout_admission::Error> {
    use checkout_admission::Error;

    let previously_bound = row.workspace_path.as_deref();
    let Some(admitted) = checkout_admission::admit_matching_path(
        tx,
        row.machine_id,
        row.project_id,
        path,
        previously_bound,
    )
    .await?
    else {
        return Ok(CheckoutStart::Unregistered);
    };
    // The no-op start writes no registration. Read the current session under the admission key.
    let binding = tx
        .query_opt(
            "SELECT workspace_path, status FROM sessions
             WHERE id=$1 AND machine_id=$2 AND project_id=$3 FOR SHARE",
            &[&row.id, &row.machine_id, &row.project_id],
        )
        .await?
        .ok_or(Error::Stale)?;
    let status: Option<&str> = binding.try_get(1).map_err(TransactionError::from)?;
    if status.is_some_and(|status| gobby_sessions::lineage::TERMINAL_STATUSES.contains(&status)) {
        return Ok(CheckoutStart::Refused);
    }
    let bound = binding
        .try_get::<_, Option<&str>>(0)
        .map_err(TransactionError::from)?
        .ok_or(Error::Stale)?;
    if Some(bound) != previously_bound {
        return Err(Error::Stale);
    }
    if !admitted.matches_path {
        return Ok(CheckoutStart::Refused);
    }
    if !checkout_admission::occupied_by_session(tx, row.machine_id, row.id, bound).await? {
        return Err(Error::Stale);
    }
    Ok(CheckoutStart::Bound)
}

pub(super) async fn prepare_receipt(
    port: &dyn ReceiptPreparation,
    request: Option<ReceiptRequest<'_>>,
    scope: Option<(Uuid, HookMutationScope)>,
) -> Result<Option<PreparedReceipt>, AdapterExecutionError> {
    if let (Some(request), Some(scope)) = (request, scope) {
        return port
            .prepare_replay(request, scope)
            .await
            .map_err(receipt_error);
    }
    Ok(prepare_delivery_receipt(port, request).await)
}

pub(super) async fn prepare_mailbox_receipt(
    port: &dyn ReceiptPreparation,
    request: ReceiptRequest<'_>,
    binding: (Uuid, HookMutationScope),
    open: &(dyn Fn() -> bool + Send + Sync),
) -> Result<(Option<PreparedReceipt>, bool), AdapterExecutionError> {
    port.prepare_mailbox(request, binding, open)
        .await
        .map_err(receipt_error)
}

fn receipt_error(error: DispatchError) -> AdapterExecutionError {
    match error {
        DispatchError::CallerScopeRefused => AdapterExecutionError::Forbidden {
            code: BINDING_CHANGED,
        },
        error => unavailable(error.to_string()),
    }
}

#[tokio::test]
async fn mailbox_caller_scope_refused_keeps_the_binding_changed_answer() {
    struct RefusesMailbox;

    impl ReceiptPreparation for RefusesMailbox {
        fn prepare<'a>(
            &'a self,
            _request: ReceiptRequest<'a>,
        ) -> gobby_core::route_family::BoxFut<'a, Result<Option<PreparedReceipt>, DispatchError>>
        {
            Box::pin(std::future::ready(Ok(None)))
        }

        fn prepare_mailbox<'a>(
            &'a self,
            _request: ReceiptRequest<'a>,
            _binding: (Uuid, HookMutationScope),
            _open: &'a (dyn Fn() -> bool + Send + Sync),
        ) -> gobby_core::route_family::BoxFut<
            'a,
            Result<(Option<PreparedReceipt>, bool), DispatchError>,
        > {
            Box::pin(std::future::ready(Err(DispatchError::CallerScopeRefused)))
        }
    }

    let id = Uuid::from_u128(1);
    let effects = Default::default();
    assert!(matches!(
        prepare_mailbox_receipt(
            &RefusesMailbox,
            ReceiptRequest {
                scope: EpochScope::Local,
                session_id: &id.to_string(),
                envelope_id: "mailbox-refusal",
                agy_turn_budget: None,
                staged_effects: &effects,
                skip_empty_receipt: false,
                finished_start: None,
            },
            (
                id,
                HookMutationScope {
                    machine_id: id,
                    project_id: id
                }
            ),
            &|| true,
        )
        .await,
        Err(AdapterExecutionError::Forbidden {
            code: BINDING_CHANGED
        })
    ));
}

impl HookExecution {
    /// One rule pass over `event`: its project, its bound session and the driver's answer,
    /// as the decision, its staged effects and its session. A hook that names no project
    /// answers an allow with no session; a failed pass answers as `failed_pass` does.
    pub(super) async fn pass(
        &self,
        binding: &PassBinding<'_>,
        event: &mut HookEvent,
        admission: &mut dyn AdmissionRelease,
    ) -> Result<Passed, AdapterExecutionError> {
        let replay_scope = binding.delivery.mutation_scope;
        let project = if let Some((_, scope)) = replay_scope {
            scope.project_id
        } else if let Some(project) = resolve_project(
            &self.context,
            binding.rows,
            binding.pool,
            binding.hub,
            binding.scope,
            event,
        )
        .await?
        {
            project
        } else {
            return Ok(Passed::default());
        };
        let adapter = binding.adapter;
        let row = if let Some(scope) = replay_scope {
            Some(event_row(binding.rows, scope, event).await?)
        } else if adapter.codex.is_some() {
            adapter.row.clone()
        } else {
            bound_session(
                binding.rows,
                binding.header,
                binding.admitted_machine,
                &event.session_id,
                event.source,
            )
            .await?
        };
        let row = match row {
            None if binding.proven_header => {
                proven_row(binding.rows, binding.header, binding.admitted_machine).await?
            }
            bound => bound,
        };
        // The header's row, proven on its id and the admitted machine, carries its own project
        // (session_lookup.py:284-317, :152-154). A node's explicit project is already dropped.
        let project = match &row {
            Some(row)
                if binding.scope == EpochScope::Local
                    && row.machine_id == binding.admitted_machine
                    && binding.header.and_then(|id| Uuid::parse_str(id).ok()) == Some(row.id) =>
            {
                event.project_id = Some(row.project_id.to_string());
                event
                    .data
                    .insert("project_id".into(), json!(row.project_id));
                row.project_id
            }
            _ => project,
        };
        let picked = OnceLock::new();
        if matches!(binding.scope, EpochScope::Remote(_)) {
            let checkout = super::node_checkout::NodeCheckout::current();
            checkout.require_project(project);
            if let Some(row) = &row {
                checkout.require_project(row.project_id);
            }
        }
        let session_id = row.as_ref().map(|row| row.id);
        if session_id.is_none() {
            refuse_missing_claude_node_session(binding, event, project).await?;
        }
        let door = self
            .door()
            .ok_or_else(|| unavailable("no hook lanes are bound"))?;
        let skipped_begin = OnceLock::new();
        let launch_submission = OnceLock::new();
        let completion = self
            .context
            .extension::<std::sync::Arc<dyn gobby_agents::runs::completion::CompletionDelivery>>();
        let end_proof = crate::hook_session_end::durable::EndProof {
            progress: self
                .context
                .extension::<crate::startup::progress::StartupProgress>(),
            host: self
                .context
                .extension::<crate::periodic::unhealthy_agents::SweepHost>(),
        };
        let dispatched = crate::hook_session_end::durable::END_PROOF
            .scope(
                end_proof,
                door.lanes.dispatch(
                    DoorPass {
                        delivery: binding.delivery,
                        skipped_begin: &skipped_begin,
                        launch_submission: &launch_submission,
                        manager: &door.manager,
                        pass: binding.pass,
                        rows: binding.rows,
                        project,
                        row: row.as_ref(),
                        adopts: row.is_none()
                            && binding.header.is_none()
                            && binding.scope == EpochScope::Local,
                        picked: &picked,
                        agent: binding.agent,
                        matches_no_row: binding.matches_no_row,
                        scope: binding.scope,
                        deadline: binding.deadline,
                        completion: completion.as_deref().map(AsRef::as_ref),
                    },
                    event,
                    admission,
                ),
            )
            .await;
        if DETACHED_REPLAY
            .try_with(|context| context.report.binding_changed.load(Ordering::Relaxed))
            .unwrap_or(false)
        {
            return Err(AdapterExecutionError::Forbidden {
                code: BINDING_CHANGED,
            });
        }
        // The run's row moved after the hook was admitted. A failed tool decision would only block.
        if binding.rows.run_refused() {
            return Err(refuse_session());
        }
        if dispatched.is_err()
            && let Some(scope) = replay_scope
        {
            scoped_row(binding.rows, scope).await?;
        }
        let row = row.or_else(|| picked.into_inner());
        let session_id = row.as_ref().map(|row| row.id);
        match dispatched {
            Ok(pass) => Ok(Passed {
                response: pass.response,
                staged: pass.staged,
                session: pass.session,
                verdict: pass.verdict,
                skipped_begin: skipped_begin.get().is_some(),
                launch_submission: launch_submission.into_inner(),
                row,
                exported: pass.exported,
            }),
            Err(DispatchError::Rule(error)) => Ok(Passed {
                response: failed_pass(binding.pool, event, session_id, binding.deadline, error)
                    .await?,
                skipped_begin: skipped_begin.get().is_some(),
                session: session_id,
                verdict: session_id,
                row,
                ..Passed::default()
            }),
            Err(DispatchError::ManagedRunRetryable { reason }) => {
                Err(AdapterExecutionError::AgentRunIdentityPending { reason })
            }
            // Python blocks a tool call whose evaluation failed; no receipt carries the block.
            Err(error)
                if matches!(
                    event.event_type,
                    HookEventType::BeforeTool | HookEventType::PermissionRequest
                ) =>
            {
                tracing::warn!(target: "gobby.hooks", %error, "hook dispatch failed");
                let blocked = failed_pass(
                    binding.pool,
                    event,
                    session_id,
                    binding.deadline,
                    DriverError::SeamUnavailable,
                );
                Ok(Passed {
                    response: blocked.await?,
                    row,
                    ..Passed::default()
                })
            }
            Err(error) => Err(unavailable(error.to_string())),
        }
    }

    /// Runs one delivery the inbox replays, which no caller waits for.
    pub async fn replay(
        &self,
        delivery: AdmittedDelivery,
    ) -> Result<AdapterOutcome, AdapterExecutionError> {
        self.run(delivery, SweepMode::Replay).await
    }

    /// Runs one delivery, then settles the claim its caller proved. A failed hook settles none.
    pub(super) async fn run(
        &self,
        delivery: AdmittedDelivery,
        mode: SweepMode,
    ) -> Result<AdapterOutcome, AdapterExecutionError> {
        use super::node_checkout::{DELIVERY, NodeCheckout};
        use gobby_agents::effects::MachineEffects;

        let (EpochScope::Remote(machine), Some(pool), Some(effects)) = (
            delivery.scope,
            self.context.serve_pool(),
            self.context.extension::<Arc<dyn MachineEffects>>(),
        ) else {
            return self.run_delivery(delivery, mode).await;
        };
        super::origin::bind(delivery.hub, delivery.scope)?;
        let cwd = delivery
            .envelope
            .input_data
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let checkout = NodeCheckout::admit(
            Arc::clone(&pool),
            Arc::clone(effects.as_ref()),
            machine,
            cwd,
            delivery.deadline,
        )
        .await;
        let runtime = tokio::runtime::Handle::current();
        let capture = FenceCapture::current_for(&pool).unwrap_or_else(|| pool.capture_fence());
        let execution = self.clone();
        let (_caller, cancelled) = tokio::sync::oneshot::channel::<()>();
        // The hosted rule engine has synchronous read callbacks. Its worker waits for the
        // node sender on the daemon runtime, whose own threads remain available to route it.
        tokio::task::spawn_blocking(move || {
            runtime.block_on(capture.scope(DELIVERY.scope(checkout, async move {
                tokio::select! {
                    _ = cancelled => Err(super::unavailable("the hook delivery was dropped")),
                    answer = execution.run_delivery(delivery, mode) => answer,
                }
            })))
        })
        .await
        .map_err(|_| super::unavailable("the remote hook worker did not finish"))?
    }

    async fn run_delivery(
        &self,
        delivery: AdmittedDelivery,
        mode: SweepMode,
    ) -> Result<AdapterOutcome, AdapterExecutionError> {
        let live = delivery.live_decision_id.is_some();
        let mut proven = None;
        let mut outcome = self.adapt(delivery, mode, &mut proven, None).await?;
        if let Some(claim) = proven
            && settles(live, outcome.evaluated, &outcome.response)
            && let Some((pool, door)) = self.context.serve_pool().zip(self.door())
        {
            outcome.credential = claim.settle(&pool, &door.lanes.handles().home).await;
        }
        Ok(outcome)
    }
}
