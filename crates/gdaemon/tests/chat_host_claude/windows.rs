//! The context window of a chat's model, and the observed limit of an endpoint on this machine.
use gobby_ai::llm::endpoint_prepare::prepare_launch;
use gobby_chat::hosts::claude::ports::{ClaudePort, PreparedModel};
use serde_json::json;

use super::endpoint::{BASE, Endpoints, KEY, LOCKED};
use super::*;

const ROUTE: &str = "_local_context_route";
const OBSERVATION: &str = "_local_context_observation";

fn plain(name: &str) -> PreparedModel {
    PreparedModel {
        name: name.into(),
        endpoint: None,
    }
}

impl Hub {
    /// Endpoints whose models are observed to serve 4096 tokens.
    async fn with_endpoints() -> Result<(Self, Endpoints)> {
        let mut hub = Self::open().await?;
        let endpoints = Endpoints::serve(&mut hub.port, Some(KEY), true);
        endpoints.answers().limit = Some(4_096);
        Ok((hub, endpoints))
    }

    async fn prepare(&self, model: &str) -> Result<PreparedModel> {
        let prepared = self.port.prepare(&self.target, model).await;
        prepared.map_err(anyhow::Error::msg)
    }

    async fn window(&self, model: &str) -> Result<Option<u64>> {
        let prepared = self.prepare(model).await?;
        Ok(self.port.context_window(&prepared).await)
    }

    async fn override_window(&self, model: &str, window: u32) -> Result<()> {
        self.pool()
            .get()
            .await?
            .execute(
                "INSERT INTO config_store (key, value) VALUES ($1, $2) \
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                &[
                    &format!("context_window_overrides.{model}"),
                    &window.to_string(),
                ],
            )
            .await?;
        Ok(())
    }

    /// The stored route and observation, `Null` where there is none.
    async fn context(&self) -> Result<(Value, Value)> {
        let stored = self.stored(&self.target).await?;
        let variables = stored.map_or(Value::Null, |(variables, _)| variables);
        Ok((variables[ROUTE].clone(), variables[OBSERVATION].clone()))
    }
}

#[tokio::test]
async fn an_override_wins_over_a_known_window() -> Result<()> {
    let hub = Hub::open().await?;
    let window = async |model: &str| hub.port.context_window(&plain(model)).await;
    assert_eq!(window("claude-fixture-a").await, None);
    hub.pool()
        .get()
        .await?
        .batch_execute(
            "INSERT INTO provider_model_capabilities \
             (provider, canonical_model, display_name, context_length, generation, provenance) \
             VALUES ('claude', 'claude-fixture-a', 'a', 200000, 1, '{}'), \
                    ('claude', 'claude-fixture-b', 'b', 300000, 1, '{}'); \
             INSERT INTO config_store (key, value) \
             VALUES ('context_window_overrides.fixture-b', '1000');",
        )
        .await?;
    for (model, expected) in [
        ("claude-fixture-a", Some(200_000)),
        ("claude-fixture-b", Some(1_000)),
        ("Claude-Fixture-B", Some(1_000)),
        ("claude-fixture-b[1m]", Some(1_000_000)),
        ("claude-unknown", None),
    ] {
        assert_eq!(window(model).await, expected, "{model}");
    }
    Ok(())
}

#[tokio::test]
async fn a_failed_read_gives_no_window() -> Result<()> {
    let root = tempfile::tempdir()?;
    let port = port(root.path(), no_database()?, Uuid::new_v4());
    assert_eq!(port.context_window(&plain("claude-fixture")).await, None);
    Ok(())
}

#[tokio::test]
async fn an_endpoint_model_never_gets_a_claude_window() -> Result<()> {
    let (hub, endpoints) = Hub::with_endpoints().await?;
    hub.pool()
        .get()
        .await?
        .batch_execute(
            "INSERT INTO provider_model_capabilities \
             (provider, canonical_model, display_name, context_length, generation, provenance) \
             VALUES ('claude', 'served', 'served', 200000, 1, '{}');",
        )
        .await?;
    assert_eq!(hub.window("endpoint:fixture").await?, Some(4_096));
    // As in Python, an override lowers what was observed and never raises it.
    hub.override_window("served", 1_000).await?;
    assert_eq!(hub.window("endpoint:fixture").await?, Some(1_000));
    hub.override_window("served", 9_000).await?;
    assert_eq!(hub.window("endpoint:fixture").await?, Some(4_096));
    endpoints.answers().limit = None;
    assert_eq!(hub.window("endpoint:fixture").await?, None);
    Ok(())
}

#[tokio::test]
async fn an_endpoint_on_another_machine_has_only_its_override() -> Result<()> {
    let (hub, endpoints) = Hub::with_endpoints().await?;
    // An address, because a name would be looked up.
    endpoints.configure("https://10.0.0.9/v1", Some(KEY));
    assert_eq!(hub.window("endpoint:fixture").await?, None);
    hub.override_window("served", 1_000).await?;
    assert_eq!(hub.window("endpoint:fixture").await?, Some(1_000));
    Ok(())
}

