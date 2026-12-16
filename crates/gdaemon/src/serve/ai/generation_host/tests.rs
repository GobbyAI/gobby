use std::future::poll_fn;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::routing::post;
use gobby_ai::AiState;
use gobby_ai::host::{HostRequest, HostTimeouts, TransportError};
use gobby_ai::llm::{GenerationError, TextGenerationRequest, TextGenerationService};
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_runtime::config::ActiveState;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::time::timeout;

use super::{ServeConfigSource, install_generation, publish_ai_config};

const FIXTURE_TIMEOUT: Duration = Duration::from_secs(2);
const ENDPOINT: &str = "synthetic-loopback";
const MODEL: &str = "synthetic-model";
const ANSWER: &str = "The synthetic summary is ready.";

fn installed_service(
    api_base: &str,
) -> (Arc<TextGenerationService>, Arc<AiState>, ServeConfigSource) {
    let home = tempfile::tempdir().expect("isolated daemon home");
    let pool = Arc::new(
        crate::native_pools::build_serve("postgresql://test@127.0.0.1:9/gobby")
            .expect("unopened serve pool"),
    );
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let mut extensions = Extensions::new();
    let source = install_generation(&mut extensions, &pool, home.path());
    let context = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(pool),
        config,
        home: home.path().to_owned(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    let ai = context
        .extension::<Arc<AiState>>()
        .expect("shared AI state");
    let service = context
        .extension::<TextGenerationService>()
        .expect("shared generation service");
    publish_endpoint(&source, api_base);
    assert!(
        ai.config().is_some(),
        "production publisher accepted the fixture"
    );
    (service, Arc::clone(ai.as_ref()), source)
}

fn publish_endpoint(source: &ServeConfigSource, api_base: &str) {
    let active = ActiveState {
        revision: 1,
        document: serde_json::from_value(json!({
            "desired_values": {},
            "active_values": {
                "ai.generation.endpoints.synthetic-loopback.api_base": api_base,
                "ai.generation.endpoints.synthetic-loopback.model": MODEL,
                "ai.generation.endpoints.synthetic-loopback.protocol": "openai-compatible",
                "ai.generation.profile_defaults.feature_low": ["endpoint:synthetic-loopback/synthetic-model"],
            },
            "desired_overrides": {},
            "pending_restart_keys": [],
            "failed_live_keys": {},
            "desired_bindings": {},
            "active_bindings": {},
        }))
        .expect("fixture active config"),
    };
    publish_ai_config(
        Some(active),
        "synthetic-fixture",
        &source.snapshots,
        &source.invalid,
    );
}

fn request() -> TextGenerationRequest {
    TextGenerationRequest {
        prompt: "Summarize a synthetic session.".into(),
        profile: Some("feature_low".into()),
        ..Default::default()
    }
}

#[tokio::test]
async fn production_generation_reaches_granted_loopback() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = listener.local_addr().unwrap();
    let (service, _, _source) = installed_service(&format!("http://{local}/v1"));
    let app = Router::new().route(
        "/v1/chat/completions",
        post(async |headers: HeaderMap, body: Bytes| {
            assert!(!headers.contains_key(header::AUTHORIZATION));
            let payload: Value = serde_json::from_slice(&body).expect("generation request JSON");
            assert_eq!(payload["model"], MODEL);
            (
                [(header::CONTENT_TYPE, "application/json")],
                json!({"choices": [{"message": {"content": ANSWER}}]}).to_string(),
            )
        }),
    );
    let result = timeout(FIXTURE_TIMEOUT, async {
        tokio::select! {
            result = service.generate_result(request()) => result,
            _ = axum::serve(listener, app) => panic!("the loopback fixture stopped early"),
        }
    })
    .await
    .expect("synthetic generation completed within the fixture budget");
    assert!(
        matches!(&result, Ok(reply) if reply.text == ANSWER),
        "the daemon-installed generation service must reach a granted keyless endpoint: {result:?}"
    );
}

