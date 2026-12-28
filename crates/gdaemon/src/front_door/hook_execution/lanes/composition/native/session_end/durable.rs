use gobby_agents::session_end_decision::SessionEndAction;
use gobby_agents::termination::{EndedRunAction, EndedRunOutcome, EndedSessionRun, hand_off};
use gobby_ingress::adapters::hook_types::SessionEndReason;
use gobby_ingress::handlers::session_end::classify_end_status;
use gobby_sessions::end_status::EndDisposition;
use gobby_sessions::processor::Processor;
use gobby_workflows::event::HookDecision;
use serde_json::Value;

use super::*;
use crate::front_door::hook_execution::replay::archive_replay_end;
use crate::hook_handlers::composer::end_ports::flush_before_decision;
use crate::hook_handlers::session_end::{SessionEndPorts, end_reason};
use crate::hook_handlers::shell_receipts::ShellWriteLedger;
use crate::hook_session_end::{
    SessionEndRelease, SessionEndReleases,
    durable::{self, CommitEnd, DebtFence, END_DEBT, END_PROOF, EndError, Presence},
    terminated_releases, unregister_session_end_processor,
};

const SUPERSEDED: &str = "superseded_hook";

fn allow() -> Option<HookResponse> {
    Some(HookResponse {
        decision: HookDecision::Allow,
        ..HookResponse::default()
    })
}

fn archive(reason: &'static str) -> Result<Option<HookResponse>, HandlerError> {
    archive_replay_end(reason);
    Ok(allow())
}

