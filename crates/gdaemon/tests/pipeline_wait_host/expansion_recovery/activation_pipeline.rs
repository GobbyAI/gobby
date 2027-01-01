use gobby_core::hook_ledger::EpochScope;
use gobby_core::mcp::{LauncherScope, ToolRegistry};
use gobby_daemon::expansion_runtime::tools::candidate_fragments;
use gobby_daemon::hook_fact_reads::HookFactReads;
use gobby_daemon::mcp::cancel::{CallEntry, Registry};
use gobby_daemon::mcp::intercept::NativeTools;
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_daemon::pipeline_host::{PipelineToolHost, PipelineWaitHost};
use gobby_pipelines::executions::ExecutionStatus;
use gobby_pipelines::executor::{
    ApprovalManager, BoxFuture, CommandRunner, ExecOutcome, ExecRequest, ExecuteRequest, Executor,
};
use gobby_pipelines::{model, render::StepRenderer};
use gobby_tasks::mcp::{OPS_SERVER, compose, expansion_candidate_fragments};
use gobby_tasks::write::claims::{Claim, ClaimMode, ClaimPath, claim_task};
use gobby_templates::decode_definition_yaml;
use gobby_workflows::engine::{FactReads, PathOwners};
use gobby_workflows::seams::{NodeCheckoutBackend, NodeReadError, NodeReply, NodeRequest};
use gobby_workflows::templates::Templates;

use super::super::tools::Allowing;
use super::*;
use crate::pipeline_tool_host::{
    CountingPolicy, Launchers, NoSessions, NoUpstream, api_key_launcher,
};

struct Model {
    release: Arc<Notify>,
    reply: String,
}

impl AiHost for Model {
    fn send(&self, _: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        Box::pin(async move {
            self.release.notified().await;
            Ok(HostResponse {
                status: axum::http::StatusCode::OK,
                headers: Default::default(),
                body: json!({"choices": [{"message": {"content": self.reply}}]})
                    .to_string()
                    .into(),
            })
        })
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("the synthetic endpoint must use the HTTP transport")
    }

    fn which(&self, _: &str) -> Option<PathBuf> {
        None
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

struct NoCommands;

impl CommandRunner for NoCommands {
    fn run(&self, _: ExecRequest) -> BoxFuture<'_, ExecOutcome> {
        panic!("the model expansion pipeline fixture must never execute a command")
    }
}

struct WaitForDelivery(Arc<Notify>);

impl CompletionRead for WaitForDelivery {
    fn read(&self, _: Uuid) -> BoxFut<'_, Result<DurableCompletion, CompletionUnread>> {
        Box::pin(async move {
            // CompletionWaiter registers before this read. Keep the read pending so the
            // first wait proves delivery, even when the durable row is already visible.
            self.0.notify_one();
            std::future::pending().await
        })
    }
}

struct CaptureWait {
    host: PipelineWaitHost,
    result: Arc<Mutex<Option<Value>>>,
}

impl WaitHost for CaptureWait {
    fn wait(&self, request: WaitRequest) -> BoxFuture<'_, Result<Value, WaitFailure>> {
        Box::pin(async move {
            let value = self.host.wait(request).await?;
            *self.result.lock().expect("live completion") = Some(value.clone());
            Ok(value)
        })
    }
}

#[test]
fn model_pipeline_applies_and_delivers_the_committed_result() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    apply_model_pipeline(&fixture, checkout.path(), "src/widget.rs")?;
    Ok(())
}

#[test]
fn expansion_annotation_grants_no_plan_access_outside_the_registered_checkout() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    let outside = tempfile::tempdir()?;
    let plan = outside.path().canonicalize()?.join(PLAN_PATH);
    fs::create_dir_all(plan.parent().context("fixture plan directory")?)?;
    fs::write(&plan, ORIGINAL)?;
    let requested = plan.to_str().context("fixture plan path")?;
    let child = apply_model_pipeline(&fixture, checkout.path(), requested)?;
    let annotations = fixture.query(
        "SELECT file_path, annotation_source FROM task_affected_files WHERE task_id = $1",
        &[&child],
    );
    assert_eq!(annotations.len(), 1);
    assert_eq!(annotations[0].get::<_, String>(0), requested);
    assert_eq!(annotations[0].get::<_, String>(1), "expansion");

    let (runtime, _) = runtime(&pool(&fixture), &Default::default());
    let mut request = start_request(Some(requested), false);
    request.parent_task_id = child;
    let error = fixture
        .run(runtime.start(FIRST, request))
        .err()
        .expect("an annotation must not admit a plan outside the registered checkout");
    assert_eq!(
        error.to_string(),
        "Plan file is outside the project plan folder"
    );
    assert!(
        fixture
            .query(
                "SELECT id FROM expansion_runs WHERE parent_task_id = $1",
                &[&child],
            )
            .is_empty()
    );
    assert_eq!(fs::read_to_string(plan)?, ORIGINAL);
    Ok(())
}

struct LocalOnly;

