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
        LocalContextRoute::from_endpoint(MACHINE, "fixture", &endpoint, model, None)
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

#[tokio::test]
async fn generation_without_pool_skips_local_context_collectors() {
    for (protocol, expected) in [
        ("openai-compatible", &["POST /v1/chat/completions"][..]),
        ("vllm", &["GET /v1/models", "POST /v1/chat/completions"][..]),
        ("lmstudio", &["POST /api/v1/chat"][..]),
        ("ollama", &["POST /api/chat"][..]),
    ] {
        let mut fixture = fixture(protocol, None, None, false);
        assert!(fixture.state.local_context().is_none());
        assert_eq!(
            generate(&mut fixture.router).await["text"],
            ANSWER,
            "{protocol}"
        );
        assert_eq!(
            transcript(&fixture.host),
            expected,
            "{protocol}: no-pool transcript"
        );
    }
}

#[tokio::test]
async fn remote_endpoint_does_not_create_local_observations() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(&database);
    // TEST-NET-1, simulated entirely by LocalHost, never contacted.
    let mut fixture = fixture_at(
        "openai-compatible",
        Some(&pool),
        None,
        false,
        "http://192.0.2.10:9123",
    );
    let response = generate(&mut fixture.router).await;
    let requests = transcript(&fixture.host);
    let rows: i64 = pool.get().await.expect("fixture pool").query_one(
        "SELECT count(*) FROM provider_model_capabilities WHERE starts_with(provider, '__local_context__:')", &[],
    ).await.expect("local context row count").get(0);
    drop(fixture);
    drop(pool);
    database.teardown().expect("drop remote endpoint fixture");
    assert_eq!(response["text"], ANSWER);
    assert_eq!(requests, ["POST /v1/chat/completions"]);
    assert_eq!(
        rows, 0,
        "remote endpoints do not publish local observations"
    );
}

#[tokio::test]
async fn public_base_normalization_preserves_context_identity() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(&database);
    let fixture = fixture("openai-compatible", Some(&pool), None, false);
    let mut endpoint = fixture
        .state
        .config()
        .expect("fixture config")
        .generation_endpoints()
        .remove("fixture")
        .expect("fixture endpoint");
    endpoint.api_base = format!("{ORIGIN}/v1/?view=summary#metadata");
    let route = LocalContextRoute::from_endpoint(MACHINE, "fixture", &endpoint, MODEL, None);
    // Exercise only public metadata addressing, keeping generation transport unchanged.
    if let Some(route) = route.clone() {
        fixture
            .state
            .local_context()
            .expect("context service")
            .refresh(route)
            .await;
    }
    let requests = transcript(&fixture.host);
    let observations = rows(&pool, GENERIC_NAMESPACE).await;
    drop(fixture);
    drop(pool);
    database.teardown().expect("drop public base fixture");
    assert!(
        route.is_some(),
        "public query, fragment and trailing slash normalize for local metadata"
    );
    assert_eq!(requests, ["GET /v1/models"]);
    assert_eq!(
        observations.len(),
        1,
        "same Python-derived namespace as the plain base fixture"
    );
    let fact = &observations[0]["provenance"]["context_length"];
    assert_eq!(fact["source_url"], format!("{ORIGIN}/v1"));
    assert_eq!(
        fact["local_context"]["configuration_fingerprint"],
        GENERIC_FINGERPRINT
    );
    assert_eq!(observations[0]["context_length"], 16384);
}

