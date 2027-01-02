//! The terminal denial of a rewritten call. The rewrite's recheck runs the same agent and step
//! checks as the first pass (core.py:746-781), so its third identical refusal ends the session's
//! autonomous run once, after the refusal's count is stored
//! (tests/workflows/engine/test_enforcement_terminal_denial.py).

use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, ensure};
use gobby_core::family::{ConfigEpoch, Extensions, config_channel};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_execution::RulePass;
use gobby_daemon::front_door::hook_runtime::hook_extensions::{
    HookExtensionInputs, hook_extensions,
};
use gobby_daemon::front_door::hook_runtime::observer_host::ObserverHost;
use gobby_daemon::front_door::hook_runtime::policy::{
    PolicySeams, RunTerminationSlot, adapter_execution, rule_pass,
};
use gobby_daemon::mcp::registry_hook::NativeToolsSlot;
use gobby_ingress::adapter_execution::AdapterExecutionPort;
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::engine::hub_enforcement::RunTermination;
use serde_json::{Value, json};

use super::{GATE, MCP_SERVER, context, run, seams, seed_rule};
use crate::hook_execution::{Delivery, EXTERNAL, HUB, Hub, Logs, PROJECT, SESSION, uuid};

/// The session that spawned the run under test.
const PARENT: &str = "22222222-3333-4444-8555-666666666670";
const RUN: &str = "22222222-3333-4444-8555-666666666671";
const ALLOWED: &str = "fixture-allowed";
const BLOCKED: &str = "fixture-blocked";

/// The original call is admitted; the rule rewrites it to a target the step blocks, through a
/// permission response, as `rewrite_input` only reaches the call's `arguments`. The recheck
/// runs only behind a deferred proxy hook (core.py:704-788), so the rule defers one, which the
/// default seam leaves unchanged. The recheck refuses each delivery, and only the third identical
/// refusal ends the run: once, with the third count already stored.
#[test]
fn rewritten_calls_third_refusal_ends_the_run_once() -> Result<()> {
    let hub = seeded_hub()?;
    seed_rule(
        &hub,
        "fixture-rewrite-to-blocked",
        10,
        json!({"event": "before_tool", "effects": [
            {"type": "set_permission_response", "input_updates": {"tool_name": BLOCKED}},
            {"type": "proxy_hook", "handler": GATE},
        ]}),
    )?;
    let runs = Arc::new(Endings::new(&hub));

    let decisions = deliver(&hub, Arc::clone(&runs) as Arc<dyn RunTermination>, 2)?;
    assert_eq!(
        decisions,
        ["deny", "deny"],
        "the recheck refuses the rewrite"
    );
    assert_eq!(runs.seen(), [], "two refusals end nothing");

    let third = deliver(&hub, Arc::clone(&runs) as Arc<dyn RunTermination>, 1)?;
    assert_eq!(third, ["deny"], "the third rewrite is refused too");
    assert_eq!(
        runs.seen(),
        [Ending {
            run_id: RUN.to_owned(),
            error: format!(
                "Agent run blocked after 3 identical enforcement denials: workflow=fixture-seat, \
                 step=work, rule=step-mcp-tool-block, target=mcp:{MCP_SERVER}:{BLOCKED}"
            ),
            count: Some(3),
        }],
        "the third refusal ends the run once, after its count is stored"
    );
    Ok(())
}

/// Control: the same deferred proxy hook without the rewrite admits the call each time and ends
/// nothing.
#[test]
fn unrewritten_call_is_admitted_and_ends_nothing() -> Result<()> {
    let hub = seeded_hub()?;
    seed_rule(
        &hub,
        "fixture-proxy-only",
        10,
        json!({"event": "before_tool", "effects": [{"type": "proxy_hook", "handler": GATE}]}),
    )?;
    let runs = Arc::new(Endings::new(&hub));

    let decisions = deliver(&hub, Arc::clone(&runs) as Arc<dyn RunTermination>, 3)?;
    assert_eq!(decisions, ["allow"; 3], "the original call is admitted");
    assert_eq!(runs.seen(), [], "an admitted call ends nothing");
    Ok(())
}

