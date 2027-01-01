//! The hook door's rule pass composed from the hub's own services: its rule source, driver
//! store and lifecycle over the run database, and the session status sink. The seams with no
//! production owner yet are test fixtures here and nowhere else.

#[path = "hooks_policy/allow_audit.rs"]
mod allow_audit;
#[cfg(unix)]
#[path = "hooks_policy/composer_readers.rs"]
mod composer_readers;
#[path = "hooks_policy/direct_completion.rs"]
mod direct_completion;
#[path = "hooks_policy/flip_lifecycle.rs"]
mod flip_lifecycle;
#[path = "hooks_policy/gateway_activation.rs"]
mod gateway_activation;
#[path = "hooks_policy/gateway_admission.rs"]
mod gateway_admission;
#[path = "hooks_policy/gateway_agreement.rs"]
mod gateway_agreement;
#[path = "hooks_policy/gateway_boundary.rs"]
mod gateway_boundary;
#[path = "hooks_policy/grok_witness.rs"]
mod grok_witness;
#[path = "hooks_policy/host_lending.rs"]
mod host_lending;
#[path = "hooks_policy/injected_text.rs"]
mod injected_text;
#[path = "hooks_policy/inline_mcp.rs"]
mod inline_mcp;
#[path = "hooks_policy/inline_memory_scope.rs"]
mod inline_memory_scope;
#[path = "hooks_policy/observer_host.rs"]
mod observer_host;
#[path = "hooks_policy/proxy_block_audit.rs"]
mod proxy_block_audit;
#[path = "hooks_policy/queued_calls.rs"]
mod queued_calls;
#[path = "hooks_policy/remote_checkout.rs"]
mod remote_checkout;
#[path = "hooks_policy/run_successor.rs"]
mod run_successor;
#[path = "hooks_policy/runtime_state.rs"]
mod runtime_state;
#[path = "hooks_policy/spawn_readers.rs"]
mod spawn_readers;
#[path = "hooks_policy/step_helper_reads.rs"]
mod step_helper_reads;
#[path = "hooks_policy/terminal_denial_recheck.rs"]
mod terminal_denial_recheck;
#[path = "hooks_policy/tool_classes.rs"]
pub(crate) mod tool_classes;

#[cfg(unix)]
use std::collections::BTreeSet;
use std::collections::HashMap;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use axum::http::{Request, request::Parts};
use chrono::Utc;
use gobby_core::admission::{Admission, Caller};
use gobby_core::family::{
    ConfigEpoch, ConfigEpochPublisher, ContextParts, DegradedServices,
    Extensions as ContextExtensions, FamilyContext, FramePublisher, PublishRefused, config_channel,
};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
#[cfg(unix)]
use gobby_daemon::front_door::hook_execution::UnboundCheckoutBackend;
use gobby_daemon::front_door::hook_execution::lanes::{LaneOverrides, Lanes};
use gobby_daemon::front_door::hook_execution::{
    CwdMarkerCheckouts, ReceiptStore, RulePass, receipt_store, session_codex_observations,
};
use gobby_daemon::front_door::hook_runtime::helper_queries::HookRuleHelperQueries;
use gobby_daemon::front_door::hook_runtime::observer_host::ObserverHost;
#[cfg(unix)]
use gobby_daemon::front_door::hook_runtime::path_host::{HubPathFacts, path_host};
use gobby_daemon::front_door::hook_runtime::policy::{
    PendingToolContexts, PolicySeams, RegisteredTools, UnboundActivation, adapter_execution,
    rule_pass, status_sink,
};
use gobby_daemon::front_door::hook_runtime::proxy_hooks::native_proxy_hooks;
use gobby_daemon::front_door::internal_call::VerifiedCredential;
use gobby_daemon::hook_rule_queries::HookRuleSessionQueries;
use gobby_daemon::mcp::authority::EffectAuthority;
use gobby_daemon::mcp::cancel::{CallEntry, EntryCall, Registry, Upstream};
use gobby_daemon::mcp::dispatch::{CallContext, CanonicalCall, PolicyOutcome, PostDispatch};
use gobby_daemon::mcp::intercept::{CallerSessions, NativeTools};
use gobby_daemon::mcp::preflight::PREFLIGHT_TIMEOUT;
use gobby_daemon::mcp::registry_hook::NativeToolsSlot;
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_ingress::adapter_execution::{AdapterExecutionPort, AdapterOutcome};
use gobby_sessions::StatusWorker;
use gobby_sessions::events::{StatusEffects, StatusTransition};
use gobby_sessions::ports::ProjectScope;
use gobby_workflows::condition::helpers::sessions::HelperQueries;
#[cfg(unix)]
use gobby_workflows::condition::helpers::{self, read_path_patterns::HostEnvironment};
#[cfg(unix)]
use gobby_workflows::condition::regex_specs::NativeCompiler;
use gobby_workflows::condition::rule_queries::{
    AgentDefinitions, DefinitionRecord, InvalidDefinition, QueryFuture, SessionQueries, SessionRole,
};
#[cfg(unix)]
use gobby_workflows::condition::value::Value as Native;
use gobby_workflows::condition::{Args, HelperError, HelperFuture};
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::engine::hub_enforcement::{RunTermination, ToolRegistrations};
use gobby_workflows::engine::lifecycle::{ProxyContext, ProxyHooks, ProxyResult};
use gobby_workflows::engine::pass::{DeferredProxyHook, HelperContext, HelperHost};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::SessionSource;
#[cfg(unix)]
use gobby_workflows::normalize::PROVIDER_USER_DIRECTORIES;
#[cfg(unix)]
use gobby_workflows::seams::{CheckoutReads, LocalCheckout};
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use tokio::sync::{Notify, watch};
use uuid::Uuid;

use crate::hook_execution::{
    Checkouts, Delivery, EXTERNAL, HUB, Hub, Logs, PROJECT, SESSION, admitted, lane_handles, uuid,
};

const BLOCK_RULE: &str = "fixture-policy-block-read";
const BLOCK_REASON: &str = "reading is closed by a synthetic rule";
const WORKER_OP: &str = "communications.session_status_transition";
const MCP_SERVER: &str = "fixture-server";
const GATEWAY_TOOL: &str = "fixture-tool";
const HOOK_TOOL: &str = "fixture-hook-tool";
const GATE: &str = "fixture_gate";
const AGY_ENVELOPE: &str = "n-1767225600000-fifo";
const WAIT: Duration = Duration::from_secs(10);

struct RewriteTool;

impl ToolFamily for RewriteTool {
    fn server(&self) -> ToolServer {
        ToolServer::new(
            MCP_SERVER,
            "Synthetic rewrite test",
            vec![ToolDefinition::from_input_schema(
                GATEWAY_TOOL,
                "Return the final arguments and scope",
                json!({
                    "type": "object",
                    "properties": {
                        "label": {"type": "string", "enum": ["after"]},
                        "removed": {"type": "string"},
                    },
                    "required": ["label"],
                }),
                |context: ToolContext, arguments: Value| async move {
                    Ok(json!({
                        "arguments": arguments,
                        "session_id": context.session_id,
                        "project_id": context.project_id,
                    }))
                },
            )],
        )
    }
}

struct RewriteProbe {
    pool: Arc<Pool>,
    completion: Mutex<Option<Value>>,
}

impl CallerSessions for RewriteProbe {
    fn resolve<'a>(
        &'a self,
        inbound: &'a Parts,
        session: &'a str,
        project: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        Box::pin(async move {
            let authority = EffectAuthority::from_verified(inbound, &self.pool)
                .await
                .ok()?;
            Some(CallContext::new(session, project.map(str::to_owned)).with_authority(authority))
        })
    }
}

