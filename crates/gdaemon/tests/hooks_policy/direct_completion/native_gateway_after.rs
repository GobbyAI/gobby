//! Exercise the gateway's after phase with the real hook policy and a scripted worker.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::{Json, Router, routing::post};
use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::hook_execution::RulePass;
use gobby_daemon::front_door::hook_runtime::gateway_slot::GatewaySlot;
use gobby_daemon::front_door::hook_runtime::policy::{PolicySeams, RulePasses};
use gobby_daemon::front_door::internal_call::InternalCaller;
use gobby_daemon::front_door::{FrontDoorState, auth::AuthState, compare::CompareLog};
use gobby_daemon::mcp::caller_sessions::HubCallerSessions;
use gobby_daemon::mcp::cancel::RestEntryCall;
use gobby_daemon::mcp::compare::CompareBackend;
use gobby_daemon::mcp::compat_client::{COMPAT_CALL_PATH, CompatClient};
use gobby_daemon::mcp::dispatch::{CallContext, PolicyError, PolicyOutcome};
use gobby_daemon::mcp::intercept::CallerSessions;
use gobby_daemon::mcp::preflight::Served;
use gobby_daemon::mcp::registry_hook::NativeToolsSlot;
use gobby_daemon::mcp::serve_proxy;
use gobby_ingress::adapter_execution::AdapterExecutionPort;
use gobby_ingress::pending_tool_context::ContextScope;
use gobby_workflows::event::{HookEventType, SessionSource};
use gobby_workflows::evidence::tool_errors::extract_target_key;

use super::*;
use crate::hook_execution::OWNER;
use crate::hooks_policy::inline_mcp::{NATIVE_TOOL, SUCCEEDED, SeenLog, recorded_tools};
use crate::hooks_policy::pending_contexts::{evaluate, provider_event};
use crate::hooks_policy::run_successor::{self, Break, FOREIGN_RUN, run_claims};
use crate::hooks_policy::stored_step;

#[path = "native_gateway_after/operator.rs"]
mod operator;

const READY: &str = "fixture_ready";
const FAILURE: &str = "fixture execution failed";
const PENDING_NOTICE: &str = "enforce_pending_step_transition_notice";
const PROXY_TOOL: &str = "fixture_proxy_only";

struct OutcomeTool {
    calls: Arc<AtomicUsize>,
    failure: bool,
    observed: Arc<tokio::sync::Notify>,
    change: Option<SessionChange>,
}

#[derive(Clone)]
struct SessionChange {
    pool: Arc<Pool>,
    update: &'static str,
}

impl SessionChange {
    async fn apply(self) -> Result<()> {
        let client = self.pool.get().await?;
        let changed = client.execute(self.update, &[&SESSION]).await?;
        anyhow::ensure!(
            changed == 1,
            "expected one fixture session update, got {changed}"
        );
        Ok(())
    }
}

impl ToolFamily for OutcomeTool {
    fn server(&self) -> ToolServer {
        let calls = Arc::clone(&self.calls);
        let observed = Arc::clone(&self.observed);
        let change = self.change.clone();
        let read_only = change.is_none();
        let failure = self.failure;
        ToolServer::new(
            MCP_SERVER,
            "Synthetic gateway outcome fixture",
            vec![
                ToolDefinition::from_input_schema(
                    GATEWAY_TOOL,
                    "Return the outcome and canonical arguments",
                    json!({"type": "object", "properties": {"label": {"type": "string"}}}),
                    move |_: ToolContext, arguments: Value| {
                        calls.fetch_add(1, Ordering::Relaxed);
                        observed.notify_one();
                        let change = change.clone();
                        async move {
                            if let Some(change) = change {
                                change.apply().await.map_err(|error| ToolError::Failed {
                                    code: "FIXTURE_SESSION_UPDATE".into(),
                                    message: format!("{error:#}"),
                                })?;
                            }
                            Ok(if failure {
                                json!({"success": false, "error": FAILURE, "arguments": arguments})
                            } else {
                                json!({"success": true, "arguments": arguments})
                            })
                        }
                    },
                )
                .read_only(read_only),
            ],
        )
    }
}

struct Harness {
    hub: Hub,
    port: AdapterExecutionPort,
    passes: RulePasses,
    gateway: Arc<GatewaySlot>,
    /// Where a rule's own inline calls go. Empty until a row fills it.
    inline_tools: NativeToolsSlot,
}

