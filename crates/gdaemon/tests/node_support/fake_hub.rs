use anyhow::Result;
use axum::{
    Router,
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, Method, StatusCode},
    response::Response,
};
use serde_json::Value;
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
};
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle};

#[derive(Clone, Debug)]
pub struct RecordedRequest {
    pub method: Method,
    pub path: String,
    pub headers: HeaderMap,
    pub body: Value,
}

#[derive(Default)]
struct HubState {
    requests: Vec<RecordedRequest>,
    // Receipt time of each entry in `requests`, on the paused test clock.
    receipts: Vec<tokio::time::Instant>,
    scripts: HashMap<String, VecDeque<(StatusCode, Value)>>,
    barriers: HashMap<String, ReplyBarrier>,
}

struct ReplyBarrier {
    entered: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

pub struct FakeHub {
    pub origin: String,
    state: Arc<Mutex<HubState>>,
    server: JoinHandle<()>,
}

impl FakeHub {
    pub async fn start() -> Result<Self> {
        Self::with_routes(Router::new()).await
    }

    pub async fn with_routes(routes: Router) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}", listener.local_addr()?);
        let state = Arc::new(Mutex::new(HubState::default()));
        let app = routes.merge(Router::new().fallback(record).with_state(state.clone()));
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("fake hub server");
        });
        Ok(Self {
            origin,
            state,
            server,
        })
    }

    pub fn script(&self, path: &str, replies: Vec<(StatusCode, Value)>) {
        self.state
            .lock()
            .unwrap()
            .scripts
            .insert(path.to_owned(), replies.into());
    }

    /// Record the next request before waiting for the test to release its response.
    pub fn pause_next(&self, path: &str) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered, observed) = oneshot::channel();
        let (release, wait) = oneshot::channel();
        self.state.lock().unwrap().barriers.insert(
            path.to_owned(),
            ReplyBarrier {
                entered,
                release: wait,
            },
        );
        (observed, release)
    }

    /// Receipt time of each request, in arrival order, on the paused test clock.
    // Only the codex prompt tests read receipts. node_hooks includes this fake without them.
    #[allow(dead_code)]
    pub fn receipts(&self) -> Vec<tokio::time::Instant> {
        self.state.lock().unwrap().receipts.clone()
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.state.lock().unwrap().requests.clone()
    }

    pub fn disconnect(&self) {
        self.server.abort();
    }

    pub async fn shutdown(self) {
        self.disconnect();
        let _ = self.server.await;
    }
}

async fn record(State(state): State<Arc<Mutex<HubState>>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    // Admit oversized hook fixtures so ingress, rather than this fake, rejects them.
    let bytes = axum::body::to_bytes(body, 32 * 1024 * 1024).await.unwrap();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    let path = parts.uri.path().to_owned();
    let (status, body, barrier) = {
        let mut state = state.lock().unwrap();
        state.requests.push(RecordedRequest {
            method: parts.method,
            path: path.clone(),
            headers: parts.headers,
            body,
        });
        state.receipts.push(tokio::time::Instant::now());
        let (status, body) = state
            .scripts
            .get_mut(&path)
            .and_then(VecDeque::pop_front)
            .unwrap_or((StatusCode::NOT_FOUND, Value::Null));
        (status, body, state.barriers.remove(&path))
    };
    if let Some(barrier) = barrier {
        let _ = barrier.entered.send(());
        let _ = barrier.release.await;
    }
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap()
}
