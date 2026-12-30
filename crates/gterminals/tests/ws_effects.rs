//! What the terminal WebSocket handlers send, publish and settle over synthetic effects.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::admission::Caller;
use gobby_core::family::websocket::{
    WsClaimPort, WsConnection, WsConnectionId, WsFrame, WsSendRefused, WsSender,
};
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
    PublishRefused, config_channel,
};
use gobby_core::route_family::BoxFut;
use gobby_terminals::control::Snapshot;
use gobby_terminals::frames::{
    ClientMessage, FrameError, RenderEncoding, RgbColor, ServerMessage, TerminalFrame,
    ThemeDeclaration,
};
use gobby_terminals::inventory::InventoryQuery;
use gobby_terminals::leases::Registry;
use gobby_terminals::repository::{self, State, Terminal};
use gobby_terminals::turn_observer::{OperatorWriteOutcome, TerminalTurnObserver};
use gobby_terminals::write::{BoxFuture, Kind};
use gobby_terminals::ws::{
    AttachFailure, CreateOutcome, CreateTerminal, EffectUnavailable, FrameControl, FrameStream,
    HOST_UPGRADE_BUDGET, HostFrame, Locator, OperatorWrite, TerminalEffects, TerminalHandle,
    TerminalLease, TerminalWs,
};
use serde_json::{Value, json};
use tokio::sync::{Notify, OwnedMutexGuard, mpsc};
use uuid::Uuid;

use super::common::{Hub, terminal};

#[path = "ws_effects/lost_authority.rs"]
mod lost_authority;

const TERMINAL: Uuid = Uuid::from_u128(3);
const EPOCH: &str = "fixture-host-epoch";

#[tokio::test]
async fn terminal_inventory_queries_stable_pages_and_fences_dimensions() -> anyhow::Result<()> {
    let hub = Hub::new().await?;
    let pool = hub.coordinator_pool()?;
    let mut first = row();
    first.id = Uuid::from_u128(11);
    first.locator = Some(json!({"host_terminal_id": "slot-11"}));
    first.locator_key = Some(format!("native:{EPOCH}:slot-11"));
    let mut second = terminal();
    second.id = Uuid::from_u128(12);
    second.machine_id = first.machine_id;
    second.project_id = first.project_id;
    let mut other_project = terminal();
    other_project.machine_id = first.machine_id;
    let other_machine = terminal();
    for row in [&second, &first, &other_project, &other_machine] {
        hub.insert(row).await?;
    }
    let query = InventoryQuery {
        machine: first.machine_id,
        projects: Some(vec![first.project_id]),
        states: vec![State::Pending, State::Live],
        backend: Some(first.backend),
        before: None,
        limit: 1,
    };
    let page = pool
        .transaction(None, async |tx| {
            repository::inventory(tx, query.clone()).await
        })
        .await?;
    assert_eq!(page.rows, [first.clone()]);
    assert!(page.has_more);
    let next = InventoryQuery {
        before: Some((first.created_at, first.id)),
        ..query
    };
    let page = pool
        .transaction(None, async |tx| repository::inventory(tx, next).await)
        .await?;
    assert_eq!(page.rows, [second]);
    assert!(!page.has_more);

    let mut stale = first.clone();
    stale.attempt_generation -= 1;
    pool.transaction(None, async |tx| {
        repository::record_dimensions(tx, &stale, 25, 80).await
    })
    .await?;
    assert_eq!(hub.get(first.id).await?, first);
    pool.transaction(None, async |tx| {
        repository::record_dimensions(tx, &first, 25, 80).await
    })
    .await?;
    let resized = hub.get(first.id).await?;
    assert_eq!((resized.rows, resized.cols), (Some(25), Some(80)));
    Ok(())
}

fn row() -> Terminal {
    Terminal {
        id: TERMINAL,
        state: State::Live,
        host_epoch: Some(EPOCH.into()),
        ..terminal()
    }
}

fn locator(epoch: &str, generation: u64) -> Locator {
    Locator {
        host_epoch: epoch.into(),
        generation: Some(generation),
        frame_socket: PathBuf::from("/fixture/gterm-frames.sock"),
        host_terminal_id: Some("host-terminal".into()),
        capabilities: vec!["terminal_theme".into(), "other".into()],
    }
}

/// Ends with a closed stream once its sender is dropped.
struct Stream(
    mpsc::UnboundedReceiver<HostFrame>,
    Option<Arc<dyn FrameControl>>,
);

impl FrameStream for Stream {
    fn recv(&mut self) -> BoxFuture<'_, Result<HostFrame, FrameError>> {
        Box::pin(async { self.0.recv().await.ok_or(FrameError::Closed) })
    }

    fn control(&self) -> Option<Arc<dyn FrameControl>> {
        self.1.clone()
    }
}

struct FrameCommands(mpsc::UnboundedSender<ClientMessage>);

impl FrameControl for FrameCommands {
    fn send<'a>(&'a self, message: &'a ClientMessage) -> BoxFuture<'a, Result<(), FrameError>> {
        Box::pin(async { self.0.send(message.clone()).map_err(|_| FrameError::Closed) })
    }
}

#[derive(Default)]
struct SizingProbe {
    commands: Mutex<Vec<(u16, u16)>>,
    dimensions: Mutex<Option<(u16, u16)>>,
    refuse_next_resize: AtomicBool,
    refuse_records: AtomicBool,
    authority_lost: AtomicBool,
}

