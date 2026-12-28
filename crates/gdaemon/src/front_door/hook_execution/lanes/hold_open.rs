//! The hold-open lane: interactive decisions held on a translated answer.
//!
//! Python: src/gobby/servers/routes/mcp/hooks.py:607-646, hook_hold_open.py:29-209 and
//! `live_interaction_response` (hook_responses.py:200-226). The order of the decision is
//! [`apply`]'s, the approval rules are [`approval_policy`]'s, and the pending interactions are
//! the bound [`Interactions`]'. With none bound (Python's missing manager) every local answer
//! is kept as translated, before any rule is read.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, anyhow, bail};
use gobby_core::family::ConfigEpoch;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::encodes_denial;
use gobby_sessions::approval_policy::{
    approval_key_for_tool, global_approval_rules, is_tool_auto_allowed,
    load_project_approval_rules, normalize_stored_approval_key, session_approval_rules,
};
use gobby_sessions::approved_tools::add_approved_tool_in;
use gobby_sessions::model::SessionRow;
use gobby_tasks::git::require_root;
use gobby_workflows::definitions::PermissionDecision;
use gobby_workflows::event::{HookDecision, HookResponse};
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use super::{HoldAdmission, HoldInput, HoldOpen, Interactions, LaneHandles};
use crate::front_door::hook_runtime::hold_open::{
    Delivery, Hook, Host, Interaction, Session, apply,
};
use crate::hold_open_interactions::HoldAuthorityUnavailable;

/// `GLOBAL_APPROVAL_RULES_CONFIG_KEY` (tool_approvals.py:24).
const GLOBAL_RULES_KEY: &str = "tool_approvals.global_rules";

pub(super) fn hold_open(handles: &LaneHandles) -> Arc<dyn HoldOpen> {
    Arc::new(HoldOpenLane {
        pool: handles.pool.clone(),
        hub: handles.hub,
        config: handles.config.clone(),
        interactions: handles.hold_open_interactions.clone(),
    })
}

struct HoldOpenLane {
    pool: Arc<Pool>,
    hub: Uuid,
    config: watch::Receiver<ConfigEpoch>,
    interactions: Option<Arc<dyn Interactions>>,
}

/// `HOLD_OPEN_HOOK_TYPE_MAP` (hook_responses.py:15-24).
fn hold_hook(hook_type: &str) -> Option<Hook> {
    Some(match hook_type {
        "PreToolUse" | "pre-tool-use" | "BeforeTool" => Hook::BeforeTool,
        "AskUserQuestion" => Hook::AskUser,
        "PermissionRequest" | "permission-request" => Hook::Permission,
        "PostToolUse" | "post-tool-use" => Hook::AfterTool,
        _ => return None,
    })
}

impl HoldOpen for HoldOpenLane {
    /// Nothing can be held without Interactions. A remote delivery still reaches `apply`, which
    /// refuses a web-chat hold before the host.
    fn can_hold(&self, scope: &EpochScope) -> bool {
        self.interactions.is_some() || *scope != EpochScope::Local
    }

    fn hold<'a>(
        &'a self,
        input: HoldInput<'a>,
    ) -> BoxFut<'a, anyhow::Result<Option<Map<String, Value>>>> {
        Box::pin(async move {
            let (Some(hook), Some(row)) = (hold_hook(input.hook_type), input.session) else {
                return Ok(None);
            };
            // No rule is read for an answer that cannot be held.
            if !self.can_hold(input.scope) {
                return Ok(None);
            }
            let host = SessionHost {
                lane: self,
                row,
                authority: input.authority,
                deadline: Instant::now() + input.write_timeout,
                write_timeout: input.write_timeout,
            };
            let held = apply(
                &host,
                Delivery {
                    scope: *input.scope,
                    session: Some(Session {
                        id: row.id,
                        web_chat: row.session_type == "web_chat",
                    }),
                    hook,
                    source: input.source,
                    input: &input.payload["input_data"],
                    adapter_denied: encodes_denial(input.result),
                },
            )
            .await;
            let held = match held {
                Err(error) if error.is::<HoldAuthorityUnavailable>() => Some(json!({
                    "decision": "deny", "reason": HoldAuthorityUnavailable.to_string()
                })),
                Err(error) if error.is::<ProjectMetadataUnavailable>() => Some(json!({
                    "decision": "deny", "reason": ProjectMetadataUnavailable.to_string()
                })),
                other => other?,
            };
            held.map(|answer| live_interaction_response(&input, answer))
                .transpose()
        })
    }
}

/// `live_interaction_response` (hook_responses.py:200-226): a human answer in the provider's
/// grammar. A denial stands alone; anything else merges into the translated answer.
fn live_interaction_response(
    input: &HoldInput<'_>,
    answer: Value,
) -> anyhow::Result<Map<String, Value>> {
    let Value::Object(answer) = answer else {
        bail!("a held interaction answered without an object");
    };
    let decision = match answer.get("decision").and_then(Value::as_str) {
        Some("approve") => Some((HookDecision::Allow, PermissionDecision::Allow)),
        Some("deny") => Some((HookDecision::Deny, PermissionDecision::Deny)),
        _ => None,
    };
    let mut answer = match decision {
        Some((decision, permission)) => (input.translate)(HookResponse {
            decision,
            permission_decision: Some(permission),
            reason: answer
                .get("reason")
                .and_then(Value::as_str)
                .map(str::to_owned),
            ..HookResponse::default()
        }),
        None => answer,
    };
    if encodes_denial(&answer) {
        return Ok(answer);
    }
    let mut merged = input.result.clone();
    if let Some(Value::Object(kept)) = merged.get("hookSpecificOutput")
        && let Some(Value::Object(output)) = answer.get_mut("hookSpecificOutput")
    {
        let mut both = kept.clone();
        both.append(output);
        *output = both;
    }
    merged.append(&mut answer);
    Ok(merged)
}