impl PostDispatch for RewriteProbe {
    fn after<'a>(
        &'a self,
        context: &'a CallContext,
        call: &'a CanonicalCall,
        _: &'a Value,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let scope = context.authorized_scope.get();
            *self.completion.lock().expect("record the completion") = Some(json!({
                "arguments": call.arguments,
                "session_id": scope.and_then(|scope| scope.session_id()),
                "project_id": scope.and_then(|scope| scope.project_id()),
                "dispatch_project_id": scope.and_then(|scope| scope.dispatch_project_id()),
                "same_authority": scope.map(|scope| Some(scope.authority()) == context.effect_authority.as_ref()),
                "stamped": context.native_rewrite_stamp() == Some(call),
            }));
        })
    }
}

impl Upstream for RewriteProbe {
    fn send<'a>(
        &'a self,
        _: &'a Parts,
        _: &'a CallContext,
        _: &'a CanonicalCall,
    ) -> BoxFut<'a, Value> {
        Box::pin(async { panic!("the fixture tool should dispatch natively") })
    }
}

#[test]
fn gateway_rewrite_reaches_native_dispatch_with_verified_scope() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    seed_rule(
        &hub,
        "fixture-gateway-replacement",
        10,
        json!({"event": "before_tool", "effects": [{
            "type": "rewrite_input",
            "input_updates": {"arguments": {"label": "after"}},
        }]}),
    )?;
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let probe = Arc::new(RewriteProbe {
        pool: Arc::clone(&hub.pool),
        completion: Mutex::new(None),
    });
    let table = BackendTable::new(
        [(ToolKey::new(MCP_SERVER, GATEWAY_TOOL), Backend::Native)],
        Some(passes.gateway),
    )?;
    let registry = ToolRegistry::new(vec![Box::new(RewriteTool)])?;
    let native = NativeTools::new(registry, table, probe.clone()).with_post_dispatch(probe.clone());
    let entry = CallEntry::new(Arc::new(native), Arc::new(Registry::new()), probe.clone());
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
    let result = runtime
        .block_on(entry.call(EntryCall {
            inbound: &inbound,
            scope: None,
            call_id: None,
            session_ref: SESSION,
            project: Some(PROJECT),
            call: CanonicalCall {
                server: MCP_SERVER.into(),
                tool: GATEWAY_TOOL.into(),
                arguments: Map::from_iter([
                    ("label".into(), json!("before")),
                    ("removed".into(), json!("old optional value")),
                ]),
            },
        }))
        .context("resolve the admitted fixture caller")?;
    assert_eq!(
        result,
        json!({
            "arguments": {"label": "after"},
            "session_id": SESSION,
            "project_id": PROJECT,
        }),
        "the native tool receives the complete replacement",
    );
    assert_eq!(
        probe.completion.lock().expect("read the completion").take(),
        Some(json!({
            "arguments": {"label": "after"},
            "session_id": SESSION,
            "project_id": PROJECT,
            "dispatch_project_id": PROJECT,
            "same_authority": true,
            "stamped": true,
        })),
        "completion observes the verified scope and stamp for the dispatched call",
    );
    Ok(())
}
/// Each CLI's before-tool hook type and its hub session.
const FIFO_CLIS: [(&str, &str, &str); 5] = [
    ("claude", "pre-tool-use", SESSION),
    (
        "codex",
        "PreToolUse",
        "22222222-3333-4444-8555-666666666661",
    ),
    (
        "droid",
        "PreToolUse",
        "22222222-3333-4444-8555-666666666662",
    ),
    (
        "grok",
        "pre_tool_use",
        "22222222-3333-4444-8555-666666666663",
    ),
    ("agy", "PreToolUse", "22222222-3333-4444-8555-666666666664"),
];

#[test]
fn rule_pass_is_composed_from_real_services() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    seed_rules(&hub)?;
    let frames = Arc::new(Frames::default());
    let worker = Arc::new(Mutex::new(Vec::<(&'static str, Value)>::new()));
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let context = context(&hub, &frames, &worker, passes.hook)?;
    let port = adapter_execution(context.clone());

    let glob = run(
        &port,
        &Delivery::claude("pre-tool-use", EpochScope::Local, tool("Glob", &hub)).header(SESSION),
    )?;
    assert!(
        glob.is_ok(),
        "the composed door ran the Glob call: {glob:?}"
    );
    let glob = glob.map_err(|error| anyhow::anyhow!("the Glob delivery failed: {error:?}"))?;
    assert!(glob.evaluated, "the composed pass evaluated the Glob call");
    let variables = session_variables(&hub)?;
    assert_eq!(variables.get("fixture_composed"), Some(&json!(true)));
    assert_eq!(
        variables.get("fixture_project"),
        Some(&json!("hook-execution-hub")),
        "the driver store reads the project as the hub machine sees it"
    );

    let read = run(
        &port,
        &Delivery::claude("pre-tool-use", EpochScope::Local, tool("Read", &hub)).header(SESSION),
    )?;
    assert!(
        read.is_ok(),
        "the composed door ran the Read call: {read:?}"
    );
    let read = read.map_err(|error| anyhow::anyhow!("the Read delivery failed: {error:?}"))?;
    assert!(read.evaluated);
    let output = read
        .response
        .get("hookSpecificOutput")
        .context("the Read deny carries Claude's hook output")?;
    assert_eq!(output["permissionDecision"], json!("deny"));
    assert!(
        output["permissionDecisionReason"]
            .as_str()
            .is_some_and(|reason| reason.contains(BLOCK_REASON)),
        "the deny names the rule's reason: {output}"
    );
    assert_eq!(
        block_rows(&hub)?,
        vec![(BLOCK_RULE.to_owned(), "block".to_owned())]
    );

    frames.take();
    worker
        .lock()
        .map_err(|_| anyhow::anyhow!("worker lock"))?
        .clear();
    let sink = status_sink(&context).context("the hook door writes through the session sink")?;
    sink(StatusEffects {
        session_id: uuid(SESSION)?,
        project_id: uuid(PROJECT)?,
        event: "session_updated",
        transition: Some(StatusTransition {
            session_id: uuid(SESSION)?,
            project_id: uuid(PROJECT)?,
            agent_run_id: None,
            status: "paused".to_owned(),
            transitioned_at: Utc::now(),
            seq_num: Some(1),
            source: "claude".to_owned(),
            session_ref: None,
            pulse_fence: None,
        }),
    });
    let published = frames.take();
    ensure!(published.len() == 1, "one session frame, got {published:?}");
    let frame: Value = serde_json::from_str(&published[0])?;
    assert_eq!(frame["type"], json!("session_event"));
    assert_eq!(frame["event"], json!("session_updated"));
    assert_eq!(frame["session_id"], json!(SESSION));
    let calls = worker
        .lock()
        .map_err(|_| anyhow::anyhow!("worker lock"))?
        .clone();
    assert_eq!(calls.len(), 1, "one worker call, got {calls:?}");
    assert_eq!(calls[0].0, WORKER_OP);
    assert_eq!(calls[0].1["session_id"], json!(SESSION));
    assert_eq!(calls[0].1["status"], json!("paused"));
    Ok(())
}

#[test]
fn helper_queries_read_hub_sessions_and_the_callers_definitions() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "INSERT INTO session_variables (session_id, variables)
         VALUES ($1::text::uuid, jsonb_build_object('_agent_type', 'fixture-role'::text))",
        &[&SESSION],
    )?;
    let definition = DefinitionRecord {
        name: "fixture-definition".to_owned(),
        enabled: true,
        ..DefinitionRecord::default()
    };
    let mut queries = HookRuleHelperQueries::new(
        HookRuleSessionQueries::new(&hub.pool, ProjectScope::Unconfined),
        Box::new(OneDefinition(definition.clone())),
    );
    let reads: &mut (dyn HelperQueries + Send) = &mut queries;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let session = reads.session(SESSION, None).await;
        assert_eq!(
            session.map(|found| found.map(|record| record.id)),
            Ok(Some(SESSION.to_owned())),
            "the session read is the hub's"
        );
        assert_eq!(
            reads.role(SESSION).await,
            Ok(SessionRole::Admitted(Some(json!("fixture-role"))))
        );
        assert_eq!(
            reads.session_definition(SESSION).await,
            Ok(Some(definition.clone())),
            "the session definition read is the caller's"
        );
        assert_eq!(
            reads
                .named_definition("fixture-definition", Some(PROJECT))
                .await,
            Ok(Some(Ok(definition.clone())))
        );
    });
    Ok(())
}