impl Harness {
    fn new() -> Result<Self> {
        let hub = Hub::new(Some(HUB))?;
        hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
        seed_empty_session_variables(&hub)?;
        seed_rule(
            &hub,
            "fixture-native-after-duplicate",
            10,
            json!({"event": "after_tool",
                "when": "event.metadata.get('_mcp_proxy_duplicate_after_tool') == True",
                "effects": [{"type": "set_variable", "variable": DUPLICATE, "value": true}],
            }),
        )?;
        seed_rule(
            &hub,
            "fixture-native-after-evaluated",
            11,
            json!({"event": "after_tool",
                "effects": [{"type": "set_variable", "variable": EVALUATED, "value": true}],
            }),
        )?;
        let frames = Arc::new(Frames::default());
        let hooks = Arc::new(Mutex::new(Vec::new()));
        let inline_tools = NativeToolsSlot::default();
        let passes = rule_pass(
            Arc::clone(&hub.pool),
            uuid(HUB)?,
            PolicySeams {
                inline_tools: inline_tools.clone(),
                ..seams(&hub)
            },
        );
        let gateway = Arc::new(GatewaySlot::default());
        passes.bind_gateway(&gateway);
        let port = adapter_execution(context(
            &hub,
            &frames,
            &hooks,
            RulePass {
                driver: Arc::clone(&passes.hook.driver),
                tools: Arc::clone(&passes.hook.tools),
                activation: Arc::clone(&passes.hook.activation),
                composer: passes.hook.composer.clone(),
            },
        )?);
        Ok(Self {
            hub,
            port,
            passes,
            gateway,
            inline_tools,
        })
    }

    fn mark_count(&self) -> Result<usize> {
        Ok(self.passes.direct_completion_count(ContextScope {
            machine: uuid(HUB)?,
            project: uuid(PROJECT)?,
            session: uuid(SESSION)?,
            source: SessionSource::Claude,
        }))
    }

    fn seed_step(&self) -> Result<()> {
        Self::seed_step_in(&self.hub)?;
        Self::store_empty_block_lists(&self.hub)
    }

    /// The bound activation answers Ok and stores nothing, so the seed stores the block lists
    /// that an activated session holds.
    fn store_empty_block_lists(hub: &Hub) -> Result<()> {
        connect_readwrite_without_grant(hub.database.url())?.execute(
            r#"UPDATE session_variables
               SET variables = variables
                   || '{"_agent_blocked_tools": [], "_agent_blocked_mcp_tools": []}'::jsonb
               WHERE session_id = $1::text::uuid"#,
            &[&SESSION],
        )?;
        Ok(())
    }

