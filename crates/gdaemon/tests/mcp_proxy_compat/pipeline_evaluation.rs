use gobby_daemon::lifecycle::worker_ops::WorkerOps;
use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};
use gobby_pipelines::store::{CreateDefinition, DefinitionSource, PipelineStore};

use super::*;

#[test]
fn a_cold_native_evaluate_pipeline_makes_no_python_call() {
    const SERVER: &str = "gobby-workflows";
    const TOOL: &str = "evaluate_pipeline";
    const PIPELINE: &str = "synthetic-cold-evaluation";

    let hub = Hub::start();
    hub.runtime.block_on(async {
        PipelineStore::from_shared_pool(Arc::clone(&hub.pool))
            .create(CreateDefinition {
                project_id: Some(
                    uuid::Uuid::parse_str(DISPATCH_PROJECT).expect("dispatch project"),
                ),
                name: PIPELINE.to_owned(),
                description: None,
                enabled: true,
                version: "1.0".to_owned(),
                definition_json: json!({
                    "name": PIPELINE,
                    "type": "pipeline",
                    "steps": [{"id": "only", "exec": "synthetic echo"}],
                }),
                canvas_json: None,
                source: DefinitionSource::Installed,
                tags: None,
            })
            .await
            .expect("write the synthetic pipeline through the product store");

        let mut services = Extensions::new();
        let registry = production_registry(&mut ServeDeps {
            pool: Arc::clone(&hub.pool),
            services: &mut services,
            composer_release: None,
            #[cfg(unix)]
            worker_ops: WorkerOps::new(watch::channel(None).1),
        })
        .expect("compose the production tool registry");
        assert_eq!(
            BackendTable::compiled_default(&registry).backend(SERVER, TOOL),
            Backend::Proxy,
        );
        let selected = vec![(ToolKey::new(SERVER, TOOL), Backend::Native)];
        let fixture =
            Fixture::over(&hub, registry, selected, Arc::default(), true, None, true).await;
        let arguments = json!({"name": PIPELINE});
        fixture.decide(allow(SERVER, TOOL, arguments.clone(), json!({})));
        let (status, result) = fixture.call(SERVER, TOOL, arguments, None).await;

        assert_eq!(
            (status, &result["isError"]),
            (200, &json!(false)),
            "{result}"
        );
        let content = parsed(&result);
        assert_eq!(content["valid"], true, "{result}");
        assert_eq!(content["workflow_name"], PIPELINE, "{result}");
        assert_eq!(content["items"][0]["code"], "PIPELINE_TYPE", "{result}");
        assert_eq!(fixture.log.events(), ["op before", "op after"]);
        assert_eq!(fixture.log.connections.load(Ordering::SeqCst), 0);
        assert!(fixture.sends().is_empty());
    });
}