#[test]
fn helper_queries_fail_closed() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let mut queries = HookRuleHelperQueries::new(
        HookRuleSessionQueries::new(&hub.pool, ProjectScope::Unconfined),
        Box::new(UnavailableDefinitions),
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        assert_eq!(
            queries.session_definition(SESSION).await,
            Err(HelperError::UnavailableReader)
        );
        assert_eq!(
            queries.named_definition("fixture-definition", None).await,
            Err(HelperError::UnavailableReader)
        );
        assert_eq!(
            queries.composer(SESSION).await,
            Err(HelperError::UnavailableReader),
            "a composer state without a ledger stays unavailable"
        );
    });
    Ok(())
}

/// The hook door and the MCP gateway decide through one compiled rule owner: a rule blocks a
/// gateway call and a hook call alike, and one driver counts both blocks.
#[test]
fn one_compiled_owner_for_ingress_and_rule_pass() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    seed_rule(
        &hub,
        BLOCK_RULE,
        20,
        json!({"event": "before_tool", "effects": [{
            "type": "block",
            "mcp_tools": [
                format!("{MCP_SERVER}:{GATEWAY_TOOL}"),
                format!("{MCP_SERVER}:{HOOK_TOOL}"),
            ],
            "reason": BLOCK_REASON,
        }]}),
    )?;
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let gateway = Arc::clone(&passes.gateway);
    let driver = Arc::clone(&passes.hook.driver);
    let worker = Arc::new(Mutex::new(Vec::new()));
    let context = context(&hub, &Arc::default(), &worker, passes.hook)?;
    let port = adapter_execution(context);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    let call = CanonicalCall {
        server: MCP_SERVER.to_owned(),
        tool: GATEWAY_TOOL.to_owned(),
        arguments: Map::new(),
    };
    let caller = CallContext::new(SESSION, Some(PROJECT.to_owned()));
    let decided = runtime.block_on(gateway.before(&caller, &call));
    let payload = match &decided {
        Ok(PolicyOutcome::Deny(payload)) => payload.clone(),
        _ => Value::Null,
    };
    assert!(
        payload.is_object(),
        "the gateway pass denies the blocked call: {decided:?}"
    );
    assert_eq!(
        json!({
            "success": payload["success"],
            "error_code": payload["error_code"],
            "server_name": payload["server_name"],
            "tool_name": payload["tool_name"],
        }),
        json!({
            "success": false,
            "error_code": "TOOL_BLOCKED",
            "server_name": MCP_SERVER,
            "tool_name": GATEWAY_TOOL,
        }),
        "Python's gateway deny payload: {payload}"
    );
    assert!(
        payload["error"]
            .as_str()
            .is_some_and(|error| error.contains(BLOCK_REASON)),
        "the deny names the rule's reason: {payload}"
    );
    assert_eq!(
        payload.as_object().map(Map::len),
        Some(5),
        "no key beyond Python's five: {payload}"
    );

    let mut input = tool("mcp__gobby__call_tool", &hub);
    input["tool_input"] = json!({
        "server_name": MCP_SERVER,
        "tool_name": HOOK_TOOL,
        "arguments": {},
    });
    let delivery = Delivery::claude("pre-tool-use", EpochScope::Local, input).header(SESSION);
    let hooked = runtime
        .block_on(port.0.execute(delivery.admitted()))
        .map_err(|error| anyhow!("the hook delivery failed: {error:?}"))?;
    assert_eq!(
        hooked
            .response
            .get("hookSpecificOutput")
            .and_then(|output| output.get("permissionDecision")),
        Some(&json!("deny")),
        "the hook pass denies the blocked call: {:?}",
        hooked.response
    );

    assert_eq!(
        driver
            .outcome_snapshot()
            .get("before_tool")
            .map(|counts| counts.block),
        Some(2),
        "one driver counted the gateway block and the hook block"
    );
    assert_eq!(
        gateway.deadline(),
        PREFLIGHT_TIMEOUT,
        "the gateway waits for the policy pass as long as for preflight"
    );
    Ok(())
}

/// The rule pass reads the rule config from the observer host's config epoch on each event:
/// a publish that turns enforcement off lets the next blocked call through, and the next
/// publish restores the block.
#[test]
fn rule_pass_reads_the_active_rule_config() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    seed_rule(
        &hub,
        BLOCK_RULE,
        20,
        json!({"event": "before_tool", "effects": [{
            "type": "block",
            "mcp_tools": [format!("{MCP_SERVER}:{GATEWAY_TOOL}")],
            "reason": BLOCK_REASON,
        }]}),
    )?;
    let (publisher, config) = config_channel(ConfigEpoch::unpublished());
    let passes = rule_pass(
        Arc::clone(&hub.pool),
        uuid(HUB)?,
        seams_with_config(&hub, config),
    );
    let gateway = Arc::clone(&passes.gateway);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let call = CanonicalCall {
        server: MCP_SERVER.to_owned(),
        tool: GATEWAY_TOOL.to_owned(),
        arguments: Map::new(),
    };
    let caller = CallContext::new(SESSION, Some(PROJECT.to_owned()));
    let publish = |revision: i64, values: Value| -> Result<()> {
        let Value::Object(values) = values else {
            return Err(anyhow!("config values are an object"));
        };
        let epoch = ConfigEpoch {
            revision,
            active_values: Arc::new(values),
        };
        let published = runtime.block_on(
            publisher.reload(move || async move { Ok::<_, std::convert::Infallible>(epoch) }),
        );
        ensure!(
            matches!(published, Ok(true)),
            "revision {revision} publishes"
        );
        Ok(())
    };

    let decided = runtime.block_on(gateway.before(&caller, &call));
    assert!(
        matches!(decided, Ok(PolicyOutcome::Deny(_))),
        "the default config enforces the block: {decided:?}"
    );

    publish(1, json!({"rules.enforcement_enabled": false}))?;
    let decided = runtime.block_on(gateway.before(&caller, &call));
    assert!(
        matches!(decided, Ok(PolicyOutcome::Allow)),
        "a published config with enforcement off lets the call through: {decided:?}"
    );

    publish(2, json!({}))?;
    let decided = runtime.block_on(gateway.before(&caller, &call));
    assert!(
        matches!(decided, Ok(PolicyOutcome::Deny(_))),
        "the next publish restores the block: {decided:?}"
    );
    Ok(())
}

