use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use bytes::Bytes;
use gobby_ai::config::{AiConfigSnapshot, SecretSource};
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_ai::llm::generation_router;
use gobby_ai::local_context::LocalContextRoute;
use gobby_ai::{AiState, LocalStore};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{
    DbUrlError, check_derived_url, check_test_hub, database_url_for_tests,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::sync::{Notify, watch};
use tower_service::Service;

const ORIGIN: &str = "http://127.0.0.1:9123";
const MODEL: &str = "fixture-model";
const NEW_MODEL: &str = "fixture-next-model";
const ANSWER: &str = "Synthetic local generation result.";
const MACHINE: &str = "machine-fixture-0001";
const GENERIC_FINGERPRINT: &str =
    "7796c823eec751dbece016acb4f20412ae020a48af449f14006216aba1360ebc";
const GENERIC_NAMESPACE: &str = "__local_context__:machine-fixture-0001:2ec1179b0fb64932a99a2e0fd4ccd5bd4edb164c8856c5b16f46f515dc9fc94a";

#[derive(Default)]
struct CollectorGate {
    entered: Notify,
    release: Notify,
}

struct LocalHost {
    protocol: &'static str,
    origin: &'static str,
    requests: Mutex<Vec<HostRequest>>,
    generic_calls: AtomicUsize,
    gate: Option<Arc<CollectorGate>>,
    fail_generic: bool,
}

impl AiHost for LocalHost {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        let path = request
            .url
            .strip_prefix(self.origin)
            .expect("fixture origin");
        let generic = self.protocol == "openai-compatible"
            && request.method == Method::GET
            && path == "/v1/models";
        let gate = if generic && self.generic_calls.fetch_add(1, Ordering::SeqCst) == 0 {
            self.gate.clone()
        } else {
            None
        };
        let fail = generic && self.fail_generic;
        let body = match (self.protocol, &request.method, path) {
            ("openai-compatible", &Method::GET, "/v1/models") => json!({
                "data": [{"id": MODEL, "context_length": 32768},
                         {"model": MODEL, "context_window": 16384},
                         {"id": NEW_MODEL, "context_length": 4096}]
            }),
            ("vllm", &Method::GET, "/v1/models") => {
                json!({"data": [{"id": MODEL, "max_model_len": 8192}]})
            }
            ("lmstudio", &Method::GET, "/api/v1/models") => json!({
                "models": [{"type": "llm", "key": MODEL, "max_context_length": 65536,
                    "digest": "sha256:fixture-artifact", "revision": "fixture-revision",
                    "loaded_instances": [{"id": "fixture-instance",
                        "config": {"context_length": 4096}}]}]
            }),
            ("ollama", &Method::POST, "/api/show") => {
                assert_eq!(
                    serde_json::from_slice::<Value>(&request.body).expect("show payload"),
                    json!({"model": MODEL})
                );
                json!({"model_info": {"general.architecture": "llama", "llama.context_length": 32768}})
            }
            ("ollama", &Method::GET, "/api/ps") => {
                json!({"models": [{"model": MODEL, "context_length": 8192}]})
            }
            ("openai-compatible" | "vllm", &Method::POST, "/v1/chat/completions") => {
                json!({"choices": [{"message": {"content": ANSWER}}]})
            }
            ("lmstudio", &Method::POST, "/api/v1/chat") => {
                json!({"output": [{"type": "message", "content": ANSWER}]})
            }
            ("ollama", &Method::POST, "/api/chat") => {
                json!({"message": {"content": ANSWER}})
            }
            _ => panic!("unexpected fixture request: {} {path}", request.method),
        };
        self.requests
            .lock()
            .expect("fixture requests")
            .push(request);
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
            if fail {
                return Err(TransportError::Timeout);
            }
            Ok(HostResponse {
                status: StatusCode::OK,
                headers: HeaderMap::new(),
                body: Bytes::from(serde_json::to_vec(&body).expect("fixture response")),
            })
        })
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        unreachable!("local context uses only synthetic HTTP")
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
        unreachable!("keyless context fixture")
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        Box::pin(async { Ok(None) })
    }
}

fn snapshot(protocol: &str, model: &str, revision: i64) -> Arc<AiConfigSnapshot> {
    snapshot_at(protocol, model, revision, ORIGIN)
}

