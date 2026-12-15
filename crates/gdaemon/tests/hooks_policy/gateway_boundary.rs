//! The composed gateway's typed boundary: a caller identity that is not a UUID is refused before
//! any read, a failed rule pass denies the call with one audit row, and a rewrite whose arguments
//! are not an object is refused (result_handling.py:174-201, :218-229).

use std::sync::Arc;

use anyhow::{Result, anyhow};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_daemon::front_door::hook_runtime::policy::rule_pass;
use gobby_daemon::mcp::dispatch::{CallContext, CanonicalCall, PolicyError, PolicyOutcome};
use serde_json::{Map, json};

use super::{GATEWAY_TOOL, MCP_SERVER, seams, seed_rule};
use crate::hook_execution::{EXTERNAL, HUB, Hub, PROJECT, SESSION, uuid};

const FAILURE_RULE: &str = "proxy-evaluation-failure";
const FAILURE: &str = "Workflow evaluation failed: DeadlineExceeded";
const REWRITE_RULE: &str = "fixture-gateway-rewrite";

/// A malformed caller session or project id is refused and writes nothing. A pass whose deadline
/// has already passed fails, and the failure denies the call with one audit row under the
/// caller's session.
#[test]
fn gateway_refuses_malformed_identity_and_denies_a_failed_pass() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let call = call();

    for (case, caller) in [
        (
            "session",
            CallContext::new("not-a-session", Some(PROJECT.to_owned())),
        ),
        (
            "project",
            CallContext::new(SESSION, Some("not-a-project".to_owned())),
        ),
    ] {
        let decided = runtime.block_on(passes.gateway.before(&caller, &call));
        assert!(
            matches!(decided, Err(PolicyError::Refused)),
            "a malformed caller {case} id is refused: {decided:?}"
        );
    }
    assert_eq!(
        audit_rows(&hub)?,
        Vec::<AuditRow>::new(),
        "a refusal audits nothing"
    );

    let caller = CallContext::new(SESSION, Some(PROJECT.to_owned()));
    caller
        .policy_not_after
        .set(tokio::time::Instant::now())
        .map_err(|_| anyhow!("the policy deadline is unset"))?;
    let decided = runtime.block_on(passes.gateway.before(&caller, &call));
    let Ok(PolicyOutcome::Deny(payload)) = &decided else {
        return Err(anyhow!("the failed pass denies the call: {decided:?}"));
    };
    assert_eq!(
        payload,
        &json!({
            "success": false,
            "error": FAILURE,
            "error_code": "TOOL_BLOCKED",
            "server_name": MCP_SERVER,
            "tool_name": GATEWAY_TOOL,
        }),
    );
    assert_eq!(
        audit_rows(&hub)?,
        vec![AuditRow {
            rule_id: FAILURE_RULE.to_owned(),
            step: "-".to_owned(),
            tool_name: format!("{MCP_SERVER}:{GATEWAY_TOOL}"),
            condition: "-".to_owned(),
            reason: FAILURE.to_owned(),
        }],
        "the failure is audited once under the caller's session",
    );
    Ok(())
}

/// A rule that rewrites the call's arguments to a number leaves the gateway nothing it can
/// forward, so the call is refused.
#[test]
fn gateway_refuses_a_non_object_rewrite() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    seed_rule(
        &hub,
        REWRITE_RULE,
        10,
        json!({"event": "before_tool", "effects": [
            {"type": "rewrite_input", "input_updates": {"arguments": 7}},
        ]}),
    )?;
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let caller = CallContext::new(SESSION, Some(PROJECT.to_owned()));

    let decided = runtime.block_on(passes.gateway.before(&caller, &call()));
    assert!(
        matches!(decided, Err(PolicyError::Refused)),
        "non-object rewritten arguments are refused: {decided:?}"
    );
    Ok(())
}

fn call() -> CanonicalCall {
    CanonicalCall {
        server: MCP_SERVER.to_owned(),
        tool: GATEWAY_TOOL.to_owned(),
        arguments: Map::new(),
    }
}

#[derive(Debug, PartialEq, Eq)]
struct AuditRow {
    rule_id: String,
    step: String,
    tool_name: String,
    condition: String,
    reason: String,
}

fn audit_rows(hub: &Hub) -> Result<Vec<AuditRow>> {
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let rows = admin.query(
        "SELECT rule_id, step, tool_name, condition, reason FROM workflow_audit_log
          WHERE session_id = $1::text::uuid AND result = 'block' ORDER BY id",
        &[&SESSION],
    )?;
    rows.iter()
        .map(|row| {
            Ok(AuditRow {
                rule_id: row.try_get(0)?,
                step: row.try_get(1)?,
                tool_name: row.try_get(2)?,
                condition: row.try_get(3)?,
                reason: row.try_get(4)?,
            })
        })
        .collect()
}
