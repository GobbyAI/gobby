use std::path::PathBuf;

use axum::http::HeaderMap;
use gobby_ai::AiState;
use gobby_ai::config::{AiConfigSnapshot, SecretSource};
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_ai::llm::TextGenerationService;
use gobby_core::route_family::BoxFut;
use gobby_runtime::{
    config::ActiveState,
    secrets::{SecretError, SecretStore},
};

use super::*;

const GENERATED: &str = "Provides the synthetic fixture tool.";

#[derive(Default)]
struct Model {
    request: std::sync::Mutex<Option<Value>>,
    started: Notify,
    release: Notify,
}

impl AiHost for Model {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        assert_eq!(
            request.url.as_str(),
            "http://127.0.0.1:9000/v1/chat/completions"
        );
        let body: Value = serde_json::from_slice(&request.body).expect("generation request JSON");
        assert!(self.request.lock().unwrap().replace(body).is_none());
        self.started.notify_one();
        Box::pin(async move {
            self.release.notified().await;
            Ok(HostResponse {
                status: StatusCode::OK,
                headers: HeaderMap::new(),
                body: json!({"choices": [{"message": {"content": GENERATED}}]})
                    .to_string()
                    .into(),
            })
        })
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("description generation must use the fake model host")
    }

    fn which(&self, _: &str) -> Option<PathBuf> {
        None
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

impl SecretSource for Model {
    fn open_sealed<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        panic!("the fake model endpoint has no credentials")
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        Box::pin(async { Ok(None) })
    }
}

fn router(world: &World, model: &Arc<Model>) -> Result<Router> {
    let active_values = json!({
        "ai.generation.endpoints.fixture-description.api_base": "http://127.0.0.1:9000/v1",
        "ai.generation.endpoints.fixture-description.model": "fixture-model",
        "ai.generation.endpoints.fixture-description.protocol": "openai-compatible",
        "tool_summarizer.candidates": ["endpoint:fixture-description/fixture-model"],
        "tool_summarizer.server_description_prompt_path": "fixture/description-user",
        "tool_summarizer.server_description_system_prompt_path": "fixture/description-system"
    });
    let document = serde_json::from_value(json!({
        "active_values": active_values,
        "active_bindings": {},
        "desired_values": {},
        "desired_bindings": {},
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {}
    }))?;
    let config = AiConfigSnapshot::from_active(
        ActiveState {
            revision: 1,
            document,
        },
        "description-fixture",
    )
    .map_err(|error| anyhow::anyhow!("invalid description fixture configuration: {error:?}"))?;
    let (_publisher, config) = tokio::sync::watch::channel(Some(Arc::new(config)));
    let state = AiState::new(config, model.clone(), model.clone());
    let mut extensions = Extensions::new();
    extensions.insert_shared(Arc::new(TextGenerationService::new(state)));
    let epoch = ConfigEpoch {
        revision: 1,
        active_values: Arc::new(serde_json::from_value(active_values)?),
    };
    management_router_with(world, extensions, epoch)
}

#[tokio::test]
async fn description_generated_after_lease_loss_is_not_published() -> Result<()> {
    description_after_revocation(false).await
}

#[tokio::test]
async fn description_generated_after_lease_replacement_is_not_published() -> Result<()> {
    description_after_revocation(true).await
}

async fn description_after_revocation(replace: bool) -> Result<()> {
    let world = World::new().await?;
    world.hold_epoch(1).await?;
    world
        .db
        .get()
        .await?
        .execute(
            "INSERT INTO prompts (id, name, content, scope) VALUES
                (gen_random_uuid(), 'fixture/description-user', $1, 'global'),
                (gen_random_uuid(), 'fixture/description-system', $2, 'global')",
            &[
                &"Fixture user prompt: {{ server_name | untrusted }}\n{{ tools_list | untrusted }}",
                &"Fixture system prompt",
            ],
        )
        .await?;
    let (log, _subscriber) = capture_daemon_log();
    let store = SecretStore::new(world.db.clone(), world.home.path().to_path_buf());
    store
        .set_in(
            "description_fixture",
            SYNTHETIC,
            "mcp_server",
            None,
            Some(PROJECT),
        )
        .await?;
    let model = Arc::new(Model::default());
    let mut router = router(&world, &model)?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/redact", listener.local_addr()?);
    let app = Router::new()
        .fallback(handle)
        .with_state(Arc::new(Peer::default()));
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let add = send(
        &mut router,
        Caller::BreakGlass,
        Method::POST,
        COLLECTION,
        json!({"name": SERVER, "transport": "http", "url": url,
            "headers": {"x-fixture-value": "$secret:description_fixture"}}),
    );
    tokio::pin!(add);
    tokio::select! {
        biased;
        _ = model.started.notified() => {},
        result = &mut add => {
            let (status, reply) = result?;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(reply["success"], true);
            anyhow::bail!("add returned without invoking description generation");
        }
        _ = tokio::time::sleep(WAIT) => anyhow::bail!("fake model setup timed out"),
    }
    world.db.revoke_fence();
    if replace {
        world.hold_epoch(2).await?;
    }
    model.release.notify_one();
    let (status, reply) = tokio::time::timeout(WAIT, add).await??;
    let row = world
        .db
        .get()
        .await?
        .query_one(
            "SELECT description FROM mcp_servers WHERE name = $1 AND project_id = $2",
            &[&SERVER, &PROJECT],
        )
        .await?;
    world.backend.shutdown().await;
    server.abort();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply["success"], true);
    assert!(
        row.get::<_, Option<String>>(0)
            .is_none_or(|value| value.is_empty())
    );
    assert!(!reply.to_string().contains(GENERATED));
    let request = model
        .request
        .lock()
        .unwrap()
        .take()
        .context("fake generation request")?;
    let messages = request["messages"]
        .as_array()
        .context("generation messages")?;
    assert!(messages.iter().any(|message| {
        message["role"] == "system" && message["content"] == "Fixture system prompt"
    }));
    assert!(messages.iter().any(|message| {
        message["role"] == "user"
            && message["content"]
                .as_str()
                .is_some_and(|content| content.starts_with("Fixture user prompt:"))
    }));
    assert!(
        request["messages"]
            .to_string()
            .contains("fixture description")
    );
    assert!(
        request
            .get("tools")
            .is_none_or(|tools| tools.is_null() || tools.as_array().is_some_and(Vec::is_empty))
    );
    assert!(!request.to_string().contains(SYNTHETIC));
    assert!(!reply.to_string().contains(SYNTHETIC));
    assert!(!String::from_utf8_lossy(&log.0.lock().unwrap()).contains(SYNTHETIC));
    Ok(())
}
