//! Which provider calls mark a gateway call as already checked, and what a provider after-tool
//! gets back from its own before-tool (`_sync_tool_context`, src/gobby/workflows/tool_context.py).

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_daemon::front_door::hook_runtime::policy::{RulePasses, rule_pass};
use gobby_daemon::mcp::dispatch::{CallContext, CanonicalCall};
use gobby_workflows::engine::driver::{AdmissionRelease, DriverInput, PassProject, RuleDriver};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use serde_json::{Map, Value, json};

use super::{GATEWAY_TOOL, MCP_SERVER, seams, seed_rule};
use crate::hook_execution::{EXTERNAL, HUB, Hub, PROJECT, SESSION, uuid};

const WRAPPER: &str = "mcp__gobby__call_tool";
const OTHER_SESSION: &str = "22222222-3333-4444-8555-6666666666f2";
const MARKED: &str = "fixture_pending_marked";
const AGENT: &str = "fixture_pending_agent";

/// The pass holds no admission slot.
struct Unheld;

impl AdmissionRelease for Unheld {
    fn release(&mut self) {}
}

/// A provider event as the hook door hands it to the rule pass.
pub(super) fn provider_event(
    source: SessionSource,
    event_type: HookEventType,
    data: Value,
) -> HookEvent {
    HookEvent {
        event_type,
        session_id: EXTERNAL.to_owned(),
        source,
        timestamp: time::OffsetDateTime::now_utc(),
        data: data.as_object().cloned().unwrap_or_default(),
        machine_id: Some(HUB.to_owned()),
        cwd: None,
        user_id: None,
        project_id: Some(PROJECT.to_owned()),
        task_id: None,
        workflow_id: None,
        metadata: Map::new(),
        lifecycle: Default::default(),
    }
}

/// Runs `event` through the pass the hook door uses and returns it as the handlers get it.
pub(super) fn evaluate(
    driver: &dyn RuleDriver,
    session: &str,
    mut event: HookEvent,
) -> Result<HookEvent> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime
        .block_on(driver.evaluate(DriverInput {
            event: &mut event,
            supports_model_context: false,
            session_id: Some(uuid(session)?),
            session_binding: None,
            project: PassProject::Project(uuid(PROJECT)?),
            checkout_origin: EpochScope::Local,
            tool_classes: &ToolClassPolicy::default(),
            deadline: Instant::now() + Duration::from_secs(30),
            admission: &mut Unheld,
            ownership: None,
            session_queries: None,
            task_queries: None,
        }))
        .map_err(|error| anyhow!("the fixture pass failed: {error:?}"))?;
    Ok(event)
}

struct Fixture {
    hub: Hub,
    passes: RulePasses,
    source: SessionSource,
}

impl Fixture {
    /// Rules record what the gateway's pass sees. A call with the id `denied` is refused and one
    /// with the id `rewritten` is allowed with other arguments.
    fn new(source: SessionSource) -> Result<Self> {
        let hub = Hub::new(Some(HUB))?;
        for (session, external) in [(SESSION, EXTERNAL), (OTHER_SESSION, "fixture-other")] {
            hub.session(session, external, HUB, source.as_str(), PROJECT)?;
            connect_readwrite_without_grant(hub.database.url())?.execute(
                "INSERT INTO session_variables (session_id, variables)
                 VALUES ($1::text::uuid, '{}'::jsonb)",
                &[&session],
            )?;
        }
        for (name, body) in [
            (
                "fixture-pending-marked",
                json!({"event": "before_tool",
                    "when": "event.metadata.get('_mcp_proxy_direct_before_tool') and event.metadata.get('_mcp_proxy_duplicate_before_tool') == True",
                    "effects": [{"type": "set_variable", "variable": MARKED, "value": true}]}),
            ),
            (
                "fixture-pending-agent",
                json!({"event": "before_tool",
                    "when": "event.metadata.get('_mcp_proxy_direct_before_tool') and event.data.get('agent_id')",
                    "effects": [{"type": "set_variable", "variable": AGENT, "value": true}]}),
            ),
            (
                "fixture-pending-denied",
                json!({"event": "before_tool",
                    "when": "event.data.get('tool_use_id') == 'denied'",
                    "effects": [{"type": "block", "reason": "fixture denial"}]}),
            ),
            (
                "fixture-pending-rewritten",
                json!({"event": "before_tool",
                    "when": "event.data.get('tool_use_id') == 'rewritten'",
                    "effects": [{"type": "rewrite_input",
                        "input_updates": {"arguments": {"label": "other"}}}]}),
            ),
        ] {
            seed_rule(&hub, name, 10, body)?;
        }
        let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
        Ok(Self {
            hub,
            passes,
            source,
        })
    }

    fn event(&self, event_type: HookEventType, data: Value) -> HookEvent {
        provider_event(self.source, event_type, data)
    }

    fn evaluate(&self, event: HookEvent) -> Result<HookEvent> {
        evaluate(&*self.passes.hook.driver, SESSION, event)
    }

    fn before(&self, data: Value) -> Result<()> {
        self.evaluate(self.event(HookEventType::BeforeTool, data))?;
        Ok(())
    }

