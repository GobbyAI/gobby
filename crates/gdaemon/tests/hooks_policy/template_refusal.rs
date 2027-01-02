//! A rule template the sandbox refuses fails the whole pass, as Python's `_render_template`
//! re-raises `SecurityError` (workflows/engine/templating.py:318); any other template failure
//! leaves the source text (:323-325). A tool decision is then blocked and the tool never runs
//! (mcp_proxy/services/result_handling.py:174-197, hooks/rule_evaluator.py:192-201); a prompt
//! and a turn end continue without anything the pass produced (rule_evaluator.py:202-203).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use axum::http::Request;
use gobby_core::admission::{Admission, Caller};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer};
use gobby_daemon::front_door::hook_runtime::policy::{adapter_execution, rule_pass};
use gobby_daemon::front_door::internal_call::VerifiedCredential;
use gobby_daemon::mcp::cancel::{CallEntry, EntryCall, Registry};
use gobby_daemon::mcp::dispatch::CanonicalCall;
use gobby_daemon::mcp::intercept::NativeTools;
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use serde_json::{Map, Value, json};

use super::{
    GATEWAY_TOOL, MCP_SERVER, RewriteProbe, block_rows, context, run, seams, seed_rule, tool,
};
use crate::hook_execution::{Delivery, EXTERNAL, HUB, Hub, PROJECT, SESSION, uuid};

/// Uses the value of a private attribute, which the sandbox refuses.
const UNSAFE: &str = "{{ event.data['tool_name'].__class__.__mro__ }}";
/// The same without an event field, for events that carry no tool.
const UNSAFE_LITERAL: &str = "{{ ''.__class__.__mro__ }}";
/// Python's text for both.
const REFUSED: &str = "access to attribute '__class__' of 'str' object is unsafe.";
/// Fails as an ordinary template error.
const ORDINARY: &str = "{{ absent.name }}";
const EARLIER: &str = "context of an earlier synthetic rule";

/// A tool that counts its runs and returns its arguments.
struct CountingTool(Arc<AtomicUsize>);

impl ToolFamily for CountingTool {
    fn server(&self) -> ToolServer {
        let runs = Arc::clone(&self.0);
        ToolServer::new(
            MCP_SERVER,
            "Synthetic counting test",
            vec![ToolDefinition::from_input_schema(
                GATEWAY_TOOL,
                "Return the arguments",
                json!({"type": "object", "properties": {"label": {"type": "string"}}}),
                move |_: ToolContext, arguments: Value| {
                    runs.fetch_add(1, Ordering::SeqCst);
                    async move { Ok(json!({"arguments": arguments})) }
                },
            )],
        )
    }
}

/// A call's answer, how often the tool ran, and the block audit rows.
type Called = (Value, usize, Vec<(String, String)>);

/// One gateway call whose rule rewrites `label` to `template`.
fn gateway_call(template: &str) -> Result<Called> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    seed_rule(
        &hub,
        "fixture-gateway-template",
        10,
        json!({"event": "before_tool", "effects": [{
            "type": "rewrite_input",
            "input_updates": {"arguments": {"label": template}},
        }]}),
    )?;
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let probe = Arc::new(RewriteProbe {
        pool: Arc::clone(&hub.pool),
        completion: Mutex::new(None),
    });
    let runs = Arc::new(AtomicUsize::new(0));
    let table = BackendTable::new(
        [(ToolKey::new(MCP_SERVER, GATEWAY_TOOL), Backend::Native)],
        Some(passes.gateway),
    )?;
    let registry = ToolRegistry::new(vec![Box::new(CountingTool(Arc::clone(&runs)))])?;
    let native = NativeTools::new(registry, table, probe.clone()).with_post_dispatch(probe.clone());
    let entry = CallEntry::new(Arc::new(native), Arc::new(Registry::new()), probe);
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
    let answer = runtime
        .block_on(entry.call(EntryCall {
            inbound: &inbound,
            scope: None,
            call_id: None,
            session_ref: SESSION,
            project: Some(PROJECT),
            call: CanonicalCall {
                server: MCP_SERVER.into(),
                tool: GATEWAY_TOOL.into(),
                arguments: Map::from_iter([("label".into(), json!("before"))]),
            },
        }))
        .context("resolve the admitted fixture caller")?;
    Ok((answer, runs.load(Ordering::SeqCst), block_rows(&hub)?))
}

#[test]
fn a_refused_rewrite_template_denies_the_gateway_call_before_the_tool_runs() -> Result<()> {
    let (answer, runs, audited) = gateway_call(UNSAFE)?;
    assert_eq!(runs, 0, "the tool ran: {answer}");
    assert_eq!(
        answer,
        json!({
            "success": false,
            "error": format!("Workflow evaluation failed: {REFUSED}"),
            "error_code": "TOOL_BLOCKED",
            "server_name": MCP_SERVER,
            "tool_name": GATEWAY_TOOL,
        }),
    );
    assert_eq!(
        audited,
        [("proxy-evaluation-failure".to_owned(), "block".to_owned())],
    );
    Ok(())
}

