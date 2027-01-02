//! The composed gateway's typed boundary: a caller identity that is not a UUID is refused before
//! any read, a failed rule pass denies the call with one audit row, and a rewrite whose arguments
//! are not an object is refused (result_handling.py:174-201, :218-229).

use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, ensure};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_runtime::policy::{PolicySeams, adapter_execution, rule_pass};
use gobby_daemon::mcp::dispatch::{CallContext, CanonicalCall, PolicyError, PolicyOutcome};
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::engine::lifecycle::{ProxyContext, ProxyHooks, ProxyResult};
use gobby_workflows::engine::pass::DeferredProxyHook;
use serde_json::{Map, Value, json};

use super::{GATE, GATEWAY_TOOL, MCP_SERVER, context, seams, seed_rule, tool};
use crate::hook_execution::{Delivery, EXTERNAL, HUB, Hub, NODE_PROJECT, PROJECT, SESSION, uuid};

const FAILURE_RULE: &str = "proxy-evaluation-failure";
const FAILURE: &str = "Workflow evaluation failed: SeamUnavailable";
const FAILING_PROXY_RULE: &str = "fixture-failing-proxy";
const REWRITE_RULE: &str = "fixture-gateway-rewrite";
/// How long a refused pass may take before the test calls it queued.
const HELD: Duration = Duration::from_millis(300);
/// The bound on a slot or a pass that is free to run.
const WAIT: Duration = Duration::from_secs(10);

/// Proxy hooks whose seam fails, so the rule pass that runs them fails after admission.
struct FailingProxies;

impl ProxyHooks for FailingProxies {
    fn run<'a>(
        &'a self,
        _hooks: &'a [DeferredProxyHook],
        _data: &'a Map<String, Value>,
        _context: ProxyContext<'a>,
    ) -> BoxFut<'a, Result<ProxyResult, DriverError>> {
        Box::pin(async { Err(DriverError::SeamUnavailable) })
    }
}

/// A malformed caller session or project id is refused before the pass takes a slot, so it is
/// refused at once even while the session's queue is held, and writes nothing. A pass whose
/// deadline has already passed never takes a slot: it answers unavailable and audits nothing.
#[test]
fn gateway_refuses_malformed_identity_and_an_expired_pass() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let call = call();

    let held = runtime
        .block_on(
            passes
                .admission
                .acquire(SESSION, WAIT, tokio::time::Instant::now() + WAIT),
        )
        .ok_or_else(|| anyhow!("the hook takes its session's free slot"))?;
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
        caller
            .policy_not_after
            .set(tokio::time::Instant::now() + WAIT)
            .map_err(|_| anyhow!("the policy deadline is unset"))?;
        let decided = runtime.block_on(async {
            tokio::time::timeout(HELD, passes.gateway.before(&caller, &call)).await
        });
        assert!(
            matches!(decided, Ok(Err(PolicyError::Refused))),
            "a malformed caller {case} id is refused without waiting in the queue: {decided:?}"
        );
    }
    drop(held);

    let caller = CallContext::new(SESSION, Some(PROJECT.to_owned()));
    caller
        .policy_not_after
        .set(tokio::time::Instant::now())
        .map_err(|_| anyhow!("the policy deadline is unset"))?;
    let decided = runtime.block_on(passes.gateway.before(&caller, &call));
    assert!(
        matches!(decided, Err(PolicyError::Unavailable)),
        "a pass past its deadline takes no slot and answers unavailable: {decided:?}"
    );
    assert_eq!(
        audit_rows(&hub)?,
        Vec::<AuditRow>::new(),
        "a refusal or an expired pass audits nothing"
    );
    Ok(())
}

#[test]
fn gateway_task_reads_do_not_require_checkout_ownership() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    seed_ownership_rule(
        &hub,
        "fixture-staged-ownership",
        "foreign_staged_commit_conflict",
    )?;
    seed_ownership_rule(
        &hub,
        "fixture-dirty-ownership",
        "foreign_dirty_edit_conflict",
    )?;
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    for brief in [true, false] {
        let call = CanonicalCall {
            server: "gobby-tasks".to_owned(),
            tool: "get_task".to_owned(),
            arguments: Map::from_iter([
                ("task_id".to_owned(), json!("#1")),
                ("brief".to_owned(), json!(brief)),
            ]),
        };
        let caller = CallContext::new(SESSION, Some(PROJECT.to_owned()));
        let outcome = runtime.block_on(passes.gateway.before(&caller, &call));
        assert!(
            matches!(outcome, Ok(PolicyOutcome::Allow)),
            "get_task with brief={brief} should pass the ownership rules: {outcome:?}"
        );
    }
    Ok(())
}