    fn after(&self, data: Value) -> Result<HookEvent> {
        self.evaluate(self.event(HookEventType::AfterTool, data))
    }

    /// Whether `session`'s gateway call with `label` counts as already checked, and whether it
    /// inherited an agent id.
    fn gateway_in(&self, session: &str, label: &str) -> Result<(bool, bool)> {
        let mut admin = connect_readwrite_without_grant(self.hub.database.url())?;
        admin.execute(
            "UPDATE session_variables SET variables = variables - $2::text - $3::text
             WHERE session_id = $1::text::uuid",
            &[&session, &MARKED, &AGENT],
        )?;
        let call = CanonicalCall {
            server: MCP_SERVER.into(),
            tool: GATEWAY_TOOL.into(),
            arguments: Map::from_iter([("label".into(), json!(label))]),
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime
            .block_on(
                self.passes
                    .gateway
                    .before(&CallContext::new(session, Some(PROJECT.to_owned())), &call),
            )
            .map_err(|error| anyhow!("the gateway pass failed: {error:?}"))?;
        let row = admin
            .query_opt(
                "SELECT variables ? $2::text, variables ? $3::text
                 FROM session_variables WHERE session_id = $1::text::uuid",
                &[&session, &MARKED, &AGENT],
            )?
            .context("the session keeps its variables")?;
        Ok((row.try_get(0)?, row.try_get(1)?))
    }

    fn marked(&self, label: &str) -> Result<bool> {
        Ok(self.gateway_in(SESSION, label)?.0)
    }
}

/// The provider's own hook payload for the gateway call with `label`.
fn wrapped(id: &str, label: &str) -> Value {
    json!({"tool_name": WRAPPER, "tool_use_id": id, "tool_input": arguments(label)})
}

fn arguments(label: &str) -> Value {
    json!({
        "server_name": MCP_SERVER, "tool_name": GATEWAY_TOOL, "arguments": {"label": label},
    })
}

fn rehydrated(event: &HookEvent) -> bool {
    event.metadata.get("_tool_context_rehydrated") == Some(&json!(true))
}

#[test]
fn only_a_call_the_hook_allowed_unchanged_marks_the_gateway_call() -> Result<()> {
    let fixture = Fixture::new(SessionSource::Claude)?;
    fixture.before(wrapped("denied", "a"))?;
    assert!(!fixture.marked("a")?, "a denied call was not checked");
    fixture.before(wrapped("rewritten", "a"))?;
    assert!(
        !fixture.marked("a")?,
        "the hook did not allow the original arguments"
    );
    fixture.before(wrapped("allowed", "a"))?;
    assert!(fixture.marked("a")?, "the same call allowed afterwards");
    Ok(())
}

#[test]
fn equal_allowed_calls_mark_the_gateway_call_and_share_an_agent_only_when_all_agree() -> Result<()>
{
    for (agents, inherited) in [
        ([Some("agent-a"), Some("agent-a")], true),
        ([Some("agent-a"), Some("agent-b")], false),
        ([Some("agent-a"), None], false),
        ([None, Some("agent-a")], false),
    ] {
        let fixture = Fixture::new(SessionSource::Claude)?;
        for (id, agent) in ["first", "second"].into_iter().zip(agents) {
            let mut data = wrapped(id, "a");
            if let Some(agent) = agent {
                data["agent_id"] = json!(agent);
            }
            fixture.before(data)?;
        }
        assert_eq!(
            fixture.gateway_in(SESSION, "a")?,
            (true, inherited),
            "{agents:?}"
        );
    }
    Ok(())
}

#[test]
fn a_call_already_marked_as_a_duplicate_is_not_remembered() -> Result<()> {
    let fixture = Fixture::new(SessionSource::Claude)?;
    let mut event = fixture.event(HookEventType::BeforeTool, wrapped("first", "a"));
    event
        .metadata
        .insert("_mcp_proxy_duplicate_before_tool".into(), json!(true));
    fixture.evaluate(event)?;
    assert!(!fixture.marked("a")?);
    Ok(())
}

#[test]
fn only_the_agent_clis_calls_are_remembered() -> Result<()> {
    let fixture = Fixture::new(SessionSource::Pipeline)?;
    fixture.before(wrapped("first", "a"))?;
    assert!(!fixture.marked("a")?);
    Ok(())
}

#[test]
fn an_after_tool_takes_its_own_call_back_by_id() -> Result<()> {
    let fixture = Fixture::new(SessionSource::Claude)?;
    fixture.before(wrapped("rewritten", "a"))?;
    fixture.before(wrapped("plain", "b"))?;
    for (id, label) in [("rewritten", "a"), ("plain", "b")] {
        let after = fixture.after(json!({"tool_name": WRAPPER, "tool_use_id": id}))?;
        assert_eq!(
            after.data.get("tool_input"),
            Some(&arguments(label)),
            "{id}"
        );
        assert!(rehydrated(&after), "{id}");
        assert_eq!(
            after.metadata.get("_tool_context_rehydrated_source"),
            Some(&json!("claude"))
        );
        assert_eq!(after.metadata.get("_codex_tool_context_rehydrated"), None);
    }
    assert!(!fixture.marked("b")?, "the completed call is gone");
    Ok(())
}

#[test]
fn an_after_tool_without_its_own_call_takes_the_newest_of_its_tool_then_the_newest() -> Result<()> {
    let fixture = Fixture::new(SessionSource::Claude)?;
    for (id, tool, pattern) in [
        ("one", "Grep", "first"),
        ("two", "Grep", "second"),
        ("three", "Glob", "third"),
    ] {
        fixture.before(json!({
            "tool_name": tool, "tool_use_id": id, "tool_input": {"pattern": pattern},
        }))?;
    }
    for expected in ["second", "first", "third"] {
        let after = fixture.after(json!({"tool_name": "Grep", "tool_use_id": "unknown"}))?;
        assert_eq!(
            after.data.get("tool_input"),
            Some(&json!({"pattern": expected}))
        );
        assert_eq!(after.data.get("tool_name"), Some(&json!("Grep")));
    }
    let after = fixture.after(json!({"tool_name": "Grep", "tool_use_id": "unknown"}))?;
    assert!(!rehydrated(&after), "nothing is pending any more");

    fixture.before(json!({
        "tool_name": "Glob", "tool_use_id": "four", "tool_input": {"pattern": "fourth"},
    }))?;
    let after = fixture.after(json!({}))?;
    assert_eq!(after.data.get("tool_name"), Some(&json!("Glob")));
    assert_eq!(after.data.get("tool_use_id"), Some(&json!("four")));
    Ok(())
}

#[test]
fn a_denied_call_fills_no_after_tool() -> Result<()> {
    let fixture = Fixture::new(SessionSource::Claude)?;
    fixture.before(wrapped("denied", "a"))?;
    let after = fixture.after(json!({"tool_name": WRAPPER, "tool_use_id": "unknown"}))?;
    assert!(!rehydrated(&after));
    assert_eq!(after.data.get("tool_input"), None);
    Ok(())
}

#[test]
fn only_empty_fields_are_filled_and_only_when_the_after_tool_lacks_something() -> Result<()> {
    let fixture = Fixture::new(SessionSource::Codex)?;
    let before = json!({
        "tool_name": "mcp__fixture__read", "tool_use_id": "one", "tool_input": {"path": "before"},
        "mcp_server": "fixture", "mcp_tool": "read",
    });
    fixture.before(before.clone())?;
    let after = fixture.after(json!({
        "tool_name": "mcp__fixture__read", "tool_use_id": "one", "tool_input": {"path": "after"},
        "mcp_server": "",
    }))?;
    assert_eq!(
        after.data.get("tool_input"),
        Some(&json!({"path": "after"}))
    );
    assert_eq!(after.data.get("mcp_server"), Some(&json!("fixture")));
    assert_eq!(after.data.get("mcp_tool"), Some(&json!("read")));
    assert!(rehydrated(&after));
    assert_eq!(
        after.metadata.get("_codex_tool_context_rehydrated"),
        Some(&json!(true))
    );

    fixture.before(before.clone())?;
    let after = fixture.after(before)?;
    assert!(!rehydrated(&after), "a complete event is left as it is");
    Ok(())
}

#[test]
fn a_completed_call_no_longer_marks_while_an_equal_rewritten_one_is_open() -> Result<()> {
    let fixture = Fixture::new(SessionSource::Claude)?;
    fixture.before(wrapped("plain", "a"))?;
    fixture.before(wrapped("rewritten", "a"))?;
    assert!(fixture.marked("a")?);
    fixture.after(wrapped("plain", "a"))?;
    assert!(!fixture.marked("a")?);
    Ok(())
}

#[test]
fn a_stop_clears_its_own_session_even_without_a_matching_session_row() -> Result<()> {
    let fixture = Fixture::new(SessionSource::Claude)?;
    fixture.before(wrapped("first", "a"))?;
    evaluate(
        &*fixture.passes.hook.driver,
        OTHER_SESSION,
        fixture.event(HookEventType::BeforeTool, wrapped("other", "a")),
    )?;
    let source = |source: &str| -> Result<()> {
        connect_readwrite_without_grant(fixture.hub.database.url())?.execute(
            "UPDATE sessions SET source = $2 WHERE id = $1::text::uuid",
            &[&SESSION, &source],
        )?;
        Ok(())
    };
    source("codex")?;
    // This fixture admits no session binding, so the pass refuses to merge the Stop's task
    // claims, as the door's pass does for such a row. The contexts are cleared all the same.
    let refused = fixture.evaluate(fixture.event(HookEventType::Stop, json!({})));
    assert_eq!(
        refused.err().map(|error| error.to_string()).as_deref(),
        Some("the fixture pass failed: SessionBindingRefused")
    );
    source("claude")?;
    assert!(!fixture.marked("a")?, "the turn that ended is cleared");
    assert!(
        fixture.gateway_in(OTHER_SESSION, "a")?.0,
        "another session's call stays"
    );
    Ok(())
}