/// For every CLI, a gateway call of a session whose hook pass holds the driver's FIFO waits
/// behind that pass and runs once it ends.
#[test]
fn mixed_hook_gateway_fifo_all_cli() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    for (source, _, session) in FIFO_CLIS {
        hub.session(session, EXTERNAL, HUB, source, PROJECT)?;
    }
    seed_rule(
        &hub,
        "fixture-policy-gate",
        10,
        json!({"event": "before_tool", "effects": [{"type": "proxy_hook", "handler": GATE}]}),
    )?;
    let gate = Arc::new(Gate::default());
    let passes = rule_pass(
        Arc::clone(&hub.pool),
        uuid(HUB)?,
        PolicySeams {
            proxies: Arc::clone(&gate) as Arc<dyn ProxyHooks>,
            ..seams(&hub)
        },
    );
    let gateway = Arc::clone(&passes.gateway);
    let worker = Arc::new(Mutex::new(Vec::new()));
    let context = context(&hub, &Arc::default(), &worker, passes.hook)?;
    let port = adapter_execution(context);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let local = tokio::task::LocalSet::new();

    let (waited, ran) = local.block_on(&runtime, async {
        let (mut waited, mut ran) = (Vec::new(), Vec::new());
        for (source, hook_type, session) in FIFO_CLIS {
            let entered = gate.entries.load(Ordering::SeqCst);
            gate.hold.store(true, Ordering::SeqCst);
            let execution = Arc::clone(&port.0);
            let admitted = fifo_delivery(&hub, source, hook_type, session).admitted();
            let hook = tokio::task::spawn_local(async move { execution.execute(admitted).await });
            tokio::time::timeout(WAIT, async {
                while gate.entries.load(Ordering::SeqCst) <= entered {
                    gate.entered.notified().await;
                }
            })
            .await
            .map_err(|_| anyhow!("the {source} hook pass never reached the gate"))?;

            let policy = Arc::clone(&gateway);
            let caller = CallContext::new(session, Some(PROJECT.to_owned()));
            let call = CanonicalCall {
                server: MCP_SERVER.to_owned(),
                tool: GATEWAY_TOOL.to_owned(),
                arguments: Map::new(),
            };
            let mut gated =
                tokio::task::spawn_local(async move { policy.before(&caller, &call).await });
            let early = tokio::time::timeout(Duration::from_millis(500), &mut gated).await;
            waited.push((
                source,
                match &early {
                    Err(_) => "pending".to_owned(),
                    Ok(answered) => format!("{answered:?}"),
                },
            ));

            gate.release.notify_one();
            let hooked = tokio::time::timeout(WAIT, hook)
                .await
                .map_err(|_| anyhow!("the {source} hook pass never ended"))??;
            let decided = match early {
                Ok(joined) => joined?,
                Err(_) => tokio::time::timeout(WAIT, gated)
                    .await
                    .map_err(|_| anyhow!("the {source} gateway pass never ended"))??,
            };
            ran.push((
                source,
                hooked
                    .map(|outcome| outcome.evaluated)
                    .map_err(|error| format!("{error:?}")),
                decided,
                gate.entries.load(Ordering::SeqCst) - entered,
            ));
        }
        Ok::<_, anyhow::Error>((waited, ran))
    })?;

    assert_eq!(
        waited,
        FIFO_CLIS
            .iter()
            .map(|(source, _, _)| (*source, "pending".to_owned()))
            .collect::<Vec<_>>(),
        "each gateway pass waits behind its session's held hook pass"
    );
    assert_eq!(
        ran,
        FIFO_CLIS
            .iter()
            .map(|(source, _, _)| (*source, Ok(true), Ok(PolicyOutcome::Allow), 2))
            .collect::<Vec<_>>(),
        "(source, hook pass evaluated, gateway outcome, gate entries): each pass ran once, \
         the gateway after the hook"
    );
    Ok(())
}

/// A spawned session's active step reaches the composed pass's rules. An after-tool call reads
/// the stored step and leaves a lost task binding alone; a prompt rewinds the step to the
/// binding one, and the prompt's rule reads that (gworkflows tests/support/current_step.rs:79,
/// :221).
#[test]
fn rule_pass_reads_the_hub_active_step() -> Result<()> {
    const LOST_TASK: &str = "99999999-8888-4777-8666-555555555555";
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let snapshot = json!({"steps": [
        {"name": "bind", "on_mcp_success": [
            {"server": "gobby-tasks", "tool": "claim_task", "variable": "assigned_task_id"}
        ]},
        {"name": "work"}
    ]});
    let variables = json!({"is_spawned_agent": true, "assigned_task_id": LOST_TASK});
    admin.execute(
        "INSERT INTO session_variables (session_id, variables)
         VALUES ($1::text::uuid, $2::text::jsonb)",
        &[&SESSION, &variables.to_string()],
    )?;
    admin.execute(
        "INSERT INTO agent_step_instances (id, session_id, agent_name, current_step, snapshot_json)
         VALUES (gen_random_uuid(), $1::text::uuid, 'fixture-seat', 'work', $2::text::jsonb)",
        &[&SESSION, &snapshot.to_string()],
    )?;
    drop(admin);
    for (name, event, variable) in [
        (
            "fixture-policy-after-step",
            "after_tool",
            "fixture_after_step",
        ),
        (
            "fixture-policy-agent-step",
            "before_agent",
            "fixture_agent_step",
        ),
    ] {
        let body = json!({"event": event, "effects": [
            {"type": "set_variable", "variable": variable, "value": "{{ current_step }}"},
        ]});
        seed_rule(&hub, name, 10, body)?;
    }
    let frames = Arc::new(Frames::default());
    let worker = Arc::new(Mutex::new(Vec::<(&'static str, Value)>::new()));
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let port = adapter_execution(context(&hub, &frames, &worker, passes.hook)?);

    let after_tool = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "PostToolUse",
        "tool_name": "Glob",
        "tool_input": {"pattern": "*.md"},
        "tool_response": "README.md",
    });
    let outcome = run(
        &port,
        &Delivery::claude("post-tool-use", EpochScope::Local, after_tool).header(SESSION),
    )?;
    ensure!(outcome.is_ok(), "the after-tool delivery ran: {outcome:?}");
    assert_eq!(
        session_variables(&hub)?.get("fixture_after_step"),
        Some(&json!("work")),
        "an after-tool rule reads the stored step"
    );
    assert_eq!(
        stored_step(&hub)?.as_deref(),
        Some("work"),
        "an after-tool read leaves the lost binding alone"
    );

    let prompt = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "UserPromptSubmit",
        "prompt": "continue",
    });
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let outcome = tracing::subscriber::with_default(subscriber, || {
        run(
            &port,
            &Delivery::claude("user-prompt-submit", EpochScope::Local, prompt).header(SESSION),
        )
    })?;
    ensure!(outcome.is_ok(), "the prompt delivery ran: {outcome:?}");
    let failed: Vec<String> = logs
        .lines()
        .into_iter()
        .filter(|line| line.contains("Workflow evaluation failed"))
        .collect();
    assert!(failed.is_empty(), "the prompt's pass ran: {failed:?}");
    assert_eq!(
        stored_step(&hub)?.as_deref(),
        Some("bind"),
        "the rewind is stored"
    );
    assert_eq!(
        session_variables(&hub)?.get("fixture_agent_step"),
        Some(&json!("bind")),
        "the prompt's rule reads the rewound step"
    );
    Ok(())
}

fn stored_step(hub: &Hub) -> Result<Option<String>> {
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let row = admin.query_one(
        "SELECT current_step FROM agent_step_instances WHERE session_id = $1::text::uuid",
        &[&SESSION],
    )?;
    Ok(row.try_get(0)?)
}