    fn seed_step_in(hub: &Hub) -> Result<()> {
        let mut admin = connect_readwrite_without_grant(hub.database.url())?;
        const PARENT: &str = "22222222-3333-4444-8555-6666666666f1";
        hub.session(PARENT, "fixture-after-parent", HUB, "claude", PROJECT)?;
        admin.execute(
            "WITH run AS (
                 INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider, prompt, status)
                 VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3::text::uuid, 'claude', 'fixture', 'running')
                 RETURNING id
             )
             UPDATE sessions SET agent_run_id = run.id FROM run WHERE sessions.id = $3::text::uuid",
            &[&HUB, &PARENT, &SESSION],
        )?;
        let snapshot = json!({"steps": [
            {"name": "collecting", "on_mcp_success": [
                {"server": MCP_SERVER, "tool": GATEWAY_TOOL, "action": "set_variable",
                 "variable": READY, "value": true}
            ], "transitions": [{"to": "ready", "when": "vars.fixture_ready == True"}]},
            {"name": "ready", "status_message": "Fixture ready"},
        ]});
        let variables = json!({
            "is_spawned_agent": true,
            "consecutive_tool_blocks": 2,
            "_last_blocked_tool": "fixture-tool",
            "tool_block_pending": true,
        });
        admin.execute(
            "UPDATE session_variables SET variables = $2::text::jsonb WHERE session_id = $1::text::uuid",
            &[&SESSION, &variables.to_string()],
        )?;
        admin.execute(
            "INSERT INTO agent_step_instances (id, session_id, agent_name, current_step, snapshot_json)
             VALUES (gen_random_uuid(), $1::text::uuid, 'fixture-seat', 'collecting', $2::text::jsonb)",
            &[&SESSION, &snapshot.to_string()],
        )?;
        Ok(())
    }

    fn rewrite_label(&self) -> Result<()> {
        seed_rule(
            &self.hub,
            "fixture-native-after-rewrite",
            20,
            json!({"event": "before_tool",
                "when": "event.metadata.get('_mcp_proxy_direct_before_tool') == True",
                "effects": [{"type": "rewrite_input",
                    "input_updates": {"label": "after"}}],
            }),
        )
    }

    fn call(&self, bearer_session: &str, label: &str, failure: bool) -> Result<Executed> {
        self.call_as(
            &bearer(bearer_session),
            label,
            failure,
            Arc::clone(&self.gateway),
            None,
        )
    }

    fn call_as(
        &self,
        inbound: &axum::http::request::Parts,
        label: &str,
        failure: bool,
        gateway: Arc<GatewaySlot>,
        update: Option<&'static str>,
    ) -> Result<Executed> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let _entered = runtime.enter();
        let worker = Worker::new(vec![after_reply(Some(true))]);
        let sessions = Arc::new(HubCallerSessions::new(Arc::clone(&self.hub.pool)));
        let invocations = Arc::new(AtomicUsize::new(0));
        let registry = ToolRegistry::new(vec![Box::new(OutcomeTool {
            calls: Arc::clone(&invocations),
            failure,
            observed: Arc::default(),
            change: update.map(|update| SessionChange {
                pool: Arc::clone(&self.hub.pool),
                update,
            }),
        })])?;
        let table = BackendTable::new(
            [(ToolKey::new(MCP_SERVER, GATEWAY_TOOL), Backend::Native)],
            Some(Arc::clone(&self.passes.gateway)),
        )?;
        let completion = Arc::new(
            Completion::new(worker.handle(), Arc::clone(&self.hub.pool))
                .with_native_after(Some(gateway)),
        );
        let native = NativeTools::new(registry, table, sessions.clone())
            .with_post_dispatch(completion as Arc<dyn PostDispatch>);
        let entry = CallEntry::new(Arc::new(native), Arc::new(Registry::new()), self.upstream())
            .with_metrics_pool(Arc::clone(&self.hub.pool));
        let arguments = Map::from_iter([("label".into(), json!(label))]);
        let result = runtime
            .block_on(entry.call(EntryCall {
                inbound,
                scope: None,
                call_id: None,
                session_ref: SESSION,
                project: Some(PROJECT),
                call: CanonicalCall {
                    server: MCP_SERVER.into(),
                    tool: GATEWAY_TOOL.into(),
                    arguments,
                },
            }))
            .context("resolve the fixture caller")?;
        Ok(Executed {
            result,
            invocations: invocations.load(Ordering::Relaxed),
            phases: worker.phases(),
        })
    }

    fn upstream(&self) -> Arc<RewriteProbe> {
        Arc::new(RewriteProbe {
            pool: Arc::clone(&self.hub.pool),
            completion: Mutex::new(None),
        })
    }

    fn cli_after(&self, label: &str) -> Result<(bool, bool)> {
        connect_readwrite_without_grant(self.hub.database.url())?.execute(
            "UPDATE session_variables SET variables = variables - $2::text - $3::text
             WHERE session_id = $1::text::uuid",
            &[&SESSION, &DUPLICATE, &EVALUATED],
        )?;
        let after = cli_delivery(
            &self.hub,
            false,
            "post-tool-use",
            "PostToolUse",
            &json!({"label": label}),
        );
        run(&self.port, &after.header(SESSION))?
            .map_err(|error| anyhow!("the fixture CLI after phase was unavailable: {error:?}"))?;
        let variables = session_variables(&self.hub)?;
        Ok((
            variables.contains_key(DUPLICATE),
            variables.contains_key(EVALUATED),
        ))
    }
}

/// Preserve the real native decision's scope and cell while exercising the legacy
/// rewrite variant at the decided compatibility boundary.
struct TicketlessRewrite(Arc<dyn PreDispatch>);

impl PreDispatch for TicketlessRewrite {
    fn deadline(&self) -> Duration {
        self.0.deadline()
    }

    fn before<'a>(
        &'a self,
        context: &'a CallContext,
        call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async move {
            match self.0.before(context, call).await? {
                PolicyOutcome::Allow => Ok(PolicyOutcome::Rewrite {
                    server: call.server.clone(),
                    tool: PROXY_TOOL.into(),
                    arguments: call.arguments.clone(),
                }),
                outcome => Ok(outcome),
            }
        })
    }
}