#[tokio::test]
async fn production_generation_refuses_ungranted_origin() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = listener.local_addr().unwrap();
    let (service, _, _source) = installed_service(&format!("https://{local}/v1"));
    let result = timeout(FIXTURE_TIMEOUT, service.generate_result(request()))
        .await
        .expect("the ungranted origin is refused within the fixture budget");
    assert!(
        matches!(&result, Err(GenerationError::Unavailable(_))),
        "TLS authority has no grant in this binding: {result:?}"
    );
    assert!(
        poll_fn(|cx| Poll::Ready(listener.poll_accept(cx)))
            .await
            .is_pending(),
        "the ungranted origin received no connection"
    );
}

#[tokio::test]
async fn production_generation_keeps_http_failure_classification() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = listener.local_addr().unwrap();
    let (service, _, _source) = installed_service(&format!("http://{local}/v1"));
    let app = Router::new().route(
        "/v1/chat/completions",
        post(async || StatusCode::BAD_GATEWAY),
    );
    let result = timeout(FIXTURE_TIMEOUT, async {
        tokio::select! {
            result = service.generate_result(request()) => result,
            _ = axum::serve(listener, app) => panic!("the loopback fixture stopped early"),
        }
    })
    .await
    .expect("the HTTP failure returned within the fixture budget");
    assert_eq!(
        result,
        Err(GenerationError::Failed("endpoint returned HTTP 502".into()))
    );
}

#[tokio::test]
async fn generation_authority_checks_origin_credentials_and_snapshot() {
    let allowed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let other = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", allowed.local_addr().unwrap());
    let wrong_base = format!("http://{}/v1", other.local_addr().unwrap());
    let (_, state, source) = installed_service(&base);
    let snapshot = state.config().expect("active endpoint snapshot");
    let request = |base: &str, headers| HostRequest {
        method: Method::POST,
        url: format!("{base}/chat/completions"),
        headers,
        body: Bytes::new(),
        timeouts: HostTimeouts {
            connect: FIXTURE_TIMEOUT,
            read: FIXTURE_TIMEOUT,
        },
    };
    let auth = HeaderMap::from_iter([(header::AUTHORIZATION, "fixture".parse().unwrap())]);
    for (origin, has_key, headers) in [
        (wrong_base.as_str(), false, HeaderMap::new()),
        (base.as_str(), true, HeaderMap::new()),
        (base.as_str(), false, auth),
    ] {
        let result = state
            .host()
            .send_generation(&snapshot, ENDPOINT, has_key, request(origin, headers))
            .await;
        assert!(matches!(result, Err(TransportError::Other(_))));
    }

    publish_endpoint(&source, &base);
    let result = state
        .host()
        .send_generation(&snapshot, ENDPOINT, false, request(&base, HeaderMap::new()))
        .await;
    assert!(matches!(result, Err(TransportError::Other(_))));
    assert_no_connection(&allowed).await;
    assert_no_connection(&other).await;
}

#[tokio::test]
async fn generation_cancels_exchange_when_its_snapshot_is_replaced() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let (service, _, source) = installed_service(&base);
    let received = Arc::new(tokio::sync::Notify::new());
    let app = Router::new().route(
        "/v1/chat/completions",
        post({
            let received = Arc::clone(&received);
            async move || {
                received.notify_one();
                std::future::pending::<&'static str>().await
            }
        }),
    );
    let result = timeout(FIXTURE_TIMEOUT, async {
        tokio::select! {
            result = async {
                let (result, ()) = tokio::join!(service.generate_result(request()), async {
                    received.notified().await;
                    publish_endpoint(&source, &base);
                });
                result
            } => result,
            _ = axum::serve(listener, app) => panic!("the loopback fixture stopped early"),
        }
    })
    .await
    .expect("snapshot replacement cancels the exchange before any HTTP response");
    assert!(result.is_err());
}

async fn assert_no_connection(listener: &TcpListener) {
    assert!(
        poll_fn(|cx| Poll::Ready(listener.poll_accept(cx)))
            .await
            .is_pending(),
        "the refused request received no connection"
    );
}