/// The composed pass resolves a session's named agent definition from the hub's stored rows
/// (`hook_definition_reads`, AG-2 #26002): an enabled row gives the seat its tool authority, so
/// its before-tool call is allowed and its rules run; once the row is disabled the same call is
/// refused as unresolved (`definition_binding.rs`; `enforcement_checks.py:378-527`).
#[test]
fn rule_pass_resolves_stored_agent_definitions() -> Result<()> {
    const UNRESOLVED: &str = "[unresolved-agent-definition]";
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "INSERT INTO session_variables (session_id, variables)
         VALUES ($1::text::uuid, jsonb_build_object('_agent_type', 'fixture-seat'::text,
                 '_agent_blocked_tools', '[]'::jsonb, '_agent_blocked_mcp_tools', '[]'::jsonb))",
        &[&SESSION],
    )?;
    admin.execute(
        "INSERT INTO agent_definitions (id, project_id, name, definition_json, enabled)
         VALUES (gen_random_uuid(), $1::text::uuid, 'fixture-seat', $2::text::jsonb, true)",
        &[
            &PROJECT,
            &json!({"name": "fixture-seat", "prompts": {"agent": "fixture prompt"},
                    "workflows": {"rule_selectors": {}}})
            .to_string(),
        ],
    )?;
    let ran = json!({"event": "before_tool", "effects": [
        {"type": "set_variable", "variable": "fixture_seat_ran", "value": true},
    ]});
    seed_rule(&hub, "fixture-policy-seat-ran", 10, ran)?;
    let frames = Arc::new(Frames::default());
    let worker = Arc::new(Mutex::new(Vec::<(&'static str, Value)>::new()));
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let port = adapter_execution(context(&hub, &frames, &worker, passes.hook)?);
    let glob = || Delivery::claude("pre-tool-use", EpochScope::Local, tool("Glob", &hub));

    let enabled = run(&port, &glob().header(SESSION))?
        .map_err(|error| anyhow!("the enabled-definition delivery failed: {error:?}"))?;
    assert!(enabled.evaluated, "the composed pass evaluated the call");
    let decision = enabled
        .response
        .get("hookSpecificOutput")
        .and_then(|output| output.get("permissionDecision"))
        .and_then(Value::as_str);
    assert_ne!(
        decision,
        Some("deny"),
        "the stored enabled definition gives the seat its tool authority: {:?}",
        enabled.response
    );
    assert_eq!(
        session_variables(&hub)?.get("fixture_seat_ran"),
        Some(&json!(true)),
        "the seat's before-tool rules ran"
    );

    admin.execute(
        "UPDATE agent_definitions SET enabled = false WHERE name = 'fixture-seat'",
        &[],
    )?;
    drop(admin);
    let disabled = run(&port, &glob().header(SESSION))?
        .map_err(|error| anyhow!("the disabled-definition delivery failed: {error:?}"))?;
    let output = disabled
        .response
        .get("hookSpecificOutput")
        .context("the refusal carries Claude's hook output")?;
    assert_eq!(output["permissionDecision"], json!("deny"));
    assert!(
        output["permissionDecisionReason"]
            .as_str()
            .is_some_and(|reason| reason.contains(UNRESOLVED)
                && reason.contains("'fixture-seat' is missing or disabled")),
        "a disabled stored definition is unresolved: {output}"
    );
    Ok(())
}

/// The composed pass answers a rule's session helper from the hub's rows
/// (`HookRuleHelperQueries`): a pending stop signal makes `has_stop_signal` true and its negation
/// false. With no reader each helper call is a condition error, so neither rule fires.
#[test]
fn rule_pass_reads_session_helpers_from_the_hub() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "INSERT INTO session_stop_signals (session_id, source, reason, requested_at)
         VALUES ($1::text::uuid, 'fixture', 'fixture stop', now())",
        &[&SESSION],
    )?;
    drop(admin);
    let rule = |variable: &str, when: String| {
        json!({"event": "before_tool", "when": when, "effects": [
            {"type": "set_variable", "variable": variable, "value": true},
        ]})
    };
    seed_rule(
        &hub,
        "fixture-policy-helper-control",
        10,
        rule("fixture_control_ran", "True".into()),
    )?;
    let stop = format!("has_stop_signal('{SESSION}')");
    seed_rule(
        &hub,
        "fixture-policy-helper-stop",
        10,
        rule("fixture_stop_seen", stop.clone()),
    )?;
    seed_rule(
        &hub,
        "fixture-policy-helper-no-stop",
        10,
        rule("fixture_no_stop_seen", format!("not {stop}")),
    )?;
    let frames = Arc::new(Frames::default());
    let worker = Arc::new(Mutex::new(Vec::<(&'static str, Value)>::new()));
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let port = adapter_execution(context(&hub, &frames, &worker, passes.hook)?);
    let delivery = Delivery::claude("pre-tool-use", EpochScope::Local, tool("Glob", &hub));

    let outcome = run(&port, &delivery.header(SESSION))?
        .map_err(|error| anyhow!("the helper delivery failed: {error:?}"))?;
    assert!(outcome.evaluated, "the composed pass evaluated the call");
    let decision = outcome
        .response
        .get("hookSpecificOutput")
        .and_then(|output| output.get("permissionDecision"))
        .and_then(Value::as_str);
    assert_ne!(
        decision,
        Some("deny"),
        "the call is allowed: {:?}",
        outcome.response
    );
    let variables = session_variables(&hub)?;
    assert_eq!(
        variables.get("fixture_control_ran"),
        Some(&json!(true)),
        "the session's before-tool rules ran"
    );
    assert_eq!(
        variables.get("fixture_stop_seen"),
        Some(&json!(true)),
        "has_stop_signal reads the pending stop signal"
    );
    assert_eq!(
        variables.get("fixture_no_stop_seen"),
        None,
        "its negation is false"
    );
    Ok(())
}

/// A fixture RTK: version 0.45.0 with the rewrite contract, and scripted rewrites.
#[cfg(unix)]
const FIXTURE_RTK: &str = r#"#!/bin/sh
if [ "$1" = --version ]; then echo "rtk 0.45.0"; exit 0; fi
if [ "$1" = rewrite ] && [ "$2" = --help ]; then echo "Raw command to rewrite"; exit 0; fi
[ "$1" = rewrite ] && [ "$2" = -- ] || exit 1
case "$3" in
  "git status") echo "rtk git status" ;;
  "fixture stderr") echo "rtk fixture stderr"; echo "fixture warning" >&2 ;;
  "DATABASE_URL=fixture uv run pytest") echo "uv run rtk pytest" ;;
  "npx vitest run") echo "rtk vitest run" ;;
  "jq .") echo "rtk jq ." ;;
  "pytest --collect-only") echo "rtk pytest --collect-only" ;;
  "fixture deny") echo "fixture pipeline denied"; exit 2 ;;
  *) exit 1 ;;
esac
"#;

