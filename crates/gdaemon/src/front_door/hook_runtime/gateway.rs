//! The MCP gateway's pre-dispatch policy: the before-tool rule pass Python runs for a direct
//! `call_tool` (`apply_before_tool_enforcement`, mcp_proxy/services/result_handling.py:112-231),
//! over the driver the hook door's rule pass uses.

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::SessionAdmission;
use gobby_ingress::pending_tool_context::{ContextScope, PendingMatch, PendingToolContexts};
use gobby_sessions::lineage::TERMINAL_STATUSES;
use gobby_sessions::model::SessionRow;
use gobby_sessions::ports::ProjectScope;
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use gobby_tasks::git::{registered_overlay, require_root};
use gobby_terminals::composer_ledger::ComposerLedger;
use gobby_workflows::condition::helpers::sessions::HelperQueries;
use gobby_workflows::condition::rule_queries::TaskQueries;
use gobby_workflows::engine::agent_limits::SETUP_FAILED;
use gobby_workflows::engine::driver::{
    AdmissionRelease, DriverError, DriverInput, PassProject, RuleDriver, SessionBinding,
};
use gobby_workflows::engine::native_driver::{BlockAuditRow, DriverStore, HubDriverStore};
use gobby_workflows::event::{HookDecision, HookEvent, HookEventType, SessionSource};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use super::helper_queries::HookRuleHelperQueries;
use super::policy::{RegisteredTools, SessionActivation, reconcile_ahead};
use crate::front_door::hook_execution::lanes::{INLINE_CALLER, InlineCaller, claimed_run_matches};
use crate::front_door::hook_execution::row_binding;
use crate::hook_definition_reads::hook_definition_reads;
use crate::hook_rule_queries::{HookRuleHost, HookRuleSessionQueries, HookRuleTaskQueries};
use crate::mcp::authority::{AuthorityClass, AuthorizedScope};
use crate::mcp::dispatch::{
    CallContext, CanonicalCall, DirectCompletionTarget, InstalledScope, PolicyError, PolicyOutcome,
    PreDispatch, ToolScopeEvaluation,
};
use crate::mcp::in_process::VerifiedScopeCaller;
use crate::mcp::preflight::PREFLIGHT_TIMEOUT;
use crate::mcp::session::OwnerKey;

#[path = "gateway/after.rs"]
mod after;

/// The wrapper tool a direct gateway call is evaluated as.
const CALL_TOOL: &str = "mcp__gobby__call_tool";
/// `ToolProxyErrorCode.TOOL_BLOCKED`.
const TOOL_BLOCKED: &str = "TOOL_BLOCKED";

/// The gateway's pre-dispatch policy over the shared rule driver.
pub(super) struct GatewayPolicy {
    pub(super) driver: Arc<dyn RuleDriver>,
    pub(super) tools: Arc<dyn RegisteredTools>,
    pub(super) provider_contexts: Arc<PendingToolContexts>,
    pub(super) activation: Arc<dyn SessionActivation>,
    /// The hook door's per-session admission, so a session's pass and its hooks queue as one.
    pub(super) admission: Arc<SessionAdmission>,
    /// The installed-scope evaluator a native memory write is classified by, shared with the
    /// hook pass's inline calls.
    pub(super) scope: Arc<InstalledScope>,
    /// The composer states a rule reads. `None` answers unavailable.
    pub(super) composer: Option<Arc<tokio::sync::Mutex<ComposerLedger>>>,
    pub(super) pool: Arc<Pool>,
    pub(super) hub: Uuid,
    /// Where the checkout and session folder helpers answer; without it they are unavailable.
    pub(super) host: Option<HookRuleHost>,
}

impl PreDispatch for GatewayPolicy {
    /// Python bounds the gateway pass by nothing of its own; the gateway waits as long as for
    /// preflight.
    fn deadline(&self) -> std::time::Duration {
        PREFLIGHT_TIMEOUT
    }

