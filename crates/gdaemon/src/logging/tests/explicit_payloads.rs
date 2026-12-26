use std::future::IntoFuture as _;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::post;
use gobby_core::admission::{Admission, Caller};
use gobby_core::family::{ContextParts, Extensions, FamilyContext};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_runtime::probe::{Host, ProbeEndpoint, probe};
use gobby_tasks::family::TasksFamily;
use serde_json::{Value, json};
use tower_service::Service as _;
use tracing::instrument::WithSubscriber as _;

#[tokio::test]
async fn task_read_outage_warning_omits_the_hub_endpoint() {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind a fixture listener");
    let address = listener.local_addr().expect("fixture address");
    let pool = Pool::build(
        &format!("postgresql://fixture@{address}/fixture?sslmode=disable"),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-log-fixture".into(),
            acquire_timeout: Duration::from_secs(2),
        },
    )
    .expect("construct the isolated fixture pool");

    let unbound = FamilyContext::unconfigured();
    let context = FamilyContext::new(ContextParts {
        publisher: unbound.publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::new(pool)),
        config: unbound.subscribe_config(),
        home: unbound.home().to_owned(),
        degraded: Default::default(),
        config_publisher: unbound.config_publisher(),
        startup: None,
        extensions: Extensions::new(),
    });
    let family = TasksFamily::new();
    RouteFamily::<()>::start(&family, &context)
        .await
        .expect("start the isolated task router");
    let request = Request::builder()
        .uri("/api/tasks")
        .extension(Admission::Admitted(Caller::BreakGlass))
        .body(Body::empty())
        .expect("task list request");
    let file = tempfile::NamedTempFile::new().expect("isolated log file");
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(Mutex::new(file.reopen().expect("fixture log writer")))
        .finish();
    let close = async move {
        let (stream, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("the pool attempted checkout")
            .expect("accept the pool's checkout");
        drop(stream);
    };
    let mut router = RouteFamily::<()>::router(&family);
    let (response, ()) = tokio::join!(router.call(request).with_subscriber(subscriber), close);
    assert_eq!(
        response.expect("task reply").status(),
        StatusCode::SERVICE_UNAVAILABLE
    );

    let log = std::fs::read_to_string(file.path()).expect("captured task warning");
    assert!(log.contains("no hub connection for a task read"));
    assert!(
        !log.contains(&address.to_string()),
        "task warning included the hub endpoint"
    );
}

#[tokio::test]
async fn optional_probe_warning_omits_the_provider_error_body() {
    const MARKER: &str = "synthetic-provider-secret-marker";
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind a fixture listener");
    let address = listener.local_addr().expect("fixture address");
    let router = axum::Router::new().route(
        "/v1/chat/completions",
        post(|axum::Json(request): axum::Json<Value>| async move {
            if request.get("response_format").is_some() {
                return (StatusCode::BAD_REQUEST, MARKER.to_owned());
            }
            let completion = json!({
                "choices": [{"message": {"content": "GOBBY_K3_TEXT_OK"}}]
            });
            (StatusCode::OK, completion.to_string())
        }),
    );

    let home = tempfile::tempdir().expect("isolated probe home");
    let host = Host {
        env: Vec::new(),
        home: home.path().to_owned(),
        sleep: Arc::new(|_| Box::pin(tokio::task::yield_now())),
    };
    let endpoint = ProbeEndpoint {
        name: "fixture endpoint".into(),
        protocol: "openai-compatible".into(),
        wire_api: "chat-completions".into(),
        api_base: format!("http://{address}/v1"),
        model: "fixture model".into(),
        api_key: Some("fixture-local-key".into()),
        tool_chat: false,
    };
    let file = tempfile::NamedTempFile::new().expect("isolated log file");
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(Mutex::new(file.reopen().expect("fixture log writer")))
        .finish();
    let result = tokio::select! {
        result = probe(&host, &endpoint, 5.0).with_subscriber(subscriber) => result,
        _ = axum::serve(listener, router).into_future() => panic!("fixture server exited"),
    };
    let outcome = result.expect("text probe succeeded before optional JSON probe");
    assert!(!outcome.probed_json);
    assert!(
        outcome
            .diagnostics
            .iter()
            .any(|(stage, message)| stage == "json" && message.contains(MARKER))
    );

    let log = std::fs::read_to_string(file.path()).expect("captured provider warning");
    assert!(log.contains("json probe failed"));
    assert!(
        !log.contains(MARKER),
        "probe warning included the response body"
    );
}
