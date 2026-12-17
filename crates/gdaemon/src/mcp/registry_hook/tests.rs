//! The composed terminal owner announces through the served lease, broker and workspace
//! reader.

use std::time::Duration;

use futures_util::sink;
use gobby_core::postgres_pool::PoolSettings;
use gobby_core::route_family::BoxFut;
use gobby_terminals::control::Snapshot;
use gobby_terminals::frames::RenderEncoding;
use gobby_terminals::repository::{State, Terminal};
use gobby_terminals::write::BoxFuture;
use gobby_terminals::ws::{
    AttachFailure, CreateOutcome, CreateTerminal, EffectUnavailable, FrameStream, Locator,
    TerminalEffects, TerminalHandle, TerminalLease,
};
use gobby_terminals::{
    WorkspaceEventScope, WorkspaceOpError, WorkspaceRead, WorkspaceReadPorts,
    WorkspaceReadSelection, WorkspaceReadSnapshot,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;

use super::*;
use crate::websocket::broker::{BroadcastBroker, ConnectionId};
use crate::websocket::subscriptions::EntryMode;

const TERMINAL: Uuid = Uuid::from_u128(0x26657300_0000_4000_8000_000000000001);

/// A lease whose effects no announcement may use.
struct NoEffects;

impl TerminalEffects for NoEffects {
    fn terminal(&self, _: Uuid) -> BoxFuture<'_, Result<Option<Terminal>, EffectUnavailable>> {
        panic!("an announcement reads no terminal")
    }
    fn machine_owner(&self, _: Uuid) -> BoxFuture<'_, Result<Option<Uuid>, EffectUnavailable>> {
        panic!("an announcement reads no machine owner")
    }
    fn locate<'a>(&'a self, _: &'a Terminal) -> BoxFuture<'a, Result<Locator, AttachFailure>> {
        panic!("an announcement locates no terminal")
    }
    fn open<'a>(
        &'a self,
        _: &'a Locator,
        _: RenderEncoding,
    ) -> BoxFuture<'a, Result<Box<dyn FrameStream>, AttachFailure>> {
        panic!("an announcement opens no terminal")
    }
    fn history<'a>(
        &'a self,
        _: &'a Terminal,
    ) -> BoxFuture<'a, Result<Snapshot, EffectUnavailable>> {
        panic!("an announcement reads no history")
    }
    fn create(&self, _: CreateTerminal) -> BoxFuture<'_, CreateOutcome> {
        panic!("an announcement creates no terminal")
    }
    fn kill<'a>(&'a self, _: &'a Terminal) -> BoxFuture<'a, Result<bool, String>> {
        panic!("an announcement kills no terminal")
    }
}

/// The lease binds after composition, as serve's does, so the owner must read the bag's
/// handle when it announces.
fn unconnected_pool() -> Arc<Pool> {
    let pool = Pool::build(
        "postgresql://fixture@127.0.0.1:1/fixture",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-registry-hook-test".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    );
    Arc::new(pool.expect("a pool that never connects"))
}

#[tokio::test]
async fn the_composed_terminal_owner_announces_through_the_served_lease_and_broker() {
    let mut services = Extensions::new();
    services.insert(TerminalHandle::default());
    let deps = ServeDeps {
        composer_release: None,
        pool: unconnected_pool(),
        services: &mut services,
        worker_ops: WorkerOps::new(tokio::sync::watch::channel(None).1),
    };
    let broker = BroadcastBroker::default();
    let (frames, mut received) = mpsc::unbounded_channel::<Message>();
    let client = ConnectionId::new(1);
    let _registration = broker
        .register(
            client,
            EntryMode::Direct,
            false,
            sink::unfold(frames, |frames, frame| async move {
                frames.send(frame).map_err(|_| ())?;
                Ok::<_, ()>(frames)
            }),
            || {},
        )
        .expect("a fresh connection");
    broker.add_subscriptions(client, vec!["terminal_event".to_owned()]);

    let owner = terminal_owner(&deps, Some(&broker));
    let lease = TerminalLease::new(Arc::new(NoEffects));
    deps.services
        .get::<TerminalHandle>()
        .expect("the served handle")
        .bind(Arc::clone(&lease));
    owner.announce(TERMINAL, State::Exited);

    let frame = timeout(Duration::from_secs(5), received.recv())
        .await
        .expect("the subscribed client hears the terminal")
        .expect("the connection stays open");
    let event: Value =
        serde_json::from_str(frame.to_text().expect("a text frame")).expect("a JSON event");
    assert_eq!(event["type"], "terminal_event");
    assert_eq!(event["event"], "exited");
    assert_eq!(event["terminal_id"], TERMINAL.to_string());
    let pin = lease.inventory_snapshot();
    assert_eq!(event["daemon_epoch"], pin["daemon_epoch"]);
    assert_eq!(
        (&event["seq"], &pin["seq"]),
        (&Value::from(1), &Value::from(1))
    );
}

/// A workspace reader holding one pane, with published events captured.
struct OnePane(mpsc::UnboundedSender<(String, Value)>);

impl WorkspaceReadPorts for OnePane {
    fn publish(&self, workspace: &str, _: WorkspaceEventScope<'_>, event: Value) {
        self.0
            .send((workspace.to_owned(), event))
            .expect("the test reads every event");
    }

    fn read(
        &self,
        _: WorkspaceReadSelection,
        _: bool,
    ) -> BoxFut<'_, Result<WorkspaceReadSnapshot, WorkspaceOpError>> {
        panic!("a label announcement reads no snapshot")
    }

    fn pane(&self, pane: Uuid) -> BoxFut<'_, Result<Option<(String, Value)>, WorkspaceOpError>> {
        Box::pin(async move { Ok(Some(("served".to_owned(), json!({"id": pane})))) })
    }
}

#[tokio::test]
async fn the_composed_terminal_owner_announces_labels_through_the_served_workspace_reader() {
    let (published, mut events) = mpsc::unbounded_channel();
    let mut services = Extensions::new();
    services.insert(WorkspaceRead::new(Arc::new(OnePane(published))));
    let deps = ServeDeps {
        composer_release: None,
        pool: unconnected_pool(),
        services: &mut services,
        worker_ops: WorkerOps::new(tokio::sync::watch::channel(None).1),
    };

    terminal_owner(&deps, None).announce_label(TERMINAL);

    let Ok(Some((workspace, event))) = timeout(Duration::from_secs(5), events.recv()).await else {
        panic!("the served workspace reader hears the label");
    };
    assert_eq!(workspace, "served");
    assert_eq!(event["kind"], "pane.renamed");
    assert_eq!(event["panes"], json!([{"id": TERMINAL}]));
}