pub(super) async fn end(
    ports: &NativeEnd<'_, impl ShellWriteLedger>,
    services: &DoorEnd<'_>,
    event: &HookEvent,
    replay_key: Option<&str>,
    live_key: Option<&str>,
) -> Result<Option<HookResponse>, HandlerError> {
    let Some((owner, binding)) = ports.binding.as_ref() else {
        return Ok(None);
    };
    let owner = *owner;
    let reason = end_reason(event.data.get("reason"));
    let status = classify_end_status(
        reason,
        Some(&binding.session_type),
        binding.previous_status.as_deref(),
    );
    if binding.source != event.source
        || !status.is_terminal_outcome()
        || binding.native_child
        || binding.live_cli
        || (reason == SessionEndReason::Clear && binding.spawned)
        || (replay_key.is_none() && binding.previous_status.as_deref() == Some("awaiting_handoff"))
    {
        return Ok(None);
    }
    let run_id = services.run_id.and_then(|id| Uuid::try_parse(id).ok());
    let Some(_admission) = services.admissions.acquire(owner.session) else {
        return if replay_key.is_some() || live_key.is_some() {
            Err(unbound("the live SessionEnd"))
        } else {
            Ok(allow())
        };
    };
    let effects = EndEffects {
        pool: ports.pool,
        processor: ports.processor,
        services,
        sandbox: services.sandbox,
    };
    let previous = durable::inspect(ports.pool, owner, run_id)
        .await
        .map_err(|_| unbound("the ended session"))?;
    if let Some(key) = replay_key {
        if previous.superseded(key) {
            return archive(SUPERSEDED);
        }
        if previous.spool_key() == Some(key) {
            if !previous.owns_debt(owner, key) {
                return archive(SUPERSEDED);
            }
            if previous
                .run
                .as_ref()
                .is_some_and(|run| !run.terminal_status)
            {
                return Err(unbound("the pending run termination"));
            }
            effects
                .release_debt(owner, run_id, key, previous.owns_run_releases())
                .await?;
            return Ok(allow());
        }
    }
    if let Some(old_key) = previous.spool_key() {
        if replay_key.is_none() && run_id.is_none() && live_key.is_some_and(|key| key != old_key) {
            if !previous.owns_debt(owner, old_key) {
                return Err(unbound("the superseded SessionEnd"));
            }
            let cleanup = END_DEBT
                .scope(
                    DebtFence::new(owner, old_key, None),
                    effects.apply(owner, None, None, false),
                )
                .await;
            if cleanup.is_err() {
                // The old file still owns these effects. A later drain can retry them.
                return Ok(allow());
            }
            durable::supersede_unmanaged(ports.pool, owner, &previous)
                .await
                .map_err(|_| unbound("the superseded SessionEnd"))?;
            return Ok(allow());
        }
        return if replay_key.is_some() {
            archive(SUPERSEDED)
        } else {
            Ok(allow())
        };
    }
    if matches!(previous.status.as_str(), "expired" | "deleted") {
        return if replay_key.is_some() {
            archive(SUPERSEDED)
        } else {
            Ok(None)
        };
    }
    let key = if replay_key.is_some() {
        replay_key
    } else if let Some(key) = live_key {
        if confirms_live_spool(services, event, owner, key).await {
            Some(key)
        } else if run_id.is_some() {
            return Err(unbound("the managed SessionEnd spool"));
        } else {
            None
        }
    } else {
        None
    };
    if run_id.is_none() && key.is_none() {
        return Ok(None);
    }
    ports.apply(SessionEndStep::MarkRecentlyHandled).await?;
    if reason == SessionEndReason::Clear {
        ports.apply(SessionEndStep::ResetOperatorIdentity).await?;
    }
    let proof = END_PROOF.try_with(Clone::clone).ok();
    let managed_replay = replay_key.is_some() && run_id.is_some();
    let proof = if managed_replay {
        Some(
            proof
                .as_ref()
                .filter(|proof| proof.ready())
                .ok_or_else(|| unbound("terminal recovery"))?,
        )
    } else {
        None
    };
    let mut presence = Presence::Absent;
    if let (Some(proof), Some(run)) = (proof, &previous.run) {
        if run.resume_in_progress {
            return Err(unbound("the pending run resume"));
        }
        if run.attempt.terminal_id.is_none() {
            return archive(SUPERSEDED);
        }
        presence = proof.presence(run, owner).await;
        if presence == Presence::Live {
            return Err(unbound("the live SessionEnd terminal"));
        }
    }
    let mut verdict = None;
    let mut admitted = None;
    if let Some(run_id) = run_id {
        let run = services
            .admit_run(owner)
            .await?
            .filter(|run| {
                run.admission.run_id() == run_id && run.admission.session_id() == owner.session
            })
            .ok_or_else(|| unbound("the ended run"))?;
        let turns = if binding.hub_local {
            None
        } else {
            Some(ports.attested_turns().await.unwrap_or(0))
        };
        flush_before_decision(ports.processor, owner.session, services.wait_cutoff()).await;
        let decided = match services.decision(owner, run_id, turns).await {
            Ok(decided) => decided,
            Err(EndDecisionError::InvalidStepSnapshot) if replay_key.is_some() => {
                return archive("invalid_step_workflow_snapshot");
            }
            Err(error) => return Err(error.handler()),
        };
        if managed_replay {
            if !decided.held_terminals.is_empty() {
                return Err(unbound("the terminal spawn"));
            }
            if presence == Presence::Unknown {
                return archive(SUPERSEDED);
            }
        }
        admitted = Some(run);
        verdict = Some(decided);
    }
    if matches!(
        reason,
        SessionEndReason::Exit | SessionEndReason::Logout | SessionEndReason::PromptInputExit
    ) {
        let _ = ports.apply(SessionEndStep::SettleGracefulOwner).await;
    }
    let request = run_id
        .zip(verdict.as_ref())
        .map(|(run_id, verdict)| EndedSessionRun {
            run_id,
            session_id: owner.session,
            action: match &verdict.decision.action {
                SessionEndAction::Complete => EndedRunAction::Complete,
                SessionEndAction::Fail { reason } => EndedRunAction::Fail { reason },
            },
            result: Some(&verdict.decision.result),
            tool_calls_count: verdict.decision.tool_calls_count,
            turns_used: verdict.decision.turns_used,
            sandbox_violations: verdict.sandbox_violations,
            held_terminals: &verdict.held_terminals,
        });
    let committed = match (CommitEnd {
        owner,
        previous: &previous,
        status: ports.status,
        disposition: EndDisposition::Ordinary,
        key,
        verdict: request,
        proof,
    })
    .write(ports.pool)
    .await
    {
        Ok(committed) => committed,
        Err(EndError::Superseded) => return archive(SUPERSEDED),
        Err(error) => {
            tracing::warn!(session = %owner.session, %error, "SessionEnd commit deferred");
            return Err(unbound("the SessionEnd commit"));
        }
    };
    if !committed.expired {
        return Ok(allow());
    }
    let fresh = FreshEnd {
        cwd: event.data.get("cwd").and_then(Value::as_str),
        admitted: admitted.as_ref(),
        outcome: committed.run,
    };
    let owns_run_releases = matches!(committed.run, Some(EndedRunOutcome::Terminated { .. }));
    if let Some(key) = key {
        // The end's admission remains held through this entire scope.
        END_DEBT
            .scope(DebtFence::new(owner, key, run_id), async {
                effects
                    .apply(owner, run_id, Some(fresh), owns_run_releases)
                    .await?;
                durable::clear(ports.pool, owner)
                    .await
                    .map_err(|_| unbound("the SessionEnd cleanup mark"))
            })
            .await?;
    } else {
        effects
            .apply(owner, run_id, Some(fresh), owns_run_releases)
            .await?;
    }
    Ok(allow())
}