/// Until TERM-HOST binds a run ender (#26036), the door carries an empty slot. It fails
/// closed: the third and fourth identical refusals still refuse, every refusal's count is stored,
/// the run stays active, and the run gets one fixed log line that names nothing from the call.
#[test]
fn unbound_run_termination_keeps_refusing_and_leaves_the_run_active() -> Result<()> {
    let hub = seeded_hub()?;
    seed_rule(
        &hub,
        "fixture-rewrite-to-blocked",
        10,
        json!({"event": "before_tool", "effects": [
            {"type": "set_permission_response", "input_updates": {"tool_name": BLOCKED}},
            {"type": "proxy_hook", "handler": GATE},
        ]}),
    )?;
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let decisions = tracing::subscriber::with_default(subscriber, || {
        deliver(&hub, Arc::new(RunTerminationSlot::default()), 4)
    })?;

    assert_eq!(
        decisions, ["deny"; 4],
        "the third and fourth refusals still refuse"
    );
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let status: String = admin
        .query_one(
            "SELECT status FROM agent_runs WHERE id = $1::text::uuid",
            &[&RUN],
        )?
        .get(0);
    assert_eq!(status, "running", "the unbound ender leaves the run active");
    let count: Option<i64> = admin
        .query_one(
            "SELECT max(value::bigint) FROM agent_step_instances,
                 jsonb_each_text(variables -> '_enforcement_denial_counts' -> 'counts')",
            &[],
        )?
        .get(0);
    assert_eq!(count, Some(4), "every refusal's count is stored");

    let lines = logs.lines();
    let unbound: Vec<&String> = lines
        .iter()
        .filter(|line| line.contains("agent run termination is not bound"))
        .collect();
    assert_eq!(unbound.len(), 1, "one fixed line for the run: {lines:?}");
    assert!(unbound[0].contains(RUN), "the line names the run");
    for secret in [BLOCKED, ALLOWED, MCP_SERVER, SESSION, EXTERNAL, PARENT] {
        let leaked: Vec<&String> = lines.iter().filter(|line| line.contains(secret)).collect();
        assert!(
            leaked.is_empty(),
            "no log line carries {secret}: {leaked:?}"
        );
    }
    Ok(())
}

/// The door's pass ends runs through the slot that `hook_extensions` publishes, so an ender bound
/// after the door was built gets the third refusal. The first binding stays.
#[test]
fn an_ender_bound_after_the_door_was_built_ends_the_run() -> Result<()> {
    let hub = seeded_hub()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let mut extensions = Extensions::new();
    extensions.insert(hub.transcripts.clone());
    let inputs = HookExtensionInputs {
        pool: Arc::clone(&hub.pool),
        hub: uuid(HUB)?,
        home: hub.home.clone(),
        user_home: Some(hub.home.clone()),
        environment: Vec::new(),
        observer: ObserverHost {
            user_home: hub.home.clone(),
            archive_dir: hub.home.join("fixture-transcript-archive"),
            transcript_permits: Arc::clone(hub.transcripts.permits()),
            config,
            native_failures: Default::default(),
        },
        tools: NativeToolsSlot::default(),
        coordinator: Arc::new(SessionCoordinator::default()),
    };
    let _door = runtime.block_on(hook_extensions(inputs, &mut extensions));
    // A pooled connection stays tied to this runtime, which would leave it idle.
    drop(runtime);
    let pass = extensions.get::<RulePass>().context("the door's pass")?;
    let pass = RulePass {
        driver: Arc::clone(&pass.driver),
        tools: Arc::clone(&pass.tools),
        activation: Arc::clone(&pass.activation),
        composer: pass.composer.clone(),
    };
    let port = adapter_execution(context(&hub, &Arc::default(), &Arc::default(), pass)?);
    assert_eq!(decisions(&hub, &port, BLOCKED, 2)?, ["deny", "deny"]);

    let slot = extensions
        .get::<RunTerminationSlot>()
        .context("the door publishes its run ender's slot")?;
    let (first, second) = (Arc::new(Endings::new(&hub)), Arc::new(Endings::new(&hub)));
    slot.fill(Arc::clone(&first) as Arc<dyn RunTermination>);
    slot.fill(Arc::clone(&second) as Arc<dyn RunTermination>);
    assert_eq!(decisions(&hub, &port, BLOCKED, 1)?, ["deny"]);

    let ended: Vec<_> = first
        .seen()
        .into_iter()
        .map(|ending| (ending.run_id, ending.count))
        .collect();
    assert_eq!(ended, [(RUN.to_owned(), Some(3))]);
    assert_eq!(second.seen(), [], "a later binding changes nothing");
    Ok(())
}

