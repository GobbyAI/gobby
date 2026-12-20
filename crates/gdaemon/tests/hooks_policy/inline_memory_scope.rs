//! HOOK-3 #26979 row 10: a hook rule's inline memory write through the production rule pass
//! (`BoundCalls`, `call_for_hook_session`) is classified by the session's installed tool scope
//! and reaches the Native handler with exactly that classification. Only a Native-selected
//! write takes this path: a Proxy- or Compare-selected write keeps today's answer, and a
//! nested write from inside the handler is still refused. A write the pass queues for after it
//! (`metadata.mcp_calls`) is classified by the same scope.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow};
use gobby_core::admission::{DispatchAuthority, InProcessDispatch};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_runtime::policy::{PolicySeams, adapter_execution, rule_pass};
use gobby_daemon::mcp::dispatch::{
    CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch,
};
use gobby_daemon::mcp::in_process::{dispatch_memory_write, dispatch_tool_scope};
use gobby_daemon::mcp::intercept::NativeTools;
use gobby_daemon::mcp::registry_hook::NativeToolsSlot;
use gobby_daemon::mcp::resolve::AliasTable;
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_memory::MemoryFamily;
use gobby_workflows::definitions::ToolScope;
use serde_json::{Map, Value, json};

use super::tool_classes::NoCallers;
use super::{context_with_tools, run, seams, seed_rule, session_variables, tool};
use crate::hook_execution::{Delivery, EXTERNAL, HUB, Hub, PROJECT, SESSION, uuid};

const MEMORY: &str = "gobby-memory";
const ALIAS: &str = "fixture-memory-alias";
const WRITE: &str = "create_memory";
const READ: &str = "search_memories";
const DEFINITION: &str = "6a000000-0000-4000-8000-0000000000d1";
const DEFINITION_NAME: &str = "fixture-inline-memory-definition";
const AUDIENCE: &str = "fixture-inline-memory-audience";
const SCOPE_RULE: &str = "fixture-inline-memory-scope";
const CALL_RULE: &str = "fixture-inline-memory-call";
const RAN: &str = "fixture_inline_memory_ran";
const SUCCEEDED: &str = "fixture_inline_memory_ok";

/// One call the fixture Memory handler received, with what it read from its own carrier.
#[derive(Clone, Debug)]
struct Seen {
    tool: &'static str,
    context: ToolContext,
    arguments: Value,
    /// `dispatch_tool_scope` for the received arguments as a `gobby-memory` call.
    scope: Option<ToolScope>,
    /// Whether the production Memory write gate (`dispatch_memory_write` over a storeless
    /// family) admitted the received call: only a checked classification passes it, never a
    /// missing or unevaluated one.
    authorized: bool,
    /// The nested identical and changed-arguments writes, when the handler made them.
    nested: Option<(bool, bool)>,
}

type SeenLog = Arc<Mutex<Vec<Seen>>>;

/// A synthetic family served as `gobby-memory`: one write tool, one read tool. The write
/// handler, asked to, makes two nested writes through the inline tools slot.
struct FixtureMemory {
    log: SeenLog,
    slot: NativeToolsSlot,
    nested_once: Arc<AtomicBool>,
}