async fn confirms_live_spool(
    services: &DoorEnd<'_>,
    event: &HookEvent,
    owner: WakeBinding<'_>,
    key: &str,
) -> bool {
    let path = services
        .handles
        .home
        .join("hooks/inbox")
        .join(format!("{key}.json"));
    let stored = tokio::task::spawn_blocking(move || {
        let (bytes, _, _) = crate::hook_spool::read_bytes(&path).ok()?;
        serde_json::from_slice::<Value>(&bytes).ok()
    })
    .await
    .ok()
    .flatten();
    let Some(stored) = stored else { return false };
    let input = &stored["input_data"];
    let session = stored["headers"].as_object().and_then(|headers| {
        headers.iter().find_map(|(name, value)| {
            name.eq_ignore_ascii_case("X-Gobby-Session-Id")
                .then(|| value.as_str())
                .flatten()
        })
    });
    stored["source"].as_str() == Some(owner.source)
        && gobby_ingress::adapters::capabilities::logged_event_type(
            owner.source,
            stored["hook_type"].as_str().unwrap_or_default(),
        ) == "session_end"
        && input["session_id"].as_str() == Some(owner.external_id)
        && session.is_none_or(|id| Uuid::try_parse(id).ok() == Some(owner.session))
        && input["machine_id"]
            .as_str()
            .is_none_or(|id| Uuid::try_parse(id).ok() == Some(owner.scope.machine_id))
        && stored["response_capability"].as_str() == Some("hook-response.v1")
        && input.get("reason") == event.data.get("reason")
        && input.get("cwd") == event.data.get("cwd")
        && input["terminal_context"]["gobby_agent_run_id"].as_str() == services.run_id
}

struct EndEffects<'a> {
    pool: &'a gobby_core::postgres_pool::Pool,
    processor: &'a Processor,
    services: &'a dyn EndServices,
    sandbox: &'a SandboxReaper,
}

struct FreshEnd<'a> {
    cwd: Option<&'a str>,
    admitted: Option<&'a EndRun<'a>>,
    outcome: Option<EndedRunOutcome>,
}