/// A hub whose session runs as a spawned, autonomous run on a step that blocks one MCP target.
fn seeded_hub() -> Result<Hub> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    hub.session(PARENT, "fixture-parent", HUB, "claude", PROJECT)?;
    let snapshot = json!({"steps": [
        {"name": "work", "blocked_mcp_tools": [format!("{MCP_SERVER}:{BLOCKED}")]},
    ]});
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "INSERT INTO agent_step_instances (id, session_id, agent_name, current_step, snapshot_json)
         VALUES (gen_random_uuid(), $1::text::uuid, 'fixture-seat', 'work', $2::text::jsonb)",
        &[&SESSION, &snapshot.to_string()],
    )?;
    admin.execute(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider,
                                 prompt, status)
         VALUES ($1::text::uuid, $2::text::uuid, $3::text::uuid, $4::text::uuid, 'claude', 'synthetic',
                 'running')",
        &[&RUN, &HUB, &PARENT, &SESSION],
    )?;
    Ok(hub)
}

/// Delivers the original call `times` times through the composed pass, ending runs through
/// `runs`, and gives each permission decision ("allow" when the response carries none).
fn deliver(hub: &Hub, runs: Arc<dyn RunTermination>, times: usize) -> Result<Vec<String>> {
    let passes = rule_pass(
        Arc::clone(&hub.pool),
        uuid(HUB)?,
        PolicySeams { runs, ..seams(hub) },
    );
    let port = adapter_execution(context(hub, &Arc::default(), &Arc::default(), passes.hook)?);
    decisions(hub, &port, ALLOWED, times)
}

/// Delivers a call of `tool` `times` times and gives each permission decision.
fn decisions(
    hub: &Hub,
    port: &AdapterExecutionPort,
    tool: &str,
    times: usize,
) -> Result<Vec<String>> {
    let call = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "PreToolUse",
        "tool_name": "mcp__gobby__call_tool",
        "tool_input": {"server_name": MCP_SERVER, "tool_name": tool, "arguments": {}},
    });
    (0..times)
        .map(|_| {
            let delivery =
                Delivery::claude("pre-tool-use", EpochScope::Local, call.clone()).header(SESSION);
            let outcome = run(port, &delivery)?
                .map_err(|error| anyhow!("the call delivery failed: {error:?}"))?;
            ensure!(outcome.evaluated, "the composed pass evaluated the call");
            Ok(outcome
                .response
                .get("hookSpecificOutput")
                .and_then(|output| output.get("permissionDecision"))
                .and_then(Value::as_str)
                .unwrap_or("allow")
                .to_owned())
        })
        .collect::<Result<_>>()
        .context("deliver the call")
}

/// A run's ending as it was asked for, with the highest denial count stored at that moment.
#[derive(Clone, Debug, PartialEq)]
struct Ending {
    run_id: String,
    error: String,
    count: Option<i64>,
}

/// Records each run ending, reading the stored count on its own connection.
struct Endings {
    pool: Arc<Pool>,
    seen: Mutex<Vec<Ending>>,
}

impl Endings {
    fn new(hub: &Hub) -> Self {
        Self {
            pool: Arc::clone(&hub.pool),
            seen: Mutex::new(Vec::new()),
        }
    }

    fn seen(&self) -> Vec<Ending> {
        self.seen.lock().expect("read the endings").clone()
    }
}

impl RunTermination for Endings {
    fn fail<'a>(&'a self, run_id: &'a str, error: &'a str) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(async move {
            let client = self.pool.get().await.expect("an observer connection");
            let count: Option<i64> = client
                .query_one(
                    "SELECT max(value::bigint) FROM agent_step_instances,
                         jsonb_each_text(variables -> '_enforcement_denial_counts' -> 'counts')",
                    &[],
                )
                .await
                .expect("read the stored count")
                .get(0);
            self.seen.lock().expect("record the ending").push(Ending {
                run_id: run_id.to_owned(),
                error: error.to_owned(),
                count,
            });
            Ok(())
        })
    }
}
