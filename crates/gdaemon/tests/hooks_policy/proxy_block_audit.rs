//! The audit row of a block that a deferred proxy hook makes. No rule gate made it, so Python
//! writes one row under the proxy stage's own name, with no condition and the block's reason
//! (workflows/engine/core.py:717-729, evaluation.py:293-380, block_audit.py:34-63).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result, anyhow};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_runtime::policy::{PolicySeams, adapter_execution, rule_pass};
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::engine::lifecycle::{ProxyContext, ProxyHooks, ProxyResult};
use gobby_workflows::engine::pass::DeferredProxyHook;
use gobby_workflows::event::{HookDecision, HookResponse};
use serde_json::{Map, Value, json};

use crate::hook_execution::{Delivery, EXTERNAL, HUB, Hub, PROJECT, SESSION, uuid};

use super::{GATE, context, run, seams, seed_rule, tool};

const RULE: &str = "fixture-proxy-block";
const DENIAL: &str = "a synthetic proxy denial";
/// The name Python's proxy stage gives its block (core.py:722-729).
const PROXY_STAGE: &str = "rtk-pipeline";

/// A proxy hook's denial blocks the call and writes one block row under the proxy stage's
/// name: no condition, the called tool, no step, and the denial as its reason.
#[test]
fn proxy_hook_block_writes_its_audit_row() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    seed_rule(
        &hub,
        RULE,
        10,
        json!({"event": "before_tool", "effects": [{"type": "proxy_hook", "handler": GATE}]}),
    )?;
    let passes = rule_pass(
        Arc::clone(&hub.pool),
        uuid(HUB)?,
        PolicySeams {
            proxies: Arc::new(Denies),
            ..seams(&hub)
        },
    );
    let port = adapter_execution(context(
        &hub,
        &Arc::default(),
        &Arc::default(),
        passes.hook,
    )?);

    let glob = run(
        &port,
        &Delivery::claude("pre-tool-use", EpochScope::Local, tool("Glob", &hub)).header(SESSION),
    )?
    .map_err(|error| anyhow!("the Glob delivery failed: {error:?}"))?;
    assert!(glob.evaluated, "the pass evaluated the Glob call");
    let output = glob
        .response
        .get("hookSpecificOutput")
        .context("the proxy denial carries Claude's hook output")?;
    assert_eq!(output["permissionDecision"], json!("deny"));
    assert!(
        output["permissionDecisionReason"]
            .as_str()
            .is_some_and(|reason| reason.contains(DENIAL)),
        "the deny names the proxy's reason: {output}"
    );

    assert_eq!(
        audit_rows(&hub)?,
        vec![AuditRow {
            rule_id: PROXY_STAGE.to_owned(),
            step: "-".to_owned(),
            tool_name: "Glob".to_owned(),
            condition: "-".to_owned(),
            reason: DENIAL.to_owned(),
        }],
        "one row for the proxy block, named for the proxy stage"
    );
    Ok(())
}

/// Control: a proxy hook that leaves the call unchanged lets it through, and no block row is
/// written under the proxy stage's name or any other.
#[test]
fn proxy_hook_pass_through_writes_no_audit_row() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    seed_rule(
        &hub,
        RULE,
        10,
        json!({"event": "before_tool", "effects": [{"type": "proxy_hook", "handler": GATE}]}),
    )?;
    let proxy = Arc::new(PassesThrough::default());
    let passes = rule_pass(
        Arc::clone(&hub.pool),
        uuid(HUB)?,
        PolicySeams {
            proxies: Arc::clone(&proxy) as Arc<dyn ProxyHooks>,
            ..seams(&hub)
        },
    );
    let port = adapter_execution(context(
        &hub,
        &Arc::default(),
        &Arc::default(),
        passes.hook,
    )?);

    let glob = run(
        &port,
        &Delivery::claude("pre-tool-use", EpochScope::Local, tool("Glob", &hub)).header(SESSION),
    )?
    .map_err(|error| anyhow!("the Glob delivery failed: {error:?}"))?;
    assert!(glob.evaluated, "the pass evaluated the Glob call");
    assert_eq!(
        proxy.runs.load(Ordering::SeqCst),
        1,
        "the deferred proxy hook ran"
    );
    assert!(
        glob.response.get("hookSpecificOutput").is_none(),
        "the unchanged call is allowed: {:?}",
        glob.response
    );
    assert_eq!(
        audit_rows(&hub)?,
        Vec::new(),
        "an allowed call writes no block row"
    );
    Ok(())
}

/// Proxy hooks that leave every call unchanged, counting their runs.
#[derive(Default)]
struct PassesThrough {
    runs: AtomicUsize,
}

impl ProxyHooks for PassesThrough {
    fn run<'a>(
        &'a self,
        _hooks: &'a [DeferredProxyHook],
        _data: &'a Map<String, Value>,
        _context: ProxyContext<'a>,
    ) -> BoxFut<'a, Result<ProxyResult, DriverError>> {
        Box::pin(async move {
            self.runs.fetch_add(1, Ordering::SeqCst);
            Ok(ProxyResult::Unchanged)
        })
    }
}

/// Proxy hooks that deny every call they run on.
struct Denies;

impl ProxyHooks for Denies {
    fn run<'a>(
        &'a self,
        _hooks: &'a [DeferredProxyHook],
        _data: &'a Map<String, Value>,
        _context: ProxyContext<'a>,
    ) -> BoxFut<'a, Result<ProxyResult, DriverError>> {
        Box::pin(async {
            Ok(ProxyResult::Block(Box::new(HookResponse {
                decision: HookDecision::Block,
                reason: Some(DENIAL.to_owned()),
                ..HookResponse::default()
            })))
        })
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

/// The session's block rows, oldest first.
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