struct Effects {
    /// Answered in order. The last answer repeats.
    locators: Mutex<VecDeque<Result<Locator, AttachFailure>>>,
    streams: Mutex<VecDeque<Stream>>,
    open_refusal: Option<AttachFailure>,
    window: Duration,
    sizing: Option<Arc<SizingProbe>>,
    writing: Option<Arc<WriteProbe>>,
}

#[derive(Default)]
struct WriteProbe {
    calls: Mutex<Vec<(Uuid, OperatorWrite)>>,
    answers: Mutex<VecDeque<OperatorWriteOutcome>>,
    gate: Option<WriteGate>,
}

/// A lease whose effects no test reaches.
pub(super) fn idle_lease() -> Arc<TerminalLease> {
    TerminalLease::new(Arc::new(Effects::new([], 0).0))
}

#[derive(Default)]
struct WriteGate {
    started: Notify,
    finish: Notify,
}

impl Effects {
    /// Effects with one stream per sender returned.
    fn new(
        locators: impl IntoIterator<Item = Result<Locator, AttachFailure>>,
        streams: usize,
    ) -> (Self, VecDeque<mpsc::UnboundedSender<HostFrame>>) {
        let (senders, receivers): (VecDeque<_>, VecDeque<_>) = (0..streams)
            .map(|_| {
                let (sender, receiver) = mpsc::unbounded_channel();
                (sender, Stream(receiver, None))
            })
            .unzip();
        let effects = Self {
            locators: Mutex::new(locators.into_iter().collect()),
            streams: Mutex::new(receivers),
            open_refusal: None,
            window: HOST_UPGRADE_BUDGET,
            sizing: None,
            writing: None,
        };
        (effects, senders)
    }

    fn frame_commands(&mut self) -> Vec<mpsc::UnboundedReceiver<ClientMessage>> {
        self.streams
            .get_mut()
            .expect("streams")
            .iter_mut()
            .map(|stream| {
                let (commands, receipts) = mpsc::unbounded_channel();
                stream.1 = Some(Arc::new(FrameCommands(commands)));
                receipts
            })
            .collect()
    }
}

impl TerminalEffects for Effects {
    fn operator_write<'a>(
        &'a self,
        _: &'a OwnedMutexGuard<()>,
        terminal: &'a Terminal,
        request: &'a OperatorWrite,
    ) -> BoxFuture<'a, Result<OperatorWriteOutcome, EffectUnavailable>> {
        Box::pin(async move {
            let probe = self.writing.as_ref().ok_or(EffectUnavailable)?;
            let first = {
                let mut calls = probe.calls.lock().expect("operator calls");
                calls.push((terminal.id, request.clone()));
                calls.len() == 1
            };
            if first && let Some(gate) = &probe.gate {
                gate.started.notify_one();
                gate.finish.notified().await;
            }
            let answer = probe.answers.lock().expect("operator replies").pop_front();
            Ok(answer.unwrap_or(OperatorWriteOutcome::Delivered))
        })
    }

    fn terminal(&self, id: Uuid) -> BoxFuture<'_, Result<Option<Terminal>, EffectUnavailable>> {
        Box::pin(async move {
            Ok((id == TERMINAL).then(|| {
                let mut terminal = row();
                if let Some(probe) = &self.sizing
                    && let Some((rows, cols)) = *probe.dimensions.lock().expect("dimensions")
                {
                    terminal.rows = Some(rows.into());
                    terminal.cols = Some(cols.into());
                }
                terminal
            }))
        })
    }

    fn resize<'a>(
        &'a self,
        terminal: &'a Terminal,
        rows: u16,
        cols: u16,
    ) -> BoxFuture<'a, Result<(), EffectUnavailable>> {
        Box::pin(async move {
            assert_eq!(terminal.id, TERMINAL);
            let probe = self.sizing.as_ref().expect("sizing probe");
            probe
                .commands
                .lock()
                .expect("host commands")
                .push((rows, cols));
            if probe.refuse_next_resize.swap(false, Ordering::Relaxed) {
                return Err(EffectUnavailable);
            }
            Ok(())
        })
    }

    fn record_dimensions(
        &self,
        terminal: Uuid,
        rows: u16,
        cols: u16,
    ) -> BoxFuture<'_, Result<(), EffectUnavailable>> {
        Box::pin(async move {
            assert_eq!(terminal, TERMINAL);
            let probe = self.sizing.as_ref().expect("sizing probe");
            if probe.refuse_records.load(Ordering::Relaxed) {
                return Err(EffectUnavailable);
            }
            *probe.dimensions.lock().expect("dimensions") = Some((rows, cols));
            Ok(())
        })
    }

    fn authority_lost(&self) -> bool {
        self.sizing
            .as_ref()
            .is_some_and(|probe| probe.authority_lost.load(Ordering::Relaxed))
    }

    fn machine_owner(&self, _: Uuid) -> BoxFuture<'_, Result<Option<Uuid>, EffectUnavailable>> {
        panic!("a break-glass caller is bound to no user")
    }

    fn locate<'a>(&'a self, _: &'a Terminal) -> BoxFuture<'a, Result<Locator, AttachFailure>> {
        Box::pin(async {
            let mut locators = self.locators.lock().expect("locators");
            if locators.len() > 1 {
                locators.pop_front().expect("a queued answer")
            } else {
                locators.front().cloned().expect("a last answer")
            }
        })
    }

    fn open<'a>(
        &'a self,
        _: &'a Locator,
        _: RenderEncoding,
    ) -> BoxFuture<'a, Result<Box<dyn FrameStream>, AttachFailure>> {
        Box::pin(async {
            if let Some(refusal) = self.open_refusal {
                return Err(refusal);
            }
            let stream = self.streams.lock().expect("streams").pop_front();
            Ok(Box::new(stream.expect("no stream is left to open")) as Box<dyn FrameStream>)
        })
    }

    fn history<'a>(
        &'a self,
        _: &'a Terminal,
    ) -> BoxFuture<'a, Result<Snapshot, EffectUnavailable>> {
        Box::pin(async { Ok(Snapshot::default()) })
    }

    fn create(&self, _: CreateTerminal) -> BoxFuture<'_, CreateOutcome> {
        Box::pin(async {
            CreateOutcome {
                terminal_id: Some(TERMINAL),
                success: true,
                error: None,
                error_detail: None,
            }
        })
    }

    fn kill<'a>(&'a self, _: &'a Terminal) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(async { Ok(true) })
    }

    fn reopen_window(&self) -> Duration {
        self.window
    }
}