#[test]
#[cfg(unix)]
fn native_proxy_hooks_rewrite_through_rtk() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    seed_rule(
        &hub,
        "fixture-policy-proxy-rewrite",
        10,
        json!({"event": "before_tool", "effects": [{"type": "proxy_hook", "handler": "rtk"}]}),
    )?;
    let user_home = TempDir::new()?;
    let bin = user_home.path().join(".gobby").join("bin");
    std::fs::create_dir_all(&bin)?;
    let rtk = bin.join("rtk");
    std::fs::write(&rtk, FIXTURE_RTK)?;
    std::fs::set_permissions(&rtk, std::fs::Permissions::from_mode(0o755))?;
    let seams = PolicySeams {
        proxies: native_proxy_hooks(user_home.path().to_path_buf(), HashMap::new()),
        ..seams(&hub)
    };
    let frames = Arc::new(Frames::default());
    let worker = Arc::new(Mutex::new(Vec::<(&'static str, Value)>::new()));
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams);
    let port = adapter_execution(context(&hub, &frames, &worker, passes.hook)?);
    let bash = |command: &str| -> Result<Value> {
        let delivery = Delivery::claude(
            "pre-tool-use",
            EpochScope::Local,
            json!({
                "session_id": EXTERNAL,
                "cwd": hub.project_dir,
                "machine_id": HUB,
                "hook_event_name": "PreToolUse",
                "tool_name": "Bash",
                "tool_input": {"command": command},
            }),
        );
        let outcome = run(&port, &delivery.header(SESSION))?
            .map_err(|error| anyhow!("the {command:?} delivery failed: {error:?}"))?;
        ensure!(outcome.evaluated, "the composed pass evaluated {command:?}");
        Ok(outcome
            .response
            .get("hookSpecificOutput")
            .cloned()
            .unwrap_or(Value::Null))
    };
    let rewritten = |output: &Value| {
        output
            .get("updatedInput")
            .and_then(|input| input.get("command"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };

    // Each keeps the original command: stderr output, a detached shell context, a dropped
    // package-manager launcher, an unsupported jq rewrite and a pytest collection run.
    for command in [
        "fixture stderr",
        "DATABASE_URL=fixture uv run pytest",
        "npx vitest run",
        "jq .",
        "pytest --collect-only",
    ] {
        let output = bash(command)?;
        assert_eq!(rewritten(&output), None, "{command:?} is kept: {output}");
        assert_ne!(
            output.get("permissionDecision").and_then(Value::as_str),
            Some("deny"),
            "{command:?} is allowed: {output}"
        );
    }
    let output = bash("git status")?;
    assert_eq!(
        rewritten(&output).as_deref(),
        Some("rtk git status"),
        "RTK's rewrite replaces the command: {output}"
    );
    let output = bash("fixture deny")?;
    assert_eq!(
        output.get("permissionDecision").and_then(Value::as_str),
        Some("deny"),
        "an RTK pipeline denial denies the call: {output}"
    );
    assert_eq!(
        output
            .get("permissionDecisionReason")
            .and_then(Value::as_str),
        Some("fixture pipeline denied"),
        "with RTK's message: {output}"
    );
    Ok(())
}

/// A before-tool delivery of `session` in `source`'s own payload keys.
fn fifo_delivery(
    hub: &Hub,
    source: &'static str,
    hook_type: &'static str,
    session: &str,
) -> Delivery {
    let input = if source == "agy" {
        json!({
            "conversationId": EXTERNAL,
            "workspacePaths": [hub.project_dir],
            "machine_id": HUB,
            "toolCall": {"name": "view_file", "args": {"file_path": "README.md"}},
        })
    } else {
        let mut input = tool("Glob", hub);
        input["hook_event_name"] = json!(hook_type);
        input
    };
    let delivery = Delivery::claude(hook_type, EpochScope::Local, input)
        .source(source)
        .header(session);
    if source == "agy" {
        delivery.envelope(AGY_ENVELOPE)
    } else {
        delivery
    }
}

#[test]
fn agy_current_write_checks_every_target_at_the_native_door() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "agy", PROJECT)?;
    let task = "27270000-0000-4000-8000-000000000001";
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "INSERT INTO tasks (id, project_id, seq_num, title, claimed_by_session_id)
         VALUES ($1::text::uuid, $2::text::uuid, 1, 'Claimed', $3::text::uuid)",
        &[&task, &PROJECT, &SESSION],
    )?;
    admin.execute(
        "INSERT INTO session_variables (session_id, variables)
         VALUES ($1::text::uuid, $2::text::jsonb)",
        &[
            &SESSION,
            &json!({"claimed_tasks": {task: "#1"}}).to_string(),
        ],
    )?;
    let guard = "fixture-write-policy";
    seed_rule(
        &hub,
        guard,
        15,
        json!({
            "event": "before_tool",
            "when": "event.data.get('canonical_tool_kind') == 'write' and (not event.data.get('canonical_file_paths') or touches_docker_policy_path(event.data, tool_input))",
            "effects": [{"type": "block", "reason": "fixture write has a protected or unresolved target"}],
        }),
    )?;
    let frames = Arc::new(Frames::default());
    let worker = Arc::new(Mutex::new(Vec::new()));
    let passes = rule_pass(
        Arc::clone(&hub.pool),
        uuid(HUB)?,
        PolicySeams {
            hub_paths: Some(HubPathFacts {
                home: hub.home.clone(),
                gobby_home: hub.home.join(".gobby"),
                claude_config_home: hub.home.join(".claude"),
                temp_dir: hub.home.join("scratch"),
                cwd: PathBuf::from(&hub.project_dir),
                environment: HostEnvironment::new([]),
            }),
            ..seams(&hub)
        },
    );
    let port = adapter_execution(context(&hub, &frames, &worker, passes.hook)?);

    let mut decisions = Vec::new();
    for (label, tool_name, mut args, refused) in [
        ("ordinary", "write_file", json!({"Path": "notes.rs"}), false),
        (
            "policy",
            "write_file",
            json!({"Path": format!("{}/Dockerfile", hub.project_dir)}),
            true,
        ),
        (
            "relative",
            "write_file",
            json!({"Path": "./Dockerfile"}),
            true,
        ),
        ("missing", "write_file", json!({}), true),
        ("empty", "write_file", json!({"Path": ""}), true),
        ("number", "write_file", json!({"Path": 3}), true),
        (
            "conflict",
            "write_file",
            json!({"Path": "Dockerfile", "TargetFile": "notes.rs"}),
            true,
        ),
        (
            "reverse-conflict",
            "write_file",
            json!({"Path": "notes.rs", "TargetFile": "Dockerfile"}),
            true,
        ),
        (
            "canonical-conflict",
            "write_file",
            json!({"Path": "Dockerfile", "file_path": "notes.rs"}),
            true,
        ),
        (
            "canonical-reverse-conflict",
            "write_file",
            json!({"Path": "notes.rs", "file_path": "Dockerfile"}),
            true,
        ),
        (
            "multi",
            "write_file",
            json!({"Path": "notes.rs", "file_paths": ["Dockerfile", "other.rs"]}),
            true,
        ),
        (
            "legacy",
            "write_to_file",
            json!({"TargetFile": "notes.rs"}),
            false,
        ),
        (
            "edit",
            "edit_file",
            json!({"Path": "agy-check.txt", "Target": "beta", "Replacement": "gamma"}),
            false,
        ),
        (
            "edit-protected-path",
            "edit_file",
            json!({"Path": "Dockerfile", "Target": "beta", "Replacement": "gamma"}),
            true,
        ),
        (
            "edit-missing-path",
            "edit_file",
            json!({"Target": "beta", "Replacement": "gamma"}),
            true,
        ),
        (
            "edit-protected-secondary-path",
            "edit_file",
            json!({"Path": "notes.rs", "Target": "beta", "Replacement": "gamma", "file_paths": ["Dockerfile"]}),
            true,
        ),
    ] {
        if tool_name != "edit_file" {
            args["Content"] = json!("fixture");
        }
        let input = json!({
            "conversationId": EXTERNAL,
            "workspacePaths": [hub.project_dir],
            "machine_id": HUB,
            "toolCall": {"name": tool_name, "args": args},
        });
        let delivery = Delivery::claude("PreToolUse", EpochScope::Local, input)
            .source("agy")
            .header(SESSION)
            .envelope(&format!("{AGY_ENVELOPE}-{label}"));
        let outcome = run(&port, &delivery)?
            .map_err(|error| anyhow::anyhow!("{label} delivery failed: {error:?}"))?;
        let denied = outcome.response.get("decision").and_then(Value::as_str) == Some("deny");
        let guard_fired = outcome
            .response
            .get("reason")
            .and_then(Value::as_str)
            .is_some_and(|text| text.contains(guard));
        let matches = outcome.evaluated && denied == refused && guard_fired == refused;
        decisions.push((label, matches, refused, outcome.evaluated, outcome.response));
    }
    assert!(
        decisions.iter().all(|(_, matches, ..)| *matches),
        "(case, matched, expected denial, evaluated, response): {decisions:#?}"
    );
    Ok(())
}

/// Two project rules on every before-tool call: one writes the project name the pass read into
/// a session variable, one blocks Read.
fn seed_rules(hub: &Hub) -> Result<()> {
    for (name, priority, body) in [
        (
            "fixture-policy-variables",
            10,
            json!({"event": "before_tool", "effects": [
                {"type": "set_variable", "variable": "fixture_composed", "value": true},
                {"type": "set_variable", "variable": "fixture_project", "value": "{{ project.name }}"},
            ]}),
        ),
        (
            BLOCK_RULE,
            20,
            json!({"event": "before_tool", "effects": [
                {"type": "block", "tools": ["Read"], "reason": BLOCK_REASON},
            ]}),
        ),
    ] {
        seed_rule(hub, name, priority, body)?;
    }
    Ok(())
}

/// One enabled project rule.
fn seed_rule(hub: &Hub, name: &str, priority: i32, body: Value) -> Result<()> {
    seed_project_rule(hub, PROJECT, name, priority, body)
}

fn seed_project_rule(
    hub: &Hub,
    project: &str,
    name: &str,
    priority: i32,
    body: Value,
) -> Result<()> {
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "INSERT INTO rule_definitions
             (id, name, priority, definition_json, enabled, tags, project_id)
         VALUES (gen_random_uuid(), $1, $2, $3::text::jsonb, true, '[\"default\"]'::jsonb,
             $4::text::uuid)",
        &[&name, &priority, &body.to_string(), &project],
    )?;
    Ok(())
}

