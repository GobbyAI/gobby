//! Rows for the webhooks lane: production [`Lanes`] binds the hook webhooks over the shared
//! configuration epoch. Each row drives the slot through `Lanes::webhooks()` against a local
//! endpoint; the composition, not this slot, orders the blocking call before the handlers and
//! the observer dispatch after them. The broadcast rows drive `Lanes::broadcast()` against
//! observers registered on the broker the lanes were built over.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use axum::extract::State;
use axum::http::{StatusCode, Uri};
use axum::routing::post;
use axum::{Json, Router};
use chrono::Utc;
use gobby_agents::attention::AttentionStore;
use gobby_agents::messaging::wake::LiveWakeDispatcher;
use gobby_core::admission::Confinement;
use gobby_core::family::{ConfigEpoch, ConfigEpochPublisher, config_channel};
use gobby_core::hook_ledger::EpochScope;
use gobby_daemon::front_door::hook_execution::lanes::{LaneHandles, Lanes};
use gobby_daemon::hook_handlers::composer::provider_recovery::RecoveryJobs;
use gobby_daemon::lifecycle::stop::control::StopControl;
use gobby_daemon::lifecycle::worker_ops::WorkerOps;
use gobby_daemon::mcp::registry_hook::NativeToolsSlot;
use gobby_daemon::websocket::broker::{
    Batch, BroadcastBroker, BroadcastBrokerPublisher, ConnectionId, Registration,
};
use gobby_daemon::websocket::subscriptions::EntryMode;
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use gobby_ingress::sessions::lookup::{BindingOrigin, BindingRow, BoundSession, bind_lookup_row};
use gobby_sessions::StatusWorker;
use gobby_sessions::activity_pulse::ActivityPulse;
use gobby_sessions::model::SessionRow;
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use gobby_workflows::event::{HookDecision, HookEvent, HookEventType, HookResponse, SessionSource};
use serde_json::{Map, Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

use super::super::{EXTERNAL, HUB, Hub, NODE_PROJECT, PROJECT, SESSION, uuid};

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
    lanes_over(hub, BroadcastBroker::default())
}