/// Refuses every broadcast once its receiver is gone.
pub(super) struct Published(pub(super) mpsc::UnboundedSender<Value>);

impl FramePublisher for Published {
    fn publish_frames(&self, filter: &Value, frames: Vec<String>) -> Result<(), PublishRefused> {
        let [frame] = frames.as_slice() else {
            panic!("a terminal event is one frame");
        };
        let frame: Value = serde_json::from_str(frame).expect("event JSON");
        assert_eq!(&frame, filter);
        self.0.send(frame).map_err(|_| PublishRefused)
    }
}

struct Socket(mpsc::UnboundedSender<Value>);

impl WsSender for Socket {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        let WsFrame::Text(text) = frame else {
            panic!("the family sends text frames");
        };
        let frame = serde_json::from_str(&text).expect("frame JSON");
        let sent = self.0.send(frame).map_err(|_| WsSendRefused);
        Box::pin(async move { sent })
    }

    fn close(&self, _: u16, reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        panic!("unexpected close: {reason}")
    }
}

struct Fixture {
    port: Arc<dyn WsClaimPort>,
    lease: Arc<TerminalLease>,
    published: mpsc::UnboundedReceiver<Value>,
}

impl Fixture {
    fn new(effects: Effects) -> Self {
        Self::with(effects, Extensions::new())
    }

    fn with(effects: Effects, mut extensions: Extensions) -> Self {
        let lease = TerminalLease::new(Arc::new(effects));
        let handle = TerminalHandle::default();
        handle.bind(Arc::clone(&lease));
        extensions.insert(handle);
        let (publisher, published) = mpsc::unbounded_channel();
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let context = FamilyContext::new(ContextParts {
            publisher: Arc::new(Published(publisher)),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: None,
            config,
            home: PathBuf::new(),
            degraded: DegradedServices::default(),
            config_publisher,
            startup: None,
            extensions,
        });
        Self {
            port: TerminalWs::ports(Arc::new(context))
                .claims
                .expect("the family claims messages"),
            lease,
            published,
        }
    }

    async fn send(&self, client: &Client, kind: &'static str, mut payload: Value) {
        payload["type"] = json!(kind);
        payload["terminal_id"] = json!(TERMINAL);
        self.port
            .handle(&client.connection, kind, payload)
            .await
            .unwrap_or_else(|error| panic!("native handler for {kind} failed: {error:?}"));
    }

    /// Attach and return the accepted result.
    async fn attach(&self, client: &mut Client, delivery: &str) -> Value {
        let payload = json!({"frame_delivery": delivery});
        self.send(client, "terminal_attach", payload).await;
        let result = client.next("terminal_attach_result").await;
        assert_eq!(result["success"], true, "{result}");
        result
    }
}

struct Client {
    connection: WsConnection,
    frames: mpsc::UnboundedReceiver<Value>,
}

impl Client {
    fn new(id: u64) -> Self {
        let (sender, frames) = mpsc::unbounded_channel();
        Self {
            connection: WsConnection {
                id: WsConnectionId::new(id),
                caller: Caller::BreakGlass,
                sender: Arc::new(Socket(sender)),
            },
            frames,
        }
    }

    async fn next(&mut self, kind: &str) -> Value {
        let frame = self.frames.recv().await.expect("an open socket");
        assert_eq!(frame["type"], kind, "{frame}");
        frame
    }
}

fn output(text: &str) -> HostFrame {
    HostFrame {
        message: ServerMessage::Terminal(TerminalFrame {
            seq: 1,
            width: 80,
            height: 24,
            full: true,
            bytes: text.as_bytes().to_vec(),
        }),
        raw: Vec::new(),
    }
}

