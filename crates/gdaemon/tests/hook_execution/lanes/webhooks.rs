//! Rows for the webhooks lane: production [`Lanes`] binds the hook webhooks over the shared
//! configuration epoch. Each row drives the slot through `Lanes::webhooks()` against a local
//! endpoint; the composition, not this slot, orders the blocking call before the handlers and
//! the observer dispatch after them.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use axum::extract::State;
use axum::http::{StatusCode, Uri};
use axum::routing::post;
use axum::{Json, Router};
use gobby_agents::messaging::wake::LiveWakeDispatcher;
use gobby_core::family::{ConfigEpoch, ConfigEpochPublisher, config_channel};
use gobby_daemon::front_door::hook_execution::lanes::{LaneHandles, Lanes};
use gobby_daemon::hook_handlers::composer::provider_recovery::RecoveryJobs;
use gobby_daemon::lifecycle::worker_ops::WorkerOps;
use gobby_daemon::mcp::registry_hook::NativeToolsSlot;
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use gobby_sessions::StatusWorker;
use gobby_sessions::activity_pulse::ActivityPulse;
use gobby_workflows::event::{HookDecision, HookEvent, HookEventType, HookResponse, SessionSource};
use serde_json::{Map, Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

use super::super::{EXTERNAL, HUB, Hub, PROJECT, uuid};

/// How long a row waits for the slot to answer or drain its observer deliveries.
const DRAIN: Duration = Duration::from_secs(3);

/// A local webhook endpoint that records each request and answers by path.
struct Endpoint {
    url: String,
    requests: mpsc::UnboundedReceiver<(String, Value)>,
}

impl Endpoint {
    async fn start() -> Result<Self> {
        let socket = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", socket.local_addr()?);
        let (sender, requests) = mpsc::unbounded_channel();
        let router = Router::new()
            .route("/{*path}", post(answer))
            .with_state(sender);
        tokio::spawn(async move { axum::serve(socket, router).await });
        Ok(Self { url, requests })
    }

    fn at(&self, path: &str) -> String {
        format!("{}{path}", self.url)
    }

    /// The paths requested since the last read, in arrival order.
    fn paths(&mut self) -> Vec<String> {
        let mut paths = Vec::new();
        while let Ok((path, _)) = self.requests.try_recv() {
            paths.push(path);
        }
        paths
    }
}

async fn answer(
    State(sender): State<mpsc::UnboundedSender<(String, Value)>>,
    uri: Uri,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let _ = sender.send((uri.path().to_owned(), body));
    match uri.path() {
        "/deny" => (
            StatusCode::OK,
            Json(json!({"decision": "deny", "reason": "denied by lane fixture"})),
        ),
        "/broken" => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({}))),
        _ => (StatusCode::OK, Json(json!({"decision": "allow"}))),
    }
}

/// Production lanes over an unpublished configuration, with its publisher.
fn lanes(hub: &Hub) -> Result<(Lanes, Arc<ConfigEpochPublisher>)> {
    let (publisher, config) = config_channel(ConfigEpoch::unpublished());
    let handles = LaneHandles {
        pool: Arc::clone(&hub.pool),
        home: hub.home.clone(),
        user_home: hub.home.clone(),
        hub: uuid(HUB)?,
        config,
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        worker_ops: Arc::new(WorkerOps::new(tokio::sync::watch::channel(None).1)),
        activity: Arc::new(ActivityPulse::default()),
        transcripts: Arc::new(hub.transcripts.clone()),
        tools: Arc::new(NativeToolsSlot::default()),
        status: Arc::new(StatusWorker(Arc::new(|_, _| {}))),
        wake: Arc::new(LiveWakeDispatcher::default()),
        recovery: Arc::new(RecoveryJobs::new()),
        drain: None,
        coordinator: Arc::new(SessionCoordinator::default()),
        hold_open_interactions: None,
        broker: BroadcastBroker::default(),
    };
    Ok((Lanes::build(handles, None), publisher))
}

/// Publishes the webhook settings as the next configuration epoch.
async fn publish(
    config: &ConfigEpochPublisher,
    revision: i64,
    enabled: bool,
    endpoints: Value,
) -> Result<()> {
    publish_enablement(config, revision, json!(enabled), endpoints).await
}

/// Publishes the webhook settings with any enablement value, valid or not.
async fn publish_enablement(
    config: &ConfigEpochPublisher,
    revision: i64,
    enabled: Value,
    endpoints: Value,
) -> Result<()> {
    let values = json!({
        "hook_extensions.webhooks.enabled": enabled,
        "hook_extensions.webhooks.endpoints": endpoints,
    });
    let epoch = ConfigEpoch {
        revision,
        active_values: Arc::new(values.as_object().cloned().unwrap_or_default()),
    };
    let moved = config
        .reload(|| async { Ok::<_, Infallible>(epoch) })
        .await?;
    ensure!(
        moved,
        "the configuration epoch moved to revision {revision}"
    );
    Ok(())
}

fn event() -> HookEvent {
    HookEvent {
        event_type: HookEventType::BeforeAgent,
        session_id: EXTERNAL.to_owned(),
        source: SessionSource::Claude,
        timestamp: time::OffsetDateTime::UNIX_EPOCH,
        data: Map::new(),
        machine_id: Some(HUB.to_owned()),
        cwd: None,
        user_id: None,
        project_id: Some(PROJECT.to_owned()),
        task_id: None,
        workflow_id: None,
        metadata: Map::new(),
        lifecycle: Default::default(),
    }
}

