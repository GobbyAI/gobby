use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::mcp::ToolRegistry;
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_daemon::mcp::cancel::{CallEntry, Registry};
use gobby_daemon::mcp::dispatch::{
    CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch, ToolScopeEvaluation,
};
use gobby_daemon::mcp::in_process::{VerifiedScopeCaller, memory::MemoryWriteFamily};
use gobby_daemon::mcp::intercept::NativeTools;
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_memory::MemoryFamily;
use gobby_pipelines::executions::ExecutionStore;

use super::super::{NoSessions, NoUpstream, Shared};
use super::{
    ExecutionStatus, FIRST, Fixture, Harness, Loader, PROJECT, Uuid, Value, call, json, model,
};

struct MemoryStepPolicy;

impl PreDispatch for MemoryStepPolicy {
    fn deadline(&self) -> Duration {
        Duration::from_secs(1)
    }

    fn before<'a>(
        &'a self,
        _: &'a CallContext,
        _: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async { Ok(PolicyOutcome::Allow) })
    }

    fn evaluate_tool_scope<'a>(
        &'a self,
        context: &'a CallContext,
        _: &'a VerifiedScopeCaller<'_>,
        _: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<ToolScopeEvaluation, PolicyError>> {
        assert_eq!(context.session_id, FIRST.to_string());
        assert_eq!(context.project_id, Some(PROJECT.to_string()));
        Box::pin(async { Ok(ToolScopeEvaluation::NoMatch) })
    }
}

fn compose_with_memory(fx: &Fixture, loader: Arc<Loader>) -> Harness {
    let memory = Arc::new(MemoryFamily::record_fixture());
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let context = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(&fx.pool)),
        config,
        home: PathBuf::new(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions: Extensions::new(),
    });
    fx.run(RouteFamily::<()>::start(memory.as_ref(), &context))
        .expect("start the isolated Memory store");
    let registry = ToolRegistry::new(vec![Box::new(MemoryWriteFamily::new(memory))])
        .expect("register the product Memory handlers");
    let table = BackendTable::new(
        [(
            ToolKey::new(MemoryWriteFamily::SERVER, "create_memory"),
            Backend::Native,
        )],
        Some(Arc::new(MemoryStepPolicy)),
    )
    .expect("bind the create handler under the step policy");
    let entry = Arc::new(CallEntry::new(
        Arc::new(NativeTools::new(registry, table, Arc::new(NoSessions))),
        Arc::new(Registry::new()),
        Arc::new(NoUpstream),
    ));
    super::compose_with_entry(fx, loader, None, entry, Arc::<Shared>::default())
}

#[test]
fn the_composed_pipeline_audits_a_native_memory_write() {
    let fx = Fixture::new().expect("isolated pipeline host database");
    let recording: Value = serde_json::from_str(include_str!(
        "../../../../../tests/contracts/v3/memory_mcp_create_memory_ok.json"
    ))
    .expect("the Python Memory MCP create recording");
    let recorded = &recording["invocation"];
    let definition = model::normalize(json!({
        "name": "fixture-create-memory",
        "steps": [{"id": "write", "mcp": {
            "server": recorded["server"],
            "tool": recorded["tool"],
            "arguments": recorded["arguments"],
        }}],
    }))
    .expect("a pipeline using the recorded create request");
    let harness = compose_with_memory(&fx, Loader::new(vec![definition]));
    let execution = fx
        .run(
            harness
                .control
                .run_foreground(call("fixture-create-memory")),
        )
        .expect("the pipeline starts")
        .expect("the native Memory step succeeds");
    assert_eq!(execution.status, ExecutionStatus::Completed);

    let store = ExecutionStore::new(Arc::clone(&fx.pool), None);
    let steps = fx
        .run(store.get_steps_for_execution(execution.id))
        .expect("read the completed step through its store");
    let [step] = steps.as_slice() else {
        panic!("expected one Memory write step");
    };
    let result = step.output_json.as_ref().expect("the Memory tool reply");
    let memory_id: Uuid = result["memory"]["id"]
        .as_str()
        .expect("the reply names its Memory row")
        .parse()
        .expect("the product assigns a UUID");
    let (project, session) = fx.run(async {
        let client = fx.pool.get().await.expect("read the isolated hub");
        let row = client
            .query_one(
                "SELECT project_id, source_session_id FROM memories WHERE id = $1",
                &[&memory_id],
            )
            .await
            .expect("the real Memory handler wrote the row");
        (row.get::<_, Uuid>(0), row.get::<_, Uuid>(1))
    });
    assert_eq!((project, session), (PROJECT, FIRST));

    let input = step.input_json.as_ref().expect("the step's durable input");
    assert_eq!(
        input["_memory_writes"],
        json!([{
            "server": recorded["server"], "tool": recorded["tool"],
            "target": null, "outcome": "written", "memory_id": memory_id,
        }]),
        "one settled audit entry with no request or reply material",
    );
}