#[tokio::test]
async fn control_refusal_omits_an_unknown_lease_generation() {
    let (effects, _) = Effects::new([Ok(locator(EPOCH, 1))], 0);
    let fixture = Fixture::new(effects);
    let mut client = Client::new(1);
    let attachment_id = fixture.attach(&mut client, "direct").await["attachment_id"].clone();
    fixture
        .send(
            &client,
            "terminal_take_control",
            json!({"attachment_id": attachment_id}),
        )
        .await;
    let granted = client.next("terminal_control_result").await;
    assert_eq!(granted["granted"], true);
    assert!(granted["lease_generation"].as_u64().is_some());

    let unknown_id = Uuid::nil().to_string();
    fixture
        .send(
            &client,
            "terminal_take_control",
            json!({"attachment_id": unknown_id}),
        )
        .await;
    let refused = client.next("terminal_control_result").await;
    assert_eq!(refused["attachment_id"], unknown_id);
    assert_eq!(refused["granted"], false);
    assert_eq!(refused["reason"], "stale_attachment");
    assert!(refused.get("lease_generation").is_none(), "{refused}");
}

#[tokio::test]
async fn focus_is_recorded_for_the_creating_connection_only() {
    let (effects, _) = Effects::new([Ok(locator(EPOCH, 1))], 0);
    let fixture = Fixture::new(effects);
    let mut client = Client::new(1);
    let id = fixture.attach(&mut client, "direct").await["attachment_id"].clone();
    let take = json!({"attachment_id": id});
    fixture.send(&client, "terminal_take_control", take).await;
    assert_eq!(
        client.next("terminal_control_result").await["granted"],
        true
    );

    let registry = fixture.lease.registry();
    let focus = |focused: bool| json!({"attachment_id": id, "focused": focused});
    let mut other = Client::new(2);
    fixture.send(&other, "terminal_focus", focus(true)).await;
    assert!(!registry.focus_held(TERMINAL).await);
    fixture.send(&client, "terminal_focus", focus(true)).await;
    assert!(registry.focus_held(TERMINAL).await);
    fixture.send(&other, "terminal_focus", focus(false)).await;
    assert!(registry.focus_held(TERMINAL).await);
    fixture.send(&client, "terminal_focus", focus(false)).await;
    assert!(!registry.focus_held(TERMINAL).await);
    assert!(client.frames.try_recv().is_err(), "focus has no reply");
    assert!(other.frames.try_recv().is_err(), "focus has no reply");
}

#[tokio::test]
async fn terminal_viewport_does_not_resize_without_sizing_ownership() {
    let (mut effects, _frames) = Effects::new([Ok(locator(EPOCH, 1))], 2);
    let probe = Arc::new(SizingProbe::default());
    effects.sizing = Some(Arc::clone(&probe));
    let mut commands = effects.frame_commands().into_iter();
    let mut holder_commands = commands.next().expect("holder frame commands");
    let mut viewer_commands = commands.next().expect("viewer frame commands");
    let fixture = Fixture::new(effects);
    let mut holder = Client::new(1);
    let mut viewer = Client::new(2);
    let holder_id = fixture.attach(&mut holder, "proxy").await["attachment_id"].clone();
    let viewer_id = fixture.attach(&mut viewer, "proxy").await["attachment_id"].clone();
    assert_eq!(
        holder.next("terminal_attach_history").await["attachment_id"],
        holder_id
    );
    assert_eq!(
        viewer.next("terminal_attach_history").await["attachment_id"],
        viewer_id
    );

    fixture
        .send(
            &holder,
            "terminal_take_control",
            json!({"attachment_id": holder_id}),
        )
        .await;
    assert_eq!(
        holder.next("terminal_control_result").await["granted"],
        true
    );

    let viewport = json!({"attachment_id": viewer_id, "rows": 20, "cols": 66});
    fixture
        .send(&viewer, "terminal_set_viewport", viewport.clone())
        .await;
    assert!(matches!(
        viewer_commands.try_recv(),
        Ok(ClientMessage::SetViewport { rows: 20, cols: 66 })
    ));
    assert!(holder_commands.try_recv().is_err());
    assert!(probe.commands.lock().expect("host commands").is_empty());

    fixture
        .send(&holder, "terminal_set_viewport", viewport.clone())
        .await;
    assert_eq!(
        holder.next("terminal_error").await["code"],
        "stale_attachment"
    );
    fixture
        .send(
            &viewer,
            "terminal_set_viewport",
            json!({"attachment_id": viewer_id, "rows": 0, "cols": 66}),
        )
        .await;
    assert_eq!(
        viewer.next("terminal_error").await["code"],
        "invalid_dimensions"
    );
    assert!(viewer_commands.try_recv().is_err());
    assert!(holder_commands.try_recv().is_err());

    fixture.send(&viewer, "terminal_resize", viewport).await;
    assert_eq!(
        viewer.next("terminal_resize_result").await["applied"],
        false
    );
    assert!(matches!(
        viewer_commands.try_recv(),
        Ok(ClientMessage::SetViewport { rows: 20, cols: 66 })
    ));
    assert!(probe.commands.lock().expect("host commands").is_empty());
}