    fn before<'a>(
        &'a self,
        ctx: &'a CallContext,
        call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async move {
            // A malformed session or project id is refused before it can name or wait in a
            // queue.
            let session_id = Uuid::parse_str(&ctx.session_id).map_err(|_| PolicyError::Refused)?;
            let project = ctx
                .project_id
                .as_deref()
                .map(Uuid::parse_str)
                .transpose()
                .map_err(|_| PolicyError::Refused)?;
            let deadline = ctx
                .policy_not_after
                .get()
                .copied()
                .unwrap_or_else(|| tokio::time::Instant::now() + PREFLIGHT_TIMEOUT);
            // Held for this pass only, behind the session's in-flight hook.
            let _slot = self
                .admission
                .acquire_for(
                    &ctx.session_id,
                    PREFLIGHT_TIMEOUT,
                    deadline,
                    "native_mcp_policy",
                )
                .await
                .map_err(|_| PolicyError::Unavailable)?;
            self.decide(ctx, call, session_id, project).await
        })
    }

    /// A memory write's installed scope; any other call is not evaluated. It takes no
    /// admission slot: it only reads the hub, and the dispatcher bounds it by the one policy
    /// deadline.
    fn evaluate_tool_scope<'a>(
        &'a self,
        _context: &'a CallContext,
        caller: &'a VerifiedScopeCaller<'_>,
        call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<ToolScopeEvaluation, PolicyError>> {
        Box::pin(self.scope.memory_write_scope(caller, call))
    }
}

impl GatewayPolicy {
    /// Whether the call's operator may set up the stored session it names: any API key or a full
    /// browser login, admitted for this very row. Which machine the key was issued for and who
    /// owns the row's machine do not count, as in Python. It decides the setup and the record of
    /// a failed pass, and never speaks for the row.
    fn operator_sets_up(ctx: &CallContext, row: &SessionRow) -> bool {
        let (Some(caller), Some(authority)) = (&ctx.operator_setup, &ctx.effect_authority) else {
            return false;
        };
        let class = match caller.owner {
            OwnerKey::ApiKey { .. } => AuthorityClass::ApiKey,
            OwnerKey::Browser { .. } => AuthorityClass::Browser,
        };
        authority.class() == class && (caller.session, caller.project) == (row.id, row.project_id)
    }

