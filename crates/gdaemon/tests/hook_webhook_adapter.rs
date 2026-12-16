use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{Json, Router, extract::State, http::Uri, routing::post};
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_daemon::hook_webhooks::HookWebhooks;
use gobby_ingress::pipeline::ordering::Webhooks;
use gobby_workflows::event::{HookDecision, HookEvent, HookEventType, HookResponse, SessionSource};
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle};

struct Receiver {
    url: String,
    requests: mpsc::UnboundedReceiver<(String, Value)>,
    server: JoinHandle<()>,
}

impl Receiver {
    async fn start() -> Self {
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        let (sender, requests) = mpsc::unbounded_channel();
        let router = Router::new()
            .route("/{*path}", post(webhook))
            .with_state(sender);
        let server = tokio::spawn(async move { axum::serve(socket, router).await.unwrap() });
        Self {
            url,
            requests,
            server,
        }
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn webhook(
    State(sender): State<mpsc::UnboundedSender<(String, Value)>>,
    uri: Uri,
    Json(body): Json<Value>,
) -> (axum::http::StatusCode, Json<Value>) {
    use axum::http::StatusCode;

    sender.send((uri.path().into(), body)).unwrap();
    if uri.path() == "/blank-reason" {
        return (StatusCode::BAD_REQUEST, Json(json!({"reason": "  "})));
    }
    let response = match uri.path() {
        "/deny" => json!({"decision": "deny", "reason": "  denied by fixture  "}),
        "/block" => json!({"decision": "block", "reason": "later decision"}),
        _ => json!({"decision": "allow"}),
    };
    (StatusCode::OK, Json(response))
}

fn adapter(endpoints: Value) -> HookWebhooks {
    let values = json!({
        "hook_extensions.webhooks.enabled": true,
        "hook_extensions.webhooks.endpoints": endpoints,
    });
    let (_publisher, config) = config_channel(ConfigEpoch {
        revision: 1,
        active_values: Arc::new(values.as_object().unwrap().clone()),
    });
    HookWebhooks::new(config)
}

fn event() -> HookEvent {
    HookEvent {
        event_type: HookEventType::BeforeAgent,
        session_id: "fixture-session".into(),
        source: SessionSource::Claude,
        timestamp: OffsetDateTime::UNIX_EPOCH,
        data: Default::default(),
        machine_id: None,
        cwd: None,
        user_id: None,
        project_id: None,
        task_id: None,
        workflow_id: None,
        metadata: Default::default(),
        lifecycle: Default::default(),
    }
}

#[tokio::test]
async fn blocking_delivers_in_order_and_returns_the_first_denial() {
    let mut receiver = Receiver::start().await;
    let adapter = adapter(json!([
        {"name": "first", "url": format!("{}/deny", receiver.url), "can_block": true,
         "events": ["BEFORE-AGENT"], "retry_count": 0},
        {"name": "other event", "url": format!("{}/filtered", receiver.url), "can_block": true,
         "events": ["after_agent"], "retry_count": 0},
        {"name": "second", "url": format!("{}/block", receiver.url), "can_block": true,
         "retry_count": 0},
        {"name": "observer", "url": format!("{}/observer", receiver.url), "retry_count": 0}
    ]));
    let response = adapter
        .blocking(&event(), Instant::now() + Duration::from_secs(3))
        .await
        .unwrap()
        .expect("the blocking webhook denied the event");
    assert_eq!(response.decision, HookDecision::Block);
    assert_eq!(response.reason.as_deref(), Some("denied by fixture"));
    let (path, payload) = receiver.requests.try_recv().unwrap();
    assert_eq!(path, "/deny");
    assert_eq!(payload["event_type"], "before_agent");
    assert_eq!(payload["session_id"], "fixture-session");
    assert!(payload.get("response").is_none());
    assert_eq!(receiver.requests.try_recv().unwrap().0, "/block");
    assert!(receiver.requests.try_recv().is_err());
}

#[tokio::test]
async fn blocking_failures_respect_each_endpoints_failure_policy() {
    let mut receiver = Receiver::start().await;
    for fail_closed in [false, true] {
        let adapter = adapter(json!([
            {"name": "budget", "url": format!("{}/deny", receiver.url), "can_block": true,
             "fail_closed": fail_closed, "retry_count": 0}
        ]));
        let response = adapter.blocking(&event(), Instant::now()).await.unwrap();
        assert_eq!(
            response.map(|value| value.decision),
            fail_closed.then_some(HookDecision::Block)
        );
    }
    assert!(receiver.requests.try_recv().is_err());

    let adapter = adapter(json!([
        {"name": "blank reason", "url": format!("{}/blank-reason", receiver.url),
         "can_block": true, "fail_closed": true, "retry_count": 0}
    ]));
    let response = adapter
        .blocking(&event(), Instant::now() + Duration::from_secs(3))
        .await
        .unwrap()
        .expect("fail-closed HTTP error blocks the event");
    assert_eq!(
        (response.decision, response.reason.as_deref()),
        (
            HookDecision::Block,
            Some(
                "Blocking webhook denied before_agent without providing a reason. Inspect webhook responses for the blocking endpoint."
            )
        )
    );
}

#[tokio::test]
async fn observer_delivery_includes_response_and_drains_on_close() {
    let mut receiver = Receiver::start().await;
    let adapter = adapter(json!([
        {"name": "blocking", "url": format!("{}/deny", receiver.url), "can_block": true,
         "retry_count": 0},
        {"name": "observer", "url": format!("{}/observer", receiver.url), "retry_count": 0}
    ]));
    let response = HookResponse {
        context: Some("fixture context".into()),
        ..Default::default()
    };
    adapter.dispatch(&event(), &response).await.unwrap();
    adapter.close(Duration::from_secs(3)).await.unwrap();
    let (path, payload) = receiver.requests.try_recv().unwrap();
    assert_eq!(path, "/observer");
    assert_eq!(payload["response"]["context"], "fixture context");
    assert!(receiver.requests.try_recv().is_err());
}