#[tokio::test]
async fn terminal_resize_retries_identical_geometry_after_host_refusal() {
    let (mut effects, _frames) = Effects::new([Ok(locator(EPOCH, 1))], 1);
    let probe = Arc::new(SizingProbe::default());
    *probe.dimensions.lock().expect("dimensions") = Some((24, 80));
    probe.refuse_next_resize.store(true, Ordering::Relaxed);
    effects.sizing = Some(Arc::clone(&probe));
    let mut commands = effects.frame_commands().pop().expect("frame commands");
    let fixture = Fixture::new(effects);
    let mut holder = Client::new(1);
    let id = fixture.attach(&mut holder, "proxy").await["attachment_id"].clone();
    fixture
        .send(
            &holder,
            "terminal_take_control",
            json!({"attachment_id": id}),
        )
        .await;
    assert_eq!(
        holder.next("terminal_control_result").await["granted"],
        true
    );

    let resize = json!({"attachment_id": id, "rows": 30, "cols": 96});
    fixture
        .send(&holder, "terminal_resize", resize.clone())
        .await;
    assert!(matches!(
        commands.try_recv(),
        Ok(ClientMessage::SetViewport { rows: 30, cols: 96 })
    ));
    assert_eq!(*probe.commands.lock().expect("host commands"), [(30, 96)]);
    assert_eq!(
        *probe.dimensions.lock().expect("dimensions"),
        Some((24, 80))
    );
    fixture.send(&holder, "terminal_resize", resize).await;
    assert_eq!(
        *probe.commands.lock().expect("host commands"),
        [(30, 96), (30, 96)]
    );
    assert_eq!(
        *probe.dimensions.lock().expect("dimensions"),
        Some((30, 96))
    );
}

#[tokio::test]
async fn terminal_scroll_clamps_and_theme_follows_the_holder() {
    let (mut effects, _frames) = Effects::new([Ok(locator(EPOCH, 1))], 2);
    let mut commands = effects.frame_commands().into_iter();
    let mut holder_commands = commands.next().expect("holder frame commands");
    let mut viewer_commands = commands.next().expect("viewer frame commands");
    let fixture = Fixture::new(effects);
    let mut holder = Client::new(1);
    let mut viewer = Client::new(2);
    let holder_id = fixture.attach(&mut holder, "proxy").await["attachment_id"].clone();
    let viewer_id = fixture.attach(&mut viewer, "proxy").await["attachment_id"].clone();
    assert_eq!(
        holder.next("terminal_attach_history").await["attachment_id"],
        holder_id
    );
    assert_eq!(
        viewer.next("terminal_attach_history").await["attachment_id"],
        viewer_id
    );
    fixture
        .send(
            &holder,
            "terminal_take_control",
            json!({"attachment_id": holder_id}),
        )
        .await;
    assert_eq!(
        holder.next("terminal_control_result").await["granted"],
        true
    );

    fixture
        .send(
            &viewer,
            "terminal_set_scroll_offset",
            json!({"attachment_id": viewer_id, "rows_from_live_edge": 12, "max_rows": 7}),
        )
        .await;
    let applied = viewer.next("terminal_scroll_offset_applied").await;
    assert_eq!(applied["attachment_id"], viewer_id);
    assert_eq!(applied["applied_rows"], 7);
    assert_eq!(applied["max_rows"], 7);
    assert_eq!(
        viewer_commands
            .try_recv()
            .expect("clamped host scroll command"),
        ClientMessage::SetScrollOffset {
            rows_from_live_edge: 7
        }
    );

    fixture
        .send(&viewer, "terminal_set_theme", json!({"attachment_id": viewer_id, "theme": {"foreground": {"r": 300, "g": 2, "b": 3}}}))
        .await;
    assert_eq!(
        viewer.next("terminal_error").await["code"],
        "invalid_terminal_theme"
    );
    let theme = ThemeDeclaration {
        foreground: Some(RgbColor { r: 1, g: 2, b: 3 }),
        ..Default::default()
    };
    fixture
        .send(
            &viewer,
            "terminal_set_theme",
            json!({"attachment_id": viewer_id, "theme": {"foreground": theme.foreground}}),
        )
        .await;
    assert_eq!(
        viewer.next("terminal_error").await["code"],
        "theme_not_relayed"
    );
    assert!(viewer_commands.try_recv().is_err());
    assert!(holder_commands.try_recv().is_err());

    fixture
        .send(
            &viewer,
            "terminal_take_control",
            json!({"attachment_id": viewer_id, "takeover": true}),
        )
        .await;
    assert_eq!(
        viewer.next("terminal_lease_lost").await["attachment_id"],
        holder_id
    );
    assert_eq!(
        viewer.next("terminal_control_result").await["granted"],
        true
    );
    assert_eq!(
        viewer_commands.try_recv().expect("deferred holder theme"),
        ClientMessage::SetTerminalTheme { theme }
    );
    assert!(holder_commands.try_recv().is_err());
}

#[tokio::test]
async fn a_direct_attach_hands_over_the_host_coordinates() {
    let (effects, _) = Effects::new([Ok(locator(EPOCH, 1))], 1);
    let fixture = Fixture::new(effects);
    let mut client = Client::new(1);

    let direct = fixture.attach(&mut client, "direct").await;
    assert_eq!(
        direct["direct"],
        json!({
            "host_epoch": EPOCH,
            "frame_socket_path": "/fixture/gterm-frames.sock",
            "host_terminal_id": "host-terminal",
            "pane": null,
        })
    );
    assert_eq!(
        direct["host_capabilities"],
        json!(["terminal_theme", "other"])
    );

    let proxy = fixture.attach(&mut client, "proxy").await;
    assert_eq!(proxy["direct"], Value::Null);
    assert_eq!(proxy["host_capabilities"], json!(["terminal_theme"]));
}