fn deadline() -> Instant {
    Instant::now() + DRAIN
}

fn run(row: impl Future<Output = Result<()>>) -> Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(row)
}

/// A2: a blocking endpoint's denial comes back from the lane slot with the endpoint's reason.
#[test]
fn a_blocking_webhook_denial_reaches_the_slot_with_its_reason() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let (lanes, config) = lanes(&hub)?;
    run(async {
        let mut endpoint = Endpoint::start().await?;
        publish(
            &config,
            1,
            true,
            json!([{"name": "gate", "url": endpoint.at("/deny"), "can_block": true,
                    "retry_count": 0}]),
        )
        .await?;
        let denied = lanes
            .webhooks()
            .blocking(&event(), deadline())
            .await?
            .context("the blocking webhook denied the event")?;
        assert_eq!(
            (denied.decision, denied.reason.as_deref()),
            (HookDecision::Block, Some("denied by lane fixture"))
        );
        let (path, payload) = endpoint.requests.try_recv()?;
        assert_eq!(path, "/deny");
        assert_eq!(payload["event_type"], "before_agent");
        assert_eq!(payload["session_id"], EXTERNAL);
        Ok(())
    })
}

/// A3: a blocking endpoint that fails, under the default failure policy, lets the event through
/// after the slot called it.
#[test]
fn a_failing_blocking_webhook_fails_open_after_it_was_called() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let (lanes, config) = lanes(&hub)?;
    run(async {
        let mut endpoint = Endpoint::start().await?;
        publish(
            &config,
            1,
            true,
            json!([{"name": "gate", "url": endpoint.at("/broken"), "can_block": true,
                    "retry_count": 0}]),
        )
        .await?;
        let answer = lanes.webhooks().blocking(&event(), deadline()).await?;
        assert!(answer.is_none(), "a failing blocking webhook fails open");
        assert_eq!(endpoint.paths(), ["/broken"]);
        Ok(())
    })
}

/// A4: the observer dispatch delivers the exported response to a non-blocking endpoint, and
/// close drains it; the dispatch does not call the blocking endpoint.
#[test]
fn the_observer_dispatch_delivers_the_exported_response() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let (lanes, config) = lanes(&hub)?;
    run(async {
        let mut endpoint = Endpoint::start().await?;
        publish(
            &config,
            1,
            true,
            json!([
                {"name": "gate", "url": endpoint.at("/deny"), "can_block": true,
                 "retry_count": 0},
                {"name": "observer", "url": endpoint.at("/observer"), "retry_count": 0}
            ]),
        )
        .await?;
        let exported = HookResponse {
            context: Some("lane fixture context".into()),
            ..Default::default()
        };
        let webhooks = lanes.webhooks();
        webhooks.dispatch(&event(), &exported).await?;
        webhooks.close(DRAIN).await?;
        let (path, payload) = endpoint.requests.try_recv()?;
        assert_eq!(path, "/observer");
        assert_eq!(payload["session_id"], EXTERNAL);
        assert_eq!(payload["response"]["context"], "lane fixture context");
        assert!(endpoint.paths().is_empty(), "only the observer was called");
        Ok(())
    })
}

/// The exported response one phase dispatches, tagged with that phase.
fn tagged(phase: &str) -> HookResponse {
    HookResponse {
        context: Some(phase.to_owned()),
        ..Default::default()
    }
}

/// A5: an unpublished epoch, an invalid enablement and disabled webhooks send nothing from
/// either call, even with endpoints configured; the same lanes deliver once the live epoch
/// enables them. Each phase tags its observer input, and the requests are read only after the
/// slot drained, so a late delivery from a negative phase shows up under its own tag.
#[test]
fn negative_epochs_send_nothing_until_the_epoch_enables_webhooks() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let (lanes, config) = lanes(&hub)?;
    run(async {
        let mut endpoint = Endpoint::start().await?;
        let endpoints = json!([
            {"name": "gate", "url": endpoint.at("/deny"), "can_block": true, "retry_count": 0},
            {"name": "observer", "url": endpoint.at("/observer"), "retry_count": 0}
        ]);
        let webhooks = lanes.webhooks();
        let negative = [
            (0, json!(true), "unpublished"),
            (1, json!("yes"), "invalid"),
            (2, json!(false), "disabled"),
        ];
        for (revision, enabled, phase) in negative {
            publish_enablement(&config, revision, enabled, endpoints.clone()).await?;
            let answer = webhooks.blocking(&event(), deadline()).await?;
            assert!(answer.is_none(), "the {phase} epoch answers nothing");
            webhooks.dispatch(&event(), &tagged(phase)).await?;
        }

        publish(&config, 3, true, endpoints).await?;
        let denied = webhooks.blocking(&event(), deadline()).await?;
        assert_eq!(
            denied.map(|answer| answer.decision),
            Some(HookDecision::Block)
        );
        webhooks.dispatch(&event(), &tagged("enabled")).await?;
        webhooks.close(DRAIN).await?;

        let mut requests = Vec::new();
        while let Ok((path, payload)) = endpoint.requests.try_recv() {
            requests.push((path, payload["response"]["context"].clone()));
        }
        assert_eq!(
            requests,
            [
                ("/deny".to_owned(), Value::Null),
                ("/observer".to_owned(), json!("enabled")),
            ]
        );
        Ok(())
    })
}