#[tokio::test]
async fn endpoint_collectors_and_identity_match_python() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(&database);
    // LocalLLMProvider.generate_text_result resolves, refreshes, then generates
    // (llm/local.py:195-217). The vLLM catalog is fetched once for resolution
    // and once for observation (local_context_vllm.py:131-205).
    let cases: [(&str, &[&str]); 4] = [
        (
            "openai-compatible",
            &["GET /v1/models", "POST /v1/chat/completions"],
        ),
        (
            "vllm",
            &[
                "GET /v1/models",
                "GET /v1/models",
                "POST /v1/chat/completions",
            ],
        ),
        ("lmstudio", &["GET /api/v1/models", "POST /api/v1/chat"]),
        (
            "ollama",
            &["POST /api/show", "GET /api/ps", "POST /api/chat"],
        ),
    ];
    // Pinned from Python endpoint_route and local_provider_namespace for these keyless fixtures.
    let identities = [
        (GENERIC_FINGERPRINT, GENERIC_NAMESPACE, 16384),
        (
            "690f592e7e177882e6f0e9c0d209132bdf2eb21798226aee1e2864abc273ceee",
            "__local_context__:machine-fixture-0001:cb97745a657dd12610a731a8f351045e5c9827f886878f34cedd041a2b9c8f70",
            8192,
        ),
        (
            "a78a041ce7406393854d5d0006e809dc11db1f32ae966df5487ed7ea3f30e8d4",
            "__local_context__:machine-fixture-0001:f6ecf9a02904adb821cda53202488e0f5ab2b859234860c654bbbc59178d9f66",
            4096,
        ),
        (
            "8acfd1fff2c0d1e51d1b41b74f6725b612301fabf50f635633624efd18d0c3c2",
            "__local_context__:machine-fixture-0001:df2796046f19c372817ff7061b0784e1ad5237b4f3c9fbc7fbe847758d284a97",
            8192,
        ),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    let mut observations = Vec::new();
    for ((protocol, expected_transcript), (fingerprint, namespace, limit)) in
        cases.into_iter().zip(identities)
    {
        let mut fixture = fixture(protocol, Some(&pool), None, false);
        let response = generate(&mut fixture.router).await;
        assert_eq!(response["text"], ANSWER, "{protocol}");
        assert_eq!(response["provider"], "endpoint:fixture", "{protocol}");
        assert_eq!(response["model"], MODEL, "{protocol}");
        actual.push((protocol, transcript(&fixture.host)));
        expected.push((
            protocol,
            expected_transcript
                .iter()
                .map(|entry| (*entry).to_owned())
                .collect::<Vec<_>>(),
        ));
        observations.push((
            protocol,
            fingerprint,
            namespace,
            limit,
            rows(&pool, namespace).await,
        ));
    }
    drop(pool);
    database
        .teardown()
        .expect("drop local context run database");
    assert_eq!(actual, expected, "local collectors precede generation");
    for (protocol, fingerprint, namespace, limit, rows) in observations {
        assert_eq!(rows.len(), 1, "{protocol}: one observation");
        let row = &rows[0];
        let fact = &row["provenance"]["context_length"];
        let observation = &fact["local_context"];
        assert_eq!(row["provider"], namespace);
        assert_eq!(row["display_name"], MODEL);
        assert_eq!(row["context_length"], limit);
        assert_eq!(fact["source_key"], "local-context");
        let source = if matches!(protocol, "openai-compatible" | "vllm") {
            format!("{ORIGIN}/v1")
        } else {
            ORIGIN.to_owned()
        };
        assert_eq!(fact["source_url"], source);
        assert_eq!(observation["machine_id"], MACHINE);
        assert_eq!(observation["endpoint_id"], "endpoint:fixture");
        assert_eq!(observation["configuration_fingerprint"], fingerprint);
        assert_eq!(observation["provider"], protocol);
        assert_eq!(observation["model_id"], MODEL);
        assert_eq!(observation["runtime_limit"], limit);
        assert_eq!(observation["effective_limit"], limit);
        assert_eq!(observation["diagnostics"], json!([]));
        assert_eq!(observation["observed_at"], fact["observed_at"]);
        let instance = &observation["instances"][0];
        let source = &instance["provenance"];
        let (canonical, runtime_source, digest) = match protocol {
            "openai-compatible" => (Value::Null, "data[0].context_length", Value::Null),
            "vllm" => (Value::Null, "data[0].max_model_len", Value::Null),
            "lmstudio" => {
                assert_eq!(instance["instance_id"], "fixture-instance");
                assert_eq!(source["revision"], "fixture-revision");
                assert_eq!(
                    source["revision_source"],
                    "/api/v1/models.models[0].revision"
                );
                (
                    json!(65536),
                    "/api/v1/models.models[0].loaded_instances[0].config.context_length",
                    json!("sha256:fixture-artifact"),
                )
            }
            "ollama" => (
                json!(32768),
                "/api/ps.models[0].context_length",
                Value::Null,
            ),
            _ => unreachable!("fixture protocol"),
        };
        assert_eq!(observation["canonical_limit"], canonical);
        assert_eq!(observation["digest"], digest);
        assert_eq!(source["runtime_limit"], runtime_source);
        assert_eq!(
            row["canonical_model"],
            json!([MODEL, Value::Null, digest]).to_string()
        );
    }
}

