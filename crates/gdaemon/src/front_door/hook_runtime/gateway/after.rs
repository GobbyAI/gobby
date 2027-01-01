//! The native gateway's direct after-tool rule pass and executed outcome recording.

use gobby_sessions::model::TERMINAL_OWNER_STATUSES;
use gobby_workflows::evidence::tool_errors::track_executed_gateway_outcome;
use tokio::time::{Instant as Deadline, timeout_at};

use super::*;
use crate::mcp::authority::{AuthorityClass, machine_owner};
use crate::mcp::completion::CompletionInput;
use crate::mcp::completion::native_after::{
    AfterOrigin, NativeAfter, NativeAfterFailure, NativeAfterOutcome,
};
use crate::mcp::dispatch::OperatorAfterCaller;
use crate::mcp::session::OwnerKey;

impl NativeAfter for GatewayPolicy {
    fn authorize<'a>(
        &'a self,
        context: &'a CallContext,
        scope: &'a AuthorizedScope,
        deadline: Deadline,
    ) -> BoxFut<'a, Result<Option<AfterOrigin>, NativeAfterFailure>> {
        Box::pin(async move {
            let session = scope
                .session_id()
                .and_then(|id| Uuid::parse_str(id).ok())
                .ok_or(NativeAfterFailure::Authority)?;
            if let Some(caller) = &context.operator_after {
                return Ok(self
                    .operator_after_origin(scope, caller, session, deadline)
                    .await);
            }
            let project = scope
                .dispatch_project_id()
                .and_then(|id| Uuid::parse_str(id).ok())
                .ok_or(NativeAfterFailure::Authority)?;
            let row = self.after_row(session, deadline).await?;
            if row.project_id != project {
                return Err(NativeAfterFailure::Authority);
            }
            let authority = scope.authority();
            let stored = (row.id, row.project_id, row.machine_id);
            // After a `/clear` the pane's token still names its predecessor; the run's
            // recorded successor is the session it now speaks for.
            if !authority.binds(row.id, row.project_id, row.machine_id)
                && !timeout_at(
                    deadline,
                    authority.binds_run_successor(&self.pool, stored, project),
                )
                .await
                .map_err(|_| NativeAfterFailure::Deadline)?
            {
                return Err(NativeAfterFailure::Authority);
            }
            Ok(Some(AfterOrigin {
                session,
                project,
                machine: row.machine_id,
                created_at: row.created_at,
                agent_run_id: row.agent_run_id,
                agent_matches: claimed_run_matches(authority.claimed_run(), row.agent_run_id),
            }))
        })
    }

    fn evaluate<'a>(
        &'a self,
        origin: AfterOrigin,
        input: &'a CompletionInput<'_>,
        deadline: Deadline,
    ) -> BoxFut<'a, Result<NativeAfterOutcome, NativeAfterFailure>> {
        Box::pin(async move {
            let admission = self
                .admission
                .acquire(&origin.session.to_string(), PREFLIGHT_TIMEOUT, deadline)
                .await
                .ok_or(NativeAfterFailure::Deadline)?;
            let row = self.after_row(origin.session, deadline).await?;
            // A legitimately terminalized session keeps its origin. No live credential is
            // reconstructed after the handler consumes its admitted dispatch.
            if row.project_id != origin.project
                || row.machine_id != origin.machine
                || row.created_at != origin.created_at
                || (input.context.operator_after.is_some()
                    && row.agent_run_id != origin.agent_run_id)
            {
                return Err(NativeAfterFailure::Authority);
            }
            let evaluated = self.evaluate_after(input, &row, &origin, deadline).await;
            if Deadline::now() >= deadline || matches!(evaluated, Err(NativeAfterFailure::Deadline))
            {
                return Err(NativeAfterFailure::Deadline);
            }
            let caller = input.caller;
            let fin = input.fin;
            if track_executed_gateway_outcome(
                &self.pool,
                origin.session,
                (&caller.server, &caller.tool, &caller.arguments),
                (&fin.server, &fin.tool, &fin.arguments),
                &input.result,
                deadline,
            )
            .await
            .is_err()
            {
                tracing::warn!("the native after phase could not record the tool outcome");
            }
            if Deadline::now() >= deadline {
                return Err(NativeAfterFailure::Deadline);
            }
            Ok(NativeAfterOutcome {
                mark: evaluated?,
                _admission: admission,
            })
        })
    }
}