fn tool(name: &str, hub: &Hub) -> Value {
    json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "PreToolUse",
        "tool_name": name,
        "tool_input": {"file_path": "README.md", "pattern": "*.md"},
    })
}

fn context(
    hub: &Hub,
    frames: &Arc<Frames>,
    worker: &Arc<Mutex<Vec<(&'static str, Value)>>>,
    pass: RulePass,
) -> Result<FamilyContext> {
    context_with_config(
        hub,
        frames,
        worker,
        pass,
        config_channel(ConfigEpoch::unpublished()),
    )
}

fn context_with_config(
    hub: &Hub,
    frames: &Arc<Frames>,
    worker: &Arc<Mutex<Vec<(&'static str, Value)>>>,
    pass: RulePass,
    config: (Arc<ConfigEpochPublisher>, watch::Receiver<ConfigEpoch>),
) -> Result<FamilyContext> {
    context_with_lanes(hub, frames, worker, pass, config, None)
}

/// [`context`] with the production receipt store over the hub pool, so a bound delivery that
/// names its envelope gets a receipt, and with `tools` as the lanes' tools, so the calls a pass
/// queues run on them.
fn context_with_receipts(
    hub: &Hub,
    pass: RulePass,
    tools: &NativeToolsSlot,
) -> Result<FamilyContext> {
    let receipts = receipt_store(Arc::clone(&hub.pool));
    context_parts(
        hub,
        &Arc::default(),
        &Arc::default(),
        pass,
        config_channel(ConfigEpoch::unpublished()),
        (None, Some(tools.clone()), Some(receipts)),
    )
}

/// [`context_with_config`] with the lane parts `lanes` replaces.
fn context_with_lanes(
    hub: &Hub,
    frames: &Arc<Frames>,
    worker: &Arc<Mutex<Vec<(&'static str, Value)>>>,
    pass: RulePass,
    config: (Arc<ConfigEpochPublisher>, watch::Receiver<ConfigEpoch>),
    lanes: Option<Arc<dyn LaneOverrides>>,
) -> Result<FamilyContext> {
    context_parts(hub, frames, worker, pass, config, (lanes, None, None))
}

/// [`context`] whose lanes call through `tools`, as serve's lanes share the pass's native tools:
/// a call a pass queues for after it reaches them through the lanes.
fn context_with_tools(
    hub: &Hub,
    frames: &Arc<Frames>,
    worker: &Arc<Mutex<Vec<(&'static str, Value)>>>,
    pass: RulePass,
    tools: NativeToolsSlot,
) -> Result<FamilyContext> {
    context_parts(
        hub,
        frames,
        worker,
        pass,
        config_channel(ConfigEpoch::unpublished()),
        (None, Some(tools), None),
    )
}

/// The lane parts: replaced lanes, the lanes' tools, and a receipt store. With a receipt store
/// the context also carries the tools, as serve's does for a delivery that gets a receipt.
type LaneParts = (
    Option<Arc<dyn LaneOverrides>>,
    Option<NativeToolsSlot>,
    Option<ReceiptStore>,
);

fn context_parts(
    hub: &Hub,
    frames: &Arc<Frames>,
    worker: &Arc<Mutex<Vec<(&'static str, Value)>>>,
    pass: RulePass,
    (config_publisher, config): (Arc<ConfigEpochPublisher>, watch::Receiver<ConfigEpoch>),
    (lanes, tools, receipts): LaneParts,
) -> Result<FamilyContext> {
    let mut extensions = ContextExtensions::new();
    extensions.insert(pass);
    extensions.insert(session_codex_observations(None));
    extensions.insert(hub.transcripts.clone());
    extensions.insert(CwdMarkerCheckouts(Checkouts::new(admitted)));
    let mut handles = lane_handles(&hub.pool, &hub.transcripts, &hub.home, uuid(HUB)?);
    if let Some(tools) = tools {
        handles.tools = Arc::new(tools.clone());
        if let Some(receipts) = receipts {
            extensions.insert(receipts);
            extensions.insert(tools);
        }
    }
    if let Some(lanes) = lanes {
        extensions.insert(Lanes::build(handles.clone(), Some(lanes)));
    }
    extensions.insert(handles);
    let calls = Arc::clone(worker);
    extensions.insert(StatusWorker(Arc::new(move |op, params| {
        if let Ok(mut calls) = calls.lock() {
            calls.push((op, params));
        }
    })));
    Ok(FamilyContext::new(ContextParts {
        publisher: Arc::clone(frames) as Arc<dyn FramePublisher>,
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(&hub.pool)),
        config,
        home: hub.home.clone(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions,
    }))
}

fn run(
    port: &AdapterExecutionPort,
    delivery: &Delivery,
) -> Result<Result<AdapterOutcome, gobby_ingress::adapter_execution::AdapterExecutionError>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    Ok(runtime.block_on(port.0.execute(delivery.admitted())))
}

fn session_variables(hub: &Hub) -> Result<Map<String, Value>> {
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let row = admin
        .query_opt(
            "SELECT variables FROM session_variables WHERE session_id = $1::text::uuid",
            &[&SESSION],
        )?
        .context("the pass stored the session's variables")?;
    let variables: Value = row.try_get(0)?;
    variables
        .as_object()
        .cloned()
        .context("session variables are an object")
}

fn block_rows(hub: &Hub) -> Result<Vec<(String, String)>> {
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let rows = admin.query(
        "SELECT rule_id, result FROM workflow_audit_log
          WHERE session_id = $1::text::uuid AND result = 'block' ORDER BY id",
        &[&SESSION],
    )?;
    rows.iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect()
}

/// A config receiver whose epoch is never published: the rule config keeps its defaults.
fn unconfigured() -> watch::Receiver<ConfigEpoch> {
    config_channel(ConfigEpoch::unpublished()).1
}

fn seams(hub: &Hub) -> PolicySeams {
    seams_with_config(hub, unconfigured())
}

fn seams_with_config(hub: &Hub, config: watch::Receiver<ConfigEpoch>) -> PolicySeams {
    PolicySeams {
        hub_paths: None,
        proxies: Arc::new(NoProxies),
        observer_host: ObserverHost {
            user_home: hub.home.clone(),
            archive_dir: hub.home.join("fixture-transcript-archive"),
            transcript_permits: Arc::clone(hub.transcripts.permits()),
            config,
            native_failures: Default::default(),
        },
        registrations: Arc::new(NoRegistrations),
        helpers: Arc::new(NoHelpers),
        runs: Arc::new(NoRuns),
        pending_tool_contexts: Arc::new(NotPending),
        activation: Arc::new(UnboundActivation),
        inline_tools: NativeToolsSlot::default(),
        composer: None,
    }
}

/// No hook holds a pending tool context.
struct NotPending;

impl PendingToolContexts for NotPending {
    fn has_pending<'a>(
        &'a self,
        _: SessionSource,
        _: Uuid,
        _: &'a Map<String, Value>,
    ) -> BoxFut<'a, Result<bool, DriverError>> {
        Box::pin(async { Ok(false) })
    }
}

/// The proxy hooks the pass runs inside its session's FIFO slot: each run is an entry and
/// leaves the input unchanged. With `hold` set, the next run takes `hold` and waits for
/// `release`. Each entry signals `entered`.
#[derive(Default)]
struct Gate {
    entries: AtomicUsize,
    entered: Notify,
    hold: AtomicBool,
    release: Notify,
}

impl ProxyHooks for Gate {
    fn run<'a>(
        &'a self,
        _hooks: &'a [DeferredProxyHook],
        _data: &'a Map<String, Value>,
        _context: ProxyContext<'a>,
    ) -> BoxFut<'a, Result<ProxyResult, DriverError>> {
        Box::pin(async move {
            self.entries.fetch_add(1, Ordering::SeqCst);
            self.entered.notify_one();
            if self.hold.swap(false, Ordering::SeqCst) {
                self.release.notified().await;
            }
            Ok(ProxyResult::Unchanged)
        })
    }
}