#[tokio::test]
async fn an_incomplete_locator_is_refused_for_direct_delivery() {
    let mut incomplete = locator(EPOCH, 1);
    incomplete.host_terminal_id = None;
    let (effects, _) = Effects::new([Ok(incomplete)], 0);
    let fixture = Fixture::new(effects);
    let mut client = Client::new(1);
    let payload = json!({"frame_delivery": "direct"});
    fixture.send(&client, "terminal_attach", payload).await;
    let refused = client.next("terminal_attach_result").await;
    assert_eq!(refused["success"], false);
    assert_eq!(refused["code"], "locator_invalid");
    assert!(fixture.lease.registry().close_admission().await.is_empty());
}

#[tokio::test]
async fn a_host_capacity_refusal_reaches_the_attaching_client() {
    let (mut effects, _) = Effects::new([Ok(locator(EPOCH, 1))], 0);
    effects.open_refusal = Some(AttachFailure::HostCapacity);
    let fixture = Fixture::new(effects);
    let mut client = Client::new(1);
    let payload = json!({"frame_delivery": "proxy"});
    fixture.send(&client, "terminal_attach", payload).await;
    let refused = client.next("terminal_attach_result").await;
    assert_eq!(refused["success"], false);
    assert_eq!(refused["code"], "capacity");
    assert!(fixture.lease.registry().close_admission().await.is_empty());
}

#[tokio::test]
async fn create_and_kill_publish_numbered_events_and_kill_ends_the_relay() {
    let (effects, streams) = Effects::new([Ok(locator(EPOCH, 1))], 1);
    let mut fixture = Fixture::new(effects);
    let mut creator = Client::new(1);
    let size = json!({"rows": 24, "cols": 80});
    fixture.send(&creator, "terminal_create", size).await;
    let result = creator.next("terminal_create_result").await;
    assert_eq!(result["success"], true);
    let created = fixture.published.recv().await.expect("a created event");
    assert_eq!(created["type"], "terminal_event");
    assert_eq!(created["event"], "created");
    assert_eq!(created["terminal_id"], json!(TERMINAL));
    assert!(created["terminal"].is_object(), "{created}");
    assert!(created["timestamp"].is_string(), "{created}");

    let mut viewer = Client::new(2);
    let attached = fixture.attach(&mut viewer, "proxy").await;
    viewer.next("terminal_attach_history").await;
    fixture.send(&creator, "terminal_kill", json!({})).await;
    let result = creator.next("terminal_kill_result").await;
    assert_eq!(result["success"], true);
    let finalized = viewer.next("terminal_attachment_finalized").await;
    assert_eq!(finalized["attachment_id"], attached["attachment_id"]);
    assert_eq!(finalized["reason"], "terminal_killed");
    let killed = fixture.published.recv().await.expect("a killed event");
    assert_eq!(killed["event"], "killed");
    assert_eq!(killed.get("terminal"), None);

    let numbers = [&created, &finalized, &killed].map(|event| event["seq"].as_u64());
    assert_eq!(numbers, [Some(1), Some(2), Some(3)]);
    for event in [&finalized, &killed] {
        assert_eq!(event["daemon_epoch"], created["daemon_epoch"]);
    }
    assert!(streams[0].is_closed(), "kill drops the host stream");
    assert!(fixture.lease.registry().close_admission().await.is_empty());
}

/// The window is `HOST_BUDGET_SECONDS` in Python's `src/gobby/terminals/host_upgrade.py`.
#[tokio::test]
async fn a_relay_resumes_on_the_upgraded_host() {
    assert_eq!(HOST_UPGRADE_BUDGET, Duration::from_secs(15));
    let (effects, mut streams) = Effects::new(
        [
            Ok(locator(EPOCH, 1)),
            Ok(locator(EPOCH, 1)),
            Err(AttachFailure::HostUnavailable),
            Err(AttachFailure::HostNotReady),
            Ok(locator(EPOCH, 2)),
        ],
        2,
    );
    let fixture = Fixture::new(effects);
    let mut client = Client::new(1);
    let id = fixture.attach(&mut client, "proxy").await["attachment_id"].clone();
    let before = streams.pop_front().expect("the first stream");
    let after = streams.pop_front().expect("the second stream");

    for (stream, text) in [(before, "before"), (after.clone(), "after")] {
        client.next("terminal_attach_history").await;
        stream.send(output(text)).expect("the relay reads");
        let relayed = client.next("terminal_output").await;
        assert_eq!(relayed["data"], text);
        assert_eq!(relayed["attachment_id"], id);
        // Dropping the first stream's sender is the host going away.
    }
    assert!(!after.is_closed());
    fixture
        .send(
            &client,
            "terminal_take_control",
            json!({"attachment_id": id}),
        )
        .await;
    let control = client.next("terminal_control_result").await;
    assert_eq!(control["attachment_id"], id, "{control}");
    assert_eq!(control["granted"], true, "{control}");
}

#[tokio::test]
async fn a_relay_ends_when_the_host_is_not_the_upgraded_one() {
    for (answer, window) in [
        (Ok(locator("another-epoch", 2)), HOST_UPGRADE_BUDGET),
        (Ok(locator(EPOCH, 1)), Duration::from_millis(50)),
        (
            Err(AttachFailure::HostUnavailable),
            Duration::from_millis(50),
        ),
        (Err(AttachFailure::HostNotReady), Duration::from_millis(50)),
    ] {
        let (mut effects, streams) = Effects::new([Ok(locator(EPOCH, 1)), answer], 1);
        effects.window = window;
        let fixture = Fixture::new(effects);
        let mut client = Client::new(1);
        let id = fixture.attach(&mut client, "proxy").await["attachment_id"].clone();
        client.next("terminal_attach_history").await;
        drop(streams);
        let finalized = client.next("terminal_attachment_finalized").await;
        assert_eq!(finalized["attachment_id"], id);
        assert_eq!(finalized["reason"], "proxy_frame_eof");
        assert!(fixture.lease.registry().close_admission().await.is_empty());
    }
}

