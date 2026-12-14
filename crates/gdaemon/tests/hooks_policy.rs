//! The hook door's rule pass composed from the hub's own services: its rule source, driver
//! store and lifecycle over the run database, and the session status sink. The seams with no
//! production owner yet are test fixtures here and nowhere else.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, ensure};
use chrono::Utc;
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions as ContextExtensions, FamilyContext,
    FramePublisher, PublishRefused, config_channel,
};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_execution::{CwdMarkerCheckouts, UnboundCheckoutBackend};
use gobby_daemon::front_door::hook_runtime::helper_queries::HookRuleHelperQueries;
use gobby_daemon::front_door::hook_runtime::path_host::{HubPathFacts, path_host};
use gobby_daemon::front_door::hook_runtime::policy::{
    PolicySeams, adapter_execution, rule_pass, status_sink,
};
use gobby_daemon::hook_rule_queries::HookRuleSessionQueries;
use gobby_ingress::adapter_execution::{AdapterExecutionPort, AdapterOutcome};
use gobby_sessions::StatusWorker;
use gobby_sessions::events::{StatusEffects, StatusTransition};
use gobby_sessions::ports::ProjectScope;
use gobby_workflows::condition::helpers::sessions::HelperQueries;
use gobby_workflows::condition::helpers::{self, read_path_patterns::HostEnvironment};
use gobby_workflows::condition::regex_specs::NativeCompiler;
use gobby_workflows::condition::rule_queries::{
    AgentDefinitions, DefinitionRecord, InvalidDefinition, QueryFuture, SessionQueries, SessionRole,
};
use gobby_workflows::condition::value::Value as Native;
use gobby_workflows::condition::{Args, HelperError, HelperFuture};
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::engine::hub_enforcement::{RunTermination, ToolRegistrations};
use gobby_workflows::engine::lifecycle::{ProxyHooks, ProxyResult};
use gobby_workflows::engine::observers::{
    ContextConfig, ObserverRead, ObserverReads, SessionRow, TaskLink, TaskRow, VariableMutator,
};
use gobby_workflows::engine::pass::{DeferredProxyHook, HelperContext, HelperHost};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::normalize::PROVIDER_USER_DIRECTORIES;
use gobby_workflows::seams::{CheckoutReads, LocalCheckout};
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
            queries.live_terminal(SESSION).await,
            Err(HelperError::UnavailableReader),
            "a read the session owner does not serve stays unavailable"
        );
    });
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

fn unread<'a, T: Send + 'a>() -> BoxFut<'a, ObserverRead<T>> {
    Box::pin(async { ObserverRead::Unavailable })
}

impl ObserverReads for NoObserverReads {
    fn session<'a>(&'a self, _: Uuid) -> BoxFut<'a, ObserverRead<SessionRow>> {
        unread()
    }
    fn terminal_live<'a>(&'a self, _: Uuid) -> BoxFut<'a, ObserverRead<bool>> {
        unread()
    }
    fn transcript<'a>(&'a self, _: &'a str, _: Option<u64>) -> BoxFut<'a, ObserverRead<String>> {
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
    ) -> BoxFut<'a, ObserverRead<()>> {
        unread()
    }
    fn variable_subset<'a>(
        &'a self,
        _: Uuid,
        _: &'a [&'a str],
    ) -> BoxFut<'a, ObserverRead<Map<String, Value>>> {
        unread()
    }
    fn task<'a>(&'a self, _: &'a str) -> BoxFut<'a, ObserverRead<TaskRow>> {
        unread()
    }
    fn task_by_ref<'a>(
        &'a self,
        _: Option<&'a str>,
        _: &'a str,
    ) -> BoxFut<'a, ObserverRead<TaskRow>> {
        unread()
    }
    fn checkout_root<'a>(&'a self, _: &'a str) -> BoxFut<'a, ObserverRead<String>> {
        unread()
    }
    fn claimed_tasks_of<'a>(&'a self, _: Uuid) -> BoxFut<'a, ObserverRead<Vec<TaskRow>>> {
        unread()
    }
    fn session_task_links<'a>(&'a self, _: Uuid) -> BoxFut<'a, ObserverRead<Vec<TaskLink>>> {
        unread()
    }
    fn is_ancestor<'a>(&'a self, _: Uuid, _: Uuid) -> BoxFut<'a, ObserverRead<bool>> {
        unread()
    }
    fn claim_task<'a>(&'a self, _: &'a str, _: Uuid, _: bool) -> BoxFut<'a, ObserverRead<()>> {
        unread()
    }
    fn link_task<'a>(&'a self, _: Uuid, _: &'a str, _: &'a str) -> BoxFut<'a, ObserverRead<()>> {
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