/// The frames published to the broker.
#[derive(Default)]
struct Frames(Mutex<Vec<String>>);

impl Frames {
    fn take(&self) -> Vec<String> {
        self.0
            .lock()
            .map(|mut frames| std::mem::take(&mut *frames))
            .unwrap_or_default()
    }
}

impl FramePublisher for Frames {
    fn publish_frames(&self, _filter: &Value, frames: Vec<String>) -> Result<(), PublishRefused> {
        self.0.lock().map_err(|_| PublishRefused)?.extend(frames);
        Ok(())
    }
}

struct NoProxies;

impl ProxyHooks for NoProxies {
    fn run<'a>(
        &'a self,
        _hooks: &'a [DeferredProxyHook],
        _data: &'a Map<String, Value>,
        _context: ProxyContext<'a>,
    ) -> BoxFut<'a, Result<ProxyResult, DriverError>> {
        Box::pin(async { Ok(ProxyResult::Unchanged) })
    }
}

struct NoRegistrations;

impl ToolRegistrations for NoRegistrations {
    fn is_read_only<'a>(&'a self, _: &'a str, _: &'a str) -> QueryFuture<'a, bool> {
        Box::pin(async { Ok(false) })
    }
}

impl RegisteredTools for NoRegistrations {
    fn tool_classes(&self) -> ToolClassPolicy {
        ToolClassPolicy::default()
    }
}

struct NoHelpers;

impl HelperHost for NoHelpers {
    fn has_function(&self, _: &str) -> bool {
        false
    }

    fn rule_now(&self) -> Result<chrono::DateTime<Utc>, HelperError> {
        Ok(Utc::now())
    }

    fn call<'a>(&'a self, _: HelperContext<'a>, _: &'a str, _: Args) -> HelperFuture<'a> {
        Box::pin(async { Err(HelperError::Seam) })
    }
}

/// The caller's definition reads: one fixed definition for every read.
struct OneDefinition(DefinitionRecord);

impl AgentDefinitions for OneDefinition {
    fn session_definition<'a>(
        &'a mut self,
        _: &'a str,
    ) -> QueryFuture<'a, Option<DefinitionRecord>> {
        Box::pin(async { Ok(Some(self.0.clone())) })
    }

    fn named_definition<'a>(
        &'a mut self,
        _: &'a str,
        _: Option<&'a str>,
    ) -> QueryFuture<'a, Option<Result<DefinitionRecord, InvalidDefinition>>> {
        Box::pin(async { Ok(Some(Ok(self.0.clone()))) })
    }
}

/// Definition reads that cannot be served.
struct UnavailableDefinitions;

impl AgentDefinitions for UnavailableDefinitions {
    fn session_definition<'a>(
        &'a mut self,
        _: &'a str,
    ) -> QueryFuture<'a, Option<DefinitionRecord>> {
        Box::pin(async { Err(HelperError::UnavailableReader) })
    }

    fn named_definition<'a>(
        &'a mut self,
        _: &'a str,
        _: Option<&'a str>,
    ) -> QueryFuture<'a, Option<Result<DefinitionRecord, InvalidDefinition>>> {
        Box::pin(async { Err(HelperError::UnavailableReader) })
    }
}

struct NoRuns;

impl RunTermination for NoRuns {
    fn fail<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }
}

/// `Path.resolve(strict=False)` of a root that may not exist on this host.
fn resolved(path: &str) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path))
}

/// Each hub input is a link to a real directory, so a root kept as given differs from the
/// same root resolved.
#[cfg(unix)]
#[test]
fn path_host_is_filled_from_hub_facts() -> Result<()> {
    let scratch = tempfile::tempdir()?;
    let base = std::fs::canonicalize(scratch.path())?;
    let linked = |name: &str| -> Result<(PathBuf, PathBuf)> {
        let real = base.join(format!("{name}-real"));
        std::fs::create_dir(&real)?;
        let given = base.join(name);
        std::os::unix::fs::symlink(&real, &given)?;
        Ok((given, real))
    };
    let (home, home_real) = linked("home")?;
    let (gobby_home, gobby_real) = linked("gobby")?;
    let (claude, claude_real) = linked("claude")?;
    let (temp, temp_real) = linked("temp")?;
    let environment = HostEnvironment::new([("HOME".to_owned(), home.display().to_string())]);
    let host = path_host(HubPathFacts {
        home: home.clone(),
        gobby_home: gobby_home.clone(),
        claude_config_home: claude.clone(),
        temp_dir: temp.clone(),
        cwd: base.clone(),
        environment: environment.clone(),
    });

    assert_eq!(host.resolved_home, home_real, "Path.home().resolve()");
    let temp_roots: BTreeSet<PathBuf> = host.temp_roots.iter().cloned().collect();
    assert_eq!(
        temp_roots,
        BTreeSet::from([temp_real, resolved("/tmp"), resolved("/private/tmp")]),
        "_temp_scratchpad_roots(), each resolved"
    );
    let transcript_roots: BTreeSet<&str> =
        host.transcript_roots.iter().map(String::as_str).collect();
    let expected = [
        claude.join("projects"),
        claude_real.join("projects"),
        home.join(".claude/projects"),
        home_real.join(".claude/projects"),
    ];
    assert_eq!(
        transcript_roots,
        expected
            .iter()
            .map(|root| root.to_str().expect("utf-8 root"))
            .collect::<BTreeSet<_>>(),
        "each transcript root as given and as its realpath"
    );
    assert_eq!(
        host.workspaces_root,
        Some(gobby_home.join("agents_workspaces")),
        "workspaces_root()"
    );
    assert_eq!(
        host.environment, environment,
        "the hub process's environment"
    );
    let credential_roots: BTreeSet<PathBuf> = host.credential_roots.iter().cloned().collect();
    assert_eq!(
        credential_roots,
        BTreeSet::from([
            gobby_real.clone(),
            home_real.join(".gobby"),
            gobby_home.clone(),
            home.join(".gobby"),
        ]),
        "get_gobby_home() and home/.gobby, each resolved and absolute"
    );
    let provider_dirs: Vec<(&str, &str)> = host
        .plan_provider_dirs
        .iter()
        .map(|(name, directory)| (name.as_str(), directory.as_str()))
        .collect();
    assert_eq!(
        provider_dirs, PROVIDER_USER_DIRECTORIES,
        "every provider, registry order"
    );
    assert_eq!(host.plan_temp_root, Some(temp), "tempfile.gettempdir()");
    assert_eq!(host.plan_project_path, None, "a per-hook fact");
    assert_eq!(host.plan_canonical_file_path, None, "a per-hook fact");

    let cwd = base.to_str().expect("utf-8 scratch");
    let credential_read = |path: &Path| -> Result<serde_json::Value> {
        let positional = [json!({"tool_name": "Read"}), json!({"file_path": path})]
            .iter()
            .map(|value| Native::from_json(value).map_err(|error| anyhow!("{error:?}")))
            .collect::<Result<Vec<_>>>()?;
        let args = Args {
            positional,
            keywords: Vec::new(),
        };
        let local = LocalCheckout::default();
        let mut node = UnboundCheckoutBackend;
        let mut reads = CheckoutReads::new(EpochScope::Local, cwd, &local, &mut node);
        helpers::call_path_helper(
            &mut reads,
            &host,
            &mut NativeCompiler,
            "credential_file_access",
            &args,
        )
        .context("credential_file_access is bound")?
        .map(|value| value.to_json())
        .map_err(|error| anyhow!("{error:?}"))
    };
    assert_eq!(
        credential_read(&gobby_home.join("bootstrap.yaml"))?,
        json!(true),
        "a read under a credential root is protected"
    );
    assert_eq!(
        credential_read(&base.join("notes/plan.txt"))?,
        json!(false),
        "an ordinary read outside the roots is not"
    );
    Ok(())
}

#[path = "hooks_policy_store.rs"]
mod store;

#[path = "hooks_policy_activation.rs"]
mod activation;