impl ToolFamily for FixtureMemory {
    fn server(&self) -> ToolServer {
        let tool = |name: &'static str| {
            let (log, slot, once) = (
                Arc::clone(&self.log),
                self.slot.clone(),
                Arc::clone(&self.nested_once),
            );
            ToolDefinition::from_input_schema(
                name,
                "Synthetic memory tool",
                json!({"type": "object", "properties": {
                    "content": {"type": "string"},
                    "intent": {"type": "string"},
                    "nest": {"type": "boolean"},
                    "session_id": {"type": "string"},
                    "project_id": {"type": "string"},
                }}),
                move |context: ToolContext, arguments: Value| {
                    let (log, slot, once) = (Arc::clone(&log), slot.clone(), Arc::clone(&once));
                    async move {
                        let map = arguments.as_object().cloned().unwrap_or_default();
                        let scope = scope_of(&context, name, &map);
                        let authorized = authorized(&context, name, &map).await;
                        let nested = match &context.dispatch_authority {
                            Some(authority)
                                if map.get("nest") == Some(&json!(true))
                                    && !once.swap(true, Ordering::SeqCst) =>
                            {
                                Some(nest(&slot, authority, &map).await)
                            }
                            _ => None,
                        };
                        if let Ok(mut log) = log.lock() {
                            log.push(Seen {
                                tool: name,
                                context,
                                arguments,
                                scope,
                                authorized,
                                nested,
                            });
                        }
                        Ok(json!({"fixture": "memory result"}))
                    }
                },
            )
        };
        ToolServer::new(
            MEMORY,
            "Synthetic memory tools",
            vec![tool(WRITE), tool(READ)],
        )
    }
}

/// The handler's own classification of the call it received.
fn scope_of(
    context: &ToolContext,
    tool: &str,
    arguments: &Map<String, Value>,
) -> Option<ToolScope> {
    let authority = context.dispatch_authority.as_ref()?;
    let call = CanonicalCall {
        server: MEMORY.to_owned(),
        tool: tool.to_owned(),
        arguments: arguments.clone(),
    };
    dispatch_tool_scope(authority, SESSION, PROJECT, &call)
}

/// Whether the production Memory write gate admits the received call. The family has no store,
/// so an admitted call answers `Ok(None)`; an unevaluated or mismatched one is refused first.
async fn authorized(context: &ToolContext, tool: &str, arguments: &Map<String, Value>) -> bool {
    let call = CanonicalCall {
        server: MEMORY.to_owned(),
        tool: tool.to_owned(),
        arguments: arguments.clone(),
    };
    dispatch_memory_write(&MemoryFamily::record_fixture(), context, &call)
        .await
        .is_ok()
}

/// Whether a nested identical write and a nested changed write were each refused.
async fn nest(
    slot: &NativeToolsSlot,
    authority: &DispatchAuthority,
    arguments: &Map<String, Value>,
) -> (bool, bool) {
    let identical = slot.call(MEMORY, WRITE, arguments.clone(), authority).await;
    let mut changed = arguments.clone();
    changed.insert("content".to_owned(), json!("changed by the handler"));
    let changed = slot.call(MEMORY, WRITE, changed, authority).await;
    (identical.is_err(), changed.is_err())
}

/// The gateway's own policy, which denies every call: an inline call runs below it.
struct ClosedGateway;

impl PreDispatch for ClosedGateway {
    fn deadline(&self) -> Duration {
        Duration::from_secs(5)
    }

    fn before<'a>(
        &'a self,
        _: &'a CallContext,
        _: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async {
            Ok(PolicyOutcome::Deny(
                json!({"error": "the fixture gateway is closed"}),
            ))
        })
    }
}

/// What the hook answered, the calls the handler received and whether the rule ran.
struct Answer {
    decision: String,
    reason: String,
    calls: Vec<Seen>,
    ran: bool,
    succeeded: bool,
}

/// A hub holding `SESSION`, bound to a definition whose restrict rule narrows `WRITE` when the
/// call's `intent` is `restrict`, unless `bound` is false.
fn scoped_hub(bound: bool) -> Result<Hub> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let body = json!({
        "name": DEFINITION_NAME,
        "prompts": {"agent": "Fixture prompt"},
        "workflows": {
            "rules": [SCOPE_RULE, CALL_RULE],
            "rule_selectors": {},
            "variables": {"_audience": AUDIENCE}
        }
    });
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "INSERT INTO agent_definitions (id, project_id, name, definition_json, enabled, source)
         VALUES ($1::text::uuid, $2::text::uuid, $3, $4::text::jsonb, true, 'installed')",
        &[&DEFINITION, &PROJECT, &DEFINITION_NAME, &body.to_string()],
    )?;
    if bound {
        admin.execute(
            "INSERT INTO session_agent_definition_bindings
                 (session_id, session_project_id, definition_id)
             VALUES ($1::text::uuid, $2::text::uuid, $3::text::uuid)",
            &[&SESSION, &PROJECT, &DEFINITION],
        )?;
    }
    seed_rule(
        &hub,
        SCOPE_RULE,
        5,
        json!({
            "event": "before_tool",
            "audience": AUDIENCE,
            "effects": [{
                "type": "set_tool_scope",
                "scope": "restrict",
                "mcp_tools": [format!("{MEMORY}:{WRITE}")],
                "when": "tool_input.get('intent') == 'restrict'"
            }]
        }),
    )?;
    Ok(hub)
}