impl NodeCheckoutBackend for LocalOnly {
    fn read(&mut self, _: Uuid, _: NodeRequest) -> Result<NodeReply, NodeReadError> {
        panic!("the fixture checkouts are local")
    }
}

/// Every path of the checkout at `root` that a session other than `SECOND` holds.
fn held_paths(fixture: &Fixture, root: &Path) -> Result<PathOwners> {
    let reads = HookFactReads::new(
        pool(fixture),
        EpochScope::Local,
        PROJECT,
        SECOND,
        Some(MACHINE),
        std::time::Instant::now() + Duration::from_secs(10),
        || LocalOnly,
    );
    let root = root.to_str().context("fixture checkout path")?;
    Ok(fixture.run(reads.live_path_owners(root, &SECOND.to_string(), None))?)
}

#[test]
fn claiming_an_expanded_task_grants_no_ownership_outside_the_registered_checkout() -> Result<()> {
    const DECLARED: &str = "src/widget.rs";
    let fixture = fixture();
    let (checkout, outside) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let outside = outside.path().canonicalize()?;
    fs::create_dir(outside.join(".gobby"))?;
    init_sources(&outside)?;
    let declared = outside.join(DECLARED);
    let declared = declared.to_str().context("fixture declared path")?;
    let child = apply_model_pipeline(&fixture, checkout.path(), declared)?;
    let annotations = fixture.query(
        "SELECT file_path, annotation_source FROM task_affected_files WHERE task_id = $1",
        &[&child],
    );
    assert_eq!(annotations.len(), 1);
    assert_eq!(annotations[0].get::<_, String>(0), declared);
    assert_eq!(annotations[0].get::<_, String>(1), "expansion");

    let claimed = fixture.run(claim_task(
        &pool(&fixture),
        &Claim {
            task_id: &child.to_string(),
            session_id: &FIRST.to_string(),
            mode: ClaimMode::Guarded,
            path: ClaimPath::Agent,
            handed: false,
        },
    ))?;
    assert_eq!(claimed["claimed_by_session_id"], FIRST.to_string());
    let variables: Value = fixture.query(
        "SELECT variables FROM session_variables WHERE session_id = $1",
        &[&FIRST],
    )[0]
    .get(0);
    assert!(
        variables["claimed_tasks"].get(child.to_string()).is_some(),
        "{variables}"
    );
    assert!(!variables.to_string().contains(DECLARED), "{variables}");
    for root in [&outside, &checkout.path().canonicalize()?] {
        assert_eq!(held_paths(&fixture, root)?, PathOwners::new());
    }

    // The reader does report the same path once the claimant has an edit recorded there.
    let root = outside.to_str().context("fixture checkout path")?;
    let edit = json!({
        "session_dirty_files": [DECLARED],
        "session_dirty_file_checkouts": {root: [DECLARED]},
    });
    let changed = fixture.query(
        "UPDATE session_variables SET variables = variables || $2
         WHERE session_id = $1 RETURNING session_id",
        &[&FIRST, &edit],
    );
    assert_eq!(changed.len(), 1);
    let held = held_paths(&fixture, &outside)?;
    assert_eq!(held.keys().collect::<Vec<_>>(), [DECLARED]);
    assert_eq!(held[DECLARED][0].owner_session_id, FIRST.to_string());
    Ok(())
}