struct Observer(mpsc::UnboundedSender<(Uuid, Uuid, Value)>);

impl TerminalTurnObserver for Observer {
    fn output_frame(&self, terminal_id: Uuid, attachment_id: Uuid, frame: &WsFrame) {
        let WsFrame::Text(text) = frame else {
            panic!("the relay sends text frames");
        };
        let frame = serde_json::from_str(text).expect("frame JSON");
        let _ = self.0.send((terminal_id, attachment_id, frame));
    }
}

#[tokio::test]
async fn the_turn_observer_sees_the_relayed_output_in_order() {
    let (seen, mut observed) = mpsc::unbounded_channel();
    let observer: Arc<dyn TerminalTurnObserver> = Arc::new(Observer(seen));
    let mut extensions = Extensions::new();
    extensions.insert(observer);
    let (effects, streams) = Effects::new([Ok(locator(EPOCH, 1))], 1);
    let fixture = Fixture::with(effects, extensions);
    let mut client = Client::new(1);
    let attached = fixture.attach(&mut client, "proxy").await;
    let id = attached["attachment_id"].as_str().expect("attachment id");
    let id = Uuid::parse_str(id).expect("attachment UUID");
    client.next("terminal_attach_history").await;

    for text in ["first", "second"] {
        streams[0].send(output(text)).expect("the relay reads");
    }
    for text in ["first", "second"] {
        let sent = client.next("terminal_output").await;
        assert_eq!(sent["data"], text);
        assert_eq!(observed.recv().await, Some((TERMINAL, id, sent)));
    }
    assert!(observed.try_recv().is_err(), "history is not output");
}

async fn writing_attachment(fixture: &Fixture, client: &mut Client, delivery: &str) -> Value {
    let id = fixture.attach(client, delivery).await["attachment_id"].clone();
    if delivery == "proxy" {
        assert_eq!(
            client.next("terminal_attach_history").await["attachment_id"],
            id
        );
    }
    fixture
        .send(
            client,
            "terminal_take_control",
            json!({"attachment_id": id}),
        )
        .await;
    assert_eq!(
        client.next("terminal_control_result").await["granted"],
        true
    );
    id
}

fn input(attachment: &Value, sequence: u64, payload: &str) -> Value {
    json!({"attachment_id": attachment, "client_write_seq": sequence, "data": payload})
}

fn write_answer(client: &mut Client, seq: u64, outcome: &str, reason: Option<&str>) {
    let result = client
        .frames
        .try_recv()
        .expect("native terminal write outcome");
    assert_eq!(result["type"], "terminal_write_outcome");
    assert_eq!(result["terminal_id"], json!(TERMINAL));
    assert_eq!(result["client_write_seq"], seq);
    assert_eq!(result["outcome"], outcome);
    assert_eq!(result["reason"], json!(reason));
}

#[tokio::test]
async fn a_worker_refusal_reaches_the_writer_and_is_not_retried() {
    let (mut effects, _) = Effects::new([Ok(locator(EPOCH, 1))], 0);
    let probe = Arc::new(WriteProbe {
        answers: Mutex::new(VecDeque::from([OperatorWriteOutcome::Refused {
            reason: "held".into(),
        }])),
        ..WriteProbe::default()
    });
    effects.writing = Some(Arc::clone(&probe));
    let fixture = Fixture::new(effects);
    let mut writer = Client::new(1);
    let id = writing_attachment(&fixture, &mut writer, "direct").await;

    for _ in 0..2 {
        fixture
            .send(&writer, "terminal_input", input(&id, 1, "x"))
            .await;
        write_answer(&mut writer, 1, "refused", Some("held"));
    }
    assert_eq!(probe.calls.lock().expect("write calls").len(), 1);
}