/// [`lanes`] over a broker the row registers its observers on.
fn lanes_over(hub: &Hub, broker: BroadcastBroker) -> Result<(Lanes, Arc<ConfigEpochPublisher>)> {
    let (publisher, config) = config_channel(ConfigEpoch::unpublished());
    let handles = LaneHandles {
        comms_mirror_read: None,
        attached_speech: None,
        pool: Arc::clone(&hub.pool),
        home: hub.home.clone(),
        user_home: hub.home.clone(),
        hub: uuid(HUB)?,
        config,
        publisher: Arc::new(BroadcastBrokerPublisher::new(broker.clone())),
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
        broker,
        stop: StopControl::new().0,
        attention: Arc::new(AttentionStore::new(
            Arc::clone(&hub.pool),
            || (Utc::now(), Instant::now()),
            |_| Box::pin(async {}),
        )),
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
    publish_values(config, revision, values).await
}

/// Publishes `values` as the whole of the next configuration epoch.
async fn publish_values(config: &ConfigEpochPublisher, revision: i64, values: Value) -> Result<()> {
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

/// A session no row stores: the foreign observer's binding.
const FOREIGN_SESSION: &str = "22222222-3333-4444-8555-666666666666";

/// The frame that ends an observer's reading: it is queued after every broadcast frame.
const LAST: &str = "last";

/// One WebSocket observer on the broker, with the frames its connection was sent.
pub(crate) struct Observer {
    registration: Registration,
    frames: mpsc::UnboundedReceiver<Message>,
}

impl Observer {
    fn register(broker: &BroadcastBroker, id: u64, confined: bool) -> Result<Self> {
        let (tx, frames) = mpsc::unbounded_channel();
        let sink = futures_util::sink::unfold(tx, |tx, message: Message| async move {
            tx.send(message)?;
            Ok::<_, mpsc::error::SendError<Message>>(tx)
        });
        let registration = broker
            .register(
                ConnectionId::new(id),
                EntryMode::Browser,
                confined,
                Box::pin(sink),
                || {},
            )
            .ok()
            .context("a fresh connection registers")?;
        Ok(Self {
            registration,
            frames,
        })
    }

    /// An observer whose cookie is bound to one session of one project.
    pub(crate) fn confined(
        broker: &BroadcastBroker,
        id: u64,
        project: &str,
        session: &str,
    ) -> Result<Self> {
        let observer = Self::register(broker, id, true)?;
        let confinement = Confinement {
            user_id: "fixture-user".to_owned(),
            project_id: project.to_owned(),
            session_id: Some(session.to_owned()),
            run_id: None,
            expires_at: i64::MAX,
        };
        broker
            .subscribe_confined_hook_observation(&observer.registration, &confinement)
            .ok()
            .context("the session observer subscribes")?;
        Ok(observer)
    }

    /// Every frame sent to this observer so far.
    pub(crate) async fn received(&mut self, broker: &BroadcastBroker) -> Result<Vec<Value>> {
        let last = Batch::text(LAST.into()).ok().context("a small batch")?;
        broker.reply(&self.registration, last);
        let mut received = Vec::new();
        loop {
            let message = tokio::time::timeout(DRAIN, self.frames.recv())
                .await?
                .context("the connection stays open")?;
            let text = message.to_text()?;
            if text == LAST {
                return Ok(received);
            }
            received.push(serde_json::from_str(text)?);
        }
    }
}

/// A session start of the stored session, with the binding and row admission hands the door.
async fn admitted(hub: &Hub) -> Result<(HookEvent, BoundSession, SessionRow)> {
    let id = uuid(SESSION)?;
    let rows = hub
        .pool
        .transaction(None, async |tx| {
            session_rows(tx, SessionSelector::SessionIds(&[id]), RowLock::None).await
        })
        .await?;
    let row = rows.into_iter().next().context("the stored session")?;
    let mut event = HookEvent {
        event_type: HookEventType::SessionStart,
        data: Map::from_iter([("source".to_owned(), json!("startup"))]),
        ..event()
    };
    let bound = bind_lookup_row(
        &mut event,
        EpochScope::Local,
        HUB,
        Some(BindingRow {
            id: SESSION.to_owned(),
            machine_id: Some(HUB.to_owned()),
            project_id: PROJECT.to_owned(),
            source: "claude".to_owned(),
            external_id: EXTERNAL.to_owned(),
            session_type: "terminal".to_owned(),
            terminal_context: None,
        }),
        BindingOrigin::Ordinary,
    )
    .context("the stored session binds")?;
    Ok((event, bound, row))
}

/// A1: one broadcast sends one frame, with the exported response, to the observer bound to the
/// admitted session. Observers bound to another session or another project are sent nothing, and
/// an unadmitted event reaches no bound observer.
#[test]
fn a_broadcast_reaches_only_the_admitted_sessions_observer_once() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    run(async {
        let broker = BroadcastBroker::default();
        let (lanes, config) = lanes_over(&hub, broker.clone())?;
        publish_values(&config, 1, json!({})).await?;
        let mut exact = Observer::confined(&broker, 1, PROJECT, SESSION)?;
        let mut foreign_session = Observer::confined(&broker, 2, PROJECT, FOREIGN_SESSION)?;
        let mut foreign_project = Observer::confined(&broker, 3, NODE_PROJECT, SESSION)?;
        let (event, bound, row) = admitted(&hub).await?;
        let scope = EpochScope::Local;

        lanes
            .broadcast()
            .broadcast(&scope, None, &event, &tagged("unadmitted"))
            .await;
        lanes
            .broadcast()
            .broadcast(&scope, Some((&bound, &row)), &event, &tagged("admitted"))
            .await;

        let frames = exact.received(&broker).await?;
        assert_eq!(frames.len(), 1, "one admitted broadcast, one frame");
        assert_eq!(frames[0]["type"], "hook_event");
        assert_eq!(frames[0]["event_type"], "session-start");
        assert_eq!(frames[0]["session_id"], EXTERNAL);
        assert_eq!(frames[0]["result"]["additionalContext"], "admitted");
        assert!(foreign_session.received(&broker).await?.is_empty());
        assert!(foreign_project.received(&broker).await?.is_empty());
        Ok(())
    })
}

/// A1: each broadcast reads its settings from the epoch then current. An unpublished epoch and
/// disabled, invalid or unselecting settings send nothing; absent settings take the defaults. With
/// the payload off, only the envelope is sent.
#[test]
fn each_broadcast_follows_the_current_epochs_websocket_settings() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    run(async {
        let broker = BroadcastBroker::default();
        let (lanes, config) = lanes_over(&hub, broker.clone())?;
        let mut observer = Observer::register(&broker, 1, false)?;
        broker.add_subscriptions(ConnectionId::new(1), vec!["hook_event".to_owned()]);
        let (event, bound, row) = admitted(&hub).await?;
        let send = async |phase: &str| {
            lanes
                .broadcast()
                .broadcast(
                    &EpochScope::Local,
                    Some((&bound, &row)),
                    &event,
                    &tagged(phase),
                )
                .await;
        };

        send("unpublished").await;
        let silent = [
            (
                json!({"hook_extensions.websocket.enabled": false}),
                "disabled",
            ),
            (
                json!({"hook_extensions.websocket.enabled": "maybe"}),
                "invalid enablement",
            ),
            (
                json!({"hook_extensions.websocket.broadcast_events": "stop"}),
                "invalid events",
            ),
            (
                json!({"hook_extensions.websocket.include_payload": "maybe"}),
                "invalid payload",
            ),
            (
                json!({"hook_extensions.websocket.broadcast_events": ["stop"]}),
                "unselected",
            ),
        ];
        for (revision, (values, phase)) in (1..).zip(silent) {
            publish_values(&config, revision, values).await?;
            send(phase).await;
        }
        publish_values(&config, 6, json!({})).await?;
        send("defaults").await;
        let bare = json!({"hook_extensions.websocket.include_payload": false});
        publish_values(&config, 7, bare).await?;
        send("bare").await;

        let frames = observer.received(&broker).await?;
        assert_eq!(frames.len(), 2, "only the last two epochs broadcast");
        assert_eq!(frames[0]["result"]["additionalContext"], "defaults");
        assert_eq!(frames[1]["event_type"], "session-start");
        let envelope = frames[1].as_object().context("a frame object")?;
        let mut keys: Vec<_> = envelope.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["event_type", "timestamp", "type"], "no payload");
        Ok(())
    })
}
