//! A rule's inline call while the gateway decides an operator's own tool call.

use std::time::Duration;

use gobby_core::admission::InProcessDispatchError;
use gobby_core::postgres_pool::Pool;
use gobby_workflows::engine::driver::SessionBinding;
use serde_json::{Map, Value};

use super::{BoundDispatch, Outbound, dispatch, external_call, retain_declared};
use crate::mcp::authority::{AuthorityClass, AuthorizedScope, EffectAuthority};
use crate::mcp::registry_hook::NativeToolsSlot;
use crate::mcp::resolve;

/// Runs one tool call a rule makes, under `operator`, the authority the gateway call was verified
/// with, for the `session` and project that call was decided for (factory.py:451-474). The
/// session's own identity is neither minted nor used. Only an API key or a browser user is an
/// operator. The receipt carries no credential, so a tool Python still serves is refused, and a
/// native memory write is refused as unclassified. A server the gateway's own external backend
/// serves is called there with `rule_arguments`, what the rule wrote, by `timeout`.
pub(crate) async fn call_for_operator(
    db: &Pool,
    slot: &NativeToolsSlot,
    operator: &EffectAuthority,
    session: &SessionBinding,
    (server, tool): (&str, &str),
    (mut args, rule_arguments): (Map<String, Value>, &Map<String, Value>),
    timeout: Option<Duration>,
) -> Result<Value, InProcessDispatchError> {
    if !matches!(
        operator.class(),
        AuthorityClass::ApiKey | AuthorityClass::Browser
    ) {
        return Err(InProcessDispatchError::Unauthorized);
    }
    let tools = slot.get().ok_or(InProcessDispatchError::SeamUnavailable)?;
    let routed = resolve::routed(tools.table(), server, tool);
    retain_declared(&tools, (&routed, tool), &mut args);
    let project = Some(session.project_id.to_string());
    let scope = AuthorizedScope::new(
        operator.clone(),
        Some(session.session_id.to_string()),
        project.clone(),
        project,
    );
    if let Some(external) = tools.external_for(&routed) {
        return external_call::call_rule(
            external,
            scope,
            (&routed, tool),
            args,
            Some(rule_arguments),
            timeout,
        )
        .await;
    }
    let bound = BoundDispatch::mint(&scope, operator.tool_caller(), Outbound::NativeOnly);
    dispatch(
        Some(tools),
        Some(db),
        (server, tool),
        args,
        bound.authority(),
    )
    .await
}