/// The project's metadata was refused, so no rule may approve the tool.
#[derive(Debug)]
struct ProjectMetadataUnavailable;

impl std::fmt::Display for ProjectMetadataUnavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("project_metadata_unavailable")
    }
}

impl std::error::Error for ProjectMetadataUnavailable {}

/// The services of one held session.
struct SessionHost<'a> {
    lane: &'a HoldOpenLane,
    row: &'a SessionRow,
    authority: Option<&'a gobby_ingress::adapter_execution::InteractionAuthority>,
    deadline: Instant,
    write_timeout: std::time::Duration,
}

impl SessionHost<'_> {
    fn interactions(&self) -> anyhow::Result<&dyn Interactions> {
        self.lane
            .interactions
            .as_deref()
            .context("no pending interactions are bound")
    }

    /// The project's rules at its registered checkout on this hub, never at the payload's cwd.
    /// A checkout that cannot be resolved allows nothing (hook_hold_open.py:92-112).
    async fn project_rules(&self) -> anyhow::Result<Vec<String>> {
        if self.row.machine_id != self.lane.hub {
            return Ok(Vec::new());
        }
        let Some(root) = self.checkout_root().await else {
            return Ok(Vec::new());
        };
        let deadline = self.deadline;
        tokio::task::spawn_blocking(move || {
            load_project_approval_rules(&root, deadline.saturating_duration_since(Instant::now()))
        })
        .await
        .context("the project approval rules reader stopped")?
        .map_err(|refusal| {
            tracing::warn!(?refusal, "project metadata refused for an approval check");
            ProjectMetadataUnavailable.into()
        })
    }

    async fn checkout_root(&self) -> Option<PathBuf> {
        let project = self.row.project_id.to_string();
        let machine = self.lane.hub.to_string();
        let root = match self.lane.pool.get().await {
            Ok(client) => require_root(&client, &project, &machine).await.ok(),
            Err(_) => None,
        };
        if root.is_none() {
            tracing::debug!("failed to resolve the project checkout for an approval check");
        }
        root?.ok().map(PathBuf::from)
    }
}

impl Host for SessionHost<'_> {
    fn auto_approve<'a>(
        &'a self,
        _session: Uuid,
        tool: &'a str,
        arguments: &'a Map<String, Value>,
    ) -> BoxFut<'a, anyhow::Result<bool>> {
        Box::pin(async move {
            let session = session_approval_rules(self.row.approved_tools_json.as_ref());
            let project = timeout_at(self.deadline, self.project_rules())
                .await
                .map_err(|_| HoldAuthorityUnavailable)??;
            let global = global_approval_rules(
                self.lane
                    .config
                    .borrow()
                    .active_values
                    .get(GLOBAL_RULES_KEY),
            );
            Ok(is_tool_auto_allowed(
                tool, arguments, &session, &project, &global,
            ))
        })
    }

    fn pending_count(&self, session: Uuid) -> BoxFut<'_, anyhow::Result<usize>> {
        Box::pin(async move {
            timeout_at(self.deadline, self.interactions()?.pending_count(session))
                .await
                .map_err(|_| HoldAuthorityUnavailable)?
        })
    }

    fn resolve<'a>(
        &'a self,
        session: Uuid,
        source: &'a str,
        interaction: Interaction<'a>,
    ) -> BoxFut<'a, anyhow::Result<Value>> {
        Box::pin(async move {
            self.interactions()?
                .resolve(
                    session,
                    source,
                    interaction,
                    self.authority,
                    self.deadline,
                    self.write_timeout,
                )
                .await
        })
    }

    fn remember_approval<'a>(
        &'a self,
        session: Uuid,
        tool: &'a str,
        arguments: &'a Map<String, Value>,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            let key = approval_key_for_tool(tool, arguments);
            let normalize = |stored: &str| {
                Some(normalize_stored_approval_key(stored)).filter(|k| !k.is_empty())
            };
            self.lane
                .pool
                .transaction(None, async |tx| {
                    add_approved_tool_in(tx, session, &key, &normalize).await
                })
                .await
                // The database's error can quote the row, so its text goes no further.
                .map_err(|_| anyhow!("the approved tool could not be stored"))
        })
    }

    fn terminal_question<'a>(
        &'a self,
        session: Uuid,
        hook: Hook,
        call_id: &'a str,
        arguments: &'a Map<String, Value>,
    ) -> BoxFut<'a, anyhow::Result<Option<Value>>> {
        Box::pin(async move {
            self.interactions()?
                .terminal_question(
                    session,
                    hook,
                    call_id,
                    arguments,
                    HoldAdmission {
                        authority: self.authority,
                        deadline: self.deadline,
                        write_timeout: self.write_timeout,
                    },
                )
                .await
        })
    }
}
