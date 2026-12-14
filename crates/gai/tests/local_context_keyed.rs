//! Keyed local endpoints: the credential's digest in the context identity, and the endpoint
//! bearer on metadata reads. Separate from the ordinary local-context target because both
//! tests configure a (synthetic) credential.

// Each target uses a different subset of the shared fixtures.
#![allow(dead_code, unused_imports)]

include!("local_context/support.rs");

const KEY: &str = "fixture-key-0001";
// Python `endpoint_route` for the fixture endpoint with api_key KEY
// (local_context_config.py `_configuration_fingerprint`, local_context_store.py
// `local_provider_namespace`).
const KEYED_FINGERPRINT: &str = "b5dabf54fdcca369f7e407313952f8dbdff5d079c33b3151fdafb273f9069ae0";
const KEYED_NAMESPACE: &str = "__local_context__:machine-fixture-0001:429d11c348b3a5a204e73576dd21702d0beec61bef43e2e8075eaec0807a2777";

fn keyed_fixture(pool: &Arc<Pool>) -> Fixture {
    let document = serde_json::from_value(json!({
        "desired_values": {},
        "active_values": {
            "ai.generation.endpoints.fixture.api_base": format!("{ORIGIN}/v1"),
            "ai.generation.endpoints.fixture.model": MODEL,
            "ai.generation.endpoints.fixture.protocol": "openai-compatible",
            "ai.generation.endpoints.fixture.api_key": KEY,
        },
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {},
        "desired_bindings": {},
        "active_bindings": {},
    }))
    .expect("keyed fixture config document");
    let snapshot = Arc::new(
        AiConfigSnapshot::from_active(
            ActiveState {
                revision: 41,
                document,
            },
            "local-context-keyed-fixture",
        )
        .expect("keyed fixture config snapshot"),
    );
    let (publisher, config) = watch::channel(Some(snapshot));
    let host = Arc::new(LocalHost {
        protocol: "openai-compatible",
        origin: ORIGIN,
        requests: Mutex::new(Vec::new()),
        generic_calls: AtomicUsize::new(0),
        gate: None,
        fail_generic: false,
    });
    let state = AiState::with_serve_pool(
        config,
        Arc::new(NoSecrets),
        host.clone(),
        Some(LocalStore {
            pool: pool.clone(),
            machine_id: MACHINE.into(),
        }),
    );
    Fixture {
        router: generation_router(state.clone()),
        host,
        config: publisher,
        state,
    }
}

#[tokio::test]
async fn keyed_endpoint_context_identity_matches_python() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(&database);
    let mut fixture = keyed_fixture(&pool);
    let response = generate(&mut fixture.router).await;
    let keyed = rows(&pool, KEYED_NAMESPACE).await;
    let keyless = rows(&pool, GENERIC_NAMESPACE).await;
    drop(fixture);
    drop(pool);
    database.teardown().expect("drop keyed identity fixture");

    assert_eq!(response["text"], ANSWER);
    assert!(
        keyless.is_empty(),
        "a keyed endpoint never publishes under the keyless configuration"
    );
    assert_eq!(
        keyed.len(),
        1,
        "observation lands in Python's keyed namespace"
    );
    assert_eq!(
        keyed[0]["provenance"]["context_length"]["local_context"]["configuration_fingerprint"],
        KEYED_FINGERPRINT
    );
    assert_eq!(keyed[0]["context_length"], 16384);
}

#[tokio::test]
async fn keyed_metadata_requests_carry_the_endpoint_bearer() {
    let Some(database) = tokio::task::spawn_blocking(isolated_database)
        .await
        .unwrap()
    else {
        return;
    };
    let pool = pool(&database);
    let mut fixture = keyed_fixture(&pool);
    let response = generate(&mut fixture.router).await;
    let expected = format!("Bearer {KEY}");
    // Record only whether each request authenticated, never the header value itself.
    let authenticated: Vec<(String, bool)> = fixture
        .host
        .requests
        .lock()
        .expect("fixture requests")
        .iter()
        .map(|request| {
            let path = request
                .url
                .strip_prefix(ORIGIN)
                .expect("fixture origin")
                .to_owned();
            let bearer = request
                .headers
                .get(header::AUTHORIZATION)
                .is_some_and(|value| value.as_bytes() == expected.as_bytes());
            (format!("{} {path}", request.method), bearer)
        })
        .collect();
    drop(fixture);
    drop(pool);
    database.teardown().expect("drop keyed bearer fixture");

    assert_eq!(response["text"], ANSWER);
    // Python's collectors send `Authorization: Bearer <api_key>` whenever a key is set
    // (local_context_generic.py, local_context_vllm.py, local_context_lmstudio.py,
    // local_context_ollama.py).
    assert_eq!(
        authenticated,
        [
            ("GET /v1/models".to_owned(), true),
            ("POST /v1/chat/completions".to_owned(), true),
        ]
    );
}