// Use the real Python store as the cross-language writer and reader, with only the
// guarded cloned database URL and synthetic identity. No provider is involved.
fn python_store(database: &RunDatabase, mode: &str) -> Value {
    let name = database.name().expect("owned cloned fixture database");
    check_derived_url(database.url(), name, None).expect("isolated derived database URL");
    let checkout = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let checkout = checkout.ancestors().nth(2).expect("repository root");
    let script = r#"
import json, os, sys
from gobby.config.postgres_pool import PostgresPoolConfig
from gobby.providers.capabilities.local_context import LocalContextInstance, build_context_observation
from gobby.providers.capabilities.local_context_store import LocalContextStore
from gobby.providers.capabilities.store import ProviderCapabilityStore
from gobby.storage.hub.postgres import PostgresHubDatabase

machine, fingerprint, mode = sys.argv[1:]
identity = dict(machine_id=machine, endpoint_id="endpoint:fixture", configuration_fingerprint=fingerprint)
db = PostgresHubDatabase(os.environ["DATABASE_URL"], pool_config=PostgresPoolConfig(min_size=1, max_size=2))
try:
    store = LocalContextStore(ProviderCapabilityStore(db))
    if mode == "seed":
        item = build_context_observation(**identity, provider="openai-compatible", model_id="fixture-model",
            instances=(LocalContextInstance(model_id="fixture-model", runtime_limit=1024,
                provenance={"runtime_limit": "data[0].context_length"}),), provenance={"source": "/v1/models"})
        store.replace_endpoint_snapshot(**identity, base_url="http://127.0.0.1:9123/v1", observations=(item,))
    print(json.dumps([item.to_dict() for item in store.get_endpoint_observations(**identity)]))
finally:
    db.close()
"#;
    let output = Command::new("uv")
        .args([
            "run",
            "--no-sync",
            "python",
            "-c",
            script,
            MACHINE,
            GENERIC_FINGERPRINT,
            mode,
        ])
        .current_dir(checkout)
        .env("DATABASE_URL", database.url())
        .env("GOBBY_HOME", std::env::temp_dir().join(name))
        .env("GOBBY_TEST_PROTECT", "1")
        .output()
        .expect("run Python store fixture");
    assert!(
        output.status.success(),
        "Python store fixture {mode} exited {}",
        output.status
    );
    serde_json::from_slice(&output.stdout).expect("Python observation JSON")
}

#[tokio::test]
async fn local_observation_transactions_match_python() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(&database);
    let seed = python_store(&database, "seed");
    assert_eq!(seed[0]["effective_limit"], 1024);
    let before = rows(&pool, GENERIC_NAMESPACE).await;
    assert_eq!(before.len(), 1);
    assert_eq!(
        before[0]["provenance"]["context_length"]["local_context"],
        seed[0]
    );

    // ProviderCapabilityStore._lock_provider (store.py:296-301) serializes
    // snapshot replacement with precisely this transaction lock.
    let mut client = pool.get().await.expect("lock fixture connection");
    let transaction = client
        .transaction()
        .await
        .expect("held provider transaction");
    let lock = format!("gobby:provider-capability:{GENERIC_NAMESPACE}");
    transaction
        .query_one(
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
            &[&lock],
        )
        .await
        .expect("hold provider lock");
    let mut fixture = fixture("openai-compatible", Some(&pool), None, false);
    let host = fixture.host.clone();
    drop(fixture.state);
    let generation = tokio::spawn(async move { generate(&mut fixture.router).await });
    // Confirm a real waiter in this fixture database rather than infer blocking
    // from elapsed time alone: under load a task may simply not have run yet.
    let waited = tokio::time::timeout(Duration::from_secs(30), async {
        let observer = pool.get().await.expect("lock observer connection");
        let mut poll = tokio::time::interval(Duration::from_millis(50));
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            poll.tick().await;
            let pending: i64 = observer
                .query_one(
                    "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' \
                     AND NOT granted AND database = (SELECT oid FROM pg_database \
                     WHERE datname = current_database())",
                    &[],
                )
                .await
                .expect("observe fixture advisory lock")
                .get(0);
            if pending > 0 {
                break true;
            }
            if generation.is_finished() {
                break false;
            }
        }
    })
    .await
    .unwrap_or(false);
    let generation_pending = !generation.is_finished();
    let while_held = rows(&pool, GENERIC_NAMESPACE).await;
    let requests_while_held = transcript(&host);
    transaction
        .rollback()
        .await
        .expect("release provider transaction");
    drop(client);
    let result = generation.await.expect("generation after provider lock");
    let readback = python_store(&database, "read");
    let after = rows(&pool, GENERIC_NAMESPACE).await;
    drop(pool);
    database.teardown().expect("drop transaction fixture");

    assert!(waited, "refresh never waited on the provider lock");
    assert!(
        generation_pending,
        "generation must wait for the provider lock"
    );
    assert_eq!(
        while_held, before,
        "held transaction leaves Python's snapshot intact"
    );
    assert!(
        requests_while_held.is_empty(),
        "refresh invalidation precedes provider requests"
    );
    assert_eq!(result["text"], ANSWER);
    assert_eq!(after.len(), 1);
    assert_eq!(readback.as_array().expect("Python observations").len(), 1);
    assert_eq!(
        readback[0]["effective_limit"], 16384,
        "Rust replaces the Python row"
    );
    assert_eq!(
        after[0]["provenance"]["context_length"]["local_context"],
        readback[0]
    );
}