#[tokio::test]
async fn terminal_operator_write_fences_uncertainty() {
    let (mut effects, _) = Effects::new([Ok(locator(EPOCH, 1))], 0);
    let probe = Arc::new(WriteProbe {
        answers: Mutex::new(VecDeque::from([
            OperatorWriteOutcome::Indeterminate {
                reason: "indeterminate_partial_delivered:2".into(),
            },
            OperatorWriteOutcome::Indeterminate {
                reason: "indeterminate_backend".into(),
            },
        ])),
        ..WriteProbe::default()
    });
    effects.writing = Some(Arc::clone(&probe));
    let fixture = Fixture::new(effects);
    let mut writer = Client::new(1);
    let mut foreign = Client::new(2);
    let id = writing_attachment(&fixture, &mut writer, "direct").await;
    let first = input(&id, 1, "éx");

    fixture
        .send(&foreign, "terminal_input", first.clone())
        .await;
    write_answer(&mut foreign, 1, "refused", Some("stale_attachment"));
    assert!(probe.calls.lock().expect("write calls").is_empty());

    for message in [first.clone(), first] {
        fixture.send(&writer, "terminal_input", message).await;
        write_answer(
            &mut writer,
            1,
            "indeterminate",
            Some("indeterminate_partial_delivered:2"),
        );
    }
    fixture
        .send(&writer, "terminal_input", input(&id, 1, "changed"))
        .await;
    write_answer(&mut writer, 1, "refused", Some("write_seq_conflict"));

    let second = json!({"attachment_id": id, "client_write_seq": 2, "text": "pasted"});
    for message in [second.clone(), second] {
        fixture.send(&writer, "terminal_paste", message).await;
        write_answer(
            &mut writer,
            2,
            "indeterminate",
            Some("indeterminate_backend"),
        );
    }

    let calls = probe.calls.lock().expect("write calls");
    assert_eq!(calls.len(), 2);
    let attachment = id.as_str().expect("attachment id");
    for ((terminal, request), (seq, kind, payload)) in calls
        .iter()
        .zip([(1, Kind::Input, "éx"), (2, Kind::Paste, "pasted")])
    {
        assert_eq!(*terminal, TERMINAL);
        assert_eq!(
            request.lease.attachment_id,
            Uuid::parse_str(attachment).unwrap()
        );
        assert_eq!(request.action_key, format!("ws:{attachment}:{seq}"));
        assert_eq!(request.kind, kind);
        assert_eq!(request.payload, payload);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum TurnEvent {
    Write(Uuid, Uuid, u64, String, OperatorWriteOutcome),
    Frame(Uuid, Uuid, String),
}

struct WriteObserver(mpsc::UnboundedSender<TurnEvent>);

impl TerminalTurnObserver for WriteObserver {
    fn admitted_write(
        &self,
        terminal: Uuid,
        attachment: Uuid,
        seq: u64,
        payload: &str,
        outcome: &OperatorWriteOutcome,
    ) {
        self.0
            .send(TurnEvent::Write(
                terminal,
                attachment,
                seq,
                payload.to_owned(),
                outcome.clone(),
            ))
            .expect("write observer");
    }

    fn output_frame(&self, terminal: Uuid, attachment: Uuid, frame: &WsFrame) {
        let WsFrame::Text(text) = frame else {
            panic!("expected ANSI text")
        };
        let payload: Value = serde_json::from_str(text).expect("frame payload");
        self.0
            .send(TurnEvent::Frame(
                terminal,
                attachment,
                payload["data"].as_str().unwrap().into(),
            ))
            .expect("frame observer");
    }
}

#[tokio::test]
async fn terminal_turn_observer_receives_one_write_then_ordered_relay_frames() {
    let (seen, mut observed) = mpsc::unbounded_channel();
    let observer: Arc<dyn TerminalTurnObserver> = Arc::new(WriteObserver(seen));
    let mut extensions = Extensions::new();
    extensions.insert(observer);
    let (mut effects, streams) = Effects::new([Ok(locator(EPOCH, 1))], 1);
    let probe = Arc::new(WriteProbe {
        gate: Some(WriteGate::default()),
        ..WriteProbe::default()
    });
    effects.writing = Some(Arc::clone(&probe));
    let fixture = Fixture::with(effects, extensions);
    let mut client = Client::new(1);
    let id = writing_attachment(&fixture, &mut client, "proxy").await;
    let id_uuid = Uuid::parse_str(id.as_str().unwrap()).unwrap();
    let message = input(&id, 7, "\u{3}");
    let gate = probe.gate.as_ref().unwrap();

    tokio::join!(
        fixture.send(&client, "terminal_input", message.clone()),
        async {
            gate.started.notified().await;
            let mut duplicate = std::pin::pin!(fixture.send(&client, "terminal_input", message));
            tokio::select! {
                biased;
                () = duplicate.as_mut() => panic!("duplicate finished before the admitted write"),
                () = tokio::task::yield_now() => {}
            }
            gate.finish.notify_one();
            duplicate.await;
        }
    );

    write_answer(&mut client, 7, "delivered", None);
    write_answer(&mut client, 7, "delivered", None);
    assert_eq!(probe.calls.lock().expect("write calls").len(), 1);
    assert_eq!(
        observed.try_recv().expect("one observed write"),
        TurnEvent::Write(
            TERMINAL,
            id_uuid,
            7,
            "\u{3}".into(),
            OperatorWriteOutcome::Delivered
        )
    );
    assert!(
        observed.try_recv().is_err(),
        "joined write is not observed again"
    );
    fixture
        .send(
            &client,
            "terminal_paste",
            json!({"attachment_id": id, "client_write_seq": 8, "text": "pasted"}),
        )
        .await;
    write_answer(&mut client, 8, "delivered", None);
    assert_eq!(
        observed.try_recv().expect("observed paste"),
        TurnEvent::Write(
            TERMINAL,
            id_uuid,
            8,
            String::new(),
            OperatorWriteOutcome::Delivered
        )
    );

    for frame in ["first", "second"] {
        streams[0].send(output(frame)).expect("open relay");
    }
    for frame in ["first", "second"] {
        assert_eq!(client.next("terminal_output").await["data"], frame);
        assert_eq!(
            observed.recv().await,
            Some(TurnEvent::Frame(TERMINAL, id_uuid, frame.into()))
        );
    }
}

#[tokio::test]
async fn a_lease_over_a_registry_shares_its_locks_and_viewers() {
    let (effects, _) = Effects::new([], 0);
    let (registry, _events) = Registry::new(16);
    let registry = Arc::new(registry);
    let lease = TerminalLease::over_registry(Arc::new(effects), Arc::clone(&registry));
    assert!(Arc::ptr_eq(lease.registry(), &registry));
}
