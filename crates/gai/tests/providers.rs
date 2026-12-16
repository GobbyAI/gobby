//! Pure route-family ownership and positive provider health fixture contracts.

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_ai::local_context::LocalContextRoute;
use gobby_ai::providers::health::{ProviderHealth, WebChatHealth};
use gobby_ai::providers::list::provider_list_data;
use gobby_ai::providers::version_gate::publish;
use gobby_ai::{AiState, LocalStore, PROVIDERS, ProvidersFamily};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use tower_service::Service;

use super::config::isolated_database;
use super::registry::{FixtureHost, state, state_with_store};

#[path = "providers/catalog_inventory.rs"]
mod catalog_inventory;

struct HealthyFixture;

impl WebChatHealth for HealthyFixture {
    fn health(&self, _provider: &str) -> ProviderHealth {
        ProviderHealth {
            available: true,
            startup_error: None,
        }
    }
}

fn claims(family: &ProvidersFamily, uri: &str) -> bool {
    let (parts, ()) = Request::get(uri).body(()).unwrap().into_parts();
    RouteFamily::<()>::claims(family, &parts)
}

#[test]
fn web_chat_health_seam_contract() {
    for uri in [
        "/api/providers",
        "/api/providers/models",
        "/api/providers/agy/usage",
    ] {
        assert!(!claims(&PROVIDERS, uri), "no health source: {uri}");
    }
    let family = ProvidersFamily::with_services(
        Arc::new(HealthyFixture),
        state(json!({}), Arc::new(FixtureHost::default())),
    );
    assert!(
        claims(&family, "/api/providers"),
        "a configured health source enables the provider list route"
    );
}

#[tokio::test]
async fn provider_list_matches_python() {
    let ai = state(
        json!({
            "ai.generation.endpoints.local.api_base": "http://127.0.0.1:9/v1",
            "ai.generation.endpoints.local.model": "fixture-model",
            "ai.generation.endpoints.responses.api_base": "http://127.0.0.1:9/v1",
            "ai.generation.endpoints.responses.model": "fixture-responses",
            "ai.generation.endpoints.responses.wire_api": "responses",
        }),
        Arc::new(FixtureHost::default()),
    );
    let body = provider_list_data(&ai, &HealthyFixture).await;
    let rows = body["providers"].as_array().expect("provider list array");
    let names: Vec<_> = rows
        .iter()
        .map(|row| row["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        ["claude", "codex", "droid", "grok", "agy", "endpoint:local"],
        "canonical CLI order followed by configured Chat Completions endpoints"
    );
    assert_eq!(rows[0]["display_name"], "Claude Code");
    assert_eq!(rows[0]["installed"], false);
    assert_eq!(rows[0]["available"], false);
    assert_eq!(rows[0]["path"], serde_json::Value::Null);
    assert_eq!(rows[1]["display_name"], "Codex");
    assert_eq!(rows[1]["available"], true);
    assert_eq!(rows[3]["available"], false);
    assert_eq!(
        rows[5],
        json!({
            "name": "endpoint:local",
            "available": false,
            "path": null,
            "startup_error": null,
            "display_name": "Local: OpenAI Compatible",
            "installed": true,
            "deprecated": false,
            "deprecation_message": null,
            "supports_web_chat": false,
            "supports_agent_spawn": false,
            "unavailable_reason": "Generic OpenAI-compatible endpoints are unavailable for web chat"
        })
    );
}

const SNAPSHOT_SEED: &str =
    include_str!("../../../tests/contracts/v3/seeds/catalog_ai_providers_models_snapshot.sql");
const CONTEXT_SEED: &str = include_str!(
    "../../../tests/contracts/v3/seeds/catalog_ai_providers_models_context_precedence.sql"
);

async fn catalog(ai: Arc<AiState>, health: impl WebChatHealth + 'static) -> Value {
    let family = ProvidersFamily::with_services(Arc::new(health), ai);
    let mut router = <ProvidersFamily as RouteFamily<()>>::router(&family);
    let response = router
        .call(
            Request::get("/api/providers/models")
                .body(Body::empty())
                .expect("catalog request"),
        )
        .await
        .expect("catalog response");
    assert_eq!(response.status(), StatusCode::OK, "native catalog status");
    let body = to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("catalog response bytes");
    serde_json::from_slice(&body).expect("catalog response JSON")
}

fn catalog_provider<'a>(catalog: &'a Value, provider: &str) -> &'a Value {
    catalog["providers"]
        .as_array()
        .expect("catalog provider list")
        .iter()
        .find(|row| row["provider"] == provider)
        .unwrap_or_else(|| panic!("missing catalog provider {provider}"))
}