    async fn decide(
        &self,
        ctx: &CallContext,
        call: &CanonicalCall,
        session_id: Uuid,
        project: Option<Uuid>,
    ) -> Result<PolicyOutcome, PolicyError> {
        let failure_fence = ctx.failure_attempt.get().map(|_| {
            gobby_core::postgres_pool::FenceCapture::current_for(&self.pool)
                .unwrap_or_else(|| self.pool.capture_fence())
                .with_own_flag()
        });
        // One project for the event and the rule pass: the caller's, else its session's.
        let row = self.session(session_id).await;
        let project = project.or(row.as_ref().map(|row| row.project_id));
        let mut event = self.event(ctx, row.as_ref(), project, call).await?;
        let deadline = ctx
            .policy_not_after
            .get()
            .map(|instant| instant.into_std())
            .unwrap_or_else(|| Instant::now() + PREFLIGHT_TIMEOUT);
        // Whether the caller's verified authority speaks for the stored row in its own
        // project: it binds the row, or its run's live recorded successor is the row. Read
        // once per call, before the first gate, within the policy deadline; an error or a
        // timeout speaks for nothing. The effect gates below consume only this answer; the
        // record of a failed pass also takes the operator admitted for the row.
        let speaks_for_row = match (
            row.as_ref().filter(|row| project == Some(row.project_id)),
            ctx.effect_authority.as_ref(),
        ) {
            (Some(row), Some(authority)) => {
                authority.binds(row.id, row.project_id, row.machine_id)
                    || matches!(
                        tokio::time::timeout_at(
                            tokio::time::Instant::from_std(deadline),
                            authority.binds_run_successor(
                                &self.pool,
                                (row.id, row.project_id, row.machine_id),
                                row.project_id,
                            ),
                        )
                        .await,
                        Ok(true)
                    )
            }
            _ => false,
        };
        // No setup applies to a session that has already ended; its stored limits hold, as in
        // Python.
        let operator_setup = row.as_ref().is_some_and(|row| {
            let ended = row
                .status
                .as_deref()
                .is_some_and(|status| TERMINAL_STATUSES.contains(&status));
            !ended && Self::operator_sets_up(ctx, row)
        });
        // The repair writes, so it runs only for a stored session within its own project. An
        // operator's call may name another project; the repair still takes the row's.
        if let Some(row) = row
            .as_ref()
            .filter(|row| operator_setup || project == Some(row.project_id))
        {
            // The repair writes under the stored row's machine, so only the caller's verified
            // agent authority speaking for this very row, or the operator admitted to name it,
            // scopes it (Local on the hub, else the row's node); any other caller, a nil
            // machine or a nil hub scopes nothing and the reconcile refuses it (origin.rs:20-26,
            // hook_deferred_activation.rs:333-337). The reconcile rechecks machine, project and
            // status under its lock before it writes.
            let scope = (speaks_for_row || operator_setup)
                .then_some(())
                .filter(|_| !row.machine_id.is_nil() && !self.hub.is_nil())
                .map(|_| {
                    if row.machine_id == self.hub {
                        EpochScope::Local
                    } else {
                        EpochScope::Remote(row.machine_id)
                    }
                });
            let set_up = reconcile_ahead(
                self.activation.as_ref(),
                &event,
                row.id,
                Some(row.project_id),
                scope,
                deadline,
            )
            .await;
            // The pass then refuses an agent's session even on the limits it stored before.
            if operator_setup && !set_up {
                event.metadata.insert(SETUP_FAILED.to_owned(), json!(true));
            }
        }

        // A pending context of the hook that already allowed this call marks it a duplicate
        // (result_handling.py:152-169).
        let pending = row
            .as_ref()
            .filter(|row| project == Some(row.project_id))
            .map_or(PendingMatch::Absent, |row| {
                self.provider_contexts.lookup(
                    ContextScope {
                        machine: row.machine_id,
                        project: row.project_id,
                        session: row.id,
                        source: event.source,
                    },
                    &event.data,
                )
            });
        if let PendingMatch::Unique { agent_id } = pending {
            if let Some(agent_id) = agent_id {
                event
                    .data
                    .insert("agent_id".into(), Value::String(agent_id));
            }
            event
                .metadata
                .insert("_mcp_proxy_duplicate_before_tool".to_owned(), json!(true));
        }

        // Where an allowed call's gateway step completion is recorded: the provider contexts of
        // the stored row the caller's verified authority speaks for, keyed by the caller's call
        // as its own after-tool reports it, before any rewrite. Any other caller gets none, so
        // its provider after-tool completes the step as before.
        let direct_completion = row
            .as_ref()
            .filter(|row| project == Some(row.project_id))
            .filter(|_| speaks_for_row)
            .map(|row| {
                DirectCompletionTarget::new(
                    Arc::clone(&self.provider_contexts),
                    ContextScope {
                        machine: row.machine_id,
                        project: row.project_id,
                        session: row.id,
                        source: event.source,
                    },
                    event.data.clone(),
                )
            });

        let pass_project = match project {
            Some(id) => PassProject::Project(id),
            None => PassProject::GlobalOnly,
        };
        // The session helpers read within the call's project; without one they answer
        // unavailable.
        let local_project_context =
            speaks_for_row && row.as_ref().is_some_and(|row| row.machine_id == self.hub);
        let mut helpers = project.map(|id| {
            HookRuleHelperQueries::new(
                HookRuleSessionQueries::new(&self.pool, ProjectScope::Confined(id))
                    .with_local_project_context(local_project_context)
                    .with_composer(self.composer.as_deref())
                    .with_host(self.host.clone()),
                hook_definition_reads(Arc::clone(&self.pool))(),
            )
        });
        let mut tasks =
            project.map(|id| HookRuleTaskQueries::new(&self.pool, ProjectScope::Confined(id)));
        if let (Some(attempt), Some(fence), Some(row)) = (
            ctx.failure_attempt.get(),
            failure_fence,
            row.as_ref().filter(|row| project == Some(row.project_id)),
        ) && (speaks_for_row || Self::operator_sets_up(ctx, row))
            && let Ok(created_at) = time::OffsetDateTime::from_unix_timestamp(
                row.created_at.timestamp(),
            )
            .and_then(|time| time.replace_nanosecond(row.created_at.timestamp_subsec_nanos()))
        {
            attempt
                .receipt
                .arm(super::pre_dispatch_failure::AdmittedFailure {
                    fence,
                    session: row.id,
                    project: row.project_id,
                    machine: row.machine_id,
                    created_at,
                    identity: ctx.failure_identity(call),
                });
        }
        let tool_classes = self.tools.tool_classes();
        // The scope is this pass alone: it ends with the evaluation, however that ends.
        let evaluated = INLINE_CALLER
            .scope(
                InlineCaller::of_gateway(
                    ctx.effect_authority.as_ref(),
                    row.as_ref().and_then(|row| row.agent_run_id),
                ),
                self.driver.evaluate(DriverInput {
                    event: &mut event,
                    supports_model_context: false,
                    session_id: Some(session_id),
                    session_binding: row.as_ref().map(|row| SessionBinding {
                        agent_matches: speaks_for_row
                            && claimed_run_matches(
                                ctx.effect_authority
                                    .as_ref()
                                    .and_then(|authority| authority.claimed_run()),
                                row.agent_run_id,
                            ),
                        ..row_binding(row)
                    }),
                    project: pass_project,
                    checkout_origin: EpochScope::Local,
                    tool_classes: &tool_classes,
                    deadline,
                    admission: &mut NoAdmission,
                    ownership: None,
                    session_queries: helpers
                        .as_mut()
                        .map(|helpers| helpers as &mut (dyn HelperQueries + Send)),
                    task_queries: tasks
                        .as_mut()
                        .map(|tasks| tasks as &mut (dyn TaskQueries + Send)),
                }),
            )
            .await;
        let response = match evaluated {
            Ok(outcome) => outcome.response,
            Err(error) => {
                let outcome = self.failed(session_id, call, &error).await;
                // The caller may send the same call again, so it gets no lasting refusal.
                if error == DriverError::AgentLimitsUnknown {
                    return Err(PolicyError::Unavailable);
                }
                if let Some(attempt) = ctx.failure_attempt.get() {
                    let _ = attempt.evaluation_error.set(error);
                }
                return Ok(outcome);
            }
        };
        if response.decision != HookDecision::Allow {
            let reason = response
                .reason
                .filter(|reason| !reason.is_empty())
                .unwrap_or_else(|| "Tool call blocked by workflow rules.".to_owned());
            return Ok(PolicyOutcome::Deny(blocked(call, &reason)));
        }
        let scope = ctx.effect_authority.clone().map(|authority| {
            let project = project.map(|id| id.to_string());
            AuthorizedScope::new(
                authority,
                Some(ctx.session_id.clone()),
                project.clone(),
                project,
            )
        });
        if let Some(modified) = response.modified_input {
            let outcome = PolicyOutcome::NativeRewrite {
                call: rewrite(call, &modified)?,
                scope: Box::new(scope.ok_or(PolicyError::Refused)?),
            };
            if let Some(target) = direct_completion {
                ctx.offer_direct_completion(target);
            }
            return Ok(outcome);
        }
        if let Some(scope) = scope {
            ctx.authorize_native_rewrite(call, scope)?;
        }
        if let Some(target) = direct_completion {
            ctx.offer_direct_completion(target);
        }
        Ok(PolicyOutcome::Allow)
    }