impl EndEffects<'_> {
    async fn release_debt(
        &self,
        owner: WakeBinding<'_>,
        run_id: Option<Uuid>,
        key: &str,
        owns_run_releases: bool,
    ) -> Result<(), HandlerError> {
        END_DEBT
            .scope(DebtFence::new(owner, key, run_id), async {
                self.apply(owner, run_id, None, owns_run_releases).await?;
                durable::clear(self.pool, owner)
                    .await
                    .map_err(|_| unbound("the SessionEnd cleanup mark"))
            })
            .await
    }

    async fn apply(
        &self,
        owner: WakeBinding<'_>,
        run_id: Option<Uuid>,
        fresh: Option<FreshEnd<'_>>,
        owns_run_releases: bool,
    ) -> Result<(), HandlerError> {
        let outcome = fresh.as_ref().and_then(|end| end.outcome);
        let admitted = fresh.as_ref().and_then(|end| end.admitted);
        if let Some(fresh) = &fresh {
            // A finished run's durable completion is independent of the end's cleanup.
            if let (Some(run), Some(EndedRunOutcome::Terminated { status })) = (admitted, outcome) {
                hand_off(run.delivery, run.admission.run_id(), status).await;
            }
            if outcome == Some(EndedRunOutcome::OwnedByTerminator) {
                return Err(unbound("the pending run termination"));
            }
            let _ = self
                .services
                .apply(owner, SessionEndStep::EnqueueAutoLink { cwd: fresh.cwd })
                .await;
        }
        if let Some(run_id) = run_id {
            let reaping;
            let releases: &dyn SessionEndReleases = if let Some(run) = admitted {
                run.releases
            } else {
                reaping = OwnerSessionEndReleases::for_run(
                    self.pool,
                    SessionEndScope {
                        machine_id: owner.scope.machine_id,
                        project_id: owner.scope.project_id,
                    },
                    run_id,
                    owner.session,
                    self.sandbox,
                );
                &reaping
            };
            let all = terminated_releases(run_id, owner.session);
            let already_terminal = [
                SessionEndRelease::Worktrees {
                    session_id: owner.session,
                },
                SessionEndRelease::Sandbox { run_id },
            ];
            let requests = if owns_run_releases {
                all.as_slice()
            } else {
                already_terminal.as_slice()
            };
            for release in requests {
                releases
                    .release(*release)
                    .await
                    .map_err(|_| unbound("the SessionEnd run resources"))?;
            }
        }
        self.services
            .apply(owner, SessionEndStep::UnbindEpicWorkspace)
            .await?;
        if self.services.workflow_cleanup_available()? {
            self.services
                .apply(owner, SessionEndStep::DeleteStepInstances)
                .await?;
        }
        unregister_session_end_processor(self.processor, owner.session);
        self.services
            .apply(owner, SessionEndStep::ReleasePlanningLocks)
            .await?;
        if let Some(terminal) = self.services.live_terminal(owner).await? {
            let terminal_id = terminal.id;
            let step = if terminal.owned_by_gobby && !terminal.has_agent_run {
                SessionEndStep::ReleaseTerminal { terminal_id }
            } else {
                SessionEndStep::MarkTerminalExited { terminal_id }
            };
            self.services.apply(owner, step).await?;
        }
        if fresh.is_some() {
            let _ = self
                .services
                .apply(owner, SessionEndStep::DispatchSummary)
                .await;
        }
        Ok(())
    }
}

impl super::super::Lanes {
    pub(crate) async fn recover_pending_session_end(
        &self,
        end: crate::hook_inbox_drain::session_end::PendingEnd,
    ) -> crate::hook_inbox_drain::DispatchOutcome {
        use crate::hook_inbox_drain::DispatchOutcome;
        let Some(_admission) = self.end_admissions.acquire(end.session) else {
            return DispatchOutcome::Duplicate;
        };
        let owner = WakeBinding {
            session: end.session,
            scope: gobby_sessions::hook_rows::HookMutationScope {
                machine_id: end.machine,
                project_id: end.project,
            },
            source: &end.source,
            external_id: &end.external,
        };
        let state = match durable::inspect(&self.handles.pool, owner, end.run).await {
            Ok(state) => state,
            Err(EndError::Changed) => return DispatchOutcome::Archived(SUPERSEDED),
            Err(_) => return DispatchOutcome::Failed,
        };
        if !state.owns_debt(owner, &end.key) {
            return DispatchOutcome::Archived(SUPERSEDED);
        }
        if state.run.as_ref().is_some_and(|run| !run.terminal_status) {
            return DispatchOutcome::Failed;
        }
        let Some(processor) = self.processor() else {
            return DispatchOutcome::Failed;
        };
        let environment = std::env::vars().collect();
        let sandbox = SandboxReaper::new(self.handles.home.clone(), &environment);
        let effects = EndEffects {
            pool: &self.handles.pool,
            processor,
            services: self.end_services(),
            sandbox: &sandbox,
        };
        match effects
            .release_debt(owner, end.run, &end.key, state.owns_run_releases())
            .await
        {
            Ok(()) => DispatchOutcome::Settled,
            Err(error) => {
                tracing::warn!(session = %owner.session, %error, "SessionEnd cleanup deferred");
                DispatchOutcome::Failed
            }
        }
    }
}