fn apply_model_pipeline(fixture: &Fixture, checkout: &Path, affected_file: &str) -> Result<Uuid> {
    seed_checkout(fixture, checkout)?;
    // A start binds the root's registered plan, which would compile without the model.
    fixture.query("DELETE FROM plans", &[]);
    init_sources(checkout)?;
    fixture.query(
        "INSERT INTO prompts (id, name, content, scope, project_id)
         VALUES (gen_random_uuid(), 'fixture/model-user', $1, 'project', $3),
                (gen_random_uuid(), 'fixture/model-system', $2, 'project', $3)",
        &[
            &"{{ title | untrusted }}",
            &"Synthetic model fixture",
            &PROJECT,
        ],
    );
    let active_values = json!({
        "ai.generation.endpoints.activation-fixture.api_base": "http://127.0.0.1:9/v1",
        "ai.generation.endpoints.activation-fixture.model": "fixture-model",
        "ai.generation.endpoints.activation-fixture.protocol": "openai-compatible",
        "gobby-tasks.expansion.prompt_path": "fixture/model-user",
        "gobby-tasks.expansion.system_prompt_path": "fixture/model-system",
        "gobby-tasks.expansion.candidates": ["endpoint:activation-fixture/fixture-model"],
    });
    let document = serde_json::from_value(json!({
        "active_values": active_values,
        "active_bindings": {},
        "desired_values": {},
        "desired_bindings": {},
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {},
    }))?;
    let snapshot = AiConfigSnapshot::from_active(
        ActiveState {
            revision: 1,
            document,
        },
        "activation-fixture",
    )
    .expect("valid fixture model configuration");
    let (_snapshot_tx, snapshot_rx) = watch::channel(Some(Arc::new(snapshot)));
    let release = Arc::new(Notify::new());
    let provider = Arc::new(Model {
        release: Arc::clone(&release),
        reply: json!({
            "phases": [{
                "id": "phase-1", "title": "Foundation", "task_ids": ["task-1"],
                "test_intent": {
                    "behaviors": ["Reads widget configuration"],
                    "suggested_test_files": ["tests/test_widget.py"]
                }
            }],
            "tasks": [{
                "id": "task-1", "phase_id": "phase-1", "title": "Read widget configuration",
                "description": "Read the configuration for the synthetic widget.",
                "category": "code", "priority": 2, "task_type": "task",
                "validation": "A fixture configuration is read.",
                "affected_files": [affected_file]
            }],
            "dependencies": [], "execution_groups": []
        })
        .to_string(),
    });
    let generation =
        TextGenerationService::new(AiState::new(snapshot_rx, Arc::new(NoProvider), provider));
    let family = FamilyContext::unconfigured();
    let config = family.config_publisher();
    fixture.run(config.reload(|| async {
        Ok::<_, anyhow::Error>(ConfigEpoch {
            revision: 1,
            active_values: Arc::new(active_values.as_object().context("active values")?.clone()),
        })
    }))?;
    let pool = pool(fixture);
    let waiter = Arc::new(CompletionWaiter::default());
    let runtime = ExpansionRuntime::new(
        Arc::clone(&pool),
        ExpansionCompiler::new(Arc::clone(&pool), Arc::new(generation), config, MACHINE),
        Arc::clone(&waiter),
        Arc::new(Mailbox::new(
            Arc::clone(&pool),
            Arc::new(DeclineWake::default()),
        )),
    );
    let definition = decode_definition_yaml(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../src/gobby/install/shared/workflows/pipelines/expand-task.yaml",
    )))
    .map_err(anyhow::Error::msg)?;
    let definition = model::normalize(definition)?;
    let native = definition["steps"]
        .as_array()
        .context("pipeline steps")?
        .iter()
        .filter_map(|step| {
            let mcp = &step["mcp"];
            let tool = mcp["tool"].as_str()?;
            (mcp["server"] == OPS_SERVER).then(|| (ToolKey::new(OPS_SERVER, tool), Backend::Native))
        });
    let mut fragments =
        candidate_fragments(Arc::clone(&pool), runtime, Arc::new(Allowing), MACHINE);
    fragments.extend(expansion_candidate_fragments(
        Arc::clone(&pool),
        Arc::new(Allowing),
        family.subscribe_config(),
    ));
    let entry = Arc::new(CallEntry::new(
        Arc::new(
            NativeTools::new(
                ToolRegistry::new(compose(fragments))?,
                BackendTable::new(native, Some(Arc::new(CountingPolicy(Arc::default()))))?,
                Arc::new(NoSessions),
            )
            .with_machine(Some(MACHINE.to_string())),
        ),
        Arc::new(Registry::new()),
        Arc::new(NoUpstream),
    ));
    let result = Arc::new(Mutex::new(None));
    let executor = Executor::new(
        fixture.store(),
        StepRenderer::new(Some(Arc::new(Templates::new()))).with_env(Vec::new()),
        Arc::new(ApprovalManager::new(fixture.store())),
        Arc::new(NoCommands),
        FIRST,
    )
    .with_tool_host(Arc::new(PipelineToolHost::new(
        entry,
        Arc::clone(&pool),
        Arc::new(Launchers::new(Some(api_key_launcher()))),
    )))
    .with_wait_host(Arc::new(CaptureWait {
        host: host(&waiter, WaitForDelivery(release)),
        result: Arc::clone(&result),
    }));
    let inputs = object(json!({
        "task_id": "#1", "provider": "endpoint:activation-fixture", "wait_timeout": 10
    }));
    let mut request = ExecuteRequest::new(definition, inputs, PROJECT, LauncherScope::unbound());
    request.session_id = Some(FIRST);
    let execution = fixture.run(executor.execute(request))?;
    assert_eq!(
        execution.status,
        ExecutionStatus::Completed,
        "{execution:?}"
    );
    let outputs = execution.outputs_json.context("pipeline outputs")?;
    assert_eq!(outputs["status"], "completed", "{outputs}");
    assert_eq!(outputs["validation"]["applied"]["valid"], true, "{outputs}");
    let run = Uuid::parse_str(outputs["run_id"].as_str().context("pipeline run ID")?)?;
    let live = result
        .lock()
        .expect("live completion")
        .take()
        .context("pipeline live result")?;
    assert_eq!(
        fixture.run(CompletionReads::native(pool).read(run)),
        Ok(DurableCompletion::Settled(live))
    );
    let children = fixture.query(
        "SELECT id, title FROM tasks WHERE parent_task_id = $1",
        &[&ROOT],
    );
    assert_eq!(children.len(), 1);
    let id: Uuid = children[0].get(0);
    assert_eq!(outputs["created_task_ids"], json!([id]));
    assert_eq!(children[0].get::<_, String>(1), "Read widget configuration");
    Ok(id)
}