#[test]
fn hook_commit_requires_staged_ownership_evidence() -> Result<()> {
    assert_missing_ownership_blocks(
        "Bash",
        json!({"command": "git commit -m fixture"}),
        "fixture-staged-ownership",
        "foreign_staged_commit_conflict",
    )
}

#[test]
fn hook_named_edit_requires_dirty_ownership_evidence() -> Result<()> {
    assert_missing_ownership_blocks(
        "Write",
        json!({"file_path": "tracked.txt", "content": "replacement"}),
        "fixture-dirty-ownership",
        "foreign_dirty_edit_conflict",
    )
}

fn seed_ownership_rule(hub: &Hub, name: &str, fact: &str) -> Result<()> {
    seed_rule(
        hub,
        name,
        10,
        json!({"event": "before_tool", "when": fact,
            "effects": [{"type": "block", "reason": format!("{{{{ {fact} }}}}")}]}),
    )
}

fn assert_missing_ownership_blocks(name: &str, input: Value, rule: &str, fact: &str) -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "DELETE FROM project_checkouts WHERE machine_id = $1::text::uuid AND project_id = $2::text::uuid",
        &[&HUB, &PROJECT],
    )?;
    seed_ownership_rule(&hub, rule, fact)?;
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let port = adapter_execution(context(
        &hub,
        &Arc::default(),
        &Arc::default(),
        passes.hook,
    )?);
    let mut payload = tool(name, &hub);
    payload["tool_input"] = input;
    let delivery = Delivery::claude("pre-tool-use", EpochScope::Local, payload).header(SESSION);
    let outcome = super::run(&port, &delivery)?
        .map_err(|error| anyhow!("the ownership policy was unavailable: {error:?}"))?;
    let output = &outcome.response["hookSpecificOutput"];
    assert_eq!(output["permissionDecision"], "deny", "{output}");
    let reason = output["permissionDecisionReason"]
        .as_str()
        .unwrap_or_default();
    assert!(reason.contains(&format!("[{rule}]")), "{output}");
    Ok(())
}