impl GatewayPolicy {
    /// Bind an after effect without limiting which sessions the operator may address.
    async fn operator_after_origin(
        &self,
        scope: &AuthorizedScope,
        caller: &OperatorAfterCaller,
        session: Uuid,
        deadline: Deadline,
    ) -> Option<AfterOrigin> {
        if session != caller.session || self.hub.is_nil() {
            return None;
        }
        let (class, user) = match &caller.owner {
            OwnerKey::ApiKey {
                user_id,
                machine_id,
                ..
            } if Uuid::parse_str(machine_id).ok() == Some(self.hub) => {
                (AuthorityClass::ApiKey, user_id)
            }
            OwnerKey::Browser { user_id, .. } => (AuthorityClass::Browser, user_id),
            OwnerKey::ApiKey { .. } => return None,
        };
        if class != scope.authority().class() {
            return None;
        }
        let row = self.after_row(session, deadline).await.ok()?;
        if row.project_id != caller.project
            || row.machine_id != self.hub
            || !row
                .status
                .as_deref()
                .is_some_and(|status| TERMINAL_OWNER_STATUSES.contains(&status))
            || !synthesizes_after(&row, after_source(&row))
        {
            return None;
        }
        let machine = row.machine_id.to_string();
        let owner = timeout_at(deadline, machine_owner(&self.pool, &machine))
            .await
            .ok()??;
        (owner == *user).then_some(AfterOrigin {
            session,
            project: row.project_id,
            machine: row.machine_id,
            created_at: row.created_at,
            agent_run_id: row.agent_run_id,
            agent_matches: false,
        })
    }

    async fn after_row(
        &self,
        session: Uuid,
        deadline: Deadline,
    ) -> Result<SessionRow, NativeAfterFailure> {
        timeout_at(deadline, self.session(session))
            .await
            .map_err(|_| NativeAfterFailure::Deadline)?
            .ok_or(NativeAfterFailure::Authority)
    }

    async fn evaluate_after(
        &self,
        input: &CompletionInput<'_>,
        row: &SessionRow,
        origin: &AfterOrigin,
        deadline: Deadline,
    ) -> Result<bool, NativeAfterFailure> {
        let source = after_source(row);
        if !synthesizes_after(row, source) {
            return Ok(false);
        }
        let mut event = timeout_at(
            deadline,
            self.event(input.context, Some(row), Some(row.project_id), input.fin),
        )
        .await
        .map_err(|_| NativeAfterFailure::Deadline)?
        .map_err(|_| NativeAfterFailure::Evaluation)?;
        event.event_type = HookEventType::AfterTool;
        event.metadata.remove("_mcp_proxy_direct_before_tool");
        event
            .metadata
            .insert("_mcp_proxy_direct_after_tool".into(), json!(true));
        event
            .metadata
            .insert("_cli_internal_request".into(), json!(input.cli_internal));
        event
            .data
            .insert("mcp_server".into(), json!(input.fin.server));
        event.data.insert("mcp_tool".into(), json!(input.fin.tool));
        event
            .data
            .insert("tool_output".into(), input.result.clone());
        let mut helpers = HookRuleHelperQueries::new(
            HookRuleSessionQueries::new(&self.pool, ProjectScope::Confined(row.project_id))
                .with_local_project_context(origin.machine == self.hub)
                .with_composer(self.composer.as_deref())
                .with_host(self.host.clone()),
            hook_definition_reads(Arc::clone(&self.pool))(),
        );
        let mut tasks =
            HookRuleTaskQueries::new(&self.pool, ProjectScope::Confined(row.project_id));
        // The handler can outlast the run its caller was admitted for.
        let agent_matches = origin.agent_matches && row.agent_run_id == origin.agent_run_id;
        let operator = input
            .context
            .effect_authority
            .as_ref()
            .filter(|_| input.context.operator_after.is_some());
        let caller = InlineCaller::of_gateway(operator, origin.agent_run_id);
        let outcome = INLINE_CALLER
            .scope(
                caller,
                self.driver.evaluate(DriverInput {
                    event: &mut event,
                    supports_model_context: false,
                    session_id: Some(row.id),
                    session_binding: Some(SessionBinding {
                        agent_matches,
                        ..row_binding(row)
                    }),
                    project: PassProject::Project(row.project_id),
                    checkout_origin: EpochScope::Local,
                    tool_classes: &self.tools.tool_classes(),
                    deadline: deadline.into_std(),
                    admission: &mut NoAdmission,
                    ownership: None,
                    session_queries: Some(&mut helpers),
                    task_queries: Some(&mut tasks),
                }),
            )
            .await
            .map_err(|error| match error {
                DriverError::DeadlineExceeded => NativeAfterFailure::Deadline,
                _ => NativeAfterFailure::Evaluation,
            })?;
        Ok(outcome.staged_effects.direct_step_processed
            && matches!(
                source,
                SessionSource::Claude
                    | SessionSource::Codex
                    | SessionSource::Droid
                    | SessionSource::Grok
                    | SessionSource::Agy
            ))
    }
}

fn after_source(row: &SessionRow) -> SessionSource {
    SessionSource::from_wire(&row.source).unwrap_or(SessionSource::Unknown)
}

fn synthesizes_after(row: &SessionRow, source: SessionSource) -> bool {
    row.agent_run_id.is_some() || matches!(source, SessionSource::Pipeline | SessionSource::Unknown)
}
