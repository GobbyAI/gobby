use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use gobby_ai::AiState;
use gobby_ai::config::{AiConfigSnapshot, SecretSource};
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_ai::llm::TextGenerationService;
use gobby_core::route_family::BoxFut;
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use tokio::sync::watch;

use super::discovery_vectors::{LOCAL, POINT, Vectors, catalog, hit};
use super::*;
use crate::mcp_runtime::{ContextHandles, no_node_name};

#[derive(Default)]
struct Model(Mutex<Vec<Value>>);

impl AiHost for Model {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        Box::pin(async move {
            let body = serde_json::from_slice(&request.body).expect("generation request");
            self.0.lock().expect("generation requests").push(body);
            let reply = json!({"recommendations": [
                {"server": "private", "tool": "foreign_tool", "reason": "out of scope"},
                {"server": "shared", "tool": "inspect", "reason": "matches the task"}
            ]});
            Ok(HostResponse {
                status: StatusCode::OK,
                headers: Default::default(),
                body: json!({"choices": [{"message": {"content": reply.to_string()}}]})
                    .to_string()
                    .into(),
            })
        })
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("the discovery fixture must not spawn a process")
    }

    fn which(&self, _: &str) -> Option<PathBuf> {
        None
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

struct NoSecrets;

impl SecretSource for NoSecrets {
    fn open_sealed<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        panic!("the discovery fixture does not set sealed values")
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        Box::pin(async { Ok(None) })
    }
}

#[test]
fn discovery_recommendation_renders_scoped_model_inputs_and_filters_model_output()
-> anyhow::Result<()> {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        catalog(&hub).await?;
        hub.pool.get().await?.execute(
            "INSERT INTO prompts (id, name, content, scope, project_id)
             VALUES (gen_random_uuid(), 'fixture/llm', $1, 'project', $3::text::uuid),
                    (gen_random_uuid(), 'fixture/hybrid', $2, 'project', $3::text::uuid)",
            &[
                &"Task: {{ task_description }}. Visible: {{ available_servers }}",
                &"Task: {{ task_description }}. Candidates: {{ candidate_list }}. Limit: {{ top_k }}",
                &CALLER_PROJECT,
            ],
        ).await?;

        let synthetic_endpoint = json!({
            "ai.generation.endpoints.discovery-fixture.api_base": "http://127.0.0.1:9/v1",
            "ai.generation.endpoints.discovery-fixture.model": "fixture-model",
            "ai.generation.endpoints.discovery-fixture.protocol": "openai-compatible",
        });
        let document = serde_json::from_value(json!({
            "active_values": synthetic_endpoint,
            "active_bindings": {},
            "desired_values": {},
            "desired_bindings": {},
            "desired_overrides": {},
            "pending_restart_keys": [],
            "failed_live_keys": {},
        }))?;
        let config = AiConfigSnapshot::from_active(
            ActiveState { revision: 1, document },
            "mcp-discovery-fixture",
        )
        .expect("valid synthetic recommendation model configuration");
        let (_, config) = watch::channel(Some(Arc::new(config)));
        let host = Arc::new(Model::default());
        let model = TextGenerationService::new(AiState::new(
            config,
            Arc::new(NoSecrets),
            host.clone(),
        ));

        let vectors = Vectors::new(vec![hit(POINT, LOCAL, "shared", "inspect", 0.8)]).await?;
        let (mut epoch, mut extensions) = vectors.context_parts(&hub).await?;
        Arc::make_mut(&mut epoch.active_values).extend([
            ("recommend_tools.llm_prompt_path".into(), json!("fixture/llm")),
            ("recommend_tools.hybrid_rerank_prompt_path".into(), json!("fixture/hybrid")),
            (
                "recommend_tools.candidates".into(),
                json!(["endpoint:discovery-fixture/fixture-model"]),
            ),
        ]);
        extensions.insert(model);
        let mut handles = ContextHandles::new(None, epoch);
        handles.serve_pool = Some(Arc::clone(&hub.pool));
        let context = handles.install(extensions, GatewayMount::Native, no_node_name()).await;
        let fixture = Fixture::new(&hub).await;
        let door = fixture.discovery_door_with_context(Some(context));
        let rows = json!([{"server": "shared", "tool": "inspect", "reason": "matches the task"}]);

        let llm = Req::post(RECOMMEND, &json!({"task_description": "inspect the project"})).agent();
        assert_eq!(send(&door, &llm).await, ok(json!({
            "success": true, "task": "inspect the project", "search_mode": "llm",
            "recommendation": rows, "recommendations": rows, "available_servers": ["shared"],
        })));
        let hybrid = Req::post(RECOMMEND, &json!({
            "task_description": "inspect the project", "search_mode": "hybrid", "top_k": 1,
        })).agent();
        assert_eq!(send(&door, &hybrid).await, ok(json!({
            "success": true, "task": "inspect the project", "search_mode": "hybrid",
            "recommendation": rows, "recommendations": rows, "semantic_candidates": 1,
        })));
        let requests = host.0.lock().expect("generation requests");
        assert_eq!(requests.len(), 2);
        let expected_prompts = [
            "Task: inspect the project. Visible: shared",
            "Task: inspect the project. Candidates: - shared/inspect: Inspect a project. Limit: 1",
        ];
        for (request, expected) in requests.iter().zip(expected_prompts) {
            let mut prompts = request["messages"]
                .as_array()
                .expect("provider messages")
                .iter()
                .filter(|message| message["role"] == "user");
            assert_eq!(
                prompts.next().and_then(|message| message["content"].as_str()),
                Some(expected),
            );
            assert!(prompts.next().is_none(), "one user message per request");
        }
        assert!(fixture.log.relays().is_empty());
        Ok(())
    })
}