#[tokio::test]
async fn a_failed_observation_stops_nothing_and_keeps_no_old_limit() -> Result<()> {
    let (hub, endpoints) = Hub::with_endpoints().await?;
    for model in ["endpoint:fixture", "endpoint:fixture/other"] {
        endpoints.answers().down = false;
        assert_eq!(hub.window("endpoint:fixture").await?, Some(4_096));
        endpoints.answers().down = true;
        assert_eq!(hub.window(model).await?, None, "{model}");
        let (_, observation) = hub.context().await?;
        assert!(observation["effective_limit"].is_null(), "{model}");
    }
    Ok(())
}

#[tokio::test]
async fn the_stored_route_follows_the_model() -> Result<()> {
    let (hub, _endpoints) = Hub::with_endpoints().await?;
    hub.store(&hub.target, json!({"kept": true})).await?;

    hub.prepare("endpoint:fixture").await?;
    let (route, observation) = hub.context().await?;
    let fingerprint = &observation["configuration_fingerprint"];
    assert!(fingerprint.is_string());
    // The nine fields that readers of the variable ask for, and no other.
    assert_eq!(
        route,
        json!({
            "machine_id": hub.port.machine_id.to_string(),
            "endpoint_id": "endpoint:fixture",
            "configuration_fingerprint": fingerprint,
            "provider": "openai-compatible",
            "protocol": "openai-compatible",
            "model_id": "served",
            "instance_id": null,
            "api_base": BASE,
            "is_local": true,
        })
    );
    assert_eq!(observation["model_id"], "served");
    assert_eq!(observation["effective_limit"], 4_096);
    let stored = hub.stored(&hub.target).await?.context("variables")?.0;
    assert!(!stored.to_string().contains(KEY));
    // An agent launched on the endpoint gets the same route.
    // One on another machine gets none, because the hub knows nothing of that server.
    for (elsewhere, route) in [(false, Some(route)), (true, None)] {
        let (ai, idle) = (&hub.port.ai, Box::pin(async { false }));
        let launch = prepare_launch(ai, "claude", "endpoint:fixture", elsewhere, idle).await;
        let launch = launch.map_err(anyhow::Error::msg)?.context("an endpoint")?;
        assert_eq!(launch.stored_route(), route);
    }

    for (selector, endpoint, model) in [
        ("endpoint:fixture/other", "endpoint:fixture", "other"),
        ("endpoint:second", "endpoint:second", "served"),
    ] {
        hub.prepare(selector).await?;
        let (route, observation) = hub.context().await?;
        for value in [route, observation] {
            assert_eq!(value["endpoint_id"], endpoint, "{selector}");
            assert_eq!(value["model_id"], model, "{selector}");
        }
    }

    hub.prepare("claude-fixture").await?;
    let stored = hub.stored(&hub.target).await?.context("variables")?.0;
    assert_eq!(stored, json!({"kept": true}));
    assert!(hub.stored(&hub.other).await?.is_none());
    Ok(())
}

/// The old model goes on running, so what is stored about it stays.
#[tokio::test]
async fn a_failed_preparation_keeps_the_stored_route() -> Result<()> {
    let (hub, endpoints) = Hub::with_endpoints().await?;
    hub.prepare("endpoint:fixture").await?;
    let before = hub.stored(&hub.target).await?;
    let (route, observation) = hub.context().await?;
    assert_eq!(route["model_id"], "served");
    assert_eq!(observation["effective_limit"], 4_096);

    assert!(hub.prepare("endpoint:absent").await.is_err());
    assert_eq!(hub.stored(&hub.target).await?, before);
    endpoints.configure(BASE, Some(LOCKED));
    assert!(hub.prepare("endpoint:fixture/other").await.is_err());
    assert_eq!(hub.stored(&hub.target).await?, before);
    Ok(())
}

#[tokio::test]
async fn a_started_process_stores_its_route() -> Result<()> {
    let (hub, _endpoints) = Hub::with_endpoints().await?;
    program(&hub.folder().join("bin/claude"))?;
    program(&hub.folder().join("other-gobby-home/bin/gmcp"))?;
    let mut launch = process::launch(hub.folder());
    launch.model = Some("endpoint:fixture/other".into());
    let started = hub.port.process(&hub.target, &launch).await;
    started.map_err(anyhow::Error::msg)?;
    assert_eq!(hub.context().await?.0["model_id"], "other");

    launch.model = Some("claude-fixture".into());
    let started = hub.port.process(&hub.target, &launch).await;
    started.map_err(anyhow::Error::msg)?;
    assert_eq!(hub.context().await?, (Value::Null, Value::Null));
    Ok(())
}

#[tokio::test]
async fn a_chat_that_may_not_store_its_route_still_gets_its_model() -> Result<()> {
    let (mut hub, _endpoints) = Hub::with_endpoints().await?;
    let foreign = TurnIdentity {
        project_id: hub.other.project_id.clone(),
        ..hub.target.clone()
    };
    let prepared = hub.port.prepare(&foreign, "endpoint:fixture").await;
    assert_eq!(prepared.map_err(anyhow::Error::msg)?.name, "served");
    assert!(hub.stored(&hub.target).await?.is_none());

    hub.lose_lease(2).await?;
    assert_eq!(hub.prepare("endpoint:fixture").await?.name, "served");
    assert!(hub.stored(&hub.target).await?.is_none());

    // Never armed, so a write would not be fenced at all.
    hub.port.pool = pool(hub._database.url())?;
    assert_eq!(hub.prepare("endpoint:fixture").await?.name, "served");
    assert!(hub.stored(&hub.target).await?.is_none());
    Ok(())
}