fn recorded_catalog(recording: &str) -> Value {
    let mut fixture: Value = serde_json::from_str(recording).expect("recorded catalog JSON");
    fixture["response"]["body"].take()
}

async fn catalog_store(seed: &'static str) -> Option<(RunDatabase, LocalStore)> {
    let database = tokio::task::spawn_blocking(move || {
        let database = isolated_database()?;
        let mut client = connect_readwrite_without_grant(database.url())
            .expect("isolated catalog seed connection");
        client.batch_execute(seed).expect("catalog fixture SQL");
        Some(database)
    })
    .await
    .expect("catalog fixture task")?;
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 4,
            application_name: "gobby-gdaemon-ai-catalog-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("catalog fixture pool");
    let store = LocalStore {
        pool: Arc::new(pool),
        machine_id: "catalog-fixture-machine".into(),
    };
    Some((database, store))
}

#[tokio::test]
async fn provider_models_pending_matches_python() {
    let expected = recorded_catalog(include_str!(
        "../../../tests/contracts/v3/catalog_ai_providers_models_pending_no_snapshot.json"
    ));
    let body = catalog(
        state(json!({}), Arc::new(FixtureHost::default())),
        HealthyFixture,
    )
    .await;
    let catalog_facts = |body: &Value| {
        body["providers"]
            .as_array()
            .expect("pending catalog providers")
            .iter()
            .map(|row| {
                json!([
                    row["provider"],
                    row["models"],
                    row["refresh"],
                    row["execution_provider"],
                ])
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(catalog_facts(&body), catalog_facts(&expected));
}

#[tokio::test]
async fn provider_models_match_python() {
    let Some((_database, store)) = catalog_store(SNAPSHOT_SEED).await else {
        return;
    };
    let expected = recorded_catalog(include_str!(
        "../../../tests/contracts/v3/catalog_ai_providers_models_snapshot.json"
    ));
    let ai = state_with_store(
        json!({}),
        Arc::new(FixtureHost::default()),
        Some(store.clone()),
    );
    let body = catalog(ai.clone(), HealthyFixture).await;
    let expected_droid = catalog_provider(&expected, "droid");
    let droid = catalog_provider(&body, "droid");
    assert_eq!(droid["models"], expected_droid["models"]);
    assert_eq!(droid["refresh"], expected_droid["refresh"]);

    let client = store.pool.get().await.expect("catalog fixture writer");
    let changed = client
        .execute(
            "UPDATE provider_model_capabilities SET hidden = TRUE WHERE provider = 'droid'",
            &[],
        )
        .await
        .expect("hide fixture model");
    assert_eq!(changed, 1);
    drop(client);
    let body = catalog(ai, HealthyFixture).await;
    let droid = catalog_provider(&body, "droid");
    assert_eq!(droid["models"], json!([]));
    assert_eq!(droid["refresh"], expected_droid["refresh"]);
}

#[tokio::test]
async fn provider_models_context_precedence_matches_python() {
    let Some((_database, store)) = catalog_store(CONTEXT_SEED).await else {
        return;
    };
    let expected = recorded_catalog(include_str!(
        "../../../tests/contracts/v3/catalog_ai_providers_models_context_precedence.json"
    ));
    let ai = state_with_store(
        json!({
            "ai.model_metadata_aliases": [{
                "provider": "droid",
                "provider_model_id": "synthetic-ctx-alias",
                "openrouter_model_id": "synthetic-ctx-metadata",
            }]
        }),
        Arc::new(FixtureHost::default()),
        Some(store.clone()),
    );
    let body = catalog(ai.clone(), HealthyFixture).await;
    assert_eq!(
        catalog_provider(&body, "droid")["models"],
        catalog_provider(&expected, "droid")["models"],
    );
    let client = store.pool.get().await.expect("context fixture writer");
    client
        .execute(
            "INSERT INTO provider_model_capabilities
                 (provider, canonical_model, display_name, generation, provenance)
             VALUES ('droid', 'Synthetic-CTX-Alias', 'Synthetic alias', 1, '{}'::jsonb)",
            &[],
        )
        .await
        .expect("add aliased fixture model");
    drop(client);
    let body = catalog(ai, HealthyFixture).await;
    let alias = catalog_provider(&body, "droid")["models"]
        .as_array()
        .expect("context fixture models")
        .iter()
        .find(|model| model["canonical_model"] == "Synthetic-CTX-Alias")
        .expect("configured alias model");
    assert_eq!(
        alias["context_length"],
        json!({"value": 8192, "source": "registry"})
    );
}

#[tokio::test]
async fn provider_models_codex_responses_match_python() {
    let expected = recorded_catalog(include_str!(
        "../../../tests/contracts/v3/catalog_ai_providers_models_codex_responses_case.json"
    ));
    let host = Arc::new(CatalogHost::default());
    let body = catalog(
        state(
            json!({
                "ai.generation.endpoints.synthetic-responses.api_base": "http://127.0.0.1:9/v1",
                "ai.generation.endpoints.synthetic-responses.model": "synthetic-responses-model",
                "ai.generation.endpoints.synthetic-responses.wire_api": "responses",
            }),
            host.clone(),
        ),
        HealthyFixture,
    )
    .await;
    let codex = catalog_provider(&body, "codex");
    assert_eq!(
        codex["models"],
        catalog_provider(&expected, "codex")["models"]
    );
    assert_eq!(codex["execution_provider"], "codex");
    assert!(host.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn provider_models_last_error_hides_raw_source_text() {
    let Some((_database, store)) = catalog_store(SNAPSHOT_SEED).await else {
        return;
    };
    let client = store.pool.get().await.expect("catalog fixture writer");
    let changed = client
        .execute(
            "UPDATE provider_capability_refresh_state SET state = 'stale', attempts = 2, last_error = $1
             WHERE provider = 'droid' AND source_key = 'synthetic-source'",
            &[&"synthetic provider diagnostic"],
        )
        .await
        .expect("seed legacy diagnostic");
    assert_eq!(changed, 1);
    drop(client);

    let body = catalog(
        state_with_store(json!({}), Arc::new(FixtureHost::default()), Some(store)),
        HealthyFixture,
    )
    .await;
    let source = &catalog_provider(&body, "droid")["refresh"]["sources"][0];
    assert_eq!(source["last_error"], "Provider capability refresh failed");
    assert_eq!(source["state"], "stale");
    assert_eq!(source["attempts"], 2);
    assert_eq!(source["last_attempt_at"], "2026-01-01T00:00:00+00:00");
    assert_eq!(source["last_success_at"], "2026-01-01T00:00:00+00:00");
    assert!(!body.to_string().contains("synthetic provider diagnostic"));
}

#[derive(Default)]
struct CatalogHost {
    codex_installed: bool,
    requests: Mutex<Vec<String>>,
}

impl AiHost for CatalogHost {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        self.requests
            .lock()
            .unwrap()
            .push(format!("{} {}", request.method, request.url));
        Box::pin(async move {
            let body = match (request.method.as_str(), request.url.as_str()) {
                (
                    "GET",
                    "http://127.0.0.1:9/api/v1/models" | "http://127.0.0.1:14/api/v1/models",
                ) => json!({
                    "models": [
                        {
                            "key": "synthetic-lms-chat",
                            "type": "llm",
                            "max_context_length": 16384,
                            "loaded_instances": [
                                {"id": "fixture-instance", "config": {"context_length": 4096}}
                            ]
                        },
                        {"id": "synthetic-lms-embedding", "type": "embedding"}
                    ]
                }),
                ("GET", "http://127.0.0.1:10/api/tags") => {
                    json!({"models": [{"name": "synthetic-ollama-chat:latest"}]})
                }
                ("GET", "http://127.0.0.1:10/api/ps") => json!({"models": []}),
                ("POST", "http://127.0.0.1:10/api/show") => {
                    let body: Value =
                        serde_json::from_slice(&request.body).expect("Ollama show JSON");
                    assert_eq!(body, json!({"model": "synthetic-ollama-chat:latest"}));
                    json!({"capabilities": ["completion"], "details": {"family": "synthetic"}})
                }
                ("GET", "http://127.0.0.1:11/health") => json!({}),
                ("GET", "http://127.0.0.1:11/v1/models") => {
                    json!({"data": [{"id": "synthetic-vllm-chat", "context_length": 8192}]})
                }
                ("GET", "http://127.0.0.1:12/v1/models") => {
                    json!({"data": [{"id": "synthetic-generic-chat"}]})
                }
                ("GET", "http://127.0.0.1:13/api/v1/models") => {
                    return Err(TransportError::Connect("synthetic local diagnostic".into()));
                }
                _ => panic!("unexpected catalog discovery request"),
            };
            Ok(HostResponse {
                status: StatusCode::OK,
                headers: Default::default(),
                body: serde_json::to_vec(&body).expect("discovery JSON").into(),
            })
        })
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("model catalog must not launch a provider")
    }

    fn which(&self, name: &str) -> Option<PathBuf> {
        (self.codex_installed && name == "codex").then(|| PathBuf::from("/fixture/bin/codex"))
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

#[tokio::test]
async fn local_model_groups_match_python() {
    let host = Arc::new(CatalogHost::default());
    let ai = state(
        json!({
            "ai.generation.endpoints.synthetic-lms.api_base": "http://127.0.0.1:9/v1",
            "ai.generation.endpoints.synthetic-lms.model": "synthetic-lms-chat",
            "ai.generation.endpoints.synthetic-lms.protocol": "lmstudio",
            "ai.generation.endpoints.synthetic-ollama.api_base": "http://127.0.0.1:10/v1",
            "ai.generation.endpoints.synthetic-ollama.model": "synthetic-ollama-chat:latest",
            "ai.generation.endpoints.synthetic-ollama.protocol": "ollama",
            "ai.generation.endpoints.synthetic-vllm.api_base": "http://127.0.0.1:11/v1",
            "ai.generation.endpoints.synthetic-vllm.model": "synthetic-vllm-chat",
            "ai.generation.endpoints.synthetic-vllm.protocol": "vllm",
            "ai.generation.endpoints.synthetic-vllm.probed_tools": false,
            "ai.generation.endpoints.synthetic-zgeneric.api_base": "http://127.0.0.1:12/v1",
            "ai.generation.endpoints.synthetic-zgeneric.model": "synthetic-generic-chat",
            "ai.generation.endpoints.synthetic-zgeneric.protocol": "openai-compatible",
        }),
        host.clone(),
    );
    let body = catalog(ai, HealthyFixture).await;
    for (provider, recording, port) in [
        (
            "endpoint:synthetic-lms",
            include_str!(
                "../../../tests/contracts/v3/catalog_ai_providers_models_lmstudio_group.json"
            ),
            9,
        ),
        (
            "endpoint:synthetic-ollama",
            include_str!(
                "../../../tests/contracts/v3/catalog_ai_providers_models_ollama_group.json"
            ),
            10,
        ),
    ] {
        let expected = recorded_catalog(recording);
        assert_eq!(
            catalog_provider(&body, provider),
            catalog_provider(&expected, provider),
        );
        let origin = format!("http://127.0.0.1:{port}");
        let recording: Value = serde_json::from_str(recording).expect("recorded discovery JSON");
        let expected: Vec<_> = recording["side_effects"][0]["recorded"]
            .as_array()
            .expect("recorded requests")
            .iter()
            .map(|entry| {
                format!(
                    "{} {origin}{}",
                    entry["method"].as_str().expect("recorded method"),
                    entry["path"].as_str().expect("recorded path"),
                )
            })
            .collect();
        let requests = host.requests.lock().unwrap();
        let actual: Vec<_> = requests
            .iter()
            .filter(|request| {
                request.split_once(' ').is_some_and(|(_, url)| {
                    url.strip_prefix(&origin)
                        .is_some_and(|path| path.starts_with('/'))
                })
            })
            .cloned()
            .collect();
        assert_eq!(actual, expected, "{provider} discovery transcript");
    }

    let vllm = catalog_provider(&body, "endpoint:synthetic-vllm");
    assert_eq!(vllm["available"], false);
    assert!(
        vllm["unavailable_reason"]
            .as_str()
            .unwrap()
            .starts_with("Tool-calling probe failed;")
    );
    assert_eq!(vllm["models"][1]["canonical_id"], "synthetic-vllm-chat");
    assert!(vllm["models"][1].get("context_length").is_none());
    let generic = catalog_provider(&body, "endpoint:synthetic-zgeneric");
    assert_eq!(generic["available"], false);
    assert_eq!(
        generic["unavailable_reason"],
        "Generic OpenAI-compatible endpoints are unavailable for web chat",
    );
    assert_eq!(
        generic["models"][1]["canonical_id"],
        "synthetic-generic-chat"
    );
    let requests = host.requests.lock().unwrap();
    let vllm_and_generic: Vec<_> = requests
        .iter()
        .filter(|request| request.contains("127.0.0.1:11/") || request.contains("127.0.0.1:12/"))
        .map(String::as_str)
        .collect();
    assert_eq!(vllm_and_generic.len(), 3);
    for expected in [
        "GET http://127.0.0.1:11/health",
        "GET http://127.0.0.1:11/v1/models",
        "GET http://127.0.0.1:12/v1/models",
    ] {
        assert!(vllm_and_generic.contains(&expected), "missing {expected}");
    }
    let providers: Vec<_> = body["providers"]
        .as_array()
        .expect("catalog providers")
        .iter()
        .filter_map(|row| row["provider"].as_str())
        .filter(|name| name.starts_with("endpoint:"))
        .collect();
    assert_eq!(
        providers,
        [
            "endpoint:synthetic-lms",
            "endpoint:synthetic-ollama",
            "endpoint:synthetic-vllm",
            "endpoint:synthetic-zgeneric",
        ],
    );
}

#[tokio::test]
async fn local_model_groups_use_current_context_identity() {
    let Some((_database, store)) = catalog_store("").await else {
        return;
    };
    let host = Arc::new(CatalogHost::default());
    let machine_id = store.machine_id.clone();
    let ai = state_with_store(
        json!({
            "ai.generation.endpoints.observed.api_base": "http://127.0.0.1:9/v1",
            "ai.generation.endpoints.observed.model": "synthetic-lms-chat",
            "ai.generation.endpoints.observed.protocol": "lmstudio",
            "ai.generation.endpoints.other.api_base": "http://127.0.0.1:14/v1",
            "ai.generation.endpoints.other.model": "synthetic-lms-chat",
            "ai.generation.endpoints.other.protocol": "lmstudio",
        }),
        host.clone(),
        Some(store),
    );
    let endpoints = ai.config().expect("catalog config").generation_endpoints();
    let route = LocalContextRoute::from_endpoint(
        &machine_id,
        "observed",
        &endpoints["observed"],
        "synthetic-lms-chat",
        None,
        None,
    )
    .expect("observed catalog context route");
    let service = ai.local_context().expect("catalog context service");
    service.refresh(route.clone()).await;
    let observed = service
        .get_observation(&route)
        .await
        .expect("seeded current observation");
    assert_eq!(observed.effective_limit, Some(4096));
    assert_eq!(host.requests.lock().unwrap().len(), 1, "one seed request");
    host.requests.lock().unwrap().clear();

    let body = catalog(ai, HealthyFixture).await;
    let present = catalog_provider(&body, "endpoint:observed");
    let absent = catalog_provider(&body, "endpoint:other");
    let present_models = present["models"].as_array().expect("observed models");
    let absent_models = absent["models"].as_array().expect("other endpoint models");
    assert_eq!(present_models.len(), 2);
    assert_eq!(absent_models.len(), 2);
    for model in present_models {
        assert_eq!(model["context_length"], 4096);
        assert_eq!(model["context_length_source"], "local_observation");
        assert_eq!(
            model["context_observation"]["model_id"],
            "synthetic-lms-chat"
        );
    }
    for model in absent_models {
        assert!(model.get("context_length").is_none());
        assert!(model.get("context_observation").is_none());
    }
    let mut requests = host.requests.lock().unwrap().clone();
    requests.sort_unstable();
    assert_eq!(
        requests,
        [
            "GET http://127.0.0.1:14/api/v1/models",
            "GET http://127.0.0.1:9/api/v1/models",
        ],
        "catalog discovery should not recollect context",
    );
}

const ENDPOINT_KEY_A: &str = "synthetic-endpoint-key-a";
const ENDPOINT_KEY_B: &str = "synthetic-endpoint-key-b";
const CALLER_TOKEN: &str = "synthetic-caller-token";

/// One outbound discovery request as the host received it.
struct SentRequest {
    url: String,
    authorization: Option<(String, bool)>,
    other_headers: Vec<String>,
    debug: String,
}

#[derive(Default)]
struct KeyedCatalogHost {
    sent: Mutex<Vec<SentRequest>>,
}

impl AiHost for KeyedCatalogHost {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        let model = match (request.method.as_str(), request.url.as_str()) {
            ("GET", "http://127.0.0.1:31/v1/models") => "synthetic-keyed-a-chat",
            ("GET", "http://127.0.0.1:32/v1/models") => "synthetic-keyed-b-chat",
            ("GET", "http://127.0.0.1:33/v1/models") => "synthetic-keyless-chat",
            _ => panic!("unexpected catalog discovery request"),
        };
        let authorization = request.headers.get(header::AUTHORIZATION).map(|value| {
            let text = value
                .to_str()
                .expect("ASCII authorization value")
                .to_owned();
            (text, value.is_sensitive())
        });
        let other_headers = request
            .headers
            .iter()
            .filter(|(name, _)| *name != header::AUTHORIZATION)
            .map(|(name, value)| format!("{name}: {}", String::from_utf8_lossy(value.as_bytes())))
            .collect();
        self.sent.lock().unwrap().push(SentRequest {
            url: request.url.clone(),
            authorization,
            other_headers,
            debug: format!("{request:?}"),
        });
        Box::pin(async move {
            Ok(HostResponse {
                status: StatusCode::OK,
                headers: Default::default(),
                body: serde_json::to_vec(&json!({"data": [{"id": model}]}))
                    .expect("discovery JSON")
                    .into(),
            })
        })
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("model catalog must not launch a provider")
    }

    fn which(&self, _name: &str) -> Option<PathBuf> {
        None
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

/// Each configured Chat Completions endpoint's discovery reaches its own bound destination
/// with its own configured credential, as a sensitive header; a keyless endpoint's request
/// carries none, and the caller's credential stays at the daemon edge. No credential reaches
/// the catalog JSON, a request URL, another header or a request's diagnostics.
#[tokio::test]
async fn catalog_credentials_are_endpoint_scoped() {
    let host = Arc::new(KeyedCatalogHost::default());
    let ai = state(
        json!({
            "ai.generation.endpoints.synthetic-keyed-a.api_base": "http://127.0.0.1:31/v1",
            "ai.generation.endpoints.synthetic-keyed-a.model": "synthetic-keyed-a-chat",
            "ai.generation.endpoints.synthetic-keyed-a.protocol": "openai-compatible",
            "ai.generation.endpoints.synthetic-keyed-a.api_key": ENDPOINT_KEY_A,
            "ai.generation.endpoints.synthetic-keyed-b.api_base": "http://127.0.0.1:32/v1",
            "ai.generation.endpoints.synthetic-keyed-b.model": "synthetic-keyed-b-chat",
            "ai.generation.endpoints.synthetic-keyed-b.protocol": "openai-compatible",
            "ai.generation.endpoints.synthetic-keyed-b.api_key": ENDPOINT_KEY_B,
            "ai.generation.endpoints.synthetic-keyless.api_base": "http://127.0.0.1:33/v1",
            "ai.generation.endpoints.synthetic-keyless.model": "synthetic-keyless-chat",
            "ai.generation.endpoints.synthetic-keyless.protocol": "openai-compatible",
        }),
        host.clone(),
    );
    let family = ProvidersFamily::with_services(Arc::new(HealthyFixture), ai);
    let mut router = <ProvidersFamily as RouteFamily<()>>::router(&family);
    let response = router
        .call(
            Request::get("/api/providers/models")
                .header(header::AUTHORIZATION, format!("Bearer {CALLER_TOKEN}"))
                .body(Body::empty())
                .expect("catalog request"),
        )
        .await
        .expect("catalog response");
    assert_eq!(response.status(), StatusCode::OK, "native catalog status");
    let bytes = to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("catalog response bytes");
    let body: Value = serde_json::from_slice(&bytes).expect("catalog response JSON");
    for (provider, model) in [
        ("endpoint:synthetic-keyed-a", "synthetic-keyed-a-chat"),
        ("endpoint:synthetic-keyed-b", "synthetic-keyed-b-chat"),
        ("endpoint:synthetic-keyless", "synthetic-keyless-chat"),
    ] {
        assert_eq!(
            catalog_provider(&body, provider)["models"][1]["canonical_id"],
            model,
            "{provider} serves its own recorded model",
        );
    }

    let sent = host.sent.lock().unwrap();
    // Labels keep the fixture credentials out of a failure message.
    let credential = |authorization: &Option<(String, bool)>| match authorization {
        None => "none",
        Some((value, true)) if *value == format!("Bearer {ENDPOINT_KEY_A}") => "key A, sensitive",
        Some((value, true)) if *value == format!("Bearer {ENDPOINT_KEY_B}") => "key B, sensitive",
        Some(_) => "another or non-sensitive value",
    };
    let mut destinations: Vec<_> = sent
        .iter()
        .map(|request| (request.url.as_str(), credential(&request.authorization)))
        .collect();
    destinations.sort_unstable();
    assert_eq!(
        destinations,
        [
            ("http://127.0.0.1:31/v1/models", "key A, sensitive"),
            ("http://127.0.0.1:32/v1/models", "key B, sensitive"),
            ("http://127.0.0.1:33/v1/models", "none"),
        ],
        "each destination carries only its own endpoint's credential",
    );
    let catalog_text = String::from_utf8_lossy(&bytes);
    for (label, secret) in [
        ("key A", ENDPOINT_KEY_A),
        ("key B", ENDPOINT_KEY_B),
        ("caller token", CALLER_TOKEN),
    ] {
        assert!(
            !catalog_text.contains(secret),
            "catalog JSON carries {label}"
        );
        for request in sent.iter() {
            assert!(
                !request.url.contains(secret)
                    && !request.debug.contains(secret)
                    && !request
                        .other_headers
                        .iter()
                        .any(|value| value.contains(secret)),
                "{label} leaks outside the Authorization header",
            );
        }
    }
}

struct UnhealthyCodex;

impl WebChatHealth for UnhealthyCodex {
    fn health(&self, provider: &str) -> ProviderHealth {
        if provider == "codex" {
            ProviderHealth {
                available: false,
                startup_error: Some("synthetic runtime diagnostic".into()),
            }
        } else {
            HealthyFixture.health(provider)
        }
    }
}

#[tokio::test]
async fn provider_models_startup_errors_hide_raw_text() {
    let ai = state(
        json!({
            "ai.generation.endpoints.fixture-ok.api_base": "http://127.0.0.1:9/v1",
            "ai.generation.endpoints.fixture-ok.model": "synthetic-lms-chat",
            "ai.generation.endpoints.fixture-ok.protocol": "lmstudio",
            "ai.generation.endpoints.fixture-error.api_base": "http://127.0.0.1:13/v1",
            "ai.generation.endpoints.fixture-error.model": "synthetic-unreachable-chat",
            "ai.generation.endpoints.fixture-error.protocol": "lmstudio",
        }),
        Arc::new(CatalogHost {
            codex_installed: true,
            ..CatalogHost::default()
        }),
    );
    let body = catalog(ai, UnhealthyCodex).await;
    let codex = catalog_provider(&body, "codex");
    assert_eq!(codex["startup_error"], "Provider runtime unavailable");
    assert_eq!(codex["installed"], true);
    let successful = catalog_provider(&body, "endpoint:fixture-ok");
    assert_eq!(successful["display_name"], "LM Studio (fixture-ok)");
    assert_eq!(successful["startup_error"], Value::Null);
    assert_eq!(
        successful["unavailable_reason"],
        "Provider runtime unavailable"
    );
    let failed = catalog_provider(&body, "endpoint:fixture-error");
    assert_eq!(failed["display_name"], "LM Studio (fixture-error)");
    assert_eq!(failed["startup_error"], "Local model discovery failed");
    assert_eq!(failed["unavailable_reason"], "Local model discovery failed");
    assert!(!body.to_string().contains("synthetic runtime diagnostic"));
    assert!(!body.to_string().contains("synthetic local diagnostic"));
}

const CLI_PROVIDER_COUNT: usize = 5;
const RENDEZVOUS: Duration = Duration::from_secs(1);
const SLOW_PROVIDER: &str = "claude";

#[derive(Default)]
struct Probes {
    entered: HashSet<String>,
    peers: Vec<(String, usize)>,
    finished: Vec<String>,
}

/// A synthetic `PATH` lookup: each probe waits for every CLI probe to start, the first
/// registry entry then stays slow, and no probe reads the real filesystem.
#[derive(Default)]
struct OverlapHost {
    probes: Mutex<Probes>,
    arrived: Condvar,
}

impl AiHost for OverlapHost {
    fn send(&self, _request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        panic!("the provider list sends no provider traffic");
    }

    fn run(
        &self,
        _argv: &[&str],
        _timeout: Duration,
    ) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("the provider list runs no CLI");
    }

    fn which(&self, name: &str) -> Option<PathBuf> {
        let mut probes = self.probes.lock().unwrap();
        probes.entered.insert(name.to_owned());
        self.arrived.notify_all();
        let (mut probes, _) = self
            .arrived
            .wait_timeout_while(probes, RENDEZVOUS, |probes| {
                probes.entered.len() < CLI_PROVIDER_COUNT
            })
            .unwrap();
        let peers = probes.entered.len();
        probes.peers.push((name.to_owned(), peers));
        drop(probes);
        if name == SLOW_PROVIDER {
            std::thread::sleep(Duration::from_millis(100));
        }
        self.probes.lock().unwrap().finished.push(name.to_owned());
        // No path for agy keeps the version gate from reading a real executable identity.
        (name != "agy").then(|| PathBuf::from(format!("/synthetic/{name}")))
    }

    fn jitter(&self, low: f64, _high: f64) -> f64 {
        low
    }
}

#[tokio::test]
async fn provider_probes_overlap_and_keep_registry_order() {
    let host = Arc::new(OverlapHost::default());
    let ai = state(json!({}), Arc::<OverlapHost>::clone(&host));
    let body = provider_list_data(&ai, &HealthyFixture).await;
    let rows = body["providers"].as_array().expect("provider list array");
    let names: Vec<_> = rows
        .iter()
        .map(|row| row["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        ["claude", "codex", "droid", "grok", "agy"],
        "rows keep registry order whatever order the probes finish in"
    );
    assert_eq!(rows[0]["path"], "/synthetic/claude");
    let probes = host.probes.lock().unwrap();
    for (name, peers) in &probes.peers {
        assert_eq!(
            *peers, CLI_PROVIDER_COUNT,
            "the {name} probe overlaps every other CLI probe"
        );
    }
    assert_eq!(
        probes.finished.last().map(String::as_str),
        Some(SLOW_PROVIDER),
        "a slow probe does not delay the others"
    );
}

#[derive(Default)]
struct PeekProbes {
    listing: bool,
    claude_in_flight: bool,
    agy_calls: usize,
    agy_saw_claude: Vec<bool>,
}

/// A synthetic host with published AGY evidence for a fixture file. While listing, the slow
/// claude lookup stays open until both AGY host calls (the `PATH` lookup and the version
/// gate's identity read) have arrived, and each AGY call records whether claude was still
/// in flight.
struct PeekOverlapHost {
    agy: PathBuf,
    probes: Mutex<PeekProbes>,
    changed: Condvar,
}

impl AiHost for PeekOverlapHost {
    fn send(&self, _request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        panic!("the provider list sends no provider traffic");
    }

    fn run(
        &self,
        _argv: &[&str],
        _timeout: Duration,
    ) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        Box::pin(async {
            Ok(CommandOutput {
                code: Some(0),
                stdout: "Antigravity v1.1.18".into(),
                stderr: String::new(),
            })
        })
    }

    fn which(&self, name: &str) -> Option<PathBuf> {
        let mut probes = self.probes.lock().unwrap();
        if !probes.listing {
            return (name == "agy").then(|| self.agy.clone());
        }
        match name {
            "claude" => {
                probes.claude_in_flight = true;
                self.changed.notify_all();
                let (mut probes, _) = self
                    .changed
                    .wait_timeout_while(probes, RENDEZVOUS, |probes| probes.agy_calls < 2)
                    .unwrap();
                probes.claude_in_flight = false;
                Some(PathBuf::from("/synthetic/claude"))
            }
            "agy" => {
                let (mut probes, _) = self
                    .changed
                    .wait_timeout_while(probes, RENDEZVOUS, |probes| !probes.claude_in_flight)
                    .unwrap();
                let saw_claude = probes.claude_in_flight;
                probes.agy_saw_claude.push(saw_claude);
                probes.agy_calls += 1;
                self.changed.notify_all();
                Some(self.agy.clone())
            }
            _ => None,
        }
    }

    fn jitter(&self, low: f64, _high: f64) -> f64 {
        low
    }
}

struct AgyFixtureDir(PathBuf);

impl Drop for AgyFixtureDir {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0.join("agy"));
        let _ = fs::remove_dir(&self.0);
    }
}

#[tokio::test]
async fn agy_version_peek_overlaps_other_probes() {
    let dir = AgyFixtureDir(
        std::env::temp_dir().join(format!("gobby-ai-agy-peek-{}", std::process::id())),
    );
    fs::create_dir(&dir.0).expect("unique AGY peek fixture directory");
    let agy = dir.0.join("agy");
    fs::write(&agy, b"agy fixture").expect("fake AGY executable identity");
    let host = Arc::new(PeekOverlapHost {
        agy,
        probes: Mutex::default(),
        changed: Condvar::new(),
    });
    let ai = state(json!({}), Arc::<PeekOverlapHost>::clone(&host));
    publish(&ai).await;
    host.probes.lock().unwrap().listing = true;

    let body = provider_list_data(&ai, &HealthyFixture).await;
    let rows = body["providers"].as_array().expect("provider list array");
    let names: Vec<_> = rows
        .iter()
        .map(|row| row["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["claude", "codex", "droid", "grok", "agy"]);
    assert_eq!(
        rows[4]["available"], true,
        "published evidence supports AGY"
    );
    assert_eq!(rows[4]["unavailable_reason"], serde_json::Value::Null);
    let probes = host.probes.lock().unwrap();
    assert_eq!(
        probes.agy_saw_claude,
        [true, true],
        "the AGY lookup and its version peek both overlap the slow claude probe"
    );
}