    /// `build_before_tool_event` (result_handling.py:31-63) with the session context Python
    /// resolves for it (`resolve_tool_event_context`, session_context.py:89-176).
    async fn event(
        &self,
        ctx: &CallContext,
        row: Option<&SessionRow>,
        project: Option<Uuid>,
        call: &CanonicalCall,
    ) -> Result<HookEvent, PolicyError> {
        let mut metadata = Map::new();
        metadata.insert("_platform_session_id".to_owned(), json!(ctx.session_id));
        let source = row
            .and_then(|row| SessionSource::from_wire(&row.source))
            .unwrap_or(SessionSource::Unknown);
        let cwd = match row {
            Some(row) => self.checkout(row).await?,
            None => None,
        };
        if let Some(external) = row
            .map(|row| row.external_id.as_str())
            .filter(|id| !id.is_empty())
        {
            metadata.insert("external_id".to_owned(), json!(external));
        }
        if let Some(cwd) = &cwd {
            metadata.insert("project_path".to_owned(), json!(cwd));
        }
        metadata.insert("_cli_internal_request".to_owned(), json!(ctx.cli_internal));
        metadata.insert("_mcp_proxy_direct_before_tool".to_owned(), json!(true));
        let mut data = Map::new();
        data.insert("tool_name".to_owned(), json!(CALL_TOOL));
        data.insert(
            "tool_input".to_owned(),
            json!({
                "server_name": call.server,
                "tool_name": call.tool,
                "arguments": call.arguments,
            }),
        );
        Ok(HookEvent {
            event_type: HookEventType::BeforeTool,
            session_id: ctx.session_id.clone(),
            source,
            timestamp: OffsetDateTime::now_utc(),
            data,
            machine_id: None,
            cwd,
            user_id: None,
            project_id: project.map(|id| id.to_string()),
            task_id: None,
            workflow_id: None,
            metadata,
            lifecycle: Default::default(),
        })
    }