/// A rule pass that fails after the pass took its slot denies the call with one audit row under
/// the caller's session.
#[test]
fn gateway_denies_a_failed_pass_with_one_audit_row() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    seed_rule(
        &hub,
        FAILING_PROXY_RULE,
        10,
        json!({"event": "before_tool", "effects": [{"type": "proxy_hook", "handler": GATE}]}),
    )?;
    let passes = rule_pass(
        Arc::clone(&hub.pool),
        uuid(HUB)?,
        PolicySeams {
            proxies: Arc::new(FailingProxies),
            ..seams(&hub)
        },
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let call = call();

    let caller = CallContext::new(SESSION, Some(PROJECT.to_owned()));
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

/// A rule that replaces the call's arguments with a number leaves the gateway nothing it can
/// forward, so the call is refused. Only a permission response can: its updates stay flat, while
/// those of `rewrite_input` land inside `arguments`.
#[test]
fn gateway_refuses_a_non_object_rewrite() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    seed_rule(
        &hub,
        REWRITE_RULE,
        10,
        json!({"event": "before_tool", "effects": [
            {"type": "set_permission_response", "input_updates": {"arguments": 7}},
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

/// An agent that calls a tool of another project stays under the blocks of the global rules, of
/// that project's rules and of its own agent definition.
#[test]
fn gateway_blocks_an_agents_call_into_another_project() -> Result<()> {
    const AGENT_BLOCKED: &str = "fixture-agent-blocked-tool";
    const GLOBAL_RULE: &str = "fixture-global-block";
    const GLOBAL_BLOCKED: &str = "fixture-globally-blocked-tool";
    const TARGET_RULE: &str = "fixture-target-block";
    const TARGET_BLOCKED: &str = "fixture-target-blocked-tool";
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", NODE_PROJECT)?;
    for (rule, tool) in [(GLOBAL_RULE, GLOBAL_BLOCKED), (TARGET_RULE, TARGET_BLOCKED)] {
        seed_rule(
            &hub,
            rule,
            10,
            json!({"event": "before_tool", "effects": [{
                "type": "block",
                "mcp_tools": [format!("{MCP_SERVER}:{tool}")],
                "reason": "a synthetic block",
            }]}),
        )?;
    }
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "UPDATE rule_definitions SET project_id = NULL WHERE name = $1",
        &[&GLOBAL_RULE],
    )?;
    seed_seat(
        &hub,
        &json!([]),
        &json!([format!("{MCP_SERVER}:{AGENT_BLOCKED}")]),
    )?;
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let decide = |tool: &str| {
        let caller = CallContext::new(SESSION, Some(PROJECT.to_owned()));
        let call = CanonicalCall {
            tool: tool.to_owned(),
            ..call()
        };
        runtime.block_on(passes.gateway.before(&caller, &call))
    };

    let free = decide(GATEWAY_TOOL);
    assert!(matches!(free, Ok(PolicyOutcome::Allow)), "{free:?}");
    for (tool, source) in [
        (GLOBAL_BLOCKED, GLOBAL_RULE),
        (TARGET_BLOCKED, TARGET_RULE),
        (AGENT_BLOCKED, "agent-enforcement:fixture-seat"),
    ] {
        let decided = decide(tool);
        let Ok(PolicyOutcome::Deny(payload)) = &decided else {
            return Err(anyhow!("{source} blocks {tool}: {decided:?}"));
        };
        assert_eq!(payload["error_code"], "TOOL_BLOCKED", "{payload}");
        let error = payload["error"].as_str().unwrap_or_default();
        assert!(error.contains(&format!("[{source}]")), "{payload}");
    }
    Ok(())
}

/// The discovery routes check no rules, in Python either. An agent's search or recommendation is
/// blocked at its PreToolUse hook, before any request, whatever `cwd` it names.
#[test]
fn hook_blocks_an_agents_tool_discovery_in_another_project() -> Result<()> {
    const SEARCH: &str = "mcp__gobby__search_tools";
    const RECOMMEND: &str = "mcp__gobby__recommend_tools";
    const OWN_RULE: &str = "fixture-own-project-block";
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", NODE_PROJECT)?;
    seed_rule(
        &hub,
        OWN_RULE,
        10,
        json!({"event": "before_tool", "effects": [{
            "type": "block", "tools": [SEARCH], "reason": "a synthetic block",
        }]}),
    )?;
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "UPDATE rule_definitions SET project_id = $1::text::uuid WHERE name = $2",
        &[&NODE_PROJECT, &OWN_RULE],
    )?;
    seed_seat(&hub, &json!([RECOMMEND]), &json!([]))?;
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let port = adapter_execution(context(
        &hub,
        &Arc::default(),
        &Arc::default(),
        passes.hook,
    )?);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    for (name, source) in [
        (SEARCH, Some(OWN_RULE)),
        (RECOMMEND, Some("agent-enforcement:fixture-seat")),
        ("mcp__gobby__list_tools", None),
    ] {
        let mut input = tool(name, &hub);
        input["tool_input"] = json!({"query": "inspect", "cwd": hub.project_dir});
        let delivery = Delivery::claude("pre-tool-use", EpochScope::Local, input).header(SESSION);
        let hooked = runtime
            .block_on(port.0.execute(delivery.admitted()))
            .map_err(|error| anyhow!("the {name} delivery failed: {error:?}"))?;
        let output = json!(hooked.response)["hookSpecificOutput"].clone();
        match source {
            Some(source) => {
                assert_eq!(output["permissionDecision"], "deny", "{name}: {output}");
                let reason = output["permissionDecisionReason"]
                    .as_str()
                    .unwrap_or_default();
                assert!(reason.contains(&format!("[{source}]")), "{name}: {output}");
            }
            None => assert_ne!(output["permissionDecision"], "deny", "{name}: {output}"),
        }
    }
    Ok(())
}

/// Puts the session on an agent definition that blocks these tools.
fn seed_seat(hub: &Hub, tools: &Value, mcp_tools: &Value) -> Result<()> {
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "INSERT INTO agent_definitions (id, project_id, name, definition_json, enabled)
         VALUES (gen_random_uuid(), NULL, 'fixture-seat', $1::text::jsonb, true)",
        &[
            &json!({"name": "fixture-seat", "prompts": {"agent": "fixture prompt"},
                    "blocked_tools": tools, "blocked_mcp_tools": mcp_tools,
                    "workflows": {"rule_selectors": {}}})
            .to_string(),
        ],
    )?;
    admin.execute(
        "INSERT INTO session_variables (session_id, variables)
         VALUES ($1::text::uuid, $2::text::jsonb)",
        &[
            &SESSION,
            &json!({"_agent_type": "fixture-seat", "_agent_blocked_tools": tools,
                    "_agent_blocked_mcp_tools": mcp_tools})
            .to_string(),
        ],
    )?;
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

#[test]
fn unchanged_gateway_allow_binds_the_verified_scope() -> Result<()> {
    use axum::http::Request;
    use gobby_core::admission::{Admission, Caller};
    use gobby_daemon::front_door::internal_call::VerifiedCredential;
    use gobby_daemon::mcp::authority::EffectAuthority;

    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let (mut inbound, ()) = Request::new(()).into_parts();
    inbound
        .extensions
        .insert(Admission::Admitted(Caller::Browser {
            user_id: "fixture-user".into(),
        }));
    inbound
        .extensions
        .insert(VerifiedCredential::BrowserCookie("fixture-cookie".into()));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let authority = runtime
        .block_on(EffectAuthority::from_verified(&inbound, &hub.pool))
        .map_err(|error| anyhow!("verify fixture authority: {error:?}"))?;
    let caller = CallContext::new(SESSION, None).with_authority(authority);
    let call = call();
    let result = runtime.block_on(passes.gateway.before(&caller, &call));
    assert!(matches!(result, Ok(PolicyOutcome::Allow)), "{result:?}");
    let scope = caller.authorized_scope.get();
    assert_eq!(
        scope.map(|scope| (
            scope.session_id(),
            scope.project_id(),
            scope.dispatch_project_id()
        )),
        Some((Some(SESSION), Some(PROJECT), Some(PROJECT))),
        "the allowed call carries the session and inferred project to dispatch",
    );
    assert_eq!(
        caller.native_rewrite_stamp(),
        Some(&call),
        "the decision is bound to the exact canonical call",
    );
    Ok(())
}

#[test]
fn gateway_uses_only_a_registered_local_overlay_as_working_directory() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let primary = tempfile::tempdir()?;
    let overlay = tempfile::tempdir()?;
    let init = Command::new("git")
        .args(["init", "--quiet"])
        .arg(overlay.path())
        .status()?;
    ensure!(
        init.success(),
        "git init of the fixture overlay failed: {init}"
    );
    let overlay_root = overlay.path().canonicalize()?;
    let primary = primary.path().to_str().expect("UTF-8 fixture checkout");
    let overlay = overlay_root.to_str().expect("UTF-8 fixture overlay");
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path)
         VALUES ($1::text::uuid, $2::text::uuid, $3)",
        &[&HUB, &PROJECT, &primary],
    )?;
    admin.execute(
        "UPDATE sessions SET workspace_path = $1 WHERE id = $2::text::uuid",
        &[&overlay, &SESSION],
    )?;
    seed_rule(
        &hub,
        "fixture-gateway-overlay-cwd",
        10,
        json!({"event": "before_tool", "effects": [
            {"type": "set_variable", "variable": "fixture_gateway_seen", "value": true},
            {"type": "set_variable", "variable": "fixture_gateway_cwd",
             "value": "{{ event.metadata.project_path }}"}
        ]}),
    )?;
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let call = call();
    let decided = || {
        runtime.block_on(
            passes
                .gateway
                .before(&CallContext::new(SESSION, Some(PROJECT.to_owned())), &call),
        )
    };
    let overlay_id = "cde047c5-470a-4501-bc32-ece24ad4205f";
    admin.execute(
        "INSERT INTO worktrees (id, machine_id, project_id, worktree_path)
         VALUES ($1::text::uuid, $2::text::uuid, $3::text::uuid, $4)",
        &[&overlay_id, &HUB, &PROJECT, &overlay],
    )?;
    assert!(matches!(decided(), Ok(PolicyOutcome::Allow)));
    assert_eq!(
        super::session_variables(&hub)?.get("fixture_gateway_cwd"),
        Some(&json!(overlay)),
        "the registered overlay supplies the gateway policy's path",
    );
    admin.execute(
        "DELETE FROM worktrees WHERE id = $1::text::uuid",
        &[&overlay_id],
    )?;
    admin.execute(
        "UPDATE session_variables SET variables = variables - 'fixture_gateway_seen'
         WHERE session_id = $1::text::uuid",
        &[&SESSION],
    )?;
    assert!(
        matches!(decided(), Err(PolicyError::Refused)),
        "the recorded workspace cannot become a working directory after its registration ends",
    );
    assert!(!super::session_variables(&hub)?.contains_key("fixture_gateway_seen"));
    Ok(())
}