#[test]
fn an_ordinary_rewrite_template_failure_keeps_the_source_text() -> Result<()> {
    let (answer, runs, audited) = gateway_call(ORDINARY)?;
    assert_eq!(answer, json!({"arguments": {"label": ORDINARY}}));
    assert_eq!(runs, 1);
    assert_eq!(audited, []);
    Ok(())
}

/// Each effect that renders a template, selected by the call's `pattern`.
#[test]
fn a_refused_template_blocks_the_hooks_tool_in_every_effect() -> Result<()> {
    let effects = [
        json!({"type": "rewrite_input", "input_updates": {"file_path": UNSAFE}}),
        json!({"type": "inject_context", "template": UNSAFE}),
        json!({"type": "set_variable", "variable": "fixture_refused", "value": UNSAFE}),
        json!({"type": "mcp_call", "server": MCP_SERVER, "tool": GATEWAY_TOOL,
            "arguments": {"label": UNSAFE}}),
        json!({"type": "observe", "category": "fixture", "message": UNSAFE}),
        json!({"type": "set_display_content", "template": UNSAFE}),
        json!({"type": "block", "reason": UNSAFE}),
    ];
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    for effect in &effects {
        let kind = effect["type"].as_str().context("an effect type")?;
        seed_rule(
            &hub,
            &format!("fixture-refused-{kind}"),
            10,
            json!({
                "event": "before_tool",
                "when": format!("tool_input.get('pattern') == '{kind}'"),
                "effects": [effect],
            }),
        )?;
    }
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let port = adapter_execution(context(
        &hub,
        &Arc::default(),
        &Arc::default(),
        passes.hook,
    )?);

    let mut wrong = Vec::new();
    for effect in &effects {
        let kind = effect["type"].as_str().context("an effect type")?;
        let mut call = tool("Glob", &hub);
        call["tool_input"]["pattern"] = json!(kind);
        let delivery = Delivery::claude("pre-tool-use", EpochScope::Local, call).header(SESSION);
        let response = Value::Object(
            run(&port, &delivery)?
                .map_err(|error| anyhow::anyhow!("the {kind} delivery failed: {error:?}"))?
                .response,
        );
        let output = &response["hookSpecificOutput"];
        let expected = format!(
            "Workflow evaluation failed; blocking tool call for safety: SecurityError: {REFUSED}"
        );
        if output["permissionDecision"] != "deny"
            || !output["permissionDecisionReason"]
                .as_str()
                .is_some_and(|reason| reason.contains(&expected))
        {
            wrong.push((kind, response));
        }
    }
    assert!(wrong.is_empty(), "these effects did not block: {wrong:#?}");
    assert_eq!(
        block_rows(&hub)?,
        vec![("hook-before-tool-safety".to_owned(), "block".to_owned()); effects.len()],
    );
    Ok(())
}

#[test]
fn a_refused_template_lets_a_prompt_and_a_turn_end_continue_without_the_pass() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    for (name, priority, body) in [
        (
            "fixture-earlier-context",
            10,
            json!({"event": "before_agent", "effects": [
                {"type": "inject_context", "template": EARLIER},
            ]}),
        ),
        (
            "fixture-refused-context",
            20,
            json!({"event": "before_agent", "effects": [
                {"type": "inject_context", "template": UNSAFE_LITERAL},
            ]}),
        ),
        (
            "fixture-refused-stop",
            10,
            json!({"event": "stop", "effects": [{"type": "block", "reason": UNSAFE_LITERAL}]}),
        ),
    ] {
        seed_rule(&hub, name, priority, body)?;
    }
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let port = adapter_execution(context(
        &hub,
        &Arc::default(),
        &Arc::default(),
        passes.hook,
    )?);

    for (hook_type, event, extra) in [
        (
            "user-prompt-submit",
            "UserPromptSubmit",
            json!({"prompt": "hello"}),
        ),
        ("stop", "Stop", json!({"stop_hook_active": false})),
    ] {
        let mut input = json!({
            "session_id": EXTERNAL,
            "cwd": hub.project_dir,
            "machine_id": HUB,
            "hook_event_name": event,
        });
        for (key, value) in extra.as_object().context("the event's fields")? {
            input[key] = value.clone();
        }
        let delivery = Delivery::claude(hook_type, EpochScope::Local, input).header(SESSION);
        let response = Value::Object(
            run(&port, &delivery)?
                .map_err(|error| anyhow::anyhow!("the {hook_type} delivery failed: {error:?}"))?
                .response,
        );
        assert_ne!(response["decision"], "block", "{hook_type}: {response}");
        let text = response.to_string();
        for absent in [EARLIER, "__class__"] {
            assert!(!text.contains(absent), "{hook_type}: {response}");
        }
    }
    assert_eq!(block_rows(&hub)?, []);
    Ok(())
}