/// Seeds the before-tool rule that sets `RAN`, then calls `server`/`tool` inline.
fn calling_rule(hub: &Hub, server: &str, tool: &str, arguments: Value) -> Result<()> {
    rule_calling(hub, (server, tool), arguments, true)
}

/// The same rule with a call that injects no result, which the pass queues for after it.
fn queueing_rule(hub: &Hub, server: &str, tool: &str, arguments: Value) -> Result<()> {
    rule_calling(hub, (server, tool), arguments, false)
}

fn rule_calling(
    hub: &Hub,
    (server, tool): (&str, &str),
    arguments: Value,
    inject_result: bool,
) -> Result<()> {
    let mut call = json!({
        "type": "mcp_call",
        "server": server,
        "tool": tool,
        "arguments": arguments,
        "inject_result": inject_result,
        "block_on_failure": true,
    });
    // A success variable is valid only on a call whose result is injected inline.
    if inject_result {
        call["success_variable"] = json!(SUCCEEDED);
    }
    seed_rule(
        hub,
        CALL_RULE,
        10,
        json!({"event": "before_tool", "effects": [
            {"type": "set_variable", "variable": RAN, "value": true},
            call,
        ]}),
    )
}

/// Delivers a before-tool hook through the production door and rule pass, with `WRITE` and
/// `READ` on `backend`, and `ALIAS` naming `gobby-memory`.
fn deliver(hub: &Hub, backend: Backend) -> Result<Answer> {
    let log = SeenLog::default();
    let inline_tools = NativeToolsSlot::default();
    let registry = ToolRegistry::new(vec![Box::new(FixtureMemory {
        log: Arc::clone(&log),
        slot: inline_tools.clone(),
        nested_once: Arc::default(),
    })])?;
    let table = BackendTable::new(
        [
            (ToolKey::new(MEMORY, WRITE), backend),
            (ToolKey::new(MEMORY, READ), backend),
        ],
        Some(Arc::new(ClosedGateway)),
    )?
    .with_aliases(
        AliasTable::new([(ALIAS.to_owned(), MEMORY.to_owned())])
            .map_err(|error| anyhow!("alias table: {error:?}"))?,
    );
    let tools = Arc::new(NativeTools::new(registry, table, Arc::new(NoCallers)));
    inline_tools.fill(&tools);
    let passes = rule_pass(
        Arc::clone(&hub.pool),
        uuid(HUB)?,
        PolicySeams {
            inline_tools: inline_tools.clone(),
            ..seams(hub)
        },
    );
    let port = adapter_execution(context_with_tools(
        hub,
        &Arc::default(),
        &Arc::default(),
        passes.hook,
        inline_tools,
    )?);
    let delivery =
        Delivery::claude("pre-tool-use", EpochScope::Local, tool("Read", hub)).header(SESSION);
    let outcome = run(&port, &delivery)?.map_err(|error| anyhow!("door refused: {error:?}"))?;
    drop(tools);
    let output = outcome.response.get("hookSpecificOutput");
    let text = |key: &str| {
        output
            .and_then(|output| output.get(key))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let variables = session_variables(hub)?;
    let calls = log
        .lock()
        .map_err(|_| anyhow!("the call log is poisoned"))?
        .clone();
    Ok(Answer {
        decision: text("permissionDecision").unwrap_or_else(|| "allow".to_owned()),
        reason: text("permissionDecisionReason").unwrap_or_default(),
        calls,
        ran: variables.get(RAN) == Some(&json!(true)),
        succeeded: variables.get(SUCCEEDED) == Some(&json!(true)),
    })
}

fn one_call(answer: &Answer, case: &str) -> Result<Seen> {
    match answer.calls.as_slice() {
        [call] => Ok(call.clone()),
        calls => Err(anyhow!(
            "{case}: one handler call, got {calls:?} ({})",
            answer.reason
        )),
    }
}

fn assert_refused(answer: &Answer, case: &str) {
    assert!(
        answer.ran,
        "{case}: the calling rule ran ({}: {}; calls {:?})",
        answer.decision, answer.reason, answer.calls
    );
    assert_eq!(answer.decision, "deny", "{case}: the failed call blocks");
    assert!(!answer.succeeded, "{case}: the call did not succeed");
    assert!(
        answer.calls.is_empty(),
        "{case}: no handler call, got {:?}",
        answer.calls
    );
}

/// 10 (a, b): a matched restrict rule narrows the inline write, and the handler receives exactly
/// its own classification: the stamped call equals the arguments it received, the injected
/// session id included.
#[test]
fn an_inline_memory_write_carries_its_installed_restriction() -> Result<()> {
    let hub = scoped_hub(true)?;
    calling_rule(
        &hub,
        MEMORY,
        WRITE,
        json!({"content": "fixture", "intent": "restrict"}),
    )?;
    let answer = deliver(&hub, Backend::Native)?;
    assert!(answer.ran, "the calling rule ran");
    assert_eq!(answer.decision, "allow", "{}", answer.reason);
    let call = one_call(&answer, "restrict")?;
    assert_eq!(call.tool, WRITE);
    assert_eq!(call.arguments["session_id"], json!(SESSION));
    assert_eq!(
        call.scope,
        Some(ToolScope::Restrict),
        "the handler's carrier classifies exactly the arguments it received"
    );
    assert!(call.authorized, "the write gate admits the restricted call");
    assert_eq!(call.context.session_id.as_deref(), Some(SESSION));
    assert_eq!(call.context.project_id.as_deref(), Some(PROJECT));
    assert!(answer.succeeded);
    Ok(())
}

/// 10 (a): with no matching rule the write is admitted under the compiled policy.
#[test]
fn an_unmatched_inline_memory_write_is_admitted() -> Result<()> {
    let hub = scoped_hub(true)?;
    calling_rule(&hub, MEMORY, WRITE, json!({"content": "fixture"}))?;
    let answer = deliver(&hub, Backend::Native)?;
    assert!(answer.ran, "the calling rule ran");
    assert_eq!(answer.decision, "allow", "{}", answer.reason);
    let call = one_call(&answer, "no match")?;
    assert!(
        call.authorized,
        "the write gate admits the received call, so it carries a checked classification"
    );
    assert_eq!(
        call.scope, None,
        "and that classification is no match: no restriction, and the fixture installs no \
         visible-global rule"
    );
    Ok(())
}

/// 10 (a): an evaluation that cannot answer (the session has no definition binding) refuses the
/// write before any handler runs.
#[test]
fn an_unevaluable_inline_memory_write_is_refused() -> Result<()> {
    let hub = scoped_hub(false)?;
    calling_rule(
        &hub,
        MEMORY,
        WRITE,
        json!({"content": "fixture", "intent": "restrict"}),
    )?;
    assert_refused(&deliver(&hub, Backend::Native)?, "unbound session");
    Ok(())
}

/// 10 (c): from inside the handler, an identical nested write and a changed nested write through
/// the in-process dispatcher are both refused.
#[test]
fn a_nested_memory_write_from_the_handler_is_refused() -> Result<()> {
    let hub = scoped_hub(true)?;
    calling_rule(
        &hub,
        MEMORY,
        WRITE,
        json!({"content": "fixture", "intent": "restrict", "nest": true}),
    )?;
    let answer = deliver(&hub, Backend::Native)?;
    assert!(answer.ran, "the calling rule ran");
    let call = one_call(&answer, "nested")?;
    assert_eq!(call.scope, Some(ToolScope::Restrict));
    assert_eq!(
        call.nested,
        Some((true, true)),
        "both nested writes are refused"
    );
    Ok(())
}

/// 10 (d): a write named by an alias of `gobby-memory` is classified and dispatched under the
/// resolved name.
#[test]
fn an_aliased_inline_memory_write_is_classified_under_the_resolved_name() -> Result<()> {
    let hub = scoped_hub(true)?;
    calling_rule(
        &hub,
        ALIAS,
        WRITE,
        json!({"content": "fixture", "intent": "restrict"}),
    )?;
    let answer = deliver(&hub, Backend::Native)?;
    assert!(answer.ran, "the calling rule ran");
    assert_eq!(answer.decision, "allow", "{}", answer.reason);
    let call = one_call(&answer, "alias")?;
    assert_eq!(call.scope, Some(ToolScope::Restrict));
    Ok(())
}

/// 10 (f), guard: a non-memory inline call takes no evaluation and still runs, unclassified.
#[test]
fn a_non_memory_inline_call_still_runs_unclassified() -> Result<()> {
    let hub = scoped_hub(false)?;
    calling_rule(&hub, MEMORY, READ, json!({"intent": "restrict"}))?;
    let answer = deliver(&hub, Backend::Native)?;
    assert!(answer.ran, "the calling rule ran");
    assert_eq!(answer.decision, "allow", "{}", answer.reason);
    let call = one_call(&answer, "read")?;
    assert_eq!(call.tool, READ);
    assert_eq!(call.scope, None);
    Ok(())
}

/// 10 (g), guard: with the write selected Proxy or Compare, it keeps today's answer: refused
/// before any frame, with no handler call.
#[test]
fn a_proxy_or_compare_memory_write_keeps_todays_answer() -> Result<()> {
    for backend in [Backend::Proxy, Backend::Compare] {
        let hub = scoped_hub(true)?;
        calling_rule(
            &hub,
            MEMORY,
            WRITE,
            json!({"content": "fixture", "intent": "restrict"}),
        )?;
        assert_refused(&deliver(&hub, backend)?, &format!("{backend:?}"));
    }
    Ok(())
}

/// 10 (a, b), queued: a write the pass queues for after it is classified by the same installed
/// scope, and the handler receives exactly that classification.
#[test]
fn a_queued_memory_write_carries_its_installed_restriction() -> Result<()> {
    let hub = scoped_hub(true)?;
    queueing_rule(
        &hub,
        MEMORY,
        WRITE,
        json!({"content": "fixture", "intent": "restrict"}),
    )?;
    let answer = deliver(&hub, Backend::Native)?;
    assert!(
        answer.ran,
        "the queueing rule ran ({}: {}; calls {:?})",
        answer.decision, answer.reason, answer.calls
    );
    assert_eq!(answer.decision, "allow", "{}", answer.reason);
    let call = one_call(&answer, "queued restrict")?;
    assert_eq!(call.tool, WRITE);
    assert_eq!(call.arguments["session_id"], json!(SESSION));
    assert_eq!(call.scope, Some(ToolScope::Restrict));
    assert!(call.authorized, "the write gate admits the restricted call");
    Ok(())
}

/// 10 (a), queued: a queued write whose evaluation cannot answer is refused before any handler
/// runs, and its required call blocks.
#[test]
fn an_unevaluable_queued_memory_write_is_refused() -> Result<()> {
    let hub = scoped_hub(false)?;
    queueing_rule(
        &hub,
        MEMORY,
        WRITE,
        json!({"content": "fixture", "intent": "restrict"}),
    )?;
    assert_refused(&deliver(&hub, Backend::Native)?, "queued, unbound session");
    Ok(())
}
