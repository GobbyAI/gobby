//! The hook door's rule pass composed from the hub's own services: its rule source, driver
//! store and lifecycle over the run database, and the session status sink. The seams with no
//! production owner yet are test fixtures here and nowhere else.

use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, ensure};
use chrono::Utc;
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions as ContextExtensions, FamilyContext,
    FramePublisher, PublishRefused, config_channel,
};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_execution::CwdMarkerCheckouts;
use gobby_daemon::front_door::hook_runtime::policy::{
    PolicySeams, adapter_execution, rule_pass, status_sink,
};
use gobby_ingress::adapter_execution::{AdapterExecutionPort, AdapterOutcome};
use gobby_sessions::StatusWorker;
use gobby_sessions::events::{StatusEffects, StatusTransition};
use gobby_workflows::condition::rule_queries::{
    AgentDefinitions, DefinitionRecord, InvalidDefinition, QueryFuture,
};
use gobby_workflows::condition::{Args, HelperError, HelperFuture};
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::engine::hub_enforcement::{RunTermination, ToolRegistrations};
use gobby_workflows::engine::lifecycle::{ProxyHooks, ProxyResult};
use gobby_workflows::engine::observers::{
    ContextConfig, ObserverReads, Read, SessionRow, TaskLink, TaskRow, VariableMutator,
};
use gobby_workflows::engine::pass::{DeferredProxyHook, HelperContext, HelperHost};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::hook_execution::{
    Checkouts, Delivery, EXTERNAL, HUB, Hub, PROJECT, SESSION, admitted, uuid,
};

const BLOCK_RULE: &str = "fixture-policy-block-read";
const BLOCK_REASON: &str = "reading is closed by a synthetic rule";
const WORKER_OP: &str = "communications.session_status_transition";

#[test]
fn rule_pass_is_composed_from_real_services() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    seed_rules(&hub)?;
    let frames = Arc::new(Frames::default());
    let worker = Arc::new(Mutex::new(Vec::<(&'static str, Value)>::new()));
    let context = context(&hub, &frames, &worker)?;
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

/// Two project rules on every before-tool call: one writes the project name the pass read into
/// a session variable, one blocks Read.
fn seed_rules(hub: &Hub) -> Result<()> {
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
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
        admin.execute(
            "INSERT INTO rule_definitions
                 (id, name, priority, definition_json, enabled, tags, project_id)
             VALUES (gen_random_uuid(), $1, $2, $3::text::jsonb, true, '[\"default\"]'::jsonb,
                 $4::text::uuid)",
            &[&name, &priority, &body.to_string(), &PROJECT],
        )?;
    }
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
) -> Result<FamilyContext> {
    let mut extensions = ContextExtensions::new();
    let pass = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams());
    assert_eq!(
        pass.tool_classes,
        ToolClassPolicy::default(),
        "no tool class source is bound yet"
    );
    extensions.insert(pass);
    extensions.insert(hub.transcripts.clone());
    extensions.insert(CwdMarkerCheckouts(Checkouts::new(admitted)));
    let calls = Arc::clone(worker);
    extensions.insert(StatusWorker(Arc::new(move |op, params| {
        if let Ok(mut calls) = calls.lock() {
            calls.push((op, params));
        }
    })));
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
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

fn seams() -> PolicySeams {
    PolicySeams {
        proxies: Arc::new(NoProxies),
        observer_reads: Arc::new(NoObserverReads),
        registrations: Arc::new(NoRegistrations),
        helpers: Arc::new(NoHelpers),
        definitions: Arc::new(|| Box::new(NoDefinitions)),
        runs: Arc::new(NoRuns),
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
    ) -> BoxFut<'a, Result<ProxyResult, DriverError>> {
        Box::pin(async { Ok(ProxyResult::Unchanged) })
    }
}

struct NoObserverReads;

fn unread<'a, T: Send + 'a>() -> BoxFut<'a, Read<T>> {
    Box::pin(async { Read::Unavailable })
}

impl ObserverReads for NoObserverReads {
    fn session<'a>(&'a self, _: Uuid) -> BoxFut<'a, Read<SessionRow>> {
        unread()
    }
    fn terminal_live<'a>(&'a self, _: Uuid) -> BoxFut<'a, Read<bool>> {
        unread()
    }
    fn transcript<'a>(&'a self, _: &'a str, _: Option<u64>) -> BoxFut<'a, Read<String>> {
        unread()
    }
    fn context_config(&self) -> Option<ContextConfig> {
        None
    }
    fn tdd_skill(&self) -> Option<String> {
        None
    }
    fn mutate_variables<'a>(
        &'a self,
        _: Uuid,
        _: &'a [&'a str],
        _: VariableMutator<'a>,
    ) -> BoxFut<'a, Read<()>> {
        unread()
    }
    fn variable_subset<'a>(
        &'a self,
        _: Uuid,
        _: &'a [&'a str],
    ) -> BoxFut<'a, Read<Map<String, Value>>> {
        unread()
    }
    fn task<'a>(&'a self, _: &'a str) -> BoxFut<'a, Read<TaskRow>> {
        unread()
    }
    fn task_by_ref<'a>(&'a self, _: Option<&'a str>, _: &'a str) -> BoxFut<'a, Read<TaskRow>> {
        unread()
    }
    fn checkout_root<'a>(&'a self, _: &'a str) -> BoxFut<'a, Read<String>> {
        unread()
    }
    fn claimed_tasks_of<'a>(&'a self, _: Uuid) -> BoxFut<'a, Read<Vec<TaskRow>>> {
        unread()
    }
    fn session_task_links<'a>(&'a self, _: Uuid) -> BoxFut<'a, Read<Vec<TaskLink>>> {
        unread()
    }
    fn is_ancestor<'a>(&'a self, _: Uuid, _: Uuid) -> BoxFut<'a, Read<bool>> {
        unread()
    }
    fn claim_task<'a>(&'a self, _: &'a str, _: Uuid, _: bool) -> BoxFut<'a, Read<()>> {
        unread()
    }
    fn link_task<'a>(&'a self, _: Uuid, _: &'a str, _: &'a str) -> BoxFut<'a, Read<()>> {
        unread()
    }
}

struct NoRegistrations;

impl ToolRegistrations for NoRegistrations {
    fn is_read_only<'a>(&'a self, _: &'a str, _: &'a str) -> QueryFuture<'a, bool> {
        Box::pin(async { Ok(false) })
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

struct NoDefinitions;

impl AgentDefinitions for NoDefinitions {
    fn session_definition<'a>(
        &'a mut self,
        _: &'a str,
    ) -> QueryFuture<'a, Option<DefinitionRecord>> {
        Box::pin(async { Ok(None) })
    }

    fn named_definition<'a>(
        &'a mut self,
        _: &'a str,
        _: Option<&'a str>,
    ) -> QueryFuture<'a, Option<Result<DefinitionRecord, InvalidDefinition>>> {
        Box::pin(async { Ok(None) })
    }
}

struct NoRuns;

impl RunTermination for NoRuns {
    fn fail<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(async { Ok(()) })
    }
}