#[derive(Clone, Copy, Debug)]
enum CompatCase {
    TicketlessRewrite,
    NativeRewrite,
    Proxy,
    Compare,
}

struct CompatObserved {
    result: Value,
    invocations: usize,
    endpoint_calls: usize,
    phases: Vec<String>,
}

async fn compat_case(harness: &Harness, case: CompatCase) -> Result<CompatObserved> {
    let invoked = Arc::new(AtomicUsize::new(0));
    let observed = Arc::new(tokio::sync::Notify::new());
    let sent = Arc::new(AtomicUsize::new(0));
    let endpoint_calls = Arc::clone(&sent);
    let router = Router::new().route(
        COMPAT_CALL_PATH,
        post(move |Json(call): Json<Value>| {
            let endpoint_calls = Arc::clone(&endpoint_calls);
            async move {
                endpoint_calls.fetch_add(1, Ordering::Relaxed);
                Json(json!({
                    "dispatched": true,
                    "server_name": call["server_name"], "tool_name": call["tool_name"],
                    "arguments": call["arguments"], "effective_session_id": SESSION,
                    "project_id": PROJECT, "result_type": "dict",
                    "result": {"success": true, "endpoint": true},
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let endpoint = tokio::spawn(async move { axum::serve(listener, router).await });
    let auth = Arc::new(AuthState::new(
        "fixture-secret".into(),
        None,
        Default::default(),
    )?);
    let client = CompatClient::new(
        InternalCaller::new(FrontDoorState::new(addr, BackendState::Down, auth)),
        1024 * 1024,
        2,
    );
    let mut preflight = preflight_allow();
    preflight["ticket"] = json!("fixture-ticket");
    let worker = Worker::new(vec![preflight, after_reply(Some(true))]);
    let proxy = serve_proxy(worker.handle(), client);
    let (backend, policy): (_, Option<Arc<dyn PreDispatch>>) = match case {
        CompatCase::TicketlessRewrite => (
            Backend::Native,
            Some(Arc::new(TicketlessRewrite(Arc::clone(
                &harness.passes.gateway,
            )))),
        ),
        CompatCase::NativeRewrite => (Backend::Native, Some(Arc::clone(&harness.passes.gateway))),
        CompatCase::Proxy => (Backend::Proxy, None),
        CompatCase::Compare => (Backend::Compare, None),
    };
    let registry = ToolRegistry::new(vec![Box::new(OutcomeTool {
        calls: Arc::clone(&invoked),
        failure: false,
        observed: Arc::clone(&observed),
        change: None,
    })])?;
    let table = BackendTable::new([(ToolKey::new(MCP_SERVER, GATEWAY_TOOL), backend)], policy)?;
    let sessions = Arc::new(HubCallerSessions::new(Arc::clone(&harness.hub.pool)));
    let completion = Completion::new(worker.handle(), Arc::clone(&harness.hub.pool))
        .with_native_after(Some(Arc::clone(&harness.gateway)));
    let home = tempfile::tempdir()?;
    let tools = NativeTools::new(registry, table, sessions.clone())
        .with_post_dispatch(Arc::new(completion))
        .with_proxy(proxy)
        .with_compare(CompareBackend::new(Arc::new(CompareLog::open(
            home.path(),
        )?)));
    let entry = CallEntry::new(
        Arc::new(tools),
        Arc::new(Registry::new()),
        harness.upstream(),
    );
    let inbound = bearer(SESSION);
    let context = sessions
        .resolve(&inbound, SESSION, Some(PROJECT))
        .await
        .context("resolve fixture caller")?;
    let result = entry
        .call_rest(RestEntryCall {
            inbound: &inbound,
            scope: None,
            call_id: None,
            context,
            served: Served::RestCall,
            pass_runs: true,
            offload: false,
            cli_internal: false,
            intent: None,
            timeout: None,
            body: &json!({}),
            caller_server: MCP_SERVER.into(),
            call: CanonicalCall {
                server: MCP_SERVER.into(),
                tool: GATEWAY_TOOL.into(),
                arguments: Map::from_iter([("label".into(), json!("after"))]),
            },
        })
        .await
        .result;
    if matches!(case, CompatCase::Compare) {
        tokio::time::timeout(Duration::from_secs(2), observed.notified())
            .await
            .context("execute the native Compare shadow")?;
    }
    endpoint.abort();
    Ok(CompatObserved {
        result,
        invocations: invoked.load(Ordering::Relaxed),
        endpoint_calls: sent.load(Ordering::Relaxed),
        phases: worker.phases(),
    })
}

struct Executed {
    result: Value,
    invocations: usize,
    phases: Vec<String>,
}

#[test]
fn native_after_routes_only_actual_native_dispatch() -> Result<()> {
    let harness = Harness::new()?;
    harness.seed_step()?;
    let call = harness.call(SESSION, "after", false)?;
    assert_eq!(call.invocations, 1, "the native handler ran once");
    assert_eq!(call.result["arguments"], json!({"label": "after"}));
    assert!(
        call.phases.is_empty(),
        "the native after phase made a worker request: {:?}",
        call.phases
    );
    assert_eq!(
        session_variables(&harness.hub)?.get(EVALUATED),
        Some(&json!(true))
    );
    Ok(())
}

#[test]
fn proxy_and_compare_after_stay_on_the_worker() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    for case in [CompatCase::Proxy, CompatCase::Compare] {
        let harness = Harness::new()?;
        harness.seed_step()?;
        let call = runtime.block_on(compat_case(&harness, case))?;
        assert_eq!(call.result["endpoint"], true, "{case:?}");
        assert_eq!(call.endpoint_calls, 1, "{case:?}");
        assert_eq!(
            call.invocations,
            usize::from(matches!(case, CompatCase::Compare)),
            "{case:?}"
        );
        assert_eq!(call.phases, ["before", "after"], "{case:?}");
        assert_eq!(
            stored_step(&harness.hub)?.as_deref(),
            Some("collecting"),
            "{case:?}"
        );
        let variables = session_variables(&harness.hub)?;
        assert!(!variables.contains_key(EVALUATED), "{case:?}");
        assert!(!variables.contains_key("open_tool_errors"), "{case:?}");
        assert_eq!(harness.mark_count()?, 0, "{case:?}");
        assert_eq!(harness.cli_after("after")?, (false, true), "{case:?}");
    }
    Ok(())
}

#[test]
fn rewrites_to_proxy_without_worker_admission_refuse_before_dispatch() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    for case in [CompatCase::TicketlessRewrite, CompatCase::NativeRewrite] {
        let harness = Harness::new()?;
        harness.seed_step()?;
        if matches!(case, CompatCase::NativeRewrite) {
            seed_rule(
                &harness.hub,
                "fixture-native-after-rename",
                20,
                json!({"event": "before_tool",
                    "when": "event.metadata.get('_mcp_proxy_direct_before_tool') == True",
                    "effects": [{"type": "set_permission_response", "input_updates": {"tool_name": PROXY_TOOL}}],
                }),
            )?;
        }
        let call = runtime.block_on(compat_case(&harness, case))?;
        assert_eq!(
            call.result["error"], "policy evaluation refused",
            "{case:?}"
        );
        assert_eq!(call.endpoint_calls, 0, "{case:?}");
        assert_eq!(call.invocations, 0, "{case:?}");
        assert!(call.phases.is_empty(), "{case:?}");
        assert_eq!(
            stored_step(&harness.hub)?.as_deref(),
            Some("collecting"),
            "{case:?}"
        );
        let variables = session_variables(&harness.hub)?;
        assert!(!variables.contains_key(EVALUATED), "{case:?}");
        assert!(!variables.contains_key("open_tool_errors"), "{case:?}");
        assert_eq!(harness.mark_count()?, 0, "{case:?}");
        assert_eq!(harness.cli_after("after")?, (false, true), "{case:?}");
    }
    Ok(())
}

#[test]
fn native_after_completes_step_once() -> Result<()> {
    let harness = Harness::new()?;
    harness.seed_step()?;
    harness.rewrite_label()?;
    let call = harness.call(SESSION, "before", false)?;
    assert_eq!(call.result["arguments"], json!({"label": "after"}));
    assert_eq!(
        stored_step(&harness.hub)?.as_deref(),
        Some("ready"),
        "gateway after phase transitions the step"
    );
    let variables = session_variables(&harness.hub)?;
    assert_eq!(variables.get("consecutive_tool_blocks"), Some(&json!(0)));
    assert_eq!(variables.get("_last_blocked_tool"), Some(&json!("")));
    assert_eq!(variables.get("tool_block_pending"), Some(&json!(false)));
    let notice = variables.get(PENDING_NOTICE).and_then(Value::as_array);
    assert_eq!(
        notice.map(Vec::len),
        Some(1),
        "queue one transition notice for the CLI"
    );
    let row = connect_readwrite_without_grant(harness.hub.database.url())?.query_one(
        "SELECT variables FROM agent_step_instances WHERE session_id = $1::text::uuid",
        &[&SESSION],
    )?;
    let step_variables: Value = row.try_get(0)?;
    assert_eq!(step_variables[READY], json!(true));
    assert_eq!(harness.mark_count()?, 1);
    assert_eq!(
        harness.cli_after("after")?,
        (false, true),
        "final shape cannot consume the caller's mark"
    );
    assert_eq!(harness.mark_count()?, 1);
    assert_eq!(
        harness.cli_after("before")?,
        (true, true),
        "the original caller shape consumes the mark"
    );
    assert_eq!(harness.mark_count()?, 0);
    assert_eq!(
        harness.cli_after("before")?,
        (false, true),
        "the second identical CLI AfterTool is processed ordinarily"
    );
    assert_eq!(stored_step(&harness.hub)?.as_deref(), Some("ready"));
    Ok(())
}

/// The gateway's own after pass keeps the provider's pending call and an earlier completion
/// mark: both wait for the provider's own after-tool.
#[test]
fn a_direct_after_pass_leaves_the_providers_call_and_mark() -> Result<()> {
    let harness = Harness::new()?;
    harness.seed_step()?;
    harness.call(SESSION, "a", false)?;
    assert_eq!(harness.mark_count()?, 1);
    let input = json!({
        "server_name": MCP_SERVER, "tool_name": GATEWAY_TOOL, "arguments": {"label": "a"},
    });
    let call = json!({
        "tool_name": "mcp__gobby__call_tool", "tool_use_id": "one", "tool_input": input,
    });
    let driver = &*harness.passes.hook.driver;
    let event = |event_type, data| provider_event(SessionSource::Claude, event_type, data);
    evaluate(
        driver,
        SESSION,
        event(HookEventType::BeforeTool, call.clone()),
    )?;

    let mut direct = event(HookEventType::AfterTool, call);
    direct
        .metadata
        .insert("_mcp_proxy_direct_after_tool".into(), json!(true));
    let direct = evaluate(driver, SESSION, direct)?;
    assert_eq!(
        direct.metadata.get("_mcp_proxy_duplicate_after_tool"),
        None,
        "the gateway's own pass is no duplicate"
    );
    assert_eq!(harness.mark_count()?, 1);

    let after = evaluate(
        driver,
        SESSION,
        event(
            HookEventType::AfterTool,
            json!({"tool_name": "mcp__gobby__call_tool", "tool_use_id": "one"}),
        ),
    )?;
    assert_eq!(after.data.get("tool_input"), Some(&input));
    assert_eq!(
        after.metadata.get("_mcp_proxy_duplicate_after_tool"),
        Some(&json!(true)),
        "the restored arguments match the mark"
    );
    assert_eq!(harness.mark_count()?, 0);
    Ok(())
}

#[test]
fn native_after_tracks_executed_outcomes() -> Result<()> {
    let harness = Harness::new()?;
    harness.rewrite_label()?;
    let call = harness.call(SESSION, "before", true)?;
    assert_eq!(call.invocations, 1, "the error is an executed result");
    assert_eq!(call.result["error"], FAILURE);
    let variables = session_variables(&harness.hub)?;
    let errors = variables
        .get("open_tool_errors")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    assert_eq!(errors.len(), 1, "the executed failure opens one error");
    let final_target = extract_target_key(
        &Map::from_iter([("tool_name".into(), json!(GATEWAY_TOOL))]),
        &Map::from_iter([("label".into(), json!("after"))]),
    );
    assert_eq!(errors[0]["tool"], format!("{MCP_SERVER}/{GATEWAY_TOOL}"));
    assert_eq!(errors[0]["target_key"], final_target);
    assert_eq!(errors[0]["count"], 1);
    assert_eq!(harness.call(SESSION, "before", false)?.invocations, 1);
    let variables = session_variables(&harness.hub)?;
    assert!(
        variables
            .get("open_tool_errors")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
    );
    Ok(())
}

#[test]
fn native_after_refuses_missing_dispatch_authority() -> Result<()> {
    let harness = Harness::new()?;
    harness.seed_step()?;
    let call = harness.call(FOREIGN_SESSION, "after", false)?;
    assert_eq!(
        call.invocations, 0,
        "a caller without authority for the session cannot dispatch the armed native leg"
    );
    assert!(
        call.phases.is_empty(),
        "the refusal does not invoke the worker"
    );
    assert_eq!(
        stored_step(&harness.hub)?.as_deref(),
        Some("collecting"),
        "the refusal does not complete a step"
    );
    assert_eq!(harness.mark_count()?, 0);
    let unbound = harness.call_as(
        &bearer(SESSION),
        "after",
        false,
        Arc::new(GatewaySlot::default()),
        None,
    )?;
    assert_eq!(unbound.result["error"], "policy evaluation unavailable");
    assert_eq!(unbound.invocations, 0);
    assert!(unbound.phases.is_empty());
    assert_eq!(stored_step(&harness.hub)?.as_deref(), Some("collecting"));
    assert_eq!(harness.mark_count()?, 0);
    assert_eq!(
        harness.cli_after("after")?,
        (false, true),
        "the refusal left zero consumable marks"
    );
    Ok(())
}

#[test]
fn native_dispatch_preserves_verified_browser_calls_without_marks() -> Result<()> {
    let harness = Harness::new()?;
    let (mut inbound, ()) = Request::new(()).into_parts();
    inbound
        .extensions
        .insert(Admission::Admitted(Caller::Browser {
            user_id: "fixture-browser-user".into(),
        }));
    inbound
        .extensions
        .insert(VerifiedCredential::BrowserCookie("fixture-cookie".into()));
    let call = harness.call_as(
        &inbound,
        "browser",
        false,
        Arc::clone(&harness.gateway),
        None,
    )?;
    assert_eq!(call.result["arguments"], json!({"label": "browser"}));
    assert_eq!(call.invocations, 1);
    assert_eq!(call.phases, ["after"]);
    assert_eq!(harness.mark_count()?, 0);
    assert_eq!(harness.cli_after("browser")?, (false, true));
    Ok(())
}

#[test]
fn native_after_refuses_a_replaced_session_origin() -> Result<()> {
    let harness = Harness::new()?;
    harness.seed_step()?;
    let call = harness.call_as(
        &bearer(SESSION), "after", true, Arc::clone(&harness.gateway),
        Some("UPDATE sessions SET created_at = created_at + interval '1 second' WHERE id = $1::text::uuid"),
    )?;
    assert_eq!(call.invocations, 1);
    assert_eq!(
        call.result["error"], FAILURE,
        "the authorized handler's result stands"
    );
    assert!(call.phases.is_empty());
    assert_eq!(stored_step(&harness.hub)?.as_deref(), Some("collecting"));
    let variables = session_variables(&harness.hub)?;
    assert!(!variables.contains_key(EVALUATED));
    assert!(!variables.contains_key("open_tool_errors"));
    assert_eq!(harness.mark_count()?, 0);
    assert_eq!(harness.cli_after("after")?, (false, true));
    Ok(())
}

#[test]
fn native_after_accepts_the_same_session_after_terminalization() -> Result<()> {
    let harness = Harness::new()?;
    harness.seed_step()?;
    let call = harness.call_as(
        &bearer(SESSION),
        "after",
        false,
        Arc::clone(&harness.gateway),
        Some("UPDATE sessions SET status = 'expired' WHERE id = $1::text::uuid"),
    )?;
    assert_eq!(call.invocations, 1);
    assert_eq!(call.result["arguments"], json!({"label": "after"}));
    assert!(call.phases.is_empty());
    assert_eq!(
        session_variables(&harness.hub)?.get(EVALUATED),
        Some(&json!(true))
    );
    assert_eq!(stored_step(&harness.hub)?.as_deref(), Some("ready"));
    Ok(())
}

/// The admitted request of a verified run token naming `run`, minted for the session the
/// fixture session succeeded.
fn run_bearer(run: &str) -> axum::http::request::Parts {
    let (mut inbound, ()) = Request::new(()).into_parts();
    inbound
        .extensions
        .insert(Admission::Admitted(Caller::Agent(run_claims(run))));
    inbound.extensions.insert(VerifiedCredential::Bearer {
        authorization: HeaderValue::from_static("Bearer fixture-run-token"),
        bound: HeaderMap::new(),
    });
    inbound
}

/// #27171 gate 2 (FAIL at RED for the live successor). A cleared pane's run token speaks for
/// its run's recorded successor, so the gateway step is completed directly and leaves one
/// consumable mark. Each broken lineage term (a foreign pair, the run on another machine, a
/// finished run, a run the row does not name back) leaves none.
/// `native_after_completes_step_once` is the control: the row's own bearer marks it with the
/// same lineage recorded.
#[test]
fn a_run_successors_native_call_is_completed_directly_only_for_the_live_runs_recorded_successor()
-> Result<()> {
    let mut marked = Vec::new();
    for lineage in Break::ALL {
        let harness = Harness::new()?;
        harness.seed_step()?;
        let run = run_successor::seed(&harness.hub)?;
        let token = lineage.apply(&harness.hub, &run)?;
        harness.call_as(
            &run_bearer(&token),
            "after",
            false,
            Arc::clone(&harness.gateway),
            None,
        )?;
        if harness.mark_count()? == 1 {
            marked.push(lineage);
        }
    }
    assert_eq!(
        marked,
        [Break::None],
        "only the live run's recorded successor is completed directly"
    );
    Ok(())
}

/// An after-tool rule's own call runs as the session the caller's verified authority speaks
/// for. A caller that claims a run the stored session does not name makes no such call, as at
/// the hook door.
#[test]
fn an_after_rules_inline_call_runs_as_the_verified_caller() -> Result<()> {
    let harness = Harness::new()?;
    harness.seed_step()?;
    seed_rule(
        &harness.hub,
        "fixture-native-after-inline",
        12,
        json!({"event": "after_tool", "effects": [{
            "type": "mcp_call",
            "server": MCP_SERVER,
            "tool": NATIVE_TOOL,
            "arguments": {},
            "inject_result": true,
            "success_variable": SUCCEEDED,
        }]}),
    )?;
    let log = SeenLog::default();
    let tools = Arc::new(recorded_tools(&log)?);
    harness.inline_tools.fill(&tools);
    let callers = || -> Result<Vec<Option<ToolCaller>>> {
        let log = log
            .lock()
            .map_err(|_| anyhow!("the call log is poisoned"))?;
        Ok(log.iter().map(|call| call.context.caller.clone()).collect())
    };

    let mut foreign = run_claims(FOREIGN_RUN);
    foreign.session_id = SESSION.to_owned();
    let mut inbound = bearer(SESSION);
    inbound
        .extensions
        .insert(Admission::Admitted(Caller::Agent(foreign)));
    let gateway = Arc::clone(&harness.gateway);
    let refused = harness.call_as(&inbound, "after", false, gateway, None)?;
    assert_eq!(refused.invocations, 1, "the caller's own call still runs");
    let seen = callers()?;
    assert!(
        seen.is_empty(),
        "a foreign run makes no inline call: {seen:?}"
    );
    assert_eq!(session_variables(&harness.hub)?.get(SUCCEEDED), None);

    harness.call(SESSION, "after", false)?;
    let run: String = connect_readwrite_without_grant(harness.hub.database.url())?
        .query_one(
            "SELECT agent_run_id::text FROM sessions WHERE id = $1::text::uuid",
            &[&SESSION],
        )?
        .try_get(0)?;
    assert_eq!(
        callers()?,
        [Some(ToolCaller::Agent {
            session_id: SESSION.to_owned(),
            user_id: Some(OWNER.to_owned()),
            project_id: PROJECT.to_owned(),
            agent_run_id: Some(run),
        })]
    );
    assert_eq!(
        session_variables(&harness.hub)?.get(SUCCEEDED),
        Some(&json!(true))
    );

    // The handler moves the admitted session to another live run (`FOREIGN_RUN`), then to none.
    run_successor::seed(&harness.hub)?;
    for update in [
        "UPDATE sessions SET agent_run_id = '27171000-0000-4000-8000-000000000002'
         WHERE id = $1::text::uuid",
        "UPDATE sessions SET agent_run_id = NULL WHERE id = $1::text::uuid",
    ] {
        let gateway = Arc::clone(&harness.gateway);
        let moved = harness.call_as(&bearer(SESSION), "after", false, gateway, Some(update))?;
        assert_eq!(moved.invocations, 1);
        let seen = callers()?;
        assert_eq!(
            seen.len(),
            1,
            "a session whose run changed makes no inline call: {seen:?}"
        );
    }
    Ok(())
}