async fn start_held_refresh(
    fixture: &Fixture,
    gate: &CollectorGate,
) -> tokio::task::JoinHandle<Value> {
    let mut first_router = fixture.router.clone();
    let mut first = tokio::spawn(async move { generate(&mut first_router).await });
    let entered = tokio::select! {
        _ = gate.entered.notified() => true,
        completed = &mut first => {
            assert_eq!(completed.expect("generation result")["text"], ANSWER);
            false
        }
        _ = tokio::time::sleep(Duration::from_secs(10)) => false,
    };
    assert!(entered, "collector begins before generation");
    first
}

#[tokio::test]
async fn local_refresh_is_shared_and_best_effort() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(&database);
    let gate = Arc::new(CollectorGate::default());
    let fixture = fixture("openai-compatible", Some(&pool), Some(gate.clone()), false);
    let first = start_held_refresh(&fixture, &gate).await;
    let mut peer_router = fixture.router.clone();
    let mut peer = Box::pin(generate(&mut peer_router));
    tokio::select! {
        biased;
        _ = &mut peer => panic!("peer generation returned before shared refresh"),
        _ = tokio::task::yield_now() => {},
    }
    first.abort();
    assert!(
        first
            .await
            .expect_err("first waiter cancelled")
            .is_cancelled()
    );
    gate.release.notify_one();
    assert_eq!(peer.await["text"], ANSWER);
    assert_eq!(
        fixture.host.generic_calls.load(Ordering::SeqCst),
        1,
        "one keyed collector for both waiters"
    );
    assert_eq!(
        transcript(&fixture.host),
        ["GET /v1/models", "POST /v1/chat/completions"]
    );
    assert_eq!(
        rows(&pool, GENERIC_NAMESPACE).await[0]["context_length"],
        16384
    );
    let route = fixture.context_route(MODEL);
    let service = fixture
        .state
        .local_context()
        .expect("local context service");
    assert_eq!(
        service
            .get_observation(&route)
            .await
            .expect("fresh observation")
            .effective_limit,
        Some(16384)
    );

    // Another service instance cannot reuse persisted evidence as current-process freshness.
    let mut another = self::fixture("openai-compatible", Some(&pool), None, false);
    let other_service = another
        .state
        .local_context()
        .expect("second context service");
    assert!(other_service.get_observation(&route).await.is_none());
    assert_eq!(generate(&mut another.router).await["text"], ANSWER);
    assert_eq!(another.host.generic_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        other_service
            .get_observation(&route)
            .await
            .expect("fresh second service observation")
            .effective_limit,
        Some(16384)
    );

    let mut failure = self::fixture("openai-compatible", Some(&pool), None, true);
    assert_eq!(
        generate(&mut failure.router).await["text"],
        ANSWER,
        "collector failure is best effort"
    );
    assert_eq!(
        transcript(&failure.host),
        ["GET /v1/models", "POST /v1/chat/completions"]
    );
    let failed = rows(&pool, GENERIC_NAMESPACE).await;
    assert_eq!(failed.len(), 1);
    assert!(failed[0]["context_length"].is_null());
    assert_eq!(
        failed[0]["provenance"]["context_length"]["local_context"]["diagnostics"],
        json!(["context_endpoint_unavailable", "context_runtime_unknown"])
    );

    // Refresh an updated configuration while the old collector is still in flight.
    let old_gate = Arc::new(CollectorGate::default());
    let mut superseded = self::fixture(
        "openai-compatible",
        Some(&pool),
        Some(old_gate.clone()),
        false,
    );
    let old = start_held_refresh(&superseded, &old_gate).await;
    superseded
        .config
        .send_replace(Some(snapshot("openai-compatible", NEW_MODEL, 42)));
    assert_eq!(
        generate_model(&mut superseded.router, NEW_MODEL).await["model"],
        NEW_MODEL
    );
    old_gate.release.notify_one();
    assert_eq!(old.await.expect("superseded generation")["text"], ANSWER);
    let latest = rows(&pool, GENERIC_NAMESPACE).await;
    assert_eq!(latest.len(), 1);
    assert_eq!(
        latest[0]["display_name"], NEW_MODEL,
        "late obsolete observation cannot replace current route"
    );
    assert_eq!(latest[0]["context_length"], 4096);
    let current_service = superseded
        .state
        .local_context()
        .expect("updated context service");
    assert!(current_service.get_observation(&route).await.is_none());
    let current_route = superseded.context_route(NEW_MODEL);
    assert_eq!(
        current_service
            .get_observation(&current_route)
            .await
            .expect("latest context observation")
            .effective_limit,
        Some(4096)
    );
    drop(superseded);
    drop(failure);
    drop(another);
    drop(fixture);
    drop(pool);
    database.teardown().expect("drop refresh fixture");
}