    /// The caller's session row; a failed read leaves the source unknown, as Python logs and
    /// goes on (session_context.py:110-118).
    async fn session(&self, session_id: Uuid) -> Option<SessionRow> {
        let rows = self
            .pool
            .transaction(None, async |tx| {
                session_rows(
                    tx,
                    SessionSelector::SessionIds(&[session_id]),
                    RowLock::None,
                )
                .await
            })
            .await;
        match rows {
            Ok(rows) => rows.into_iter().next(),
            Err(_) => {
                tracing::warn!(%session_id, "Failed to load session for tool event; source will remain unknown");
                None
            }
        }
    }

    /// The registered working directory for the stored session on this hub.
    async fn checkout(&self, row: &SessionRow) -> Result<Option<String>, PolicyError> {
        if row.machine_id != self.hub {
            return Ok(None);
        }
        let project = row.project_id.to_string();
        let machine = row.machine_id.to_string();
        let client = self
            .pool
            .get()
            .await
            .map_err(|_| PolicyError::Unavailable)?;
        let Ok(root) = require_root(&client, &project, &machine)
            .await
            .map_err(|_| PolicyError::Unavailable)?
        else {
            return Ok(None);
        };
        let Some(workspace) = row
            .workspace_path
            .as_deref()
            .filter(|path| !path.is_empty())
        else {
            return Ok(Some(root));
        };
        if same_path(workspace, &root) {
            return Ok(Some(root));
        }
        let overlay = registered_overlay(&client, &machine, &project, workspace)
            .await
            .map_err(|_| PolicyError::Unavailable)?
            .ok_or(PolicyError::Refused)?;
        Ok(Some(overlay))
    }

    /// Python's answer to a failed pass (result_handling.py:170-197): the failure is audited
    /// as a block and the call denied.
    async fn failed(
        &self,
        session_id: Uuid,
        call: &CanonicalCall,
        error: &DriverError,
    ) -> PolicyOutcome {
        tracing::warn!(
            "Workflow evaluation failed for {}/{}: {error:?}",
            call.server,
            call.tool
        );
        let reason = format!("Workflow evaluation failed: {}", error.text());
        let tool = format!("{}:{}", call.server, call.tool);
        let row = BlockAuditRow {
            rule_name: "proxy-evaluation-failure",
            condition: None,
            reason: &reason,
        };
        HubDriverStore::new(&self.pool)
            .audit(session_id, "-", &tool, &[row])
            .await;
        PolicyOutcome::Deny(blocked(call, &reason))
    }
}

/// The deny payload of a blocked gateway call (result_handling.py:199-211).
fn blocked(call: &CanonicalCall, reason: &str) -> Value {
    json!({
        "success": false,
        "error": reason,
        "error_code": TOOL_BLOCKED,
        "server_name": call.server,
        "tool_name": call.tool,
    })
}

/// The call the pass's replacement input names (result_handling.py:213-231). Arguments given
/// as JSON text are decoded; anything but an object is refused.
fn rewrite(
    call: &CanonicalCall,
    modified: &Map<String, Value>,
) -> Result<CanonicalCall, PolicyError> {
    let text = |key: &str, given: &str| match modified.get(key) {
        Some(Value::String(value)) => value.clone(),
        Some(other) => other.to_string(),
        None => given.to_owned(),
    };
    let arguments = match modified.get("arguments") {
        None => call.arguments.clone(),
        Some(Value::Object(arguments)) => arguments.clone(),
        Some(Value::String(text)) => match serde_json::from_str(text) {
            Ok(Value::Object(arguments)) => arguments,
            _ => return Err(PolicyError::Refused),
        },
        Some(Value::Null) => Map::new(),
        Some(_) => return Err(PolicyError::Refused),
    };
    Ok(CanonicalCall {
        server: text("server_name", &call.server),
        tool: text("tool_name", &call.tool),
        arguments,
    })
}

/// `Path(a).resolve() == Path(b).resolve()`.
fn same_path(a: &str, b: &str) -> bool {
    let resolve = |path: &str| {
        std::fs::canonicalize(path)
            .or_else(|_| std::path::absolute(path))
            .unwrap_or_else(|_| Path::new(path).to_path_buf())
    };
    resolve(a) == resolve(b)
}

/// A gateway call holds no hook admission.
struct NoAdmission;

impl AdmissionRelease for NoAdmission {
    fn release(&mut self) {}
}
