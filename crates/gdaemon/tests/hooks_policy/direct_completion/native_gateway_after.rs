//! Exercise the gateway's after phase with the real hook policy and a scripted worker.

use std::sync::atomic::{AtomicUsize, Ordering};

use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolServer};
use gobby_ingress::adapter_execution::AdapterExecutionPort;
use gobby_workflows::evidence::tool_errors::extract_target_key;

use super::*;
use crate::hooks_policy::stored_step;

const READY: &str = "fixture_ready";
const FAILURE: &str = "fixture execution failed";
const PENDING_NOTICE: &str = "enforce_pending_step_transition_notice";

struct OutcomeTool {
    calls: Arc<AtomicUsize>,
    failure: bool,
}

impl ToolFamily for OutcomeTool {
    fn server(&self) -> ToolServer {
        let calls = Arc::clone(&self.calls);
        let failure = self.failure;
        ToolServer::new(
            MCP_SERVER,
            "Synthetic gateway outcome fixture",
            vec![ToolDefinition::from_input_schema(
                GATEWAY_TOOL,
                "Return the outcome and canonical arguments",
                json!({"type": "object", "properties": {"label": {"type": "string"}}}),
                move |_: ToolContext, arguments: Value| {
                    calls.fetch_add(1, Ordering::Relaxed);
                    async move {
                        Ok(if failure {
                            json!({"success": false, "error": FAILURE, "arguments": arguments})
                        } else {
                            json!({"success": true, "arguments": arguments})
                        })
                    }
                },
            )],
        )
    }
}

struct Harness {
    hub: Hub,
    port: AdapterExecutionPort,
    policy: Arc<dyn PreDispatch>,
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
        let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
        let port = adapter_execution(context(&hub, &frames, &hooks, passes.hook)?);
        Ok(Self {
            hub,
            port,
            policy: passes.gateway,
        })
    }

    fn seed_step(&self) -> Result<()> {
        let mut admin = connect_readwrite_without_grant(self.hub.database.url())?;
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
                    "input_updates": {"arguments": {"label": "after"}}}],
            }),
        )
    }

    fn call(&self, bearer_session: &str, label: &str, failure: bool) -> Result<Executed> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let _entered = runtime.enter();
        let worker = Worker::new(vec![after_reply(Some(false))]);
        let sessions = Arc::new(RewriteProbe {
            pool: Arc::clone(&self.hub.pool),
            completion: Mutex::new(None),
        });
        let invocations = Arc::new(AtomicUsize::new(0));
        let registry = ToolRegistry::new(vec![Box::new(OutcomeTool {
            calls: Arc::clone(&invocations),
            failure,
        })])?;
        let table = BackendTable::new(
            [(ToolKey::new(MCP_SERVER, GATEWAY_TOOL), Backend::Native)],
            Some(Arc::clone(&self.policy)),
        )?;
        let completion = Arc::new(Completion::new(worker.handle(), Arc::clone(&self.hub.pool)));
        let native = NativeTools::new(registry, table, sessions.clone())
            .with_post_dispatch(completion as Arc<dyn PostDispatch>);
        let entry = CallEntry::new(Arc::new(native), Arc::new(Registry::new()), sessions);
        let inbound = bearer(bearer_session);
        let arguments = Map::from_iter([("label".into(), json!(label))]);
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
    assert_eq!(
        harness.cli_after("after")?,
        (false, true),
        "final shape cannot consume the caller's mark"
    );
    assert_eq!(
        harness.cli_after("before")?,
        (true, true),
        "the original caller shape consumes the mark"
    );
    assert_eq!(
        harness.cli_after("before")?,
        (false, true),
        "the second identical CLI AfterTool is processed ordinarily"
    );
    assert_eq!(stored_step(&harness.hub)?.as_deref(), Some("ready"));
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
    assert_eq!(
        harness.cli_after("after")?,
        (false, true),
        "the refusal left zero consumable marks"
    );
    Ok(())
}