fn snapshot_at(protocol: &str, model: &str, revision: i64, origin: &str) -> Arc<AiConfigSnapshot> {
    let base = if matches!(protocol, "openai-compatible" | "vllm") {
        format!("{origin}/v1")
    } else {
        origin.to_owned()
    };
    let document = serde_json::from_value(json!({
        "desired_values": {},
        "active_values": {
            "ai.generation.endpoints.fixture.api_base": base,
            "ai.generation.endpoints.fixture.model": model,
            "ai.generation.endpoints.fixture.protocol": protocol,
        },
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {},
        "desired_bindings": {},
        "active_bindings": {},
    }))
    .expect("fixture config document");
    Arc::new(
        AiConfigSnapshot::from_active(ActiveState { revision, document }, "local-context-fixture")
            .expect("fixture config snapshot"),
    )
}

struct Fixture {
    router: Router,
    host: Arc<LocalHost>,
    config: watch::Sender<Option<Arc<AiConfigSnapshot>>>,
    state: Arc<AiState>,
}

impl Fixture {
    fn context_route(&self, model: &str) -> LocalContextRoute {
        let config = self.state.config().expect("fixture config");
        let endpoint = config
            .generation_endpoints()
            .remove("fixture")
            .expect("fixture endpoint");
        LocalContextRoute::from_endpoint(MACHINE, "fixture", &endpoint, model, None, None)
            .expect("fixture context route")
    }
}

fn fixture(
    protocol: &'static str,
    pool: Option<&Arc<Pool>>,
    gate: Option<Arc<CollectorGate>>,
    fail_generic: bool,
) -> Fixture {
    fixture_at(protocol, pool, gate, fail_generic, ORIGIN)
}

fn fixture_at(
    protocol: &'static str,
    pool: Option<&Arc<Pool>>,
    gate: Option<Arc<CollectorGate>>,
    fail_generic: bool,
    origin: &'static str,
) -> Fixture {
    let (publisher, config) = watch::channel(Some(snapshot_at(protocol, MODEL, 41, origin)));
    let host = Arc::new(LocalHost {
        protocol,
        origin,
        requests: Mutex::new(Vec::new()),
        generic_calls: AtomicUsize::new(0),
        gate,
        fail_generic,
    });
    let state = match pool {
        Some(pool) => AiState::with_serve_pool(
            config,
            Arc::new(NoSecrets),
            host.clone(),
            Some(LocalStore {
                pool: pool.clone(),
                machine_id: MACHINE.into(),
            }),
        ),
        None => AiState::new(config, Arc::new(NoSecrets), host.clone()),
    };
    Fixture {
        router: generation_router(state.clone()),
        host,
        config: publisher,
        state,
    }
}

async fn generate(router: &mut Router) -> Value {
    generate_model(router, MODEL).await
}

async fn generate_model(router: &mut Router, model: &str) -> Value {
    let payload =
        json!({"prompt": "Describe the fixture.", "provider": "endpoint:fixture", "model": model});
    let request = Request::post("/api/llm/generate")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&payload).expect("fixture request JSON"),
        ))
        .expect("fixture request");
    let response = router.call(request).await.expect("generation response");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    serde_json::from_slice(&bytes).expect("generation response JSON")
}

fn isolated_database() -> Option<RunDatabase> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => {
            eprintln!("skipped: DATABASE_URL is not set");
            return None;
        }
        Err(error) => panic!("{error}"),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("DATABASE_URL names the isolated test hub");
    let identity = schema_identity();
    Some(
        start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )
        .expect("isolated migrated local-context database"),
    )
}

fn pool(database: &RunDatabase) -> Arc<Pool> {
    Arc::new(
        Pool::build(
            database.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-local-context-test".into(),
                acquire_timeout: Duration::from_secs(10),
            },
        )
        .expect("isolated context pool"),
    )
}

async fn rows(pool: &Pool, namespace: &str) -> Vec<Value> {
    pool.get()
        .await
        .expect("fixture pool")
        .query(
            "SELECT jsonb_build_object('provider', provider, 'canonical_model', canonical_model, \
         'display_name', display_name, 'context_length', context_length, 'generation', generation, \
         'provenance', provenance)::text FROM provider_model_capabilities WHERE provider = $1 \
         ORDER BY canonical_model",
            &[&namespace],
        )
        .await
        .expect("local context rows")
        .into_iter()
        .map(|row| {
            serde_json::from_str::<Value>(&row.get::<_, String>(0)).expect("local capability row")
        })
        .collect()
}

fn transcript(host: &LocalHost) -> Vec<String> {
    host.requests
        .lock()
        .expect("fixture requests")
        .iter()
        .map(|request| {
            format!(
                "{} {}",
                request.method,
                request
                    .url
                    .strip_prefix(host.origin)
                    .expect("fixture origin")
            )
        })
        .collect()
}
